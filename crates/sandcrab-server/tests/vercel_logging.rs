//! The secrets of the vercel backend never reach the server's log, at debug level: the port
//! URL of a sandbox, its `crabd` token, and the provider token. Nor do they reach a client
//! in an answer. A server on the fake provider creates, syncs, loses its connections, is
//! refused a create and destroys under a debug-level subscriber; the captured log is searched.
//! Its own test binary, because the subscriber is global.

mod common;

use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};

use common::vercel::{Build, VercelHarness};
use common::*;
use sandcrab_backend_vercel::api::Op;
use sandcrab_backend_vercel::testing::{FakeProvider, Fault};
use serde_json::json;

#[derive(Clone)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_port_url_and_both_tokens_never_reach_a_debug_log_or_a_client() {
    let buf = Buf(Arc::default());
    let sink = buf.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish(),
    )
    .unwrap();

    let mut h = VercelHarness::new(Build::Sdk).await;
    let (mut c, hello) = h.client().await;
    // Everything a client was sent.
    let mut shown = hello.to_string();
    let proj = h.env.mount_dir("proj");
    let mounts = json!([{"path": proj, "mode": "rw", "delivery": "synced"}]);
    let sb = c
        .ok(
            "sandbox.create",
            json!({"template": "base", "ttl_secs": 600, "mounts": mounts}),
        )
        .await;
    shown.push_str(&sb.to_string());
    let id = sb["sandbox_id"].clone();
    let name = h.env.only_sandbox();

    let crabd_token = h.env.guest.token(&name).unwrap().expose().to_owned();
    let info = h.env.fake.client().sandbox(&name).await.unwrap();
    let url = info.routes[0].url.expose().to_owned();
    let authority = url.trim_start_matches("http://").to_owned();
    assert!(authority.starts_with("127.0.0.1:"), "the guest's port");
    assert!(
        !h.env.fake.base_url().contains(&authority),
        "not the provider's"
    );

    for method in ["sandbox.get", "sandbox.sync"] {
        let r = c.call(method, json!({"sandbox_id": id})).await;
        shown.push_str(&r.to_string());
    }
    shown.push_str(&c.ok("sandbox.list", json!({})).await.to_string());
    shown.push_str(&c.ok("server.capabilities", json!({})).await.to_string());

    // A sync over connections that were cut, and one into a port that refuses.
    fs::write(proj.join("a.txt"), "x\n").unwrap();
    h.env.guest.cut_connections(&name);
    let sync = json!({"sandbox_id": id, "on_conflict": "overwrite"});
    shown.push_str(&c.call("sandbox.sync", sync.clone()).await.to_string());
    h.env.guest.set_unreachable(&name, true);
    h.env.guest.cut_connections(&name);
    shown.push_str(&c.call("sandbox.sync", sync.clone()).await.to_string());
    // A process on a sandbox that cannot be reached.
    let (_, r) = Client::spawn(&h.socket, &spawn_params(&id, &["true"], json!({}))).await;
    shown.push_str(&format!("{r:?}"));
    // A destroy that cannot copy back, then one that does not try.
    let r = c.call("sandbox.destroy", json!({"sandbox_id": id})).await;
    shown.push_str(&r.to_string());
    h.env.guest.set_unreachable(&name, false);
    shown.push_str(&c.call("sandbox.sync", sync).await.to_string());
    let r = c
        .call("sandbox.destroy", json!({"sandbox_id": id, "sync": "skip"}))
        .await;
    shown.push_str(&r.to_string());

    // A create the provider refuses: its message reaches the client, its token does not.
    h.env.fake.fail_next_on(Op::Create, Fault::PaymentRequired);
    let e = c
        .err(
            "sandbox.create",
            json!({"template": "base", "ttl_secs": 600}),
        )
        .await;
    shown.push_str(&e.to_string());
    h.stop().await.unwrap();

    let log = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
    for line in ["sandbox created", "sandbox synced", "request failed"] {
        assert!(log.contains(line), "the log was captured ({line}):\n{log}");
    }
    for (what, text) in [("log", &log), ("answers to the client", &shown)] {
        assert!(
            !text.contains(&crabd_token),
            "the crabd token is in the {what}:\n{text}"
        );
        assert!(
            !text.contains(&authority),
            "the port URL is in the {what}:\n{text}"
        );
        assert!(
            !text.contains(FakeProvider::TOKEN),
            "the provider token is in the {what}:\n{text}"
        );
    }
}
