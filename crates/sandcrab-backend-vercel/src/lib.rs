//! Cloud backend for Sandcrab on Vercel Sandbox (one provider microVM per sandbox).
//!
//! | Module | What |
//! | --- | --- |
//! | [`backend`] | [`VercelBackend`], the [`sandcrab_core::RuntimeBackend`]: the spawn sequence, the refusals, destroy (stop, then delete), TTL extension |
//! | [`ws`] | [`WsConnector`]: WebSocket to `crabd serve --ws` on the sandbox's port URL, TLS, keep-alive pings |
//! | [`reap`] | Sandbox names, the server instance id, orphan reaping by name prefix |
//! | [`config`] | The `[vercel]` table, the token (from a `0600` file or the environment), image references pinned by digest |
//! | [`api`] | The owned REST client on `reqwest`. The only file with provider paths |
//! | [`limits`] | Token buckets in front of create, and of stop and delete |
//! | [`error`] | Provider answers mapped by `error.code`, and onto [`sandcrab_core::SandboxError`] |
//! | [`testing`] | A fake provider on loopback HTTP, and a guest for it that runs a real `crabd` in-process behind a real WebSocket (feature `test-util`) |
//!
//! The backend is selected by name and is never a fallback for another one, nor is another
//! one a fallback for it. Mounts are delivered by core's workspace sync through `crabd`
//! ([`sandcrab_core::sync`]); the provider's exec API runs `crabd prepare` and `crabd seal`
//! and nothing else. Nothing here needs credentials or the network to build or to test.
//!
//! Secrets: the provider token ([`config::Token`]), a sandbox's port URL ([`api::PortUrl`])
//! and its `crabd` token have a redacted `Debug`, no `Display`, and are never logged or put
//! in an error. Design: `docs/design/cloud-backend-vercel.md`.

pub mod api;
pub mod backend;
pub mod config;
pub mod error;
pub mod limits;
pub mod reap;
pub mod ws;

#[cfg(any(test, feature = "test-util"))]
pub mod testing;

#[cfg(test)]
mod tests;

pub use api::VercelClient;
pub use backend::{CAPABILITIES, Plan, TIMEOUT_MARGIN, VercelBackend};
pub use config::{
    ClientConfig, CrabdDelivery, CrabdSource, ImageRef, TemplateImage, Token, VercelConfig,
};
pub use error::{ApiError, ErrorKind, VercelError};
pub use reap::{InstanceId, ReapReport, ReapedSandbox};
pub use ws::{WsConnector, WsTiming};

/// `SandboxError::Backend.backend` and the name in log lines.
pub const BACKEND_NAME: &str = "vercel";
