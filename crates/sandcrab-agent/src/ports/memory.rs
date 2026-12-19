//! The memory provider port: optional cross-session memory, scoped to the authorized
//! principal.
//!
//! This is the memory extension of `docs/agent-ports.md` (§5). It is disabled by default:
//! a session without a memory binding adds no prompt text, tool schemas or network calls.
//! A memory answers questions such as "which test runner does this user prefer?"; it can
//! be inferred, stale or contradicted, so a hit is a lead, not a fact, and the current
//! user can correct it.
//!
//! Reads are the required half: [`MemoryProvider::recall`] returns bounded hits for one
//! query in one [`MemoryScope`]. Keeping ([`MemoryProvider::retain`]) and deleting
//! ([`MemoryProvider::forget`]) memories are optional capabilities whose default
//! implementations report [`MemoryError::Unsupported`]: a read-only integration
//! implements `recall` alone.
//!
//! [`MemoryScope`] is bound in trusted host code (a front end or the server), never from
//! model output: it carries the authorized principal, tenant, collections and operations,
//! and every operation is reauthorized against it, cached reads included.
//!
//! Nothing here exports a session automatically. Retention takes one *eligible* committed
//! event ([`EligibleEvent`]: its stable identity, a timestamp and its already-redacted
//! payload) and an idempotency key, never the journal, the observations or the rolling
//! summary. A replayed or resumed session offers the same events with the same identity,
//! so a provider deduplicates them instead of writing twice; a write whose outcome is
//! unknown is reported as [`MemoryError::Uncertain`], never retried blindly. Resetting a
//! session has no external deletion semantics: it never calls `forget`.

use std::sync::Arc;

use async_trait::async_trait;

use super::{MAX_META_CHARS, QueryBudget, cut};
use crate::engine::Event;
use crate::engine::exec::CancelToken;

/// The most characters one recalled memory carries, whatever the budget.
pub const MAX_HIT_CHARS: usize = 4_000;

/// The most characters one retained event carries, whatever the caller built it with.
pub const MAX_EVENT_CHARS: usize = 8_000;

/// An opaque memory id, the provider's: the agent passes it back (to forget) and never
/// parses it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryId(String);

impl MemoryId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MemoryId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The stable identity of one committed event: its session and its `seq`.
///
/// The same committed event has the same identity when a session is replayed or resumed,
/// so retention can deduplicate it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(String);

impl EventId {
    /// The identity of event `seq` of `session`.
    #[must_use]
    pub fn new(session: &str, seq: u64) -> Self {
        Self(format!("{session}:{seq}"))
    }

    /// The identity of a committed event (the same in replay and resume).
    #[must_use]
    pub fn of(event: &Event) -> Self {
        Self::new(&event.session, event.seq)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The write operations a host may authorize for a memory binding. Reads are authorized
/// by holding a scope at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryAccess {
    /// Keep eligible committed events ([`MemoryProvider::retain`]).
    pub retain: bool,
    /// Delete memories by id ([`MemoryProvider::forget`]).
    pub forget: bool,
}

impl MemoryAccess {
    /// Recall only (the default): a read-only integration.
    pub const READ_ONLY: Self = Self {
        retain: false,
        forget: false,
    };
    /// Keep and delete too.
    pub const READ_WRITE: Self = Self {
        retain: true,
        forget: true,
    };

    #[must_use]
    pub fn retains(self) -> bool {
        self.retain
    }

    #[must_use]
    pub fn forgets(self) -> bool {
        self.forget
    }
}

/// The principal and collections one memory operation is for, and what it may do.
///
/// Bound in trusted host code from the authenticated session: a model supplies a query,
/// never a scope. Every operation is reauthorized against it, cached reads included, and
/// a denial is never retried with a wider scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryScope {
    /// The authorized principal (the user whose memory this is).
    pub principal: String,
    /// The tenant the principal belongs to, when the host has one: memory never crosses
    /// it.
    pub tenant: Option<String>,
    /// The collections the host authorized, in precedence order.
    pub collections: Vec<String>,
    /// The operations the host authorized (writes are not implied by reads).
    pub access: MemoryAccess,
}

impl MemoryScope {
    /// A read-only scope of one principal.
    #[must_use]
    pub fn new(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            tenant: None,
            collections: Vec::new(),
            access: MemoryAccess::READ_ONLY,
        }
    }

    #[must_use]
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    #[must_use]
    pub fn with_collections(mut self, collections: Vec<String>) -> Self {
        self.collections = collections;
        self
    }

    /// Authorize writes too (the host decides; the model never does).
    #[must_use]
    pub fn with_access(mut self, access: MemoryAccess) -> Self {
        self.access = access;
        self
    }
}

