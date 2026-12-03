//! The server on the vercel backend, against the fake provider (`common::vercel`): what
//! `server.hello` and `server.capabilities` say, synced mounts under the mount roots,
//! `sandbox.sync`, `sandbox.destroy` with `sync`, `backend_exit` with `mounts_lost`, the TTL
//! ceiling that follows the provider session limit, and the removal of a predecessor's
//! provider sandboxes at start.
//!
//! No credentials and no network beyond loopback. Read `common::vercel` first: on the fake,
//! a synced mount's host folder and its copy in the sandbox are one directory.

mod common;

use std::fs;
use std::time::Duration;

use common::vercel::{Build, IMAGE, VercelEnv, VercelHarness};
use common::*;
use sandcrab_backend_vercel::api::{CreateSandbox, NetworkPolicy, Op};
use sandcrab_backend_vercel::reap::{TAG_INSTANCE, TAG_MANAGED};
use sandcrab_sdk::{SandboxId, Sandcrab};
use serde_json::{Value, json};

const MOUNT_NOT_ALLOWED: i64 = -32103;
const LIMIT_EXCEEDED: i64 = -32104;
const POLICY_UNENFORCEABLE: i64 = -32105;
const CONFLICT: i64 = -32108;
const SYNC_FAILED: i64 = -32109;
const SANDBOX_NOT_FOUND: i64 = -32102;
const INVALID_PARAMS: i64 = -32602;

fn synced(path: &std::path::Path, mode: &str) -> Value {
    json!({"path": path, "mode": mode, "delivery": "synced"})
}

fn create(mounts: Value) -> Value {
    json!({"template": "base", "ttl_secs": 600, "mounts": mounts})
}

#[tokio::test]
async fn hello_and_capabilities_say_vercel_and_synced_mounts() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, hello) = h.client().await;
    assert_eq!(hello["backend"], "vercel");
    assert_eq!(hello["api_version"], "1.1");
    let features: Vec<&str> = hello["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(
        features.contains(&"sync") && features.contains(&"mounts"),
        "{features:?}"
    );
    // The default `max_ttl_secs` (24 h) is the session limit here, so it is capped to that
    // less the two minutes kept for the copy back.
    assert_eq!(hello["limits"]["max_ttl_secs"], 86_400 - 120);
    assert_eq!(hello["limits"]["default_ttl_secs"], 1800);

    let caps = c.ok("server.capabilities", json!({})).await;
    assert_eq!(caps["backend"], "vercel");
    assert_eq!(caps["mounts_live"], false, "{caps}");
    assert_eq!(caps["mounts_synced"], true, "{caps}");
    // "Mounts are served at all", as a 1.0 client reads it.
    assert_eq!(caps["supports_host_dir_mounts"], true, "{caps}");
    assert_eq!(caps["supports_forwards"], false, "{caps}");
    assert_eq!(caps["hardware_isolated"], true, "{caps}");
    assert_eq!(caps["multi_tenant_safe"], true, "{caps}");
    // The self-test needs live mounts and forwards: it cannot run here, and says so.
    let report = c.ok("server.selftest", json!({"template": "base"})).await;
    assert_eq!(report["ok"], false, "{report}");
    let reason = report["reason"].as_str().unwrap();
    assert!(reason.starts_with("isolation not proven"), "{reason}");
    // The start made one list call (the predecessor's sandboxes) and nothing else.
    assert_eq!(h.env.fake.count(Op::Create), 0);
    h.stop().await.unwrap();
}

/// `[sync]` bounds a synced mount before anything is created at the provider.
#[tokio::test]
async fn a_mount_over_a_sync_limit_fails_the_create_before_the_provider_is_called() {
    let env = VercelEnv::start().await;
    let mut h = VercelHarness::on(env, Build::Sdk, |c| c.sync.max_bytes = 16).await;
    let (mut c, _) = h.client().await;
    let proj = h.env.mount_dir("proj");
    fs::write(proj.join("big.txt"), [b'x'; 64]).unwrap();
    let e = c
        .err("sandbox.create", create(json!([synced(&proj, "rw")])))
        .await;
    assert_eq!(code(&e), INVALID_PARAMS, "{e}");
    let message = e.to_string();
    assert!(
        message.contains("sync limit") && message.contains("proj"),
        "{message}"
    );
    assert_eq!(h.env.fake.count(Op::Create), 0);
    h.stop().await.unwrap();
}

