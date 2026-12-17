//! OpenCode Go: the subscription plan of OpenCode (opencode.ai/docs/go), one API for a
//! set of open and partner models, spoken here over Chat Completions.
//!
//! What lives here is what only Go has: the addresses (the chat route is under
//! `<root>/openai/v1`, the model list and the usage meters under `<root>/v1`), the static
//! model table that stands in when the live list cannot be read, the readers of the two
//! JSON answers (`GET /v1/models`, `GET /v1/usage`), and the message of the one error that
//! only Go gives (`403 EntitlementError`, a key of a workspace without a Go subscription).
//!
//! The context window of a Go session comes from the same list ([`window`]): the live list
//! when this process has read it ([`prefetch_windows`] reads it once, in the background, when
//! a Go client is built; `/model` reads it too), else the static table.
//!
//! `opencode` was the OpenCode Console (pay as you go) preset until 0.5.0; it is read as
//! `opencode-go` wherever a name is read ([`LEGACY_NAME`], [`legacy_notice`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

/// The provider's name.
pub const NAME: &str = "opencode-go";
/// The name of the Console preset it replaced. Still accepted, as an alias, with one notice.
pub const LEGACY_NAME: &str = "opencode";

/// Chat Completions (`<base>/chat/completions`). The same root also serves Responses,
/// Anthropic Messages and Gemini; this agent keeps the wire the preset always used.
pub const BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
/// The model every Go key can use that a plain `crab` starts with.
pub const DEFAULT_MODEL: &str = "kimi-k3.1-pro";

/// What a rejected key of a workspace without Go is told.
pub const ENTITLEMENT_MESSAGE: &str = "this key's workspace has no OpenCode Go subscription: \
subscribe at opencode.ai, or use a key from a workspace that has one";

/// The path under the base that Chat Completions lives at; what the root is without it.
const CHAT_SUFFIX: &str = "/openai/v1";

/// The part of the base URL the model list and the usage meters hang under: the base
/// without its `/openai/v1`. A base that does not end that way (a test server, a proxy) is
/// its own root.
#[must_use]
pub fn root(base_url: &str) -> String {
    let b = base_url.trim_end_matches('/');
    b.strip_suffix(CHAT_SUFFIX).unwrap_or(b).to_owned()
}

/// `GET` the models the key can use.
#[must_use]
pub fn models_url(base_url: &str) -> String {
    format!("{}/v1/models", root(base_url))
}

/// `GET` the usage meters of the key's workspace.
#[must_use]
pub fn usage_url(base_url: &str) -> String {
    format!("{}/v1/usage", root(base_url))
}

/// The one-line notice for a name that was read as `opencode`, once per process (`flag` is
/// that process's record). `None` after the first.
pub fn take_notice(flag: &AtomicBool) -> Option<String> {
    (!flag.swap(true, Ordering::SeqCst)).then(|| {
        format!(
            "crab: provider `{LEGACY_NAME}` is now `{NAME}` (OpenCode Go): saved settings, keys and \
             sessions of `{LEGACY_NAME}` are used as `{NAME}`. The Console pay-as-you-go preset is \
             gone: for it use --provider openai-compatible --base-url \
             https://opencode.ai/inference/openai/v1"
        )
    })
}

static NOTICED: AtomicBool = AtomicBool::new(false);

/// Print [`take_notice`] to stderr, the first time this process reads the old name.
pub fn legacy_notice() {
    if let Some(n) = take_notice(&NOTICED) {
        eprintln!("{n}");
    }
}

/// A Go model, as the live list or the static table says.
#[derive(Debug, Clone, PartialEq)]
pub struct GoModel {
    pub id: String,
    pub name: String,
    /// Context window in tokens.
    pub context: u64,
    /// USD per million tokens (the base tier: some models cost more past a context size).
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
}

impl GoModel {
    /// `Kimi K3.1 Pro  1.0M ctx  $2 in / $10 out per 1M`.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "{}  {} ctx  ${} in / ${} out per 1M",
            self.name,
            crate::cost::human(self.context),
            price(self.input),
            price(self.output)
        )
    }
}

