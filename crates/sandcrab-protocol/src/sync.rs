//! `workspace.import` and `workspace.export` (protocol 0.4): copy one directory tree into or
//! out of a sandbox as a [`sandcrab-tar-v1`](crate::init::archive) archive, each on its own
//! dedicated connection.
//!
//! A fresh connection (after `auth` where a token is set) sends one frame. After the ack the
//! archive travels as [chunks](encode_chunk_header), not frames; one last frame closes the
//! exchange.
//!
//! ```text
//! import (host to guest)
//! -> {"jsonrpc":"2.0","id":1,"method":"workspace.import","params":{"guest_path":"/workspace","mode":"rw"}}
//! <- {"jsonrpc":"2.0","id":1,"result":{"format":"sandcrab-tar-v1"}}
//! -> chunk, chunk, ..., end chunk
//! <- {"jsonrpc":"2.0","id":1,"result":{"entries":12,"bytes":3456}}      (or an error)
//!
//! export (guest to host)
//! -> {"jsonrpc":"2.0","id":1,"method":"workspace.export","params":{"guest_path":"/workspace"}}
//! <- {"jsonrpc":"2.0","id":1,"result":{"format":"sandcrab-tar-v1","entries":12,"bytes":3456}}
//! <- chunk, chunk, ..., end chunk
//! <- {"jsonrpc":"2.0","id":1,"result":{"entries":12,"bytes":3456}}
//! ```
//!
//! A **chunk** is a `u32` big-endian length ([`CHUNK_HEADER_LEN`] bytes) and then that many
//! bytes of the archive, at most [`MAX_CHUNK_LEN`]. Length 0 ([`END_CHUNK`]) ends the archive:
//! a WebSocket transport has no half-close, so the end is in the stream. Chunk boundaries
//! mean nothing. With [`SyncCompression::Gzip`] the chunks carry the gzip stream of the
//! archive.
//!
//! The **final frame** is an ordinary frame holding a second response to the id of the opening
//! request: a result ([`WorkspaceImportDone`] / [`WorkspaceExportDone`]) or an error. The
//! connection carries nothing after it. A sender that fails mid-way closes the connection, so
//! a receiver treats a missing end chunk or a missing final frame as a failed sync. On an
//! import the guest may send its error final frame before the end chunk (a refused archive)
//! and then closes.
//!
//! Like `process.open`, both are connection-level verbs: not in [`crate::TOOL_NAMES`], not in
//! `hello.tools`, not part of [`crate::Call`]. A daemon that serves them lists
//! [`crate::features::WORKSPACE_SYNC`] in `hello.features`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;

use crate::{
    ProtocolError, RequestId, RpcRequest,
    tools::{from_params, to_json},
};

/// Connection-level verb that copies an archive from the host into a guest directory.
pub const METHOD_WORKSPACE_IMPORT: &str = "workspace.import";
/// Connection-level verb that copies a guest directory to the host as an archive.
pub const METHOD_WORKSPACE_EXPORT: &str = "workspace.export";

/// Bytes of a chunk header (`u32` big-endian length).
pub const CHUNK_HEADER_LEN: usize = 4;
/// Largest chunk payload: 256 KiB.
pub const MAX_CHUNK_LEN: usize = 256 * 1024;
/// The chunk header that ends an archive (length 0).
pub const END_CHUNK: [u8; CHUNK_HEADER_LEN] = [0; CHUNK_HEADER_LEN];

/// Default [`SyncLimits::max_bytes`]: 2 GiB.
pub const DEFAULT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Default [`SyncLimits::max_entries`].
pub const DEFAULT_MAX_ENTRIES: u64 = 200_000;
/// Default [`SyncLimits::max_file_bytes`]: 1 GiB.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Most patterns in [`WorkspaceExportParams::ignore`]. The one value for the wire and for
/// `sandcrab-archive`'s `IgnoreSet`.
pub const MAX_IGNORE_PATTERNS: usize = 256;
/// Longest pattern in [`WorkspaceExportParams::ignore`], in bytes.
pub const MAX_IGNORE_PATTERN_LEN: usize = 1024;

