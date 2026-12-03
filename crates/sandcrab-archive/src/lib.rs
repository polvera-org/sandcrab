//! Workspace archives (`sandcrab-tar-v1`, see [`sandcrab_protocol::init::archive`]): the one
//! packer and the one unpacker, shared by the host and by `crabd`.
//!
//! Both directions are hostile: the host unpacks what a guest sends back, and the guest
//! unpacks what a host sends in, with the same rules.
//!
//! | Threat | Rule |
//! | --- | --- |
//! | Path traversal | Absolute paths, `..`, NUL, over-long or over-deep paths reject the whole archive |
//! | Symlink escape on unpack | Every parent must be a real directory made by this unpack (`lstat`, never followed); files are created `O_CREAT \| O_EXCL` |
//! | Special entries | Only directories, regular files and symlinks. Hard links, devices, FIFOs, setuid and setgid bits reject the archive |
//! | Memory and decompression bombs | A guard beneath the tar reader refuses, at the header, a long-name or long-link entry over the path limit and every pax or GNU sparse entry, and counts all content, ignored entries included, against the byte limit |
//! | Truncation | A missing end-of-archive marker rejects the archive; a chunk stream without its end chunk and a gzip stream without a valid trailer are errors |
//! | Symlink escape on pack | Symlinks are stored, never followed; the walk stays on one filesystem |
//!
//! - [`unpack_safe`], [`UnpackLimits`], [`mask_mode`]: the unpacker ([`unpack`]).
//! - [`pack_tree`], [`scan_tree`], [`check_fits`], [`check_limits`]: the packer and its
//!   stat-only twin ([`pack`]).
//! - [`IgnoreSet`]: ignore globs, applied when packing and when unpacking ([`ignore`]).
//! - [`CompressWriter`], [`DecompressReader`], [`expect_end`]: optional gzip ([`gzip`]).
//! - [`ChunkWriter`], [`ChunkReader`]: length-prefixed chunks with an end chunk, for a
//!   connection without half-close ([`chunk`]).
//!
//! A sender stacks `pack_tree_with` → `CompressWriter` → `ChunkWriter` → connection and
//! finishes each layer in that order. A receiver stacks connection → `ChunkReader` →
//! `DecompressReader` → `unpack_safe`, then calls `DecompressReader::finish` and
//! `ChunkReader::finish`: only then is the transfer known to be complete.
//!
//! Everything is blocking `std::io`; there is no async runtime in this crate. Unix only.

pub mod chunk;
mod error;
pub mod gzip;
pub mod ignore;
pub mod pack;
pub mod unpack;

pub use chunk::{
    CHUNK_HEADER_LEN, ChunkError, ChunkReader, ChunkWriter, END_CHUNK, MAX_CHUNK_LEN,
    encode_chunk_header, parse_chunk_header,
};
pub use error::{Error, Result};
pub use gzip::{
    CompressWriter, Compression, DecompressReader, GZIP_LEVEL, MAX_TRAILING_BYTES, expect_end,
};
pub use ignore::{IgnoreSet, MAX_IGNORE_PATTERN_LEN, MAX_IGNORE_PATTERNS};
pub use pack::{
    PackOptions, PackStats, TreeScan, check_fits, check_limits, pack_tree, pack_tree_with,
    scan_tree, scan_tree_with,
};
pub use unpack::{
    CAPACITY_SLACK_BYTES, UnpackLimits, UnpackStats, mask_mode, unpack_safe, unpack_safe_ignoring,
};
