//! Asking the client before a tool call runs: a [`ToolExecutor`] in front of the real one.
//!
//! The engine does not know about permissions. It hands every call the model makes to
//! [`ToolExecutor::dispatch_call`]; [`PermissionExecutor`] asks the [`Gate`] first and
//! answers a refused call with an error result the model can read, without running it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_sdk::ToolError;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::conn::{Conn, RequestError};
use super::map::{self, McpNames, Mode};
use crate::engine::{CancelToken, ExecutorInfo, IdleStop, ToolCallRef, ToolExecutor};

/// How long a call waits for its own `tool_call` update to be written before it asks
/// anyway (it is written by another task, a moment after the engine starts the call).
const ANNOUNCE_WAIT: Duration = Duration::from_secs(10);

/// The session's current mode, shared by the request handlers and the gate.
#[derive(Debug, Clone, Default)]
pub struct ModeCell(Arc<AtomicU8>);

impl ModeCell {
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        let me = Self::default();
        me.set(mode);
        me
    }

    #[must_use]
    pub fn get(&self) -> Mode {
        match self.0.load(Ordering::Relaxed) {
            1 => Mode::Auto,
            _ => Mode::Ask,
        }
    }

    pub fn set(&self, mode: Mode) {
        let v = match mode {
            Mode::Ask => 0,
            Mode::Auto => 1,
        };
        self.0.store(v, Ordering::Relaxed);
    }
}

/// Tool calls whose `tool_call` update has been written. A permission request names a call
/// the client has already been told about.
#[derive(Debug, Default)]
pub struct Announced {
    seen: Mutex<HashSet<String>>,
    changed: Notify,
}

impl Announced {
    pub fn insert(&self, id: &str) {
        self.seen.lock().expect("lock").insert(id.to_owned());
        self.changed.notify_waiters();
    }

    /// Forget `id` (its call is over).
    pub fn remove(&self, id: &str) {
        self.seen.lock().expect("lock").remove(id);
    }

    /// Resolves once `id` was inserted.
    pub async fn wait(&self, id: &str) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Registered before the check: an insert in between is not missed.
            changed.as_mut().enable();
            if self.seen.lock().expect("lock").contains(id) {
                return;
            }
            changed.await;
        }
    }
}

/// What the client decided about one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    AllowOnce,
    /// Allow this call and every later call of the same tool in this session.
    AllowAlways,
    Reject,
    /// The turn was cancelled before the user answered.
    Cancelled,
}

pub const ALLOW_ONCE: &str = "allow_once";
pub const ALLOW_ALWAYS: &str = "allow_always";
pub const REJECT_ONCE: &str = "reject_once";

/// The options of every permission request. `shown` names the tool for the user: the
/// built-in tool's name, or `<server>: <tool>` of an MCP tool as its server lists it (not
/// the name the model uses, which is a reduced form of it). The lasting option says what
/// it covers: every later call of that tool, whatever its input (for `bash`, every
/// command).
#[must_use]
pub fn permission_options(shown: &str) -> Value {
    json!([
        {"optionId": ALLOW_ONCE, "name": "Allow", "kind": "allow_once"},
        {
            "optionId": ALLOW_ALWAYS,
            "name": format!("Always allow every call of {shown} in this session"),
            "kind": "allow_always",
        },
        {"optionId": REJECT_ONCE, "name": "Reject", "kind": "reject_once"},
    ])
}

/// Read the answer to a permission request. Anything that is not a clear "allow" is a
/// refusal: an unknown option, a missing outcome, another shape.
#[must_use]
pub fn verdict(result: &Value) -> Verdict {
    let outcome = &result["outcome"];
    match outcome["outcome"].as_str() {
        Some("selected") => match outcome["optionId"].as_str() {
            Some(ALLOW_ONCE) => Verdict::AllowOnce,
            Some(ALLOW_ALWAYS) => Verdict::AllowAlways,
            _ => Verdict::Reject,
        },
        Some("cancelled") => Verdict::Cancelled,
        _ => Verdict::Reject,
    }
}

/// The error result of a call that was not run, for the model.
#[must_use]
pub fn refusal(message: &str) -> Value {
    json!({"error": {"code": "permission_denied", "message": message}})
}

