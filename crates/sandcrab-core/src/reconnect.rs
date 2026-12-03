//! The control connection of a sandbox, and how it is opened again after it drops.
//!
//! A [`ControlClient`] is what the manager sends tool calls through. It comes in two kinds:
//!
//! - **fixed** ([`ControlClient::fixed`]): the connection made at spawn is the only one. Once
//!   it is gone every call fails with [`SandboxError::Transport`]. Docker, Firecracker and
//!   libkrun use this; their `crabd` is reached over a local socket that does not drop while
//!   the sandbox lives.
//! - **reconnecting** ([`ControlClient::reconnecting`]): for a backend whose handle opts in
//!   ([`crate::SandboxHandle::reconnect`]), where `crabd` is reached over a network.
//!
//! Rules of the reconnecting kind:
//!
//! | Event | What happens |
//! | --- | --- |
//! | The connection drops | Every call in flight fails with [`SandboxError::ConnectionLost`]: it may have run. Nothing is sent again |
//! | The next call | Connect, `auth` (the connector's), `hello`, with a backoff ([`ReconnectPolicy`]) inside a budget. Calls that arrive meanwhile wait for the same attempt |
//! | `hello` reports another start id | `crabd` restarted: [`ControlHealth::Restarted`], for good. Calls fail with [`SandboxError::Unavailable`] |
//! | The budget is spent | [`ControlHealth::Unreachable`]; the call fails with [`SandboxError::Unavailable`] (nothing ran). The next call tries again |
//!
//! A call is written to exactly one connection, once. The only request that is handed to a
//! second connection is one the first never accepted (it was already closed), which is not
//! a retry: nothing was written. A call written to a connection that is already dead but
//! not yet seen to be (no end of stream read so far) counts as in flight and is lost: from
//! this side it cannot be told from one that arrived.
//!
//! Background processes (`process_start`) live in `crabd serve`, not in the connection, so
//! they outlive a reconnect. A process connection (`process.open`) is not reconnected.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sandcrab_protocol::{
    Call, FileIdentity, ForwardPortStats, FsIdentityParams, HelloResult, ProcessCancelParams,
    ProcessCancelResult, ToolCall, ToolResult,
};
use serde_json::Value;

use crate::client::{
    Backoff, Connector, CrabdClient, RequestFailure, cancel_timeout, decode_cancel,
    decode_forward_stats, decode_identities, effective_timeout, wait_ready_with,
};
use crate::{Result, SandboxError};

/// Reads the start id of a `crabd` from its `hello` answer.
pub(crate) type StartIdFn = fn(&HelloResult) -> Option<String>;

/// The id a `crabd` drew when it started, as its `hello` reports it. Two connections that
/// report different ids talk to two different daemons: the first one is gone, and with it
/// every background process and all state it held.
///
/// `None` from a `crabd` older than protocol 0.4: the check is then skipped, and a restarted
/// `crabd` is not told from the old one.
///
/// A restart detector, not a security control: the value is not secret, whoever answers on
/// the port can repeat it or leave it out, and it is compared only when both sides have one.
/// It makes `may_have_run` honest after a restart; it does not tell an impostor from `crabd`
/// (the token does not either once the sandbox user has read it: everything from the port is
/// the sandbox user's word).
#[must_use]
pub fn hello_start_id(hello: &HelloResult) -> Option<String> {
    hello.start_id.clone()
}

/// How a dropped control connection is opened again.
#[derive(Debug, Clone, Copy)]
pub struct ReconnectPolicy {
    /// Pause after the first failed attempt; doubled after each further one.
    pub initial_backoff: Duration,
    /// Longest pause between two attempts.
    pub max_backoff: Duration,
    /// Longest time one reconnect may take, all attempts together.
    pub budget: Duration,
    /// [`hello_start_id`], except for the test doubles.
    pub(crate) start_id: StartIdFn,
}

impl ReconnectPolicy {
    /// 100 ms, doubling up to 5 s, for at most 30 s.
    pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
    pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(5);
    pub const DEFAULT_BUDGET: Duration = Duration::from_secs(30);

