//! `crabagent`: a coding agent that drives Claude (Anthropic Messages API) whose tools are
//! exactly Sandcrab's sandbox tools.
//!
//! The engine (a library, no terminal code):
//!
//! - [`engine`]: one task per session owns the history and the sandbox; operations in,
//!   ordered events out; the tool-use loop (parallel tool calls) and its timing marks.
//! - [`llm`]: the model boundary ([`llm::LlmClient`], a stream of events per request), the
//!   streaming Anthropic client and a scripted fake.
//! - [`media`], [`tools`], [`prompt`], [`cost`], [`transcript`]: what the engine is made of.
//!
//! The `crabagent` front end, one consumer of the engine's events:
//!
//! - [`session`]: workspace resolution, sandbox spawn, REPL / one-shot.
//! - [`ui`]: terminal rendering of events. [`cli`]: arguments. [`interrupt`]: signals.

pub mod cli;
pub mod cost;
pub mod engine;
pub mod interrupt;
pub mod llm;
pub mod media;
pub mod prompt;
pub mod session;
pub mod tools;
pub mod transcript;
pub mod ui;
