//! `rsync` over `ssh` into a sandbox of a real `sandcrab server`, with no port in the sandbox:
//! each SSH connection is the stdin and stdout of an `sshd -i` that `process.spawn` started
//! there (docs/server.md, "SSH into a sandbox").
//!
//! On the fake provider (Linux; no Docker, no credentials) the sandbox is a real `crabd` whose
//! programs run on this host, so it needs `sshd`, `ssh` and `rsync` here and skips without
//! them (`SANDCRAB_SSH_REQUIRED=1`: fails instead):
//!
//! ```text
//! cargo test -p sandcrab-cli --test server_ssh
//! ```
//!
//! On Docker or libkrun the sandbox is the `general` template. It needs `ssh` and `rsync` on this
//! host, what `e2e_server.rs` needs, and the pinned `general` template. On Docker run it as uid
//! 1000 or root: the sandbox user is 1000, and another user cannot reach its `crabd` socket.
//!
//! ```text
//! scripts/build-crabd.sh && templates/build.sh general
//! cargo test -p sandcrab-cli --test server_ssh -- --ignored --nocapture
//! ```
//!
//! libkrun: the same with `SANDCRAB_E2E_BACKEND=libkrun` and `SANDCRAB_E2E_HOME` (a prepared
//! `SANDCRAB_HOME`, see `sdk/typescript/test/e2e/README.md`).

#![cfg(feature = "vercel")]

#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use sandcrab_backend_vercel::testing::FakeProvider;
#[cfg(target_os = "linux")]
use sandcrab_backend_vercel::testing::guest::CrabdGuest;
use sandcrab_sdk::core::ProcessEvent;
use sandcrab_sdk::protocol::api::{ProcessSpawnParams, SandboxCreate, SandboxListParams};
use sandcrab_sdk::protocol::{ProcessExit, ProcessOpenParams};
use sandcrab_sdk::server_client::ServerClient;
use sandcrab_sdk::{StderrMode, StdinMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// More than any buffer on the way, and not a multiple of a record.
const BIG: usize = 32 * 1024 * 1024 + 7;

/// Prints the user, a new private directory and the public host key made in it. The key that
/// may log in comes on stdin. The directory is outside every mount.
const SETUP: &str = r#"set -e; umask 077; d=$(mktemp -dt ssh.XXXXXX)
cat > "$d/authorized_keys"; ssh-keygen -q -t ed25519 -N '' -f "$d/host_key"
id -un; echo "$d"; cat "$d/host_key.pub""#;

/// Killed and reaped when the test ends, also on a panic.
struct ServerChild(Child);

impl Drop for ServerChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `sandcrab server` with `config` (its `socket` is `<base>/sock/s`), once it accepts.
async fn start(base: &Path, config: &str) -> (ServerChild, ServerClient) {
    let file = base.join("server.toml");
    let socket = base.join("sock/s");
    let config = format!("socket = {socket:?}\n{config}");
    std::fs::write(&file, config).unwrap();
    let mut server = ServerChild(
        Command::new(env!("CARGO_BIN_EXE_sandcrab"))
            .args(["server", "--lifeline-stdin", "--config"])
            .arg(&file)
            .env_remove("SANDCRAB_BACKEND")
            .env_remove("SANDCRAB_VERCEL_TOKEN")
            .stdin(Stdio::piped())
            .spawn()
            .expect("start sandcrab server"),
    );
    let client = ServerClient::new(&socket);
    let deadline = Instant::now() + Duration::from_secs(60);
    while client.list(&SandboxListParams::default()).await.is_err() {
        assert!(Instant::now() < deadline, "the server did not start");
        assert!(server.0.try_wait().unwrap().is_none(), "the server exited");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (server, client)
}

/// A program in the sandbox, in its default directory, with piped stdin.
fn program(sandbox_id: &str, argv: &[&str]) -> ProcessSpawnParams {
    let argv = argv.iter().map(|a| (*a).to_owned()).collect();
    let mut open = ProcessOpenParams::new(uuid::Uuid::new_v4().to_string(), argv);
    open.env.insert("PATH".into(), PATH.into());
    open.stdin = StdinMode::Pipe;
    ProcessSpawnParams {
        sandbox_id: sandbox_id.to_owned(),
        open,
    }
}

/// Run a program to its end: its stdout.
async fn output_of(client: &ServerClient, params: ProcessSpawnParams, input: &[u8]) -> Vec<u8> {
    let argv = params.open.argv.clone();
    let output = read_output(client, params, input);
    let output = tokio::time::timeout(Duration::from_secs(120), output).await;
    output.unwrap_or_else(|_| panic!("{argv:?} did not end"))
}

async fn read_output(client: &ServerClient, params: ProcessSpawnParams, input: &[u8]) -> Vec<u8> {
    let (mut stdin, mut output) = client.spawn(&params).await.unwrap();
    stdin.write(input).await.unwrap();
    stdin.close().await.unwrap();
    let mut got = Vec::new();
    loop {
        match output.next().await.unwrap() {
            Some(ProcessEvent::Stdout(d)) => got.extend_from_slice(&d),
            Some(ProcessEvent::Exit(exit)) => {
                assert_eq!(exit.code, Some(0), "{:?}: {exit:?}", params.open.argv);
                return got;
            }
            other => panic!("{other:?}"),
        }
    }
}

/// Carry one connection of the SSH client as the stdin and stdout of `sshd`.
async fn carry(client: ServerClient, sshd: ProcessSpawnParams, conn: TcpStream) -> ProcessExit {
    let (mut stdin, mut output) = client.spawn(&sshd).await.unwrap();
    let (mut from_ssh, mut to_ssh) = conn.into_split();
    let up = async {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n @ 1..) = from_ssh.read(&mut buf).await {
            if stdin.write(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = stdin.close().await;
        std::future::pending::<()>().await;
    };
    let down = async {
        loop {
            match output.next().await.unwrap() {
                // A client that is gone does not read the last bytes; the exit still comes.
                Some(ProcessEvent::Stdout(d)) => drop(to_ssh.write_all(&d).await),
                Some(ProcessEvent::Exit(exit)) => break exit,
                other => panic!("{other:?}"),
            }
        }
    };
    tokio::select! {
        exit = down => exit,
        () = up => unreachable!(),
    }
}

/// `n` bytes that neither ssh nor rsync can shorten (xorshift64).
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let words = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    });
    words.flatten().take(n).collect()
}

