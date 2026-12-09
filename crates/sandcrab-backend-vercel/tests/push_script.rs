//! `templates/push-vercel.sh` against a stand-in `docker`: the `[vercel.images.<template>]`
//! entry it prints parses as the backend's config, with the image's `ENV` as the image has it
//! (#87). No Docker, no registry, no network.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sandcrab_backend_vercel::VercelConfig;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const PIN_ID: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DIGEST: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";
const BASE_IMAGE: &str = "sandcrab/base:0.1.0";
const REPO: &str = "vcr.example/team/project/sandcrab-base";

/// Answers the calls the script makes; `$FAKE_ENV` is what `.Config.Env` prints.
const FAKE_DOCKER: &str = r#"#!/usr/bin/env bash
set -eu
case "$1" in
  image)
    case "$2" in
      rm) exit 0 ;;
      inspect)
        fmt="$4" ref="$5"
        case "$fmt" in
          '{{.Id}} {{.Os}}/{{.Architecture}}') echo "$FAKE_PIN_ID linux/amd64" ;;
          '{{len .RootFS.Layers}}') if [[ "$ref" == "$FAKE_BASE" ]]; then echo 3; else echo 4; fi ;;
          '{{.Os}}/{{.Architecture}}') echo linux/amd64 ;;
          '{{range .Config.Env}}'*) printf '%s' "$FAKE_ENV" ;;
          *) echo "fake docker: unexpected format $fmt" >&2; exit 2 ;;
        esac ;;
    esac ;;
  build) exit 0 ;;
  push) echo "${2##*:}: digest: $FAKE_DIGEST size: 1234" ;;
  *) echo "fake docker: unexpected call $*" >&2; exit 2 ;;
esac
"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn template_version() -> String {
    let manifest: toml::Table = toml::from_str(
        &fs::read_to_string(repo_root().join("templates/base/sandcrab.toml")).unwrap(),
    )
    .unwrap();
    manifest["template"]["version"].as_str().unwrap().to_owned()
}

/// Runs the script for `base`; `env_lines` is the stand-in's `.Config.Env` output (one JSON
/// string per line, as Docker's `json` function writes them). Returns stdout.
fn push(env_lines: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    fs::write(&docker, FAKE_DOCKER).unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();

    let version = template_version();
    let pins = tmp.path().join("pins");
    let pin_dir = pins.join("base").join(&version);
    fs::create_dir_all(&pin_dir).unwrap();
    fs::write(
        pin_dir.join("amd64.json"),
        format!(
            "{{\n  \"template\": \"base\",\n  \"version\": \"{version}\",\n  \"arch\": \"amd64\",\n  \
             \"image\": \"{BASE_IMAGE}\",\n  \"image_id\": \"{PIN_ID}\"\n}}\n"
        ),
    )
    .unwrap();

    // A 64-bit x86_64 ELF header is all the script checks.
    let mut crabd = vec![0u8; 64];
    crabd[..5].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2]);
    crabd[18] = 0x3e;
    let crabd_path = tmp.path().join("crabd");
    fs::write(&crabd_path, &crabd).unwrap();
    let pin: String = Sha256::digest(&crabd)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new("bash")
        .arg(repo_root().join("templates/push-vercel.sh"))
        .args(["--repo", REPO, "--crabd"])
        .arg(&crabd_path)
        .args(["--crabd-sha256", &pin, "base"])
        .env("PATH", path)
        .env("TMPDIR", tmp.path())
        .env("SANDCRAB_TEMPLATE_PINS", &pins)
        .env("FAKE_PIN_ID", PIN_ID)
        .env("FAKE_BASE", BASE_IMAGE)
        .env("FAKE_DIGEST", DIGEST)
        .env("FAKE_ENV", env_lines)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "push-vercel.sh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The printed entry, pasted into a config file under `[vercel]`.
fn config_from(stdout: &str) -> VercelConfig {
    #[derive(Deserialize)]
    struct File {
        vercel: VercelConfig,
    }
    let at = stdout
        .find("[vercel.images.base]")
        .unwrap_or_else(|| panic!("no entry printed:\n{stdout}"));
    let file = format!(
        "[vercel]\nteam_id = \"t\"\nproject_id = \"p\"\n\n{}",
        &stdout[at..]
    );
    let config = toml::from_str::<File>(&file)
        .unwrap_or_else(|e| panic!("{e}\n{file}"))
        .vercel;
    config.validate().unwrap();
    config
}

#[test]
fn the_printed_entry_carries_the_image_env() {
    // Docker's `json` escapes quotes and backslashes, and <, > and & as \u00XX.
    let stdout = push(concat!(
        r#""PATH=/usr/local/bin:/usr/bin:/bin""#,
        "\n",
        r#""HOME=/home/sandcrab""#,
        "\n",
        r#""XDG_CACHE_HOME=/home/sandcrab/.cache""#,
        "\n",
        r#""ODD=say \"hi\" \\ \u003cb\u003e \u0026 a=b""#,
        "\n",
    ));
    let config = config_from(&stdout);
    let entry = config.image("base").unwrap();
    assert_eq!(entry.image.as_str(), format!("sandcrab-base@{DIGEST}"));
    assert_eq!(
        entry.env.as_deref().unwrap(),
        [
            "PATH=/usr/local/bin:/usr/bin:/bin",
            "HOME=/home/sandcrab",
            "XDG_CACHE_HOME=/home/sandcrab/.cache",
            r#"ODD=say "hi" \ <b> & a=b"#,
        ]
    );
    // What the backend then sends to `crabd prepare`.
    let caller = BTreeMap::from([("HOME".to_owned(), "/root".to_owned())]);
    let env = entry.sandbox_env(&caller);
    assert_eq!(env["HOME"], "/root");
    assert_eq!(env["XDG_CACHE_HOME"], "/home/sandcrab/.cache");
}

#[test]
fn an_image_without_env_prints_an_empty_list() {
    let config = config_from(&push(""));
    assert_eq!(config.image("base").unwrap().env, Some(Vec::new()));
}
