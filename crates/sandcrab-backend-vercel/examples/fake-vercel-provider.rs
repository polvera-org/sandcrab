//! A fake Vercel Sandbox provider as a process, for tests that drive a real `sandcrab server`
//! from outside Rust (the TypeScript e2e). **Test code**: it is an example of this crate, on
//! its `test-util` feature (which the crate's dev-dependency on itself turns on for tests
//! and examples), built by no release and installed by nothing.
//!
//! ```text
//! cargo build -p sandcrab-guest --bin crabd
//! cargo build -p sandcrab-backend-vercel --example fake-vercel-provider
//! target/debug/examples/fake-vercel-provider --crabd target/debug/crabd --guest-root /tmp/guests
//! ```
//!
//! It is [`FakeProvider`] with [`CrabdGuest`] guests: every sandbox is a real `crabd` served
//! in this process behind a real WebSocket, with its own directory tree under `--guest-root`
//! (see `CrabdGuest::with_guest_root` for what that maps), and `--crabd` as the supervisor
//! of its processes. Loopback only, no credentials.
//!
//! On start it prints one line of JSON to stdout, then serves until its stdin closes:
//!
//! ```json
//! {"api_base":"http://127.0.0.1:PORT","token":"…","team_id":"team_fake","project_id":"prj_fake"}
//! ```
//!
//! `api_base`, `team_id` and `project_id` go into the `[vercel]` table of the server config;
//! `token` is the content of its `token_file` (mode 0600). It is the fake's fixed token,
//! not a secret. A `crabd = "upload"` server can upload any file as `crabd`: the fake only
//! checks that one arrived.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use sandcrab_backend_vercel::testing::FakeProvider;
use sandcrab_backend_vercel::testing::guest::CrabdGuest;

const USAGE: &str = "usage: fake-vercel-provider --crabd <crabd binary> --guest-root <directory>";

fn args() -> Option<(PathBuf, PathBuf)> {
    let (mut crabd, mut guest_root) = (None, None);
    let mut args = std::env::args_os().skip(1);
    while let Some(flag) = args.next() {
        let value = PathBuf::from(args.next()?);
        match flag.to_str()? {
            "--crabd" => crabd = Some(value),
            "--guest-root" => guest_root = Some(value),
            _ => return None,
        }
    }
    Some((crabd?, guest_root?))
}

#[tokio::main]
async fn main() -> ExitCode {
    let Some((crabd, guest_root)) = args() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if !crabd.is_file() {
        eprintln!("--crabd {}: not a file", crabd.display());
        return ExitCode::from(2);
    }
    let guest = CrabdGuest::new()
        .with_crabd_exe(crabd)
        .with_guest_root(guest_root);
    let fake = FakeProvider::start_with(Arc::new(guest)).await;
    println!(
        "{}",
        serde_json::json!({
            "api_base": fake.base_url(),
            "token": FakeProvider::TOKEN,
            "team_id": FakeProvider::TEAM_ID,
            "project_id": FakeProvider::PROJECT_ID,
        })
    );

    // The lifeline: whoever started this holds the other end of stdin.
    let (closed_tx, closed) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let mut sink = [0u8; 1024];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut sink), Ok(n) if n > 0) {}
        let _ = closed_tx.send(());
    });
    let _ = closed.await;
    drop(fake);
    ExitCode::SUCCESS
}
