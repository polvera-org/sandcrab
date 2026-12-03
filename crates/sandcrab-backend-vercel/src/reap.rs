//! Sandbox names, the server instance id, removal, and orphan reaping (design §5.7).
//!
//! A sandbox at the provider is named `sc-<instance id>-<sandbox id>` and tagged with the
//! instance id. The instance id is 8 random bytes kept in the state directory, so a server
//! that restarts on the same state directory has the same id as its predecessor, and no
//! other server has it.
//!
//! [`VercelBackend::reap_orphans`](crate::VercelBackend::reap_orphans) lists by that name
//! prefix and removes what this process does not track: what a predecessor left. A sandbox
//! of another server (another instance id) is never listed, and one whose name matches but
//! whose tag does not is left alone. A server that never comes back leaks nothing past the
//! session timeout, which the provider enforces.
//!
//! Removal is always **stop, then delete**: a stopped sandbox stays listed, with its name
//! taken, until it is deleted, and a delete alone does not show that the VM stopped.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use sandcrab_core::SandboxId;

use crate::api::{Status, VercelClient};
use crate::error::{ErrorKind, Result, VercelError};

/// Every sandbox name of this backend starts with it.
pub const NAME_PREFIX: &str = "sc";
/// Tag on every sandbox this backend creates.
pub const TAG_MANAGED: &str = "sandcrab";
/// Tag holding the [`InstanceId`] of the server that created the sandbox.
pub const TAG_INSTANCE: &str = "sandcrab-instance";
/// The file in the state directory that holds the instance id.
pub const INSTANCE_FILE: &str = "vercel-instance-id";

const INSTANCE_BYTES: usize = 8;

/// Identifies one server across its restarts: 16 lowercase hex digits. Not a secret.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct InstanceId(String);

impl fmt::Debug for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InstanceId({})", self.0)
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl InstanceId {
    /// A fresh id from the OS random number generator.
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; INSTANCE_BYTES];
        getrandom::fill(&mut bytes)
            .map_err(|e| VercelError::Config(format!("OS random number generator failed: {e}")))?;
        Ok(Self(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    /// Exactly 16 lowercase hex digits; surrounding whitespace is dropped.
    pub fn parse(raw: &str) -> Result<Self> {
        let id = raw.trim();
        if id.len() != INSTANCE_BYTES * 2
            || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(VercelError::Config(
                "the instance id must be 16 lowercase hex digits".into(),
            ));
        }
        Ok(Self(id.to_owned()))
    }

    /// The id kept in `state_dir`, created on first use (mode `0600`). Two processes that
    /// start at once on one state directory end up with the same id.
    pub fn load_or_create(state_dir: &Path) -> Result<Self> {
        let at = |what: &str, e: &dyn fmt::Display| {
            VercelError::Config(format!(
                "instance id in {}: {what}: {e}",
                state_dir.display()
            ))
        };
        fs::create_dir_all(state_dir).map_err(|e| at("create the state directory", &e))?;
        let path = state_dir.join(INSTANCE_FILE);
        if !path.exists() {
            // Written whole beside the final name, then linked into place: the link either
            // creates the file or finds the one another process made first.
            let fresh = Self::generate()?;
            let tmp = state_dir.join(format!("{INSTANCE_FILE}.{}.tmp", std::process::id()));
            let written = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| {
                    f.write_all(fresh.0.as_bytes())?;
                    f.write_all(b"\n")?;
                    f.sync_all()
                });
            let linked = written.and_then(|()| match fs::hard_link(&tmp, &path) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
                _ => Ok(()),
            });
            let _ = fs::remove_file(&tmp);
            linked.map_err(|e| at("write", &e))?;
        }
        let raw = fs::read_to_string(&path).map_err(|e| at("read", &e))?;
        Self::parse(&raw).map_err(|e| at("not an instance id", &e))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `sc-<instance id>-`: what every sandbox name of this server starts with, and what the
    /// reaper lists by.
    #[must_use]
    pub fn name_prefix(&self) -> String {
        format!("{NAME_PREFIX}-{}-", self.0)
    }

    /// `sc-<instance id>-<sandbox id>`.
    #[must_use]
    pub fn sandbox_name(&self, id: SandboxId) -> String {
        format!("{}{id}", self.name_prefix())
    }
}

fn gone(err: &VercelError) -> bool {
    matches!(
        err.kind(),
        Some(ErrorKind::NotFound | ErrorKind::SandboxStopped)
    )
}

