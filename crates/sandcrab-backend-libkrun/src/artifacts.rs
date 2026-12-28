//! Pinned libkrun / libkrunfw per (os, arch): resolution, SHA-256 checks, install support
//! (design §3, §5, §17 risk 4, §18.2).
//!
//! # Layout
//!
//! The installer ([`install_release`] / [`install_files`], or `scripts/fetch-libkrun.sh`)
//! writes one directory per pinned libkrun version:
//!
//! ```text
//! <SANDCRAB_HOME>/artifacts/libkrun/<LIBKRUN_VERSION>/
//!   manifest.json            # Manifest: installed shas bound to their pinned provenance
//!   libkrun.1.dylib          # macOS arm64   | libkrun.so.1   on Linux x86_64
//!   libkrunfw.5.dylib        # macOS arm64   | libkrunfw.so.5 on Linux x86_64
//! ```
//!
//! # What is pinned
//!
//! Pins are compiled in ([`pins_for`]) and cover *provenance*: release assets (tarball and
//! member sha; on macOS Homebrew's bottles, on Linux libkrunfw's prebuilt release) and the
//! upstream git tag commits for from-source builds. Install fix-ups (below) and from-source builds are not
//! byte-reproducible across toolchains, so the installed file's sha is recorded in
//! `manifest.json` together with the provenance it came from. [`Artifacts::resolve`] accepts
//! an install only when every link of that chain matches a compiled-in pin:
//!
//! - manifest os/arch/versions/file names = this build's pins;
//! - `origin = release` → `origin_sha256` = the pinned asset member sha, and
//!   with no fix-ups the installed sha must equal it byte for byte;
//! - `origin = homebrew` (macOS, written by 0.5.6 and older, never by this build) → the same
//!   against [`LibPin::poured_sha256`], so that such an install goes on working;
//! - `origin = source` → `git_commit` = the pinned tag commit;
//! - the file on disk hashes to the manifest's `sha256`.
//!
//! Anything else (no pins for this platform, missing manifest, an origin this platform has no
//! pin for, a digest mismatch) is a hard error. Nothing is loaded unverified, and we never
//! search `/opt/homebrew`, `LD_LIBRARY_PATH` or `DYLD_*` implicitly (design §3).
//!
//! A library with fix-ups is checked against the sha its own manifest records, so someone who
//! can write both files can swap both. Only the same user can (the directory is `0700`).
//!
//! # libkrunfw lookup (install-name handling)
//!
//! libkrun `dlopen`s libkrunfw **by leaf name** (`libkrunfw.5.dylib` / `libkrunfw.so.5`)
//! [spike]. The helper therefore loads the pinned libkrunfw **first, by absolute path**, and
//! keeps the handle alive; libkrun's later leaf-name `dlopen` then resolves to that image:
//!
//! - **macOS:** dyld matches a leaf-name `dlopen` against already-loaded images by *install
//!   name*. The bottle's id is under `@@HOMEBREW_PREFIX@@`, which does not match, so the
//!   installer rewrites the copy's id to the leaf `libkrunfw.5.dylib`
//!   (`install_name_tool -id`) and re-signs it ad hoc (`codesign -f -s -`).
//! - **macOS, libkrun:** the bottle's `LC_LOAD_DYLIB`s on molten-vk and libepoxy also start
//!   with `@@HOMEBREW_PREFIX@@`, which `brew` would replace when it pours a bottle. The
//!   installer does the same ([`HOMEBREW_DEPENDENCIES`]) and re-signs. Only the unused GPU
//!   path needs the two, but they must exist at load time (design §17 risk 4), so they are
//!   installed with Homebrew and are not pinned.
//! - **Linux:** glibc matches a no-slash `dlopen` against loaded objects by `DT_SONAME`
//!   (`libkrunfw.so.5`), so pre-loading suffices. From-source `libkrun.so.1` also gets
//!   `RUNPATH=$ORIGIN` (`patchelf`) so it finds its sibling even without the pre-load.
//!
//! # API for the helper (`ffi.rs`)
//!
//! ```ignore
//! let a = Artifacts::resolve(&config)?;                 // verifies the whole chain
//! let fw = load(&a.libkrunfw.path, &a.libkrunfw.sha256)?; // re-hash → dlopen, keep alive
//! let krun = Krun::load(&a.libkrun.path, &a.libkrun.sha256)?;
//! ```
//!
//! [`PinnedPath::verify`] re-hashes a file against its expected sha (use it right before
//! `dlopen`). With `LibkrunConfig.verify_pins = false` the manifest and pins are skipped and the
//! expected shas are the files' current digests (still guarding resolve → load).

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sandcrab_rootfs::stamp::{self, FileStamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::LibkrunConfig;

/// Pinned libkrun release (Homebrew `libkrun` 1.19.8, upstream tag `v1.19.8`).
pub const LIBKRUN_VERSION: &str = "1.19.8";
/// Pinned libkrunfw release (Homebrew `libkrunfw` 5.6.4, upstream tag `v5.6.4`, kernel 6.12.115).
pub const LIBKRUNFW_VERSION: &str = "5.6.4";
/// Manifest file name inside the artifact dir.
pub const MANIFEST_NAME: &str = "manifest.json";
/// Manifest schema version.
pub const MANIFEST_SCHEMA: u32 = 1;

/// Upstream source pin: a git tag and the commit it must resolve to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitPin {
    pub repo: &'static str,
    pub tag: &'static str,
    pub commit: &'static str,
}

pub const LIBKRUN_GIT: GitPin = GitPin {
    repo: "https://github.com/libkrun/libkrun",
    tag: "v1.19.8",
    commit: "c4d283c233bc0ae1993c289ec2a1b4da2242f1f8",
};

pub const LIBKRUNFW_GIT: GitPin = GitPin {
    repo: "https://github.com/libkrun/libkrunfw",
    tag: "v5.6.4",
    commit: "b31ee3033103aaabdfef63e3d12a6ada873ace92",
};

/// A pinned release download (tarball digest; member digest if a file is extracted from it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetPin {
    pub url: &'static str,
    pub sha256: &'static str,
    /// Path of the library inside the tarball (`None` for build inputs).
    pub member: Option<&'static str>,
    pub member_sha256: Option<&'static str>,
}

/// libkrunfw's pre-generated kernel bundle (`kernel.c`) for aarch64: the macOS from-source
/// build compiles it into the dylib instead of building the kernel (what Homebrew does).
pub const LIBKRUNFW_PREBUILT_KERNEL_AARCH64: AssetPin = AssetPin {
    url: "https://github.com/libkrun/libkrunfw/releases/download/v5.6.4/libkrunfw-prebuilt-aarch64.tgz",
    sha256: "db126ed9775e0f92fc910a90a8b7ff52bdf55644b5edc75977115f81603e48c9",
    member: None,
    member_sha256: None,
};

/// libkrunfw's kernel source (`KERNEL_REMOTE` in its Makefile, which would fetch it unverified).
/// `--fw-from-source` (Linux) pre-seeds `tarballs/` with this verified copy.
pub const LIBKRUNFW_KERNEL_SOURCE: AssetPin = AssetPin {
    url: "https://github.com/libkrun/linux/archive/refs/tags/v5.6.4-6.12.115.tar.gz",
    sha256: "050fcea96b607e49f135f270472bc95346c172c9d6df5f9256aeb6f7972675d5",
    member: None,
    member_sha256: None,
};

/// The Homebrew prefix on Apple Silicon.
const HOMEBREW_PREFIX: &str = "/opt/homebrew";
/// What a bottle has in place of the prefix.
const BOTTLE_PREFIX: &str = "@@HOMEBREW_PREFIX@@";
/// What the macOS libkrun bottle loads from Homebrew, below the prefix.
pub const HOMEBREW_DEPENDENCIES: [&str; 2] = [
    "opt/molten-vk/lib/libMoltenVK.dylib",
    "opt/libepoxy/lib/libepoxy.0.dylib",
];

