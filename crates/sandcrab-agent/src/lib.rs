//! `sandcrab-agent`: a coding agent that drives Claude (Anthropic Messages API) whose tools are
//! exactly Sandcrab's sandbox tools.
//!
//! The engine (a library, no terminal code):
//!
//! - [`engine`]: one task per session owns the history and the sandbox; operations in,
//!   ordered events out; the tool-use loop (parallel tool calls) and its timing marks.
//! - [`llm`]: the model boundary ([`llm::LlmClient`], a stream of events per request), the
//!   streaming Anthropic client and a scripted fake.
//! - [`store`]: the session store, an append-only journal of the exact API messages per
//!   session, written by the engine and replayed to resume.
//! - [`media`], [`tools`], [`prompt`], [`cost`], [`instructions`]: what the engine is made
//!   of and fed with.
//!
//! The `sandcrab-agent` front end, one consumer of the engine's events:
//!
//! - [`session`]: workspace resolution, resume, sandbox spawn, REPL / one-shot.
//! - [`ui`]: terminal rendering of events. [`cli`]: arguments. [`interrupt`]: signals.
//!
//! The `sandcrab-agent acp` front end, another consumer:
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
pub mod prompt;
pub mod serve;
pub mod session;
pub mod settings;
pub mod skills;
pub mod store;
pub mod tools;
pub mod ui;