async fn run(cmd: &mut Command) -> std::process::Output {
    let mut cmd = tokio::process::Command::from(std::mem::replace(cmd, Command::new("true")));
    let run = cmd.stdin(Stdio::null()).kill_on_drop(true).output();
    tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .expect("ends in time")
        .unwrap()
}

/// The proof, on any backend: a file goes in and comes back, byte for byte. `sshd` and
/// `rsync` are those of the sandbox, and `tmp` is its temporary directory.
async fn rsync_in_and_out(
    base: &Path,
    client: &ServerClient,
    create: &SandboxCreate,
    sshd: &str,
    rsync: &str,
    tmp: &str,
) {
    // No forward, and no network: `sshd` could not be reached through a port.
    let sandbox = client.create(create).await.unwrap().sandbox_id;

    let key = base.join("id");
    let made = run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key))
    .await;
    assert!(made.status.success(), "{made:?}");
    let public = std::fs::read(base.join("id.pub")).unwrap();
    let mut setup = program(&sandbox, &["sh", "-c", SETUP]);
    setup.open.env.insert("TMPDIR".into(), tmp.into());
    let setup = output_of(client, setup, &public).await;
    let setup = String::from_utf8(setup).unwrap();
    let [user, dir, host_key] = setup.lines().collect::<Vec<_>>()[..] else {
        panic!("{setup}");
    };
    std::fs::write(base.join("known_hosts"), format!("workbench {host_key}\n")).unwrap();

    // The caller's side: what its SSH client connects to. Nothing listens in the sandbox.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (exits, mut ended) = mpsc::unbounded_channel();
    let accept = tokio::spawn({
        let (client, sandbox) = (client.clone(), sandbox.clone());
        let options = [
            format!("HostKey={dir}/host_key"),
            format!("AuthorizedKeysFile={dir}/authorized_keys"),
            // `/tmp`, like the home and `/workspace` of a template, is writable by everyone, and
            // `sshd` refuses a key file below such a directory by default.
            "StrictModes=no".to_owned(),
            // `sshd` gives a session nothing of the image's environment.
            "SetEnv=LC_ALL=C.UTF-8 PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright".to_owned(),
            // `scp` and `sftp`.
            "Subsystem=sftp internal-sftp".to_owned(),
            // Only the key logs in, and nothing is forwarded, the client's agent included.
            "DisableForwarding=yes".to_owned(),
            "PasswordAuthentication=no".to_owned(),
            "KbdInteractiveAuthentication=no".to_owned(),
            "PermitRootLogin=no".to_owned(),
        ];
        let mut argv = vec![sshd.to_owned()];
        argv.extend(["-i", "-e", "-f", "/dev/null"].map(str::to_owned));
        argv.extend(options.into_iter().flat_map(|o| ["-o".to_owned(), o]));
        async move {
            loop {
                let (conn, _) = listener.accept().await.unwrap();
                let mut sshd = program(&sandbox, &[]);
                sshd.open.argv.clone_from(&argv);
                sshd.open.stderr = StderrMode::Tail;
                let (client, exits) = (client.clone(), exits.clone());
                tokio::spawn(async move { exits.send(carry(client, sshd, conn).await) });
            }
        }
    });
    let ssh = format!(
        "ssh -F none -o Port={port} -i {key} -o BatchMode=yes -o IdentitiesOnly=yes \
         -o HostKeyAlias=workbench -o UserKnownHostsFile={known} -o StrictHostKeyChecking=yes",
        key = key.display(),
        known = base.join("known_hosts").display(),
    );

    // A command: its environment, output, stderr and exit code come through.
    let (program_name, args) = ssh.split_once(' ').unwrap();
    let out = run(Command::new(program_name)
        .args(args.split(' '))
        .arg(format!("{user}@127.0.0.1"))
        .arg("printf %s $PLAYWRIGHT_BROWSERS_PATH; printf err >&2; exit 7"))
    .await;
    // No exit when `carry` failed: its panic is printed above.
    let mut sshd_exit = async || {
        let exit = tokio::time::timeout(Duration::from_secs(10), ended.recv()).await;
        exit.expect("sshd ends with its connection").unwrap()
    };
    let exit = sshd_exit().await;
    assert_eq!(out.stdout, b"/opt/ms-playwright", "{out:?} {exit:?}");
    assert!(out.stderr.ends_with(b"err"), "{out:?}");
    assert_eq!(out.status.code(), Some(7), "{out:?}");

    let data = noise(BIG);
    let (src, back) = (base.join("src"), base.join("back"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("big"), &data).unwrap();
    std::fs::write(src.join("empty"), b"").unwrap();
    let remote = format!("{user}@127.0.0.1:{dir}/copy/");
    let copy = async |from: &str, to: &str| {
        let t = Instant::now();
        let out = run(Command::new("rsync").args(["-a", "-e", &ssh]).args([
            &format!("--rsync-path={rsync}"),
            from,
            to,
        ]))
        .await;
        assert!(out.status.success(), "rsync {from} {to}: {out:?}");
        eprintln!("rsync of {BIG} bytes: {:?}", t.elapsed());
    };
    copy(&format!("{}/", src.display()), &remote).await;
    // Seen from inside, not through ssh.
    let inside = program(&sandbox, &["cat", &format!("{dir}/copy/big")]);
    assert!(output_of(client, inside, b"").await == data, "copied in");
    copy(&remote, &format!("{}/", back.display())).await;
    assert!(std::fs::read(back.join("big")).unwrap() == data, "and back");
    assert_eq!(std::fs::read(back.join("empty")).unwrap(), b"");

    // `scp` speaks SFTP.
    let out = run(Command::new("scp")
        .args(args.split(' '))
        .arg(src.join("big"))
        .arg(format!("{user}@127.0.0.1:{dir}/scp")))
    .await;
    assert!(out.status.success(), "{out:?}");
    let inside = program(&sandbox, &["cat", &format!("{dir}/scp")]);
    assert!(output_of(client, inside, b"").await == data, "scp");

    let refused = async |options: &[&str], why: &str| {
        let out = run(Command::new("ssh")
            .args(args.split(' '))
            .args(options)
            .arg(format!("{user}@127.0.0.1")))
        .await;
        assert_eq!(out.status.code(), Some(255), "{options:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(why), "{options:?}: {stderr}");
    };
    let forward = format!("127.0.0.1:{port}");
    refused(&["-W", &forward], "administratively prohibited").await;
    // Without the key, no other way to log in is offered.
    refused(&["-o", "PubkeyAuthentication=no"], "denied (publickey).").await;

    // A client that forwards its agent lends it to nobody.
    let out = run(Command::new("ssh-agent")
        .args(["ssh", "-A"])
        .args(args.split(' '))
        .arg(format!("{user}@127.0.0.1"))
        .arg("echo ${SSH_AUTH_SOCK-none}"))
    .await;
    assert_eq!(out.stdout, b"none\n", "{out:?}");

    // Each `sshd` ended with its connection and left nothing running.
    for _ in 0..6 {
        let exit = sshd_exit().await;
        assert!(exit.tree_clean && !exit.cancelled, "{exit:?}");
    }
    accept.abort();
    assert!(client.destroy(&sandbox).await.unwrap());
}

/// A short, resolved temporary directory: it holds a socket.
fn temp() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::Builder::new().prefix("sc-ssh").tempdir_in("/tmp");
    let tmp = tmp.unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    (tmp, base)
}

