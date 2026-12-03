//! Cloud backend for Sandcrab on Vercel Sandbox (one provider microVM per sandbox).
//!
//! This is the first half of the crate: everything that talks to the provider's control
//! plane, and nothing that talks to `crabd`.
//!
//! | Module | What |
//! | --- | --- |
//! | [`config`] | The `[vercel]` table, the token (from a `0600` file or the environment), image references pinned by digest |
//! | [`api`] | The owned REST client on `reqwest`. The only file with provider paths |
//! | [`limits`] | Token buckets in front of create, and of stop and delete |
//! | [`error`] | Provider answers mapped by `error.code`, and onto [`sandcrab_core::SandboxError`] |
//! | [`testing`] | A fake provider on loopback HTTP (feature `test-util`) |
//!
//! The `RuntimeBackend`, the WebSocket connector and orphan reaping come with the second
//! half. Nothing here needs credentials or the network to build or to test.
//!
//! Secrets: the token ([`config::Token`]) and a sandbox's port URL ([`api::PortUrl`]) have a
//! redacted `Debug`, no `Display`, and are never logged. Design:
//! `docs/design/cloud-backend-vercel.md`.

pub mod api;
pub mod config;
pub mod error;
pub mod limits;

#[cfg(any(test, feature = "test-util"))]
pub mod testing;

#[cfg(test)]
mod tests;

pub use api::VercelClient;
pub use config::{ClientConfig, CrabdDelivery, CrabdSource, ImageRef, Token, VercelConfig};
pub use error::{ApiError, ErrorKind, VercelError};

/// `SandboxError::Backend.backend` and the name in log lines.
pub const BACKEND_NAME: &str = "vercel";
