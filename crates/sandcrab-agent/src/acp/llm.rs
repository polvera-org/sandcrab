//! A model client whose model can be changed between requests: `session/set_config_option`
//! for `model` arrives after the session (and its engine) exists.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::llm::{LlmClient, LlmStream, ProviderId, Request};

/// `s` for the life of the process. [`LlmClient::model`] hands out a borrowed id, which a
/// client that can change cannot borrow from itself; ids are interned instead (one small
/// allocation per distinct model id ever set).
fn intern(s: &str) -> &'static str {
    static IDS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut ids = IDS.get_or_init(Mutex::default).lock().expect("lock");
    if let Some(known) = ids.get(s) {
        return known;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    ids.insert(leaked);
    leaked
}

struct Current {
    client: Arc<dyn LlmClient>,
    model: &'static str,
}

/// Forwards to the client set last. A request under way keeps the client it started with.
pub struct SwitchLlm {
    current: RwLock<Current>,
}

impl std::fmt::Debug for SwitchLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchLlm")
            .field("model", &self.model())
            .finish()
    }
}

impl SwitchLlm {
    #[must_use]
    pub fn new(client: Arc<dyn LlmClient>) -> Self {
        let model = intern(client.model());
        Self {
            current: RwLock::new(Current { client, model }),
        }
    }

    /// Use `client` from the next request on.
    pub fn switch(&self, client: Arc<dyn LlmClient>) {
        let model = intern(client.model());
        *self.current.write().expect("lock") = Current { client, model };
    }
}

impl LlmClient for SwitchLlm {
    fn model(&self) -> &str {
        self.current.read().expect("lock").model
    }

    fn provider(&self) -> ProviderId {
        self.current.read().expect("lock").client.provider()
    }

    fn context_window(&self) -> Option<u64> {
        self.current.read().expect("lock").client.context_window()
    }

    fn send(&self, req: &Request<'_>) -> LlmStream {
        let client = self.current.read().expect("lock").client.clone();
        client.send(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::fake::{ScriptedLlm, reply, text};

    struct Named(&'static str, ScriptedLlm);

    impl LlmClient for Named {
        fn model(&self) -> &str {
            self.0
        }
        fn send(&self, req: &Request<'_>) -> LlmStream {
            self.1.send(req)
        }
    }

    #[tokio::test]
    async fn the_next_request_goes_to_the_client_set_last() {
        let a = Arc::new(Named(
            "model-a",
            ScriptedLlm::new(vec![reply(vec![text("a")], "end_turn")]),
        ));
        let b = Arc::new(Named(
            "model-b",
            ScriptedLlm::new(vec![reply(vec![text("b")], "end_turn")]),
        ));
        let s = SwitchLlm::new(a.clone());
        assert_eq!(s.model(), "model-a");
        s.switch(b.clone());
        assert_eq!(s.model(), "model-b");
        let req = Request {
            system: "",
            tools: &[],
            messages: &[],
        };
        let r = s
            .send(&req)
            .collect(&mut crate::llm::NoopSink)
            .await
            .unwrap();
        assert_eq!(r.content[0]["text"], "b");
        assert_eq!(a.1.remaining(), 1);
        // The same id is interned once.
        assert!(std::ptr::eq(intern("model-a"), intern("model-a")));
    }
}