/// What cannot be served is refused by name, before anything is created at the provider.
#[tokio::test]
async fn mounts_outside_the_roots_live_mounts_and_unbounded_ttls_are_refused() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, _) = h.client().await;
    let inside = h.env.mount_dir("proj");
    let outside = h.env.base.join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    let tool = h.env.base.join("tools/kit");
    fs::create_dir_all(&tool).unwrap();

    // A synced mount reads and writes the host folder: the mount roots apply to it.
    let e = c
        .err("sandbox.create", create(json!([synced(&outside, "rw")])))
        .await;
    assert_eq!(code(&e), MOUNT_NOT_ALLOWED, "{e}");
    assert_eq!(e["data"]["path"], json!(outside), "{e}");
    let e = c
        .err("sandbox.create", create(json!([synced(&outside, "ro")])))
        .await;
    assert_eq!(code(&e), MOUNT_NOT_ALLOWED, "{e}");
    // Read-write beneath a read-only root.
    let e = c
        .err("sandbox.create", create(json!([synced(&tool, "rw")])))
        .await;
    assert_eq!(code(&e), MOUNT_NOT_ALLOWED, "{e}");

    // A live mount is never turned into a copy: the client must ask for `synced`.
    let live = json!([{"path": inside, "mode": "rw"}]);
    let e = c.err("sandbox.create", create(live)).await;
    assert_eq!(code(&e), POLICY_UNENFORCEABLE, "{e}");
    let detail = e["data"]["detail"].as_str().unwrap();
    assert!(detail.contains("delivery: synced"), "{detail}");
    let explicit = json!([{"path": inside, "mode": "rw", "delivery": "live"}]);
    let e = c.err("sandbox.create", create(explicit)).await;
    assert_eq!(code(&e), POLICY_UNENFORCEABLE, "{e}");

    // A provider session cannot be unbounded, and no TTL may reach past it.
    let e = c
        .err(
            "sandbox.create",
            json!({"template": "base", "ttl_secs": null}),
        )
        .await;
    assert_eq!(code(&e), POLICY_UNENFORCEABLE, "{e}");
    let e = c
        .err(
            "sandbox.create",
            json!({"template": "base", "ttl_secs": 86_400}),
        )
        .await;
    assert_eq!(code(&e), LIMIT_EXCEEDED, "{e}");
    assert_eq!(e["data"], json!({"what": "ttl_secs", "limit": 86_280}));
    // Forwards are not served on this backend.
    let e = c
        .err(
            "sandbox.create",
            json!({"template": "base", "ttl_secs": 600, "forwards": [{"guest_port": 5432}]}),
        )
        .await;
    assert_eq!(code(&e), POLICY_UNENFORCEABLE, "{e}");

    assert_eq!(
        h.env.fake.count(Op::Create),
        0,
        "nothing reached the provider"
    );
    assert!(
        c.ok("sandbox.list", json!({}))
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    h.stop().await.unwrap();
}

