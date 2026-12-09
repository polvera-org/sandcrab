//! `sandcrab-agent acp --host-sandbox`: a session's tools run in this process, through the same
//! native tool code `crabd` runs (`sandcrab-guest`), on the machine this process runs on.
//!
//! **The caller owns isolation.** This is the second deliberate exception to invariant 2
//! (AGENTS.md §2): no `crabd`, no sandbox, no mount. It is for a host program that already
//! runs `sandcrab-agent` inside a sandbox of its own (a container, a per-run user), where a nested
//! sandbox cannot start. What this executor adds is hygiene inside that boundary, not a
//! boundary:
//!
//! - `_meta.sandcrab.readOnlyDirectories` holds for the file tools that change something
//!   (`file_write`, `file_edit`, `file_delete`, `file_move`, `upload`): a target inside a
//!   read-only directory, by its path or through a symlink, is `path_not_allowed`. `bash`
//!   and `process_start` can still write there; only the caller's isolation (a read-only
//!   mount) stops them.
//! - The model keys are not passed to `bash` and `process_start` children. They still sit
//!   in this process, whose environment the same user can read (`/proc/<pid>/environ`): a
//!   caller should hand this process a proxy token, not a real key.
//! - A cancelled `bash` stops its process group (SIGTERM, grace, SIGKILL) and returns what it
//!   printed with `"cancelled": true`; a descendant that left the group (`setsid`) is not
//!   stopped. Closing the executor ends every `process_start` program.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_guest::ToolContext;
use sandcrab_guest::context::normalize_lexical;
use sandcrab_guest::tools::exec::bash_cancellable;
use sandcrab_sdk::{ProtocolError, SandboxError, TOOL_NAMES, ToolCall, ToolError};
use serde_json::Value;

use super::server::SessionDirs;
use crate::engine::exec::{CancelToken, DEFAULT_CANCEL_GRACE, ExecutorInfo, ToolExecutor};

/// The `template` and `backend` a host-sandbox session reports (journal, `ready`).
pub const HOST_TEMPLATE: &str = "host";
pub const HOST_BACKEND: &str = "host-sandbox";

/// Most symlinks followed when a target is checked against the read-only directories.
const MAX_LINK_HOPS: usize = 40;

/// What the model reads in a cancelled `bash` result.
const CANCELLED_NOTE: &str = "interrupted by the user before it finished; the command and its \
    process group were stopped";

/// Runs a session's tools in this process. See the module docs.
pub struct LocalExecutor {
    ctx: ToolContext,
    /// Canonical directories the file tools must not change.
    read_only: Vec<PathBuf>,
    info: ExecutorInfo,
    closed: AtomicBool,
    /// Grace between `SIGTERM` and `SIGKILL` for a cancelled `bash`.
    pub cancel_grace: Duration,
}

impl std::fmt::Debug for LocalExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalExecutor")
            .field("cwd", &self.ctx.default_cwd)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

fn rendered(e: ProtocolError) -> Value {
    ToolError::from(SandboxError::Protocol(e)).to_json()
}

/// An LLM tool use as a typed call, or the error the model reads (the SDK's wording).
fn parse_call(name: &str, input: Value) -> Result<ToolCall, Value> {
    if !TOOL_NAMES.contains(&name) {
        return Err(ToolError {
            code: "unknown_tool".into(),
            message: format!(
                "unknown tool `{name}`; available tools: {}",
                TOOL_NAMES.join(", ")
            ),
            fatal: false,
        }
        .to_json());
    }
    ToolCall::from_method_params(name, input).map_err(|e| {
        let mut err = ToolError::from(SandboxError::Protocol(e.clone()));
        if let ProtocolError::InvalidParams(detail) = &e {
            err.message = format!("invalid input for `{name}`: {detail}");
        }
        err.to_json()
    })
}

