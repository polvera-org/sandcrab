//! Embed a modular coding agent with [AgentBuilder], or use the `crab` front ends.
//! [SessionOptions] carries the application's scope and grants; [builder] explains
//! session ownership. For an offline example (scripted model, one caller tool, resume,
//! no sandbox or network), run `cargo run -p sandcrab-agent --example review_session`
//! (source: `examples/review_session.rs`).
//!
//! The engine (a library, no terminal code):
//!
//! - [`engine`]: one task per session owns the history and the sandbox; operations in,
//!   ordered events out; the tool-use loop (parallel tool calls) and its timing marks.
//! - [`llm`]: the model boundary ([`llm::LlmClient`], a stream of events per request), the
//!   provider implementations and a scripted fake.
//! - [`store`]: the session store, an append-only journal of the exact API messages per
//!   session, written by the engine and replayed to resume.
//! - [`media`], [`tools`], [`prompt`], [`cost`], [`instructions`]: what the engine is made
//!   of and fed with.
//!
//! The `crab` front end, one consumer of the engine's events:
//!
//! - [`session`]: workspace resolution, resume, sandbox spawn, REPL / one-shot.
//! - [`ui`]: terminal rendering of events. [`cli`]: arguments. [`interrupt`]: signals.
//!
//! The `crab acp` front end, another consumer:
//!
//! - [`acp`]: an Agent Client Protocol agent on stdio (sessions, modes, permissions).
//! - [`mcp`]: the client for the MCP servers a session brings (streamable HTTP).

pub mod acp;
pub mod catalog;
pub mod cli;
pub mod cost;
pub mod engine;
pub mod entry;
pub mod host_mode;
pub mod instructions;
pub mod interrupt;
pub mod llm;
pub mod login;
pub mod mcp;
pub mod media;
pub mod names;
pub mod ports;
pub mod prompt;
pub mod serve;
pub mod session;
pub mod settings;
pub mod skills;
pub mod store;
pub mod tools;
pub mod ui;

pub mod builder;
pub use builder::{Agent, AgentBuilder, BuildError, OpenError, SessionOptions};
