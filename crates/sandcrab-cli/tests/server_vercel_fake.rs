//! `sandcrab server` (the binary) on the vercel backend, against the fake provider: one
//! config file carries the server's keys, `[sync]` and the `[vercel]` table. A raw client
//! says hello, creates a sandbox with a synced mount, syncs and destroys it.
//!
//! No credentials, no Docker and no network beyond loopback: the provider is
//! `sandcrab_backend_vercel::testing::FakeProvider`, started in this test process, and its
//! guests run a real `crabd` in-process behind a real WebSocket. Their filesystem is this
//! host's, so a synced mount's host folder and its copy in the sandbox are one directory
//! (it must be empty at create).
//!
//! ```text
//! cargo test -p sandcrab-cli --test server_vercel_fake
//! ```

#![cfg(feature = "vercel")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sandcrab_backend_vercel::api::Op;
use sandcrab_backend_vercel::testing::FakeProvider;
use sandcrab_backend_vercel::testing::guest::CrabdGuest;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const IMAGE: &str =
    "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Killed and reaped when the test ends, also on a panic.
struct ServerChild(Child);

impl Drop for ServerChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn call(s: &mut UnixStream, id: i64, method: &str, params: Value) -> Value {
    let body = serde_json::to_vec(
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .unwrap();
    s.write_all(&u32::try_from(body.len()).unwrap().to_be_bytes())
        .await
        .unwrap();
    s.write_all(&body).await.unwrap();
    let answer = async {
        loop {
            let mut h = [0u8; 4];
            s.read_exact(&mut h).await.unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(h) as usize];
            s.read_exact(&mut body).await.unwrap();
            let r: Value = serde_json::from_slice(&body).unwrap();
            // Notifications carry no id: skip them.
            if r.get("id").is_some() {
                break r;
            }
        }
    };
    let r = tokio::time::timeout(Duration::from_secs(30), answer)
        .await
        .unwrap_or_else(|_| panic!("{method}: no answer in time"));
    r.get("result")
        .cloned()
        .unwrap_or_else(|| panic!("{method}: {r}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The config file: the server's keys, `[sync]` and `[vercel]` in one place.
fn write_config(base: &Path, fake: &FakeProvider) -> std::path::PathBuf {
    let crabd = base.join("host-crabd");
    std::fs::write(&crabd, b"stand-in for a static crabd\n").unwrap();
    let token = base.join("token");
    std::fs::write(&token, FakeProvider::TOKEN).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let template = base.join("templates/base");
    std::fs::create_dir_all(&template).unwrap();
    std::fs::write(template.join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        template.join("sandcrab.toml"),
        format!(
            "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\n\
             [resources]\nvcpu = 1\nmemory_mb = 2048\ndisk_mb = 2048\n\n\
             [workspace]\nworkdir = \"{}\"\n",
            base.join("guest/home").display()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(base.join("mounts")).unwrap();
    let path = base.join("server.toml");
    std::fs::write(
        &path,
        format!(
            "socket = \"{base}/sock/server.sock\"\nbackend = \"vercel\"\n\
             state_dir = \"{base}/state\"\ntemplates_dirs = [\"{base}/templates\"]\n\n\
             [limits]\ndefault_ttl_secs = 600\n\n\
             [[mount_roots]]\npath = \"{base}/mounts\"\nmode = \"rw\"\n\n\
             [sync]\nmax_concurrent = 2\n\n\
             [vercel]\nteam_id = \"{team}\"\nproject_id = \"{project}\"\n\
             token_file = \"{token}\"\napi_base = \"{api}\"\nmax_session_secs = 2700\n\
             crabd = \"upload\"\ncrabd_path = \"{crabd}\"\ncrabd_sha256 = \"{sha}\"\n\n\
             [vercel.images]\nbase = \"{IMAGE}\"\n",
            base = base.display(),
            team = FakeProvider::TEAM_ID,
            project = FakeProvider::PROJECT_ID,
            token = token.display(),
            api = fake.base_url(),
            crabd = crabd.display(),
            sha = sha256_hex(&std::fs::read(&crabd).unwrap()),
        ),
    )
    .unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_binary_serves_synced_mounts_on_the_fake_provider() {
    let tmp = tempfile::Builder::new()
        .prefix("sc-vf")
        .tempdir_in("/tmp")
        .unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let fake = FakeProvider::start_with(Arc::new(CrabdGuest::new())).await;
    let config = write_config(&base, &fake);
    let socket = base.join("sock/server.sock");

    // The backend and its table come from the file: no --backend, no --vercel-config.
    let mut server = ServerChild(
        Command::new(env!("CARGO_BIN_EXE_sandcrab"))
            .arg("server")
            .arg("--config")
            .arg(&config)
            .arg("--lifeline-stdin")
            .env_remove("SANDCRAB_BACKEND")
            .env_remove("SANDCRAB_HOME")
            .env_remove("SANDCRAB_VERCEL_TOKEN")
            .env_remove("SANDCRAB_VERCEL_CONFIG")
            .env("SANDCRAB_TEMPLATE_PINS", base.join("pins"))
            .stdin(Stdio::piped())
            .spawn()
            .expect("start sandcrab server"),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut s = loop {
        if let Ok(s) = UnixStream::connect(&socket).await {
            break s;
        }
        assert!(Instant::now() < deadline, "the server did not start");
        assert!(server.0.try_wait().unwrap().is_none(), "the server exited");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let hello = call(
        &mut s,
        1,
        "server.hello",
        json!({"client": "test", "api_version": "1.1"}),
    )
    .await;
    assert_eq!(hello["backend"], "vercel", "{hello}");
    assert!(
        hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!("sync")),
        "{hello}"
    );
    // `[vercel] max_session_secs = 2700` caps the TTL ceiling (less the 120 s kept for the
    // copy back); the default TTL is the config's.
    assert_eq!(hello["limits"]["max_ttl_secs"], 2580, "{hello}");
    assert_eq!(hello["limits"]["default_ttl_secs"], 600, "{hello}");
    let caps = call(&mut s, 2, "server.capabilities", json!({})).await;
    assert_eq!(
        (&caps["mounts_live"], &caps["mounts_synced"]),
        (&json!(false), &json!(true)),
        "{caps}"
    );

    let proj = base.join("mounts/proj");
    std::fs::create_dir_all(&proj).unwrap();
    let mount = json!({"path": proj, "mode": "rw", "delivery": "synced"});
    let sb = call(
        &mut s,
        3,
        "sandbox.create",
        json!({"template": "base", "mounts": [mount]}),
    )
    .await;
    let id = sb["sandbox_id"].clone();
    assert_eq!(sb["mounts"], json!([mount]), "{sb}");
    assert_eq!(fake.sandboxes().len(), 1);

    let r = call(&mut s, 4, "sandbox.sync", json!({"sandbox_id": id})).await;
    assert_eq!(r["mounts"][0]["path"], json!(proj), "{r}");
    assert_eq!(r["mounts"][0]["status"], "synced", "{r}");
    let r = call(&mut s, 5, "sandbox.destroy", json!({"sandbox_id": id})).await;
    assert_eq!(r, json!({"destroyed": true}));
    assert!(fake.sandboxes().is_empty());

    // The lifeline: closing stdin stops the server; a sandbox still alive goes with it.
    call(&mut s, 6, "sandbox.create", json!({"template": "base"})).await;
    assert_eq!(fake.sandboxes().len(), 1);
    drop(server.0.stdin.take());
    let exited = tokio::task::spawn_blocking(move || {
        let mut server = server;
        server.0.wait().map(|st| st.success())
    });
    let ok = tokio::time::timeout(Duration::from_secs(30), exited)
        .await
        .expect("the server stops in time")
        .unwrap()
        .unwrap();
    assert!(ok, "a clean exit");
    assert!(fake.sandboxes().is_empty(), "{:?}", fake.sandboxes());
    assert!(!socket.exists());
    assert!(fake.count(Op::Delete) >= 2);
}
