//! OpenAI Responses request and event translation for the agent engine.
//! Caller functions named `tool_search` or `tool_call` receive HTTP 400 naming the reserved tool.

pub mod http;
mod replay;
pub mod runtime;
pub mod translate;
pub mod wire;
