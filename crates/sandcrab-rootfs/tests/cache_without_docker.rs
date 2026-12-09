//! A cached rootfs of a pinned template is found from the host-local pin alone: no `docker`
//! call, so libkrun starts with Docker quit (#24). Each scenario runs in a child copy of this
//! test binary whose `PATH` holds no `docker` at all (the parent's environment is untouched:
//! `set_var` is unsafe, and other tests share the process).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;
use sandcrab_rootfs::hash::{sha256_bytes, sha256_file};
use sandcrab_rootfs::{
    Arch, Error, MANIFEST_FILE, MkfsStrategy, PIPELINE_VERSION, ROOTFS_FILE, ROOTFS_LABEL,
    RootfsBuilder, RootfsManifest, RootfsRequest, cache_key, fs_uuid,
};

const CHILD: &str = "SANDCRAB_ROOTFS_TEST_CHILD";
const PIN: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Run test `name` again in a child process whose `PATH` is one empty directory.
fn in_child_without_docker(name: &str) {
    let empty = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env("PATH", empty.path())
        .env(CHILD, "1")
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "child failed:\n{all}");
    assert!(all.contains("1 passed"), "the child ran no test:\n{all}");
}

fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// A `crabd` stand-in: an ELF header of the host arch (all the builder reads of it).
fn crabd(dir: &Path, arch: Arch) -> PathBuf {
    let p = dir.join("crabd");
    let mut h = vec![0u8; 64];
    h[..6].copy_from_slice(b"\x7fELF\x02\x01");
    h[18..20].copy_from_slice(&arch.elf_machine().to_le_bytes());
    fs::write(&p, h).unwrap();
    p
}

/// A cache entry as [`RootfsBuilder::build`] publishes it, for `image_id`.
fn cached_entry(cache_root: &Path, image_id: &str, arch: Arch, crabd: &Path) -> String {
    let crabd_sha = sha256_file(crabd).unwrap();
    let key = cache_key(image_id, arch, &crabd_sha, PIPELINE_VERSION);
    let dir = cache_root.join("rootfs").join(&key);
    fs::create_dir_all(&dir).unwrap();
    let content = b"ext4 image";
    fs::write(dir.join(ROOTFS_FILE), content).unwrap();
    RootfsManifest {
        cache_key: key.clone(),
        template: Some("base".into()),
        image: "sandcrab/base:0.1.0".into(),
        image_id: image_id.into(),
        arch,
        crabd_sha256: crabd_sha,
        pipeline_version: PIPELINE_VERSION,
        size_bytes: content.len() as u64,
        content_bytes: 1,
        entries: 1,
        inodes: 1,
        label: ROOTFS_LABEL.into(),
        fs_uuid: fs_uuid(&key).to_string(),
        crabd_path: "/sbin/crabd".into(),
        mkfs: MkfsStrategy::NativeTar,
        rootfs_sha256: sha256_bytes(content),
        rootfs_stamp: None,
        image_env: vec!["HOME=/home/sandcrab".into()],
        created_at: Utc::now(),
    }
    .save(&dir.join(MANIFEST_FILE))
    .unwrap();
    key
}

fn request(crabd: PathBuf, arch: Arch, pin: Option<&str>) -> RootfsRequest {
    RootfsRequest {
        image: "sandcrab/base:0.1.0".into(),
        expected_image_id: pin.map(str::to_owned),
        template: Some("base".into()),
        crabd,
        arch,
    }
}

#[test]
fn a_cached_rootfs_is_found_with_no_docker_on_path() {
    if !is_child() {
        return in_child_without_docker("a_cached_rootfs_is_found_with_no_docker_on_path");
    }
    let arch = Arch::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let crabd = crabd(tmp.path(), arch);
    let key = cached_entry(tmp.path(), PIN, arch, &crabd);
    // The pin as the pin store may hold it: bare hex, another case.
    let pin = PIN.trim_start_matches("sha256:").to_ascii_uppercase();
    let built = RootfsBuilder::new(tmp.path())
        .build(&request(crabd, arch, Some(&pin)))
        .expect("a cache hit needs no docker");
    assert!(built.cache_hit);
    assert_eq!(built.manifest.cache_key, key);
    assert_eq!(built.manifest.image_id, PIN);
    // The image's `ENV` comes from the manifest too: no `docker image inspect`.
    assert_eq!(built.manifest.image_env, ["HOME=/home/sandcrab"]);
    assert_eq!(built.image_path, built.dir.join(ROOTFS_FILE));
}

#[test]
fn a_cache_miss_still_needs_docker_to_build() {
    if !is_child() {
        return in_child_without_docker("a_cache_miss_still_needs_docker_to_build");
    }
    let arch = Arch::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let crabd = crabd(tmp.path(), arch);
    // An entry for another image does not serve this pin.
    cached_entry(tmp.path(), &PIN.replace("0123", "fedc"), arch, &crabd);
    let err = RootfsBuilder::new(tmp.path())
        .build(&request(crabd, arch, Some(PIN)))
        .expect_err("nothing cached for this pin: building needs docker");
    assert!(err.to_string().contains("docker"), "{err}");
    // Nothing half-built was left behind: only the other entry.
    let entries: Vec<_> = fs::read_dir(tmp.path().join("rootfs")).unwrap().collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
}

#[test]
fn an_unpinned_image_is_still_identified_by_docker() {
    if !is_child() {
        return in_child_without_docker("an_unpinned_image_is_still_identified_by_docker");
    }
    let arch = Arch::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let crabd = crabd(tmp.path(), arch);
    cached_entry(tmp.path(), PIN, arch, &crabd);
    // Without a pin the key comes from the image Docker holds now: no guess from the cache.
    match RootfsBuilder::new(tmp.path()).build(&request(crabd, arch, None)) {
        Err(e @ (Error::IoBare(_) | Error::Command { .. } | Error::Io { .. })) => {
            assert!(e.to_string().contains("docker"), "{e}");
        }
        other => panic!("expected a failed docker call, got {other:?}"),
    }
}