    #[must_use]
    pub fn new(initial_backoff: Duration, max_backoff: Duration, budget: Duration) -> Self {
        Self {
            initial_backoff,
            max_backoff,
            budget,
            start_id: hello_start_id,
        }
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_INITIAL_BACKOFF,
            Self::DEFAULT_MAX_BACKOFF,
            Self::DEFAULT_BUDGET,
        )
    }
}

/// State of a [`ControlClient`]'s connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlHealth {
    /// The connection is up.
    Connected,
    /// The connection is gone. A reconnecting client opens a new one on the next call; a
    /// fixed one stays like this.
    Disconnected,
    /// The last reconnect spent its budget. The next call tries again.
    Unreachable,
    /// A reconnect reached a `crabd` with another start id. Final.
    Restarted,
}

/// How often one request is handed to a fresh connection after the previous one refused it
/// unsent, before the call gives up.
const SEND_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone)]
enum Link {
    Ok,
    /// The reconnect that ended at `at` spent its budget.
    Unreachable {
        at: Instant,
        message: String,
    },
    Restarted,
}

struct Reconnecting {
    connector: Arc<dyn Connector>,
    policy: ReconnectPolicy,
    /// Start id of the `crabd` this sandbox was spawned with.
    start_id: Option<String>,
    /// One reconnect at a time; calls that need one wait here.
    gate: tokio::sync::Mutex<()>,
    link: Mutex<Link>,
    reconnects: AtomicU32,
}

/// The control connection of one sandbox. See the [module docs](self).
pub struct ControlClient {
    current: Mutex<Arc<CrabdClient>>,
    call_timeout: Duration,
    reconnect: Option<Reconnecting>,
    closed: AtomicBool,
}

