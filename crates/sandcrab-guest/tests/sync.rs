//! `workspace.import` and `workspace.export` end to end against an in-process `crabd serve`
//! (Unix socket and WebSocket), the hostile-archive matrix through the verb, and the built
//! binary's `crabd prepare` and `crabd seal`.
//!
//! Every test name starts with `sync_`, so `cargo test -p sandcrab-guest sync` selects them.
#![cfg(target_os = "linux")]

mod common;

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use sandcrab_archive::{
    ChunkWriter, CompressWriter, Compression, UnpackLimits, pack_tree, unpack_safe,
};
use sandcrab_guest::{AuthConfig, ListenAddr, Server, ServerConfig, ToolContext, codec};
use sandcrab_protocol::{
    AUTH_TOKEN_BYTES, AuthToken, codes,
    sync::{END_CHUNK, MAX_CHUNK_LEN, parse_chunk_header},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    sync::oneshot,
};

const CRABD: &str = env!("CARGO_BIN_EXE_crabd");
const WAIT: Duration = Duration::from_secs(20);

/// An in-process `crabd serve` on a Unix socket with one sync root.
struct Daemon {
    /// Canonical temp dir: the socket, the sync root `ws`, and whatever a test puts beside.
    base: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    _stop: oneshot::Sender<()>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(tweak: impl FnOnce(&mut ServerConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("ws");
        fs::create_dir(&root).unwrap();
        let sock = base.join("crabd.sock");
        let mut config = ServerConfig::new(ListenAddr::Unix(sock.clone()));
        config.shutdown_grace = Duration::from_millis(500);
        config.sync.roots = vec![root.clone()];
        // Tests keep a refused connection open to see it closed by the guest.
        config.sync.linger = Duration::from_millis(100);
        tweak(&mut config);
        let server = Server::bind(config, Arc::new(ToolContext::new(&base)))
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            base,
            root,
            sock,
            _stop: tx,
            _dir: dir,
        }
    }

    async fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.sock).await.unwrap()
    }

    fn at(&self, rel: &str) -> String {
        self.root.join(rel).display().to_string()
    }
}

fn req(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params })
}

async fn recv<S: AsyncRead + Unpin>(s: &mut S) -> Value {
    let payload = tokio::time::timeout(WAIT, codec::read_frame(s))
        .await
        .expect("a frame in time")
        .unwrap()
        .expect("a frame, not EOF");
    let v: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(v["id"], 7, "{v}");
    v
}

/// The connection ends without another frame.
async fn assert_closed<S: AsyncRead + Unpin>(s: &mut S) {
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(WAIT, s.read(&mut buf))
        .await
        .expect("closed in time");
    assert!(
        matches!(n, Ok(0) | Err(_)),
        "expected a closed stream: {n:?}"
    );
}

fn error_of(v: &Value) -> (i64, Value) {
    let code = v["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected an error, got {v}"));
    (code, v["error"]["data"].clone())
}

fn result_of(v: &Value) -> &Value {
    assert!(v.get("error").is_none(), "unexpected error: {v}");
    &v["result"]
}

/// `tar` bytes as the wire carries them: optional gzip, chunks, the end chunk.
fn wire(tar: &[u8], compression: Compression) -> Vec<u8> {
    let mut w = CompressWriter::new(ChunkWriter::new(Vec::new()), compression);
    w.write_all(tar).unwrap();
    w.finish().unwrap().finish().unwrap()
}

/// Send the opening frame; the first answer (ack or error).
async fn open<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, method: &str, params: Value) -> Value {
    codec::write_frame(s, &req(method, params)).await.unwrap();
    recv(s).await
}

/// A whole import: ack, the bytes, the final frame.
async fn import_bytes<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    params: Value,
    bytes: &[u8],
) -> Value {
    let ack = open(s, "workspace.import", params).await;
    assert_eq!(result_of(&ack), &json!({"format": "sandcrab-tar-v1"}));
    // The guest may answer and close before it has read everything.
    let _ = s.write_all(bytes).await;
    recv(s).await
}

/// A whole export: the ack, the archive bytes (chunks joined), the final frame.
async fn export<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    params: Value,
) -> (Value, Vec<u8>, Value) {
    let ack = open(s, "workspace.export", params).await;
    assert_eq!(result_of(&ack)["format"], "sandcrab-tar-v1");
    let mut data = Vec::new();
    let mut chunks = 0;
    tokio::time::timeout(WAIT, async {
        loop {
            let mut header = [0u8; 4];
            s.read_exact(&mut header).await.unwrap();
            let Some(len) = parse_chunk_header(header).unwrap() else {
                break;
            };
            let at = data.len();
            data.resize(at + len, 0);
            s.read_exact(&mut data[at..]).await.unwrap();
            chunks += 1;
        }
    })
    .await
    .expect("the end chunk in time");
    assert!(chunks > 0);
    let done = recv(s).await;
    assert_closed(s).await;
    (ack, data, done)
}

