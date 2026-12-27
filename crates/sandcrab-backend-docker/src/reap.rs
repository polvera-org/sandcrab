//! Orphan reaping: remove Sandcrab-managed containers (sandbox and TCP-transport relay),
//! socket volumes and socket dirs whose sandbox is no longer tracked — e.g. after a crash
//! or a cancelled spawn. Used by `doctor --fix`.
//!
//! Only containers carrying **both** `sandcrab.managed=true` and
//! `sandcrab.backend=docker` (or the pre-rename `docker-dev`) are considered; unlabeled
//! containers are never touched.
//!
//! Every container also records its [`Owner`] (host uid, pid, start time, boot id, state
//! dir). The default [`ReapScope::Owned`] only removes containers spawned by **this uid**
//! for **this state dir** whose owning process is gone (dead or a zombie, its pid taken by
//! a process that started at another time, or a previous boot) — live sandboxes of other
//! processes or users survive. [`ReapScope::OwnerGone`] removes the sandboxes of one named
//! owner, for a caller that knows that owner is gone. [`ReapScope::All`] is the host-wide
//! sweep.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use bollard::query_parameters::{
    ListContainersOptionsBuilder, ListVolumesOptionsBuilder, RemoveVolumeOptions,
};
use sandcrab_core::{Result, SandboxId};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::DockerBackend;
use crate::backend::{SandboxObjects, backend_err, remove_tree, status_code, teardown};
use crate::spec::{
    BACKEND_LABEL_VALUE, LABEL_BACKEND, LABEL_MANAGED, LABEL_OWNER_BOOT_ID, LABEL_OWNER_PID,
    LABEL_OWNER_START, LABEL_OWNER_UID, LABEL_SANDBOX_ID, LABEL_STATE_DIR,
    LEGACY_BACKEND_LABEL_VALUE, netguard_name,
};

/// Socket dirs younger than this are left alone by [`ReapScope::Owned`]: another process
/// sharing the state dir may be between "create socket dir" and "create container".
const SOCKET_DIR_MIN_AGE: Duration = Duration::from_secs(60);

/// Which untracked containers [`DockerBackend::reap_orphans`] may remove.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReapScope {
    /// Only containers whose owner labels say: same uid, same state dir, and the owning
    /// process is dead (or ran in a previous boot). Containers without owner labels
    /// (spawned before they existed) are kept.
    #[default]
    Owned,
    /// Only containers of this uid, state dir and boot whose owner is the process `pid`
    /// (started at `start`, see [`Owner::start`]; `0`: not compared), **without** asking
    /// whether that process is alive: for a caller that knows it is gone, such as a
    /// watcher that held a pipe to it and saw it close. A process that was just killed
    /// can still look alive (a zombie until its parent collects it).
    OwnerGone { pid: u32, start: u64 },
    /// Every managed docker container on the daemon — including live sandboxes of
    /// other processes and users. Destructive; ask first.
    All,
}

/// The process that spawned a container, recorded as labels at spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// Host uid.
    pub uid: u32,
    /// Host pid.
    pub pid: u32,
    /// `/proc/sys/kernel/random/boot_id` (empty where unavailable).
    pub boot_id: String,
    /// [`state_dir_key`] of the socket state directory.
    pub state_dir: String,
    /// When the process started ([`process_start`]); `0` where that is unknown.
    pub start: u64,
}

impl Owner {
    /// The current process, for sockets under `state_dir`.
    #[must_use]
    pub fn current(state_dir: &Path) -> Self {
        Self {
            uid: rustix::process::getuid().as_raw(),
            pid: std::process::id(),
            boot_id: boot_id(),
            state_dir: state_dir_key(state_dir),
            start: process_start(std::process::id()),
        }
    }

    pub(crate) fn labels(&self) -> [(&'static str, String); 5] {
        [
            (LABEL_OWNER_START, self.start.to_string()),
            (LABEL_OWNER_UID, self.uid.to_string()),
            (LABEL_OWNER_PID, self.pid.to_string()),
            (LABEL_OWNER_BOOT_ID, self.boot_id.clone()),
            (LABEL_STATE_DIR, self.state_dir.clone()),
        ]
    }
}

/// Current boot id, or `""` when the platform has none.
#[must_use]
pub fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// First 16 hex chars of the SHA-256 of the canonical `dir` (as given if it does not exist).
#[must_use]
pub fn state_dir_key(dir: &Path) -> String {
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let digest = Sha256::digest(canon.as_os_str().as_encoded_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// State and start time of process `pid` from `/proc/<pid>/stat` (fields 3 and 22; the
/// start time is in clock ticks since boot). `None` where there is no `/proc` or no such
/// process.
fn proc_stat(pid: u32) -> Option<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat)
}

/// The fields after the command name, which is in parentheses and may itself hold spaces
/// and parentheses: everything is counted from the last `)`.
fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let start = fields.nth(18)?.parse().ok()?;
    Some((state, start))
}