/// `path` with its deepest existing ancestor made canonical and the rest appended: where a
/// write to `path` lands, through every symlink on the way but the last component's.
fn real_parent(path: &Path) -> PathBuf {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return path.to_path_buf();
    };
    let mut rest = vec![name.to_owned()];
    let mut dir = parent.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&dir) {
            let mut out = real;
            out.extend(rest.iter().rev());
            return out;
        }
        match (dir.parent(), dir.file_name()) {
            (Some(up), Some(n)) => {
                rest.push(n.to_owned());
                dir = up.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

impl LocalExecutor {
    /// The executor of one session: `dirs.cwd` is the default working directory, the
    /// read-only directories of `dirs` are kept, and `env_remove` names the variables that
    /// `bash` and `process_start` children do not inherit.
    #[must_use]
    pub fn new(session: &str, dirs: &SessionDirs, env_remove: Vec<String>) -> Self {
        let ctx = ToolContext::new(&dirs.cwd).with_env_remove(env_remove);
        let info = ExecutorInfo {
            id: format!("{HOST_BACKEND}-{session}"),
            template: HOST_TEMPLATE.into(),
            backend: HOST_BACKEND.into(),
            cwd: ctx.default_cwd.display().to_string(),
            ports: Vec::new(),
            spawn: Duration::ZERO,
        };
        Self {
            ctx,
            read_only: dirs
                .all
                .iter()
                .filter(|d| d.read_only)
                .map(|d| d.path.clone())
                .collect(),
            info,
            closed: AtomicBool::new(false),
            cancel_grace: DEFAULT_CANCEL_GRACE,
        }
    }

    /// The read-only directory `path` (as a tool resolves it) lies in, if any. `follow`:
    /// the call acts on what a symlink at `path` points to (a write), not on the link (a
    /// delete, a rename).
    fn read_only_dir_of(&self, path: &str, follow: bool) -> Option<&Path> {
        if self.read_only.is_empty() {
            return None;
        }
        let lexical = self.ctx.resolve_path(path);
        let mut seen = vec![lexical.clone()];
        let mut at = real_parent(&lexical);
        for _ in 0..MAX_LINK_HOPS {
            seen.push(at.clone());
            if !follow {
                break;
            }
            let Ok(target) = std::fs::read_link(&at) else {
                break;
            };
            let base = at.parent().map(Path::to_path_buf).unwrap_or_default();
            at = real_parent(&normalize_lexical(&base.join(target)));
        }
        self.read_only
            .iter()
            .find(|ro| seen.iter().any(|p| p.starts_with(ro)))
            .map(PathBuf::as_path)
    }

    /// `path_not_allowed` for a call that would change something in a read-only directory.
    fn refusal(&self, call: &ToolCall) -> Option<ProtocolError> {
        let targets: Vec<(&str, bool)> = match call {
            ToolCall::FileWrite(p) => vec![(&p.path, true)],
            ToolCall::FileEdit(p) => vec![(&p.path, true)],
            ToolCall::Upload(p) => vec![(&p.path, true)],
            ToolCall::FileDelete(p) => vec![(&p.path, false)],
            ToolCall::FileMove(p) => vec![(&p.from, false), (&p.to, false)],
            _ => return None,
        };
        targets.into_iter().find_map(|(path, follow)| {
            self.read_only_dir_of(path, follow).map(|ro| {
                ProtocolError::PathNotAllowed(format!(
                    "`{path}` is inside the read-only directory {}: `{}` cannot change it; \
                     write somewhere else (the working directory {})",
                    ro.display(),
                    call.name(),
                    self.ctx.default_cwd.display()
                ))
            })
        })
    }
}

#[async_trait]
impl ToolExecutor for LocalExecutor {
    async fn ready(&self) -> Result<ExecutorInfo, String> {
        Ok(self.info.clone())
    }

    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ToolError {
                code: "sandbox_unavailable".into(),
                message: "the session's tools were shut down".into(),
                fatal: true,
            });
        }
        let call = match parse_call(name, input) {
            Ok(call) => call,
            Err(rendered) => return Ok(rendered),
        };
        if let Some(e) = self.refusal(&call) {
            return Ok(rendered(e));
        }
        if let ToolCall::Bash(p) = call {
            return Ok(
                match bash_cancellable(&self.ctx, p, cancel.cancelled(), self.cancel_grace).await {
                    Ok(run) => {
                        let mut v = serde_json::to_value(run.result)
                            .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
                        if run.cancelled {
                            v["cancelled"] = Value::Bool(true);
                            v["note"] = Value::from(CANCELLED_NOTE);
                        }
                        v
                    }
                    Err(e) => rendered(e),
                },
            );
        }
        // Not interruptible, as in a sandbox: the call runs to its end.
        Ok(
            match sandcrab_guest::tools::dispatch(&self.ctx, call).await {
                Ok(result) => result.to_value(),
                Err(e) => rendered(e),
            },
        )
    }

    async fn close(&self) -> Result<Option<String>, String> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.ctx.processes.shutdown().await;
        }
        Ok(Some(self.info.id.clone()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::acp::server::plan_dirs;
    use crate::engine::exec::CancelSource;

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        exec: LocalExecutor,
    }

    /// `work` (the cwd) and `ro` (read-only) under one temporary root.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["work", "ro"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let s = |d: &str| root.join(d).display().to_string();
        let dirs = plan_dirs(&s("work"), &[s("ro")], &[s("ro")]).unwrap();
        let exec = LocalExecutor::new("s1", &dirs, Vec::new());
        Fixture {
            _tmp: tmp,
            root,
            exec,
        }
    }

    async fn run(exec: &LocalExecutor, name: &str, input: Value) -> Value {
        exec.dispatch(name, input, CancelToken::never())
            .await
            .unwrap()
    }

    fn code(v: &Value) -> &str {
        v["error"]["code"].as_str().unwrap_or("")
    }

    #[tokio::test]
    async fn file_tools_run_on_the_real_directory() {
        let f = fixture();
        let info = f.exec.ready().await.unwrap();
        assert_eq!(info.backend, HOST_BACKEND);
        assert_eq!(info.cwd, f.root.join("work").display().to_string());
        let w = run(
            &f.exec,
            "file_write",
            json!({"path": "a.txt", "content": "x\n"}),
        )
        .await;
        assert_eq!(code(&w), "", "{w}");
        assert_eq!(
            std::fs::read_to_string(f.root.join("work/a.txt")).unwrap(),
            "x\n"
        );
        let r = run(&f.exec, "file_read", json!({"path": "a.txt"})).await;
        assert!(r.to_string().contains('x'), "{r}");
        let e = run(&f.exec, "file_read", json!({"path": "nope.txt"})).await;
        assert_eq!(code(&e), "not_found", "{e}");
        let e = run(&f.exec, "rm_rf", json!({})).await;
        assert_eq!(code(&e), "unknown_tool");
        let e = run(&f.exec, "file_write", json!({"content": 1})).await;
        assert_eq!(code(&e), "invalid_params");
        assert!(
            e.to_string().contains("invalid input for `file_write`"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn changes_inside_a_read_only_directory_are_refused() {
        let f = fixture();
        let ro = f.root.join("ro");
        std::fs::write(ro.join("keep.txt"), "kept").unwrap();
        std::fs::write(f.root.join("work/mine.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&ro, f.root.join("work/dir-link")).unwrap();
        std::os::unix::fs::symlink(ro.join("keep.txt"), f.root.join("work/file-link")).unwrap();
        // A dangling link whose target would be created in the read-only directory.
        std::os::unix::fs::symlink(ro.join("new.txt"), f.root.join("work/dangling")).unwrap();
        let r = ro.display().to_string();
        let refused = [
            (
                "file_write",
                json!({"path": format!("{r}/x"), "content": ""}),
            ),
            ("file_write", json!({"path": "../ro/x", "content": ""})),
            ("file_write", json!({"path": "dir-link/x", "content": ""})),
            (
                "file_write",
                json!({"path": "dir-link/sub/deep/x", "content": ""}),
            ),
            ("file_write", json!({"path": "file-link", "content": ""})),
            ("file_write", json!({"path": "dangling", "content": ""})),
            (
                "file_edit",
                json!({"path": format!("{r}/keep.txt"), "old_string": "kept", "new_string": "x"}),
            ),
            (
                "upload",
                json!({"path": format!("{r}/u"), "content_base64": "eA=="}),
            ),
            ("file_delete", json!({"path": format!("{r}/keep.txt")})),
            ("file_delete", json!({"path": "dir-link/keep.txt"})),
            (
                "file_move",
                json!({"from": "mine.txt", "to": format!("{r}/mine.txt")}),
            ),
            (
                "file_move",
                json!({"from": format!("{r}/keep.txt"), "to": "k.txt"}),
            ),
            ("file_write", json!({"path": r.clone(), "content": ""})),
        ];
        for (name, input) in refused {
            let v = run(&f.exec, name, input.clone()).await;
            assert_eq!(code(&v), "path_not_allowed", "{name} {input}: {v}");
            assert!(v.to_string().contains("read-only directory"), "{v}");
        }
        let mut left: Vec<_> = std::fs::read_dir(&ro)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["keep.txt"]);
        assert_eq!(
            std::fs::read_to_string(ro.join("keep.txt")).unwrap(),
            "kept"
        );
        // Reading is fine, and so are changes to a link itself or outside.
        let v = run(&f.exec, "file_read", json!({"path": "dir-link/keep.txt"})).await;
        assert_eq!(code(&v), "", "{v}");
        let v = run(&f.exec, "file_delete", json!({"path": "file-link"})).await;
        assert_eq!(code(&v), "", "{v}");
        assert!(ro.join("keep.txt").exists());
        let v = run(
            &f.exec,
            "file_move",
            json!({"from": "dangling", "to": "moved-link"}),
        )
        .await;
        assert_eq!(code(&v), "", "{v}");
        let v = run(
            &f.exec,
            "file_write",
            json!({"path": "ro-but-not.txt", "content": ""}),
        )
        .await;
        assert_eq!(code(&v), "", "{v}");
    }

    #[tokio::test]
    async fn a_cancelled_bash_stops_and_says_so() {
        let f = fixture();
        let source = CancelSource::new();
        let token = source.token();
        let call = f
            .exec
            .dispatch("bash", json!({"command": "echo begun; sleep 300"}), token);
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            source.cancel();
        };
        let started = std::time::Instant::now();
        let (v, ()) = tokio::join!(call, cancel);
        let v = v.unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(v["cancelled"], true, "{v}");
        assert_eq!(v["stdout"], "begun\n");
        assert_eq!(v["exit_code"], Value::Null);
        assert!(v["note"].as_str().unwrap().contains("interrupted"));
        let v = run(&f.exec, "bash", json!({"command": "pwd; exit 3"})).await;
        assert_eq!(v["exit_code"], 3);
        assert_eq!(v["stdout"], format!("{}\n", f.root.join("work").display()));
        assert!(v.get("cancelled").is_none());
    }

    /// True while `pid` runs (exists and is not a zombie). `ps`, not `/proc`: macOS too.
    fn alive(pid: u64) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .is_ok_and(|o| {
                let stat = String::from_utf8_lossy(&o.stdout);
                o.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
            })
    }

    #[tokio::test]
    async fn close_ends_background_processes_and_later_calls() {
        let f = fixture();
        let v = run(&f.exec, "process_start", json!({"command": "sleep 300"})).await;
        let pid = v["pid"].as_u64().unwrap();
        assert!(alive(pid));
        assert_eq!(
            f.exec.close().await.unwrap().as_deref(),
            Some("host-sandbox-s1")
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while alive(pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(pid), "process_start program outlived close");
        let e = f
            .exec
            .dispatch("file_read", json!({"path": "x"}), CancelToken::never())
            .await
            .unwrap_err();
        assert!(e.fatal);
        // Idempotent.
        assert!(f.exec.close().await.is_ok());
    }

    #[tokio::test]
    async fn removed_variables_do_not_reach_commands() {
        // Cargo sets both for every test process.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let tmp = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap();
        let dirs = plan_dirs(&cwd.display().to_string(), &[], &[]).unwrap();
        let exec = LocalExecutor::new("s", &dirs, vec!["CARGO_MANIFEST_DIR".into()]);
        let echo = "echo \"${CARGO_MANIFEST_DIR-unset} ${CARGO_PKG_NAME-unset}\"";
        let v = run(&exec, "bash", json!({"command": echo})).await;
        assert_eq!(v["stdout"], "unset sandcrab-agent\n", "{v}");
    }
}
