//! The outgoing half of the connection: every line this side writes goes through one
//! queue, so answers, notifications and our own requests keep the order they were sent in.
//! Also the table of our requests that still wait for the peer's answer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::rpc::{self, RpcError};

/// Why one of our requests got no result.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestError {
    /// The peer answered with an error.
    Rpc(RpcError),
    /// No answer within the deadline.
    Timeout,
    /// The connection is gone.
    Closed,
}

type Waiter = oneshot::Sender<Result<Value, RpcError>>;

#[derive(Debug)]
struct Inner {
    out: mpsc::UnboundedSender<Value>,
    pending: Mutex<HashMap<String, Waiter>>,
    next_id: AtomicU64,
}

/// Cheap to clone; all clones write to the same peer.
#[derive(Debug, Clone)]
pub struct Conn {
    inner: Arc<Inner>,
}

/// Forgets a pending request when its future is dropped (a cancelled turn drops the tool
/// call that was waiting for a permission answer), so a late answer finds nothing.
struct Forget<'a> {
    conn: &'a Conn,
    key: String,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.conn
            .inner
            .pending
            .lock()
            .expect("pending lock")
            .remove(&self.key);
    }
}

impl Conn {
    /// A connection and the queue of messages to write, in order.
    #[must_use]
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (out, rx) = mpsc::unbounded_channel();
        let inner = Inner {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        };
        (
            Self {
                inner: Arc::new(inner),
            },
            rx,
        )
    }

    fn send(&self, message: Value) {
        // The writer is gone when the peer is: nothing to do.
        let _ = self.inner.out.send(message);
    }

    /// Mark the end of the queue: the writer stops once it has written what came before.
    pub fn finish(&self) {
        self.send(Value::Null);
    }

    pub fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(rpc::response(id, result));
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(rpc::notification(method, params));
    }

    /// A `session/update` for `session`.
    pub fn update(&self, session: &str, update: Value) {
        self.notify(
            "session/update",
            json!({"sessionId": session, "update": update}),
        );
    }

    /// Send a request and wait for its answer, at most `timeout`.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RequestError> {
        let id = json!(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let key = rpc::id_key(&id);
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .expect("pending lock")
            .insert(key.clone(), tx);
        let _forget = Forget { conn: self, key };
        self.send(rpc::request(&id, method, params));
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(RequestError::Rpc(e)),
            Ok(Err(_)) => Err(RequestError::Closed),
            Err(_) => Err(RequestError::Timeout),
        }
    }

    /// The peer answered request `id`. `false` when nothing waits for it (any more).
    pub fn resolve(&self, id: &Value, result: Result<Value, RpcError>) -> bool {
        let waiter = self
            .inner
            .pending
            .lock()
            .expect("pending lock")
            .remove(&rpc::id_key(id));
        match waiter {
            Some(tx) => tx.send(result).is_ok(),
            None => false,
        }
    }

    /// The peer is gone: every waiting request ends with [`RequestError::Closed`].
    pub fn close_pending(&self) {
        self.inner.pending.lock().expect("pending lock").clear();
    }

    /// Requests waiting for an answer.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.inner.pending.lock().expect("pending lock").len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_are_answered_time_out_and_are_forgotten_when_dropped() {
        let (conn, mut out) = Conn::new();
        let c = conn.clone();
        let asked = tokio::spawn(async move {
            c.request("m", json!({"a": 1}), Duration::from_secs(5))
                .await
        });
        let sent = out.recv().await.unwrap();
        assert_eq!(sent["method"], "m");
        assert_eq!(sent["params"], json!({"a": 1}));
        assert!(conn.resolve(&sent["id"], Ok(json!({"ok": true}))));
        assert_eq!(asked.await.unwrap(), Ok(json!({"ok": true})));
        // A second answer to the same id finds nothing.
        assert!(!conn.resolve(&sent["id"], Ok(Value::Null)));

        let r = conn
            .request("slow", Value::Null, Duration::from_millis(20))
            .await;
        assert_eq!(r, Err(RequestError::Timeout));
        assert_eq!(conn.pending(), 0, "a timed-out request is forgotten");

        let c = conn.clone();
        let dropped = tokio::spawn(async move {
            c.request("never", Value::Null, Duration::from_secs(60))
                .await
        });
        let sent = loop {
            let m = out.recv().await.unwrap();
            if m["method"] == "never" {
                break m;
            }
        };
        assert_eq!(conn.pending(), 1);
        dropped.abort();
        let _ = dropped.await;
        assert_eq!(conn.pending(), 0, "a dropped request is forgotten");
        assert!(!conn.resolve(&sent["id"], Ok(Value::Null)));

        let c = conn.clone();
        let closed = tokio::spawn(async move {
            c.request("closing", Value::Null, Duration::from_secs(60))
                .await
        });
        while conn.pending() == 0 {
            tokio::task::yield_now().await;
        }
        conn.close_pending();
        assert_eq!(closed.await.unwrap(), Err(RequestError::Closed));
    }

    #[tokio::test]
    async fn messages_keep_their_order() {
        let (conn, mut out) = Conn::new();
        conn.update("s", json!({"sessionUpdate": "x"}));
        conn.respond(&json!(1), Ok(json!({})));
        conn.respond(&json!(2), Err(RpcError::internal("boom")));
        let a = out.recv().await.unwrap();
        assert_eq!(a["method"], "session/update");
        assert_eq!(a["params"]["sessionId"], "s");
        assert_eq!(out.recv().await.unwrap()["id"], 1);
        assert_eq!(out.recv().await.unwrap()["error"]["message"], "boom");
    }
}