/// When process `pid` started, in clock ticks since boot; `0` where that cannot be told
/// (no `/proc`, as on macOS). Together with the pid it names one process of this boot: a
/// pid is reused, a pid with its start time is not.
#[must_use]
pub fn process_start(pid: u32) -> u64 {
    proc_stat(pid).map_or(0, |(_, start)| start)
}

/// Is the process that recorded `pid` and `start` on a container still running? Not when
/// the pid is free, when it is a zombie (killed, not yet collected: it will never destroy
/// anything), or when the process that has the pid now started at another time. Where the
/// start time is unknown on either side, the pid alone decides.
fn owner_alive(pid: u32, start: u64) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match proc_stat(pid) {
        Some(('Z' | 'X', _)) => false,
        Some((_, now)) => start == 0 || now == start,
        None => true,
    }
}

/// `kill(pid, 0)`: alive unless the kernel says "no such process".
fn pid_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// Whether an untracked managed container may be reaped under `scope`. Pure: the liveness
/// probe (pid and recorded start time → still running?) is injected.
pub(crate) fn is_orphan(
    labels: &HashMap<String, String>,
    me: &Owner,
    scope: ReapScope,
    owner_alive: impl Fn(u32, u64) -> bool,
) -> bool {
    if scope == ReapScope::All {
        return true;
    }
    let get = |k: &str| labels.get(k).map(String::as_str);
    let (Some(uid), Some(pid), Some(boot), Some(dir)) = (
        get(LABEL_OWNER_UID).and_then(|v| v.parse::<u32>().ok()),
        get(LABEL_OWNER_PID).and_then(|v| v.parse::<u32>().ok()),
        get(LABEL_OWNER_BOOT_ID),
        get(LABEL_STATE_DIR),
    ) else {
        // Pre-owner-label containers: only `ReapScope::All` may remove them.
        return false;
    };
    if uid != me.uid || dir != me.state_dir {
        return false;
    }
    // Containers spawned before the label existed carry no start time: the pid decides.
    let start = get(LABEL_OWNER_START)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if let ReapScope::OwnerGone {
        pid: gone,
        start: gone_start,
    } = scope
    {
        // That one process of this boot, and nothing else.
        return boot == me.boot_id
            && pid == gone
            && (start == 0 || gone_start == 0 || start == gone_start);
    }
    if boot != me.boot_id {
        // Spawned in a previous boot: that process is gone, whatever owns the pid now.
        return true;
    }
    // Our own pid: the container is untracked by this process (cancelled spawn) → orphan.
    // (Our pid with another start time: a process that had this pid before us.)
    if pid == me.pid {
        return true;
    }
    !owner_alive(pid, start)
}

/// A container removed by [`DockerBackend::reap_orphans`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapedContainer {
    pub container_id: String,
    pub name: Option<String>,
    /// From the `sandcrab.sandbox_id` label, when it parses.
    pub sandbox_id: Option<SandboxId>,
}

/// Outcome of [`DockerBackend::reap_orphans`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapReport {
    pub containers: Vec<ReapedContainer>,
    /// Stale per-sandbox socket directories removed from `state_dir`.
    pub socket_dirs: Vec<std::path::PathBuf>,
    /// Orphaned TCP-transport socket volumes removed without a container (e.g. a spawn
    /// cancelled between volume and container creation).
    pub volumes: Vec<String>,
    /// Untracked managed containers left alone because [`ReapScope::Owned`] did not
    /// prove them orphaned (other live process, other user / state dir, no owner labels).
    pub kept: usize,
}

fn is_managed(labels: &HashMap<String, String>) -> bool {
    labels.get(LABEL_MANAGED).map(String::as_str) == Some("true")
        && matches!(
            labels.get(LABEL_BACKEND).map(String::as_str),
            Some(BACKEND_LABEL_VALUE | LEGACY_BACKEND_LABEL_VALUE)
        )
}

