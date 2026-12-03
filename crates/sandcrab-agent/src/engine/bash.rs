//! The agent's `bash`, run so that a cancelled turn can stop it.
//!
//! `crabd`'s `bash` tool call cannot be cancelled: the host can stop waiting for the answer,
//! but the command runs on in the sandbox until its own timeout. So the agent runs `bash`
//! through the process API of the same `crabd` instead (`process.open`: one supervised
//! program per connection, `process.cancel`: stop its whole tree and answer when nothing is
//! left). Still only `crabd`, still one protocol; no change to either.
//!
//! The result is the `bash` tool's result, field for field:
//!
//! - `bash -c <command>`, stdin `/dev/null`, cwd resolved against the sandbox's default cwd;
//! - the environment of `crabd` plus the call's `env`. `process.open` starts a program with
//!   exactly the environment it is given, so the agent asks for `crabd`'s once per sandbox
//!   (with the `bash` tool: `env -0`) and passes it along;
//! - the same timeout rule (default 120 s, at most 1 h), timed in the guest, then `SIGTERM`,
//!   500 ms, `SIGKILL`; `timed_out: true`, `exit_code: null`;
//! - at most 32 KiB per stream, head and tail kept, the same truncation marker;
//! - a missing working directory is `not_found`, with the tool's message.
//!
//! Differences, all on the strict side: when `bash` exits, everything it started is stopped,
//! not only its process group (a `setsid` child no longer survives the call; `process_start`
//! is the tool for programs that should stay); and the limits are the defaults of `crabd`,
//! not read from it (`crabd` has no switch for them today).
//!
//! On cancel the tree is asked to stop, given the grace, then forced, and the call returns
//! what the command had printed, with `"cancelled": true`. Dropping the call at any point
//! closes its connection, which stops the tree as well (`crabd` does that by itself).

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use sandcrab_sdk::protocol::limits::DEFAULT_BASH_TIMEOUT_MS;
use sandcrab_sdk::{
    BashParams, BashResult, Output, ProcessExit, ProcessOutcome, ProcessSpec, ProtocolError,
    Sandbox, SandboxError, SpawnTarget, StderrMode, ToolError,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use super::exec::CancelToken;

/// `crabd`'s `bash_max_timeout_ms`.
const MAX_TIMEOUT_MS: u64 = 60 * 60 * 1000;
/// `crabd`'s `bash_max_output_bytes`, per stream.
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
/// After a cancel was answered, how long the rest of the output may take to arrive.
const DRAIN_AFTER_CANCEL: Duration = Duration::from_secs(1);
const SIGTERM: i32 = 15;

/// What the model reads in a cancelled result.
const CANCELLED_NOTE: &str = "interrupted by the user before it finished; the command and \
    every process it started were stopped";
const UNCLEAN_NOTE: &str = "interrupted by the user before it finished; some of its processes \
    could not be confirmed stopped";

/// The environment of `crabd` in one sandbox, asked for once.
#[derive(Debug, Default)]
pub(crate) struct BaseEnv(OnceCell<BTreeMap<String, String>>);

impl BaseEnv {
    async fn get(&self, sb: &Sandbox) -> Result<&BTreeMap<String, String>, ToolError> {
        self.0.get_or_try_init(|| fetch_env(sb)).await
    }
}

fn tool_error(code: &str, message: impl Into<String>, fatal: bool) -> ToolError {
    ToolError {
        code: code.to_owned(),
        message: message.into(),
        fatal,
    }
}

async fn fetch_env(sb: &Sandbox) -> Result<BTreeMap<String, String>, ToolError> {
    let r = sb
        .bash_with(BashParams {
            command: "env -0".into(),
            cwd: Some("/".into()),
            env: BTreeMap::new(),
            timeout_ms: Some(10_000),
        })
        .await
        .map_err(ToolError::from)?;
    if r.exit_code != Some(0) || r.truncated {
        return Err(tool_error(
            "execution_failed",
            format!(
                "could not read the sandbox environment for `bash` (exit code {:?}, \
                 truncated: {})",
                r.exit_code, r.truncated
            ),
            false,
        ));
    }
    Ok(parse_env0(&r.stdout))
}

/// `env -0` output as a map, without what `bash` sets for itself at every start.
fn parse_env0(out: &str) -> BTreeMap<String, String> {
    out.split('\0')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !matches!(*k, "_" | "PWD" | "SHLVL"))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// `crabd`'s path rule: relative paths join the default cwd; `.` and `..` fold lexically.
fn resolve(default_cwd: &Path, path: Option<&str>) -> PathBuf {
    let joined = path.map_or_else(|| default_cwd.to_path_buf(), |p| default_cwd.join(p));
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// A recoverable error, rendered for the model; a fatal one stays an error.
fn render(e: ToolError) -> Result<Value, ToolError> {
    if e.fatal { Err(e) } else { Ok(e.to_json()) }
}

fn protocol(e: ProtocolError) -> Result<Value, ToolError> {
    render(ToolError::from(SandboxError::Protocol(e)))
}

/// The `bash` tool's errors for a program or a working directory that cannot be used.
fn spawn_failed(errno: &str, what: SpawnTarget, cwd: &Path) -> ProtocolError {
    let cwd = cwd.display();
    match (what, errno) {
        (SpawnTarget::Cwd, "ENOENT") => ProtocolError::NotFound(format!(
            "working directory {cwd} does not exist; create it first or pass an existing `cwd`"
        )),
        (SpawnTarget::Cwd, "ENOTDIR") => ProtocolError::ExecutionFailed(format!(
            "working directory {cwd} is not a directory; pass a directory as `cwd`"
        )),
        (SpawnTarget::Cwd, _) => {
            ProtocolError::ExecutionFailed(format!("cannot use working directory {cwd}: {errno}"))
        }
        (SpawnTarget::Program, _) => {
            ProtocolError::ExecutionFailed(format!("failed to start `bash -c`: {errno}"))
        }
    }
}

/// Run one `bash` call. See the module docs.
pub(crate) async fn run(
    sb: &Sandbox,
    base: &BaseEnv,
    input: Value,
    cancel: &CancelToken,
    grace: Duration,
) -> Result<Value, ToolError> {
    // Input the tool would refuse: let it say so (nothing runs).
    let Ok(p) = serde_json::from_value::<BashParams>(input.clone()) else {
        return sb.tool_dispatch("bash", input).await;
    };
    let mut env = match base.get(sb).await {
        Ok(env) => env.clone(),
        Err(e) => return render(e),
    };
    env.extend(p.env);
    let cwd = resolve(sb.default_cwd(), p.cwd.as_deref());
    let timeout_ms = p
        .timeout_ms
        .unwrap_or(DEFAULT_BASH_TIMEOUT_MS)
        .clamp(1, MAX_TIMEOUT_MS);
    let mut spec = ProcessSpec::new(["bash", "-c", p.command.as_str()])
        .cwd(cwd.display().to_string())
        .stderr(StderrMode::Stream)
        .timeout(Duration::from_millis(timeout_ms));
    spec.env = env;

    let started = Instant::now();
    // Dropped with this future: the connection closes and `crabd` stops the tree.
    let (process, mut output) = match sb.spawn(spec) {
        Ok(started) => started,
        Err(e) => return render(ToolError::from(e)),
    };
    let mut out = HeadTail::new(MAX_OUTPUT_BYTES);
    let mut err = HeadTail::new(MAX_OUTPUT_BYTES);
    let mut keep = |chunk: Output| match chunk {
        Output::Stdout(d) => out.push(&d),
        Output::Stderr(d) => err.push(&d),
    };
    let mut asked = None;
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // Answers when nothing of the tree is left (or it could not be asked).
                asked = Some(process.cancel(Some(grace)).await);
                break;
            }
            chunk = output.next() => match chunk {
                Some(chunk) => keep(chunk),
                None => break,
            },
        }
    }
    let outcome = if asked.is_some() {
        // What was already on its way; the stream ends with the exit.
        while let Ok(Some(chunk)) = tokio::time::timeout(DRAIN_AFTER_CANCEL, output.next()).await {
            keep(chunk);
        }
        process.try_exit()
    } else {
        Some(process.exit().await)
    };

    // How it ended: the exit record if there is one, and whether a cancel ended it (with
    // whether the tree is known to be gone).
    let (exit, cancelled, timed_out) = match outcome {
        Some(ProcessOutcome::Cancelled(exit)) => {
            let clean = exit.as_ref().is_none_or(|e| e.tree_clean);
            (exit, Some(clean), false)
        }
        // The cancel was asked and the exit did not arrive in time (or the ask failed).
        None => (None, Some(asked.is_some_and(|a| a.tree_clean)), false),
        Some(ProcessOutcome::TimedOut(e)) => (Some(e), None, true),
        Some(ProcessOutcome::Exited(e) | ProcessOutcome::Overflow(e)) => (Some(e), None, false),
        Some(ProcessOutcome::SpawnFailed { errno, what }) => {
            return protocol(spawn_failed(&errno, what, &cwd));
        }
        Some(ProcessOutcome::Rejected(e)) => return render(ToolError::from(e)),
        Some(ProcessOutcome::Unavailable(_) | ProcessOutcome::Lost(_)) if sb.is_destroyed() => {
            return Err(tool_error(
                "sandbox_unavailable",
                "the sandbox has been destroyed",
                true,
            ));
        }
        Some(ProcessOutcome::Unavailable(m)) => {
            return Err(tool_error("transport_error", m, true));
        }
        // The sandbox may be fine; the next call finds out.
        Some(ProcessOutcome::Lost(m)) => {
            return render(tool_error(
                "transport_error",
                format!(
                    "the connection to the command was lost before it ended ({m}); it may \
                     have run in part"
                ),
                false,
            ));
        }
    };
    let (stdout, t1) = out.render();
    let (stderr, t2) = err.render();
    let host_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let exit: Option<&ProcessExit> = exit.as_ref();
    // Stopped by a timeout or a cancel: no exit code, and the signal that was sent if the
    // leader ended some other way (as the `bash` tool reports a timeout).
    let stopped = timed_out || cancelled.is_some();
    let result = BashResult {
        exit_code: exit.and_then(|e| e.code).filter(|_| !stopped),
        signal: match exit.and_then(|e| e.signal) {
            None if stopped => Some(SIGTERM),
            signal => signal,
        },
        stdout,
        stderr,
        truncated: t1 || t2,
        timed_out,
        duration_ms: exit.map_or(host_ms, |e| e.duration_ms),
    };
    let mut v = serde_json::to_value(result).unwrap_or_else(|_| json!({}));
    if let Some(clean) = cancelled {
        v["cancelled"] = Value::Bool(true);
        v["note"] = Value::from(if clean { CANCELLED_NOTE } else { UNCLEAN_NOTE });
    }
    Ok(v)
}