/// A chunk header that cannot be sent or accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ChunkError {
    /// A data chunk needs at least one byte; length 0 is [`END_CHUNK`].
    #[error("a data chunk must not be empty")]
    Empty,
    #[error("chunk of {len} bytes exceeds the {max} byte limit")]
    TooLarge { len: u64, max: usize },
}

/// Header of a data chunk of `len` bytes (`1..=MAX_CHUNK_LEN`). The end is [`END_CHUNK`].
pub fn encode_chunk_header(len: usize) -> Result<[u8; CHUNK_HEADER_LEN], ChunkError> {
    if len == 0 {
        return Err(ChunkError::Empty);
    }
    if len > MAX_CHUNK_LEN {
        return Err(ChunkError::TooLarge {
            len: len as u64,
            max: MAX_CHUNK_LEN,
        });
    }
    Ok((len as u32).to_be_bytes())
}

/// Length of the chunk payload that follows `header`, or `None` for the end of the archive.
pub fn parse_chunk_header(header: [u8; CHUNK_HEADER_LEN]) -> Result<Option<usize>, ChunkError> {
    let len = u32::from_be_bytes(header);
    if len as usize > MAX_CHUNK_LEN {
        return Err(ChunkError::TooLarge {
            len: u64::from(len),
            max: MAX_CHUNK_LEN,
        });
    }
    Ok((len != 0).then_some(len as usize))
}

/// Whether the imported tree stays writable in the guest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum SyncMode {
    /// Writable.
    #[default]
    #[serde(rename = "rw")]
    ReadWrite,
    /// To be sealed read-only after the import. The import itself only records the intent;
    /// sealing is a separate privileged step of the backend.
    #[serde(rename = "ro")]
    ReadOnly,
}

/// How the archive bytes in the chunks are encoded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncCompression {
    /// The tar stream as is.
    #[default]
    None,
    /// One gzip stream of the tar stream.
    Gzip,
}

/// Numeric owner given to everything an import creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncOwner {
    pub uid: u32,
    pub gid: u32,
}

/// Bounds on one sync, checked by the sender before the first byte and again by the receiver.
/// All count the uncompressed tree. Each is at least 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncLimits {
    /// Total bytes of file content. Default 2 GiB.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// Entries (directories, files and symlinks). Default 200 000.
    #[serde(default = "default_max_entries")]
    pub max_entries: u64,
    /// Bytes of one file. Default 1 GiB.
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
}

fn default_max_bytes() -> u64 {
    DEFAULT_MAX_BYTES
}
fn default_max_entries() -> u64 {
    DEFAULT_MAX_ENTRIES
}
fn default_max_file_bytes() -> u64 {
    DEFAULT_MAX_FILE_BYTES
}

impl Default for SyncLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

impl SyncLimits {
    fn validate(&self) -> Result<(), ProtocolError> {
        for (name, v) in [
            ("max_bytes", self.max_bytes),
            ("max_entries", self.max_entries),
            ("max_file_bytes", self.max_file_bytes),
        ] {
            if v == 0 {
                return Err(ProtocolError::InvalidParams(format!(
                    "`limits.{name}` must be at least 1"
                )));
            }
        }
        Ok(())
    }
}

/// An absolute path without NUL, `.` or `..` components, and not the root.
fn validate_guest_path(path: &str) -> Result<(), ProtocolError> {
    let bad = |m: &str| Err(ProtocolError::InvalidParams(m.to_owned()));
    if !path.starts_with('/') || path.contains('\0') {
        return bad("`guest_path` must be an absolute path");
    }
    let mut parts = path.split('/').filter(|c| !c.is_empty()).peekable();
    if parts.peek().is_none() {
        return bad("`guest_path` must not be the root");
    }
    if parts.any(|c| c == "." || c == "..") {
        return bad("`guest_path` must not contain `.` or `..`");
    }
    Ok(())
}