impl fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlClient")
            .field("health", &self.health())
            .field("reconnects", &self.reconnects())
            .field("reconnecting", &self.reconnect.is_some())
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ControlClient {
    /// The connection of `client` and no other: behaves exactly like the [`CrabdClient`].
    #[must_use]
    pub fn fixed(client: CrabdClient) -> Self {
        Self {
            call_timeout: client.default_timeout(),
            current: Mutex::new(Arc::new(client)),
            reconnect: None,
            closed: AtomicBool::new(false),
        }
    }

    /// Starts on `client` (connected and greeted: `hello` is its answer) and opens new
    /// connections through `connector` when one drops. New connections get the call timeout
    /// of `client`.
    #[must_use]
    pub fn reconnecting(
        client: CrabdClient,
        hello: &HelloResult,
        connector: Arc<dyn Connector>,
        policy: ReconnectPolicy,
    ) -> Self {
        Self {
            call_timeout: client.default_timeout(),
            current: Mutex::new(Arc::new(client)),
            reconnect: Some(Reconnecting {
                connector,
                start_id: (policy.start_id)(hello),
                policy,
                gate: tokio::sync::Mutex::new(()),
                link: Mutex::new(Link::Ok),
                reconnects: AtomicU32::new(0),
            }),
            closed: AtomicBool::new(false),
        }
    }

    fn current(&self) -> Arc<CrabdClient> {
        Arc::clone(&lock(&self.current))
    }

    #[must_use]
    pub fn health(&self) -> ControlHealth {
        if let Some(r) = &self.reconnect {
            match &*lock(&r.link) {
                Link::Restarted => return ControlHealth::Restarted,
                Link::Unreachable { .. } => return ControlHealth::Unreachable,
                Link::Ok => {}
            }
        }
        if self.current().is_closed() {
            ControlHealth::Disconnected
        } else {
            ControlHealth::Connected
        }
    }

    /// Connections opened after the first one.
    #[must_use]
    pub fn reconnects(&self) -> u32 {
        self.reconnect
            .as_ref()
            .map_or(0, |r| r.reconnects.load(Ordering::SeqCst))
    }

    /// Whether this client opens a new connection after a drop.
    #[must_use]
    pub fn is_reconnecting(&self) -> bool {
        self.reconnect.is_some()
    }

    #[must_use]
    pub fn default_timeout(&self) -> Duration {
        self.call_timeout
    }

    /// A connection to send on: the current one, or a new one when that is gone.
    async fn acquire(&self, r: &Reconnecting) -> Result<Arc<CrabdClient>> {
        let current = self.current();
        if !current.is_closed() {
            return Ok(current);
        }
        let asked = Instant::now();
        let _one_at_a_time = r.gate.lock().await;
        // Whoever held the gate may have done the work, or failed while this call waited.
        let current = self.current();
        if !current.is_closed() {
            return Ok(current);
        }
        match &*lock(&r.link) {
            Link::Restarted => return Err(restarted_error()),
            Link::Unreachable { at, message } if *at >= asked => {
                return Err(SandboxError::Unavailable(message.clone()));
            }
            _ => {}
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error());
        }

        let pace = Backoff {
            start: r.policy.initial_backoff,
            factor: 2.0,
            cap: r.policy.max_backoff,
        };
        let deadline = Instant::now() + r.policy.budget;
        let ready = match wait_ready_with(r.connector.as_ref(), deadline, pace).await {
            Ok(ready) => ready,
            Err(e) => {
                let message = format!(
                    "the control connection to crabd dropped and could not be opened again \
                     within {:?}: {e}",
                    r.policy.budget
                );
                *lock(&r.link) = Link::Unreachable {
                    at: Instant::now(),
                    message: message.clone(),
                };
                return Err(SandboxError::Unavailable(message));
            }
        };
        let now = (r.policy.start_id)(&ready.hello);
        if let (Some(was), Some(now)) = (&r.start_id, &now)
            && was != now
        {
            ready.client.close().await;
            *lock(&r.link) = Link::Restarted;
            return Err(restarted_error());
        }
        let client = Arc::new(ready.client.with_default_timeout(self.call_timeout));
        *lock(&self.current) = Arc::clone(&client);
        *lock(&r.link) = Link::Ok;
        r.reconnects.fetch_add(1, Ordering::SeqCst);
        tracing::info!(
            attempts = ready.attempts,
            "control connection to crabd re-opened"
        );
        if self.closed.load(Ordering::SeqCst) {
            // `close` ran while this was connecting and closed only the old connection.
            client.close().await;
            return Err(closed_error());
        }
        Ok(client)
    }

    /// Send any [`Call`] and wait for its raw `result` value.
    pub async fn request(&self, call: &Call, timeout: Duration) -> Result<Value> {
        let Some(r) = &self.reconnect else {
            return self.current().request(call, timeout).await;
        };
        for _ in 0..SEND_ATTEMPTS {
            if self.closed.load(Ordering::SeqCst) {
                return Err(closed_error());
            }
            let client = self.acquire(r).await?;
            match client.request_classified(call, timeout).await {
                Ok(value) => return Ok(value),
                // It dropped between `acquire` and the send: nothing was written.
                Err(RequestFailure::NotSent(_)) => {}
                Err(RequestFailure::Lost(reason)) => {
                    return Err(SandboxError::ConnectionLost(format!(
                        "the control connection dropped while `{}` was in flight; the call \
                         may have run and was not sent again ({reason})",
                        call.method()
                    )));
                }
                Err(RequestFailure::Other(e)) => return Err(e),
            }
        }
        Err(SandboxError::Unavailable(format!(
            "the control connection dropped {SEND_ATTEMPTS} times before `{}` could be sent",
            call.method()
        )))
    }

    /// Invoke a tool with a timeout derived from the call ([`effective_timeout`]).
    pub async fn call(&self, call: ToolCall) -> Result<ToolResult> {
        let timeout = effective_timeout(&call, self.call_timeout);
        self.call_with_timeout(call, timeout).await
    }

    pub async fn call_with_timeout(&self, call: ToolCall, timeout: Duration) -> Result<ToolResult> {
        let method = call.name();
        let value = self.request(&Call::Tool(call), timeout).await?;
        Ok(ToolResult::from_method_value(method, value)?)
    }

    /// `process.cancel` ([`CrabdClient::process_cancel`]).
    pub async fn process_cancel(&self, params: ProcessCancelParams) -> Result<ProcessCancelResult> {
        let timeout = cancel_timeout(&params, self.call_timeout);
        let value = self.request(&Call::ProcessCancel(params), timeout).await?;
        decode_cancel(value)
    }

    /// `fs.identity` ([`CrabdClient::fs_identity`]).
    pub async fn fs_identity(&self, paths: Vec<String>) -> Result<Vec<FileIdentity>> {
        let params = FsIdentityParams { paths };
        params.validate()?;
        let n = params.paths.len();
        let value = self
            .request(&Call::FsIdentity(params), self.call_timeout)
            .await?;
        decode_identities(value, n)
    }

    /// `forward.stats` ([`CrabdClient::forward_stats`]).
    pub async fn forward_stats(&self) -> Result<Vec<ForwardPortStats>> {
        let value = self.request(&Call::ForwardStats, self.call_timeout).await?;
        decode_forward_stats(value)
    }

    /// Close for good: calls in flight fail, and no new connection is opened.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.current().close().await;
    }
}

