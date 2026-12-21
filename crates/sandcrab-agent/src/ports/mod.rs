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
//! - [`memory`]: the optional [`MemoryProvider`](memory::MemoryProvider) (recall across
//!   sessions for the authorized principal), with optional retention and deletion
//!   capabilities.
//! - [`knowledge`]: the optional [`KnowledgeProvider`](knowledge::KnowledgeProvider)
//!   (search and read of attributable external sources).
//!
//! The two optional extensions are not part of the native path: a session selects,
//! independently for each, disabled (the default), a plugin or host ownership
//! ([`ExtensionBinding`]). [`ExtensionBindings::resolve`] is that selection, applied to
//! what a session was assembled with.

use std::sync::Arc;

pub mod context;
pub mod engine;
pub(crate) mod extensions;
pub mod knowledge;
pub mod memory;
pub mod skills;
pub mod store;

/// How one optional extension of a session is provided.
///
/// Selected once at session assembly, independently for each capability (memory,
/// knowledge): [`Disabled`](Self::Disabled) (the default: no prompt bytes, no tool
/// schemas, no network calls), a [`Plugin`](Self::Plugin) adapter, or
/// [`HostOwned`](Self::HostOwned) (the embedding host supplies its own tools or process;
/// the agent runs nothing locally for it). A host-owned extension never also runs a
/// plugin: [`Self::resolve`] refuses that combination before any work starts.
#[derive(Clone, Default)]
pub enum ExtensionBinding<T> {
    /// Not available to this session.
    #[default]
    Disabled,
    /// A Rust adapter the session was assembled with.
    Plugin(T),
    /// The host provides it: the agent runs nothing locally for it.
    HostOwned,
}

impl<T> std::fmt::Debug for ExtensionBinding<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "Disabled",
            Self::Plugin(_) => "Plugin(..)",
            Self::HostOwned => "HostOwned",
        })
    }
}

impl<T> ExtensionBinding<T> {
    /// Bind one capability from what assembly was given: at most one of a plugin adapter
    /// and the host's claim to own it. Both at once is refused ([`BindingError::Conflict`]).
    pub fn resolve(plugin: Option<T>, host_owned: bool) -> Result<Self, BindingError> {
        match (plugin, host_owned) {
            (Some(_), true) => Err(BindingError::Conflict),
            (Some(plugin), false) => Ok(Self::Plugin(plugin)),
            (None, true) => Ok(Self::HostOwned),
            (None, false) => Ok(Self::Disabled),
        }
    }

    /// Something provides the capability (a plugin or the host). A disabled one provides
    /// nothing: no prompt bytes, tool schemas or calls.
    #[must_use]
    pub fn active(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// The plugin adapter, when one is bound (never for host-owned or disabled).
    #[must_use]
    pub fn plugin(&self) -> Option<&T> {
        match self {
            Self::Plugin(plugin) => Some(plugin),
            Self::Disabled | Self::HostOwned => None,
        }
    }

    /// The host provides it.
    #[must_use]
    pub fn host_owned(&self) -> bool {
        matches!(self, Self::HostOwned)
    }

    /// Nothing provides it.
    #[must_use]
    pub fn disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }
}

/// Why an extension binding was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BindingError {
    /// The host owns the extension and a plugin was supplied for it too: it would run
    /// twice, or in two places.
    #[error("the extension is host-owned and a plugin was supplied for it")]
    Conflict,
}

/// The Rust adapters a session was assembled with, before host ownership is applied: at
/// most one per optional extension (`None`: nothing injected).
#[derive(Clone, Default)]
pub struct ExtensionPlugins {
    /// The memory adapter assembly injected.
    pub memory: Option<Arc<dyn memory::MemoryProvider>>,
    /// The knowledge adapter assembly injected.
    pub knowledge: Option<Arc<dyn knowledge::KnowledgeProvider>>,
}

/// The optional extensions of one session, each selected independently.
///
/// Built by [`Self::resolve`] from the host's ownership claims and the adapters assembly
/// injected. Nothing else in a session (its journaling, its compaction) follows from it.
#[derive(Clone, Debug)]
pub struct ExtensionBindings {
    /// How this session's memory is provided.
    pub memory: memory::MemoryBinding,
    /// How this session's knowledge is provided.
    pub knowledge: knowledge::KnowledgeBinding,
}

impl Default for ExtensionBindings {
    fn default() -> Self {
        Self {
            memory: ExtensionBinding::Disabled,
            knowledge: ExtensionBinding::Disabled,
        }
    }
}

