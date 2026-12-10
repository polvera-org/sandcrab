//! A response receipt locates its engine events and preserves the request used to translate them.
use super::runtime::{Reply, ReplyData};
use super::translate::ResponseTranslator;
use super::wire::{ApiError, CreateResponseRequest, ErrorType};
use crate::store;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    pub session: String,
    pub model: String,
    pub created: u64,
    pub after: u64,
    pub request: serde_json::Value,
}

fn path(dir: &Path, id: &str) -> Option<PathBuf> {
    let (session, nonce) = id.strip_prefix("resp_")?.rsplit_once('.')?;
    (store::valid_session_id(session)
        && nonce.len() == 32
        && nonce.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| dir.join(format!("{session}.responses")).join(nonce))
}

pub(super) fn save(dir: &Path, id: &str, receipt: &Receipt) -> std::io::Result<()> {
    let path = path(dir, id).expect("generated response id");
    store::create_private_dir(path.parent().unwrap())?;
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(receipt)?)?;
    fs::rename(tmp, path)
}

pub(super) fn finish(dir: &Path, id: &str, seq: u64) -> std::io::Result<()> {
    let path = path(dir, id)
        .expect("generated response id")
        .with_extension("end");
    fs::write(&path, seq.to_le_bytes())
}

pub(super) fn load(dir: &Path, id: &str) -> Result<Arc<Reply>, ApiError> {
    let missing = || ApiError::new(ErrorType::NotFoundError, "response not found", None, None);
    let path = path(dir, id).ok_or_else(missing)?;
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            missing()
        } else {
            super::runtime::internal(e)
        }
    })?;
    let receipt: Receipt = serde_json::from_slice(&bytes).map_err(super::runtime::internal)?;
    let request: CreateResponseRequest =
        serde_json::from_value(receipt.request).map_err(super::runtime::internal)?;
    let end = fs::read(path.with_extension("end")).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ApiError::new(
            ErrorType::ConflictError,
            "response was interrupted",
            None,
            None,
        ),
        _ => super::runtime::internal(e),
    })?;
    let end = u64::from_le_bytes(
        end.try_into()
            .map_err(|_| super::runtime::internal("invalid response end sequence"))?,
    );
    let (events, _) = store::read_events_between(
        &store::events_path(dir, &receipt.session),
        Default::default(),
        receipt.after,
        end.saturating_add(1),
        usize::MAX,
    )
    .map_err(super::runtime::stored)?;
    let mut translator = ResponseTranslator::new(id, &receipt.model, receipt.created, &request);
    for event in events {
        translator.push(&event);
        if translator.is_terminal() {
            break;
        }
    }
    if !translator.is_terminal() {
        return Err(ApiError::new(
            ErrorType::ConflictError,
            "response was interrupted",
            None,
            None,
        ));
    }
    let frames = translator.take_events();
    Ok(Arc::new(Reply {
        session: receipt.session,
        data: Mutex::new(ReplyData { translator, frames }),
        changed: watch::channel(0).0,
    }))
}