fn closed_error() -> SandboxError {
    SandboxError::Transport("crabd client is closed".into())
}

fn restarted_error() -> SandboxError {
    SandboxError::Unavailable(
        "crabd in this sandbox restarted (its start id changed): the processes and state of \
         the earlier one are gone"
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use sandcrab_guest::{ListenAddr, Server, ServerConfig, ToolContext};
    use sandcrab_protocol::{
        BashResult, ProcessListParams, ProcessListResult, ProcessStartParams, ProcessStartResult,
    };

    use super::*;
    use crate::client::{Endpoint, wait_ready};
    use crate::testing::{CutProxy, MockConnector, MockCrabd, bash, mock_reconnect_policy};

    fn fast() -> ReconnectPolicy {
        mock_reconnect_policy(
            Duration::from_millis(10),
            Duration::from_millis(50),
            Duration::from_secs(5),
        )
    }

    async fn connect(proxy: &CutProxy, policy: ReconnectPolicy) -> ControlClient {
        let ready = wait_ready(proxy, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        ControlClient::reconnecting(ready.client, &ready.hello, Arc::new(proxy.clone()), policy)
    }

    fn mock_proxy(mock: &MockCrabd) -> CutProxy {
        CutProxy::new(Arc::new(MockConnector::new(mock.clone())))
    }

    async fn stdout(c: &ControlClient, command: &str) -> String {
        let r: BashResult = c.call(bash(command)).await.unwrap().try_into().unwrap();
        r.stdout
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Cut the connection and wait until the client has seen it. A call written before
    /// that is in flight on a dead connection, and is lost like any other.
    async fn cut(proxy: &CutProxy, c: &ControlClient) {
        proxy.cut();
        wait_for("the drop to be seen", || {
            c.health() == ControlHealth::Disconnected
        })
        .await;
    }

    /// A real `crabd` on a Unix socket, with `root` as its working directory.
    async fn crabd(root: &Path) -> Endpoint {
        let sock = root.join("crabd.sock");
        let mut config = ServerConfig::new(ListenAddr::Unix(sock.clone()));
        config.shutdown_grace = Duration::from_millis(200);
        let server = Server::bind(config, Arc::new(ToolContext::new(root)))
            .await
            .unwrap();
        tokio::spawn(server.run(std::future::pending()));
        Endpoint::Unix(sock)
    }

    /// The acceptance test of the step, against a real `crabd`: the call in flight fails
    /// with `ConnectionLost`, the next call succeeds on a new connection, a background
    /// process survives, and the counter file shows that no call ran twice.
    #[cfg(unix)]
    #[tokio::test]
    async fn reconnect_after_a_cut_loses_the_call_in_flight_and_runs_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = CutProxy::new(Arc::new(crabd(dir.path()).await));
        let c = Arc::new(connect(&proxy, fast()).await);
        let counter = dir.path().join("counter");
        let count =
            |tag: &str, then: &str| bash(&format!("echo {tag} >> {}{then}", counter.display()));

        let started: ProcessStartResult = c
            .call(ToolCall::ProcessStart(ProcessStartParams {
                command: "sleep 300".into(),
                cwd: None,
                env: Default::default(),
                pty: false,
            }))
            .await
            .unwrap()
            .try_into()
            .unwrap();

        c.call(count("before", "")).await.unwrap();
        let in_flight = {
            let c = Arc::clone(&c);
            let call = count("in-flight", "; sleep 300");
            tokio::spawn(async move { c.call(call).await })
        };
        // The call is running in the sandbox: its line is in the file.
        wait_for("the in-flight call to start", || {
            std::fs::read_to_string(&counter).is_ok_and(|s| s.contains("in-flight"))
        })
        .await;
        assert_eq!(c.health(), ControlHealth::Connected);

        proxy.cut();
        let err = in_flight.await.unwrap().unwrap_err();
        assert!(matches!(err, SandboxError::ConnectionLost(_)), "{err:?}");
        assert_eq!(c.health(), ControlHealth::Disconnected);
        assert_eq!(
            proxy.connects(),
            1,
            "nothing reconnects before the next call"
        );

        // The next call opens a new connection and runs once.
        c.call(count("after", "")).await.unwrap();
        assert_eq!(proxy.connects(), 2);
        assert_eq!(c.reconnects(), 1);
        assert_eq!(c.health(), ControlHealth::Connected);

        // The background process is the same one and still runs.
        let list: ProcessListResult = c
            .call(ToolCall::ProcessList(ProcessListParams {}))
            .await
            .unwrap()
            .try_into()
            .unwrap();
        let p = list
            .processes
            .iter()
            .find(|p| p.process_id == started.process_id)
            .expect("the background process is still listed");
        assert!(p.running, "{p:?}");
        assert_eq!(p.pid, started.pid);

        // One line per call: the lost call was not sent again, the next one ran once.
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap(),
            "before\nin-flight\nafter\n"
        );
        c.close().await;
    }

    #[tokio::test]
    async fn reconnect_fails_every_call_in_flight_and_never_resends() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let c = Arc::new(connect(&proxy, fast()).await);
        let calls: Vec<_> = (0..4)
            .map(|i| {
                let c = Arc::clone(&c);
                tokio::spawn(async move { c.call(bash(&format!("sleep:60000:{i}"))).await })
            })
            .collect();
        wait_for("the calls to reach the mock", || {
            mock.tool_calls.load(Ordering::SeqCst) == 4
        })
        .await;
        proxy.cut();
        for call in calls {
            let err = call.await.unwrap().unwrap_err();
            assert!(matches!(err, SandboxError::ConnectionLost(_)), "{err:?}");
        }
        assert_eq!(stdout(&c, "next").await, "next");
        // Four lost calls and the next one: five in all, none sent a second time.
        assert_eq!(mock.tool_calls.load(Ordering::SeqCst), 5);
        assert_eq!(c.reconnects(), 1);
    }

    #[tokio::test]
    async fn reconnect_is_shared_by_calls_that_wait_for_it() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let c = Arc::new(connect(&proxy, fast()).await);
        cut(&proxy, &c).await;
        let calls: Vec<_> = (0..8)
            .map(|i| {
                let c = Arc::clone(&c);
                tokio::spawn(async move { stdout(&c, &format!("call {i}")).await })
            })
            .collect();
        for (i, call) in calls.into_iter().enumerate() {
            assert_eq!(call.await.unwrap(), format!("call {i}"));
        }
        assert_eq!(c.reconnects(), 1);
        assert_eq!(proxy.connects(), 2);
        assert_eq!(mock.tool_calls.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn reconnect_backs_off_until_the_guest_answers_again() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let c = Arc::new(connect(&proxy, fast()).await);
        proxy.refuse(true);
        cut(&proxy, &c).await;
        let call = {
            let c = Arc::clone(&c);
            tokio::spawn(async move { stdout(&c, "late").await })
        };
        // Several refused attempts, 10 ms then 20 ms then 40 ms then 50 ms apart.
        wait_for("refused attempts", || proxy.connects() >= 4).await;
        assert!(!call.is_finished());
        proxy.refuse(false);
        assert_eq!(call.await.unwrap(), "late");
        assert_eq!(c.reconnects(), 1);
        assert_eq!(mock.tool_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reconnect_budget_spent_is_unavailable_and_the_next_call_tries_again() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let policy = mock_reconnect_policy(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_millis(500),
        );
        let c = Arc::new(connect(&proxy, policy).await);
        proxy.refuse(true);
        cut(&proxy, &c).await;

        // Two calls wait for one reconnect; both get its failure, after one budget.
        let started = Instant::now();
        let both: Vec<_> = (0..2)
            .map(|_| {
                let c = Arc::clone(&c);
                tokio::spawn(async move { c.call(bash("x")).await })
            })
            .collect();
        for call in both {
            let err = call.await.unwrap().unwrap_err();
            assert!(matches!(err, SandboxError::Unavailable(_)), "{err:?}");
        }
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(500), "{took:?}");
        assert!(
            took < Duration::from_millis(950),
            "one budget, not two: {took:?}"
        );
        assert_eq!(c.health(), ControlHealth::Unreachable);
        assert_eq!(mock.tool_calls.load(Ordering::SeqCst), 0, "nothing ran");

        proxy.refuse(false);
        assert_eq!(stdout(&c, "back").await, "back");
        assert_eq!(c.health(), ControlHealth::Connected);
        assert_eq!(c.reconnects(), 1);
    }

    #[tokio::test]
    async fn reconnect_to_a_restarted_crabd_is_refused_for_good() {
        let mock = MockCrabd::default();
        mock.set_start_id("first");
        let proxy = mock_proxy(&mock);
        let c = connect(&proxy, fast()).await;
        assert_eq!(stdout(&c, "one").await, "one");

        // Same daemon after a drop: accepted.
        cut(&proxy, &c).await;
        assert_eq!(stdout(&c, "two").await, "two");
        assert_eq!(c.reconnects(), 1);

        // Another daemon answers on the same address.
        mock.set_start_id("second");
        cut(&proxy, &c).await;
        let err = c.call(bash("three")).await.unwrap_err();
        assert!(
            matches!(&err, SandboxError::Unavailable(m) if m.contains("restarted")),
            "{err:?}"
        );
        assert_eq!(c.health(), ControlHealth::Restarted);
        let connects = proxy.connects();
        let err = c.call(bash("four")).await.unwrap_err();
        assert!(matches!(err, SandboxError::Unavailable(_)), "{err:?}");
        assert_eq!(proxy.connects(), connects, "no further attempt");
        assert_eq!(
            mock.tool_calls.load(Ordering::SeqCst),
            2,
            "nothing ran on it"
        );
        assert_eq!(c.reconnects(), 1);
    }

    #[tokio::test]
    async fn reconnect_skips_the_start_id_check_while_hello_has_none() {
        // What every real `crabd` answers until protocol 0.4: no start id at all.
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let c = connect(&proxy, ReconnectPolicy::default()).await;
        mock.set_start_id("only the mock's extractor reads this");
        cut(&proxy, &c).await;
        assert_eq!(stdout(&c, "ok").await, "ok");
        assert_eq!(c.health(), ControlHealth::Connected);
    }

    #[tokio::test]
    async fn reconnect_stops_after_close() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let c = connect(&proxy, fast()).await;
        c.close().await;
        let err = c.call(bash("x")).await.unwrap_err();
        assert!(matches!(err, SandboxError::Transport(_)), "{err:?}");
        assert_eq!(proxy.connects(), 1);
    }

    #[tokio::test]
    async fn reconnect_is_off_for_a_fixed_client() {
        let mock = MockCrabd::default();
        let proxy = mock_proxy(&mock);
        let ready = wait_ready(&proxy, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        let c = Arc::new(ControlClient::fixed(ready.client));
        assert!(!c.is_reconnecting());
        assert_eq!(stdout(&c, "up").await, "up");

        let in_flight = {
            let c = Arc::clone(&c);
            tokio::spawn(async move { c.call(bash("sleep:60000:x")).await })
        };
        wait_for("the call to reach the mock", || {
            mock.tool_calls.load(Ordering::SeqCst) == 2
        })
        .await;
        proxy.cut();
        // As before this client existed: a transport error, now and for every later call.
        let err = in_flight.await.unwrap().unwrap_err();
        assert!(matches!(err, SandboxError::Transport(_)), "{err:?}");
        let err = c.call(bash("later")).await.unwrap_err();
        assert!(matches!(err, SandboxError::Transport(_)), "{err:?}");
        assert_eq!(c.health(), ControlHealth::Disconnected);
        assert_eq!(proxy.connects(), 1);
        assert_eq!(c.reconnects(), 0);
    }

    #[test]
    fn reconnect_policy_defaults() {
        let p = ReconnectPolicy::default();
        assert_eq!(p.initial_backoff, Duration::from_millis(100));
        assert_eq!(p.max_backoff, Duration::from_secs(5));
        assert_eq!(p.budget, Duration::from_secs(30));
    }
}