/// A host tree with what a sync must carry: modes, a symlink, an empty directory, a file
/// that spans several chunks.
fn host_tree() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    fs::create_dir_all(r.join("src/deep")).unwrap();
    fs::create_dir(r.join("empty")).unwrap();
    fs::write(r.join("README.md"), b"hello\n").unwrap();
    fs::write(r.join("src/deep/main.rs"), b"fn main() {}\n").unwrap();
    fs::write(r.join("run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(r.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(r.join("shared"), b"g+w").unwrap();
    fs::set_permissions(r.join("shared"), fs::Permissions::from_mode(0o664)).unwrap();
    let big: Vec<u8> = (0..3 * MAX_CHUNK_LEN + 4321)
        .map(|i| (i * 31 % 251) as u8)
        .collect();
    fs::write(r.join("big.bin"), big).unwrap();
    symlink("src/deep/main.rs", r.join("link")).unwrap();
    symlink("/etc/hostname", r.join("abs-link")).unwrap();
    t
}

/// Every entry beneath `root`: (relative path, kind, mode, content or link target).
fn listing(root: &Path) -> Vec<(String, char, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let md = fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            if md.file_type().is_symlink() {
                let target = fs::read_link(&p).unwrap();
                out.push((rel, 'l', 0, target.display().to_string().into_bytes()));
            } else if md.is_dir() {
                out.push((rel, 'd', md.mode() & 0o7777, Vec::new()));
                stack.push(p);
            } else {
                out.push((rel, 'f', md.mode() & 0o7777, fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn packed(root: &Path) -> Vec<u8> {
    let mut tar = Vec::new();
    pack_tree(root, None, &mut tar).unwrap();
    tar
}

/// Import the host tree into `guest_path`, export it again, and compare all three.
async fn round_trip<S: AsyncRead + AsyncWrite + Unpin>(
    mut import_conn: S,
    mut export_conn: S,
    guest_path: &str,
    compression: &str,
    mode: &str,
) {
    let host = host_tree();
    let want = listing(host.path());
    let entries = want.len() as u64;
    let bytes: u64 = want
        .iter()
        .filter(|e| e.1 == 'f')
        .map(|e| e.3.len() as u64)
        .sum();
    let codec = if compression == "gzip" {
        Compression::Gzip
    } else {
        Compression::None
    };

    let done = import_bytes(
        &mut import_conn,
        json!({"guest_path": guest_path, "mode": mode, "compression": compression}),
        &wire(&packed(host.path()), codec),
    )
    .await;
    assert_eq!(
        result_of(&done),
        &json!({"entries": entries, "bytes": bytes})
    );
    assert_closed(&mut import_conn).await;
    assert_eq!(listing(Path::new(guest_path)), want, "the guest tree");

    let (ack, data, done) = export(
        &mut export_conn,
        json!({"guest_path": guest_path, "compression": compression}),
    )
    .await;
    assert_eq!(result_of(&ack)["entries"], entries);
    assert_eq!(result_of(&ack)["bytes"], bytes);
    assert_eq!(
        result_of(&done),
        &json!({"entries": entries, "bytes": bytes})
    );
    // The host's side of the stack: gzip, the safe unpacker, the end of the stream.
    let back = tempfile::tempdir().unwrap();
    let mut r = sandcrab_archive::DecompressReader::new(&data[..], codec);
    let limits = UnpackLimits {
        umask: 0,
        ..UnpackLimits::default()
    };
    unpack_safe(&mut r, back.path(), &limits).unwrap();
    r.finish().unwrap();
    assert_eq!(listing(back.path()), want, "the tree that came back");
}

#[tokio::test]
async fn sync_round_trips_a_tree_plain_and_gzip() {
    let d = Daemon::start().await;
    // An absent target is created; the root itself is an existing empty directory.
    round_trip(
        d.connect().await,
        d.connect().await,
        &d.at("app/one"),
        "none",
        "rw",
    )
    .await;
    let d2 = Daemon::start().await;
    round_trip(
        d2.connect().await,
        d2.connect().await,
        &d2.at(""),
        "gzip",
        "ro",
    )
    .await;
}

#[tokio::test]
async fn sync_round_trips_over_the_websocket_transport() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("ws");
    fs::create_dir(&root).unwrap();
    let token = AuthToken::from_bytes(&[0x33; AUTH_TOKEN_BYTES]);
    let mut config = ServerConfig::new(ListenAddr::Ws("127.0.0.1:0".into()));
    config.auth = Some(AuthConfig::new(token.clone()));
    config.shutdown_grace = Duration::from_millis(500);
    config.sync.roots = vec![root.clone()];
    let server = Server::bind(config, Arc::new(ToolContext::new(dir.path())))
        .await
        .unwrap();
    let addr = server.tcp_addr().unwrap();
    let (_stop, rx) = oneshot::channel::<()>();
    tokio::spawn(server.run(async {
        let _ = rx.await;
    }));

    let mut c = common::connect(addr, &token).await;
    codec::write_frame(&mut c, &req("hello", json!({})))
        .await
        .unwrap();
    let hello = recv(&mut c).await;
    assert!(
        result_of(&hello)["features"]
            .as_array()
            .unwrap()
            .contains(&json!("workspace.sync")),
        "{hello}"
    );

    round_trip(
        common::connect(addr, &token).await,
        common::connect(addr, &token).await,
        &root.join("app").display().to_string(),
        "gzip",
        "rw",
    )
    .await;

    // A refused archive is answered over the WebSocket too, and the target is left clean.
    let mut c = common::connect(addr, &token).await;
    let target = root.join("bad");
    let answer = import_bytes(
        &mut c,
        json!({"guest_path": target}),
        &wire(&finish(file("../evil", b"x")), Compression::None),
    )
    .await;
    assert_eq!(error_of(&answer).0, codes::EXECUTION_FAILED, "{answer}");
    assert!(!target.exists() && !root.join("evil").exists());
}

#[tokio::test]
async fn sync_refuses_paths_outside_the_sync_roots() {
    let d = Daemon::start().await;
    fs::create_dir(d.base.join("outside")).unwrap();
    fs::write(d.base.join("outside/keep"), b"k").unwrap();
    symlink(d.base.join("outside"), d.root.join("link")).unwrap();
    fs::create_dir(d.root.join("full")).unwrap();
    fs::write(d.root.join("full/f"), b"x").unwrap();
    fs::write(d.root.join("file"), b"x").unwrap();

    let outside = d.base.join("outside").display().to_string();
    let sibling = format!("{}2", d.root.display());
    for (path, code) in [
        (outside.as_str(), codes::PATH_NOT_ALLOWED),
        (sibling.as_str(), codes::PATH_NOT_ALLOWED),
        ("/etc", codes::PATH_NOT_ALLOWED),
        ("/tmp/sandcrab-sync-nowhere", codes::PATH_NOT_ALLOWED),
        (&d.at("link"), codes::PATH_NOT_ALLOWED),
        (&d.at("link/new"), codes::PATH_NOT_ALLOWED),
        ("relative", codes::INVALID_PARAMS),
        ("/", codes::INVALID_PARAMS),
        (
            &format!("{}/../outside", d.root.display()),
            codes::INVALID_PARAMS,
        ),
    ] {
        for method in ["workspace.import", "workspace.export"] {
            let mut c = d.connect().await;
            let answer = open(&mut c, method, json!({"guest_path": path})).await;
            assert_eq!(error_of(&answer).0, code, "{method} {path}: {answer}");
            assert_closed(&mut c).await;
        }
    }
    assert_eq!(listing(&d.base.join("outside")).len(), 1, "untouched");
    assert!(!Path::new("/tmp/sandcrab-sync-nowhere").exists());

    // An import needs an absent or an empty directory.
    for path in [d.at("full"), d.at("file"), d.at("file/sub"), d.at("")] {
        let mut c = d.connect().await;
        let answer = open(&mut c, "workspace.import", json!({"guest_path": path})).await;
        assert_eq!(
            error_of(&answer).0,
            codes::EXECUTION_FAILED,
            "{path}: {answer}"
        );
        assert_closed(&mut c).await;
    }
    assert_eq!(fs::read(d.root.join("full/f")).unwrap(), b"x");

    // An export needs an existing directory.
    let mut c = d.connect().await;
    let answer = open(
        &mut c,
        "workspace.export",
        json!({"guest_path": d.at("nope")}),
    )
    .await;
    assert_eq!(error_of(&answer).0, codes::NOT_FOUND, "{answer}");

    // Unknown fields and fields of the other verb are bad params.
    for (method, params) in [
        (
            "workspace.import",
            json!({"guest_path": d.at("x"), "ignore": ["a"]}),
        ),
        (
            "workspace.import",
            json!({"guest_path": d.at("x"), "limits": {"max_bytes": 0}}),
        ),
        (
            "workspace.export",
            json!({"guest_path": d.at(""), "mode": "rw"}),
        ),
        (
            "workspace.export",
            json!({"guest_path": d.at(""), "ignore": ["["]}),
        ),
        (
            "workspace.export",
            json!({"guest_path": d.at(""), "ignore": ["/abs"]}),
        ),
    ] {
        let mut c = d.connect().await;
        let answer = open(&mut c, method, params.clone()).await;
        assert_eq!(
            error_of(&answer).0,
            codes::INVALID_PARAMS,
            "{params}: {answer}"
        );
    }
    assert!(!d.root.join("x").exists());
}

#[tokio::test]
async fn sync_is_refused_everywhere_without_a_sync_root() {
    let d = Daemon::start_with(|c| c.sync.roots.clear()).await;
    for method in ["workspace.import", "workspace.export"] {
        let mut c = d.connect().await;
        let answer = open(&mut c, method, json!({"guest_path": d.at("")})).await;
        assert_eq!(error_of(&answer).0, codes::PATH_NOT_ALLOWED, "{answer}");
    }
}

#[tokio::test]
async fn sync_verbs_must_be_the_first_frame() {
    let d = Daemon::start().await;
    let mut c = d.connect().await;
    codec::write_frame(&mut c, &req("ping", json!({})))
        .await
        .unwrap();
    result_of(&recv(&mut c).await);
    for method in ["workspace.import", "workspace.export"] {
        let answer = open(&mut c, method, json!({"guest_path": d.at("late")})).await;
        assert_eq!(error_of(&answer).0, codes::INVALID_REQUEST, "{answer}");
    }
    assert!(!d.root.join("late").exists());
}

// ---- hostile archives -------------------------------------------------------------------------

/// A raw ustar header with an arbitrary, unvalidated name and link name.
fn raw_entry(
    out: &mut Vec<u8>,
    name: &[u8],
    ty: tar::EntryType,
    mode: u32,
    link: &[u8],
    data: &[u8],
) {
    let mut h = tar::Header::new_old();
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.as_old_mut().linkname[..link.len()].copy_from_slice(link);
    h.set_entry_type(ty);
    h.set_mode(mode);
    h.set_size(data.len() as u64);
    h.set_mtime(1_700_000_000);
    h.set_cksum();
    out.extend_from_slice(h.as_bytes());
    out.extend_from_slice(data);
    out.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
}

fn entry(name: &str, ty: tar::EntryType, mode: u32, link: &str, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    raw_entry(&mut v, name.as_bytes(), ty, mode, link.as_bytes(), data);
    v
}

fn file(name: &str, data: &[u8]) -> Vec<u8> {
    entry(name, tar::EntryType::Regular, 0o644, "", data)
}

/// The end-of-archive marker.
fn finish(mut tar: Vec<u8>) -> Vec<u8> {
    tar.extend(std::iter::repeat_n(0u8, 1024));
    tar
}

#[tokio::test]
async fn sync_import_refuses_every_hostile_archive() {
    use tar::EntryType as T;
    let d = Daemon::start().await;
    let outside = d.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("victim"), b"orig").unwrap();
    let out = outside.display().to_string();
    let victim = outside.join("victim").display().to_string();

    let good = file("ok.txt", b"fine");
    let cat = |parts: &[&[u8]]| parts.concat();
    let plain = |tar: Vec<u8>| wire(&tar, Compression::None);
    let small = json!({"max_entries": 3, "max_bytes": 100, "max_file_bytes": 60});

    // (what, limits, the bytes after the ack)
    let mut cases: Vec<(&str, Value, Vec<u8>)> = vec![
        (
            "absolute path",
            json!({}),
            plain(finish(file("/etc/sandcrab-evil", b"x"))),
        ),
        (
            "parent dir",
            json!({}),
            plain(finish(file("../evil", b"x"))),
        ),
        (
            "parent dir, nested",
            json!({}),
            plain(finish(file("a/../../evil", b"x"))),
        ),
        (
            "the root itself",
            json!({}),
            plain(finish(entry("./", T::Directory, 0o755, "", b""))),
        ),
        (
            "write through a symlink",
            json!({}),
            plain(finish(cat(&[
                &good,
                &entry("esc", T::Symlink, 0o777, &out, b""),
                &file("esc/pwned", b"x"),
            ]))),
        ),
        (
            "file over a symlink",
            json!({}),
            plain(finish(cat(&[
                &entry("f", T::Symlink, 0o777, &victim, b""),
                &file("f", b"pwned"),
            ]))),
        ),
        (
            "hard link",
            json!({}),
            plain(finish(cat(&[
                &good,
                &entry("b", T::Link, 0o644, "ok.txt", b""),
            ]))),
        ),
        (
            "hard link to a path outside",
            json!({}),
            plain(finish(entry("b", T::Link, 0o644, &victim, b""))),
        ),
        (
            "char device",
            json!({}),
            plain(finish(entry("dev", T::Char, 0o644, "", b""))),
        ),
        (
            "block device",
            json!({}),
            plain(finish(entry("dev", T::Block, 0o644, "", b""))),
        ),
        (
            "fifo",
            json!({}),
            plain(finish(entry("pipe", T::Fifo, 0o644, "", b""))),
        ),
        (
            "setuid file",
            json!({}),
            plain(finish(entry("sh", T::Regular, 0o4755, "", b"x"))),
        ),
        (
            "setgid directory",
            json!({}),
            plain(finish(entry("d", T::Directory, 0o2755, "", b""))),
        ),
        (
            "duplicate entry",
            json!({}),
            plain(finish(cat(&[&good, &good]))),
        ),
        ("no end-of-archive marker", json!({}), plain(good.clone())),
        ("not a tar stream", json!({}), plain(vec![0x5a; 4096])),
        (
            "data after the archive",
            json!({}),
            plain(cat(&[&finish(good.clone()), b"trailing"])),
        ),
        (
            "too many entries",
            small.clone(),
            plain(finish(cat(&[
                &file("1", b""),
                &file("2", b""),
                &file("3", b""),
                &file("4", b""),
            ]))),
        ),
        (
            "one file too large",
            small.clone(),
            plain(finish(file("big", &[1; 61]))),
        ),
        (
            "too many bytes",
            small.clone(),
            plain(finish(cat(&[&file("a", &[1; 60]), &file("b", &[1; 41])]))),
        ),
    ];
    // Gzip: a wrong checksum, and a stream cut before its trailer, around a good archive.
    let gz = {
        let mut w = CompressWriter::new(Vec::new(), Compression::Gzip);
        w.write_all(&finish(good.clone())).unwrap();
        w.finish().unwrap()
    };
    let chunked = |bytes: &[u8]| {
        let mut w = ChunkWriter::new(Vec::new());
        w.write_all(bytes).unwrap();
        w.finish().unwrap()
    };
    let mut bad_sum = gz.clone();
    let at = bad_sum.len() - 8;
    bad_sum[at] ^= 0xff;
    cases.push(("gzip checksum", json!({"gzip": true}), chunked(&bad_sum)));
    cases.push((
        "gzip without trailer",
        json!({"gzip": true}),
        chunked(&gz[..gz.len() - 4]),
    ));
    cases.push((
        "bytes after the gzip stream",
        json!({"gzip": true}),
        chunked(&cat(&[&gz, b"x"])),
    ));
    cases.push((
        "plain tar announced as gzip",
        json!({"gzip": true}),
        plain(finish(good.clone())),
    ));
    // A chunk header over the limit.
    let mut oversized = (MAX_CHUNK_LEN as u32 + 1).to_be_bytes().to_vec();
    oversized.extend_from_slice(&[0u8; 1024]);
    cases.push(("oversized chunk", json!({}), oversized));

    for (i, (what, limits, bytes)) in cases.iter().enumerate() {
        // Alternate between a target the import creates and one that exists.
        let target = d.root.join(format!("t{i}"));
        if i % 2 == 0 {
            fs::create_dir(&target).unwrap();
        }
        let mut params = json!({"guest_path": target});
        if limits.get("gzip").is_some() {
            params["compression"] = json!("gzip");
        } else if limits.as_object().is_some_and(|o| !o.is_empty()) {
            params["limits"] = limits.clone();
        }
        let mut c = d.connect().await;
        let answer = import_bytes(&mut c, params, bytes).await;
        let (code, data) = error_of(&answer);
        assert_eq!(code, codes::EXECUTION_FAILED, "{what}: {answer}");
        assert!(
            data["detail"].as_str().is_some_and(|s| !s.is_empty()),
            "{what}: {answer}"
        );
        assert_closed(&mut c).await;
        // The target is as the import found it, and nothing was written anywhere else.
        if i % 2 == 0 {
            assert!(listing(&target).is_empty(), "{what}: target not emptied");
        } else {
            assert!(!target.exists(), "{what}: created target not removed");
        }
        assert_eq!(fs::read(outside.join("victim")).unwrap(), b"orig", "{what}");
        assert_eq!(listing(&outside).len(), 1, "{what}: wrote outside");
        assert!(
            !d.root.join("evil").exists() && !d.base.join("evil").exists(),
            "{what}"
        );
        assert!(!Path::new("/etc/sandcrab-evil").exists(), "{what}");
    }

    // A refused archive is answered before its end chunk, while the host is still sending.
    let target = d.root.join("early");
    let mut c = d.connect().await;
    let ack = open(&mut c, "workspace.import", json!({"guest_path": target})).await;
    result_of(&ack);
    let mut head = plain(finish(file("../evil", b"x")));
    head.truncate(head.len() - END_CHUNK.len());
    c.write_all(&head).await.unwrap();
    let answer = recv(&mut c).await;
    assert_eq!(error_of(&answer).0, codes::EXECUTION_FAILED, "{answer}");
    assert_closed(&mut c).await;
    assert!(!target.exists());

    // After a refusal the same target takes a good archive.
    let mut c = d.connect().await;
    let done = import_bytes(
        &mut c,
        json!({"guest_path": d.root.join("t0")}),
        &plain(finish(good.clone())),
    )
    .await;
    assert_eq!(result_of(&done), &json!({"entries": 1, "bytes": 4}));
    assert_eq!(fs::read(d.root.join("t0/ok.txt")).unwrap(), b"fine");
}

#[tokio::test]
async fn sync_import_without_its_end_chunk_fails_and_leaves_nothing() {
    let d = Daemon::start_with(|c| c.sync.idle_timeout = Duration::from_millis(300)).await;
    let whole = wire(&finish(file("ok.txt", b"fine")), Compression::None);
    let cut = &whole[..whole.len() - END_CHUNK.len()];

    // The host goes away after a complete archive but before the end chunk.
    let target = d.root.join("gone");
    let mut c = d.connect().await;
    result_of(&open(&mut c, "workspace.import", json!({"guest_path": target})).await);
    c.write_all(cut).await.unwrap();
    drop(c);
    tokio::time::timeout(WAIT, async {
        while target.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the target of a cut import is removed");

    // The host stalls: the guest gives up, sends no frame, and closes.
    let target = d.root.join("stalled");
    let mut c = d.connect().await;
    result_of(&open(&mut c, "workspace.import", json!({"guest_path": target})).await);
    c.write_all(cut).await.unwrap();
    assert_closed(&mut c).await;
    assert!(!target.exists());
}

#[tokio::test]
async fn sync_import_owner() {
    let d = Daemon::start().await;
    let me = fs::metadata(&d.root).unwrap();
    let bytes = wire(&finish(file("ok.txt", b"fine")), Compression::None);

    // The daemon's own user: nothing to change.
    let mut c = d.connect().await;
    let done = import_bytes(
        &mut c,
        json!({"guest_path": d.at("mine"), "owner": {"uid": me.uid(), "gid": me.gid()}}),
        &bytes,
    )
    .await;
    result_of(&done);

    // Another user: only root can do that. Without root the import fails and is undone.
    let mut c = d.connect().await;
    let answer = import_bytes(
        &mut c,
        json!({"guest_path": d.at("theirs"), "owner": {"uid": 54321, "gid": 54321}}),
        &bytes,
    )
    .await;
    if me.uid() == 0 {
        result_of(&answer);
        let md = fs::metadata(d.root.join("theirs/ok.txt")).unwrap();
        assert_eq!((md.uid(), md.gid()), (54321, 54321));
        assert_eq!(fs::metadata(d.root.join("theirs")).unwrap().uid(), 54321);
    } else {
        assert_eq!(error_of(&answer).0, codes::EXECUTION_FAILED, "{answer}");
        assert!(!d.root.join("theirs").exists());
    }
}

#[tokio::test]
async fn sync_at_most_max_syncs_at_once() {
    let d = Daemon::start_with(|c| c.sync.max_syncs = 1).await;
    let mut held = d.connect().await;
    result_of(
        &open(
            &mut held,
            "workspace.import",
            json!({"guest_path": d.at("a")}),
        )
        .await,
    );

    let mut c = d.connect().await;
    let answer = open(&mut c, "workspace.export", json!({"guest_path": d.at("")})).await;
    assert_eq!(
        error_of(&answer),
        (codes::LIMIT_EXCEEDED, json!({"what": "syncs", "limit": 1}))
    );
    assert_closed(&mut c).await;

    // Two syncs never overlap on a path, whatever the cap.
    let d2 = Daemon::start().await;
    let mut first = d2.connect().await;
    result_of(
        &open(
            &mut first,
            "workspace.import",
            json!({"guest_path": d2.at("a/b")}),
        )
        .await,
    );
    for (method, path) in [
        ("workspace.import", "a/b"),
        ("workspace.export", "a/b"),
        ("workspace.export", "a"),
        ("workspace.import", "a/b/c"),
    ] {
        let mut c = d2.connect().await;
        let answer = open(&mut c, method, json!({"guest_path": d2.at(path)})).await;
        assert_eq!(
            error_of(&answer).0,
            codes::EXECUTION_FAILED,
            "{method} {path}: {answer}"
        );
        assert!(
            answer["error"]["message"]
                .as_str()
                .unwrap()
                .contains("in progress"),
            "{answer}"
        );
    }
    drop(first);

    // The slot comes back when the first sync ends.
    let done = {
        held.write_all(&wire(&finish(file("f", b"x")), Compression::None))
            .await
            .unwrap();
        recv(&mut held).await
    };
    result_of(&done);
    assert_closed(&mut held).await;
    let (_, _, done) = export(&mut d.connect().await, json!({"guest_path": d.at("a")})).await;
    assert_eq!(result_of(&done), &json!({"entries": 1, "bytes": 1}));
}

// ---- export -----------------------------------------------------------------------------------

fn names(tar: &[u8]) -> Vec<String> {
    let mut a = tar::Archive::new(tar);
    a.entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().display().to_string())
        .collect()
}

#[tokio::test]
async fn sync_export_honours_ignore() {
    let d = Daemon::start().await;
    let r = d.root.join("app");
    fs::create_dir_all(r.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(r.join("web/node_modules")).unwrap();
    fs::create_dir_all(r.join("src")).unwrap();
    fs::write(r.join("node_modules/pkg/index.js"), vec![1u8; 5000]).unwrap();
    fs::write(r.join("web/node_modules/x.js"), b"xx").unwrap();
    fs::write(r.join("src/main.rs"), b"fn main() {}").unwrap();
    fs::write(r.join("build.log"), b"log").unwrap();
    fs::write(r.join("src/trace.log"), b"deep").unwrap();
    symlink("/etc/passwd", r.join("src/passwd")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(r.join("sock")).unwrap();

    let (ack, tar, done) = export(
        &mut d.connect().await,
        json!({"guest_path": d.at("app"), "ignore": ["node_modules/", "*.log"]}),
    )
    .await;
    assert_eq!(
        names(&tar),
        [
            "src",
            "src/main.rs",
            "src/passwd",
            "src/trace.log",
            "web",
            "web/node_modules",
            "web/node_modules/x.js"
        ]
    );
    // The pre-check counted the same tree; a symlink is stored, never followed.
    assert_eq!(result_of(&ack)["entries"], 7);
    assert_eq!(result_of(&ack)["bytes"], 12 + 4 + 2);
    assert_eq!(result_of(&done), &json!({"entries": 7, "bytes": 18}));
    let mut a = tar::Archive::new(&tar[..]);
    let link = a
        .entries()
        .unwrap()
        .map(Result::unwrap)
        .find(|e| e.path().unwrap().ends_with("passwd"))
        .unwrap();
    assert_eq!(link.header().entry_type(), tar::EntryType::Symlink);
    assert_eq!(link.size(), 0);

    // `**` crosses directories.
    let (_, tar, _) = export(
        &mut d.connect().await,
        json!({"guest_path": d.at("app"), "ignore": ["**/node_modules/", "**/*.log"]}),
    )
    .await;
    assert_eq!(names(&tar), ["src", "src/main.rs", "src/passwd", "web"]);
}

#[tokio::test]
async fn sync_export_refuses_a_tree_over_a_limit_before_the_ack() {
    let d = Daemon::start().await;
    let r = d.root.join("app");
    fs::create_dir_all(r.join("cache")).unwrap();
    fs::write(r.join("a"), vec![1u8; 600]).unwrap();
    fs::write(r.join("b"), vec![1u8; 400]).unwrap();
    fs::write(r.join("cache/huge"), vec![1u8; 9000]).unwrap();
    // 4 entries, 10 000 bytes; without `cache/`: 2 entries, 1 000 bytes.

    for (params, code, data) in [
        (
            json!({"limits": {"max_entries": 3}}),
            codes::LIMIT_EXCEEDED,
            json!({"what": "entries", "limit": 3}),
        ),
        (
            json!({"limits": {"max_bytes": 9999}}),
            codes::TOO_LARGE,
            json!({"size": 10_000, "limit": 9999}),
        ),
        (
            json!({"limits": {"max_file_bytes": 8999}}),
            codes::TOO_LARGE,
            json!({"size": 9000, "limit": 8999}),
        ),
        (
            json!({"ignore": ["cache/"], "limits": {"max_bytes": 999}}),
            codes::TOO_LARGE,
            json!({"size": 1000, "limit": 999}),
        ),
        (
            json!({"ignore": ["cache/"], "limits": {"max_entries": 1}}),
            codes::LIMIT_EXCEEDED,
            json!({"what": "entries", "limit": 1}),
        ),
    ] {
        let mut p = params.clone();
        p["guest_path"] = json!(d.at("app"));
        let mut c = d.connect().await;
        // The first and only frame is the error: no ack, no chunk.
        let answer = open(&mut c, "workspace.export", p).await;
        assert_eq!(error_of(&answer), (code, data), "{params}");
        assert_closed(&mut c).await;
    }

    // At the limits it goes through; ignored paths do not count.
    let (ack, tar, _) = export(
        &mut d.connect().await,
        json!({
            "guest_path": d.at("app"),
            "ignore": ["cache/"],
            "limits": {"max_entries": 2, "max_bytes": 1000, "max_file_bytes": 600},
        }),
    )
    .await;
    assert_eq!(result_of(&ack)["bytes"], 1000);
    assert_eq!(names(&tar), ["a", "b"]);
}

// ---- crabd prepare, crabd seal ----------------------------------------------------------------

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct KillOnDrop(u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .arg(self.0.to_string())
            .status();
    }
}

#[tokio::test]
async fn sync_prepare_starts_serve_with_the_sync_roots() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let token = AuthToken::from_bytes(&[0x44; AUTH_TOKEN_BYTES]);
    let token_file = base.join("token");
    fs::write(&token_file, token.expose()).unwrap();
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o644)).unwrap();
    let port = free_port();
    let root = base.join("mnt/workspace");
    let config = base.join("prepare.json");
    fs::write(
        &config,
        json!({
            "listen": format!("127.0.0.1:{port}"),
            "auth_token_file": token_file,
            "default_cwd": base.join("cwd"),
            "sync_roots": [root],
            "env": {"SANDCRAB_TEST_MARK": "prepared"},
            "log_file": base.join("serve.log"),
        })
        .to_string(),
    )
    .unwrap();

    let out = std::process::Command::new(CRABD)
        .args(["prepare", "--config"])
        .arg(&config)
        .env("SANDCRAB_LEAK", "must-not-reach-tools")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    let _serve = KillOnDrop(result["serve_pid"].as_u64().unwrap() as u32);
    assert_eq!(result["uid"], fs::metadata(&base).unwrap().uid());

    // The roots exist, the token file was read (and so deleted) by `serve`.
    assert!(root.is_dir() && base.join("cwd").is_dir());
    assert!(!token_file.exists());
    let addr = format!("127.0.0.1:{port}").parse().unwrap();

    // Tools run with the config's environment and nothing of the caller's.
    let mut c = common::connect(addr, &token).await;
    codec::write_frame(
        &mut c,
        &req(
            "bash",
            json!({"command": "echo $SANDCRAB_TEST_MARK:${SANDCRAB_LEAK:-none}:$PWD"}),
        ),
    )
    .await
    .unwrap();
    let answer = recv(&mut c).await;
    assert_eq!(
        result_of(&answer)["stdout"],
        format!("prepared:none:{}\n", base.join("cwd").display())
    );
    // `serve` leads its own session, so it outlives the command that ran `prepare`.
    let pid = result["serve_pid"].to_string();
    let sid = std::process::Command::new("ps")
        .args(["-o", "sid=", "-p", &pid])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&sid.stdout).trim(), pid);

    // The sync root is served; another path is not.
    let mut c = common::connect(addr, &token).await;
    let done = import_bytes(
        &mut c,
        json!({"guest_path": root}),
        &wire(&finish(file("ok.txt", b"fine")), Compression::Gzip),
    )
    .await;
    // `wire` with gzip needs the param too: without it the import is refused, which is the
    // point of this half.
    assert_eq!(error_of(&done).0, codes::EXECUTION_FAILED, "{done}");
    let mut c = common::connect(addr, &token).await;
    let done = import_bytes(
        &mut c,
        json!({"guest_path": root, "compression": "gzip"}),
        &wire(&finish(file("ok.txt", b"fine")), Compression::Gzip),
    )
    .await;
    assert_eq!(result_of(&done), &json!({"entries": 1, "bytes": 4}));
    assert_eq!(fs::read(root.join("ok.txt")).unwrap(), b"fine");
    let mut c = common::connect(addr, &token).await;
    let answer = open(
        &mut c,
        "workspace.import",
        json!({"guest_path": base.join("cwd/x")}),
    )
    .await;
    assert_eq!(error_of(&answer).0, codes::PATH_NOT_ALLOWED, "{answer}");

    // A second `prepare` cannot take the port: the step fails and shows the log of `serve`.
    fs::write(&token_file, token.expose()).unwrap();
    fs::remove_file(root.join("ok.txt")).unwrap();
    let again = std::process::Command::new(CRABD)
        .args(["prepare", "--config"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(!again.status.success());
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(stderr.contains("crabd prepare:"), "{stderr}");
}

#[test]
fn sync_prepare_and_seal_refuse_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(CRABD)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    assert_eq!(run(&["prepare"]).0, Some(2));
    assert_eq!(run(&["seal"]).0, Some(2));
    assert_eq!(run(&["seal", "--help"]).0, Some(2));

    let config = dir.path().join("c.json");
    fs::write(&config, r#"{"listen": "0.0.0.0:7070", "extra": 1}"#).unwrap();
    let (code, stderr) = run(&["prepare", "--config", config.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{stderr}");
    // A non-empty sync root is not handed over.
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("f"), b"x").unwrap();
    fs::write(dir.path().join("token"), "00".repeat(32)).unwrap();
    fs::write(
        &config,
        json!({
            "listen": "127.0.0.1:1",
            "auth_token_file": dir.path().join("token"),
            "default_cwd": dir.path(),
            "sync_roots": [root],
            "log_file": dir.path().join("log"),
        })
        .to_string(),
    )
    .unwrap();
    let (code, stderr) = run(&["prepare", "--config", config.to_str().unwrap()]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("not empty"), "{stderr}");
    assert!(dir.path().join("token").exists(), "nothing was started");

    for bad in ["relative", "/", "/nonexistent-sandcrab-seal"] {
        let (code, stderr) = run(&["seal", bad]);
        assert_eq!(code, Some(1), "{bad}: {stderr}");
    }
    let link = dir.path().join("link");
    symlink(&root, &link).unwrap();
    let (code, stderr) = run(&["seal", link.to_str().unwrap()]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("not a directory"), "{stderr}");
}

/// A command prefix that gives a private mount namespace in which `crabd seal` may mount:
/// plain `unshare -m` as root, a user namespace otherwise. `None` where neither works.
fn mount_namespace() -> Option<Vec<&'static str>> {
    let root = fs::metadata("/proc/self")
        .map(|m| m.uid() == 0)
        .unwrap_or(false);
    let prefix: Vec<&str> = if root {
        vec!["unshare", "-m", "--propagation", "private"]
    } else {
        vec!["unshare", "-U", "-r", "-m", "--propagation", "private"]
    };
    let works = std::process::Command::new(prefix[0])
        .args(&prefix[1..])
        .arg("true")
        .output()
        .is_ok_and(|o| o.status.success());
    works.then_some(prefix)
}

#[test]
fn sync_seal_makes_a_write_fail_with_erofs() {
    let Some(ns) = mount_namespace() else {
        eprintln!("skipped: needs root or unprivileged user namespaces (and `unshare`)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ro = dir.path().canonicalize().unwrap().join("ro");
    fs::create_dir_all(ro.join("sub")).unwrap();
    fs::write(ro.join("sub/file"), b"data").unwrap();
    // Inside the namespace: seal, then try every kind of write; then show the mount flags.
    let script = r#"
        set -u
        "$CRABD" seal "$RO" || exit 90
        for attempt in 'touch "$RO/new"' 'echo x >> "$RO/sub/file"' 'rm "$RO/sub/file"' \
                       'mkdir "$RO/dir"' 'chmod 777 "$RO/sub"' 'ln -s x "$RO/link"'; do
            out=$(eval "$attempt" 2>&1) && { echo "NOT REFUSED: $attempt"; exit 91; }
            case "$out" in *"Read-only file system"*) ;; *) echo "not EROFS: $attempt: $out"; exit 92;; esac
        done
        cat "$RO/sub/file" || exit 93
        echo
        grep " $RO " /proc/self/mountinfo
    "#;
    let out = std::process::Command::new(ns[0])
        .args(&ns[1..])
        .args(["sh", "-c", script])
        .env("CRABD", CRABD)
        .env("RO", &ro)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.starts_with("data\n"), "still readable: {stdout}");
    let flags = stdout.lines().last().unwrap();
    assert!(
        flags.contains(" ro,") && flags.contains("nosuid") && flags.contains("nodev"),
        "{flags}"
    );
    // The seal lived in that namespace only.
    fs::write(ro.join("after"), b"x").unwrap();
}

/// The config of a `crabd prepare` whose default cwd is the sync root `ro` itself: the case
/// in which a `serve` started in its default cwd holds the directory through the seal.
fn prepare_config_in(base: &Path, ro: &Path, user: Option<(u32, u32)>) -> PathBuf {
    let token = AuthToken::from_bytes(&[0x55; AUTH_TOKEN_BYTES]);
    fs::write(base.join("token"), token.expose()).unwrap();
    let mut config = json!({
        "listen": format!("127.0.0.1:{}", free_port()),
        "auth_token_file": base.join("token"),
        "default_cwd": ro,
        "sync_roots": [ro],
        "log_file": base.join("serve.log"),
    });
    if let Some((uid, gid)) = user {
        config["user"] = json!({"uid": uid, "gid": gid});
    }
    let path = base.join("prepare.json");
    fs::write(&path, config.to_string()).unwrap();
    path
}

/// What both seal tests do first: `prepare`, an import's worth of content, then `seal`.
/// Leaves `$PID` (killed at exit) and fails if `serve` holds the directory in any way.
const PREPARE_THEN_SEAL: &str = r#"
    set -u
    "$CRABD" prepare --config "$CONFIG" > "$BASE/prepared" || { cat "$BASE/serve.log"; exit 80; }
    PID=$(sed 's/.*"serve_pid":\([0-9]*\).*/\1/' "$BASE/prepared")
    trap 'kill "$PID"' EXIT
    echo data > "$RO/file"
    "$CRABD" seal "$RO" || exit 90
    echo "cwd=$(readlink "/proc/$PID/cwd")"
    for fd in /proc/"$PID"/fd/*; do
        case "$(readlink "$fd")" in "$RO"|"$RO"/*) echo "serve holds $fd -> $RO"; exit 94;; esac
    done
"#;

/// Review M2. A bind mount covers a path, not the directory: a process that had its working
/// directory there before the seal still reaches the writable directory, and
/// `/proc/<pid>/cwd` hands it to every process of the same user. `crabd serve` is that
/// process, so it must not start in the default cwd.
#[test]
fn sync_seal_is_not_undone_through_the_cwd_of_serve() {
    let Some(ns) = mount_namespace() else {
        eprintln!("skipped: needs root or unprivileged user namespaces (and `unshare`)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let ro = base.join("ro");
    let config = prepare_config_in(&base, &ro, None);
    let script = format!(
        r#"{PREPARE_THEN_SEAL}
        touch "/proc/$PID/cwd/via_cwd" 2>/dev/null
        touch "/proc/$PID/cwd$RO/via_cwd_path" 2>/dev/null && {{ echo "written by path"; exit 91; }}
        touch "/proc/$PID/root$RO/via_root" 2>/dev/null && {{ echo "written by root"; exit 92; }}
        touch "$RO/direct" 2>/dev/null && {{ echo "written directly"; exit 93; }}
        ls "$RO"
    "#
    );
    let out = std::process::Command::new(ns[0])
        .args(&ns[1..])
        .args(["sh", "-c", &script])
        .env("CRABD", CRABD)
        .env("CONFIG", &config)
        .env("BASE", &base)
        .env("RO", &ro)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(
        stdout.contains("cwd=/\n"),
        "serve must start in /: {stdout}"
    );
    assert!(
        stdout.ends_with("cwd=/\nfile\n"),
        "only the imported file is in the sealed directory: {stdout}"
    );
    assert!(!ro.join("via_cwd").exists(), "written through serve's cwd");
}

/// Review M2 with a real second user, and the second way around a seal: moving the mount
/// out of the way by renaming a directory above it. Needs root (it creates its own private
/// mount namespace): build the test binary as usual, then run it with
/// `sudo <binary> --ignored sync_seal_root`.
#[test]
#[ignore = "needs root: sudo <test binary> --ignored sync_seal_root"]
fn sync_seal_root_holds_against_the_sandbox_user() {
    if fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1) != 0 {
        eprintln!("skipped: needs root");
        return;
    }
    let ns = mount_namespace().expect("unshare -m as root");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
    let ro = base.join("ro");
    let rw = base.join("rw");
    fs::create_dir_all(rw.join("sub/ro")).unwrap();
    fs::create_dir_all(rw.join("ro3")).unwrap();
    let config = prepare_config_in(&base, &ro, Some((4242, 4242)));
    // Where the sandbox user can execute it (a build directory under a home is often not).
    let crabd = base.join("crabd");
    fs::copy(CRABD, &crabd).unwrap();
    let script = format!(
        r#"{PREPARE_THEN_SEAL}
        as() {{ setpriv --reuid 4242 --regid 4242 --clear-groups "$@"; }}
        [ "$(stat -c %u "/proc/$PID")" = 4242 ] || {{ echo "serve is not the sandbox user"; exit 70; }}
        # The first way: through the working directory of serve.
        as touch "/proc/$PID/cwd/via_cwd" 2>/dev/null
        as touch "/proc/$PID/cwd$RO/via_cwd_path" 2>/dev/null && exit 91
        as touch "$RO/direct" 2>/dev/null && exit 93
        as cat "$RO/file" > /dev/null || exit 95
        # The second way: a read-only mount two levels into a tree the user owns.
        chown -R 4242:4242 "$RW"
        "$CRABD" seal "$RW/sub/ro" 2> "$BASE/refused" && {{ echo "sealed a movable mount"; exit 81; }}
        grep -q "may rename" "$BASE/refused" || {{ cat "$BASE/refused"; exit 82; }}
        # Directly in such a tree it holds: a mount point cannot be renamed or removed.
        "$CRABD" seal "$RW/ro3" || exit 83
        as touch "$RW/ro3/x" 2>/dev/null && exit 84
        as mv "$RW/ro3" "$RW/moved" 2>/dev/null && exit 85
        as rmdir "$RW/ro3" 2>/dev/null && exit 86
        as touch "$RW/beside" || exit 87
        ls "$RO"
    "#
    );
    let out = std::process::Command::new(ns[0])
        .args(&ns[1..])
        .args(["sh", "-c", &script])
        .env("CRABD", &crabd)
        .env("CONFIG", &config)
        .env("BASE", &base)
        .env("RO", &ro)
        .env("RW", &rw)
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.ends_with("cwd=/\nfile\n"), "{stdout}");
    assert!(!ro.join("via_cwd").exists(), "written through serve's cwd");
}