fn decode<T: DeserializeOwned>(req: &RpcRequest, method: &str) -> Result<T, ProtocolError> {
    if req.method != method {
        return Err(ProtocolError::MethodNotFound(req.method.clone()));
    }
    from_params(req.params.clone().unwrap_or(Value::Null))
}

fn from_result<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, ProtocolError> {
    serde_json::from_value(value)
        .map_err(|e| ProtocolError::Internal(format!("malformed `{what}`: {e}")))
}

/// First frame of an import connection. Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceImportParams {
    /// Directory the archive is unpacked into. Absolute, beneath a sync root of the daemon,
    /// and absent or an empty directory.
    pub guest_path: String,
    #[serde(default)]
    pub mode: SyncMode,
    /// Owner of everything created. Default: the daemon's own user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<SyncOwner>,
    #[serde(default)]
    pub compression: SyncCompression,
    #[serde(default)]
    pub limits: SyncLimits,
}

impl WorkspaceImportParams {
    /// Params with defaults for everything but the path.
    #[must_use]
    pub fn new(guest_path: impl Into<String>) -> Self {
        Self {
            guest_path: guest_path.into(),
            mode: SyncMode::default(),
            owner: None,
            compression: SyncCompression::default(),
            limits: SyncLimits::default(),
        }
    }

    /// Checks that need no knowledge of the sandbox (the sync roots are checked by `crabd`).
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_guest_path(&self.guest_path)?;
        self.limits.validate()
    }

    /// Wrap in a request envelope.
    #[must_use]
    pub fn to_request(&self, id: impl Into<RequestId>) -> RpcRequest {
        RpcRequest::new(id, METHOD_WORKSPACE_IMPORT, Some(to_json(self)))
    }

    /// Decode and validate from a `workspace.import` request. Any other method is
    /// [`ProtocolError::MethodNotFound`].
    pub fn from_request(req: &RpcRequest) -> Result<Self, ProtocolError> {
        let p: Self = decode(req, METHOD_WORKSPACE_IMPORT)?;
        p.validate()?;
        Ok(p)
    }
}

/// `workspace.import` ack: the guest is ready for chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceImportAck {
    /// Always [`crate::init::archive::FORMAT`].
    pub format: String,
}

/// Result of the final frame of an import: what the guest unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceImportDone {
    /// Entries created (directories, files and symlinks).
    pub entries: u64,
    /// Bytes of file content written (uncompressed).
    pub bytes: u64,
}

/// First frame of an export connection. Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceExportParams {
    /// Directory to pack. Absolute and beneath a sync root of the daemon.
    pub guest_path: String,
    /// Glob patterns matched against the path relative to `guest_path`; a trailing `/` means
    /// the directory and everything in it. Matches are left out.
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub compression: SyncCompression,
    #[serde(default)]
    pub limits: SyncLimits,
}

impl WorkspaceExportParams {
    /// Params with defaults for everything but the path.
    #[must_use]
    pub fn new(guest_path: impl Into<String>) -> Self {
        Self {
            guest_path: guest_path.into(),
            ignore: Vec::new(),
            compression: SyncCompression::default(),
            limits: SyncLimits::default(),
        }
    }

    /// Checks that need no knowledge of the sandbox. Pattern syntax is checked by `crabd`.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        validate_guest_path(&self.guest_path)?;
        if self.ignore.len() > MAX_IGNORE_PATTERNS {
            return Err(ProtocolError::InvalidParams(format!(
                "`ignore` must have at most {MAX_IGNORE_PATTERNS} patterns"
            )));
        }
        if self
            .ignore
            .iter()
            .any(|p| p.is_empty() || p.contains('\0') || p.len() > MAX_IGNORE_PATTERN_LEN)
        {
            return Err(ProtocolError::InvalidParams(format!(
                "`ignore` patterns must be 1 to {MAX_IGNORE_PATTERN_LEN} bytes without NUL"
            )));
        }
        self.limits.validate()
    }

    /// Wrap in a request envelope.
    #[must_use]
    pub fn to_request(&self, id: impl Into<RequestId>) -> RpcRequest {
        RpcRequest::new(id, METHOD_WORKSPACE_EXPORT, Some(to_json(self)))
    }

    /// Decode and validate from a `workspace.export` request. Any other method is
    /// [`ProtocolError::MethodNotFound`].
    pub fn from_request(req: &RpcRequest) -> Result<Self, ProtocolError> {
        let p: Self = decode(req, METHOD_WORKSPACE_EXPORT)?;
        p.validate()?;
        Ok(p)
    }
}

