//! The agent's runtime ports: the boundaries a session is assembled from, so an adapter
//! (a test double, or a host that owns the resource) can replace the native one without
//! touching the engine's loop (see `docs/agent-ports.md`).
//!
//! - [`store`]: the [`SessionStore`](store::SessionStore) (persistence, recovery and
//!   replay of a session's journal and event stream), with a filesystem adapter over the
//!   existing [`crate::store`] and an in-memory one.
//! - [`skills`]: the [`SkillSource`](skills::SkillSource) (the index and resources of a
//!   session's skills over the authorized roots), with a filesystem adapter over the
//!   existing [`crate::skills`] discovery, a fake catalog source, and the optional
//!   [`SkillStager`](skills::SkillStager).

pub mod skills;
pub mod store;