/// Everything pinned about one library on one platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibPin {
    /// `libkrun` | `libkrunfw`.
    pub name: &'static str,
    pub version: &'static str,
    /// Installed file name, which is also the leaf name libkrun looks libkrunfw up by.
    pub file_name: &'static str,
    pub git: GitPin,
    pub release: Option<AssetPin>,
    /// Digest of the file Homebrew poured on macOS Tahoe, which 0.5.6 and older copied. Only
    /// to read such an install; nothing is installed from it.
    pub poured_sha256: Option<&'static str>,
    /// Digest of the reference from-source build (informational: builds are not
    /// byte-reproducible across toolchains; the enforced pin for `source` is `git.commit`).
    pub reference_build_sha256: Option<&'static str>,
}

/// The pins of one (os, arch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformPins {
    /// `std::env::consts::OS` value.
    pub os: &'static str,
    /// `std::env::consts::ARCH` value.
    pub arch: &'static str,
    pub libkrun: LibPin,
    pub libkrunfw: LibPin,
}

/// macOS arm64: Homebrew's `arm64_sequoia` bottles, fetched by digest from the registry that
/// stores them, so that a `brew upgrade` upstream cannot move them. One set for every macOS
/// from 15 on: the files declare that minimum, and libkrunfw's code and data are the same in
/// Homebrew's Sequoia, Tahoe and Golden Gate bottles.
///
/// Where the digests come from: each tarball's is the `arm64_sequoia` line of the formula's
/// `bottle` block in Homebrew/homebrew-core, `Formula/lib/libkrun.rb` at `66f47f85285f` and
/// `Formula/lib/libkrunfw.rb` at `a2848b7021db` (the last commits with these versions). Each
/// member's was computed from the tarball after it matched that digest.
pub const MACOS_AARCH64: PlatformPins = PlatformPins {
    os: "macos",
    arch: "aarch64",
    libkrun: LibPin {
        name: "libkrun",
        version: LIBKRUN_VERSION,
        file_name: "libkrun.1.dylib",
        git: LIBKRUN_GIT,
        release: Some(AssetPin {
            url: "https://ghcr.io/v2/homebrew/core/libkrun/blobs/sha256:fe35cf544d2e0cf454fa3bb5edffac7e0994f853271db3b8f5241cf798a15c48",
            sha256: "fe35cf544d2e0cf454fa3bb5edffac7e0994f853271db3b8f5241cf798a15c48",
            member: Some("libkrun/1.19.8/lib/libkrun.1.19.8.dylib"),
            member_sha256: Some("8483407fdfaf782aadfeb87a3228ed72344a14341f36775df1715c1aeb81d09d"),
        }),
        poured_sha256: Some("3c2ffda8f326e6cdcbb504d8e7dc450f84dca8c57b001fce7b6bc6dbdaca5b5a"),
        // TODO(lk-e2e-macos-source): record a reference `--from-source` build digest.
        reference_build_sha256: None,
    },
    libkrunfw: LibPin {
        name: "libkrunfw",
        version: LIBKRUNFW_VERSION,
        file_name: "libkrunfw.5.dylib",
        git: LIBKRUNFW_GIT,
        release: Some(AssetPin {
            url: "https://ghcr.io/v2/homebrew/core/libkrunfw/blobs/sha256:d48135d2fe214387aedc924654c54dadd7278db5a495f67b5ceb0fc8b6b026f5",
            sha256: "d48135d2fe214387aedc924654c54dadd7278db5a495f67b5ceb0fc8b6b026f5",
            member: Some("libkrunfw/5.6.4/lib/libkrunfw.5.dylib"),
            member_sha256: Some("71e035ae593b3bd859ffa43e9941d4637856aef0ccf69f2046a62cc0552799ff"),
        }),
        poured_sha256: Some("1ccb5283921f36fedaa8f85ba6265e298a6b86d56be49f642c768b32102b91df"),
        reference_build_sha256: None,
    },
};

/// Linux x86_64 (KVM): libkrun from the pinned tag; libkrunfw from its prebuilt release asset
/// (or from source with `--fw-from-source`, a kernel build).
pub const LINUX_X86_64: PlatformPins = PlatformPins {
    os: "linux",
    arch: "x86_64",
    libkrun: LibPin {
        name: "libkrun",
        version: LIBKRUN_VERSION,
        file_name: "libkrun.so.1",
        git: LIBKRUN_GIT,
        release: None,
        poured_sha256: None,
        // Reference build on the KVM host (Ubuntu 26.04, stable Rust, `BLK=1 NET=1`), after
        // `patchelf`. (The earlier `BLK=1`-only build was 16a1b77f…; it lacks
        // `krun_add_net_unixstream`.)
        reference_build_sha256: Some(
            "5a302ed1640829d86a73e30a38eb78def99cdf6cec9489c682dbdc2b3493ed69",
        ),
    },
    libkrunfw: LibPin {
        name: "libkrunfw",
        version: LIBKRUNFW_VERSION,
        file_name: "libkrunfw.so.5",
        git: LIBKRUNFW_GIT,
        release: Some(AssetPin {
            url: "https://github.com/libkrun/libkrunfw/releases/download/v5.6.4/libkrunfw-x86_64.tgz",
            sha256: "25a5554137dcc11dd71246627264f67539154ee783aa8450acfa79139e802e64",
            member: Some("lib/x86_64-linux-gnu/libkrunfw.so.5.6.4"),
            member_sha256: Some("5ec9c03e97e2f6df7817b702eb8bfbc090b36c14186b33ddef4a2e9bfccb1c24"),
        }),
        poured_sha256: None,
        // `--fw-from-source` (kernel build) reference on the KVM host. Differs from the
        // release member: the upstream CI toolchain is not the host's.
        reference_build_sha256: Some(
            "f57aed764d365805de5610ac6d6db99bdc1f04773b57ee187a249116bbfddc55",
        ),
    },
};

/// Pins for an (os, arch), `None` when libkrun is unsupported there.
#[must_use]
pub fn pins_for(os: &str, arch: &str) -> Option<&'static PlatformPins> {
    [&MACOS_AARCH64, &LINUX_X86_64]
        .into_iter()
        .find(|p| p.os == os && p.arch == arch)
}

/// Pins for the running host.
pub fn host_pins() -> Result<&'static PlatformPins, ArtifactError> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    pins_for(os, arch).ok_or_else(|| ArtifactError::Unpinned {
        what: format!("libkrun for {os}/{arch}"),
        hint: "supported: macOS aarch64, Linux x86_64".into(),
    })
}

/// Default artifact dir: `<home>/artifacts/libkrun/<LIBKRUN_VERSION>/`.
#[must_use]
pub fn default_dir(home: &Path) -> PathBuf {
    home.join("artifacts").join("libkrun").join(LIBKRUN_VERSION)
}

// ---------------------------------------------------------------------------------------------
// Errors

/// Artifact resolution / install failures. Converts into [`sandcrab_core::SandboxError`].
#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("unpinned {what}: refusing to use it ({hint})")]
    Unpinned { what: String, hint: String },
    #[error(
        "libkrun artifacts not installed at `{dir}`: {detail}; run `scripts/fetch-libkrun.sh` \
         (or `sandcrab libkrun install`)"
    )]
    NotInstalled { dir: PathBuf, detail: String },
    #[error(
        "libkrun manifest `{path}` does not match the pins of this build: {detail}; run `sandcrab libkrun install`"
    )]
    ManifestMismatch { path: PathBuf, detail: String },
    #[error("digest mismatch for `{path}`: expected {expected}, got {actual}")]
    DigestMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("`{cmd}` failed: {detail}")]
    Command { cmd: String, detail: String },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

impl From<ArtifactError> for sandcrab_core::SandboxError {
    fn from(e: ArtifactError) -> Self {
        match e {
            ArtifactError::DigestMismatch {
                path,
                expected,
                actual,
            } => Self::DigestMismatch {
                image: path.display().to_string(),
                expected,
                actual,
            },
            other => Self::Backend {
                backend: "libkrun".into(),
                message: other.to_string(),
            },
        }
    }
}

fn io_err(context: impl Into<String>) -> impl FnOnce(io::Error) -> ArtifactError {
    let context = context.into();
    move |source| ArtifactError::Io { context, source }
}

// ---------------------------------------------------------------------------------------------
// Hashing