/// Bounded capture, as in `crabd`'s `bash`: the first half of `max` bytes plus a rolling
/// window of the last half. Memory never exceeds `max` whatever the stream's length.
#[derive(Debug)]
struct HeadTail {
    head: Vec<u8>,
    head_cap: usize,
    tail: VecDeque<u8>,
    tail_cap: usize,
    total: u64,
}

impl HeadTail {
    fn new(max: usize) -> Self {
        let head_cap = max / 2;
        Self {
            head: Vec::new(),
            head_cap,
            tail: VecDeque::new(),
            tail_cap: max - head_cap,
            total: 0,
        }
    }

    fn push(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        let room = self.head_cap - self.head.len();
        if room > 0 {
            let n = room.min(data.len());
            self.head.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        if self.tail_cap == 0 || data.is_empty() {
            return;
        }
        if data.len() >= self.tail_cap {
            self.tail.clear();
            self.tail.extend(&data[data.len() - self.tail_cap..]);
        } else {
            let overflow = (self.tail.len() + data.len()).saturating_sub(self.tail_cap);
            self.tail.drain(..overflow);
            self.tail.extend(data);
        }
    }

    /// Lossy UTF-8 text and whether anything was dropped.
    fn render(&self) -> (String, bool) {
        let kept = (self.head.len() + self.tail.len()) as u64;
        let dropped = self.total - kept;
        let mut s = String::from_utf8_lossy(&self.head).into_owned();
        if dropped > 0 {
            s.push_str(&format!("\n[... {dropped} bytes truncated ...]\n"));
        }
        let (a, b) = self.tail.as_slices();
        if b.is_empty() {
            s.push_str(&String::from_utf8_lossy(a));
        } else {
            s.push_str(&String::from_utf8_lossy(&[a, b].concat()));
        }
        (s, dropped > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_matches_the_guest_format() {
        let mut h = HeadTail::new(10);
        h.push(b"abc");
        h.push(b"def");
        assert_eq!(h.render(), ("abcdef".to_owned(), false));
        let mut h = HeadTail::new(10);
        for c in b'a'..=b'z' {
            h.push(&[c]);
        }
        assert_eq!(
            h.render(),
            (
                "abcde\n[... 16 bytes truncated ...]\nvwxyz".to_owned(),
                true
            )
        );
    }

    #[test]
    fn the_base_environment_leaves_out_what_bash_sets_itself() {
        let env = parse_env0(
            "PATH=/usr/bin\0HOME=/home/dev\0_=/usr/bin/env\0PWD=/\0SHLVL=1\0A=b=c\0MULTI=x\ny\0",
        );
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(keys, ["A", "HOME", "MULTI", "PATH"]);
        assert_eq!(env["A"], "b=c");
        assert_eq!(env["MULTI"], "x\ny");
    }

    #[test]
    fn cwd_resolves_like_the_guest() {
        let d = Path::new("/workspace");
        assert_eq!(resolve(d, None), Path::new("/workspace"));
        assert_eq!(resolve(d, Some("")), Path::new("/workspace"));
        assert_eq!(resolve(d, Some("src/./x")), Path::new("/workspace/src/x"));
        assert_eq!(resolve(d, Some("../tmp")), Path::new("/tmp"));
        assert_eq!(resolve(d, Some("/../etc")), Path::new("/etc"));
    }

    #[test]
    fn spawn_failures_read_like_the_bash_tool() {
        let cwd = Path::new("/nope");
        let e = spawn_failed("ENOENT", SpawnTarget::Cwd, cwd);
        assert!(matches!(&e, ProtocolError::NotFound(m) if m.contains("/nope does not exist")));
        let v = protocol(e).unwrap();
        assert_eq!(v["error"]["code"], "not_found");
        let e = spawn_failed("ENOENT", SpawnTarget::Program, cwd);
        assert!(matches!(e, ProtocolError::ExecutionFailed(_)));
    }
}