/// One memory a recall returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHit {
    id: MemoryId,
    text: String,
    provenance: Option<String>,
    timestamp: Option<String>,
}

impl MemoryHit {
    /// A hit whose text is cut to `budget` (and to [`MAX_HIT_CHARS`]).
    #[must_use]
    pub fn new(id: MemoryId, text: &str, budget: QueryBudget) -> Self {
        Self {
            id,
            text: cut(text, budget.max_chars.min(MAX_HIT_CHARS)),
            provenance: None,
            timestamp: None,
        }
    }

    /// Say where it came from, bounded: a source or model name for display, never a
    /// credential or a path the model should not see.
    #[must_use]
    pub fn with_provenance(mut self, provenance: &str) -> Self {
        self.provenance = Some(cut(provenance, MAX_META_CHARS));
        self
    }

    /// Say when it was learned (RFC 3339), bounded.
    #[must_use]
    pub fn with_timestamp(mut self, timestamp: &str) -> Self {
        self.timestamp = Some(cut(timestamp, MAX_META_CHARS));
        self
    }

    /// The provider's id, opaque: pass it back to forget.
    #[must_use]
    pub fn id(&self) -> &MemoryId {
        &self.id
    }

    /// The remembered text, bounded. A lead, not a fact.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where it came from, when the provider says.
    #[must_use]
    pub fn provenance(&self) -> Option<&str> {
        self.provenance.as_deref()
    }

    /// When it was learned, when the provider says.
    #[must_use]
    pub fn timestamp(&self) -> Option<&str> {
        self.timestamp.as_deref()
    }
}

/// One committed event the host judged eligible for retention: its stable identity, when
/// it was committed, and its already-redacted payload.
///
/// Building it is the host's job, after the turn committed and under its retention policy.
/// It carries one event's redacted text, never the journal, the observations or the
/// rolling summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EligibleEvent {
    id: EventId,
    at: String,
    text: String,
}

impl EligibleEvent {
    /// An eligible event whose redacted payload is bounded to [`MAX_EVENT_CHARS`].
    ///
    /// `redacted` must already have secrets removed: this type bounds it, it does not
    /// redact it.
    #[must_use]
    pub fn new(id: EventId, at: &str, redacted: &str) -> Self {
        Self {
            id,
            at: cut(at, MAX_META_CHARS),
            text: cut(redacted, MAX_EVENT_CHARS),
        }
    }

    /// The stable identity of the committed event.
    #[must_use]
    pub fn id(&self) -> &EventId {
        &self.id
    }

    /// When it was committed (RFC 3339).
    #[must_use]
    pub fn at(&self) -> &str {
        &self.at
    }

    /// The redacted payload, bounded.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Identifies one retention write across retries and replays.
///
/// The caller derives it from what is retained (the committed event's identity, and the
/// retention policy if the same event can be written under different policies), so a
/// replay or resume offers the same key and the provider answers "already stored"
/// instead of writing twice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key of retaining `event` as it is: its stable identity.
    #[must_use]
    pub fn for_event(event: &EligibleEvent) -> Self {
        Self(event.id.as_str().to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What one authorized retention write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetainReceipt {
    /// Written now.
    Stored { id: Option<MemoryId> },
    /// The idempotency key was already stored (a retry, a replay, a resume): nothing was
    /// written again.
    Duplicate { id: Option<MemoryId> },
}

impl RetainReceipt {
    /// The provider's id for the memory, when it has one.
    #[must_use]
    pub fn id(&self) -> Option<&MemoryId> {
        match self {
            Self::Stored { id } | Self::Duplicate { id } => id.as_ref(),
        }
    }

    /// This call wrote it (a duplicate wrote nothing).
    #[must_use]
    pub fn was_written(&self) -> bool {
        matches!(self, Self::Stored { .. })
    }
}

/// What one authorized deletion did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgetReceipt {
    /// The memory is gone.
    Deleted,
    /// There was no such memory (already deleted, or never in this scope).
    NotFound,
}

/// Why a memory operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryError {
    /// The integration does not offer the operation.
    #[error("memory: the operation is not offered")]
    Unsupported,
    /// The scope does not authorize this principal, collection or operation.
    #[error("memory: the scope does not authorize this principal, collection or operation")]
    Denied,
    /// The provider could not be reached or failed: nothing changed.
    #[error("memory: {detail}")]
    Unavailable { detail: String },
    /// A write may have happened, but its outcome is unknown: check before retrying.
    #[error("memory: the write may or may not have happened ({detail}); check before retrying")]
    Uncertain { detail: String },
    /// A deletion failed: the memory may still exist.
    #[error("memory: the deletion failed ({detail}); the memory may still exist")]
    DeleteFailed { detail: String },
    /// The call was cancelled.
    #[error("memory: the call was cancelled")]
    Cancelled,
}

/// Cross-session memory, scoped to one authorized principal.
///
/// Shared (`Send + Sync`): one provider serves concurrent sessions, each with its own
/// scope. Every method is async (a provider is often a network service) and takes the
/// turn's [`CancelToken`]: a cancelled call stops waiting and returns what it has, or
/// [`MemoryError::Cancelled`].
#[async_trait]
pub trait MemoryProvider: Send + Sync {
    /// The memories relevant to `query` within `scope` and `budget`, best first. Ranking
    /// and conflict resolution are the provider's; the agent treats each hit as a lead.
    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        budget: QueryBudget,
        cancel: CancelToken,
    ) -> Result<Vec<MemoryHit>, MemoryError>;