/// Lowercase hex SHA-256 of a file (streamed).
pub fn sha256_file(path: &Path) -> Result<String, ArtifactError> {
    let mut f = fs::File::open(path).map_err(io_err(format!("open {}", path.display())))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(io_err(format!("read {}", path.display())))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn verify_sha256(path: &Path, expected: &str) -> Result<(), ArtifactError> {
    let actual = sha256_file(path)?;
    if actual == expected {
        Ok(())
    } else {
        Err(ArtifactError::DigestMismatch {
            path: path.to_path_buf(),
            expected: expected.to_string(),
            actual,
        })
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---------------------------------------------------------------------------------------------
// Manifest

/// Where an installed library came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    /// Extracted from a pinned release asset (`origin_sha256` = member sha).
    Release,
    /// Built from the pinned git tag (`git_commit`).
    Source,
    /// Copied from the user's Homebrew by 0.5.6 and older. Only read, never installed.
    Homebrew,
}

impl Origin {
    /// The manifest spelling (`release` | `source` | `homebrew`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Source => "source",
            Self::Homebrew => "homebrew",
        }
    }
}

/// One library entry of `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibManifest {
    pub version: String,
    pub file: String,
    pub origin: Origin,
    /// Digest of the pinned input file (release member); `None` for `source`.
    pub origin_sha256: Option<String>,
    /// Commit the source build was made from; `None` unless `origin = source`.
    pub git_commit: Option<String>,
    /// Digest of the installed file.
    pub sha256: String,
    /// Post-copy modifications, in order (e.g. `install_name_tool -id libkrunfw.5.dylib`).
    pub fixups: Vec<String>,
    /// Stat stamp that goes with `sha256` (`sandcrab_rootfs::stamp`): a match spares the
    /// backend and the helper the hash. Written by the Rust installer, and recorded by
    /// [`Artifacts::resolve`] on first use of an install that lacks it (the shell installer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<FileStamp>,
}

/// `manifest.json` (written last, after every file is in place).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub os: String,
    pub arch: String,
    pub libkrun: LibManifest,
    pub libkrunfw: LibManifest,
}

impl Manifest {
    /// Read and parse `<dir>/manifest.json`.
    pub fn load(dir: &Path) -> Result<Self, ArtifactError> {
        let path = dir.join(MANIFEST_NAME);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ArtifactError::NotInstalled {
                    dir: dir.to_path_buf(),
                    detail: format!("no {MANIFEST_NAME}"),
                });
            }
            Err(e) => return Err(io_err(format!("read {}", path.display()))(e)),
        };
        serde_json::from_slice(&raw).map_err(|e| ArtifactError::ManifestMismatch {
            path,
            detail: format!("unparseable: {e}"),
        })
    }

    /// Check every manifest field against the compiled-in pins (no file I/O).
    pub fn check(&self, pins: &PlatformPins) -> Result<(), String> {
        if self.schema != MANIFEST_SCHEMA {
            return Err(format!("schema {} (want {MANIFEST_SCHEMA})", self.schema));
        }
        if self.os != pins.os || self.arch != pins.arch {
            return Err(format!(
                "installed for {}/{}, this host is {}/{}",
                self.os, self.arch, pins.os, pins.arch
            ));
        }
        check_lib(pins.libkrun, &self.libkrun)?;
        check_lib(pins.libkrunfw, &self.libkrunfw)
    }
}