fn price(p: f64) -> String {
    let s = format!("{p:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

const fn m(
    id: &'static str,
    name: &'static str,
    context: u64,
    input: f64,
    output: f64,
    cache_read: Option<f64>,
) -> StaticModel {
    StaticModel {
        id,
        name,
        context,
        input,
        output,
        cache_read,
    }
}

#[derive(Debug, Clone, Copy)]
struct StaticModel {
    id: &'static str,
    name: &'static str,
    context: u64,
    input: f64,
    output: f64,
    cache_read: Option<f64>,
}

/// Text chat models, as read from the live list on 2026-12-16 and 2026-12-17
/// (`curl https://opencode.ai/inference/go/v1/models`, no key needed). Embedding and
/// "decision" models, and the free contributor models (no Go quota), are left out. Prices
/// are USD per million tokens at the base tier; context windows in tokens. Prices and ids
/// change often: this table is the fallback, the live list is preferred.
const STATIC_MODELS: &[StaticModel] = &[
    m(
        "deepseek-v4.1-flash",
        "DeepSeek V4.1 Flash 1214",
        1000000,
        0.15,
        0.6,
        Some(0.003),
    ),
    m(
        "deepseek-v4.1-flash-fast",
        "DeepSeek V4.1 Flash 1214 Fast",
        1000000,
        0.3,
        1.2,
        Some(0.006),
    ),
    m(
        "deepseek-v4-pro",
        "DeepSeek V4 Pro",
        1000000,
        0.66,
        1.98,
        Some(0.022),
    ),
    m("glm-5.3", "GLM-5.3", 1000000, 1.4, 4.4, Some(0.26)),
    m(
        "glm-5.3-flash",
        "GLM-5.3-Flash",
        1000000,
        0.15,
        0.5,
        Some(0.03),
    ),
    m("glm-5.4", "GLM-5.4", 1000000, 1.4, 4.4, Some(0.26)),
    m("grok-4.7", "Grok 4.7", 500000, 2.0, 6.0, Some(0.5)),
    m(
        "gpt-5.6-luna",
        "GPT-5.6 Luna",
        1050000,
        0.2,
        1.2,
        Some(0.02),
    ),
    m("gpt-6-luna", "GPT-6 Luna", 1050000, 0.1, 0.5, Some(0.01)),
    m(
        "claude-haiku-5-5",
        "Claude Haiku 5.5",
        1000000,
        0.1,
        0.5,
        Some(0.01),
    ),
    m("kimi-k3", "Kimi K3", 1048576, 3.0, 15.0, Some(0.3)),
    m(
        "kimi-k3.1-pro",
        "Kimi K3.1 Pro",
        1048576,
        2.0,
        10.0,
        Some(0.2),
    ),
    m(
        "mimo-v2.6-flash",
        "MiMo-V2.6-Flash",
        1048576,
        0.14,
        0.28,
        Some(0.0028),
    ),
    m(
        "mimo-v2.6-pro",
        "MiMo-V2.6-Pro",
        1048576,
        0.435,
        0.87,
        Some(0.003625),
    ),
    m("minimax-m3", "MiniMax-M3", 1000000, 0.3, 1.2, Some(0.06)),
    m(
        "minimax-m3.1-flash",
        "MiniMax M3.1 Flash",
        1000000,
        0.15,
        0.6,
        Some(0.015),
    ),
    m("minimax-m4", "MiniMax M4", 1000000, 0.8, 3.1, Some(0.05)),
    m("qwen3.8-max", "Qwen3.8 Max", 1000000, 2.0, 6.0, Some(0.25)),
    m(
        "qwen3.8-flash",
        "Qwen3.8 Flash",
        1000000,
        0.15,
        0.47,
        Some(0.016),
    ),
    m(
        "qwen3.7-plus",
        "Qwen3.7 Plus",
        1000000,
        0.4,
        1.6,
        Some(0.04),
    ),
    m("qwen4-max", "Qwen4 Max", 1000000, 1.5, 4.5, Some(0.075)),
    m(
        "gemini-4-argon",
        "Gemini 4 Argon",
        1048576,
        4.0,
        20.0,
        Some(0.2),
    ),
    m("hy4", "Hy4", 1048576, 0.834, 2.501, Some(0.042)),
    m("hy4-flash", "Hy4 flash", 1048576, 0.07, 0.281, Some(0.003)),
    m("longcat-2.5", "LongCat-2.5", 1000000, 0.3, 1.2, Some(0.006)),
    m("step-5", "Step 5", 1000000, 1.0, 2.7, Some(0.1)),
    m(
        "muse-ember-1.1",
        "Muse Ember 1.1",
        1048576,
        0.07,
        0.35,
        Some(0.002),
    ),
];

/// The static table, as models.
#[must_use]
pub fn static_models() -> Vec<GoModel> {
    STATIC_MODELS
        .iter()
        .map(|s| GoModel {
            id: s.id.to_owned(),
            name: s.name.to_owned(),
            context: s.context,
            input: s.input,
            output: s.output,
            cache_read: s.cache_read,
        })
        .collect()
}

/// The context window of a Go model by its exact id, from the static table.
#[must_use]
pub fn window_of(id: &str) -> Option<u64> {
    STATIC_MODELS.iter().find(|s| s.id == id).map(|s| s.context)
}

/// Context windows of the live lists this process has read, by list address, then by
/// model id. A list read from another address (a proxy, a test server) is its own.
static LIVE_WINDOWS: Mutex<BTreeMap<String, BTreeMap<String, u64>>> = Mutex::new(BTreeMap::new());
/// List addresses a background read was started for (once per address and process).
static PREFETCHED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
/// The background read of the list gives up after this long: the static table stands in.
const PREFETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest list the background read takes.
const PREFETCH_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Keep the windows of a live list read from `models_url` for the rest of the process.
/// A model without a window (`0`) is left to the static table.
pub fn remember_windows(models_url: &str, models: &[GoModel]) {
    let windows: BTreeMap<String, u64> = models
        .iter()
        .filter(|m| m.context > 0)
        .map(|m| (m.id.clone(), m.context))
        .collect();
    if windows.is_empty() {
        return;
    }
    LIVE_WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(models_url.to_owned(), windows);
}

/// The context window of `model` on a Go client whose chat base is `base_url`: the live
/// list of that address when this process has read it, else the static table. `None`: the
/// model is in neither (the engine's family default applies).
#[must_use]
pub fn window(base_url: &str, model: &str) -> Option<u64> {
    let live = LIVE_WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&models_url(base_url))
        .and_then(|w| w.get(model).copied());
    live.or_else(|| window_of(model))
}

/// Read the model list at `models_url` (no key: the list is public) and keep its windows.
/// Bounded in time and size; the number of models with a window, or why not.
pub async fn fetch_windows(models_url: &str) -> Result<usize, String> {
    let http = crate::llm::http::client_builder()
        .connect_timeout(PREFETCH_TIMEOUT)
        .timeout(PREFETCH_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let mut resp = http
        .get(models_url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("{models_url} answered {}", resp.status()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > PREFETCH_MAX_BYTES {
            return Err(format!("{models_url}: the answer is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| format!("not JSON: {e}"))?;
    let models = parse_models(&v);
    let n = models.iter().filter(|m| m.context > 0).count();
    if n == 0 {
        return Err(format!("{models_url}: no model with a context window"));
    }
    remember_windows(models_url, &models);
    Ok(n)
}

/// Start reading the model list of `base_url` in the background, once per address and
/// process, so that [`window`] can answer from the live list. Never waits and never fails:
/// without a Tokio runtime, or when the read fails or is slow, [`window`] keeps answering
/// from the static table.
pub fn prefetch_windows(base_url: &str) {
    let url = models_url(base_url);
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if !PREFETCHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(url.clone())
    {
        return;
    }
    rt.spawn(async move {
        // A failure is silent: the static table has the same windows on the day it was
        // recorded, and the session must not be told about a list it never asked for.
        let _ = fetch_windows(&url).await;
    });
}

/// The models of a `GET /v1/models` answer that a Go key chats with: type `chat`, billed
/// against the plan (the free contributor models have no monthly quota and are left out),
/// in the order the server gave them. Tolerant: a model without a price or a window is
/// kept with zeros rather than dropped, an unknown field is ignored.
#[must_use]
pub fn parse_models(v: &Value) -> Vec<GoModel> {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["type"].as_str().is_none_or(|t| t == "chat"))
        .filter(|m| {
            // `go.monthly_usage: null` marks the free and contributor models.
            m["go"].get("monthly_usage").is_none_or(|u| !u.is_null())
        })
        .filter_map(|m| {
            let id = m["id"].as_str()?.to_owned();
            let text = &m["cost"]["text"];
            let num = |v: &Value| v.as_f64().unwrap_or(0.0);
            Some(GoModel {
                name: m["name"].as_str().unwrap_or(&id).to_owned(),
                context: m["limit"]["context"].as_u64().unwrap_or(0),
                input: num(&text["input"]["price"]),
                output: num(&text["output"]["price"]),
                cache_read: text["input"]["cache"]["read"].as_f64(),
                id,
            })
        })
        .filter(|m| m.input > 0.0 || m.output > 0.0)
        .collect()
}

/// One meter of `GET /v1/usage`.
#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    /// Share of the allowance used, as the server says it (0 to 100).
    pub percent: Option<f64>,
    /// When the meter resets, as the server wrote it (an ISO 8601 time, or a Unix time).
    pub resets_at: Option<String>,
}

/// The three meters of a Go workspace.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GoUsage {
    /// The rolling window (five hours).
    pub rolling: Option<Meter>,
    pub weekly: Option<Meter>,
    pub monthly: Option<Meter>,
}

fn meter(v: &Value) -> Option<Meter> {
    if !v.is_object() {
        return None;
    }
    let percent = match &v["percent"] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().trim_end_matches('%').parse().ok(),
        _ => None,
    };
    let resets_at = match &v["resetsAt"] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    (percent.is_some() || resets_at.is_some()).then_some(Meter { percent, resets_at })
}

/// Read a `GET /v1/usage` answer: `rolling`, `weekly` and `monthly`, each with `percent`
/// and `resetsAt`, at the top or under `usage` / `data`. Built from the documented shape
/// (not yet seen live); unknown fields are ignored and a missing meter is `None`.
#[must_use]
pub fn parse_usage(v: &Value) -> GoUsage {
    let at = ["usage", "data"]
        .iter()
        .map(|k| &v[*k])
        .find(|c| c.is_object() && (c.get("rolling").is_some() || c.get("weekly").is_some()))
        .unwrap_or(v);
    GoUsage {
        rolling: meter(&at["rolling"]),
        weekly: meter(&at["weekly"]),
        monthly: meter(&at["monthly"]),
    }
}

/// A reset time as "in 3h 12m" from `now`, when `resets_at` is a time this can read (ISO 8601
/// or Unix seconds / milliseconds).
fn relative(resets_at: &str, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(resets_at)
        .map(|t| t.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            let n: i64 = resets_at.parse().ok()?;
            // Milliseconds when it is too large to be seconds.
            let secs = if n > 100_000_000_000 { n / 1000 } else { n };
            chrono::DateTime::from_timestamp(secs, 0)
        })?;
    let mins = (at - now).num_minutes();
    if mins <= 0 {
        return Some("now".to_owned());
    }
    Some(match (mins / 1440, (mins % 1440) / 60, mins % 60) {
        (0, 0, m) => format!("in {m}m"),
        (0, h, m) => format!("in {h}h {m}m"),
        (d, h, _) => format!("in {d}d {h}h"),
    })
}

/// The meters as lines for the terminal:
/// `rolling (5 h)   37% used   resets 2026-12-17T05:00:00Z (in 3h 12m)`.
#[must_use]
pub fn format_usage(u: &GoUsage, now: chrono::DateTime<chrono::Utc>) -> String {
    let rows = [
        ("rolling (5 h)", &u.rolling),
        ("weekly", &u.weekly),
        ("monthly", &u.monthly),
    ];
    if rows.iter().all(|(_, m)| m.is_none()) {
        return "OpenCode Go reported no usage meters".to_owned();
    }
    let mut out = Vec::new();
    for (label, m) in rows {
        let line = match m {
            None => format!("{label:<14}  not reported"),
            Some(m) => {
                let used = m
                    .percent
                    .map_or_else(|| "? used".to_owned(), |p| format!("{}% used", price(p)));
                let reset = match &m.resets_at {
                    None => String::new(),
                    Some(r) => match relative(r, now) {
                        Some(rel) => format!("   resets {r} ({rel})"),
                        None => format!("   resets {r}"),
                    },
                };
                format!("{label:<14}  {used}{reset}")
            }
        };
        out.push(line);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::LlmClient as _;
    use chrono::TimeZone as _;

    /// Recorded from `GET https://opencode.ai/inference/go/v1/models` (no key) on
    /// 2026-12-17, cut to seven of its 37 entries (three Go chat models with prices, one of
    /// them with tiered prices, a free contributor, a decision model, an embedding model and
    /// a free one); every kept entry is verbatim.
    const MODELS: &str = include_str!("../../tests/fixtures/opencode-go/models.json");

    #[test]
    fn urls_hang_under_the_root() {
        assert_eq!(
            models_url(BASE_URL),
            "https://opencode.ai/inference/go/v1/models"
        );
        assert_eq!(
            usage_url("https://opencode.ai/inference/go/openai/v1/"),
            "https://opencode.ai/inference/go/v1/usage"
        );
        // A base that is not Go's own is its own root.
        assert_eq!(
            models_url("http://127.0.0.1:9/inference/go/openai/v1"),
            "http://127.0.0.1:9/inference/go/v1/models"
        );
        assert_eq!(
            models_url("http://127.0.0.1:9"),
            "http://127.0.0.1:9/v1/models"
        );
    }

    #[test]
    fn the_live_list_keeps_priced_chat_models_only() {
        let v: Value = serde_json::from_str(MODELS).unwrap();
        let all = parse_models(&v);
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            ["deepseek-v4.1-flash", "grok-4.7", "kimi-k3.1-pro"],
            "no free, decision or embedding model"
        );
        let k = all.iter().find(|m| m.id == "kimi-k3.1-pro").unwrap();
        assert_eq!(k.name, "Kimi K3.1 Pro");
        assert_eq!(k.context, 1_048_576);
        assert_eq!((k.input, k.output, k.cache_read), (2.0, 10.0, Some(0.2)));
        assert_eq!(
            k.describe(),
            "Kimi K3.1 Pro  1.0M ctx  $2 in / $10 out per 1M"
        );
        // The base tier of a model with price overrides.
        let g = all.iter().find(|m| m.id == "grok-4.7").unwrap();
        assert_eq!((g.input, g.output), (2.0, 6.0));
    }

    #[test]
    fn the_list_reader_ignores_what_it_does_not_know() {
        let v = serde_json::json!({"data": [
            {"id": "a", "future": {"x": 1}, "cost": {"text": {"input": {"price": 1}, "output": {"price": 2}}}},
            {"id": "b", "type": "chat", "go": {"monthly_usage": {"go": 1}}},
            {"nope": true},
        ], "next": "x"});
        let all = parse_models(&v);
        // `b` has no price at all: not a model a key is billed for here.
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].id.as_str(), all[0].context), ("a", 0));
        assert!(parse_models(&serde_json::json!({})).is_empty());
        assert!(parse_models(&serde_json::json!([1, 2])).is_empty());
    }

    #[test]
    fn the_static_table_has_the_default_model_and_no_duplicates() {
        let all = static_models();
        let k = all.iter().find(|m| m.id == DEFAULT_MODEL).unwrap();
        assert_eq!(k.context, 1_048_576);
        let mut ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
        assert_eq!(window_of("kimi-k3.1-pro"), Some(1_048_576));
        assert_eq!(window_of("not-a-model"), None);
        // Everything the reader keeps of the recording is in the table, with its numbers.
        let v: Value = serde_json::from_str(MODELS).unwrap();
        for live in parse_models(&v) {
            let s = all.iter().find(|m| m.id == live.id).unwrap();
            assert_eq!(
                *s, live,
                "static entry of {} differs from the recording",
                live.id
            );
        }
    }

    #[test]
    fn usage_meters_read_from_the_documented_shape() {
        let v = serde_json::json!({
            "rolling": {"percent": 37.5, "resetsAt": "2026-12-17T05:00:00Z", "extra": 1},
            "weekly": {"percent": 12, "resetsAt": "2026-12-21T00:00:00Z"},
            "monthly": {"percent": "3%", "resetsAt": 1798761600},
            "plan": "go"
        });
        let u = parse_usage(&v);
        assert_eq!(u.rolling.as_ref().unwrap().percent, Some(37.5));
        assert_eq!(u.monthly.as_ref().unwrap().percent, Some(3.0));
        assert_eq!(
            u.monthly.as_ref().unwrap().resets_at.as_deref(),
            Some("1798761600")
        );
        // The same under a wrapper.
        assert_eq!(parse_usage(&serde_json::json!({"usage": v.clone()})), u);
        assert_eq!(parse_usage(&serde_json::json!({"data": v})), u);
        // Missing meters and a missing field are fine.
        let u = parse_usage(&serde_json::json!({"weekly": {"percent": 1}}));
        assert!(u.rolling.is_none() && u.monthly.is_none());
        assert_eq!(u.weekly.unwrap().resets_at, None);
        assert_eq!(parse_usage(&serde_json::json!("x")), GoUsage::default());
    }

    #[test]
    fn usage_prints_percent_and_reset() {
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 17, 1, 48, 0)
            .unwrap();
        let u = parse_usage(&serde_json::json!({
            "rolling": {"percent": 37.5, "resetsAt": "2026-12-17T05:00:00Z"},
            "weekly": {"percent": 12, "resetsAt": "2026-12-20T01:48:00Z"},
            "monthly": {"percent": 3, "resetsAt": "soon"},
        }));
        assert_eq!(
            format_usage(&u, now),
            "rolling (5 h)   37.5% used   resets 2026-12-17T05:00:00Z (in 3h 12m)\n\
             weekly          12% used   resets 2026-12-20T01:48:00Z (in 3d 0h)\n\
             monthly         3% used   resets soon"
        );
        assert_eq!(
            format_usage(&GoUsage::default(), now),
            "OpenCode Go reported no usage meters"
        );
    }

    /// A loopback server answering every request with `status` and `body`; the number of
    /// requests it saw.
    async fn serve_list(
        status: u16,
        body: String,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                count.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("{url}/inference/go/openai/v1"), seen)
    }

    /// A list in the live shape: `kimi-k3.1-pro` with another window than the table's, and
    /// a model the table does not have.
    fn list_body() -> String {
        let entry = |id: &str, context: u64| {
            serde_json::json!({
                "id": id, "name": id, "type": "chat",
                "limit": {"context": context},
                "cost": {"text": {"input": {"price": 1}, "output": {"price": 2}}},
                "go": {"monthly_usage": {"go": 1}},
            })
        };
        serde_json::json!({"data": [
            entry("kimi-k3.1-pro", 777_000),
            entry("brand-new-model", 300_000),
            entry("no-window", 0),
        ]})
        .to_string()
    }

    fn go_client(
        base: &str,
        model: &str,
        provider: &str,
    ) -> std::sync::Arc<dyn crate::llm::LlmClient> {
        use crate::llm::openai_chat::{OpenAiChatClient, OpenAiChatConfig};
        let mut cfg = OpenAiChatConfig::new(base, model);
        cfg.provider = provider.to_owned();
        std::sync::Arc::new(OpenAiChatClient::new(cfg).unwrap())
    }

    #[tokio::test]
    async fn the_window_comes_from_the_live_list_then_the_static_table() {
        let (base, seen) = serve_list(200, list_body()).await;
        // Not read yet: the static table.
        assert_eq!(window(&base, "kimi-k3.1-pro"), Some(1_048_576));
        assert_eq!(window(&base, "brand-new-model"), None);
        let client = go_client(&base, "kimi-k3.1-pro", NAME);
        assert_eq!(client.context_window(), Some(1_048_576));

        assert_eq!(fetch_windows(&models_url(&base)).await, Ok(2));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(window(&base, "kimi-k3.1-pro"), Some(777_000));
        assert_eq!(client.context_window(), Some(777_000));
        assert_eq!(window(&base, "brand-new-model"), Some(300_000));
        // Not in the live list, or without a window there: the static table.
        assert_eq!(window(&base, "grok-4.7"), Some(500_000));
        assert_eq!(window(&base, "no-window"), None);
        // Another address keeps its own (here: none read, so the table).
        assert_eq!(
            window("http://127.0.0.1:1/x", "kimi-k3.1-pro"),
            Some(1_048_576)
        );
        // Other providers state no window, whatever the model is called.
        for other in ["openrouter", "openai-compatible", LEGACY_NAME] {
            assert_eq!(
                go_client(&base, "kimi-k3.1-pro", other).context_window(),
                None
            );
        }
        // Behind the client a session switches between: the current one's.
        let switch = crate::acp::llm::SwitchLlm::new(go_client(&base, "kimi-k3", NAME));
        assert_eq!(switch.context_window(), Some(1_048_576));
        switch.switch(go_client(&base, "grok-4.7", NAME));
        assert_eq!(switch.context_window(), Some(500_000));
        switch.switch(go_client(&base, "grok-4.7", "openrouter"));
        assert_eq!(switch.context_window(), None);
    }

    #[tokio::test]
    async fn a_list_that_cannot_be_read_leaves_the_static_table() {
        let (base, _) = serve_list(500, "boom".into()).await;
        assert!(fetch_windows(&models_url(&base)).await.is_err());
        let (empty, _) = serve_list(200, r#"{"data": []}"#.into()).await;
        assert!(fetch_windows(&models_url(&empty)).await.is_err());
        let (junk, _) = serve_list(200, "not json".into()).await;
        assert!(fetch_windows(&models_url(&junk)).await.is_err());
        // Nobody listening.
        assert!(fetch_windows("http://127.0.0.1:1/v1/models").await.is_err());
        for b in [&base, &empty, &junk] {
            assert_eq!(window(b, "kimi-k3.1-pro"), Some(1_048_576));
            assert_eq!(window(b, "gpt-6-luna"), Some(1_050_000));
        }
    }

    #[tokio::test]
    async fn the_list_is_read_once_per_address_in_the_background() {
        let (base, seen) = serve_list(200, list_body()).await;
        prefetch_windows(&base);
        prefetch_windows(&base);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while window(&base, "kimi-k3.1-pro") != Some(777_000) {
            assert!(
                std::time::Instant::now() < deadline,
                "the list was not read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        prefetch_windows(&base);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn without_a_runtime_nothing_is_read() {
        // No Tokio runtime: no read is started (and none is recorded as started).
        prefetch_windows("http://127.0.0.1:1/no-runtime");
        assert!(
            !PREFETCHED
                .lock()
                .unwrap()
                .contains(&models_url("http://127.0.0.1:1/no-runtime"))
        );
        assert_eq!(
            window("http://127.0.0.1:1/no-runtime", "kimi-k3"),
            Some(1_048_576)
        );
    }

    #[test]
    fn the_alias_notice_is_given_once() {
        let flag = AtomicBool::new(false);
        let n = take_notice(&flag).unwrap();
        assert!(
            n.contains("`opencode` is now `opencode-go`") && n.contains("openai-compatible"),
            "{n}"
        );
        assert_eq!(take_notice(&flag), None);
    }
}