#[tokio::test]
async fn synced_mounts_sync_on_demand_and_a_destroy_keeps_what_it_cannot_copy_back() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, _) = h.client().await;
    // Notifications go to every control connection of the uid; this one only listens.
    let (mut watcher, _) = h.client().await;
    let proj = h.env.mount_dir("proj");
    let kit = h.env.base.join("tools/kit");
    fs::create_dir_all(&kit).unwrap();

    let mut rw = synced(&proj, "rw");
    rw["ignore"] = json!(["node_modules/"]);
    let sb = c
        .ok(
            "sandbox.create",
            create(json!([rw.clone(), synced(&kit, "ro")])),
        )
        .await;
    let id = sb["sandbox_id"].clone();
    assert_eq!(sb["backend"], "vercel");
    // The mounts as they were asked for, at the resolved paths.
    assert_eq!(sb["mounts"], json!([rw, synced(&kit, "ro")]), "{sb}");
    let name = h.env.only_sandbox();
    // Without `user` the sandbox runs as the backend's sandbox user (`[vercel] sandbox_user`),
    // not as the client's uid.
    let user = h.env.guest.prepared(&name).unwrap().user.unwrap();
    assert_eq!((user.uid, user.gid), (4242, 4242));
    // The read-only mount was sealed in the guest.
    assert_eq!(h.env.guest.sealed(&name), [kit.display().to_string()]);

    // Nothing changed yet: the read-write mount is copied back, the read-only one never.
    let r = c.ok("sandbox.sync", json!({"sandbox_id": id})).await;
    assert_eq!(r["mounts"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["mounts"][0]["path"], json!(proj), "{r}");
    assert_eq!(r["mounts"][0]["status"], "synced", "{r}");
    assert_eq!(r["mounts"][0]["error"], Value::Null, "{r}");

    // "The sandbox writes." On the fake that is the host folder too, so the host tree
    // counts as changed since the copy in: refused, unless the caller says overwrite.
    fs::write(proj.join("a.txt"), "made in the sandbox\n").unwrap();
    fs::create_dir_all(proj.join("node_modules/x")).unwrap();
    fs::write(proj.join("node_modules/x/big.js"), "ignored\n").unwrap();
    let r = c.ok("sandbox.sync", json!({"sandbox_id": id})).await;
    assert_eq!(r["mounts"][0]["status"], "conflict", "{r}");
    assert_eq!(r["mounts"][0]["files"], 0, "{r}");
    assert!(r["mounts"][0]["error"].is_string(), "{r}");
    let r = c
        .ok(
            "sandbox.sync",
            json!({"sandbox_id": id, "paths": [proj], "on_conflict": "overwrite"}),
        )
        .await;
    let m = &r["mounts"][0];
    assert_eq!(r["mounts"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(
        (&m["path"], &m["status"], &m["error"]),
        (&json!(proj), &json!("synced"), &Value::Null),
        "{r}"
    );
    // The ignored folder is not copied.
    assert_eq!((&m["files"], &m["bytes"]), (&json!(1), &json!(20)), "{r}");
    assert_eq!(
        fs::read_to_string(proj.join("node_modules/x/big.js")).unwrap(),
        "ignored\n",
        "an ignored host path is left as it is"
    );

    // `paths` must name read-write synced mounts of this sandbox.
    for bad in [
        json!([kit]),
        json!([h.env.base.join("mounts/other")]),
        json!(["relative"]),
    ] {
        let e = c
            .err("sandbox.sync", json!({"sandbox_id": id, "paths": bad}))
            .await;
        assert_eq!(code(&e), INVALID_PARAMS, "{bad}: {e}");
    }
    let e = c.err("sandbox.sync", json!({"sandbox_id": new_id()})).await;
    assert_eq!(code(&e), SANDBOX_NOT_FOUND, "{e}");

    // A destroy copies back first. When that cannot be done the sandbox stays: it holds the
    // only copy.
    fs::write(proj.join("b.txt"), "later\n").unwrap();
    let e = c.err("sandbox.destroy", json!({"sandbox_id": id})).await;
    assert_eq!(code(&e), SYNC_FAILED, "{e}");
    let detail = e["data"]["detail"].as_str().unwrap();
    assert!(detail.contains("was not destroyed"), "{detail}");
    assert_eq!(
        c.ok("sandbox.get", json!({"sandbox_id": id})).await["sandbox_id"],
        id
    );
    assert!(h.env.fake.sandbox(&name).is_some_and(|s| s.running));

    // `sync: "skip"` is the way out.
    let r = c
        .ok("sandbox.destroy", json!({"sandbox_id": id, "sync": "skip"}))
        .await;
    assert_eq!(r, json!({"destroyed": true}));
    let n = watcher.notification("sandbox.destroyed").await;
    assert_eq!(
        n,
        json!({"sandbox_id": id, "reason": "destroyed"}),
        "nothing lost: {n}"
    );
    assert!(h.env.fake.sandboxes().is_empty());
    h.stop().await.unwrap();
}

/// A destroy with nothing to refuse copies back and removes the sandbox at the provider.
#[tokio::test]
async fn a_plain_destroy_copies_back_and_removes_the_provider_sandbox() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, _) = h.client().await;
    let proj = h.env.mount_dir("proj");
    let sb = c
        .ok("sandbox.create", create(json!([synced(&proj, "rw")])))
        .await;
    let r = c
        .ok("sandbox.destroy", json!({"sandbox_id": sb["sandbox_id"]}))
        .await;
    assert_eq!(r, json!({"destroyed": true}));
    assert!(h.env.fake.sandboxes().is_empty());
    assert_eq!(h.env.fake.count(Op::Delete), 1);
    h.stop().await.unwrap();
}

