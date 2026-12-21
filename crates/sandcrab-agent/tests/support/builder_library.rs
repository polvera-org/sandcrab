//! Test doubles shared by the public builder tests.
use async_trait::async_trait;
use sandcrab_agent::{
    engine::CancelToken,
    ports::{
        QueryBudget,
        knowledge::{
            KnowledgeError, KnowledgeHit, KnowledgePassage, KnowledgeProvider, KnowledgeScope,
            ReadRange, Revision, SourceId, SourceRef,
        },
        memory::{MemoryError, MemoryHit, MemoryId, MemoryProvider, MemoryScope},
    },
};

pub struct Library;
#[async_trait]
impl MemoryProvider for Library {
    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        budget: QueryBudget,
        _cancel: CancelToken,
    ) -> Result<Vec<MemoryHit>, MemoryError> {
        assert_eq!(scope.principal, "reader");
        assert_eq!(query, "preferences");
        Ok(vec![MemoryHit::new(
            MemoryId::new("m"),
            "private preference",
            budget,
        )])
    }
}

fn manual() -> SourceRef {
    SourceRef::at(SourceId::new("manual"), Revision::new("v2"))
}

#[async_trait]
impl KnowledgeProvider for Library {
    async fn search(
        &self,
        scope: &KnowledgeScope,
        query: &str,
        budget: QueryBudget,
        _cancel: CancelToken,
    ) -> Result<Vec<KnowledgeHit>, KnowledgeError> {
        assert_eq!(scope.collections, ["team"]);
        assert_eq!(query, "lint");
        Ok(vec![
            KnowledgeHit::new(manual(), "Guide", "private excerpt", budget)
                .with_locator("https://private.example"),
        ])
    }
    async fn read(
        &self,
        scope: &KnowledgeScope,
        source: &SourceRef,
        range: ReadRange,
        budget: QueryBudget,
        _cancel: CancelToken,
    ) -> Result<KnowledgePassage, KnowledgeError> {
        assert_eq!(scope.principal, "reader");
        assert_eq!(*source, manual());
        Ok(KnowledgePassage::new(
            manual(),
            "Guide",
            range,
            "private passage",
            budget,
        ))
    }
}
