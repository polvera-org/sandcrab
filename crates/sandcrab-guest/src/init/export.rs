//! Guest side of workspace sync-back: pack a tree into the `sandcrab-tar-v1` archive format
//! (see [`sandcrab_protocol::init::archive`]) and stream it over an async connection.
//!
//! The packer itself ([`pack_tree`], [`scan_tree`], [`check_fits`]) lives in the shared
//! `sandcrab-archive` crate and is re-exported here.
//!
//! Before acking an export, the control handler runs [`precheck`]: a stat-only walk that
//! refuses (with a clear JSON-RPC error, while one can still be sent) a tree whose archive
//! would exceed the drive's capacity — sparse files and hard links are stored at their full
//! apparent size, so a 15 GiB `truncate -s` on a 1 GiB drive is refused here, naming the
//! file. The host enforces the same bound independently (`UnpackLimits::for_capacity`).

use std::{
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

pub use sandcrab_archive::{PackStats, TreeScan, check_fits, pack_tree, scan_tree};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

/// Size of the filesystem holding `root` (`statvfs`: blocks × fragment size).
pub fn fs_capacity(root: &Path) -> io::Result<u64> {
    let st = rustix::fs::statvfs(root).map_err(io::Error::from)?;
    Ok(st.f_blocks.saturating_mul(st.f_frsize))
}

/// [`scan_tree`] + [`check_fits`] against the capacity of `root`'s filesystem.
pub fn precheck(root: &Path) -> io::Result<TreeScan> {
    let scan = scan_tree(root)?;
    check_fits(&scan, fs_capacity(root)?)?;
    Ok(scan)
}

/// `Write` adapter sending chunks to an async consumer (backpressure via a bounded channel).
struct ChunkSender(mpsc::Sender<Vec<u8>>);

impl Write for ChunkSender {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "export consumer gone"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const CHUNK: usize = 256 * 1024;

/// Pack `root` on a blocking thread and stream the archive into `w`. Does not shut `w` down.
pub async fn stream_tree<W: AsyncWrite + Unpin>(
    root: PathBuf,
    owner: Option<(u32, u32)>,
    w: &mut W,
) -> io::Result<PackStats> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
    let packer = tokio::task::spawn_blocking(move || {
        pack_tree(
            &root,
            owner,
            BufWriter::with_capacity(CHUNK, ChunkSender(tx)),
        )
    });
    let mut write_err = None;
    while let Some(chunk) = rx.recv().await {
        if let Err(e) = w.write_all(&chunk).await {
            write_err = Some(e);
            break;
        }
    }
    drop(rx);
    let packed = packer
        .await
        .map_err(|e| io::Error::other(format!("pack task failed: {e}")))?;
    if let Some(e) = write_err {
        return Err(e);
    }
    let stats = packed?;
    w.flush().await?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Read,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        fs::create_dir_all(r.join("src/nested")).unwrap();
        fs::create_dir_all(r.join("lost+found")).unwrap();
        fs::write(r.join("b.txt"), b"bee").unwrap();
        fs::write(r.join("a.txt"), b"ay").unwrap();
        fs::write(r.join("src/nested/deep.rs"), b"fn main() {}").unwrap();
        fs::write(r.join("run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(r.join("run.sh"), fs::Permissions::from_mode(0o4755)).unwrap();
        symlink("../a.txt", r.join("src/link")).unwrap();
        symlink("/etc/passwd", r.join("abs-link")).unwrap();
        fs::hard_link(r.join("a.txt"), r.join("src/hard")).unwrap();
        let long = "n".repeat(150);
        fs::write(r.join(&long), b"long").unwrap();
        // A FIFO via std is not possible without unsafe/libc; a socket is a special file too.
        let _sock = std::os::unix::net::UnixListener::bind(r.join("sock")).unwrap();
        t
    }

    fn entries(archive: &[u8]) -> Vec<(String, tar::EntryType, u32, Vec<u8>)> {
        let mut a = tar::Archive::new(archive);
        a.entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let path = e.path().unwrap().to_string_lossy().into_owned();
                let ty = e.header().entry_type();
                let mode = e.header().mode().unwrap();
                let mut data = Vec::new();
                if ty == tar::EntryType::Symlink {
                    data = e
                        .link_name()
                        .unwrap()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes();
                } else {
                    e.read_to_end(&mut data).unwrap();
                }
                (path, ty, mode, data)
            })
            .collect()
    }

    #[test]
    fn packs_deterministically_in_byte_order() {
        let t = tree();
        let mut a = Vec::new();
        let stats = pack_tree(t.path(), Some((1000, 1000)), &mut a).unwrap();
        let mut b = Vec::new();
        pack_tree(t.path(), Some((1000, 1000)), &mut b).unwrap();
        assert_eq!(a, b, "same tree, same bytes");

        let es = entries(&a);
        let names: Vec<_> = es.iter().map(|e| e.0.as_str()).collect();
        let long = "n".repeat(150);
        assert_eq!(
            names,
            [
                "a.txt",
                "abs-link",
                "b.txt",
                long.as_str(),
                "run.sh",
                "src",
                "src/hard",
                "src/link",
                "src/nested",
                "src/nested/deep.rs",
            ]
        );
        assert_eq!(stats.files, 6);
        assert_eq!(stats.dirs, 2);
        assert_eq!(stats.symlinks, 2);
        assert_eq!(stats.skipped_special, 1, "socket skipped");

        let get = |n: &str| es.iter().find(|e| e.0 == n).unwrap();
        assert_eq!(get("run.sh").2, 0o755, "setuid dropped");
        assert_eq!(
            get("src/hard").1,
            tar::EntryType::Regular,
            "hardlink as file"
        );
        assert_eq!(get("src/hard").3, b"ay");
        assert_eq!(get("src/link").3, b"../a.txt");
        assert_eq!(get("abs-link").3, b"/etc/passwd");
        assert_eq!(get("src").1, tar::EntryType::Directory);
    }

    #[test]
    fn owner_override_and_mode() {
        let t = tree();
        let mut a = Vec::new();
        pack_tree(t.path(), Some((4242, 4343)), &mut a).unwrap();
        let mut ar = tar::Archive::new(&a[..]);
        for e in ar.entries().unwrap() {
            let e = e.unwrap();
            assert_eq!(e.header().uid().unwrap(), 4242);
            assert_eq!(e.header().gid().unwrap(), 4343);
        }
    }

    #[test]
    fn rejects_non_directory_root() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("f"), b"").unwrap();
        assert!(pack_tree(&t.path().join("f"), None, io::sink()).is_err());
    }

    #[test]
    fn precheck_refuses_sparse_file_bigger_than_drive() {
        let t = tree();
        let f = fs::File::create(t.path().join("huge")).unwrap();
        f.set_len(15 << 30).unwrap(); // `truncate -s 15G huge`
        let scan = scan_tree(t.path()).unwrap();
        assert!(scan.apparent_bytes >= 15 << 30);
        let (p, size, alloc) = scan.most_sparse.clone().unwrap();
        assert_eq!((p.as_path(), size), (Path::new("huge"), 15 << 30));
        assert!(alloc < size);
        assert_eq!(scan.entries, 11, "socket not counted");
        let err = check_fits(&scan, 1 << 30).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
        assert!(err.to_string().contains("`huge`"), "{err}");
        check_fits(&scan, 16 << 30).unwrap();
        assert!(fs_capacity(t.path()).unwrap() > 0);
    }

    #[test]
    fn precheck_counts_hard_links_per_name() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a"), vec![1u8; 4096]).unwrap();
        for i in 0..9 {
            fs::hard_link(t.path().join("a"), t.path().join(format!("h{i}"))).unwrap();
        }
        let scan = scan_tree(t.path()).unwrap();
        assert_eq!(scan.apparent_bytes, 10 * 4096);
        assert!(check_fits(&scan, 5 * 4096).is_err());
    }

    #[tokio::test]
    async fn stream_matches_sync_pack() {
        let t = tree();
        let mut sync = Vec::new();
        pack_tree(t.path(), None, &mut sync).unwrap();
        let mut streamed = Vec::new();
        let stats = stream_tree(t.path().to_owned(), None, &mut streamed)
            .await
            .unwrap();
        assert_eq!(sync, streamed);
        assert_eq!(stats.files, 6);
    }
}