impl ExtensionBindings {
    /// Select each extension on its own: host ownership wins (it suppresses any local
    /// plugin, and a plugin supplied for an owned extension is refused), an injected
    /// plugin is used otherwise, and neither means disabled.
    ///
    /// An extension the host does not claim and nothing injects is disabled: no prompt
    /// bytes, tool schemas or network calls. A missing claim is never read as consent to
    /// hand an extension to the host.
    pub fn resolve(
        host_owned: crate::host_mode::HostOwned,
        plugins: ExtensionPlugins,
    ) -> Result<Self, BindingError> {
        Ok(Self {
            memory: ExtensionBinding::resolve(plugins.memory, host_owned.memory)?,
            knowledge: ExtensionBinding::resolve(plugins.knowledge, host_owned.knowledge)?,
        })
    }
}

/// What one query to an optional extension may hand back: the caps on its answer.
///
/// The agent passes it to every recall, search and read; a provider returns at most this
/// many items and this much text ([`Self::text`], [`Self::take`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryBudget {
    /// The most items (hits, passages) the answer may carry.
    pub max_items: usize,
    /// The most characters of text the whole answer may carry.
    pub max_chars: usize,
}

impl QueryBudget {
    /// What an extension gets when nothing narrower was configured.
    pub const DEFAULT: Self = Self {
        max_items: 8,
        max_chars: 4_000,
    };

    #[must_use]
    pub const fn new(max_items: usize, max_chars: usize) -> Self {
        Self {
            max_items,
            max_chars,
        }
    }

    /// `text` cut to this budget's characters, on a char boundary (an ellipsis marks a
    /// cut).
    #[must_use]
    pub fn text(&self, text: &str) -> String {
        cut(text, self.max_chars)
    }

    /// The first texts that fit, each cut to what is left of the budget: an answer within
    /// it.
    #[must_use]
    pub fn take<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let mut left = self.max_chars;
        let mut out = Vec::new();
        for text in texts {
            if out.len() >= self.max_items || left == 0 {
                break;
            }
            let text = cut(text, left);
            left -= text.chars().count();
            out.push(text);
        }
        out
    }
}

impl Default for QueryBudget {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The most characters a title or other metadata may carry.
pub(crate) const MAX_META_CHARS: usize = 256;

/// `text` cut to at most `max` characters, on a char boundary. When something was cut,
/// the last kept character becomes an ellipsis, so the result never exceeds `max`.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((end, _)) => {
            let mut out = text[..end].to_owned();
            out.pop();
            out.push('…');
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::engine::exec::CancelToken;
    use crate::ports::knowledge::fake::{FakeKnowledge, FakeSource};
    use crate::ports::knowledge::{
        KnowledgeBinding, KnowledgeError, KnowledgeHit, KnowledgePassage, KnowledgeProvider,
        KnowledgeScope, ReadRange, SourceRef,
    };
    use crate::ports::memory::fake::FakeMemory;
    use crate::ports::memory::{
        EligibleEvent, EventId, IdempotencyKey, MemoryAccess, MemoryBinding, MemoryError,
        MemoryHit, MemoryProvider, MemoryScope, RetainReceipt,
    };

    #[test]
    fn cutting_stays_on_char_boundaries_and_within_the_cap() {
        assert_eq!(cut("hello", 10), "hello");
        assert_eq!(cut("hello", 5), "hello");
        assert_eq!(cut("hello", 3), "he…");
        assert_eq!(cut("hello", 1), "…");
        assert_eq!(cut("hello", 0), "");
        // Multi-byte characters are cut whole, never split.
        let text = "héllo wörld";
        for max in 0..text.chars().count() + 2 {
            let cut = cut(text, max);
            assert!(cut.chars().count() <= max, "{cut:?} for {max}");
            assert!(text.starts_with(cut.trim_end_matches('…')));
        }
    }

    #[test]
    fn a_budget_caps_items_and_text_together() {
        let budget = QueryBudget::new(2, 8);
        let taken = budget.take(["12345", "6789012", "ignored"]);
        assert_eq!(taken, ["12345", "67…"]);
        assert_eq!(taken.iter().map(|t| t.chars().count()).sum::<usize>(), 8);
        // Items are capped even when the text fits.
        assert_eq!(QueryBudget::new(1, 100).take(["a", "b"]), ["a"]);
        // No text is left: nothing more is taken.
        assert_eq!(QueryBudget::new(5, 2).take(["abc", "d"]), ["a…"]);
        assert_eq!(QueryBudget::new(5, 0).take(["abc"]), Vec::<String>::new());
    }

