//! [`Sandbox`]: typed helpers for every tool in the catalog.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sandcrab_core::{
    AsyncStream, BackendKind, DestroyOptions, ForwardTarget, PublishedPort, Result, SandboxError,
    SandboxId, SandboxInfo, SyncOutOptions, SyncReport, TimingMarks,
};
use sandcrab_protocol::{
    BashParams, BashResult, DownloadParams, DownloadResult, FileDeleteParams, FileDeleteResult,
    FileEditParams, FileEditResult, FileIdentity, FileMoveParams, FileMoveResult, FileReadParams,
    FileReadResult, FileWriteParams, FileWriteResult, ForwardPortStats, GlobParams, GlobResult,
    GrepParams, GrepResult, HelloResult, KillSignal, ListDirParams, ListDirResult,
    ProcessKillParams, ProcessKillResult, ProcessListParams, ProcessListResult, ProcessPollParams,
    ProcessPollResult, ProcessStartParams, ProcessStartResult, ProcessStdinParams,
    ProcessStdinResult, ProtocolError, ToolCall, ToolDefinition, ToolResult, UploadParams,
    UploadResult, tool_definitions,
};

use crate::forward::FnTarget;
use crate::process::{ExecOutput, OutputStream, Process, ProcessSpec};

/// A live sandbox. Every tool runs inside it via `crabd`; relative paths resolve against
/// the sandbox's default working directory.
///
/// Not `Clone`: wrap it in an `Arc` to share. Call [`Sandbox::destroy`] when done — see the
/// crate docs for what happens on drop.
pub struct Sandbox {
    inner: sandcrab_core::Sandbox,
    detached: bool,
    hooks: BackendHooks,
}

/// What a backend must hear from the SDK, because core does not tell it. One field per
/// backend that needs it; empty for the others.
#[derive(Clone, Default)]
pub(crate) struct BackendHooks {
    /// The provider session must be extended before a TTL is.
    #[cfg(feature = "vercel")]
    pub(crate) vercel: Option<sandcrab_backend_vercel::VercelBackend>,
}

impl BackendHooks {
    /// Change the TTL of `sandbox`: the backend first, where it has a lifetime of its own to
    /// extend, then the manager. When the backend refuses, the old TTL stays.
    // Without a backend that has a hook, nothing here awaits.
    #[allow(clippy::unused_async)]
    pub(crate) async fn set_ttl(
        &self,
        sandbox: &sandcrab_core::Sandbox,
        ttl: Option<Duration>,
    ) -> Result<()> {
        // A zero TTL is core's to refuse, and a destroyed sandbox core's to report, before
        // the backend is asked for anything.
        if ttl.is_some_and(|d| d.is_zero()) || sandbox.is_destroyed() {
            return sandbox.set_ttl(ttl);
        }
        #[cfg(feature = "vercel")]
        if let Some(vercel) = &self.vercel {
            vercel.set_ttl(sandbox.id(), ttl).await?;
        }
        sandbox.set_ttl(ttl)
    }
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.detached || self.inner.is_destroyed() {
            return;
        }
        tracing::warn!(
            id = %self.inner.id(),
            "Sandbox dropped without destroy(); destroying it in the background \
             (falls back to the TTL reaper if no tokio runtime is available)"
        );
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let inner = self.inner.clone();
            rt.spawn(async move {
                if let Err(e) = inner.destroy().await {
                    tracing::warn!(id = %inner.id(), error = %e, "background destroy failed");
                }
            });
        }
    }
}

impl Sandbox {
    pub(crate) fn new(inner: sandcrab_core::Sandbox) -> Self {
        Self {
            inner,
            detached: false,
            hooks: BackendHooks::default(),
        }
    }

    /// A handle to a sandbox somebody else owns: dropping it does nothing.
    pub(crate) fn borrowed(inner: sandcrab_core::Sandbox) -> Self {
        Self {
            inner,
            detached: true,
            hooks: BackendHooks::default(),
        }
    }

    pub(crate) fn with_hooks(mut self, hooks: BackendHooks) -> Self {
        self.hooks = hooks;
        self
    }

    #[must_use]
    pub fn id(&self) -> SandboxId {
        self.inner.id()
    }

    #[must_use]
    pub fn template(&self) -> &str {
        self.inner.template()
    }

    #[must_use]
    pub fn backend(&self) -> BackendKind {
        self.inner.backend()
    }

    /// Default working directory inside the sandbox.
    #[must_use]
    pub fn default_cwd(&self) -> &Path {
        self.inner.default_cwd()
    }

    /// Guest ports published on host loopback (`SandboxConfig::port`).
    #[must_use]
    pub fn published_ports(&self) -> &[PublishedPort] {
        self.inner.published_ports()
    }