/// Decides, per tool call, whether it runs: by the session's mode, and in [`Mode::Ask`] by
/// asking the client with `session/request_permission`.
#[derive(Debug)]
pub struct Gate {
    conn: Conn,
    session: String,
    cwd: String,
    mode: ModeCell,
    announced: Arc<Announced>,
    /// How long the client has to answer a request; after that the call is refused.
    timeout: Duration,
    /// Tools the user allowed for the rest of the session.
    always: Mutex<HashSet<String>>,
    names: McpNames,
}

impl Gate {
    #[must_use]
    pub fn new(
        conn: Conn,
        session: impl Into<String>,
        cwd: impl Into<String>,
        mode: ModeCell,
        timeout: Duration,
    ) -> Self {
        Self {
            conn,
            session: session.into(),
            cwd: cwd.into(),
            mode,
            announced: Arc::default(),
            timeout,
            always: Mutex::default(),
            names: McpNames::default(),
        }
    }

    /// The real names of the session's MCP tools, for the `toolCall` of a request.
    #[must_use]
    pub fn with_mcp_names(mut self, names: McpNames) -> Self {
        self.names = names;
        self
    }

    #[must_use]
    pub fn announced(&self) -> &Arc<Announced> {
        &self.announced
    }

    /// Would a call of `tool` wait for the client's answer right now?
    #[must_use]
    pub fn asks(&self, tool: &str) -> bool {
        map::asks_permission(self.mode.get(), tool)
            && !self.always.lock().expect("lock").contains(tool)
    }

    /// `Ok` when the call may run, `Err` with the result to give the model when not.
    pub async fn decide(&self, id: &str, tool: &str, input: &Value) -> Result<(), Value> {
        if !self.asks(tool) {
            return Ok(());
        }
        // The client is told about the call before it is asked about it.
        let _ = tokio::time::timeout(ANNOUNCE_WAIT, self.announced.wait(id)).await;
        let call = map::tool_call_fields(id, tool, input, &self.cwd, &self.names);
        let title = call["title"].as_str().unwrap_or(tool).to_owned();
        let params = json!({
            "sessionId": self.session,
            "toolCall": call,
            "options": permission_options(&match self.names.parts(tool) {
                Some((server, name)) => format!("{server}: {name}"),
                None => tool.to_owned(),
            }),
        });
        let answer = self
            .conn
            .request("session/request_permission", params, self.timeout)
            .await;
        let why = match answer {
            Ok(result) => match verdict(&result) {
                Verdict::AllowOnce => None,
                Verdict::AllowAlways => {
                    self.always.lock().expect("lock").insert(tool.to_owned());
                    None
                }
                Verdict::Reject => Some(format!(
                    "The user refused this tool call ({title}), so it was not run. Do not try \
                     it again as it is; take another approach or ask how to proceed."
                )),
                Verdict::Cancelled => Some(
                    "The permission request was cancelled, so the tool call was not run.".into(),
                ),
            },
            Err(RequestError::Timeout) => Some(format!(
                "Nobody answered the permission request within {} s, so the tool call was \
                 not run.",
                self.timeout.as_secs()
            )),
            Err(RequestError::Rpc(e)) => Some(format!(
                "The client could not answer the permission request ({}), so the tool call \
                 was not run.",
                e.message
            )),
            Err(RequestError::Closed) => {
                Some("The client is gone, so the tool call was not run.".into())
            }
        };
        match why {
            None => {
                self.conn
                    .update(&self.session, map::tool_status(id, "in_progress"));
                Ok(())
            }
            Some(message) => Err(refusal(&message)),
        }
    }
}

/// Runs the model's tool calls through the [`Gate`], then through `inner`.
pub struct PermissionExecutor {
    inner: Arc<dyn ToolExecutor>,
    gate: Arc<Gate>,
}

impl std::fmt::Debug for PermissionExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionExecutor")
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

impl PermissionExecutor {
    #[must_use]
    pub fn new(inner: Arc<dyn ToolExecutor>, gate: Arc<Gate>) -> Self {
        Self { inner, gate }
    }
}

#[async_trait]
impl ToolExecutor for PermissionExecutor {
    async fn ready(&self) -> Result<ExecutorInfo, String> {
        self.inner.ready().await
    }