/// Everything to remove for sandbox `id`, of which Docker listed the container
/// `container_id` with these `names`: the sandbox container, its relay or its netguard.
fn listed_objects(id: SandboxId, container_id: &str, names: Option<&[String]>) -> SandboxObjects {
    let mut o = SandboxObjects::all(id);
    let guard = netguard_name(&o.container);
    if names.into_iter().flatten().all(|n| {
        let n = n.trim_start_matches('/');
        n != o.container && n != guard && Some(n) != o.relay.as_deref()
    }) {
        // Renamed out of band: remove it by id (the named ones may not exist).
        container_id.clone_into(&mut o.container);
    }
    o
}

impl DockerBackend {
    /// The owner recorded on containers this backend spawns.
    #[must_use]
    pub fn owner(&self) -> Owner {
        Owner::current(&self.config.state_dir)
    }

    /// Remove every managed docker container that is not in `tracked` and that `scope`
    /// allows (see [`ReapScope`]), then every `state_dir/<uuid>` socket directory that is
    /// neither tracked nor backed by a remaining container (with [`ReapScope::Owned`], only
    /// directories older than a minute).
    pub async fn reap_orphans(
        &self,
        tracked: &HashSet<SandboxId>,
        scope: ReapScope,
    ) -> Result<ReapReport> {
        let me = self.owner();
        let filters = HashMap::from([(
            "label",
            vec![
                // Docker ANDs label filters, so match on the key and check the value
                // (current or legacy) in `is_managed`.
                format!("{LABEL_MANAGED}=true"),
                LABEL_BACKEND.to_owned(),
            ],
        )]);
        let containers = self
            .docker
            .list_containers(Some(
                ListContainersOptionsBuilder::new()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await
            .map_err(|e| backend_err("list containers", e))?;

        let mut report = ReapReport::default();
        let mut live = HashSet::new();
        let mut reaped = HashSet::new();
        for c in containers {
            let labels = c.labels.unwrap_or_default();
            // Belt and braces on top of the daemon-side filter.
            if !is_managed(&labels) {
                continue;
            }
            let Some(container_id) = c.id else { continue };
            let sandbox_id = labels
                .get(LABEL_SANDBOX_ID)
                .and_then(|s| Uuid::parse_str(s).ok())
                .map(SandboxId);
            if let Some(id) = sandbox_id
                && tracked.contains(&id)
            {
                live.insert(id);
                continue;
            }
            if !is_orphan(&labels, &me, scope, owner_alive) {
                report.kept += 1;
                if let Some(id) = sandbox_id {
                    live.insert(id);
                }
                continue;
            }
            // The whole sandbox at once: container, relay and socket volume (whichever
            // exist); its sibling container later in the list is then already gone.
            if let Some(id) = sandbox_id
                && !reaped.insert(id)
            {
                continue;
            }
            let dir = sandbox_id.map(|id| self.socket_dir(id));
            let objects = match sandbox_id {
                Some(id) => listed_objects(id, &container_id, c.names.as_deref()),
                None => SandboxObjects {
                    container: container_id.clone(),
                    relay: None,
                    volume: None,
                },
            };
            teardown(&self.docker, &objects, dir.as_deref(), Duration::ZERO, None).await?;
            report.containers.push(ReapedContainer {
                container_id,
                name: c
                    .names
                    .and_then(|n| n.into_iter().next())
                    .map(|n| n.trim_start_matches('/').to_owned()),
                sandbox_id,
            });
        }

        self.reap_volumes(tracked, &live, &me, scope, &mut report)
            .await?;

        let entries = match fs::read_dir(&self.config.state_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(e) => return Err(e.into()),
        };
        for entry in entries.flatten() {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| Uuid::parse_str(n).ok())
                .map(SandboxId)
            else {
                continue;
            };
            if tracked.contains(&id) || live.contains(&id) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_dir() {
                continue;
            }
            if scope != ReapScope::All {
                let age = meta
                    .modified()
                    .ok()
                    .and_then(|m| SystemTime::now().duration_since(m).ok());
                if age.is_none_or(|a| a < SOCKET_DIR_MIN_AGE) {
                    continue;
                }
            }
            let path = entry.path();
            match remove_tree(&path) {
                Ok(()) => report.socket_dirs.push(path),
                Err(e) => tracing::warn!(
                    dir = %path.display(), error = %e,
                    "cannot remove what a sandbox left; remove it as root"
                ),
            }
        }
        Ok(report)
    }

    /// Remove managed socket volumes left without any container.
    async fn reap_volumes(
        &self,
        tracked: &HashSet<SandboxId>,
        live: &HashSet<SandboxId>,
        me: &Owner,
        scope: ReapScope,
        report: &mut ReapReport,
    ) -> Result<()> {
        let filters = HashMap::from([(
            "label",
            vec![format!("{LABEL_MANAGED}=true"), LABEL_BACKEND.to_owned()],
        )]);
        let volumes = self
            .docker
            .list_volumes(Some(
                ListVolumesOptionsBuilder::new().filters(&filters).build(),
            ))
            .await
            .map_err(|e| backend_err("list volumes", e))?
            .volumes
            .unwrap_or_default();
        for v in volumes {
            if !is_managed(&v.labels) {
                continue;
            }
            let sandbox_id = v
                .labels
                .get(LABEL_SANDBOX_ID)
                .and_then(|s| Uuid::parse_str(s).ok())
                .map(SandboxId);
            if sandbox_id.is_some_and(|id| tracked.contains(&id) || live.contains(&id)) {
                continue;
            }
            if !is_orphan(&v.labels, me, scope, owner_alive) {
                continue;
            }
            match self
                .docker
                .remove_volume(&v.name, None::<RemoveVolumeOptions>)
                .await
            {
                Ok(()) => report.volumes.push(v.name),
                // Gone already, or still in use by a container we were not allowed to reap.
                Err(e) if matches!(status_code(&e), Some(404 | 409)) => {}
                Err(e) => return Err(backend_err(&format!("remove volume `{}`", v.name), e)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Docker lists the newest container first: the netguard, when its spawn was killed.
    #[test]
    fn any_container_of_a_sandbox_names_the_whole_sandbox() {
        let id = SandboxId::new();
        let all = SandboxObjects::all(id);
        let guard = netguard_name(&all.container);
        for name in [&all.container, all.relay.as_ref().unwrap(), &guard] {
            let names = [format!("/{name}")];
            assert_eq!(listed_objects(id, "0123abc", Some(&names)), all, "{name}");
        }
        let renamed = listed_objects(id, "0123abc", Some(&["/renamed".to_owned()]));
        assert_eq!(renamed.container, "0123abc");
    }

    #[test]
    fn managed_label_check() {
        let mut l = HashMap::new();
        assert!(!is_managed(&l));
        l.insert(LABEL_MANAGED.to_owned(), "true".to_owned());
        assert!(!is_managed(&l));
        l.insert(LABEL_BACKEND.to_owned(), "firecracker".to_owned());
        assert!(!is_managed(&l));
        l.insert(LABEL_BACKEND.to_owned(), BACKEND_LABEL_VALUE.to_owned());
        assert!(is_managed(&l));
        // Containers labelled before the DockerDev -> Docker rename are still managed.
        l.insert(
            LABEL_BACKEND.to_owned(),
            LEGACY_BACKEND_LABEL_VALUE.to_owned(),
        );
        assert!(is_managed(&l));
        l.insert(LABEL_BACKEND.to_owned(), BACKEND_LABEL_VALUE.to_owned());
        l.insert(LABEL_MANAGED.to_owned(), "false".to_owned());
        assert!(!is_managed(&l));
    }

    fn me() -> Owner {
        Owner {
            uid: 1000,
            pid: 500,
            boot_id: "boot-now".into(),
            state_dir: "aaaaaaaaaaaaaaaa".into(),
            start: 1000,
        }
    }

    fn labels_of(o: &Owner) -> HashMap<String, String> {
        o.labels()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect()
    }

    #[test]
    fn proc_stat_is_read_past_a_command_name_with_spaces_and_parentheses() {
        let line = "4242 (tmux: server (1)) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 \
                    987654 1000000 200 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0";
        assert_eq!(parse_proc_stat(line), Some(('S', 987_654)));
        let zombie = "7 (crabagent) Z 1 7 7 0 -1 4 0 0 0 0 0 0 0 0 20 0 1 0 55 0 0";
        assert_eq!(parse_proc_stat(zombie), Some(('Z', 55)));
        assert_eq!(parse_proc_stat("garbage"), None);
        // This process: known on Linux, `0` where there is no /proc.
        let me = process_start(std::process::id());
        assert_eq!(me != 0, std::path::Path::new("/proc/self/stat").exists());
        assert!(owner_alive(std::process::id(), me));
        if me != 0 {
            assert!(
                !owner_alive(std::process::id(), me + 1),
                "another start time"
            );
        }
    }

    #[test]
    fn orphan_decision() {
        let me = me();
        let alive = |_: u32, _: u64| true;
        let dead = |_: u32, _: u64| false;
        let other = |f: fn(&mut Owner)| {
            let mut o = Owner {
                pid: 700,
                ..me.clone()
            };
            f(&mut o);
            labels_of(&o)
        };
        let owned = ReapScope::Owned;

        // Same uid + state dir: reaped only when the owning process is gone.
        assert!(!is_orphan(&other(|_| {}), &me, owned, alive));
        assert!(is_orphan(&other(|_| {}), &me, owned, dead));
        // Previous boot: the pid may have been reused — still an orphan.
        assert!(is_orphan(
            &other(|o| o.boot_id = "boot-old".into()),
            &me,
            owned,
            alive
        ));
        // Our own pid but untracked: a cancelled spawn of ours.
        assert!(is_orphan(&labels_of(&me), &me, owned, alive));

        // Another user or another state dir: never, even if dead / previous boot.
        assert!(!is_orphan(&other(|o| o.uid = 0), &me, owned, dead));
        assert!(!is_orphan(
            &other(|o| {
                o.uid = 1001;
                o.boot_id = "boot-old".into();
            }),
            &me,
            owned,
            dead
        ));
        assert!(!is_orphan(
            &other(|o| o.state_dir = "bbbbbbbbbbbbbbbb".into()),
            &me,
            owned,
            dead
        ));

        // Missing / malformed owner labels (pre-change containers): kept unless `All`.
        assert!(!is_orphan(&HashMap::new(), &me, owned, dead));
        let mut bad = other(|_| {});
        bad.insert(LABEL_OWNER_PID.to_owned(), "nope".to_owned());
        assert!(!is_orphan(&bad, &me, owned, dead));

        // L12 of the agent harness review: the probe gets the start time the owner
        // recorded, so a pid that another process has taken does not keep an orphan.
        let recorded = std::cell::Cell::new((0, 0));
        let probe = |pid: u32, start: u64| {
            recorded.set((pid, start));
            false
        };
        assert!(is_orphan(&other(|o| o.start = 4242), &me, owned, probe));
        assert_eq!(recorded.get(), (700, 4242));
        // A container without the label (spawned before it existed): the pid alone.
        let mut old = other(|_| {});
        old.remove(LABEL_OWNER_START);
        assert!(!is_orphan(&old, &me, owned, alive));
        assert!(is_orphan(&old, &me, owned, dead));

        // `OwnerGone`: the sandboxes of that one process, alive or not by the probe.
        let gone = ReapScope::OwnerGone {
            pid: 700,
            start: 4242,
        };
        assert!(is_orphan(&other(|o| o.start = 4242), &me, gone, alive));
        assert!(is_orphan(&old, &me, gone, alive));
        // Another process, the same pid at another time, another boot, another user.
        assert!(!is_orphan(&other(|o| o.pid = 701), &me, gone, dead));
        assert!(!is_orphan(&other(|o| o.start = 9), &me, gone, dead));
        assert!(!is_orphan(
            &other(|o| {
                o.start = 4242;
                o.boot_id = "boot-old".into();
            }),
            &me,
            gone,
            dead
        ));
        assert!(!is_orphan(
            &other(|o| {
                o.start = 4242;
                o.uid = 0;
            }),
            &me,
            gone,
            dead
        ));
        assert!(!is_orphan(&labels_of(&me), &me, gone, dead));

        // `All`: everything untracked goes.
        assert!(is_orphan(&HashMap::new(), &me, ReapScope::All, alive));
        assert!(is_orphan(&other(|o| o.uid = 0), &me, ReapScope::All, alive));
    }

    #[test]
    fn pid_probe_and_owner() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        let tmp = tempfile::tempdir().unwrap();
        let o = Owner::current(tmp.path());
        assert_eq!(o.pid, std::process::id());
        assert_eq!(o.state_dir.len(), 16);
        // Canonicalised: a `..` detour names the same dir.
        let detour = tmp.path().join("x/..");
        std::fs::create_dir(tmp.path().join("x")).unwrap();
        assert_eq!(state_dir_key(&detour), o.state_dir);
        assert_ne!(state_dir_key(&tmp.path().join("x")), o.state_dir);
        if cfg!(target_os = "linux") {
            assert!(!o.boot_id.is_empty());
        }
    }
}