    #[test]
    fn a_binding_is_one_of_disabled_plugin_or_host_owned() {
        let plugin: ExtensionBinding<u8> = ExtensionBinding::resolve(Some(7), false).unwrap();
        assert!(plugin.active() && !plugin.host_owned() && !plugin.disabled());
        assert_eq!(plugin.plugin(), Some(&7));

        let host: ExtensionBinding<u8> = ExtensionBinding::resolve(None, true).unwrap();
        assert!(host.active() && host.host_owned());
        assert_eq!(host.plugin(), None);

        let none: ExtensionBinding<u8> = ExtensionBinding::resolve(None, false).unwrap();
        assert!(none.disabled() && !none.active());
        assert!(ExtensionBinding::<u8>::default().disabled());

        // Both at once is refused before anything runs.
        assert_eq!(
            ExtensionBinding::resolve(Some(7), true).unwrap_err(),
            BindingError::Conflict
        );
        assert_eq!(
            BindingError::Conflict.to_string(),
            "the extension is host-owned and a plugin was supplied for it"
        );
    }

    #[test]
    fn each_extension_is_owned_independently() {
        // Plugin memory + host-owned knowledge.
        let memory: MemoryBinding = ExtensionBinding::resolve(
            Some(Arc::new(FakeMemory::new("alice")) as Arc<dyn MemoryProvider>),
            false,
        )
        .unwrap();
        let knowledge: KnowledgeBinding = ExtensionBinding::resolve(None, true).unwrap();
        assert!(memory.active() && memory.plugin().is_some() && !memory.host_owned());
        assert!(knowledge.active() && knowledge.host_owned() && knowledge.plugin().is_none());

        // The reverse: host-owned memory + plugin knowledge.
        let memory: MemoryBinding = ExtensionBinding::resolve(None, true).unwrap();
        let knowledge: KnowledgeBinding = ExtensionBinding::resolve(
            Some(Arc::new(FakeKnowledge::new("alice")) as Arc<dyn KnowledgeProvider>),
            false,
        )
        .unwrap();
        assert!(memory.host_owned() && memory.plugin().is_none());
        assert!(knowledge.plugin().is_some() && !knowledge.host_owned());

        // Neither: disabled, so there is nothing to call (no schemas, no calls).
        let memory: MemoryBinding = ExtensionBinding::resolve(None, false).unwrap();
        assert!(memory.disabled() && !memory.active());
        assert!(memory.plugin().is_none());

        // A plugin and host ownership of the same extension is refused.
        assert_eq!(
            ExtensionBinding::resolve(
                Some(Arc::new(FakeMemory::new("alice")) as Arc<dyn MemoryProvider>),
                true
            )
            .unwrap_err(),
            BindingError::Conflict
        );
    }

    #[test]
    fn host_ownership_selects_each_extension_independently() {
        use crate::host_mode::{HostFeature, HostOwned};

        let memory = || Some(Arc::new(FakeMemory::new("alice")) as Arc<dyn MemoryProvider>);
        let knowledge =
            || Some(Arc::new(FakeKnowledge::new("alice")) as Arc<dyn KnowledgeProvider>);
        let owned = |feature| HostOwned::NONE.with(feature);
        let plugins = |memory, knowledge| ExtensionPlugins { memory, knowledge };

        // Memory host-owned, knowledge a plugin (no local memory plugin is injected).
        let b = ExtensionBindings::resolve(owned(HostFeature::Memory), plugins(None, knowledge()))
            .unwrap();
        assert!(b.memory.host_owned() && b.memory.plugin().is_none());
        assert!(b.knowledge.plugin().is_some() && !b.knowledge.host_owned());

        // The reverse: knowledge host-owned, memory a plugin.
        let b = ExtensionBindings::resolve(owned(HostFeature::Knowledge), plugins(memory(), None))
            .unwrap();
        assert!(b.memory.plugin().is_some() && !b.memory.host_owned());
        assert!(b.knowledge.host_owned() && b.knowledge.plugin().is_none());

        // Both host-owned: both active, and no local plugin is injected (a plugin plus a
        // host claim on the same extension is a conflict, refused before work starts).
        let b = ExtensionBindings::resolve(
            owned(HostFeature::Memory).with(HostFeature::Knowledge),
            plugins(None, None),
        )
        .unwrap();
        assert!(b.memory.host_owned() && b.knowledge.host_owned());
        assert!(b.memory.plugin().is_none() && b.knowledge.plugin().is_none());

        // Neither claimed or injected: both disabled, so there is nothing to call.
        let b = ExtensionBindings::resolve(HostOwned::NONE, plugins(None, None)).unwrap();
        assert!(b.memory.disabled() && !b.memory.active());
        assert!(b.knowledge.disabled() && !b.knowledge.active());
        // A host that claims nothing keeps whatever caller tools it has, but no ownership.
        assert!(!b.memory.host_owned() && !b.knowledge.host_owned());

        // Host-owned sessions and compaction do not select either extension.
        let b = ExtensionBindings::resolve(
            HostOwned::NONE
                .with(HostFeature::Sessions)
                .with(HostFeature::Compaction),
            plugins(None, None),
        )
        .unwrap();
        assert!(b.memory.disabled() && b.knowledge.disabled());

        // A plugin and the host claiming the same extension is refused, one at a time.
        assert_eq!(
            ExtensionBindings::resolve(owned(HostFeature::Memory), plugins(memory(), knowledge()))
                .unwrap_err(),
            BindingError::Conflict
        );
        assert_eq!(
            ExtensionBindings::resolve(
                owned(HostFeature::Knowledge),
                plugins(memory(), knowledge())
            )
            .unwrap_err(),
            BindingError::Conflict
        );
    }

