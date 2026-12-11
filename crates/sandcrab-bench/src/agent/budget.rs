//! The context budget (issue #25): the fixed prefix of an `acp --host-sandbox` session (system
//! prompt and tool definitions, resent with every model request) may not grow.
//!
//! The prefix is built in process by the agent's own code
//! (`sandcrab_agent::acp::prefix::host_sandbox_prefix`, built by the same function as what
//! `session/new` sends), with this bench's fake MCP server connected through the agent's own
//! MCP client (its tools go to the catalog; its server name reaches the prompt), and counted
//! like the bench counts a request ([`super::tokens`], `o200k_base`). The session's directory
//! is the one the bench uses on Linux, so the numbers are the report's
//! (`docs/bench/agent-baseline.md`).
//!
//! The accepted target is [`TARGET`] tokens at 0, 20 and 100 MCP tools (#21). Until a count
//! reaches it, the count may not pass its [`CEILINGS`] entry, today's measured value: the
//! ceiling is a ratchet. When the prefix shrinks by more than [`SLACK`] tokens the test fails
//! too and says what to lower the ceiling to, so the room gained cannot be spent again
//! unnoticed. Once a count is at or under the target, the target is its ceiling.
//!
//! A sandboxed session's prefix (`acp` on a Sandcrab sandbox, template `base`, network
//! `disabled`: `sandbox_prefix`) is measured too, at the same MCP tool counts, against
//! [`SANDBOX_CEILINGS`]: its system prompt has sandbox-only text (the sandbox's opening line,
//! the `/tmp` and `$HOME` notes, the template's browser) that a host-sandbox prefix leaves out.

/// MCP tool counts whose host-sandbox prefix is always measured, with or without a
/// [`CEILINGS`] entry: removing an entry once a count is at the target keeps it measured.
pub const MEASURED: [usize; 3] = [0, 20, 100];

/// The same for a sandboxed session's prefix ([`SANDBOX_CEILINGS`]): no MCP tools.
pub const SANDBOX_MEASURED: [usize; 3] = MEASURED;

/// Accepted target for the fixed prefix, in `o200k_base` tokens, at every MCP tool count
/// (owner, 2026-12-08, on #21).
pub const TARGET: u64 = 2_500;

/// Today's fixed prefix (`o200k_base` tokens) by MCP tool count, while above [`TARGET`]. Lower
/// an entry when the prefix shrinks (#26, #27); never raise one to make a change pass.
pub const CEILINGS: [(usize, u64); 0] = [];

/// The same for a sandboxed session's prefix (template `base`, network `disabled`).
/// Measured 2026-12-09 (#25 review), above [`TARGET`] like the host-sandbox counts.
pub const SANDBOX_CEILINGS: [(usize, u64); 0] = [];

/// Ceilings of the skill index in `o200k_base` tokens: one skill with a 100-character
/// description, ten with 150, and the largest index the 8 KiB cap allows.
const CEILING_ONE: u64 = 120;
const CEILING_TYPICAL: u64 = 620;
const CEILING_FULL: u64 = 1_900;

/// How far under its ceiling a count may fall before the ceiling has to be lowered.
pub const SLACK: u64 = 50;

/// Whether `tokens` at `mcp_tools` MCP tools keeps the budget of an `acp --host-sandbox`
/// session; else what to say.
pub fn verdict(mcp_tools: usize, tokens: u64) -> Result<(), String> {
    verdict_in(&CEILINGS, "CEILINGS", mcp_tools, tokens)
}

/// [`verdict`] for a sandboxed session's prefix ([`SANDBOX_CEILINGS`]).
pub fn sandbox_verdict(mcp_tools: usize, tokens: u64) -> Result<(), String> {
    verdict_in(&SANDBOX_CEILINGS, "SANDBOX_CEILINGS", mcp_tools, tokens)
}