    /// Host address for a published guest port.
    #[must_use]
    pub fn host_addr(&self, guest_port: u16) -> Option<std::net::SocketAddr> {
        self.published_ports()
            .iter()
            .find(|p| p.guest == guest_port)
            .map(|p| p.host)
    }

    /// Lifecycle timing marks so far (spawn→ready, first call, teardown).
    #[must_use]
    pub fn timings(&self) -> TimingMarks {
        self.inner.timings().snapshot()
    }

    /// `crabd`'s handshake reply (version, tools, default cwd).
    #[must_use]
    pub fn hello(&self) -> &HelloResult {
        self.inner.hello()
    }

    #[must_use]
    pub fn info(&self) -> SandboxInfo {
        self.inner.info()
    }

    #[must_use]
    pub fn is_destroyed(&self) -> bool {
        self.inner.is_destroyed()
    }

    /// The labels given at spawn (immutable).
    #[must_use]
    pub fn labels(&self) -> &BTreeMap<String, String> {
        self.inner.labels()
    }

    /// Change the time-to-live: the sandbox now expires `ttl` from now (`None`: never). A
    /// long run renews its TTL this way.
    ///
    /// On the vercel backend the provider session is extended first, which is a call to the
    /// provider: `None` is refused there (a session cannot be unbounded), as is a TTL past
    /// the session limit, and the old TTL then stays. Do not change the TTL of such a sandbox
    /// through [`Self::core`]: the provider would stop it at the old time.
    pub async fn set_ttl(&self, ttl: Option<Duration>) -> Result<()> {
        self.hooks.set_ttl(&self.inner, ttl).await
    }

    // ---- synced mounts -------------------------------------------------------------

    /// Copy read-write synced mounts back to their host directories, now, and keep running.
    /// Synced mounts exist on a backend without live mounts (vercel; Firecracker copies its
    /// workspaces itself, at destroy only). The report lists each mount: one that failed or
    /// whose host tree changed (a conflict) leaves its host directory untouched and does not
    /// undo another's commit; [`SyncReport::into_result`] turns any into an error. One sync
    /// per sandbox at a time. A sandbox without synced mounts answers an empty report.
    pub async fn sync_out(&self, options: SyncOutOptions) -> Result<SyncReport> {
        self.inner.sync_out(options).await
    }

    // ---- processes -----------------------------------------------------------------

    /// Start a program with an exact argv and environment and get its handle and its
    /// output. Returns at once; fails only for a malformed spec. Everything later is in
    /// [`Process::exit`]. See [`crate::process`] for an example, the outcomes, backpressure
    /// and what dropping the handle does.
    pub fn spawn(&self, spec: ProcessSpec) -> Result<(Process, OutputStream)> {
        Process::spawn(&self.inner, &spec)
    }

    /// Run a program to its end and collect its output, bounded: a spec without a timeout
    /// gets [`crate::DEFAULT_EXEC_TIMEOUT`], one without an output cap gets
    /// [`crate::DEFAULT_EXEC_OUTPUT_CAP`] with [`sandcrab_protocol::Overflow::Kill`]. stdin
    /// is closed at once. Dropping the future stops the program. Like [`Self::spawn`] it
    /// fails only for a malformed spec; see [`ExecOutput::outcome`] for the rest.
    pub async fn exec(&self, spec: ProcessSpec) -> Result<ExecOutput> {
        crate::process::exec(&self.inner, spec).await
    }

    // ---- forwards ------------------------------------------------------------------

    /// Start serving this sandbox's forwards ([`sandcrab_core::SandboxConfig::forward`]):
    /// every connection a program makes to a forward port is offered to `target`. Once per
    /// sandbox; it stops when the sandbox is destroyed. See [`crate::forward`].
    pub fn serve_forwards(&self, target: Arc<dyn ForwardTarget>) -> Result<()> {
        self.inner.serve_forwards(target)
    }

    /// [`Self::serve_forwards`] with a closure: it gets the guest port and answers with the
    /// stream to relay to (accept) or an error (reject).
    pub fn serve_forwards_with<F, Fut, S>(&self, target: F) -> Result<()>
    where
        F: Fn(u16) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<S>> + Send + 'static,
        S: AsyncStream + 'static,
    {
        self.inner.serve_forwards(Arc::new(FnTarget(target)))
    }

    /// Whether the forwards are served and the guest hands connections to the host.
    #[must_use]
    pub fn forwards_listening(&self) -> bool {
        self.inner.forwards_listening()
    }

    /// Per forward port: connections accepted and refused (and why) since the sandbox
    /// started.
    pub async fn forward_stats(&self) -> Result<Vec<ForwardPortStats>> {
        self.inner.forward_stats().await
    }

