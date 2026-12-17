//! The release scripts' dry runs (#140): during 0.5.x the static archive ships as `crab-*`
//! (with a `sandcrab-agent` link) and under the 0.4.x name `sandcrab-agent-*`, no longer as
//! `crabagent-*`; the full release archive holds `crab` with a `sandcrab-agent` link to it.
//! Runs only the scripts' `--dry-run`: no build, no network. Needs bash.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// `scripts/<script> <args> --dry-run --out <out>`: stdout, after a successful exit. The
/// scripts ask `cargo` (and `rustc`) for the version: the ones running this test.
fn dry_run(script: &str, args: &[&str], out: &Path) -> String {
    let cargo = PathBuf::from(env!("CARGO"));
    let mut path = cargo.parent().unwrap().as_os_str().to_owned();
    if let Some(p) = std::env::var_os("PATH") {
        path.push(":");
        path.push(p);
    }
    let o = Command::new("bash")
        .arg(repo().join("scripts").join(script))
        .args(args)
        .args(["--dry-run", "--out"])
        .arg(out)
        .env("PATH", path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        o.status.success(),
        "{script}: {stdout}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    stdout
}

const V: &str = env!("CARGO_PKG_VERSION");

#[test]
fn the_static_archive_ships_as_crab_and_under_the_old_name() {
    let out = Path::new("/dist-for-this-test");
    // The script's own name, and its 0.4.x name, kept as a wrapper.
    for script in ["package-crab-musl.sh", "package-sandcrab-agent-musl.sh"] {
        for arch in ["x86_64", "aarch64"] {
            let plan = dry_run(script, &[arch], out);
            let t = format!("{arch}-unknown-linux-musl");
            for name in ["crab", "sandcrab-agent"] {
                let dir = format!("{name}-{V}-{t}");
                assert!(
                    plan.contains(&format!("archive:  /dist-for-this-test/{dir}.tar.gz")),
                    "{script} {arch}: {plan}"
                );
                assert!(
                    plan.contains(&format!("  {dir}/{name}\n")),
                    "{script} {arch}: {plan}"
                );
                assert!(plan.contains(&format!("  {dir}/LICENSE\n")), "{plan}");
            }
            // The crab archive carries the alias next to the binary.
            let dir = format!("crab-{V}-{t}");
            assert!(
                plan.contains(&format!("  {dir}/sandcrab-agent -> crab\n")),
                "{script} {arch}: {plan}"
            );
            assert!(!plan.contains("crabagent"), "{script} {arch}: {plan}");
            assert!(
                plan.contains("--bin crab --no-default-features --features host-sandbox"),
                "{plan}"
            );
        }
    }
    assert!(!repo().join("scripts/package-crabagent-musl.sh").exists());
}

#[test]
fn the_release_archive_holds_crab_and_a_sandcrab_agent_link() {
    let out = Path::new("/dist-for-this-test");
    let t = "x86_64-unknown-linux-gnu";
    let plan = dry_run("package-release.sh", &[t], out);
    let dir = format!("sandcrab-{V}-{t}");
    for line in [
        format!("  {dir}/sandcrab\n"),
        format!("  {dir}/crab\n"),
        format!("  {dir}/sandcrab-agent -> crab\n"),
    ] {
        assert!(plan.contains(&line), "{line}: {plan}");
    }
    assert!(plan.contains("--bin crab"), "{plan}");
    assert!(!plan.contains("--bin sandcrab-agent"), "{plan}");
    assert!(!plan.contains("crabagent"), "{plan}");
}
