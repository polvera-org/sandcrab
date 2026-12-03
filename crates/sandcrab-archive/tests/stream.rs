//! The whole stack, as a sync uses it: pack → gzip → chunks → bytes → chunks → gunzip →
//! unpack. Round trips, ignore rules in both directions, and every way a stream can be cut.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
};

use sandcrab_archive::{
    ChunkReader, ChunkWriter, CompressWriter, Compression, DecompressReader, IgnoreSet,
    PackOptions, UnpackLimits, UnpackStats, mask_mode, pack_tree_with, unpack_safe_ignoring,
};

fn tree() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    fs::create_dir_all(r.join("src/nested")).unwrap();
    fs::create_dir_all(r.join("empty-dir")).unwrap();
    fs::create_dir_all(r.join("node_modules/pkg")).unwrap();
    fs::write(r.join("node_modules/pkg/index.js"), vec![b'j'; 50_000]).unwrap();
    fs::write(r.join("src/main.rs"), b"fn main() {}\n").unwrap();
    fs::write(r.join("src/nested/run.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(
        r.join("src/nested/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // Incompressible and larger than two chunks.
    let mut x = 0x9e37_79b9u32;
    let noise: Vec<u8> = (0..600_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect();
    fs::write(r.join("noise.bin"), noise).unwrap();
    fs::write(r.join("zeros.bin"), vec![0u8; 300_000]).unwrap();
    symlink("src/main.rs", r.join("link")).unwrap();
    symlink("/etc/passwd", r.join("abs-link")).unwrap();
    t
}

fn snapshot(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            let md = fs::symlink_metadata(&p).unwrap();
            let desc = if md.file_type().is_symlink() {
                format!("link -> {}", fs::read_link(&p).unwrap().display())
            } else if md.is_dir() {
                stack.push(p.clone());
                format!("dir {:o}", mask_mode(md.mode(), true, 0o022))
            } else {
                format!(
                    "file {:o} mtime={} len={} sum={}",
                    mask_mode(md.mode(), false, 0o022),
                    md.mtime(),
                    md.len(),
                    fs::read(&p)
                        .unwrap()
                        .iter()
                        .fold(0u64, |a, &b| a.wrapping_mul(31).wrapping_add(u64::from(b)))
                )
            };
            out.push((rel, desc));
        }
    }
    out.sort();
    out
}

/// Sender side: every layer is finished, in order.
fn send(root: &Path, opts: &PackOptions, compression: Compression) -> Vec<u8> {
    let chunks = ChunkWriter::new(Vec::new());
    let mut gz = CompressWriter::new(chunks, compression);
    pack_tree_with(root, opts, &mut gz).unwrap();
    gz.finish().unwrap().finish().unwrap()
}

/// Receiver side: unpack, then prove the stream ended (gzip trailer, end chunk).
fn receive(
    wire: &[u8],
    staging: &Path,
    compression: Compression,
    ignore: &IgnoreSet,
) -> Result<UnpackStats, String> {
    let mut src = wire;
    let mut r = DecompressReader::new(ChunkReader::new(&mut src), compression);
    let stats = unpack_safe_ignoring(&mut r, staging, &UnpackLimits::default(), ignore)
        .map_err(|e| e.to_string())?;
    r.finish()
        .map_err(|e| e.to_string())?
        .finish()
        .map_err(|e| e.to_string())?;
    if !src.is_empty() {
        return Err(format!("{} bytes left after the end chunk", src.len()));
    }
    Ok(stats)
}

#[test]
fn round_trip_plain_and_gzip() {
    let src = tree();
    let want = snapshot(src.path());
    let mut sizes = Vec::new();
    for compression in [Compression::None, Compression::Gzip] {
        let wire = send(src.path(), &PackOptions::default(), compression);
        sizes.push(wire.len());
        let dst = tempfile::tempdir().unwrap();
        let stats = receive(&wire, dst.path(), compression, &IgnoreSet::empty()).unwrap();
        assert_eq!(stats.files, 5);
        assert_eq!(stats.symlinks, 2);
        assert_eq!(stats.dirs, 5);
        assert_eq!(snapshot(dst.path()), want, "{compression:?}");
    }
    assert!(
        sizes[1] < sizes[0] - 300_000,
        "gzip shrinks the compressible files: {sizes:?}"
    );
}

#[test]
fn a_gzip_stream_is_not_accepted_as_plain_and_vice_versa() {
    let src = tree();
    let none = IgnoreSet::empty();
    let gz = send(src.path(), &PackOptions::default(), Compression::Gzip);
    let dst = tempfile::tempdir().unwrap();
    assert!(receive(&gz, dst.path(), Compression::None, &none).is_err());
    let plain = send(src.path(), &PackOptions::default(), Compression::None);
    let dst = tempfile::tempdir().unwrap();
    assert!(receive(&plain, dst.path(), Compression::Gzip, &none).is_err());
}

#[test]
fn ignore_applies_when_packing() {
    let src = tree();
    let opts = PackOptions {
        ignore: IgnoreSet::new(["node_modules/", "*.bin"]).unwrap(),
        ..PackOptions::default()
    };
    let wire = send(src.path(), &opts, Compression::Gzip);
    let dst = tempfile::tempdir().unwrap();
    let stats = receive(&wire, dst.path(), Compression::Gzip, &IgnoreSet::empty()).unwrap();
    assert_eq!(stats.ignored, 0, "nothing ignored was sent");
    let got = snapshot(dst.path());
    assert!(
        !got.iter()
            .any(|(p, _)| p.starts_with("node_modules") || p.ends_with(".bin")),
        "{got:?}"
    );
    let want: Vec<_> = snapshot(src.path())
        .into_iter()
        .filter(|(p, _)| !p.starts_with("node_modules") && !p.ends_with(".bin"))
        .collect();
    assert_eq!(got, want);
}

/// A sender that does not honour the ignore list cannot place ignored paths.
#[test]
fn ignore_applies_when_unpacking() {
    let src = tree();
    let wire = send(src.path(), &PackOptions::default(), Compression::Gzip);
    let ignore = IgnoreSet::new(["node_modules/", "*.bin"]).unwrap();
    let dst = tempfile::tempdir().unwrap();
    let stats = receive(&wire, dst.path(), Compression::Gzip, &ignore).unwrap();
    // node_modules, node_modules/pkg, index.js, noise.bin, zeros.bin.
    assert_eq!(stats.ignored, 5);
    assert!(!dst.path().join("node_modules").exists());
    assert!(!dst.path().join("noise.bin").exists());
    assert_eq!(
        fs::read(dst.path().join("src/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
}

/// A chunk stream cut anywhere (a sender that died, a dropped connection) is a failed
/// transfer, with or without gzip, even when the cut falls after the tar end marker.
#[test]
fn a_truncated_chunk_stream_fails() {
    let src = tree();
    let none = IgnoreSet::empty();
    for compression in [Compression::None, Compression::Gzip] {
        let wire = send(src.path(), &PackOptions::default(), compression);
        let mut cuts = vec![0, 1, 3, 4, 5, 1000, wire.len() / 2];
        // Every cut in the last bytes: the tar end marker, the gzip trailer, the end chunk.
        cuts.extend(wire.len().saturating_sub(64)..wire.len());
        for cut in cuts {
            let dst = tempfile::tempdir().unwrap();
            let r = receive(&wire[..cut], dst.path(), compression, &none);
            assert!(
                r.is_err(),
                "{compression:?}: cut at {cut} of {}",
                wire.len()
            );
        }
        let dst = tempfile::tempdir().unwrap();
        receive(&wire, dst.path(), compression, &none).unwrap();
    }
}

/// The end chunk is what ends an archive: a complete tar without it is not accepted, and
/// bytes after it stay on the connection.
#[test]
fn end_chunk_is_required_and_final() {
    let src = tree();
    let none = IgnoreSet::empty();
    // A sender that packed everything but never finished the chunk layer: the whole tar,
    // end marker included, arrives, and the end chunk does not.
    let full = send(src.path(), &PackOptions::default(), Compression::None);
    let without_end = &full[..full.len() - 4];
    let dst = tempfile::tempdir().unwrap();
    let err = receive(without_end, dst.path(), Compression::None, &none).unwrap_err();
    assert!(err.contains("end chunk"), "{err}");

    // A final frame after the end chunk is not consumed by the archive layers.
    let mut with_frame = full.clone();
    with_frame.extend_from_slice(b"{\"entries\":12}");
    let mut src = &with_frame[..];
    let mut r = DecompressReader::new(ChunkReader::new(&mut src), Compression::None);
    let dst = tempfile::tempdir().unwrap();
    unpack_safe_ignoring(&mut r, dst.path(), &UnpackLimits::default(), &none).unwrap();
    r.finish().unwrap().finish().unwrap();
    assert_eq!(src, b"{\"entries\":12}");
}

/// Hostile content inside a well-formed gzip + chunk stream is still refused.
#[test]
fn hostile_archive_through_the_stack_is_rejected() {
    let mut tar_bytes = Vec::new();
    {
        let mut b = tar::Builder::new(&mut tar_bytes);
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, "esc", "/").unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(1);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, "esc/tmp-pwned", &b"x"[..]).unwrap();
        b.finish().unwrap();
    }
    let mut gz = CompressWriter::new(ChunkWriter::new(Vec::new()), Compression::Gzip);
    gz.write_all(&tar_bytes).unwrap();
    let wire = gz.finish().unwrap().finish().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let err = receive(&wire, dst.path(), Compression::Gzip, &IgnoreSet::empty()).unwrap_err();
    assert!(err.contains("through symlink"), "{err}");
    assert!(!Path::new("/tmp-pwned").exists());
}