fn verdict_in(
    table: &[(usize, u64)],
    name: &str,
    mcp_tools: usize,
    tokens: u64,
) -> Result<(), String> {
    let recorded = table
        .iter()
        .find(|(n, _)| *n == mcp_tools)
        .map_or(TARGET, |(_, c)| *c);
    let ceiling = recorded.max(TARGET);
    if tokens > ceiling {
        return Err(format!(
            "the fixed prefix with {mcp_tools} MCP tools is {tokens} tokens, over its ceiling \
             of {ceiling} (accepted target {TARGET}). Make the prompt or tool descriptions \
             shorter; do not raise the ceiling."
        ));
    }
    if recorded > TARGET && tokens + SLACK < recorded {
        let lower = tokens.max(TARGET);
        return Err(format!(
            "the fixed prefix with {mcp_tools} MCP tools is down to {tokens} tokens: lower its \
             entry in {name} from {recorded} to {lower} (crates/sandcrab-bench/src/agent/\
             budget.rs), so the room gained is kept."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::path::PathBuf;
    use std::time::Duration;

    use sandcrab_agent::acp::prefix::{Prefix, host_sandbox_prefix, sandbox_prefix};
    use sandcrab_agent::acp::server::{DirSpec, SessionDirs};
    use sandcrab_agent::mcp::{HttpServer, McpTools};
    use serde_json::{Value, json};

    use super::super::{WORK_DIR_NAME, mcp, tokens};
    use super::*;

    /// The directories of the bench's prefix session on Linux.
    fn dirs(mcp_tools: usize) -> SessionDirs {
        let work = DirSpec {
            path: PathBuf::from("/tmp")
                .join(WORK_DIR_NAME)
                .join(format!("prefix-{mcp_tools}"))
                .join("work"),
            read_only: false,
        };
        SessionDirs {
            cwd: work.path.clone(),
            all: vec![work.clone()],
            mounts: vec![work],
        }
    }

    /// The prefix with `n` of the bench's MCP tools, as the agent's MCP client offers them.
    async fn prefix(n: usize) -> Prefix {
        if n == 0 {
            return host_sandbox_prefix(&dirs(0), &[]);
        }
        let server = mcp::start(n).expect("start the fake MCP server");
        let entry = HttpServer::from_acp(&mcp::session_entry(&server)).expect("an MCP entry");
        let tools = McpTools::connect(&[entry], Duration::from_secs(20))
            .await
            .expect("list the fake MCP server's tools");
        assert_eq!(tools.definitions().len(), n);
        let p = host_sandbox_prefix(&dirs(0), &tools.server_names());
        tools.close().await;
        p
    }

    fn counted(p: &Prefix) -> tokens::Counted {
        let body = json!({"system": p.system, "tools": p.tools, "messages": []});
        tokens::Counted::of(&body, 0)
    }

    /// Every part of the prefix in tokens, the largest first.
    fn breakdown(p: &Prefix) -> String {
        let mut parts: Vec<(u64, String)> = p
            .parts()
            .into_iter()
            .map(|x| (tokens::count(&x.text), x.name))
            .collect();
        parts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut s = String::from("o200k_base tokens by part (parts counted alone):\n");
        for (t, name) in parts {
            let _ = writeln!(s, "  {t:>6}  {name}");
        }
        s
    }

    /// The skill index (#38) is a block of the first user message, not part of the fixed
    /// prefix, and it costs tokens only when there are skills. Its size is bounded: the
    /// ceilings are what an index of one skill, of a typical set, and of the largest the cap
    /// allows measured in `o200k_base` tokens on 2026-12-11.
    #[test]
    fn the_skill_index_is_bounded_and_costs_nothing_without_skills() {
        use sandcrab_agent::skills::{MAX_DESCRIPTION_CHARS, Skill, Skills};
        let of = |n: usize, chars: usize| Skills {
            skills: (0..n)
                .map(|i| Skill {
                    name: format!("skill-{i}"),
                    description: "Describe when to use this skill. ".repeat(20)[..chars].to_owned(),
                    path: format!("/work/app/.agents/skills/skill-{i}/SKILL.md"),
                })
                .collect(),
            skipped: Vec::new(),
        };
        assert_eq!(Skills::default().render(), None);
        let cost = |s: &Skills| tokens::count(&s.render().unwrap());
        let (one, typical, full) = (
            cost(&of(1, 100)),
            cost(&of(10, 150)),
            cost(&of(500, MAX_DESCRIPTION_CHARS)),
        );
        eprintln!("skill index: 1 skill {one} tokens, 10 skills {typical}, capped {full}");
        assert!(one <= CEILING_ONE, "one skill: {one} tokens");
        assert!(typical <= CEILING_TYPICAL, "ten skills: {typical} tokens");
        assert!(full <= CEILING_FULL, "capped index: {full} tokens");
    }

    #[tokio::test]
    async fn the_fixed_prefix_keeps_its_budget() {
        let mut failures = Vec::new();
        let base = prefix(0).await;
        for n in MEASURED {
            let p = prefix(n).await;
            assert_eq!(p.tools, base.tools);
            assert_eq!(p.tools.len(), 11);
            assert_eq!(counted(&p).prefix_tokens(), counted(&base).prefix_tokens());
            let c = counted(&p);
            let tokens = c.prefix_tokens();
            eprintln!(
                "fixed prefix, {n} MCP tools: {tokens} tokens (system {}, tools {} in {} \
                 definitions)",
                c.system_tokens, c.tools_tokens, c.tools
            );
            if let Err(why) = verdict(n, tokens) {
                failures.push(format!("{why}\n{}", breakdown(&p)));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[tokio::test]
    async fn a_sandboxed_prefix_keeps_its_budget() {
        let mut failures = Vec::new();
        for n in SANDBOX_MEASURED {
            let server = mcp::start(n).expect("fake server");
            let entry = HttpServer::from_acp(&mcp::session_entry(&server)).unwrap();
            let tools = McpTools::connect(&[entry], Duration::from_secs(20))
                .await
                .unwrap();
            assert_eq!(tools.definitions().len(), n);
            let p = sandbox_prefix("base", "disabled", &dirs(0), &tools.server_names());
            tools.close().await;
            let c = counted(&p);
            let tokens = c.prefix_tokens();
            eprintln!(
                "sandboxed prefix (base, network disabled): {tokens} tokens (system {}, tools {})",
                c.system_tokens, c.tools_tokens
            );
            if let Err(why) = sandbox_verdict(n, tokens) {
                failures.push(format!("{why}\n{}", breakdown(&p)));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn host_ownership_adds_no_prefix_tokens() {
        use sandcrab_agent::{
            acp::prefix::host_owned_prefix,
            host_mode::{HostFeature, HostOwned},
        };
        let dirs = dirs(0);
        let host = host_sandbox_prefix(&dirs, &[]);
        let all = host_owned_prefix(HostOwned::all(), &dirs, &[]);
        assert_eq!(all, host);
        let sandbox = sandbox_prefix("base", "disabled", &dirs, &[]);
        let browser = host_owned_prefix(HostOwned::NONE.with(HostFeature::Browser), &dirs, &[]);
        assert!(!browser.system.contains("No headless browser"));
        assert!(browser.system.contains("PNG/JPEG"));
        assert!(counted(&browser).prefix_tokens() < counted(&sandbox).prefix_tokens());
    }

    /// Zero leak, feature by feature: handing any one feature other than `isolation` to the
    /// host never adds bytes or tokens to the prefix, from either starting point (a
    /// sandboxed session, a host-sandbox one). Every feature the agent knows is checked,
    /// so one added later is covered without editing this test.
    #[test]
    fn no_host_owned_feature_grows_the_prefix() {
        use sandcrab_agent::{acp::prefix::host_owned_prefix, host_mode::HostOwned};
        let dirs = dirs(0);
        let features: Vec<&str> = HostOwned::all()
            .names()
            .into_iter()
            .filter(|name| *name != "isolation")
            .collect();
        assert!(!features.is_empty());
        let size = |owned: HostOwned| {
            let p = host_owned_prefix(owned, &dirs, &[]);
            (p.bytes(), counted(&p).prefix_tokens(), p)
        };
        let mut failures = Vec::new();
        let mut check = |owned: HostOwned, against: HostOwned| {
            let (bytes, tokens, p) = size(owned);
            let (was_bytes, was_tokens, _) = size(against);
            if bytes > was_bytes || tokens > was_tokens {
                failures.push(format!(
                    "{:?}: {bytes} bytes / {tokens} tokens, more than {was_bytes} bytes / \
                     {was_tokens} tokens with {:?}\n{}",
                    owned.names(),
                    against.names(),
                    breakdown(&p)
                ));
            }
        };
        for base in [HostOwned::NONE, HostOwned::HOST_SANDBOX] {
            // Each feature alone, then the features added one at a time.
            let mut so_far = base;
            for name in &features {
                let feature = HostOwned::parse_names([*name]).expect("a known feature");
                check(base.union(feature), base);
                check(so_far.union(feature), so_far);
                so_far = so_far.union(feature);
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn the_sandboxed_prefix_has_the_sandbox_only_text() {
        let host = host_sandbox_prefix(&dirs(0), &[]);
        let sandboxed = sandbox_prefix("base", "disabled", &dirs(0), &[]);
        assert_ne!(host.system, sandboxed.system);
        assert_eq!(
            host.tools, sandboxed.tools,
            "the tools are the same in both places"
        );
    }

    #[tokio::test]
    async fn the_prefix_is_counted_like_a_request() {
        let p = prefix(20).await;
        let c = counted(&p);
        assert_eq!(c.tools, p.tools.len() as u64);
        assert_eq!(c.system_tokens, tokens::count(&p.system));
        assert_eq!(
            c.tools_tokens,
            tokens::count_json(&Value::Array(p.tools.clone()))
        );
        // The agent sends `system` as one text block; it is counted the same.
        let as_sent = json!({
            "system": [{"type": "text", "text": p.system, "cache_control": {"type": "ephemeral"}}],
            "tools": p.tools,
            "messages": [],
        });
        assert_eq!(
            tokens::Counted::of(&as_sent, 0).prefix_tokens(),
            c.prefix_tokens()
        );
        assert_eq!(p.bytes() as u64, c.system_bytes + c.tools_bytes);
    }

    #[test]
    fn a_larger_tool_description_is_refused() {
        let mut p = host_sandbox_prefix(&dirs(0), &[]);
        let base = counted(&p).prefix_tokens();
        assert!(verdict(0, base).is_ok(), "{:?}", verdict(0, base));
        let d = p.tools[0]["description"].as_str().unwrap().to_owned();
        p.tools[0]["description"] =
            Value::String(format!("{d} {}", "large description ".repeat(2500)));
        let grown = counted(&p).prefix_tokens();
        assert!(grown > base);
        let why = verdict(0, grown).unwrap_err();
        assert!(why.contains("over its ceiling"), "{why}");
    }

    #[test]
    fn the_ceiling_is_a_ratchet_down_to_the_target() {
        let n = 0;
        let ceiling = TARGET + 500;
        let verdict = |n, t| verdict_in(&[(0, ceiling)], "CEILINGS", n, t);
        assert!(verdict(n, ceiling).is_ok());
        assert!(verdict(n, ceiling - SLACK).is_ok());
        assert!(
            verdict(n, ceiling + 1)
                .unwrap_err()
                .contains("over its ceiling")
        );
        let why = verdict(n, ceiling - SLACK - 1).unwrap_err();
        assert!(
            why.contains(&format!("from {ceiling} to {}", ceiling - SLACK - 1)),
            "{why}"
        );
        // Far under: lowered to the target, never below it.
        assert!(
            verdict(n, 100)
                .unwrap_err()
                .contains(&format!("to {TARGET}"))
        );
        // A count without a recorded ceiling has the target as its ceiling.
        assert!(verdict(7, TARGET).is_ok());
        assert!(verdict(7, TARGET + 1).is_err());
        for (_, c) in CEILINGS.iter().chain(SANDBOX_CEILINGS.iter()) {
            assert!(
                *c > TARGET,
                "a ceiling at or under the target is the target: remove it"
            );
        }
    }

    #[test]
    fn every_ceiling_is_for_a_measured_count() {
        // A ceiling for a count the tests never build would check nothing.
        for (n, _) in CEILINGS {
            assert!(MEASURED.contains(&n), "CEILINGS has {n}, MEASURED does not");
        }
        for (n, _) in SANDBOX_CEILINGS {
            assert!(
                SANDBOX_MEASURED.contains(&n),
                "SANDBOX_CEILINGS has {n}, SANDBOX_MEASURED does not"
            );
        }
    }
}
