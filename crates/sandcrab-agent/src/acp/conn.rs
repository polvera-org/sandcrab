//! The outgoing half of the connection: every line this side writes goes through one
//! queue, so answers, notifications and our own requests keep the order they were sent in.
//! Also the table of our requests that still wait for the peer's answer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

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

/// Most messages that wait for the writer before whoever produces them is asked to wait
/// ([`Conn::ready`]). Sending never blocks and never fails: an answer that is owed is always
/// queued. The bound holds because the producers of many messages (the read loop, one
/// answer per line read; a session's event pump; the replay of a loaded session) ask first.
pub const QUEUE_MAX: usize = 1024;

#[derive(Debug)]
struct Inner {
    out: mpsc::UnboundedSender<Value>,
    pending: Mutex<HashMap<String, Waiter>>,
    next_id: AtomicU64,
    /// Messages sent and not yet written.
    queued: AtomicUsize,
    /// Notified when a message was written, and when the writer ended.
    room: Notify,
    /// The writer is gone: nothing is queued any more and nobody waits for room.
    writer_gone: AtomicBool,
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
            queued: AtomicUsize::new(0),
            room: Notify::new(),
            writer_gone: AtomicBool::new(false),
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
        if self.inner.writer_gone.load(Ordering::Acquire) {
            return;
        }
        self.inner.queued.fetch_add(1, Ordering::AcqRel);
        if self.inner.out.send(message).is_err() {
            self.inner.queued.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Messages sent and not yet written.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.inner.queued.load(Ordering::Acquire)
    }

    /// Resolves when fewer than [`QUEUE_MAX`] messages wait for the writer (at once, if the
    /// writer is gone): the backpressure of a peer that reads slowly, or not at all.
    pub async fn ready(&self) {
        loop {
            let room = self.inner.room.notified();
            tokio::pin!(room);
            // Registered before the check: a write in between is not missed.
            room.as_mut().enable();
            if self.inner.writer_gone.load(Ordering::Acquire) || self.queued() < QUEUE_MAX {
                return;
            }
            room.await;
        }
    }

    /// The writer wrote one message of the queue.
    pub fn written(&self) {
        // Never below zero: a loop, since `fetch_update` is deprecated and its successor is
        // newer than the workspace's minimum Rust version.
        let queued = &self.inner.queued;
        let mut now = queued.load(Ordering::Acquire);
        while now > 0 {
            match queued.compare_exchange_weak(now, now - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(seen) => now = seen,
            }
        }
        self.inner.room.notify_waiters();
    }

    /// The writer ended: the peer is gone, or everything was written.
    pub fn writer_gone(&self) {
        self.inner.writer_gone.store(true, Ordering::Release);
        self.inner.room.notify_waiters();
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

    /// L10: a producer that asks first waits while the queue is full, goes on when the
    /// writer has written, and never waits for a writer that is gone.
    #[tokio::test]
    async fn a_full_queue_makes_producers_wait_until_the_writer_catches_up() {
        let (conn, mut out) = Conn::new();
        for _ in 0..QUEUE_MAX {
            conn.ready().await;
            conn.notify("n", Value::Null);
        }
        assert_eq!(conn.queued(), QUEUE_MAX);
        let waits = tokio::time::timeout(Duration::from_millis(50), conn.ready()).await;
        assert!(waits.is_err(), "a full queue must not be ready");
        // An answer that is owed is queued all the same.
        conn.respond(&json!(1), Ok(Value::Null));
        assert_eq!(conn.queued(), QUEUE_MAX + 1);
        for _ in 0..2 {
            out.recv().await.unwrap();
            conn.written();
        }
        tokio::time::timeout(Duration::from_secs(5), conn.ready())
            .await
            .expect("room again");
        // The writer ends: nobody waits, nothing more is queued.
        for _ in 0..QUEUE_MAX {
            conn.notify("n", Value::Null);
        }
        conn.writer_gone();
        tokio::time::timeout(Duration::from_secs(5), conn.ready())
            .await
            .expect("no writer, no waiting");
        let before = conn.queued();
        conn.notify("n", Value::Null);
        assert_eq!(conn.queued(), before);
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