#[tokio::test]
async fn a_second_sync_at_once_is_a_conflict() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, _) = h.client().await;
    let proj = h.env.mount_dir("proj");
    let sb = c
        .ok("sandbox.create", create(json!([synced(&proj, "rw")])))
        .await;
    let id = sb["sandbox_id"].clone();
    // Enough to keep one sync busy while the second request arrives: 96 MiB to pack,
    // send, unpack and commit.
    let big = fs::File::create(proj.join("big.bin")).unwrap();
    big.set_len(96 * 1024 * 1024).unwrap();
    drop(big);

    let params = json!({"sandbox_id": id, "on_conflict": "overwrite"});
    for rpc_id in [101, 102] {
        c.send(
            &json!({"jsonrpc": "2.0", "id": rpc_id, "method": "sandbox.sync",
                       "params": params}),
        )
        .await;
    }
    let (mut done, mut refused) = (Vec::new(), Vec::new());
    while done.len() + refused.len() < 2 {
        let r = tokio::time::timeout(Duration::from_secs(60), c.s.readable())
            .await
            .expect("both syncs answer in time");
        r.unwrap();
        let Some(m) = c.recv().await else {
            panic!("the server closed")
        };
        if m.get("id").is_none() {
            continue;
        }
        match m.get("error") {
            Some(e) => refused.push(e.clone()),
            None => done.push(m["result"].clone()),
        }
    }
    assert_eq!((done.len(), refused.len()), (1, 1), "{done:?} {refused:?}");
    assert_eq!(code(&refused[0]), CONFLICT, "{refused:?}");
    assert_eq!(done[0]["mounts"][0]["status"], "synced", "{done:?}");
    assert_eq!(done[0]["mounts"][0]["bytes"], 96 * 1024 * 1024);

    // One after the other is fine.
    let r = c.ok("sandbox.sync", params).await;
    assert_eq!(r["mounts"][0]["status"], "synced", "{r}");
    c.ok("sandbox.destroy", json!({"sandbox_id": id, "sync": "skip"}))
        .await;
    h.stop().await.unwrap();
}

/// The provider ends a session (its timeout, a stop from outside). The server finds out by
/// itself, removes the sandbox and says which mounts went with it.
#[tokio::test]
async fn a_sandbox_that_died_is_announced_as_backend_exit_with_its_lost_mounts() {
    let mut h = VercelHarness::new(Build::QuickReconnect).await;
    let (mut c, hello) = h.client().await;
    assert_eq!(hello["backend"], "vercel");
    let proj = h.env.mount_dir("proj");
    let kit = h.env.base.join("tools/kit");
    fs::create_dir_all(&kit).unwrap();
    let sb = c
        .ok(
            "sandbox.create",
            create(json!([synced(&proj, "rw"), synced(&kit, "ro")])),
        )
        .await;
    let id = sb["sandbox_id"].clone();
    let name = h.env.only_sandbox();

    assert!(h.env.fake.expire(&name).await);
    let n = c.notification("sandbox.destroyed").await;
    assert_eq!(
        n,
        json!({"sandbox_id": id, "reason": "backend_exit", "mounts_lost": [{"path": proj}]}),
        "the read-write mount is lost, the read-only one is not: {n}"
    );
    let e = c.err("sandbox.get", json!({"sandbox_id": id})).await;
    assert_eq!(code(&e), SANDBOX_NOT_FOUND, "{e}");
    assert!(
        c.ok("sandbox.list", json!({}))
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Stopped sandboxes stay listed at the provider until deleted: the teardown deleted it.
    assert!(h.env.fake.sandbox(&name).is_none());
    assert!(proj.is_dir(), "the host folder is intact");
    h.stop().await.unwrap();
}

/// The same found by a destroy: nothing is left to copy back from, so the destroy goes
/// through and the notification says why and what was lost.
#[tokio::test]
async fn a_destroy_of_a_dead_sandbox_goes_through_as_backend_exit() {
    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, _) = h.client().await;
    let (mut watcher, _) = h.client().await;
    let proj = h.env.mount_dir("proj");
    let sb = c
        .ok("sandbox.create", create(json!([synced(&proj, "rw")])))
        .await;
    let id = sb["sandbox_id"].clone();
    let name = h.env.only_sandbox();
    assert!(h.env.fake.expire(&name).await);

    // A sync of a dead sandbox fails per mount; the host is untouched.
    let r = c.ok("sandbox.sync", json!({"sandbox_id": id})).await;
    assert_eq!(r["mounts"][0]["status"], "failed", "{r}");

    let r = c.ok("sandbox.destroy", json!({"sandbox_id": id})).await;
    assert_eq!(r, json!({"destroyed": true}));
    let n = watcher.notification("sandbox.destroyed").await;
    assert_eq!(
        n,
        json!({"sandbox_id": id, "reason": "backend_exit", "mounts_lost": [{"path": proj}]}),
        "{n}"
    );
    assert!(h.env.fake.sandbox(&name).is_none());
    h.stop().await.unwrap();
}

