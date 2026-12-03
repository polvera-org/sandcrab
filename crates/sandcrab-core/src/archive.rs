//! Workspace archives on the host side. The code lives in the leaf crate `sandcrab-archive`
//! (one packer and one unpacker, shared with `crabd`); this module re-exports it under the
//! paths backends already use and maps its errors to [`SandboxError`].
//!
//! An archive from a guest is **hostile input**: see [`unpack_safe`] and the rule table in
//! `sandcrab_archive`. The functions are blocking; call them from `spawn_blocking`.

use std::{io::Read, path::Path};

pub use sandcrab_archive::{
    CAPACITY_SLACK_BYTES, ChunkReader, ChunkWriter, CompressWriter, Compression, DecompressReader,
    IgnoreSet, PackOptions, PackStats, TreeScan, UnpackLimits, UnpackStats, check_fits, expect_end,
    mask_mode, pack_tree, pack_tree_with, scan_tree, scan_tree_with,
};

use crate::{Result, SandboxError};

impl From<sandcrab_archive::Error> for SandboxError {
    fn from(e: sandcrab_archive::Error) -> Self {
        use sandcrab_archive::Error as E;
        match e {
            E::Rejected(m) => Self::Workspace(format!("archive rejected: {m}")),
            E::PathEscape(m) => Self::PathEscape(format!("archive entry {m}")),
            E::InvalidTarget(m) => Self::InvalidConfig(m),
            E::InvalidPattern(m) => Self::InvalidConfig(format!("invalid ignore pattern: {m}")),
            E::LimitExceeded(m) => Self::Workspace(m),
            E::Io(e) => Self::Io(e),
        }
    }
}

/// Unpack the untrusted archive `r` into `staging`, which must be an existing, empty
/// directory ([`sandcrab_archive::unpack_safe`]). The whole archive is rejected on the first
/// broken rule; on error the staging directory is left partially filled and the caller
/// discards it.
pub fn unpack_safe(r: impl Read, staging: &Path, limits: &UnpackLimits) -> Result<UnpackStats> {
    Ok(sandcrab_archive::unpack_safe(r, staging, limits)?)
}

/// [`unpack_safe`], dropping every entry at or beneath a path `ignore` matches
/// ([`sandcrab_archive::unpack_safe_ignoring`]).
pub fn unpack_safe_ignoring(
    r: impl Read,
    staging: &Path,
    limits: &UnpackLimits,
    ignore: &IgnoreSet,
) -> Result<UnpackStats> {
    Ok(sandcrab_archive::unpack_safe_ignoring(
        r, staging, limits, ignore,
    )?)
}

/// [`sandcrab_archive::check_limits`] with this crate's error.
pub fn check_limits(scan: &TreeScan, limits: &UnpackLimits) -> Result<()> {
    Ok(sandcrab_archive::check_limits(scan, limits)?)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// The errors keep the variants and wording they had when the unpacker lived here.
    #[test]
    fn archive_errors_keep_their_core_shape() {
        let t = tempfile::tempdir().unwrap();
        // A header for `../evil`, no end marker needed: the path is refused first.
        let mut h = [0u8; 512];
        h[..7].copy_from_slice(b"../evil");
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(b"00000000000");
        h[148..156].fill(b' ');
        h[156] = b'0';
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let err = unpack_safe(&h[..], t.path(), &UnpackLimits::default()).unwrap_err();
        assert!(matches!(err, SandboxError::PathEscape(_)), "{err:?}");
        assert!(err.to_string().contains("archive entry"), "{err}");
        assert!(err.to_string().contains("`..`"), "{err}");
        assert_eq!(fs::read_dir(t.path()).unwrap().count(), 0);

        let err = unpack_safe(&[1u8; 512][..], t.path(), &UnpackLimits::default()).unwrap_err();
        assert!(matches!(err, SandboxError::Workspace(_)), "{err:?}");
        assert!(err.to_string().contains("archive rejected"), "{err}");

        fs::write(t.path().join("x"), b"").unwrap();
        let err = unpack_safe(&[0u8; 1024][..], t.path(), &UnpackLimits::default()).unwrap_err();
        assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err:?}");
        assert!(err.to_string().contains("is not empty"), "{err}");

        let err = SandboxError::from(IgnoreSet::new(["/abs"]).unwrap_err());
        assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err:?}");
    }
}
