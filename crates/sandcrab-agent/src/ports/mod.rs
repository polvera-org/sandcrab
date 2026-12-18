//! The agent's runtime ports: the boundaries a session is assembled from, so an adapter
//! (a test double, or a host that owns the resource) can replace the native one without
//! touching the engine's loop (see `docs/agent-ports.md`).
//!
//! - [`context`]: the [`ContextProvider`](context::ContextProvider) (the sizing, trigger
//!   policy, compaction and outgoing request view of a session), with the native provider.
//! - [`store`]: the [`SessionStore`](store::SessionStore) (persistence, recovery and
//!   replay of a session's journal and event stream), with a filesystem adapter over the
//!   existing [`crate::store`] and an in-memory one.
//! - [`skills`]: the [`SkillSource`](skills::SkillSource) (the index and resources of a
//!   session's skills over the authorized roots), with a filesystem adapter over the
//!   existing [`crate::skills`] discovery, a fake catalog source, and the optional
//!   [`SkillStager`](skills::SkillStager).
//! - [`engine`]: the [`AgentEngine`](engine::AgentEngine) (how one turn is orchestrated),
//!   with the [`TurnCx`](engine::TurnCx) it sees the session through and the
//!   [`EngineServices`](engine::EngineServices) a session is assembled with.

pub mod context;
pub mod engine;
pub mod skills;
pub mod store;