    /// Optional, separately authorized: keep one eligible committed event.
    ///
    /// `key` makes it idempotent: the same key writes once, so a replayed or resumed
    /// session does not repeat writes. An integration that cannot tell whether a write
    /// happened reports [`MemoryError::Uncertain`] rather than retrying blindly.
    ///
    /// The default offers nothing: a read-only integration implements `recall` alone.
    async fn retain(
        &self,
        scope: &MemoryScope,
        event: &EligibleEvent,
        key: &IdempotencyKey,
        cancel: CancelToken,
    ) -> Result<RetainReceipt, MemoryError> {
        let _ = (scope, event, key, cancel);
        Err(MemoryError::Unsupported)
    }

    /// Optional, separately authorized: delete one memory by the id a hit carried.
    ///
    /// Resetting a session never calls it: a reset has no external deletion semantics.
    /// The default offers nothing.
    async fn forget(
        &self,
        scope: &MemoryScope,
        id: &MemoryId,
        cancel: CancelToken,
    ) -> Result<ForgetReceipt, MemoryError> {
        let _ = (scope, id, cancel);
        Err(MemoryError::Unsupported)
    }
}

/// How a session's memory is provided ([`super::ExtensionBinding`]).
pub type MemoryBinding = super::ExtensionBinding<Arc<dyn MemoryProvider>>;

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted memory integration for tests: no I/O.

    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// One memory a [`FakeMemory`] holds.
    #[derive(Debug, Clone)]
    struct Entry {
        id: MemoryId,
        text: String,
    }

    /// What one recall was given. The scope is kept whole: binding is the host's.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RecallCall {
        pub(crate) scope: MemoryScope,
        pub(crate) query: String,
        pub(crate) budget: QueryBudget,
    }

    /// A scripted [`MemoryProvider`]: it holds the memories of one principal, denies any
    /// other scope, deduplicates writes by key, and can fail, answer ambiguously or refuse
    /// a deletion.
    pub(crate) struct FakeMemory {
        principal: String,
        tenant: Option<String>,
        entries: Mutex<Vec<Entry>>,
        /// The id each idempotency key wrote.
        keys: Mutex<BTreeMap<IdempotencyKey, MemoryId>>,
        /// Every eligible event it was handed, replays included.
        received: Mutex<Vec<EligibleEvent>>,
        recalls: Mutex<Vec<RecallCall>>,
        /// The next call fails with this detail, once.
        fail: Mutex<Option<String>>,
        /// The next write stores, then reports uncertainty.
        ambiguous: Mutex<bool>,
        /// The next deletion fails with this detail, once.
        forget_fails: Mutex<Option<String>>,
    }

    impl FakeMemory {
        pub(crate) fn new(principal: &str) -> Self {
            Self {
                principal: principal.to_owned(),
                tenant: None,
                entries: Mutex::new(Vec::new()),
                keys: Mutex::new(BTreeMap::new()),
                received: Mutex::new(Vec::new()),
                recalls: Mutex::new(Vec::new()),
                fail: Mutex::new(None),
                ambiguous: Mutex::new(false),
                forget_fails: Mutex::new(None),
            }
        }

        #[must_use]
        pub(crate) fn with_tenant(mut self, tenant: &str) -> Self {
            self.tenant = Some(tenant.to_owned());
            self
        }

        /// Hold one more memory from the start.
        #[must_use]
        pub(crate) fn with_memory(self, id: &str, text: &str) -> Self {
            self.entries.lock().expect("lock").push(Entry {
                id: MemoryId::new(id),
                text: text.to_owned(),
            });
            self
        }

        /// The next call fails as a dropped connection would.
        pub(crate) fn fail_next(&self, detail: &str) {
            *self.fail.lock().expect("lock") = Some(detail.to_owned());
        }

        /// The next write stores, then loses its answer.
        pub(crate) fn ambiguous_next_write(&self) {
            *self.ambiguous.lock().expect("lock") = true;
        }

        /// The next deletion fails.
        pub(crate) fn fail_forget(&self, detail: &str) {
            *self.forget_fails.lock().expect("lock") = Some(detail.to_owned());
        }

        pub(crate) fn recalls(&self) -> Vec<RecallCall> {
            self.recalls.lock().expect("lock").clone()
        }

        /// How many memories writes stored.
        pub(crate) fn writes(&self) -> usize {
            self.keys.lock().expect("lock").len()
        }

        /// Every eligible event handed to retain, in order.
        pub(crate) fn received(&self) -> Vec<EligibleEvent> {
            self.received.lock().expect("lock").clone()
        }

        fn owns(&self, scope: &MemoryScope) -> bool {
            scope.principal == self.principal && scope.tenant == self.tenant
        }

        fn take_failure(&self) -> Option<MemoryError> {
            self.fail
                .lock()
                .expect("lock")
                .take()
                .map(|detail| MemoryError::Unavailable { detail })
        }
    }

    #[async_trait]
    impl MemoryProvider for FakeMemory {
        async fn recall(
            &self,
            scope: &MemoryScope,
            query: &str,
            budget: QueryBudget,
            cancel: CancelToken,
        ) -> Result<Vec<MemoryHit>, MemoryError> {
            if cancel.is_cancelled() {
                return Err(MemoryError::Cancelled);
            }
            if let Some(e) = self.take_failure() {
                return Err(e);
            }
            if !self.owns(scope) {
                return Err(MemoryError::Denied);
            }
            self.recalls.lock().expect("lock").push(RecallCall {
                scope: scope.clone(),
                query: query.to_owned(),
                budget,
            });
            let entries = self.entries.lock().expect("lock");
            let mut out = Vec::new();
            let mut left = budget.max_chars;
            for entry in entries.iter().filter(|e| e.text.contains(query)) {
                if out.len() >= budget.max_items || left == 0 {
                    break;
                }
                let hit = MemoryHit::new(entry.id.clone(), &entry.text, QueryBudget::new(1, left));
                left -= hit.text().chars().count();
                out.push(hit);
            }
            Ok(out)
        }

        async fn retain(
            &self,
            scope: &MemoryScope,
            event: &EligibleEvent,
            key: &IdempotencyKey,
            cancel: CancelToken,
        ) -> Result<RetainReceipt, MemoryError> {
            if cancel.is_cancelled() {
                return Err(MemoryError::Cancelled);
            }
            if !scope.access.retains() || !self.owns(scope) {
                return Err(MemoryError::Denied);
            }
            self.received.lock().expect("lock").push(event.clone());
            if let Some(id) = self.keys.lock().expect("lock").get(key) {
                return Ok(RetainReceipt::Duplicate {
                    id: Some(id.clone()),
                });
            }
            let id = MemoryId::new(format!("fake-memory-{}", self.writes() + 1));
            self.keys
                .lock()
                .expect("lock")
                .insert(key.clone(), id.clone());
            self.entries.lock().expect("lock").push(Entry {
                id: id.clone(),
                text: event.text().to_owned(),
            });
            if std::mem::take(&mut *self.ambiguous.lock().expect("lock")) {
                return Err(MemoryError::Uncertain {
                    detail: "the answer to the write was lost".to_owned(),
                });
            }
            Ok(RetainReceipt::Stored { id: Some(id) })
        }

        async fn forget(
            &self,
            scope: &MemoryScope,
            id: &MemoryId,
            cancel: CancelToken,
        ) -> Result<ForgetReceipt, MemoryError> {
            if cancel.is_cancelled() {
                return Err(MemoryError::Cancelled);
            }
            if !scope.access.forgets() || !self.owns(scope) {
                return Err(MemoryError::Denied);
            }
            if let Some(detail) = self.forget_fails.lock().expect("lock").take() {
                return Err(MemoryError::DeleteFailed { detail });
            }
            let mut entries = self.entries.lock().expect("lock");
            let before = entries.len();
            entries.retain(|e| &e.id != id);
            Ok(if entries.len() == before {
                ForgetReceipt::NotFound
            } else {
                ForgetReceipt::Deleted
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeMemory;
    use super::*;
    use crate::engine::exec::CancelSource;

    fn event(seq: u64, text: &str) -> EligibleEvent {
        EligibleEvent::new(
            EventId::new("session-1", seq),
            "2026-12-18T12:00:00.000Z",
            text,
        )
    }

    fn writable(principal: &str) -> MemoryScope {
        MemoryScope::new(principal).with_access(MemoryAccess::READ_WRITE)
    }

    #[tokio::test]
    async fn a_read_only_scope_recalls_but_never_writes() {
        let fake = FakeMemory::new("alice").with_memory("m1", "the user prefers cargo test");
        let scope = MemoryScope::new("alice");
        let hits = fake
            .recall(
                &scope,
                "cargo",
                QueryBudget::default(),
                CancelToken::never(),
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text(), "the user prefers cargo test");

        let e = event(3, "the user prefers cargo test");
        let key = IdempotencyKey::for_event(&e);
        assert_eq!(
            fake.retain(&scope, &e, &key, CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Denied
        );
        assert_eq!(fake.writes(), 0);
        assert_eq!(
            fake.forget(&scope, hits[0].id(), CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Denied
        );
    }

    #[tokio::test]
    async fn another_principal_or_tenant_sees_nothing() {
        let fake = FakeMemory::new("alice")
            .with_tenant("acme")
            .with_memory("m1", "alice's secret");
        for scope in [
            MemoryScope::new("bob"),
            MemoryScope::new("alice"), // wrong tenant
        ] {
            assert_eq!(
                fake.recall(&scope, "", QueryBudget::default(), CancelToken::never())
                    .await
                    .unwrap_err(),
                MemoryError::Denied
            );
        }
        // A denial runs no query at all: nothing was read, nothing recorded.
        assert!(fake.recalls().is_empty());
        let own = MemoryScope::new("alice").with_tenant("acme");
        assert_eq!(
            fake.recall(&own, "", QueryBudget::default(), CancelToken::never())
                .await
                .unwrap()[0]
                .text(),
            "alice's secret"
        );
    }

    #[tokio::test]
    async fn a_replayed_receipt_writes_once() {
        let fake = FakeMemory::new("alice");
        let scope = writable("alice");
        let e = event(4, "the user prefers cargo test");
        let key = IdempotencyKey::for_event(&e);
        let first = fake
            .retain(&scope, &e, &key, CancelToken::never())
            .await
            .unwrap();
        assert!(first.was_written());
        // The same committed event offered again (replay, resume, a retried receipt):
        // the same key, no second write.
        let again = fake
            .retain(&scope, &e, &key, CancelToken::never())
            .await
            .unwrap();
        assert!(matches!(again, RetainReceipt::Duplicate { .. }));
        assert!(!again.was_written());
        assert_eq!(again.id(), first.id());
        assert_eq!(fake.writes(), 1);
        assert_eq!(fake.received().len(), 2, "both attempts were offered");
    }

    #[tokio::test]
    async fn an_ambiguous_write_is_reported_not_retried_blindly() {
        let fake = FakeMemory::new("alice");
        let scope = writable("alice");
        let e = event(5, "the user runs tests before committing");
        let key = IdempotencyKey::for_event(&e);
        fake.ambiguous_next_write();
        assert!(matches!(
            fake.retain(&scope, &e, &key, CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Uncertain { .. }
        ));
        assert_eq!(fake.writes(), 1, "it did happen");
        // The same key finds it instead of writing again.
        assert!(matches!(
            fake.retain(&scope, &e, &key, CancelToken::never())
                .await
                .unwrap(),
            RetainReceipt::Duplicate { .. }
        ));
        assert_eq!(fake.writes(), 1);
    }

    #[tokio::test]
    async fn a_dropped_connection_is_reported_and_the_next_call_works() {
        let fake = FakeMemory::new("alice").with_memory("m1", "x");
        fake.fail_next("the connection was reset");
        assert_eq!(
            fake.recall(
                &MemoryScope::new("alice"),
                "",
                QueryBudget::default(),
                CancelToken::never()
            )
            .await
            .unwrap_err(),
            MemoryError::Unavailable {
                detail: "the connection was reset".to_owned()
            }
        );
        assert_eq!(
            fake.recall(
                &MemoryScope::new("alice"),
                "",
                QueryBudget::default(),
                CancelToken::never()
            )
            .await
            .unwrap()
            .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_cancelled_call_stops_without_asking() {
        let fake = FakeMemory::new("alice").with_memory("m1", "x");
        let cancel = CancelSource::new();
        cancel.cancel();
        assert_eq!(
            fake.recall(
                &MemoryScope::new("alice"),
                "",
                QueryBudget::default(),
                cancel.token()
            )
            .await
            .unwrap_err(),
            MemoryError::Cancelled
        );
        assert!(fake.recalls().is_empty());
    }

    #[tokio::test]
    async fn budget_exhaustion_bounds_the_answer() {
        let fake = FakeMemory::new("alice")
            .with_memory("a", "aaaaaaaaaa")
            .with_memory("b", "bbbbbbbbbb")
            .with_memory("c", "cccccccccc");
        let hits = fake
            .recall(
                &MemoryScope::new("alice"),
                "",
                QueryBudget::new(2, 15),
                CancelToken::never(),
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter().map(|h| h.text().chars().count()).sum::<usize>() <= 15,
            "the whole answer stays within the budget"
        );
    }

    #[test]
    fn hits_and_events_are_bounded() {
        let long = "y".repeat(MAX_HIT_CHARS * 2);
        let hit = MemoryHit::new(MemoryId::new("m"), &long, QueryBudget::new(1, usize::MAX));
        assert_eq!(hit.text().chars().count(), MAX_HIT_CHARS);
        let e = EligibleEvent::new(
            EventId::new("s", 1),
            "2026-12-18T00:00:00Z",
            &"x".repeat(MAX_EVENT_CHARS * 2),
        );
        assert_eq!(e.text().chars().count(), MAX_EVENT_CHARS);
    }

    #[tokio::test]
    async fn only_the_chosen_event_leaves_the_session() {
        let fake = FakeMemory::new("alice");
        let scope = writable("alice");
        let e = event(9, "the user prefers cargo test");
        fake.retain(
            &scope,
            &e,
            &IdempotencyKey::new("policy:7"),
            CancelToken::never(),
        )
        .await
        .unwrap();
        fake.recall(
            &scope,
            "test runner",
            QueryBudget::default(),
            CancelToken::never(),
        )
        .await
        .unwrap();
        // What the provider was handed: one redacted event and one query. The API has no
        // way to hand it the journal, the observations or the rolling summary.
        assert_eq!(fake.received(), vec![e.clone()]);
        assert_eq!(fake.received()[0].id(), &EventId::new("session-1", 9));
        assert_eq!(fake.received()[0].text(), "the user prefers cargo test");
        assert_eq!(fake.recalls()[0].query, "test runner");
    }

    #[tokio::test]
    async fn deletion_is_reported_honestly() {
        let fake = FakeMemory::new("alice").with_memory("m1", "x");
        let scope = writable("alice");
        let id = MemoryId::new("m1");
        assert_eq!(
            fake.forget(&scope, &id, CancelToken::never())
                .await
                .unwrap(),
            ForgetReceipt::Deleted
        );
        assert_eq!(
            fake.forget(&scope, &id, CancelToken::never())
                .await
                .unwrap(),
            ForgetReceipt::NotFound
        );
        fake.fail_forget("the provider refused");
        assert!(matches!(
            fake.forget(&scope, &MemoryId::new("m2"), CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::DeleteFailed { .. }
        ));
    }

    /// A read-only integration: only the required half of the port.
    struct RecallOnly;

    #[async_trait]
    impl MemoryProvider for RecallOnly {
        async fn recall(
            &self,
            _scope: &MemoryScope,
            _query: &str,
            _budget: QueryBudget,
            _cancel: CancelToken,
        ) -> Result<Vec<MemoryHit>, MemoryError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_read_only_integration_reports_the_optional_capabilities_unsupported() {
        let e = event(1, "x");
        let key = IdempotencyKey::for_event(&e);
        let scope = writable("alice");
        assert_eq!(
            RecallOnly
                .retain(&scope, &e, &key, CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Unsupported
        );
        assert_eq!(
            RecallOnly
                .forget(&scope, &MemoryId::new("m"), CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Unsupported
        );
    }
}