/// Stop the session (when one is known), then delete the sandbox. "Already stopped" and
/// "already deleted" are success. No call is tried twice.
///
/// `Err` means the sandbox may still be listed. A stop that failed before a delete that
/// worked is logged and not returned: the API has forgotten the sandbox, and the session's
/// timeout bounds whatever is left of the VM.
pub(crate) async fn remove(
    client: &VercelClient,
    name: &str,
    session_id: Option<&str>,
) -> Result<()> {
    let mut stop_failed = None;
    if let Some(session_id) = session_id {
        match client.stop(session_id).await {
            Ok(_) => {}
            Err(e) if gone(&e) => {}
            Err(e) => stop_failed = Some(e),
        }
    }
    match client.delete(name).await {
        Ok(_) => {}
        Err(e) if e.is_not_found() => {}
        Err(e) => return Err(e),
    }
    if let Some(e) = stop_failed {
        tracing::warn!(
            sandbox = name,
            error = %e,
            "vercel: the stop failed and the delete worked; the session ends at its timeout at the latest"
        );
    }
    Ok(())
}

/// A sandbox removed by [`VercelBackend::reap_orphans`](crate::VercelBackend::reap_orphans).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapedSandbox {
    pub name: String,
    /// It was still running (not only listed as stopped).
    pub was_running: bool,
}

/// Outcome of [`VercelBackend::reap_orphans`](crate::VercelBackend::reap_orphans).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReapReport {
    /// Stopped and deleted.
    pub removed: Vec<ReapedSandbox>,
    /// Sandboxes of this process, left alone.
    pub tracked: usize,
    /// Listed under the prefix but not tagged with this instance id: left alone.
    pub foreign: Vec<String>,
    /// Could not be removed (name, why). They are tried again at the next reap; the
    /// provider's session timeout stops them in any case.
    pub failed: Vec<(String, String)>,
}

/// List by this instance's name prefix and remove everything not in `tracked`.
pub(crate) async fn reap(
    client: &VercelClient,
    instance: &InstanceId,
    tracked: &HashSet<String>,
) -> Result<ReapReport> {
    let listed = client.list_by_name_prefix(&instance.name_prefix()).await?;
    let mut report = ReapReport::default();
    for sandbox in listed {
        if tracked.contains(&sandbox.name) {
            report.tracked += 1;
            continue;
        }
        // The prefix already says it is ours. The tag must agree before anything is deleted.
        if sandbox.tags.get(TAG_INSTANCE).map(String::as_str) != Some(instance.as_str()) {
            report.foreign.push(sandbox.name);
            continue;
        }
        let was_running = sandbox.status != Status::Stopped;
        let session = sandbox.current_session_id.as_deref();
        match remove(client, &sandbox.name, session).await {
            Ok(()) => report.removed.push(ReapedSandbox {
                name: sandbox.name,
                was_running,
            }),
            Err(e) => {
                let rate_limited = e.kind() == Some(ErrorKind::RateLimited);
                report.failed.push((sandbox.name, e.to_string()));
                if rate_limited {
                    // Asking again at once is what the provider just refused.
                    break;
                }
            }
        }
    }
    if !report.removed.is_empty() || !report.failed.is_empty() {
        tracing::info!(
            removed = report.removed.len(),
            failed = report.failed.len(),
            "vercel: reaped sandboxes left by a predecessor"
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_is_kept_in_the_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let first = InstanceId::load_or_create(&state).unwrap();
        assert_eq!(first.as_str().len(), 16);
        assert_eq!(InstanceId::load_or_create(&state).unwrap(), first);
        let mode =
            std::os::unix::fs::MetadataExt::mode(&fs::metadata(state.join(INSTANCE_FILE)).unwrap());
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::read_dir(&state).unwrap().count(),
            1,
            "no temp file left"
        );

        // Another state directory is another server.
        let other = InstanceId::load_or_create(&dir.path().join("other")).unwrap();
        assert_ne!(other, first);

        fs::write(state.join(INSTANCE_FILE), "not an id\n").unwrap();
        assert!(InstanceId::load_or_create(&state).is_err());
    }

    #[test]
    fn names_carry_the_instance_and_the_sandbox() {
        let instance = InstanceId::parse("0123456789abcdef\n").unwrap();
        assert_eq!(instance.name_prefix(), "sc-0123456789abcdef-");
        let id = SandboxId::new();
        assert_eq!(
            instance.sandbox_name(id),
            format!("sc-0123456789abcdef-{id}")
        );
        for bad in [
            "",
            "0123456789ABCDEF",
            "0123456789abcde",
            "0123456789abcdefg0",
        ] {
            assert!(InstanceId::parse(bad).is_err(), "{bad}");
        }
        // One instance's prefix is never a prefix of another's names.
        let other = InstanceId::parse("0123456789abcde0").unwrap();
        assert!(!other.sandbox_name(id).starts_with(&instance.name_prefix()));
    }
}