fn check_lib(pin: LibPin, m: &LibManifest) -> Result<(), String> {
    let name = pin.name;
    if m.version != pin.version {
        return Err(format!(
            "{name} {} installed, {} pinned",
            m.version, pin.version
        ));
    }
    if m.file != pin.file_name {
        return Err(format!(
            "{name} file `{}`, expected `{}`",
            m.file, pin.file_name
        ));
    }
    if !is_sha256_hex(&m.sha256) {
        return Err(format!("{name} sha256 `{}` is malformed", m.sha256));
    }
    let origin_sha = || m.origin_sha256.as_deref().unwrap_or("<none>");
    match m.origin {
        Origin::Release | Origin::Homebrew => {
            let origin = m.origin.as_str();
            let pinned = match m.origin {
                Origin::Homebrew => pin.poured_sha256,
                _ => pin.release.and_then(|r| r.member_sha256),
            };
            let Some(pinned) = pinned else {
                return Err(format!(
                    "{name}: no pinned {origin} artifact on this platform"
                ));
            };
            if m.origin_sha256.as_deref() != Some(pinned) {
                return Err(format!(
                    "{name} {origin} input sha {} is not the pinned {pinned}",
                    origin_sha()
                ));
            }
            if m.fixups.is_empty() && m.sha256 != pinned {
                return Err(format!(
                    "{name} installed sha {} differs from its unmodified input {pinned}",
                    m.sha256
                ));
            }
        }
        Origin::Source => {
            if m.git_commit.as_deref() != Some(pin.git.commit) {
                return Err(format!(
                    "{name} built from commit {}, pinned {} ({})",
                    m.git_commit.as_deref().unwrap_or("<none>"),
                    pin.git.commit,
                    pin.git.tag
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Resolution

/// A library path plus the SHA-256 it must have when loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedPath {
    pub path: PathBuf,
    pub sha256: String,
    /// The stat stamp that goes with `sha256` (verified by [`Artifacts::resolve`]).
    pub stamp: Option<FileStamp>,
}

impl PinnedPath {
    /// Re-hash the file and compare (a full read; [`Self::verify_stamped`] is the fast path).
    pub fn verify(&self) -> Result<(), ArtifactError> {
        verify_sha256(&self.path, &self.sha256)
    }

    /// Open the file once and verify it through that fd: a matching stamp costs one
    /// `fstat`, anything else a full hash. On success the stamp is the current one (fresh after
    /// a re-hash; `None` if the file was too new to stamp).
    pub fn verify_stamped(&mut self) -> Result<(), ArtifactError> {
        let v = stamp::open_verified(&self.path, &self.sha256, self.stamp.as_ref())
            .map_err(|e| stamp_err(&self.path, &self.sha256, e))?;
        self.stamp = v.stamp;
        Ok(())
    }
}

impl From<PinnedPath> for crate::helper_proto::PinnedFile {
    fn from(p: PinnedPath) -> Self {
        Self {
            path: p.path,
            sha256: p.sha256,
            stamp: p.stamp,
        }
    }
}

/// A `sandcrab_rootfs` stamp/hash error as an [`ArtifactError`].
pub(crate) fn stamp_err(path: &Path, expected: &str, e: sandcrab_rootfs::Error) -> ArtifactError {
    match e {
        sandcrab_rootfs::Error::DigestMismatch { actual, .. } => ArtifactError::DigestMismatch {
            path: path.to_path_buf(),
            expected: expected.to_owned(),
            actual,
        },
        other => ArtifactError::Io {
            context: format!("verify {}", path.display()),
            source: io::Error::other(other.to_string()),
        },
    }
}

/// The verified libkrun + libkrunfw to load (libkrunfw first, see the module doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedArtifacts {
    pub dir: PathBuf,
    pub libkrun: PinnedPath,
    pub libkrunfw: PinnedPath,
    /// `None` when resolved with `verify_pins = false` (no manifest/pin checks).
    pub manifest: Option<Manifest>,
}

/// Namespace for artifact resolution.
pub struct Artifacts;

impl Artifacts {
    /// Resolve the libraries for `config`: `config.lib_dir`, else
    /// `<sandcrab_home>/artifacts/libkrun/<LIBKRUN_VERSION>/`; never a system path.
    pub fn resolve(config: &LibkrunConfig) -> Result<ResolvedArtifacts, ArtifactError> {
        let dir = match &config.lib_dir {
            Some(d) => d.clone(),
            None => default_dir(&sandcrab_rootfs::sandcrab_home().map_err(|e| {
                ArtifactError::NotInstalled {
                    dir: PathBuf::from("~/.sandcrab"),
                    detail: e.to_string(),
                }
            })?),
        };
        Self::resolve_dir(&dir, config.verify_pins)
    }

    /// Resolve the libraries in `dir` against the host's pins.
    pub fn resolve_dir(dir: &Path, verify_pins: bool) -> Result<ResolvedArtifacts, ArtifactError> {
        Self::resolve_with(dir, host_pins()?, verify_pins)
    }

    /// [`Self::resolve_dir`] against explicit pins (tests, `doctor` for other platforms).
    pub fn resolve_with(
        dir: &Path,
        pins: &PlatformPins,
        verify_pins: bool,
    ) -> Result<ResolvedArtifacts, ArtifactError> {
        if !verify_pins {
            let unverified = |pin: &LibPin| -> Result<PinnedPath, ArtifactError> {
                let path = dir.join(pin.file_name);
                if !path.is_file() {
                    return Err(ArtifactError::NotInstalled {
                        dir: dir.to_path_buf(),
                        detail: format!("missing {}", pin.file_name),
                    });
                }
                // Trust on first use: hash through one fd and stamp what was hashed.
                let file =
                    fs::File::open(&path).map_err(io_err(format!("open {}", path.display())))?;
                let (sha256, stamp) = stamp::hash_and_stamp(&file)
                    .map_err(io_err(format!("read {}", path.display())))?;
                Ok(PinnedPath {
                    path,
                    sha256,
                    stamp,
                })
            };
            tracing::warn!(dir = %dir.display(), "libkrun pin verification disabled (verify_pins=false)");
            return Ok(ResolvedArtifacts {
                dir: dir.to_path_buf(),
                libkrun: unverified(&pins.libkrun)?,
                libkrunfw: unverified(&pins.libkrunfw)?,
                manifest: None,
            });
        }
        let mut manifest = Manifest::load(dir)?;
        manifest
            .check(pins)
            .map_err(|detail| ArtifactError::ManifestMismatch {
                path: dir.join(MANIFEST_NAME),
                detail,
            })?;
        let pinned = |m: &LibManifest| -> Result<PinnedPath, ArtifactError> {
            let mut p = PinnedPath {
                path: dir.join(&m.file),
                sha256: m.sha256.clone(),
                stamp: m.stamp,
            };
            if !p.path.is_file() {
                return Err(ArtifactError::NotInstalled {
                    dir: dir.to_path_buf(),
                    detail: format!("missing {}", m.file),
                });
            }
            // One fstat when the recorded stamp matches; a full hash otherwise.
            p.verify_stamped()?;
            Ok(p)
        };
        let libkrun = pinned(&manifest.libkrun)?;
        let libkrunfw = pinned(&manifest.libkrunfw)?;
        if (libkrun.stamp, libkrunfw.stamp) != (manifest.libkrun.stamp, manifest.libkrunfw.stamp) {
            // First use of an install without stamps (or a benign metadata change): record the
            // stamps that now go with the verified digests, so later processes skip the hash.
            manifest.libkrun.stamp = libkrun.stamp.or(manifest.libkrun.stamp);
            manifest.libkrunfw.stamp = libkrunfw.stamp.or(manifest.libkrunfw.stamp);
            if let Err(e) = write_json(&dir.join(MANIFEST_NAME), &manifest) {
                tracing::warn!(error = %e, "could not record libkrun stat stamps (next use re-hashes)");
            }
        }
        Ok(ResolvedArtifacts {
            dir: dir.to_path_buf(),
            libkrun,
            libkrunfw,
            manifest: Some(manifest),
        })
    }
}

/// Write `value` as pretty JSON to `path` atomically (temp file, fsync, rename).
pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<(), ArtifactError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let leaf = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{leaf}.{}.tmp", std::process::id()));
    let mut json = serde_json::to_vec_pretty(value).expect("serializes");
    json.push(b'\n');
    let res = (|| {
        let mut f = fs::File::create(&tmp).map_err(io_err(format!("create {}", tmp.display())))?;
        f.write_all(&json)
            .and_then(|()| f.sync_all())
            .map_err(io_err(format!("write {}", tmp.display())))?;
        fs::rename(&tmp, path).map_err(io_err(format!("rename {}", path.display())))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Create `dir` and its missing parents `0700` (review R18: under a `0002` umask the state
/// tree came out group-writable, so group members could replace the helper or edit the
/// manifests). The umask can only remove bits from `0700`, so no umask makes them looser.
/// Existing directories are left as they are; [`check_private_dir`] refuses unsafe ones.
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Create one directory `0700` (fails if it exists).
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(dir)
}

/// Refuse a directory that others could write to (group/world-writable, not owned by us, or a
/// symlink): whoever can write it can replace a pinned file or its record.
pub fn check_private_dir(dir: &Path) -> Result<(), ArtifactError> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(dir).map_err(io_err(format!("stat {}", dir.display())))?;
    let uid = rustix::process::getuid().as_raw();
    let mode = m.mode();
    if !m.is_dir() || m.uid() != uid || mode & 0o022 != 0 {
        return Err(ArtifactError::Io {
            context: format!(
                "`{}` must be a directory owned by uid {uid} and not group/world-writable \
                 (is {}, uid {}, mode {:o}); fix it with `chmod go-w {}`",
                dir.display(),
                if m.is_dir() {
                    "a directory"
                } else {
                    "not a directory"
                },
                m.uid(),
                mode & 0o7777,
                dir.display()
            ),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Install (support for `sandcrab libkrun install`; `scripts/fetch-libkrun.sh` mirrors it)

/// One library to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub path: PathBuf,
    pub origin: Origin,
    /// Required for [`Origin::Source`]: the commit the file was built from.
    pub git_commit: Option<String>,
}

/// The two libraries to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallInput {
    pub libkrun: SourceFile,
    pub libkrunfw: SourceFile,
}

/// A post-copy modification of an installed library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fixup {
    /// macOS: `install_name_tool -id <leaf>` then `codesign -f -s -` (ad hoc re-sign).
    MachoLeafId(String),
    /// macOS: `install_name_tool -change` of [`HOMEBREW_DEPENDENCIES`] from the bottle's
    /// placeholder to the Homebrew prefix, then the same re-sign.
    MachoHomebrewPrefix,
    /// Linux: `patchelf --set-rpath '$ORIGIN'`.
    ElfRunpathOrigin,
}

impl Fixup {
    /// Manifest wording (the script writes the same strings).
    #[must_use]
    pub fn describe(&self) -> Vec<String> {
        match self {
            Self::MachoLeafId(leaf) => vec![
                format!("install_name_tool -id {leaf}"),
                "codesign -f -s -".into(),
            ],
            Self::MachoHomebrewPrefix => vec![
                format!("install_name_tool -change {BOTTLE_PREFIX} {HOMEBREW_PREFIX}"),
                "codesign -f -s -".into(),
            ],
            Self::ElfRunpathOrigin => vec!["patchelf --set-rpath $ORIGIN".into()],
        }
    }

    fn apply(&self, path: &Path) -> Result<(), ArtifactError> {
        match self {
            Self::MachoLeafId(leaf) => install_name_tool(path, &["-id".into(), leaf.clone()]),
            Self::MachoHomebrewPrefix => {
                let changes: Vec<String> = HOMEBREW_DEPENDENCIES
                    .iter()
                    .flat_map(|d| {
                        [
                            "-change".into(),
                            format!("{BOTTLE_PREFIX}/{d}"),
                            format!("{HOMEBREW_PREFIX}/{d}"),
                        ]
                    })
                    .collect();
                install_name_tool(path, &changes)
            }
            Self::ElfRunpathOrigin => run(Command::new("patchelf")
                .args(["--set-rpath", "$ORIGIN"])
                .arg(path)),
        }
    }
}

/// The fix-ups the installer applies to `pin` from `origin` on `pins.os` (see the module doc).
#[must_use]
pub fn fixups_for(pins: &PlatformPins, pin: &LibPin, origin: Origin) -> Vec<Fixup> {
    match (pins.os, pin.name, origin) {
        ("macos", "libkrunfw", _) => vec![Fixup::MachoLeafId(pin.file_name.into())],
        ("macos", "libkrun", Origin::Release) => vec![Fixup::MachoHomebrewPrefix],
        ("linux", "libkrun", Origin::Source) => vec![Fixup::ElfRunpathOrigin],
        _ => Vec::new(),
    }
}

/// Edit a Mach-O's load commands and sign it again, ad hoc (the edit voids its signature).
fn install_name_tool(path: &Path, args: &[String]) -> Result<(), ArtifactError> {
    // Absolute paths: never pick up a non-Apple `install_name_tool` from PATH.
    run(Command::new("/usr/bin/install_name_tool")
        .args(args)
        .arg(path))?;
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(path))
}

fn run(cmd: &mut Command) -> Result<(), ArtifactError> {
    let shown = format!("{cmd:?}");
    let out = cmd.output().map_err(|e| ArtifactError::Command {
        cmd: shown.clone(),
        detail: e.to_string(),
    })?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ArtifactError::Command {
            cmd: shown,
            detail: format!(
                "{}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        })
    }
}

/// Install `input` into `default_dir(home)` for the host's pins: verify each input's provenance,
/// copy, fix up, record the manifest, swap the directory into place. Returns the resolved result.
pub fn install_files(
    home: &Path,
    input: &InstallInput,
) -> Result<ResolvedArtifacts, ArtifactError> {
    let pins = host_pins()?;
    install_with(&default_dir(home), pins, input, &|f, p| f.apply(p))
}

/// Download `url` to `dest` with `curl` (HTTPS only). The caller checks the digest.
pub(crate) fn download(url: &str, dest: &Path) -> Result<(), ArtifactError> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--proto", "=https", "--tlsv1.2", "--retry", "3"]);
    if url.starts_with("https://ghcr.io/") {
        // The registry wants a token even for public files. This is the anonymous one that
        // Homebrew sends; it is no secret. curl drops it on the redirect to another host.
        cmd.args(["-H", "Authorization: Bearer QQ=="]);
    }
    run(cmd.arg("-o").arg(dest).arg(url))
}

/// Refuse to install on a Mac that lacks what the libkrun bottle loads: it would fail at the
/// first spawn instead.
fn check_homebrew_dependencies(prefix: &Path) -> Result<(), ArtifactError> {
    match HOMEBREW_DEPENDENCIES
        .iter()
        .map(|d| prefix.join(d))
        .find(|p| !p.is_file())
    {
        None => Ok(()),
        Some(missing) => Err(ArtifactError::Io {
            context: format!(
                "libkrun loads `{}`: run `brew install molten-vk libepoxy` (or pass --from-source, \
                 which needs Rust, clang, lld and xz)",
                missing.display()
            ),
            source: io::ErrorKind::NotFound.into(),
        }),
    }
}

/// Download the pinned release assets of both libraries, verify them and install into
/// `default_dir(home)` (macOS arm64).
pub fn install_release(home: &Path) -> Result<ResolvedArtifacts, ArtifactError> {
    let pins = host_pins()?;
    if pins.os == "macos" {
        check_homebrew_dependencies(Path::new(HOMEBREW_PREFIX))?;
    }
    install_release_with(&default_dir(home), pins, &|f, p| f.apply(p))
}

fn install_release_with(
    dest: &Path,
    pins: &PlatformPins,
    apply: &ApplyFixup<'_>,
) -> Result<ResolvedArtifacts, ArtifactError> {
    let parent = dest.parent().expect("artifact dir has a parent");
    let tmp = parent.join(format!(".download.{}", std::process::id()));
    let fetch = |pin: &LibPin| -> Result<SourceFile, ArtifactError> {
        let asset = pin.release.and_then(|a| Some((a, a.member?)));
        let (asset, member) = asset.ok_or_else(|| ArtifactError::Unpinned {
            what: format!("{} release on {}/{}", pin.name, pins.os, pins.arch),
            hint: "use scripts/fetch-libkrun.sh --from-source".into(),
        })?;
        let tarball = tmp.join(format!("{}.tar.gz", pin.name));
        download(asset.url, &tarball)?;
        verify_sha256(&tarball, asset.sha256)?;
        run(Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&tmp)
            .arg(member))?;
        Ok(SourceFile {
            path: tmp.join(member),
            origin: Origin::Release,
            git_commit: None,
        })
    };
    create_private_dir_all(&tmp).map_err(io_err(format!("create {}", tmp.display())))?;
    let res = (|| {
        let input = InstallInput {
            libkrun: fetch(&pins.libkrun)?,
            libkrunfw: fetch(&pins.libkrunfw)?,
        };
        install_with(dest, pins, &input, apply)
    })();
    let _ = fs::remove_dir_all(&tmp);
    res
}

type ApplyFixup<'a> = dyn Fn(&Fixup, &Path) -> Result<(), ArtifactError> + 'a;

fn install_with(
    dest: &Path,
    pins: &PlatformPins,
    input: &InstallInput,
    apply: &ApplyFixup<'_>,
) -> Result<ResolvedArtifacts, ArtifactError> {
    let parent = dest.parent().expect("artifact dir has a parent");
    create_private_dir_all(parent).map_err(io_err(format!("create {}", parent.display())))?;
    let leaf = dest.file_name().expect("versioned dir").to_string_lossy();
    let staging = parent.join(format!(".{leaf}.staging.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    let res = (|| {
        create_private_dir(&staging).map_err(io_err(format!("create {}", staging.display())))?;
        let libkrun = stage_lib(&staging, pins, &pins.libkrun, &input.libkrun, apply)?;
        let libkrunfw = stage_lib(&staging, pins, &pins.libkrunfw, &input.libkrunfw, apply)?;
        let manifest = Manifest {
            schema: MANIFEST_SCHEMA,
            os: pins.os.into(),
            arch: pins.arch.into(),
            libkrun,
            libkrunfw,
        };
        manifest
            .check(pins)
            .map_err(|detail| ArtifactError::ManifestMismatch {
                path: staging.join(MANIFEST_NAME),
                detail,
            })?;
        let mpath = staging.join(MANIFEST_NAME);
        let mut json = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
        json.push(b'\n');
        let mut f =
            fs::File::create(&mpath).map_err(io_err(format!("create {}", mpath.display())))?;
        f.write_all(&json)
            .and_then(|()| f.sync_all())
            .map_err(io_err(format!("write {}", mpath.display())))?;
        // Swap into place: old → .old, staging → dest, drop old.
        let old = parent.join(format!(".{leaf}.old.{}", std::process::id()));
        if dest.exists() {
            fs::rename(dest, &old).map_err(io_err(format!("move aside {}", dest.display())))?;
        }
        fs::rename(&staging, dest).map_err(io_err(format!("install {}", dest.display())))?;
        let _ = fs::remove_dir_all(&old);
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    res?;
    Artifacts::resolve_with(dest, pins, true)
}

fn stage_lib(
    staging: &Path,
    pins: &PlatformPins,
    pin: &LibPin,
    src: &SourceFile,
    apply: &ApplyFixup<'_>,
) -> Result<LibManifest, ArtifactError> {
    let unpinned = |what: &str| ArtifactError::Unpinned {
        what: format!("{what} {} on {}/{}", pin.name, pins.os, pins.arch),
        hint: "this build has no pin for that source".into(),
    };
    let (origin_sha256, git_commit) = match src.origin {
        Origin::Release => {
            let sha = pin
                .release
                .and_then(|r| r.member_sha256)
                .ok_or_else(|| unpinned("release"))?;
            verify_sha256(&src.path, sha)?;
            (Some(sha.to_string()), None)
        }
        Origin::Source => {
            if src.git_commit.as_deref() != Some(pin.git.commit) {
                return Err(unpinned(&format!(
                    "source build from commit {}",
                    src.git_commit.as_deref().unwrap_or("<unknown>")
                )));
            }
            (None, Some(pin.git.commit.to_string()))
        }
        Origin::Homebrew => return Err(unpinned("Homebrew copy of")),
    };
    let dest = staging.join(pin.file_name);
    fs::copy(&src.path, &dest).map_err(io_err(format!(
        "copy {} → {}",
        src.path.display(),
        dest.display()
    )))?;
    let set_mode = |mode| {
        fs::set_permissions(&dest, fs::Permissions::from_mode(mode))
            .map_err(io_err(format!("chmod {}", dest.display())))
    };
    set_mode(0o644)?;
    let fixups = fixups_for(pins, pin, src.origin);
    for f in &fixups {
        apply(f, &dest)?;
    }
    set_mode(0o444)?;
    // Hash + stamp through one fd, after the last chmod (publishing renames the directory,
    // which leaves the files' ctime alone).
    let (sha256, stamp) = stamp::record(&dest).map_err(|e| stamp_err(&dest, "", e))?;
    Ok(LibManifest {
        version: pin.version.into(),
        file: pin.file_name.into(),
        origin: src.origin,
        origin_sha256,
        git_commit,
        sha256,
        fixups: fixups.iter().flat_map(Fixup::describe).collect(),
        stamp: Some(stamp),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const SHA_XYZ: &str = "3608bca1e44ea6c4d268eb6db02260269892c0b42b86bbf1e77a6fa16c3c9282";

    /// Test pins: a "linux" platform whose libkrunfw comes from a release (no fix-up) and whose
    /// libkrun is a source build (patchelf), with a release pin on libkrun too.
    fn test_pins() -> PlatformPins {
        let mut p = LINUX_X86_64;
        let asset = |sha| AssetPin {
            url: "https://example.invalid/asset.tgz",
            sha256: SHA_ABC,
            member: Some("lib"),
            member_sha256: Some(sha),
        };
        p.libkrun.release = Some(asset(SHA_XYZ));
        p.libkrunfw.release = Some(asset(SHA_ABC));
        p
    }

    /// Fix-up stand-in: append a byte (changes the digest like a real one would).
    fn fake_fixup(_: &Fixup, p: &Path) -> Result<(), ArtifactError> {
        let mut f = fs::OpenOptions::new().append(true).open(p).unwrap();
        f.write_all(b"!").unwrap();
        Ok(())
    }

    fn inputs(dir: &Path) -> InstallInput {
        fs::write(dir.join("krun-src"), b"built").unwrap();
        fs::write(dir.join("fw-src"), b"abc").unwrap();
        InstallInput {
            libkrun: SourceFile {
                path: dir.join("krun-src"),
                origin: Origin::Source,
                git_commit: Some(LIBKRUN_GIT.commit.into()),
            },
            libkrunfw: SourceFile {
                path: dir.join("fw-src"),
                origin: Origin::Release,
                git_commit: None,
            },
        }
    }

    #[test]
    fn pins_are_well_formed() {
        for p in [&MACOS_AARCH64, &LINUX_X86_64] {
            assert_eq!(pins_for(p.os, p.arch), Some(p));
            for lib in [&p.libkrun, &p.libkrunfw] {
                assert!(lib.git.repo.starts_with("https://github.com/libkrun/"));
                assert_eq!(lib.git.tag, format!("v{}", lib.version));
                assert_eq!(lib.git.commit.len(), 40);
                let mut shas: Vec<&str> = Vec::new();
                if let Some(r) = lib.release {
                    // Named after its version, or (a registry blob) after its own digest.
                    assert!(r.url.starts_with("https://"));
                    assert!(r.url.contains(lib.version) || r.url.ends_with(r.sha256));
                    assert!(
                        r.member
                            .is_some_and(|m| m.contains(lib.version) || p.os == "linux")
                    );
                    shas.push(r.sha256);
                    shas.extend(r.member_sha256);
                    assert_eq!(r.member.is_some(), r.member_sha256.is_some());
                }
                shas.extend(lib.reference_build_sha256);
                for s in shas {
                    assert!(is_sha256_hex(s), "{s}");
                }
            }
        }
        assert!(is_sha256_hex(LIBKRUNFW_PREBUILT_KERNEL_AARCH64.sha256));
        assert!(is_sha256_hex(LIBKRUNFW_KERNEL_SOURCE.sha256));
        assert!(LIBKRUNFW_KERNEL_SOURCE.url.contains(LIBKRUNFW_VERSION));
        assert!(pins_for("macos", "x86_64").is_none());
        assert!(pins_for("linux", "aarch64").is_none());
        // libkrun has no release assets upstream; macOS takes Homebrew's build.
        assert!(LINUX_X86_64.libkrun.release.is_none());
        assert!(MACOS_AARCH64.libkrun.release.is_some());
        assert!(MACOS_AARCH64.libkrunfw.release.is_some());
        assert!(LINUX_X86_64.libkrunfw.release.is_some());
    }

    #[test]
    fn fixups_per_platform() {
        let m = &MACOS_AARCH64;
        assert_eq!(
            fixups_for(m, &m.libkrun, Origin::Release),
            vec![Fixup::MachoHomebrewPrefix]
        );
        assert_eq!(fixups_for(m, &m.libkrun, Origin::Source), vec![]);
        assert_eq!(
            fixups_for(m, &m.libkrunfw, Origin::Release),
            vec![Fixup::MachoLeafId("libkrunfw.5.dylib".into())]
        );
        let l = &LINUX_X86_64;
        assert_eq!(
            fixups_for(l, &l.libkrun, Origin::Source),
            vec![Fixup::ElfRunpathOrigin]
        );
        assert_eq!(fixups_for(l, &l.libkrunfw, Origin::Release), vec![]);
        assert_eq!(fixups_for(l, &l.libkrunfw, Origin::Source), vec![]);
    }

    #[test]
    fn install_then_resolve() {
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("a/libkrun/1.19.8");
        let r = install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        assert_eq!(r.libkrunfw.path, dest.join("libkrunfw.so.5"));
        assert_eq!(
            r.libkrunfw.sha256, SHA_ABC,
            "release member copied unmodified"
        );
        assert_eq!(fs::read(&r.libkrun.path).unwrap(), b"built!");
        assert_eq!(r.libkrun.sha256, sha256_file(&r.libkrun.path).unwrap());
        let m = r.manifest.as_ref().unwrap();
        assert_eq!(m.libkrun.origin, Origin::Source);
        assert_eq!(m.libkrun.fixups, vec!["patchelf --set-rpath $ORIGIN"]);
        assert!(m.libkrunfw.fixups.is_empty());
        let mode = fs::metadata(&r.libkrun.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444);
        // Re-resolving gives the same answer; reinstalling over it works.
        assert_eq!(Artifacts::resolve_with(&dest, &pins, true).unwrap(), r);
        install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        // No staging / old dirs left behind.
        let left: Vec<_> = fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("1.19.8")]);
    }

    #[test]
    fn tampered_file_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("d");
        let r = install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        fs::set_permissions(&r.libkrunfw.path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&r.libkrunfw.path, b"evil").unwrap();
        let e = Artifacts::resolve_with(&dest, &pins, true).unwrap_err();
        assert!(matches!(e, ArtifactError::DigestMismatch { .. }), "{e}");
        let core: sandcrab_core::SandboxError = e.into();
        assert!(matches!(
            core,
            sandcrab_core::SandboxError::DigestMismatch { .. }
        ));
        // verify_pins=false accepts it, and the returned sha is the current digest.
        let u = Artifacts::resolve_with(&dest, &pins, false).unwrap();
        assert!(u.manifest.is_none());
        u.libkrunfw.verify().unwrap();
        // PinnedPath::verify catches a swap after resolution.
        fs::write(&r.libkrunfw.path, b"evil2").unwrap();
        assert!(u.libkrunfw.verify().is_err());
    }

    #[test]
    fn install_stamps_files_in_private_dirs() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("a/libkrun/1.19.8");
        let r = install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        // 0700 whatever the umask (the test runs under the default 022, which gives 0755).
        for d in [
            &dest,
            dest.parent().unwrap(),
            dest.parent().unwrap().parent().unwrap(),
        ] {
            assert_eq!(
                fs::metadata(d).unwrap().mode() & 0o777,
                0o700,
                "{}",
                d.display()
            );
            check_private_dir(d).unwrap();
        }
        let m = r.manifest.as_ref().unwrap();
        assert!(m.libkrun.stamp.is_some() && m.libkrunfw.stamp.is_some());
        assert_eq!(r.libkrun.stamp, m.libkrun.stamp);
        // A group-writable artifact dir is refused.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(check_private_dir(&dest).is_err());
    }

    #[test]
    fn unstamped_install_is_stamped_on_first_resolve_and_swaps_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("d");
        install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        // What scripts/fetch-libkrun.sh writes: no stamps.
        let mut m = Manifest::load(&dest).unwrap();
        m.libkrun.stamp = None;
        m.libkrunfw.stamp = None;
        write_json(&dest.join(MANIFEST_NAME), &m).unwrap();
        let r = Artifacts::resolve_with(&dest, &pins, true).unwrap();
        let on_disk = Manifest::load(&dest).unwrap();
        assert!(on_disk.libkrun.stamp.is_some(), "recorded on first use");
        assert_eq!(on_disk.libkrunfw.stamp, r.libkrunfw.stamp);
        // Same name, other inode, same size: refused (re-hashed, digest differs).
        let evil = dest.join("evil");
        fs::write(&evil, b"ab!").unwrap();
        fs::rename(&evil, &r.libkrunfw.path).unwrap();
        let e = Artifacts::resolve_with(&dest, &pins, true).unwrap_err();
        assert!(matches!(e, ArtifactError::DigestMismatch { .. }), "{e}");
    }

    #[test]
    fn manifest_edited_to_stamp_another_file_is_refused() {
        // Review N2: another file is moved in under the pinned name, and its genuine (sha,
        // stamp) record is used to edit the manifest's stamp (the sha must stay the compiled
        // pin, `Manifest::check` enforces it). The stamp vouches for the other file's digest,
        // not the pin, so it is no hit: the file is hashed and refused.
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("d");
        let r = install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        let evil = t.path().join("evil");
        fs::write(&evil, b"ab!").unwrap();
        fs::rename(&evil, &r.libkrunfw.path).unwrap();
        let (_, evil_stamp) = stamp::record(&r.libkrunfw.path).unwrap();
        let mut m = Manifest::load(&dest).unwrap();
        assert_eq!(m.libkrunfw.sha256, SHA_ABC, "the compiled pin");
        m.libkrunfw.stamp = Some(evil_stamp);
        write_json(&dest.join(MANIFEST_NAME), &m).unwrap();
        let e = Artifacts::resolve_with(&dest, &pins, true).unwrap_err();
        assert!(matches!(e, ArtifactError::DigestMismatch { .. }), "{e}");
        // The same edit through the helper's pin (backend → helper) is refused too.
        let pin = crate::helper_proto::PinnedFile {
            path: r.libkrunfw.path.clone(),
            sha256: SHA_ABC.into(),
            stamp: Some(evil_stamp),
        };
        assert!(matches!(
            crate::verified::open_pinned(&pin),
            Err(crate::verified::PinError::Mismatch(_))
        ));
    }

    #[test]
    fn wrong_inputs_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("d");
        // Release input with the wrong digest.
        let i = inputs(t.path());
        fs::write(&i.libkrunfw.path, b"not abc").unwrap();
        let e = install_with(&dest, &pins, &i, &fake_fixup).unwrap_err();
        assert!(matches!(e, ArtifactError::DigestMismatch { .. }), "{e}");
        assert!(!dest.exists());
        // Source build from another commit.
        let mut i = inputs(t.path());
        i.libkrun.git_commit = Some("0".repeat(40));
        let e = install_with(&dest, &pins, &i, &fake_fixup).unwrap_err();
        assert!(matches!(e, ArtifactError::Unpinned { .. }), "{e}");
        // An origin this platform has no pin for (a release libkrun on Linux).
        let mut i = inputs(t.path());
        i.libkrun.origin = Origin::Release;
        let e = install_with(&dest, &LINUX_X86_64, &i, &fake_fixup).unwrap_err();
        assert!(e.to_string().contains("unpinned release libkrun"), "{e}");
        assert!(!dest.exists(), "nothing installed on failure");
        assert_eq!(
            fs::read_dir(t.path()).unwrap().count(),
            2,
            "no staging left"
        );
    }

    #[test]
    fn manifest_checks() {
        let t = tempfile::tempdir().unwrap();
        let pins = test_pins();
        let dest = t.path().join("d");
        let good = install_with(&dest, &pins, &inputs(t.path()), &fake_fixup)
            .unwrap()
            .manifest
            .unwrap();
        good.check(&pins).unwrap();
        let bad = |f: &dyn Fn(&mut Manifest)| {
            let mut m = good.clone();
            f(&mut m);
            m.check(&pins).unwrap_err()
        };
        assert!(bad(&|m| m.os = "macos".into()).contains("installed for macos"));
        assert!(bad(&|m| m.libkrun.version = "1.19.7".into()).contains("1.19.7 installed"));
        assert!(bad(&|m| m.libkrunfw.file = "libkrunfw.so".into()).contains("file"));
        assert!(bad(&|m| m.libkrun.git_commit = None).contains("built from commit <none>"));
        assert!(
            bad(&|m| m.libkrunfw.origin_sha256 = Some(SHA_XYZ.into())).contains("not the pinned")
        );
        // An unmodified release input must be installed byte for byte.
        assert!(bad(&|m| m.libkrunfw.sha256 = SHA_XYZ.into()).contains("unmodified"));
        assert!(bad(&|m| m.libkrun.sha256 = "ABC".into()).contains("malformed"));
        assert!(bad(&|m| m.schema = 2).contains("schema"));
        // libkrun has its own release pin.
        let mut m = good.clone();
        m.libkrun.origin = Origin::Release;
        m.libkrun.origin_sha256 = Some(SHA_XYZ.into());
        m.check(&pins).unwrap();
        m.libkrun.origin_sha256 = Some(SHA_ABC.into());
        assert!(m.check(&pins).is_err());
        // Real pins: a release libkrun is unpinned on Linux.
        assert!(m.check(&LINUX_X86_64).unwrap_err().contains("no pinned"));
    }

    /// The manifest 0.5.6 wrote on a Mac (`scripts/fetch-libkrun.sh`; the Rust installer's
    /// differs by the stat stamps only). The literals are 0.5.6's pins.
    const MANIFEST_0_5_6: &str = r#"{
      "schema": 1, "os": "macos", "arch": "aarch64",
      "libkrun": {
        "version": "1.19.8", "file": "libkrun.1.dylib", "origin": "homebrew",
        "origin_sha256": "3c2ffda8f326e6cdcbb504d8e7dc450f84dca8c57b001fce7b6bc6dbdaca5b5a",
        "git_commit": null,
        "sha256": "3c2ffda8f326e6cdcbb504d8e7dc450f84dca8c57b001fce7b6bc6dbdaca5b5a",
        "fixups": []
      },
      "libkrunfw": {
        "version": "5.6.4", "file": "libkrunfw.5.dylib", "origin": "homebrew",
        "origin_sha256": "1ccb5283921f36fedaa8f85ba6265e298a6b86d56be49f642c768b32102b91df",
        "git_commit": null,
        "sha256": "3608bca1e44ea6c4d268eb6db02260269892c0b42b86bbf1e77a6fa16c3c9282",
        "fixups": ["install_name_tool -id libkrunfw.5.dylib", "codesign -f -s -"]
      }
    }"#;

    #[test]
    fn an_install_from_0_5_6_is_still_accepted() {
        let m: Manifest = serde_json::from_str(MANIFEST_0_5_6).unwrap();
        m.check(&MACOS_AARCH64).unwrap();
        let mut other = m.clone();
        other.libkrun.origin_sha256 = Some(SHA_ABC.into());
        assert!(other.check(&MACOS_AARCH64).is_err());
        let mut other = m.clone();
        other.libkrun.sha256 = SHA_ABC.into();
        assert!(
            other.check(&MACOS_AARCH64).is_err(),
            "libkrun is byte-pinned"
        );

        // Resolved from disk, the record keeps its origin; nothing installs from one.
        let t = tempfile::tempdir().unwrap();
        let mut pins = test_pins();
        pins.libkrunfw.poured_sha256 = Some(SHA_ABC);
        let dest = t.path().join("d");
        install_with(&dest, &pins, &inputs(t.path()), &fake_fixup).unwrap();
        let mut m = Manifest::load(&dest).unwrap();
        m.libkrunfw.origin = Origin::Homebrew;
        m.libkrunfw.stamp = None;
        write_json(&dest.join(MANIFEST_NAME), &m).unwrap();
        Artifacts::resolve_with(&dest, &pins, true).unwrap();
        let on_disk = Manifest::load(&dest).unwrap();
        assert_eq!(on_disk.libkrunfw.origin, Origin::Homebrew);
        assert!(on_disk.libkrunfw.stamp.is_some());

        let mut i = inputs(t.path());
        i.libkrunfw.origin = Origin::Homebrew;
        let e = install_with(&t.path().join("e"), &pins, &i, &fake_fixup).unwrap_err();
        assert!(matches!(e, ArtifactError::Unpinned { .. }), "{e}");
    }

    #[test]
    fn missing_homebrew_dependencies_are_named() {
        let t = tempfile::tempdir().unwrap();
        let e = check_homebrew_dependencies(t.path())
            .unwrap_err()
            .to_string();
        assert!(e.contains("brew install molten-vk libepoxy"), "{e}");
        for d in HOMEBREW_DEPENDENCIES {
            fs::create_dir_all(t.path().join(d).parent().unwrap()).unwrap();
            fs::write(t.path().join(d), b"").unwrap();
        }
        check_homebrew_dependencies(t.path()).unwrap();
    }

    #[test]
    fn missing_install_is_a_clear_error() {
        let t = tempfile::tempdir().unwrap();
        let e = Artifacts::resolve_with(t.path(), &test_pins(), true).unwrap_err();
        assert!(e.to_string().contains("scripts/fetch-libkrun.sh"), "{e}");
        fs::write(t.path().join(MANIFEST_NAME), b"{").unwrap();
        let e = Artifacts::resolve_with(t.path(), &test_pins(), true).unwrap_err();
        assert!(matches!(e, ArtifactError::ManifestMismatch { .. }), "{e}");
        let e = Artifacts::resolve_with(t.path(), &test_pins(), false).unwrap_err();
        assert!(e.to_string().contains("missing libkrun.so.1"), "{e}");
    }

    #[test]
    fn resolve_uses_lib_dir_override() {
        let t = tempfile::tempdir().unwrap();
        let mut c = LibkrunConfig::with_home(Path::new("/nonexistent-home"), "/c");
        c.lib_dir = Some(t.path().to_path_buf());
        let e = Artifacts::resolve(&c).unwrap_err().to_string();
        if host_pins().is_ok() {
            assert!(e.contains(&t.path().display().to_string()), "{e}");
        } else {
            assert!(e.contains("unpinned"), "{e}");
        }
    }

    /// `scripts/fetch-libkrun.sh` mirrors these pins; keep them in lockstep.
    #[test]
    fn script_mirrors_pins() {
        let script = include_str!("../../../scripts/fetch-libkrun.sh");
        let get = |key: &str| -> String {
            let line = script
                .lines()
                .find(|l| l.starts_with(&format!("{key}=")))
                .unwrap_or_else(|| panic!("{key}= missing in fetch-libkrun.sh"));
            line[key.len() + 1..].trim_matches('"').to_string()
        };
        let m = &MACOS_AARCH64;
        let l = &LINUX_X86_64;
        let fw_rel = l.libkrunfw.release.unwrap();
        let krun_mac = m.libkrun.release.unwrap();
        let fw_mac = m.libkrunfw.release.unwrap();
        for (key, want) in [
            ("LIBKRUN_VERSION", LIBKRUN_VERSION),
            ("LIBKRUNFW_VERSION", LIBKRUNFW_VERSION),
            ("LIBKRUN_REPO", LIBKRUN_GIT.repo),
            ("LIBKRUN_TAG", LIBKRUN_GIT.tag),
            ("LIBKRUN_COMMIT", LIBKRUN_GIT.commit),
            ("LIBKRUNFW_REPO", LIBKRUNFW_GIT.repo),
            ("LIBKRUNFW_TAG", LIBKRUNFW_GIT.tag),
            ("LIBKRUNFW_COMMIT", LIBKRUNFW_GIT.commit),
            ("MAC_LIBKRUN_URL", krun_mac.url),
            ("MAC_LIBKRUN_SHA256", krun_mac.sha256),
            ("MAC_LIBKRUN_MEMBER", krun_mac.member.unwrap()),
            ("MAC_LIBKRUN_MEMBER_SHA256", krun_mac.member_sha256.unwrap()),
            ("MAC_LIBKRUNFW_URL", fw_mac.url),
            ("MAC_LIBKRUNFW_SHA256", fw_mac.sha256),
            ("MAC_LIBKRUNFW_MEMBER", fw_mac.member.unwrap()),
            ("MAC_LIBKRUNFW_MEMBER_SHA256", fw_mac.member_sha256.unwrap()),
            ("MAC_HOMEBREW_PREFIX", HOMEBREW_PREFIX),
            ("MAC_LIBKRUN_FILE", m.libkrun.file_name),
            ("MAC_LIBKRUNFW_FILE", m.libkrunfw.file_name),
            ("MAC_FW_KERNEL_URL", LIBKRUNFW_PREBUILT_KERNEL_AARCH64.url),
            (
                "MAC_FW_KERNEL_SHA256",
                LIBKRUNFW_PREBUILT_KERNEL_AARCH64.sha256,
            ),
            ("FW_KERNEL_SRC_URL", LIBKRUNFW_KERNEL_SOURCE.url),
            ("FW_KERNEL_SRC_SHA256", LIBKRUNFW_KERNEL_SOURCE.sha256),
            ("LINUX_LIBKRUN_FILE", l.libkrun.file_name),
            ("LINUX_LIBKRUNFW_FILE", l.libkrunfw.file_name),
            ("LINUX_FW_URL", fw_rel.url),
            ("LINUX_FW_SHA256", fw_rel.sha256),
            ("LINUX_FW_MEMBER", fw_rel.member.unwrap()),
            ("LINUX_FW_MEMBER_SHA256", fw_rel.member_sha256.unwrap()),
            ("MANIFEST_SCHEMA", &MANIFEST_SCHEMA.to_string()),
        ] {
            assert_eq!(get(key), want, "{key}");
        }
    }

    /// End to end on a Mac with `brew install molten-vk libepoxy` (network): the Rust
    /// installer and `scripts/fetch-libkrun.sh` produce the same manifest, both resolve, the
    /// libraries load, and the script refuses a download that is not the pinned one.
    #[test]
    #[ignore = "needs macOS arm64, Homebrew molten-vk + libepoxy and the network"]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn release_install_matches_script() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fetch-libkrun.sh");
        let t = tempfile::tempdir().unwrap();
        let rust_home = t.path().join("rust");
        let r = install_release(&rust_home).unwrap();
        let rm = r.manifest.clone().unwrap();

        let sh_home = t.path().join("sh");
        let out = Command::new("bash")
            .arg(&script)
            .arg("--home")
            .arg(&sh_home)
            .arg("--no-netstack")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let s = Artifacts::resolve_dir(&default_dir(&sh_home), true).unwrap();
        assert_eq!(s.manifest.unwrap(), {
            // The script records no stat stamps; `resolve` has added them since.
            let mut want = rm;
            want.libkrun.stamp = s.libkrun.stamp;
            want.libkrunfw.stamp = s.libkrunfw.stamp;
            want
        });
        // Both load, libkrunfw first: the rewritten paths and signatures hold.
        let py = "import ctypes,sys; [ctypes.CDLL(p) for p in sys.argv[1:]]";
        run(Command::new("python3")
            .args(["-I", "-c", py])
            .args([&r.libkrunfw.path, &r.libkrun.path]))
        .unwrap();

        // A fake `curl` that delivers something else: refused, nothing installed.
        let bin = t.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let shim = bin.join("curl");
        fs::write(
            &shim,
            "#!/bin/sh\nwhile [ \"$1\" != -o ]; do shift; done\necho evil > \"$2\"\n",
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let bad_home = t.path().join("bad");
        let out = Command::new("bash")
            .arg(&script)
            .arg("--home")
            .arg(&bad_home)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        assert!(!default_dir(&bad_home).exists());
    }
}
