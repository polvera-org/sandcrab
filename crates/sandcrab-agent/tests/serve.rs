//! Startup refusals must happen before opening a listener or starting a backend.
use std::process::Command;

#[test]
fn loopback_tcp_requires_a_bearer_token() {
    let state = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_crab"))
        .env_clear()
        .env("SANDCRAB_HOME", state.path())
        .args(["serve", "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.to_lowercase().contains("bearer"), "{error}");
}

#[test]
fn refuses_non_loopback_even_with_token() {
    let output = Command::new(env!("CARGO_BIN_EXE_crab"))
        .env_clear()
        .args([
            "serve",
            "--listen",
            "0.0.0.0:0",
            "--bearer-token",
            "test-token",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("loopback"));
}

/// `chatgpt` is refused, signed in or not (Sign in with ChatGPT terms, section 3.1), before
/// any listener opens or any token is read.
#[test]
fn refuses_provider_chatgpt() {
    let state = tempfile::tempdir().unwrap();
    let agent = state.path().join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    for signed_in in [false, true] {
        if signed_in {
            // Only its existence counts here: it is never read.
            let file = agent.join("chatgpt.json");
            std::fs::write(&file, "{}").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let output = Command::new(env!("CARGO_BIN_EXE_crab"))
            .env_clear()
            .args(["--state-dir"])
            .arg(state.path())
            .args(["--provider", "chatgpt", "--model", "gpt-example", "serve"])
            .args(["--fake-executor", "--no-orphan-watch"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{error}");
        assert!(
            error.contains("not available in `crab serve`") && error.contains("3.1"),
            "{error}"
        );
        assert!(!error.contains("listening on"), "{error}");
    }
}

use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn routes(unix: bool) {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let model = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let (waiting, entered) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let fake = tokio::spawn(async move {
        let (mut conn, _) = model.accept().await.unwrap();
        let mut reader = tokio::io::BufReader::new(&mut conn);
        let mut len = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                len = n.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; len];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut request)
            .await
            .unwrap();
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        conn.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
        let (_pending, _) = model.accept().await.unwrap();
        waiting.send(()).unwrap();
        released.await.unwrap();
    });
    let state = tempfile::tempdir().unwrap();
    let mounts = tempfile::tempdir().unwrap();
    let allowed = mounts.path().canonicalize().unwrap();
    let bin = env!("CARGO_BIN_EXE_crab");
    let start = || {
        let mut cmd = Command::new(bin);
        cmd.env_clear().current_dir(state.path()).args([
            "--state-dir",
            ".",
            "--provider",
            "openai-compatible",
            "--base-url",
            &model_url,
            "--model",
            "test-model",
            "serve",
            "--fake-executor",
            "--no-orphan-watch",
        ]);
        if unix {
            cmd.arg("--allowed-roots").arg(&allowed);
        }
        if !unix {
            cmd.args(["--listen", "127.0.0.1:0", "--bearer-token", "test-token"]);
        }
        let mut daemon = Daemon(cmd.stderr(Stdio::piped()).spawn().unwrap());
        let stderr = daemon.0.stderr.take().unwrap();
        let mut url = None;
        for line in BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if let Some(addr) = line.strip_prefix("listening on ") {
                url = Some(if unix {
                    "http://localhost".to_owned()
                } else {
                    format!("http://{addr}")
                });
                break;
            }
        }
        (daemon, url.expect("daemon announced readiness"))
    };
    let (daemon, url) = start();
    let client = if unix {
        let path = state.path().join("agent/serve.sock");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        // Connect through a short relative path even when the test runner has a long TMPDIR.
        let fd = std::fs::File::open(state.path()).unwrap();
        #[cfg(target_os = "linux")]
        let path = std::path::PathBuf::from(format!(
            "/proc/self/fd/{}/agent/serve.sock",
            std::os::fd::AsRawFd::as_raw_fd(&fd)
        ));
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .unix_socket(path)
            .build()
            .unwrap();
        (client, Some(fd))
    } else {
        (reqwest::Client::builder().no_proxy().build().unwrap(), None)
    };
    let http = &client.0;
    if !unix {
        for token in ["", "wrong"] {
            let res = http
                .get(format!("{url}/v1/models"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 401);
        }
    }
    let get = |url: String| http.get(url).bearer_auth("test-token");
    assert_eq!(
        get(format!("{url}/v1/models"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mount = |path: &std::path::Path| json!({"host":path,"guest":path,"read_only":true});
    let mut create = json!({"input":"hi","metadata":{"tag":"a"}});
    for bad in [state.path(), &state.path().join("agent/sessions")] {
        let res = http
            .post(format!("{url}/v1/responses"))
            .bearer_auth("test-token")
            .body(json!({"input":"bad","sandcrab":{"mounts":[mount(bad)]}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
    }
    if unix {
        create["sandcrab"] = json!({"mounts":[mount(&allowed)]});
    }
    let res = http
        .post(format!("{url}/v1/responses"))
        .bearer_auth("test-token")
        .body(create.to_string())
        .send()
        .await
        .unwrap();
    let sid = res.headers()["x-sandcrab-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let obj: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(obj["status"], "completed", "{obj}");
    assert_eq!(obj["metadata"], json!({"tag":"a"}));
    let id = obj["id"].as_str().unwrap();
    let endpoint = format!("/v1/responses/{id}?stream=true&starting_after=0");
    let replay = get(format!("{url}{endpoint}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(replay.contains("response.completed"));
    let background: Value = serde_json::from_str(
        &http
            .post(format!("{url}/v1/responses"))
            .bearer_auth("test-token")
            .body(json!({"input":"wait","background":true,"previous_response_id":id}).to_string())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        matches!(
            background["status"].as_str(),
            Some("in_progress" | "queued")
        ),
        "{background}"
    );
    entered.await.unwrap();
    let live = get(format!(
        "{url}/v1/responses/{}?stream=true",
        background["id"].as_str().unwrap()
    ))
    .send()
    .await
    .unwrap();
    assert_eq!(
        live.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let busy = http
        .post(format!("{url}/v1/responses"))
        .bearer_auth("test-token")
        .body(json!({"input":"concurrent","previous_response_id":id}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(busy.status(), 409);
    assert_eq!(
        http.patch(format!("{url}/v1/sessions/{sid}"))
            .bearer_auth("test-token")
            .body(json!({"title":"during run"}).to_string())
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let cancel = format!(
        "{url}/v1/responses/{}/cancel",
        background["id"].as_str().unwrap()
    );
    for _ in 0..2 {
        let result: Value = serde_json::from_str(
            &http
                .post(&cancel)
                .bearer_auth("test-token")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result["status"], "cancelled", "{result}");
    }
    assert!(live.text().await.unwrap().contains("response.incomplete"));
    release.send(()).unwrap();
    fake.await.unwrap();
    drop(daemon);
    let (_daemon, url) = start();
    assert_eq!(
        get(format!("{url}{endpoint}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        replay
    );
    let endpoint = format!("{url}/v1/sessions/{sid}");
    assert_eq!(get(endpoint.clone()).send().await.unwrap().status(), 200);
    assert_eq!(
        http.patch(&endpoint)
            .bearer_auth("test-token")
            .body(r#"{"title":"renamed"}"#)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        http.delete(&endpoint)
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(get(endpoint).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn tcp_routes_and_persistent_replay() {
    routes(false).await;
}
#[tokio::test]
async fn unix_routes_and_persistent_replay() {
    routes(true).await;
}
