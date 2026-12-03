//! `sandbox.destroyed` for sandboxes the server did not destroy on request (design §5.3).
//!
//! The manager's TTL reaper destroys expired sandboxes on its own and has no hook. The
//! server therefore looks: every [`WATCH_INTERVAL`] (and on every `sandbox.list`) it records
//! each live sandbox's expiry, and a sandbox it owns that is gone after its recorded expiry
//! is announced with reason `ttl` to its owner's control connections. A sandbox that is gone
//! before its expiry was destroyed on request (that path announces it itself) and is
//! forgotten silently.
//!
//! Reason `backend_exit`: the core ends a sandbox whose backend is gone when a call into it
//! finds that out (a backend whose handle reconnects and can ask for the status: vercel).
//! It lists such a sandbox ([`sandcrab_sdk::core::SandboxManager::take_backend_exits`])
//! before it leaves the live list, so the sweep that sees it gone knows why. The server
//! makes few calls into a sandbox by itself, so the sweep also makes one, cheap, into each
//! sandbox whose control connection is down ([`POKE_INTERVAL`]): that is what lets the core
//! reconnect or find the backend gone. A healthy sandbox is never polled.
//!
//! `mounts_lost`: the read-write synced mounts a sandbox ended without copying back (its
//! backend was gone, or the copy back failed at the TTL), from
//! [`sandcrab_sdk::core::SandboxManager::take_lost_mounts`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sandcrab_sdk::core::ControlHealth;
use sandcrab_sdk::protocol::api::{self, DestroyReason};
use sandcrab_sdk::{LostMount, SandboxId};

use crate::Shared;
use crate::control::destroyed_event;

/// How often the server looks for sandboxes the TTL reaper destroyed.
pub(crate) const WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// A sandbox gone this close to its recorded expiry counts as expired: the expiry is
/// recorded from a duration, so it can be off by a little.
const SLACK: Duration = Duration::from_secs(1);
/// A sandbox whose control connection is down gets one call at most this often.
const POKE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Watched {
    /// The last seen expiry of every live sandbox.
    expiry: HashMap<SandboxId, Instant>,
    /// Sandboxes the core ended because their backend was gone, until they left the list.
    exited: HashSet<SandboxId>,
    /// Mounts a sandbox ended without copying back, until it left the list.
    lost: HashMap<SandboxId, Vec<LostMount>>,
    /// When a sandbox with a control connection that is down was last called.
    poked: HashMap<SandboxId, Instant>,
}

/// What the sweeps remember between them.
#[derive(Default)]
pub(crate) struct Expiries(Mutex<Watched>);

impl Expiries {
    /// Record the live sandboxes' expiries; forget owners of sandboxes that are gone, and
    /// announce those whose backend was gone or whose expiry had passed.
    pub(crate) fn sweep(&self, shared: &Shared) {
        // One sweep at a time (the watcher and `sandbox.list`), so an expiry is seen by the
        // sweep that forgets the owner. Owners first: a sandbox owned before the list is in
        // it unless it is gone (one created during the sweep is not looked at).
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let owned = shared.owned_ids();
        let now = Instant::now();
        let live = shared.sandcrab.list_sandboxes();
        // After the list: a backend exit and its lost mounts are recorded before the sandbox
        // leaves the list, so every sandbox missing from it has them here already.
        let manager = shared.sandcrab.manager();
        seen.exited.extend(manager.take_backend_exits());
        seen.lost.extend(manager.take_lost_mounts());
        let live_ids: HashSet<SandboxId> = live.iter().map(|i| i.id).collect();
        for i in &live {
            match i.expires_in {
                Some(d) => {
                    seen.expiry.insert(i.id, now + d);
                }
                None => {
                    seen.expiry.remove(&i.id);
                }
            }
        }
        let expired: Vec<SandboxId> = seen
            .expiry
            .iter()
            .filter(|(id, at)| !live_ids.contains(id) && **at <= now + SLACK)
            .map(|(id, _)| *id)
            .collect();
        let gone: Vec<SandboxId> = owned
            .iter()
            .copied()
            .filter(|id| !live_ids.contains(id))
            .collect();
        for (id, uid) in shared.take_owners(&gone) {
            shared.hub.forget(id);
            let reason = if seen.exited.contains(&id) {
                DestroyReason::BackendExit
            } else if expired.contains(&id) {
                DestroyReason::Ttl
            } else {
                // Destroyed on request: that path announced it.
                continue;
            };
            let lost = seen.lost.remove(&id).unwrap_or_default();
            tracing::info!(
                uid,
                sandbox = %id,
                reason = ?reason,
                mounts_lost = lost.len(),
                "sandbox ended"
            );
            shared.hub.notify(
                Some(uid),
                api::NOTIFY_SANDBOX_DESTROYED,
                &destroyed_event(id, reason, &lost),
            );
        }
        let Watched {
            expiry,
            exited,
            lost,
            poked,
        } = &mut *seen;
        expiry.retain(|id, _| live_ids.contains(id));
        exited.retain(|id| live_ids.contains(id));
        lost.retain(|id, _| live_ids.contains(id));
        poked.retain(|id, _| live_ids.contains(id));

        // A sandbox whose control connection is down: one call, so the core reconnects, or
        // asks its backend and ends the sandbox (it is then announced by a later sweep).
        for id in owned.iter().filter(|id| live_ids.contains(id)) {
            let Ok(sb) = manager.get(*id) else { continue };
            if matches!(sb.control_health(), ControlHealth::Connected)
                || poked
                    .get(id)
                    .is_some_and(|at| now.duration_since(*at) < POKE_INTERVAL)
            {
                continue;
            }
            // Outside a runtime (a plain unit test) there is nobody to make the call.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                poked.insert(*id, now);
                rt.spawn(async move {
                    // Any call on the control connection will do; this one touches nothing.
                    if let Err(e) = sb.fs_identity(vec!["/".to_owned()]).await {
                        tracing::debug!(sandbox = %sb.id(), error = %e, "sandbox not reachable");
                    }
                });
            }
        }
    }
}

/// Sweep every [`WATCH_INTERVAL`] until the task is aborted.
pub(crate) async fn watch(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(WATCH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        shared.expiries.sweep(&shared);
    }
}
