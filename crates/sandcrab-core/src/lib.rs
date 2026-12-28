//! Core abstractions for Sandcrab: runtime backends, persistent workspaces, templates,
//! the multiplexed `crabd` client, and the sandbox lifecycle manager.
//!
//! Flow: [`SandboxManager::spawn`] validates a [`SandboxConfig`], applies the capability and
//! policy gates (no silent fallback between backends, no ignored network policy),
//! resolves the [`Template`] and workspace mounts ([`resolve_mounts`]), leases workspaces
//! from the [`WorkspaceRegistry`], calls [`RuntimeBackend::spawn`] with a [`ResolvedSpec`],
//! waits for `crabd` ([`wait_ready`]) and returns a [`Sandbox`] tool-call proxy.

pub mod archive;
pub mod auth;
pub mod backend;
pub mod client;
pub mod error;
pub mod forward;
pub(crate) mod fsx;
pub mod hostmount;
pub mod manager;
pub mod mounts;
pub mod pins;
pub mod policy;
pub mod private_dir;
pub mod process;
pub mod reconnect;
pub mod registry;
pub mod sandbox;
pub mod sync;
pub mod template;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;
pub mod timings;
pub mod tunnel;
pub mod workspace;

pub use auth::{AuthConnector, DEFAULT_AUTH_HANDSHAKE_TIMEOUT, generate_auth_token};
pub use backend::{
    BackendCapabilities, BackendKind, BackendStatus, NprocScope, Reconnect, RequestedOptions,
    ResolvedSpec, RuntimeBackend, SandboxHandle, StatusProbe,
};
pub use client::{
    AsyncStream, BoxedStream, CALL_TIMEOUT_GRACE, Connector, CrabdClient, DEFAULT_CALL_TIMEOUT,
    Endpoint, ReadyClient, effective_timeout, open_tunnel, wait_ready,
};
pub use error::{Result, SandboxError};
pub use forward::{ForwardAcceptor, ForwardConfig, ForwardTarget};
pub use fsx::ScratchDir;
pub use hostmount::{HostMount, MAX_SANDBOX_MOUNTS, MountPolicy, MountRoot};
pub use manager::{
    DestroyByLabel, ManagerConfig, Sandbox, SandboxFilter, SandboxInfo, SandboxManager,
};
pub use mounts::{
    FORBIDDEN_GUEST_PREFIXES, ResolvedMount, ResolvedMounts, normalize_guest_path, resolve_mounts,
    validate_mount_target,
};
pub use pins::{
    EffectivePin, PINS_DIR_ENV, PinOrigin, PinSource, PinStore, TemplatePin, default_pins_dir,
    effective_pin,
};
pub use policy::{
    ForwardSpec, MAX_FORWARDS, NetworkConfig, NetworkPolicy, PortSpec, PublishedPort,
    ResourceOverrides, SecretSource, SecretSpec, UserSpec,
};
pub use process::{
    DEFAULT_PROCESS_OPEN_TIMEOUT, ProcessEvent, ProcessOutput, ProcessStdin, ProcessStream,
    ProcessTable, open_process, process_halves,
};
pub use reconnect::{ControlClient, ControlHealth, ReconnectPolicy};
pub use registry::{
    DEFAULT_READ_LIMIT, FileEntry, FileKind, HostWriteOptions, STATE_ROOT_ENV, WorkspaceLease,
    WorkspaceRegistry, default_state_root, verify_workspace_root,
};
pub use sandbox::{
    DEFAULT_TTL_SECS, MAX_LABEL_VALUE_LEN, MAX_LABELS, SandboxConfig, SandboxId,
    validate_label_key, validate_labels,
};
pub use sync::{
    DestroyOptions, DestroySync, LostMount, MountSyncReport, OnConflict, SyncConfig, SyncEngine,
    SyncOutOptions, SyncReport, SyncStats, SyncStatus, SyncTarget, SyncedMountInfo,
    TreeFingerprint,
};
pub use template::{
    ImageArch, ImageVerifier, PinStatus, ResourceLimits, Template, TemplateManifest, TemplateMeta,
    TemplateNetwork, TemplateRegistry, ToolConfig, WorkspaceDefaults, check_digest,
    verify_image_pin,
};
pub use timings::{LifecyclePhase, LifecycleTimings, PhaseOffset, TimingMarks, TimingReport};
pub use tunnel::{
    ForwarderConfig, MAX_PUBLISHED_PORTS, PortForwarder, PortForwards, StopSignal, validate_ports,
};
pub use workspace::{
    MountDelivery, MountMode, RootIdentity, SafeRelPath, SyncSpec, Workspace, WorkspaceBacking,
    WorkspaceId, WorkspaceMount, WorkspaceRef, WorkspaceState, validate_workspace_name,
};

