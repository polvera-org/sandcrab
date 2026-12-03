//! The config file of `crabd prepare`: the privileged lifecycle step of a sandbox whose
//! provider starts no program on its own (a cloud microVM without an init of ours).
//!
//! The backend writes a [`PrepareConfig`] as JSON into the sandbox and runs
//! `crabd prepare --config <path>` once, as root. `crabd` then creates the sync roots, owned by
//! the sandbox user, and starts `crabd serve --ws` as that user. It mirrors what `crabd init`
//! does on our own microVMs ([`crate::init`]): one privileged step, then an unprivileged
//! daemon. This is a file format, not a frame on a connection.

use std::{collections::BTreeMap, path::PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::init::InitUser;

/// Where `crabd prepare` sends the log of `crabd serve` when the config names no file.
pub const DEFAULT_PREPARE_LOG_FILE: &str = "/tmp/crabd-serve.log";

/// What `crabd prepare` sets up and starts. Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepareConfig {
    /// User `crabd serve` and every tool process run as. Absent: the user that called `sudo`
    /// (`SUDO_UID` / `SUDO_GID`), else the user `crabd prepare` runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<InitUser>,
    /// `crabd serve --ws <listen>`: an IP address and a port, e.g. `0.0.0.0:7070`.
    pub listen: String,
    /// `--auth-token-file`. Given to the sandbox user with mode `0600`; `crabd serve` deletes
    /// it after reading.
    pub auth_token_file: PathBuf,
    /// `--default-cwd`. Created, owned by the sandbox user, when it does not exist.
    pub default_cwd: PathBuf,
    /// `--sync-root`, one per synced mount: absolute, not `/`. Each is created owned by the
    /// sandbox user; one that exists must be an empty directory.
    #[serde(default)]
    pub sync_roots: Vec<PathBuf>,
    /// Environment of `crabd serve` and so of every tool process, on top of `PATH`, `HOME`,
    /// `USER` and `LOGNAME`. Nothing of the caller's environment is kept.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where the log of `crabd serve` goes. Default [`DEFAULT_PREPARE_LOG_FILE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<PathBuf>,
}

/// The one line `crabd prepare` prints on stdout when `crabd serve` is listening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrepareResult {
    pub serve_pid: u32,
    /// The user `crabd serve` runs as.
    pub uid: u32,
    pub gid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_wire_shape_and_defaults() {
        let c: PrepareConfig = serde_json::from_value(json!({
            "listen": "0.0.0.0:7070",
            "auth_token_file": "/run/sandcrab/auth-token",
            "default_cwd": "/workspace",
        }))
        .unwrap();
        assert!(c.user.is_none() && c.sync_roots.is_empty() && c.env.is_empty());
        assert!(c.log_file.is_none());
        let full = PrepareConfig {
            user: Some(InitUser {
                uid: 1000,
                gid: 1000,
                home: Some("/home/dev".into()),
                name: Some("dev".into()),
            }),
            sync_roots: vec!["/workspace".into()],
            env: [("LANG".to_owned(), "C.UTF-8".to_owned())].into(),
            log_file: Some("/var/log/crabd.log".into()),
            ..c
        };
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["sync_roots"], json!(["/workspace"]));
        assert_eq!(v["user"]["uid"], 1000);
        assert_eq!(serde_json::from_value::<PrepareConfig>(v).unwrap(), full);
        assert!(
            serde_json::from_value::<PrepareConfig>(json!({
                "listen": "0.0.0.0:7070", "auth_token_file": "/t", "default_cwd": "/w", "x": 1
            }))
            .is_err()
        );
    }
}