    // ---- mounts --------------------------------------------------------------------

    /// `(dev, ino)` of each absolute guest path, in order, as the sandbox sees them: to
    /// check that a mount shows the directory that was meant.
    pub async fn fs_identity<I, S>(&self, paths: I) -> Result<Vec<FileIdentity>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.inner
            .fs_identity(paths.into_iter().map(Into::into).collect())
            .await
    }

    /// The underlying core handle (cheap clone).
    #[must_use]
    pub fn core(&self) -> &sandcrab_core::Sandbox {
        &self.inner
    }

    /// Give up ownership without destroying or warning: the sandbox keeps running until
    /// destroyed through the manager, by its TTL, or when the `Sandcrab` is dropped.
    #[must_use]
    pub fn detach(mut self) -> sandcrab_core::Sandbox {
        self.detached = true;
        self.inner.clone()
    }

    /// LLM / MCP tool definitions (same names as [`Self::tool_dispatch`] accepts).
    #[must_use]
    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        tool_definitions()
    }

    /// Tear down (idempotent); returns the final timing marks. Read-write synced mounts are
    /// copied back first: [`Self::destroy_with`] with the default options.
    pub async fn destroy(self) -> Result<TimingMarks> {
        self.destroy_with(DestroyOptions::default()).await
    }

    /// Tear down (idempotent) with a choice about the synced mounts. With
    /// [`sandcrab_core::DestroySync::Required`], the default, every read-write synced mount
    /// is copied back first; if one cannot be, the destroy fails with
    /// [`SandboxError::SyncFailed`] and **the sandbox stays** until its TTL, because it
    /// holds the only copy of the work ([`crate::Sandcrab::sandbox`] gives a handle to it
    /// again). [`DestroyOptions::skip_sync`] destroys without copying anything back.
    pub async fn destroy_with(mut self, options: DestroyOptions) -> Result<TimingMarks> {
        let result = self.inner.destroy_with(options).await;
        // A sandbox kept for its work is not destroyed again, in the background, on drop.
        self.detached = result.is_err();
        result
    }

    // ---- generic calls -------------------------------------------------------------

    /// Invoke any tool, untyped result.
    pub async fn call(&self, call: impl Into<ToolCall>) -> Result<ToolResult> {
        self.inner.call_tool(call.into()).await
    }

    /// Invoke a tool with its params type and get its typed result, e.g.
    /// `sb.call_typed::<GlobResult>(GlobParams { .. })`.
    pub async fn call_typed<R>(&self, call: impl Into<ToolCall>) -> Result<R>
    where
        R: TryFrom<ToolResult, Error = ProtocolError>,
    {
        self.inner.call(call).await
    }

    // ---- Tier 1 ------------------------------------------------------------------

    /// `bash -c <command>` in the default cwd with the default timeout.
    pub async fn bash(&self, command: impl Into<String>) -> Result<BashResult> {
        self.bash_with(BashParams {
            command: command.into(),
            cwd: None,
            env: Default::default(),
            timeout_ms: None,
        })
        .await
    }

    pub async fn bash_with(&self, params: BashParams) -> Result<BashResult> {
        self.call_typed(params).await
    }

    /// Read a text file (line-numbered, default page size).
    pub async fn file_read(&self, path: impl Into<String>) -> Result<FileReadResult> {
        self.file_read_with(FileReadParams {
            path: path.into(),
            offset: None,
            limit: None,
        })
        .await
    }

    pub async fn file_read_with(&self, params: FileReadParams) -> Result<FileReadResult> {
        self.call_typed(params).await
    }

    /// Create or overwrite a text file.
    pub async fn file_write(
        &self,
        path: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<FileWriteResult> {
        self.file_write_with(FileWriteParams {
            path: path.into(),
            content: content.into(),
            append: false,
        })
        .await
    }

    pub async fn file_write_with(&self, params: FileWriteParams) -> Result<FileWriteResult> {
        self.call_typed(params).await
    }

    /// Replace a unique exact string.
    pub async fn file_edit(
        &self,
        path: impl Into<String>,
        old_string: impl Into<String>,
        new_string: impl Into<String>,
    ) -> Result<FileEditResult> {
        self.file_edit_with(FileEditParams {
            path: path.into(),
            old_string: old_string.into(),
            new_string: new_string.into(),
            replace_all: false,
        })
        .await
    }

    pub async fn file_edit_with(&self, params: FileEditParams) -> Result<FileEditResult> {
        self.call_typed(params).await
    }

    /// Delete a file or symlink; directories need `recursive`.
    pub async fn file_delete(
        &self,
        path: impl Into<String>,
        recursive: bool,
    ) -> Result<FileDeleteResult> {
        self.call_typed(FileDeleteParams {
            path: path.into(),
            recursive,
        })
        .await
    }

    pub async fn file_move(
        &self,
        from: impl Into<String>,
        to: impl Into<String>,
        overwrite: bool,
    ) -> Result<FileMoveResult> {
        self.call_typed(FileMoveParams {
            from: from.into(),
            to: to.into(),
            overwrite,
        })
        .await
    }

    /// List a directory (`None` = default cwd), one level, honoring `.gitignore`.
    pub async fn list_dir(&self, path: Option<&str>) -> Result<ListDirResult> {
        self.list_dir_with(ListDirParams {
            path: path.map(str::to_owned),
            depth: None,
            respect_gitignore: true,
        })
        .await
    }

    pub async fn list_dir_with(&self, params: ListDirParams) -> Result<ListDirResult> {
        self.call_typed(params).await
    }

    pub async fn glob(&self, pattern: impl Into<String>) -> Result<GlobResult> {
        self.glob_with(GlobParams {
            pattern: pattern.into(),
            root: None,
            respect_gitignore: true,
        })
        .await
    }

    pub async fn glob_with(&self, params: GlobParams) -> Result<GlobResult> {
        self.call_typed(params).await
    }

    /// Regex search from the default cwd.
    pub async fn grep(&self, pattern: impl Into<String>) -> Result<GrepResult> {
        self.grep_with(GrepParams {
            pattern: pattern.into(),
            root: None,
            glob: None,
            literal: false,
            case_insensitive: false,
            context_lines: None,
        })
        .await
    }

    pub async fn grep_with(&self, params: GrepParams) -> Result<GrepResult> {
        self.call_typed(params).await
    }

    // ---- Tier 2: background processes ------------------------------------------------

    /// Start `bash -c <command>` in the background (no PTY).
    pub async fn process_start(&self, command: impl Into<String>) -> Result<ProcessStartResult> {
        self.process_start_with(ProcessStartParams {
            command: command.into(),
            cwd: None,
            env: Default::default(),
            pty: false,
        })
        .await
    }

    pub async fn process_start_with(
        &self,
        params: ProcessStartParams,
    ) -> Result<ProcessStartResult> {
        self.call_typed(params).await
    }

    /// Status plus output produced since the previous poll.
    pub async fn process_poll(&self, process_id: impl Into<String>) -> Result<ProcessPollResult> {
        self.call_typed(ProcessPollParams {
            process_id: process_id.into(),
        })
        .await
    }

    pub async fn process_stdin(
        &self,
        process_id: impl Into<String>,
        data: impl Into<String>,
    ) -> Result<ProcessStdinResult> {
        self.call_typed(ProcessStdinParams {
            process_id: process_id.into(),
            data: data.into(),
        })
        .await
    }

    /// Signal the whole process group.
    pub async fn process_kill(
        &self,
        process_id: impl Into<String>,
        signal: KillSignal,
    ) -> Result<ProcessKillResult> {
        self.call_typed(ProcessKillParams {
            process_id: process_id.into(),
            signal,
        })
        .await
    }

    pub async fn process_list(&self) -> Result<ProcessListResult> {
        self.call_typed(ProcessListParams {}).await
    }

    // ---- Tier 2: binary transfer -----------------------------------------------------

    /// Write raw bytes (base64 on the wire). Fails if the file exists unless `overwrite`.
    pub async fn upload(
        &self,
        path: impl Into<String>,
        bytes: impl AsRef<[u8]>,
        overwrite: bool,
    ) -> Result<UploadResult> {
        self.upload_with(UploadParams {
            path: path.into(),
            content_base64: BASE64.encode(bytes),
            mode: None,
            overwrite,
        })
        .await
    }

    pub async fn upload_with(&self, params: UploadParams) -> Result<UploadResult> {
        self.call_typed(params).await
    }

    /// Read a file as base64 (see [`Self::download_bytes`] for decoded bytes).
    pub async fn download(&self, path: impl Into<String>) -> Result<DownloadResult> {
        self.download_with(DownloadParams {
            path: path.into(),
            max_bytes: None,
        })
        .await
    }

    pub async fn download_with(&self, params: DownloadParams) -> Result<DownloadResult> {
        self.call_typed(params).await
    }

    /// Read a file's raw bytes.
    pub async fn download_bytes(&self, path: impl Into<String>) -> Result<Vec<u8>> {
        let res = self.download(path).await?;
        BASE64.decode(res.content_base64.as_bytes()).map_err(|e| {
            SandboxError::Protocol(ProtocolError::Internal(format!(
                "download of `{}` returned invalid base64: {e}",
                res.path
            )))
        })
    }
}