/// The `crabd` a command line injects: `flag` (`--crabd`), else `$SANDCRAB_CRABD`, else the
/// `crabd` next to this program (its links resolved: a release ships the two side by side,
/// and `install.sh` links only the programs into a bin directory), else [`crabd_build_path`]
/// relative to the current directory.
///
/// For our own binaries. An application that embeds Sandcrab sets the backend's `crabd_path`.
#[must_use]
pub fn find_crabd(flag: Option<&std::path::Path>) -> std::path::PathBuf {
    let exe = std::env::current_exe().ok();
    resolve_crabd(flag, std::env::var_os("SANDCRAB_CRABD"), exe.as_deref())
}

/// [`find_crabd`] with its inputs given: the flag, the variable, the program's own path.
fn resolve_crabd(
    flag: Option<&std::path::Path>,
    var: Option<std::ffi::OsString>,
    exe: Option<&std::path::Path>,
) -> std::path::PathBuf {
    if let Some(p) = flag {
        return p.to_owned();
    }
    if let Some(v) = var.filter(|v| !v.is_empty()) {
        return v.into();
    }
    exe.and_then(|e| std::fs::canonicalize(e).ok())
        .and_then(|e| Some(e.parent()?.join("crabd")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| crabd_build_path(std::path::Path::new("")))
}

/// Where `scripts/build-crabd.sh` puts the static `crabd` for the host arch:
/// `<target dir>/<arch>-unknown-linux-musl/release/crabd`. The target dir is
/// `$CARGO_TARGET_DIR` when set (a relative value is taken relative to `base`, as cargo takes
/// it relative to its working directory), else `<base>/target`. Pass `Path::new("")` for a
/// path relative to the current directory.
#[must_use]
pub fn crabd_build_path(base: &std::path::Path) -> std::path::PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(|| base.join("target"), |d| base.join(d));
    target
        .join(format!("{}-unknown-linux-musl", std::env::consts::ARCH))
        .join("release")
        .join("crabd")
}

#[cfg(test)]
mod find_crabd_tests {
    use std::path::{Path, PathBuf};

    use super::{crabd_build_path, resolve_crabd};

    /// A release unpacked as `install.sh` does: `<dist>/<name>/{sandcrab,crabd}`,
    /// `dist/current` pointing at it, and a link in a bin directory that goes through that
    /// (#24).
    fn installed_release() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let release = root.join("dist/sandcrab-0.3.0");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(release.join("sandcrab"), b"").unwrap();
        std::fs::write(release.join("crabd"), b"").unwrap();
        std::os::unix::fs::symlink("sandcrab-0.3.0", root.join("dist/current")).unwrap();
        let link = root.join("bin/sandcrab");
        std::os::unix::fs::symlink(root.join("dist/current/sandcrab"), &link).unwrap();
        (tmp, link, release)
    }

    #[test]
    fn crabd_is_found_next_to_the_binary_through_its_links() {
        let (_tmp, link, release) = installed_release();
        // The program as started (a link in the bin directory), resolved to the release.
        assert_eq!(
            resolve_crabd(None, None, Some(&link)),
            release.join("crabd")
        );
    }

    #[test]
    fn crabd_flag_and_variable_win_over_the_one_next_to_the_binary() {
        let (_tmp, link, release) = installed_release();
        let flag = PathBuf::from("/flag/crabd");
        let var = std::ffi::OsString::from("/var/crabd");
        assert_eq!(
            resolve_crabd(Some(&flag), Some(var.clone()), Some(&link)),
            flag
        );
        assert_eq!(
            resolve_crabd(None, Some(var), Some(&link)),
            PathBuf::from("/var/crabd")
        );
        // An empty variable counts as unset.
        assert_eq!(
            resolve_crabd(None, Some("".into()), Some(&link)),
            release.join("crabd")
        );
    }

    #[test]
    fn without_crabd_next_to_the_binary_the_build_path_is_used() {
        let (_tmp, link, release) = installed_release();
        std::fs::remove_file(release.join("crabd")).unwrap();
        let build = crabd_build_path(Path::new(""));
        assert_eq!(resolve_crabd(None, None, Some(&link)), build);
        // A directory named crabd is no binary.
        std::fs::create_dir(release.join("crabd")).unwrap();
        assert_eq!(resolve_crabd(None, None, Some(&link)), build);
        // The program's own path is unknown, or does not resolve.
        assert_eq!(resolve_crabd(None, None, None), build);
        let gone = link.with_file_name("gone");
        assert_eq!(resolve_crabd(None, None, Some(&gone)), build);
    }
}