#[tokio::test]
async fn ttl_changes_extend_the_provider_session_and_stop_at_its_limit() {
    let env = VercelEnv::start().await;
    // The plan's session limit, as `[vercel] max_session_secs` carries it: 45 min.
    let mut env = env;
    env.config.max_session_secs = 2700;
    let mut h = VercelHarness::on(env, Build::Sdk, |c| c.limits.default_ttl_secs = 3600).await;
    let (mut c, hello) = h.client().await;
    // Both the ceiling and the default follow the session limit (less 120 s).
    assert_eq!(hello["limits"]["max_ttl_secs"], 2580);
    assert_eq!(hello["limits"]["default_ttl_secs"], 2580);

    // A create without `ttl_secs` gets the capped default, which the provider accepts.
    let sb = c.ok("sandbox.create", json!({"template": "base"})).await;
    let id = sb["sandbox_id"].clone();
    let name = h.env.only_sandbox();
    assert_eq!(h.env.fake.sandbox(&name).unwrap().timeout_ms, 2_700_000);
    c.ok("sandbox.set_ttl", json!({"sandbox_id": id, "ttl_secs": 60}))
        .await;
    assert_eq!(
        h.env.fake.count(Op::ExtendTimeout),
        0,
        "shorter: no provider call"
    );

    let e = c
        .err(
            "sandbox.set_ttl",
            json!({"sandbox_id": id, "ttl_secs": 2581}),
        )
        .await;
    assert_eq!(code(&e), LIMIT_EXCEEDED, "{e}");
    assert_eq!(e["data"]["limit"], 2580);
    let e = c
        .err(
            "sandbox.set_ttl",
            json!({"sandbox_id": id, "ttl_secs": null}),
        )
        .await;
    assert_eq!(code(&e), POLICY_UNENFORCEABLE, "{e}");
    assert_eq!(h.env.fake.count(Op::ExtendTimeout), 0);
    c.ok("sandbox.destroy", json!({"sandbox_id": id})).await;
    h.stop().await.unwrap();
}

/// A server restart ends every cloud run: what a predecessor on the same state directory
/// left at the provider is stopped and deleted before the new server listens.
#[tokio::test]
async fn a_start_removes_the_provider_sandboxes_a_predecessor_left() {
    let env = VercelEnv::start().await;
    // The predecessor: same state directory, so the same instance id.
    let leftover = {
        let old: Sandcrab = env
            .builder(&Build::Sdk)
            .state_dir(env.state_dir())
            .templates_dir(env.base.join("templates"))
            .build()
            .unwrap();
        let backend = old.vercel_backend().unwrap();
        let name = backend.sandbox_name(SandboxId::new());
        env.fake
            .client()
            .create(&CreateSandbox {
                name: name.clone(),
                image: Some(IMAGE.to_owned()),
                ports: vec![7070],
                timeout: Duration::from_secs(720),
                vcpus: 1,
                region: None,
                network_policy: NetworkPolicy::DenyAll,
                tags: [
                    (TAG_MANAGED.to_owned(), "1".to_owned()),
                    (
                        TAG_INSTANCE.to_owned(),
                        backend.instance_id().as_str().to_owned(),
                    ),
                ]
                .into(),
            })
            .await
            .unwrap();
        name
    };
    assert!(env.fake.sandbox(&leftover).is_some());

    let mut h = VercelHarness::on(env, Build::Sdk, |_| {}).await;
    assert!(h.env.fake.sandbox(&leftover).is_none(), "removed at start");
    let (mut c, _) = h.client().await;
    assert!(
        c.ok("sandbox.list", json!({}))
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    h.stop().await.unwrap();
}