/// `workspace.export` ack, sent after the stat-only pre-check passed. Chunks follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceExportAck {
    /// Always [`crate::init::archive::FORMAT`].
    pub format: String,
    /// Entries the pre-check counted.
    pub entries: u64,
    /// Apparent size: bytes of file content the pre-check counted (uncompressed).
    pub bytes: u64,
}

/// Result of the final frame of an export: what the guest packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceExportDone {
    /// Entries packed.
    pub entries: u64,
    /// Bytes of file content packed (uncompressed).
    pub bytes: u64,
}

macro_rules! result_codec {
    ($($ty:ident => $what:literal;)+) => {$(
        impl $ty {
            #[must_use]
            pub fn to_value(&self) -> Value {
                to_json(self)
            }

            /// Decode a `result` value (unknown fields are accepted).
            pub fn from_value(value: Value) -> Result<Self, ProtocolError> {
                from_result(value, $what)
            }
        }
    )+};
}

result_codec! {
    WorkspaceImportAck => "workspace.import result";
    WorkspaceImportDone => "workspace.import final frame";
    WorkspaceExportAck => "workspace.export result";
    WorkspaceExportDone => "workspace.export final frame";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Call, RpcMessage, encode_frame, init::archive};
    use serde_json::json;

    fn full_import() -> WorkspaceImportParams {
        WorkspaceImportParams {
            guest_path: "/workspace/app".into(),
            mode: SyncMode::ReadOnly,
            owner: Some(SyncOwner {
                uid: 1000,
                gid: 1000,
            }),
            compression: SyncCompression::Gzip,
            limits: SyncLimits {
                max_bytes: 1 << 20,
                max_entries: 100,
                max_file_bytes: 1 << 10,
            },
        }
    }

    fn full_export() -> WorkspaceExportParams {
        WorkspaceExportParams {
            guest_path: "/workspace/app".into(),
            ignore: vec!["node_modules/".into(), "*.log".into()],
            compression: SyncCompression::Gzip,
            limits: SyncLimits::default(),
        }
    }

    fn request_of(frame: &[u8]) -> RpcRequest {
        let RpcMessage::Request(req) = RpcMessage::from_slice(&frame[4..]).unwrap() else {
            panic!("request")
        };
        req
    }

    #[test]
    fn params_round_trip_through_a_frame() {
        for p in [full_import(), WorkspaceImportParams::new("/w")] {
            let req = request_of(&encode_frame(&p.to_request(1)).unwrap());
            assert_eq!(req.method, "workspace.import");
            assert_eq!(WorkspaceImportParams::from_request(&req).unwrap(), p);
        }
        for p in [full_export(), WorkspaceExportParams::new("/w")] {
            let req = request_of(&encode_frame(&p.to_request(1)).unwrap());
            assert_eq!(req.method, "workspace.export");
            assert_eq!(WorkspaceExportParams::from_request(&req).unwrap(), p);
        }
    }

    #[test]
    fn defaults_and_wire_names() {
        let req = RpcRequest::new(
            1,
            METHOD_WORKSPACE_IMPORT,
            Some(json!({"guest_path": "/w"})),
        );
        let p = WorkspaceImportParams::from_request(&req).unwrap();
        assert_eq!(p, WorkspaceImportParams::new("/w"));
        assert_eq!(p.mode, SyncMode::ReadWrite);
        assert_eq!(p.compression, SyncCompression::None);
        assert_eq!(p.limits.max_bytes, 2 << 30);
        assert_eq!(p.limits.max_entries, 200_000);
        assert_eq!(p.limits.max_file_bytes, 1 << 30);

        // A partial `limits` object keeps the other defaults.
        let req = RpcRequest::new(
            1,
            METHOD_WORKSPACE_EXPORT,
            Some(json!({"guest_path": "/w", "limits": {"max_entries": 5}})),
        );
        let e = WorkspaceExportParams::from_request(&req).unwrap();
        assert_eq!(e.limits.max_entries, 5);
        assert_eq!(e.limits.max_bytes, DEFAULT_MAX_BYTES);
        assert!(e.ignore.is_empty());

        assert_eq!(
            to_json(&full_import()),
            json!({
                "guest_path": "/workspace/app",
                "mode": "ro",
                "owner": {"uid": 1000, "gid": 1000},
                "compression": "gzip",
                "limits": {"max_bytes": 1 << 20, "max_entries": 100, "max_file_bytes": 1 << 10},
            })
        );
        let v = to_json(&WorkspaceImportParams::new("/w"));
        assert_eq!(v["mode"], "rw");
        assert_eq!(v["compression"], "none");
        assert!(v.get("owner").is_none());
        assert_eq!(
            to_json(&full_export())["ignore"],
            json!(["node_modules/", "*.log"])
        );
    }

    #[test]
    fn bad_params_are_rejected() {
        let import = |v: Value| {
            WorkspaceImportParams::from_request(&RpcRequest::new(
                1,
                METHOD_WORKSPACE_IMPORT,
                Some(v),
            ))
        };
        let export = |v: Value| {
            WorkspaceExportParams::from_request(&RpcRequest::new(
                1,
                METHOD_WORKSPACE_EXPORT,
                Some(v),
            ))
        };
        for path in [
            "relative", "", "/", "//", "/a/../b", "/a/./b", "/a/..", "/a\u{0}b",
        ] {
            for r in [
                import(json!({"guest_path": path})).map(|_| ()),
                export(json!({"guest_path": path})).map(|_| ()),
            ] {
                assert!(
                    matches!(r, Err(ProtocolError::InvalidParams(_))),
                    "{path:?}"
                );
            }
        }
        for v in [
            json!(null),
            json!({}),
            json!({"guest_path": "/w", "extra": 1}),
            json!({"guest_path": "/w", "mode": "live"}),
            json!({"guest_path": "/w", "compression": "zstd"}),
            json!({"guest_path": "/w", "owner": "1000:1000"}),
            json!({"guest_path": "/w", "owner": {"uid": 1}}),
            json!({"guest_path": "/w", "owner": {"uid": 1, "gid": 1, "name": "x"}}),
            json!({"guest_path": "/w", "owner": {"uid": -1, "gid": 1}}),
            json!({"guest_path": "/w", "limits": {"max_bytes": 0}}),
            json!({"guest_path": "/w", "limits": {"max_entries": 0}}),
            json!({"guest_path": "/w", "limits": {"max_file_bytes": 0}}),
            json!({"guest_path": "/w", "limits": {"max_files": 1}}),
            json!({"guest_path": "/w", "ignore": ["x"]}),
        ] {
            assert!(
                matches!(import(v.clone()), Err(ProtocolError::InvalidParams(_))),
                "{v}"
            );
        }
        for v in [
            json!({"guest_path": "/w", "mode": "rw"}),
            json!({"guest_path": "/w", "owner": {"uid": 1, "gid": 1}}),
            json!({"guest_path": "/w", "ignore": [""]}),
            json!({"guest_path": "/w", "ignore": ["a\u{0}"]}),
            json!({"guest_path": "/w", "ignore": ["x".repeat(MAX_IGNORE_PATTERN_LEN + 1)]}),
            json!({"guest_path": "/w", "ignore": vec!["x"; MAX_IGNORE_PATTERNS + 1]}),
            json!({"guest_path": "/w", "limits": {"max_bytes": 0}}),
        ] {
            assert!(
                matches!(export(v.clone()), Err(ProtocolError::InvalidParams(_))),
                "{v}"
            );
        }
        // Trailing and doubled slashes are plain separators; the edges are accepted.
        import(json!({"guest_path": "/w/", "limits": {"max_bytes": 1}})).unwrap();
        export(json!({
            "guest_path": "/a//b",
            "ignore": vec!["x".repeat(MAX_IGNORE_PATTERN_LEN); 2],
        }))
        .unwrap();
    }

    #[test]
    fn verbs_are_not_tools_or_calls() {
        for (m, v) in [
            (METHOD_WORKSPACE_IMPORT, to_json(&full_import())),
            (METHOD_WORKSPACE_EXPORT, to_json(&full_export())),
        ] {
            assert!(!crate::TOOL_NAMES.contains(&m));
            assert!(matches!(
                Call::from_method_params(m, v),
                Err(ProtocolError::MethodNotFound(_))
            ));
        }
        // Each decoder refuses the other verb.
        assert!(matches!(
            WorkspaceImportParams::from_request(&full_export().to_request(1)),
            Err(ProtocolError::MethodNotFound(_))
        ));
        assert!(matches!(
            WorkspaceExportParams::from_request(&full_import().to_request(1)),
            Err(ProtocolError::MethodNotFound(_))
        ));
    }

    #[test]
    fn acks_and_final_frames_round_trip_and_accept_unknown_fields() {
        let ack = WorkspaceImportAck {
            format: archive::FORMAT.into(),
        };
        assert_eq!(ack.to_value(), json!({"format": "sandcrab-tar-v1"}));
        assert_eq!(WorkspaceImportAck::from_value(ack.to_value()).unwrap(), ack);

        let ack = WorkspaceExportAck {
            format: archive::FORMAT.into(),
            entries: 3,
            bytes: 10,
        };
        assert_eq!(
            ack.to_value(),
            json!({"format": "sandcrab-tar-v1", "entries": 3, "bytes": 10})
        );
        let mut v = ack.to_value();
        v["future"] = json!(1);
        assert_eq!(WorkspaceExportAck::from_value(v).unwrap(), ack);

        let done = WorkspaceImportDone {
            entries: 3,
            bytes: 10,
        };
        assert_eq!(done.to_value(), json!({"entries": 3, "bytes": 10}));
        let mut v = done.to_value();
        v["future"] = json!(1);
        assert_eq!(WorkspaceImportDone::from_value(v).unwrap(), done);

        let done = WorkspaceExportDone {
            entries: 3,
            bytes: 10,
        };
        assert_eq!(
            WorkspaceExportDone::from_value(done.to_value()).unwrap(),
            done
        );
        assert!(matches!(
            WorkspaceExportDone::from_value(json!({"entries": 3})),
            Err(ProtocolError::Internal(_))
        ));
    }

    #[test]
    fn chunk_headers() {
        assert_eq!(MAX_CHUNK_LEN, 262_144);
        assert_eq!(encode_chunk_header(1).unwrap(), [0, 0, 0, 1]);
        assert_eq!(encode_chunk_header(MAX_CHUNK_LEN).unwrap(), [0, 4, 0, 0]);
        assert_eq!(encode_chunk_header(0), Err(ChunkError::Empty));
        assert_eq!(
            encode_chunk_header(MAX_CHUNK_LEN + 1),
            Err(ChunkError::TooLarge {
                len: MAX_CHUNK_LEN as u64 + 1,
                max: MAX_CHUNK_LEN
            })
        );

        assert_eq!(parse_chunk_header(END_CHUNK), Ok(None));
        assert_eq!(parse_chunk_header([0, 0, 0, 1]), Ok(Some(1)));
        assert_eq!(parse_chunk_header([0, 4, 0, 0]), Ok(Some(MAX_CHUNK_LEN)));
        assert_eq!(
            parse_chunk_header([0, 4, 0, 1]),
            Err(ChunkError::TooLarge {
                len: MAX_CHUNK_LEN as u64 + 1,
                max: MAX_CHUNK_LEN
            })
        );
        assert!(parse_chunk_header([0xff; 4]).is_err());
    }
}