/// `name` on `PATH` or where `sshd` is.
#[cfg(target_os = "linux")]
fn installed(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/usr/sbin")])
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .map(|p| p.display().to_string())
}

/// `crabd` next to `sandcrab`, built when missing: the supervisor of the fake's processes.
#[cfg(target_os = "linux")]
fn crabd() -> PathBuf {
    let crabd = Path::new(env!("CARGO_BIN_EXE_sandcrab")).with_file_name("crabd");
    if !crabd.is_file() {
        let mut build = Command::new(env!("CARGO"));
        build.args(["build", "-p", "sandcrab-guest", "--bin", "crabd"]);
        if !cfg!(debug_assertions) {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success(), "building crabd failed");
    }
    crabd
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rsync_over_ssh_on_the_fake_provider() {
    let (Some(sshd), Some(rsync), Some(_)) =
        (installed("sshd"), installed("rsync"), installed("ssh"))
    else {
        let required = std::env::var_os("SANDCRAB_SSH_REQUIRED").is_some();
        assert!(!required, "needs sshd, ssh and rsync on this host");
        eprintln!("SKIP: needs sshd, ssh and rsync on this host");
        return;
    };
    let (_tmp, base) = temp();
    let guest = CrabdGuest::new()
        .with_crabd_exe(crabd())
        .with_guest_root(base.join("guests"));
    let fake = FakeProvider::start_with(Arc::new(guest)).await;
    std::fs::create_dir_all(base.join("templates/base")).unwrap();
    std::fs::write(base.join("templates/base/Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        base.join("templates/base/sandcrab.toml"),
        "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\
         [resources]\nvcpu = 1\nmemory_mb = 2048\ndisk_mb = 2048\n\
         [workspace]\nworkdir = \"/workspace\"\n",
    )
    .unwrap();
    // The fake only checks that some `crabd` was uploaded.
    std::fs::write(base.join("upload"), "").unwrap();
    let mut token = std::fs::OpenOptions::new();
    let mut token = token
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(base.join("token"))
        .unwrap();
    std::io::Write::write_all(&mut token, FakeProvider::TOKEN.as_bytes()).unwrap();
    let config = format!(
        "backend = \"vercel\"\nstate_dir = {state:?}\ntemplates_dirs = [{templates:?}]\n\
         [vercel]\nteam_id = \"{team}\"\nproject_id = \"{project}\"\ntoken_file = {token:?}\n\
         api_base = \"{api}\"\ncrabd = \"upload\"\ncrabd_path = {upload:?}\n\
         crabd_sha256 = \"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\"\n\
         [vercel.images]\nbase = \"team/base@sha256:{digest}\"\n",
        state = base.join("state"),
        templates = base.join("templates"),
        team = FakeProvider::TEAM_ID,
        project = FakeProvider::PROJECT_ID,
        token = base.join("token"),
        api = fake.base_url(),
        upload = base.join("upload"),
        digest = "0".repeat(64),
    );
    let (_server, client) = start(&base, &config).await;
    let create = SandboxCreate::new("base");
    // The programs run on this host: not its `/tmp`, where the keys would stay.
    let tmp = base.to_str().unwrap();
    rsync_in_and_out(&base, &client, &create, &sshd, &rsync, tmp).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "e2e: needs Docker (or libkrun), the pinned general template and a static crabd"]
async fn rsync_over_ssh_on_the_general_template() {
    let (_tmp, base) = temp();
    let backend = std::env::var("SANDCRAB_E2E_BACKEND").unwrap_or_else(|_| "docker".into());
    let state = match backend.as_str() {
        "libkrun" => PathBuf::from(std::env::var_os("SANDCRAB_E2E_HOME").expect("a prepared home")),
        _ => base.join("state"),
    };
    let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates");
    let config = format!(
        "backend = \"{backend}\"\nstate_dir = {state:?}\ntemplates_dirs = [{templates:?}]\n\
         allow_sandbox_uids = [[1000, 1000]]\nallow_sandbox_gids = [[1000, 1000]]\n"
    );
    let (_server, client) = start(&base, &config).await;
    let mut create = SandboxCreate::new("general");
    // `sshd` needs a user with a passwd entry; the template has one.
    create.user = Some("1000:1000".into());
    rsync_in_and_out(&base, &client, &create, "/usr/sbin/sshd", "rsync", "/tmp").await;
}