    /// The engine's own calls (never the model's): not asked about.
    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        self.inner.dispatch(name, input, cancel).await
    }

    /// A turn that is cancelled while the client is being asked stops waiting for the
    /// answer: the call is not run, and says so.
    async fn dispatch_call(
        &self,
        call: ToolCallRef<'_>,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        let decided = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let mut not_run = refusal(
                    "The turn was cancelled before the permission request was answered, so \
                     the tool call was not run.",
                );
                not_run["cancelled"] = json!(true);
                return Ok(not_run);
            }
            d = self.gate.decide(call.id, call.name, &input) => d,
        };
        if let Err(refused) = decided {
            return Ok(refused);
        }
        self.inner.dispatch_call(call, input, cancel).await
    }

    async fn close(&self) -> Result<Option<String>, String> {
        self.inner.close().await
    }

    fn is_lazy(&self) -> bool {
        self.inner.is_lazy()
    }

    fn needs_sandbox(&self, name: &str) -> bool {
        self.inner.needs_sandbox(name)
    }

    async fn stop_idle(&self) -> Result<IdleStop, String> {
        self.inner.stop_idle().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::exec::fake::FakeExecutor;

    fn gate(
        mode: Mode,
        timeout: Duration,
    ) -> (Arc<Gate>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        let (conn, out) = Conn::new();
        let g = Gate::new(conn, "s1", "/w", ModeCell::new(mode), timeout);
        (Arc::new(g), out)
    }

    #[test]
    fn answers_are_read_strictly() {
        let sel = |id: &str| json!({"outcome": {"outcome": "selected", "optionId": id}});
        assert_eq!(verdict(&sel("allow_once")), Verdict::AllowOnce);
        assert_eq!(verdict(&sel("allow_always")), Verdict::AllowAlways);
        assert_eq!(verdict(&sel("reject_once")), Verdict::Reject);
        assert_eq!(verdict(&sel("something-else")), Verdict::Reject);
        assert_eq!(
            verdict(&json!({"outcome": {"outcome": "cancelled"}})),
            Verdict::Cancelled
        );
        assert_eq!(verdict(&json!({})), Verdict::Reject);
        assert_eq!(verdict(&json!({"outcome": "selected"})), Verdict::Reject);
        assert_eq!(verdict(&Value::Null), Verdict::Reject);
        let kinds: Vec<String> = permission_options("bash")
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);
    }

    /// The gate changes nothing about where calls run or when the sandbox lives (#72).
    #[tokio::test]
    async fn the_gate_passes_the_sandbox_life_on() {
        let (g, _out) = gate(Mode::Auto, Duration::from_secs(5));
        let inner = Arc::new(FakeExecutor::lazy().host_tool("mcp__app__x"));
        let pe = PermissionExecutor::new(inner.clone(), g);
        assert!(pe.is_lazy());
        assert!(!pe.needs_sandbox("mcp__app__x"));
        assert!(pe.needs_sandbox("bash"));
        pe.ready().await.unwrap();
        assert_eq!(
            pe.stop_idle().await,
            Ok(IdleStop::Stopped("fake-sandbox-1".into()))
        );
        assert_eq!(inner.stops(), 1);
    }

    #[tokio::test]
    async fn read_only_tools_and_auto_mode_never_ask() {
        let (g, mut out) = gate(Mode::Ask, Duration::from_secs(5));
        g.decide("t1", "file_read", &json!({"path": "a"}))
            .await
            .unwrap();
        g.decide("t2", "grep", &json!({"pattern": "x"}))
            .await
            .unwrap();
        assert!(out.try_recv().is_err(), "nothing was sent");
        let (g, mut out) = gate(Mode::Auto, Duration::from_secs(5));
        g.decide("t1", "bash", &json!({"command": "rm -rf x"}))
            .await
            .unwrap();
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_mutating_call_waits_for_its_announcement_then_for_the_answer() {
        let (g, mut out) = gate(Mode::Ask, Duration::from_secs(5));
        let exec = Arc::new(FakeExecutor::new());
        let pe = PermissionExecutor::new(exec.clone(), g.clone());
        let run = tokio::spawn(async move {
            let call = ToolCallRef {
                id: "t1",
                name: "bash",
            };
            pe.dispatch_call(call, json!({"command": "touch x"}), CancelToken::never())
                .await
        });
        // Not asked before the call is announced.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(out.try_recv().is_err());
        g.announced().insert("t1");
        let req = out.recv().await.unwrap();
        assert_eq!(req["method"], "session/request_permission");
        assert_eq!(req["params"]["sessionId"], "s1");
        assert_eq!(req["params"]["toolCall"]["toolCallId"], "t1");
        assert_eq!(req["params"]["toolCall"]["kind"], "execute");
        assert_eq!(req["params"]["toolCall"]["title"], "touch x");
        assert_eq!(req["params"]["toolCall"]["rawInput"]["command"], "touch x");
        assert!(exec.calls().is_empty(), "not run before the answer");
        let answer = json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}});
        assert!(g.conn.resolve(&req["id"], Ok(answer)));
        let result = run.await.unwrap().unwrap();
        assert_eq!(result["stdout"], "touch x");
        assert_eq!(exec.calls().len(), 1);
        let update = out.recv().await.unwrap();
        assert_eq!(update["params"]["update"]["status"], "in_progress");
        assert_eq!(update["params"]["update"]["toolCallId"], "t1");
    }

    #[tokio::test]
    async fn a_cancelled_turn_stops_waiting_for_the_answer() {
        let (g, mut out) = gate(Mode::Ask, Duration::from_secs(60));
        let exec = Arc::new(FakeExecutor::new());
        let pe = PermissionExecutor::new(exec.clone(), g.clone());
        g.announced().insert("t1");
        let source = crate::engine::CancelSource::new();
        let token = source.token();
        let run = tokio::spawn(async move {
            let call = ToolCallRef {
                id: "t1",
                name: "bash",
            };
            pe.dispatch_call(call, json!({"command": "touch x"}), token)
                .await
        });
        let req = out.recv().await.unwrap();
        assert_eq!(req["method"], "session/request_permission");
        source.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("the call returns without an answer")
            .unwrap()
            .unwrap();
        assert_eq!(result["cancelled"], true);
        assert_eq!(result["error"]["code"], "permission_denied");
        assert!(exec.calls().is_empty(), "not run");
    }

    async fn answer_next(
        g: &Arc<Gate>,
        out: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
        result: Result<Value, super::super::rpc::RpcError>,
    ) {
        let req = out.recv().await.unwrap();
        assert_eq!(req["method"], "session/request_permission");
        assert!(g.conn.resolve(&req["id"], result));
    }

    #[tokio::test]
    async fn refusals_do_not_run_the_tool_and_tell_the_model() {
        let (g, mut out) = gate(Mode::Ask, Duration::from_millis(200));
        let exec = Arc::new(FakeExecutor::new());
        let pe = Arc::new(PermissionExecutor::new(exec.clone(), g.clone()));
        let input = json!({"path": "a", "content": "x"});
        let ask = |id: &'static str| {
            let (pe, input) = (pe.clone(), input.clone());
            g.announced().insert(id);
            tokio::spawn(async move {
                let call = ToolCallRef {
                    id,
                    name: "file_write",
                };
                pe.dispatch_call(call, input, CancelToken::never())
                    .await
                    .unwrap()
            })
        };
        let sel = |id: &str| Ok(json!({"outcome": {"outcome": "selected", "optionId": id}}));

        let run = ask("r1");
        answer_next(&g, &mut out, sel("reject_once")).await;
        let r = run.await.unwrap();
        assert_eq!(r["error"]["code"], "permission_denied");
        assert!(r["error"]["message"].as_str().unwrap().contains("refused"));

        let run = ask("r2");
        answer_next(
            &g,
            &mut out,
            Ok(json!({"outcome": {"outcome": "cancelled"}})),
        )
        .await;
        assert!(
            run.await.unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );

        let run = ask("r3");
        let err = super::super::rpc::RpcError::method_not_found("session/request_permission");
        answer_next(&g, &mut out, Err(err)).await;
        assert!(
            run.await.unwrap()["error"]["message"]
                .as_str()
                .unwrap()
                .contains("could not answer")
        );

        // Nobody answers: the wait is bounded.
        let run = ask("r4");
        let r = run.await.unwrap();
        assert!(
            r["error"]["message"].as_str().unwrap().contains("within"),
            "{r}"
        );
        assert!(exec.calls().is_empty(), "no refused call ran");

        // "Always" covers later calls of that tool, and only of that tool.
        let _ = out.recv().await;
        let run = ask("a1");
        answer_next(&g, &mut out, sel("allow_always")).await;
        assert!(
            run.await.unwrap().get("error").is_some(),
            "the fake has no file_write"
        );
        assert_eq!(exec.calls().len(), 1);
        assert!(!g.asks("file_write") && g.asks("bash"));
        let _ = out.recv().await; // in_progress of a1
        let run = ask("a2");
        run.await.unwrap();
        assert_eq!(exec.calls().len(), 2);
        assert!(out.try_recv().is_err(), "the second call did not ask");
    }
}