    /// One plugin that implements both optional extensions.
    struct FakeBoth {
        memory: FakeMemory,
        knowledge: FakeKnowledge,
    }

    impl FakeBoth {
        fn new(principal: &str) -> Self {
            Self {
                memory: FakeMemory::new(principal),
                knowledge: FakeKnowledge::new(principal).with_source(FakeSource::new(
                    "notes",
                    "Notes",
                    "the handbook says: run cargo test",
                )),
            }
        }
    }

    #[async_trait]
    impl MemoryProvider for FakeBoth {
        async fn recall(
            &self,
            scope: &MemoryScope,
            query: &str,
            budget: QueryBudget,
            cancel: CancelToken,
        ) -> Result<Vec<MemoryHit>, MemoryError> {
            self.memory.recall(scope, query, budget, cancel).await
        }

        async fn retain(
            &self,
            scope: &MemoryScope,
            event: &EligibleEvent,
            key: &IdempotencyKey,
            cancel: CancelToken,
        ) -> Result<RetainReceipt, MemoryError> {
            self.memory.retain(scope, event, key, cancel).await
        }
    }

    #[async_trait]
    impl KnowledgeProvider for FakeBoth {
        async fn search(
            &self,
            scope: &KnowledgeScope,
            query: &str,
            budget: QueryBudget,
            cancel: CancelToken,
        ) -> Result<Vec<KnowledgeHit>, KnowledgeError> {
            self.knowledge.search(scope, query, budget, cancel).await
        }

        async fn read(
            &self,
            scope: &KnowledgeScope,
            source: &SourceRef,
            range: ReadRange,
            budget: QueryBudget,
            cancel: CancelToken,
        ) -> Result<KnowledgePassage, KnowledgeError> {
            self.knowledge
                .read(scope, source, range, budget, cancel)
                .await
        }
    }

    #[tokio::test]
    async fn a_combined_plugin_cannot_write_through_a_read_only_binding() {
        let both = Arc::new(FakeBoth::new("alice"));
        let plugin: Arc<dyn MemoryProvider> = both.clone();
        let binding = MemoryBinding::Plugin(plugin);
        let provider = binding.plugin().expect("bound");
        let event = EligibleEvent::new(
            EventId::new("session-1", 3),
            "2026-12-18T00:00:00Z",
            "the user prefers cargo test",
        );
        let key = IdempotencyKey::for_event(&event);

        // Reads go through...
        let read_only = MemoryScope::new("alice");
        assert!(
            provider
                .recall(&read_only, "", QueryBudget::default(), CancelToken::never())
                .await
                .unwrap()
                .is_empty()
        );
        // ...a write is refused, and never reaches the plugin.
        assert_eq!(
            provider
                .retain(&read_only, &event, &key, CancelToken::never())
                .await
                .unwrap_err(),
            MemoryError::Denied
        );
        assert_eq!(both.memory.writes(), 0);

        // The same plugin writes when the host's scope authorizes it.
        let authorized = MemoryScope::new("alice").with_access(MemoryAccess::READ_WRITE);
        assert!(matches!(
            provider
                .retain(&authorized, &event, &key, CancelToken::never())
                .await
                .unwrap(),
            RetainReceipt::Stored { .. }
        ));
        assert_eq!(both.memory.writes(), 1);

        // The knowledge half is bound independently, through its own trait object.
        let knowledge = KnowledgeBinding::Plugin(both.clone() as Arc<dyn KnowledgeProvider>);
        let hits = knowledge
            .plugin()
            .expect("bound")
            .search(
                &KnowledgeScope::new("alice").with_collections(vec!["handbook".into()]),
                "cargo",
                QueryBudget::default(),
                CancelToken::never(),
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
    }
}
