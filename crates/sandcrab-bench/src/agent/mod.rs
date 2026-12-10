//! `sandcrab-bench agent`: context and resource baselines of `sandcrab-agent` (issue #21;
//! named `crabagent` before 0.4.0).
//!
//! The agent under test is the real binary, run as `sandcrab-agent acp --host-sandbox` (tools in
//! its own process: no backend, the same on Linux and macOS), against a fake Anthropic model
//! and a fake MCP server on loopback. Tokens are counted locally ([`tokens::TOKENIZER`]); no
//! provider is called and nothing is spent. See `docs/bench/agent-baseline.md`.

mod acp;
#[cfg(test)]
mod budget;
mod http;
mod mcp;
mod model;
mod proc;
mod script;
mod tokens;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::Args;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use self::acp::{Agent, Place};
use self::model::{Logged, Model};
use self::proc::Rss;
use self::script::Script;

/// The scratch directory's name under `--work-dir` (or the temp dir); removed before and
/// after a run.
const WORK_DIR_NAME: &str = "sandcrab-agent-bench";

/// Results format of `sandcrab-bench agent`.
pub const SCHEMA: &str = "sandcrab-bench.agent/1";

#[derive(Debug, Args)]
pub struct AgentArgs {
    /// The agent binary to measure (default: <target dir>/release/sandcrab-agent, target dir
    /// $CARGO_TARGET_DIR or target/). Any release's works, a 0.3.x `crabagent` too.
    #[arg(long, alias = "crabagent", env = "SANDCRAB_BENCH_AGENT")]
    agent: Option<PathBuf>,
    /// Fake MCP tool counts to measure the fixed prefix with.
    #[arg(long, value_delimiter = ',', default_value = "0,20,100")]
    mcp_tools: Vec<usize>,
    /// Prompts in the long session (resident memory is read after the last).
    #[arg(long, default_value_t = 50)]
    long_turns: usize,
    /// Process starts timed (each: `--version`, and `acp` to `initialize` and `session/new`).
    #[arg(long, default_value_t = 20)]
    start_runs: usize,
    /// Wait before each resident memory sample, milliseconds.
    #[arg(long, default_value_t = 2000)]
    settle_ms: u64,
    /// Output directory for `<UTC>-<host>.json`.
    #[arg(long, default_value = "docs/bench/agent")]
    out: PathBuf,
    /// Print the tables only; write no results file.
    #[arg(long)]
    no_write: bool,
    /// Host label for the file name and the results (default: the OS and architecture).
    #[arg(long)]
    host_label: Option<String>,
    /// Scratch dir for the agent's directories (default: a temp dir).
    #[arg(long)]
    work_dir: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct AgentResults {
    pub schema: &'static str,
    pub started_at: String,
    #[serde(skip)]
    pub started_at_compact: String,
    pub host: Host,
    /// The key of schema `/1`, kept: results stay comparable across the rename (#23).
    #[serde(rename = "crabagent")]
    pub agent: Binary,
    pub tokenizer: &'static str,
    /// The model named in the agent's requests (its default; the fake model answers any).
    pub model: String,
    pub config: Config,
    /// System prompt and tool definitions, per MCP tool count.
    pub prefix: Vec<Prefix>,
    /// Each built-in tool definition, as sent.
    pub builtin_tools: Vec<Cost>,
    /// One generated MCP tool definition, as sent (mean over the largest MCP run).
    pub mcp_tool_mean: Option<Cost>,
    pub tasks: Vec<Task>,
    pub memory: Memory,
    pub start: Start,
}

#[derive(Debug, Serialize)]
pub struct Host {
    pub label: String,
    pub os: &'static str,
    pub arch: &'static str,
    pub cpus: usize,
}

#[derive(Debug, Serialize)]
pub struct Binary {
    /// File name only (no host path).
    pub file: String,
    pub version: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Config {
    pub mcp_tools: Vec<usize>,
    pub long_turns: usize,
    pub start_runs: usize,
    pub settle_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Cost {
    pub name: String,
    pub bytes: u64,
    pub tokens: u64,
}

#[derive(Debug, Serialize)]
pub struct Prefix {
    pub mcp_tools: usize,
    pub system_bytes: u64,
    pub system_tokens: u64,
    pub tools: u64,
    pub tools_bytes: u64,
    pub tools_tokens: u64,
    pub bytes: u64,
    pub tokens: u64,
    /// The whole first request of a session (prefix plus a one-line prompt).
    pub first_request_tokens: u64,
}

#[derive(Debug, Serialize)]
pub struct ToolResult {
    pub call: String,
    pub tool: String,
    pub bytes: u64,
    pub tokens: u64,
}

#[derive(Debug, Serialize)]
pub struct Task {
    pub name: &'static str,
    pub prompts: usize,
    pub tool_calls: usize,
    pub requests: usize,
    /// Compaction (summary) requests among them.
    pub summary_requests: usize,
    /// Input tokens of every request, summed: what is sent with no prompt cache.
    pub tokens_sent: u64,
    /// Of those, the tokens identical to the previous request's start (what a prompt cache
    /// could serve; an estimate).
    pub tokens_cached_est: u64,
    /// The model's own output (scripted, so the same for every agent build).
    pub tokens_out: u64,
    pub peak_request_tokens: u64,
    pub last_request_tokens: u64,
    pub largest_result: Option<ToolResult>,
    /// Every tool result as sent (tasks of at most 10 calls).
    pub results: Vec<ToolResult>,
}

#[derive(Debug, Serialize)]
pub struct Memory {
    pub method: &'static str,
    /// After `session/new`, before any prompt.
    pub idle: Rss,
    /// The same process after the long session's last prompt.
    pub after_turns: Rss,
    pub turns: usize,
}

#[derive(Debug, Serialize)]
pub struct Timing {
    pub n: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct Start {
    /// `<agent> --version`, start to exit.
    pub version: Timing,
    /// `<agent> acp --host-sandbox`, start to the `initialize` answer.
    pub initialize: Timing,
    /// Start to the `session/new` answer (no MCP server).
    pub session_ready: Timing,
}

/// `<target dir>/release/sandcrab-agent`.
fn default_bin() -> PathBuf {
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| PathBuf::from("target"), PathBuf::from);
    target.join("release").join("sandcrab-agent")
}

pub fn run(a: AgentArgs) -> anyhow::Result<()> {
    let bin = a.agent.clone().unwrap_or_else(default_bin);
    let bin = std::fs::canonicalize(&bin)
        .with_context(|| format!("agent binary {} (build it, or pass --agent)", bin.display()))?;
    // A fixed name, not a random one: the session directory's path is in the system prompt
    // and in tool output, so a random name would move the token counts between runs.
    let root = a
        .work_dir
        .clone()
        .unwrap_or_else(std::env::temp_dir)
        .join(WORK_DIR_NAME);
    if root.exists() {
        std::fs::remove_dir_all(&root)
            .with_context(|| format!("remove the previous run's {}", root.display()))?;
    }
    std::fs::create_dir_all(&root)?;
    let measured = measure(&a, &bin, &root);
    let _ = std::fs::remove_dir_all(&root);
    let results = measured?;
    print!("{}", render(&results));
    if !a.no_write {
        std::fs::create_dir_all(&a.out)?;
        let file = a.out.join(format!(
            "{}-{}.json",
            results.started_at_compact, results.host.label
        ));
        std::fs::write(&file, serde_json::to_string_pretty(&results)? + "\n")?;
        eprintln!("wrote {}", file.display());
    }
    Ok(())
}

fn measure(a: &AgentArgs, bin: &Path, root: &Path) -> anyhow::Result<AgentResults> {
    let started_at = chrono::Utc::now();
    let label = a
        .host_label
        .clone()
        .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
    let settle = Duration::from_millis(a.settle_ms);

    eprintln!("agent bench: {}", bin.display());
    let agent_bin = binary(bin)?;
    let mut prefix = Vec::new();
    let (mut builtin_tools, mut mcp_tool_mean, mut model_name) = (Vec::new(), None, String::new());
    {
        let mut counts = a.mcp_tools.clone();
        counts.sort_unstable();
        counts.dedup();
        let mut builtin = None;
        let mut catalog_prefix = None;
        for n in counts {
            eprintln!("  prefix with {n} MCP tools");
            let (p, body) = measure_prefix(bin, &root.join(format!("prefix-{n}")), n)?;
            let tools = body["tools"].as_array().cloned().unwrap_or_default();
            if n == 0 {
                builtin_tools = tools.iter().map(cost_of).collect();
                model_name = body["model"].as_str().unwrap_or_default().to_owned();
            }
            // Older binaries expose MCP definitions directly. Catalog sessions
            // advertise the same definitions at every MCP tool count.
            if tools.iter().any(|t| t["name"] == "tool_search") {
                if tools.len() != 11
                    || catalog_prefix.get_or_insert_with(|| tools.clone()) != &tools
                {
                    bail!("catalog definitions changed at {n} MCP tools");
                }
                prefix.push(p);
                continue;
            }
            let base = *builtin.get_or_insert(p.tools - n as u64);
            if p.tools != base + n as u64 {
                bail!(
                    "{} tools with {n} MCP tools, expected {}",
                    p.tools,
                    base + n as u64
                );
            }
            if n > 0 {
                let mcp: Vec<Cost> = tools.iter().skip(base as usize).map(cost_of).collect();
                mcp_tool_mean = Some(Cost {
                    name: format!("mean of {n}"),
                    bytes: mcp.iter().map(|c| c.bytes).sum::<u64>() / n as u64,
                    tokens: mcp.iter().map(|c| c.tokens).sum::<u64>() / n as u64,
                });
            }
            prefix.push(p);
        }
    }

    let mut tasks = Vec::new();
    for s in [script::typical(), script::large_output()] {
        eprintln!("  task {}", s.name);
        let place = fixture_place(&root.join(s.name))?;
        let model = Model::start(s.clone())?;
        let mut agent = Agent::spawn(acp::command(bin, &place, &model.url))?;
        agent.initialize()?;
        let sid = agent.new_session(&place.work, Vec::new())?;
        for t in &s.turns {
            agent.prompt(&sid, &t.prompt)?;
        }
        agent.close()?;
        if s.name == "typical" {
            let fixed = std::fs::read_to_string(place.work.join("src/parser.rs"))?;
            if !fixed.contains("value: value.trim()") {
                bail!("the typical task's edit did not reach the file: the tools did not run");
            }
        }
        tasks.push(task_of(&s, &model.log()));
    }

    eprintln!("  task long-session ({} prompts)", a.long_turns);
    let s = script::long_session(a.long_turns);
    let place = fixture_place(&root.join(s.name))?;
    let model = Model::start(s.clone())?;
    let mut agent = Agent::spawn(acp::command(bin, &place, &model.url))?;
    agent.initialize()?;
    let sid = agent.new_session(&place.work, Vec::new())?;
    std::thread::sleep(settle);
    let idle = proc::rss(agent.pid())?;
    for t in &s.turns {
        agent.prompt(&sid, &t.prompt)?;
    }
    std::thread::sleep(settle);
    let after_turns = proc::rss(agent.pid())?;
    agent.close()?;
    tasks.push(task_of(&s, &model.log()));

    eprintln!("  process start x{}", a.start_runs);
    let start = measure_start(bin, &root.join("start"), a.start_runs)?;

    Ok(AgentResults {
        schema: SCHEMA,
        started_at: started_at.to_rfc3339(),
        started_at_compact: started_at.format("%Y%m%dT%H%M%SZ").to_string(),
        host: Host {
            label: label.clone(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            cpus: std::thread::available_parallelism().map_or(0, usize::from),
        },
        agent: agent_bin,
        tokenizer: tokens::TOKENIZER,
        model: model_name,
        config: Config {
            mcp_tools: a.mcp_tools.clone(),
            long_turns: a.long_turns,
            start_runs: a.start_runs,
            settle_ms: a.settle_ms,
        },
        prefix,
        builtin_tools,
        mcp_tool_mean,
        tasks,
        memory: Memory {
            method: proc::method(),
            idle,
            after_turns,
            turns: a.long_turns,
        },
        start,
    })
}

fn binary(bin: &Path) -> anyhow::Result<Binary> {
    let bytes = std::fs::read(bin)?;
    let out = Command::new(bin).arg("--version").output()?;
    Ok(Binary {
        file: bin
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default(),
        version: String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        bytes: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    })
}

fn cost_of(tool: &Value) -> Cost {
    let json = tool.to_string();
    Cost {
        name: tool["name"].as_str().unwrap_or_default().to_owned(),
        bytes: json.len() as u64,
        tokens: tokens::count(&json),
    }
}

fn fixture_place(root: &Path) -> anyhow::Result<Place> {
    let place = Place::new(root)?;
    script::write_fixtures(&place.work)?;
    Ok(place)
}

/// One session with `mcp_tools` MCP tools and a one-line prompt: the first request's prefix.
fn measure_prefix(bin: &Path, root: &Path, mcp_tools: usize) -> anyhow::Result<(Prefix, Value)> {
    let place = Place::new(root)?;
    let s = script::hello();
    let model = Model::start(s.clone())?;
    let mcp = if mcp_tools > 0 {
        vec![mcp::session_entry(&mcp::start(mcp_tools)?)]
    } else {
        Vec::new()
    };
    let mut agent = Agent::spawn(acp::command(bin, &place, &model.url))?;
    agent.initialize()?;
    let sid = agent.new_session(&place.work, mcp)?;
    agent.prompt(&sid, &s.turns[0].prompt)?;
    agent.close()?;
    let (log, body) = (
        model.log(),
        model.first_body().context("no request reached the model")?,
    );
    let c = &log[0].counted;
    Ok((
        Prefix {
            mcp_tools,
            system_bytes: c.system_bytes,
            system_tokens: c.system_tokens,
            tools: c.tools,
            tools_bytes: c.tools_bytes,
            tools_tokens: c.tools_tokens,
            bytes: c.system_bytes + c.tools_bytes,
            tokens: c.prefix_tokens(),
            first_request_tokens: c.total(),
        },
        body,
    ))
}

fn task_of(s: &Script, log: &[Logged]) -> Task {
    let tool_of = |id: &str| -> String {
        s.turns
            .iter()
            .enumerate()
            .flat_map(|(n, t)| t.calls.iter().enumerate().map(move |(k, c)| (n, k, c)))
            .find(|(n, k, _)| script::call_id(*n, *k) == id)
            .map_or_else(|| "?".to_owned(), |(_, _, c)| c.tool.to_owned())
    };
    let results: Vec<ToolResult> = log
        .iter()
        .flat_map(|l| &l.new_results)
        .map(|r| ToolResult {
            call: r.id.clone(),
            tool: tool_of(&r.id),
            bytes: r.bytes,
            tokens: r.tokens,
        })
        .collect();
    let largest = results.iter().max_by_key(|r| r.tokens).map(|r| ToolResult {
        call: r.call.clone(),
        tool: r.tool.clone(),
        bytes: r.bytes,
        tokens: r.tokens,
    });
    Task {
        name: s.name,
        prompts: s.turns.len(),
        tool_calls: s.turns.iter().map(|t| t.calls.len()).sum(),
        requests: log.len(),
        summary_requests: log.iter().filter(|l| l.summary).count(),
        tokens_sent: log.iter().map(|l| l.counted.total()).sum(),
        tokens_cached_est: log.iter().map(|l| l.cached).sum(),
        tokens_out: log.iter().map(|l| l.output_tokens).sum(),
        peak_request_tokens: log.iter().map(|l| l.counted.total()).max().unwrap_or(0),
        last_request_tokens: log.last().map_or(0, |l| l.counted.total()),
        largest_result: largest,
        results: if results.len() <= 10 {
            results
        } else {
            Vec::new()
        },
    }
}

fn timing(mut ms: Vec<f64>) -> Timing {
    ms.sort_by(f64::total_cmp);
    let q = |p: f64| {
        if ms.is_empty() {
            0.0
        } else {
            crate::stats::percentile(&ms, p)
        }
    };
    Timing {
        n: ms.len(),
        min_ms: q(0.0),
        p50_ms: q(0.5),
        p95_ms: q(0.95),
        max_ms: q(1.0),
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn measure_start(bin: &Path, root: &Path, runs: usize) -> anyhow::Result<Start> {
    let place = Place::new(root)?;
    let model = Model::start(script::hello())?;
    let (mut version, mut init, mut ready) = (Vec::new(), Vec::new(), Vec::new());
    // One unmeasured start of each, so that every measured one finds the binary in the
    // page cache.
    for i in 0..=runs {
        let t = Instant::now();
        let out = Command::new(bin).arg("--version").output()?;
        let v = t.elapsed();
        if !out.status.success() {
            bail!("{} --version failed", bin.display());
        }
        let t = Instant::now();
        let mut agent = Agent::spawn(acp::command(bin, &place, &model.url))?;
        agent.initialize()?;
        let i_done = t.elapsed();
        agent.new_session(&place.work, Vec::new())?;
        let s_done = t.elapsed();
        agent.close()?;
        if i > 0 {
            version.push(ms(v));
            init.push(ms(i_done));
            ready.push(ms(s_done));
        }
    }
    Ok(Start {
        version: timing(version),
        initialize: timing(init),
        session_ready: timing(ready),
    })
}

fn kib(b: u64) -> String {
    format!("{:.1} KiB", b as f64 / 1024.0)
}

fn mib_k(k: u64) -> String {
    format!("{:.1} MiB", k as f64 / 1024.0)
}

/// The results as Markdown tables (what `docs/bench/agent-baseline.md` quotes).
#[must_use]
pub fn render(r: &AgentResults) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "{} ({}, {}), host {} ({} {}, {} CPUs), model `{}`\ntokens: {}\n",
        r.agent.version,
        kib(r.agent.bytes),
        &r.agent.sha256[..12],
        r.host.label,
        r.host.os,
        r.host.arch,
        r.host.cpus,
        r.model,
        r.tokenizer
    );
    s.push_str(
        "| MCP tools | tools | system prompt | tool definitions | fixed prefix | first request |\n",
    );
    s.push_str("|---:|---:|---:|---:|---:|---:|\n");
    for p in &r.prefix {
        let _ = writeln!(
            s,
            "| {} | {} | {} / {} tok | {} / {} tok | {} / **{} tok** | {} tok |",
            p.mcp_tools,
            p.tools,
            kib(p.system_bytes),
            p.system_tokens,
            kib(p.tools_bytes),
            p.tools_tokens,
            kib(p.bytes),
            p.tokens,
            p.first_request_tokens
        );
    }
    s.push_str("\n| built-in tool | bytes | tokens |\n|---|---:|---:|\n");
    let mut tools = r.builtin_tools.clone();
    tools.sort_by_key(|t| std::cmp::Reverse(t.tokens));
    for t in &tools {
        let _ = writeln!(s, "| `{}` | {} | {} |", t.name, t.bytes, t.tokens);
    }
    if let Some(m) = &r.mcp_tool_mean {
        let _ = writeln!(
            s,
            "| one MCP tool ({}) | {} | {} |",
            m.name, m.bytes, m.tokens
        );
    }
    s.push_str(
        "\n| task | prompts | tool calls | requests | summary calls | tokens sent | cacheable (est.) | peak request | largest tool result |\n\
         |---|---:|---:|---:|---:|---:|---:|---:|---|\n",
    );
    for t in &r.tasks {
        let largest = t.largest_result.as_ref().map_or_else(
            || "-".to_owned(),
            |l| format!("`{}` {} / {} tok", l.tool, kib(l.bytes), l.tokens),
        );
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | **{}** | {} | {} | {} |",
            t.name,
            t.prompts,
            t.tool_calls,
            t.requests,
            t.summary_requests,
            t.tokens_sent,
            t.tokens_cached_est,
            t.peak_request_tokens,
            largest
        );
    }
    let m = &r.memory;
    let _ = writeln!(
        s,
        "\nresident memory ({}): idle {}, after {} turns {}{}",
        m.method,
        mib_k(m.idle.rss_kib),
        m.turns,
        mib_k(m.after_turns.rss_kib),
        m.after_turns
            .peak_kib
            .map_or_else(String::new, |p| format!(" (peak {})", mib_k(p)))
    );
    let t = |x: &Timing| format!("p50 {:.1} ms, p95 {:.1} ms (n={})", x.p50_ms, x.p95_ms, x.n);
    let _ = writeln!(
        s,
        "start: --version {}; to initialize {}; to session/new {}\nbinary: {} bytes ({})",
        t(&r.start.version),
        t(&r.start.initialize),
        t(&r.start.session_ready),
        r.agent.bytes,
        mib_k(r.agent.bytes / 1024)
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole bench against a real binary: `SANDCRAB_BENCH_AGENT=<binary> cargo test
    /// -p sandcrab-bench -- --ignored measures_a_real_agent`.
    #[test]
    #[ignore = "needs an agent binary in SANDCRAB_BENCH_AGENT"]
    fn measures_a_real_agent() {
        let bin = PathBuf::from(std::env::var_os("SANDCRAB_BENCH_AGENT").unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let a = AgentArgs {
            agent: Some(bin.clone()),
            mcp_tools: vec![0, 20],
            long_turns: 50,
            start_runs: 2,
            settle_ms: 100,
            out: tmp.path().join("out"),
            no_write: true,
            host_label: Some("test".into()),
            work_dir: None,
        };
        let root = tmp.path().join(WORK_DIR_NAME);
        std::fs::create_dir_all(&root).unwrap();
        let r = measure(&a, &bin, &root).unwrap();
        let (p0, p20) = (&r.prefix[0], &r.prefix[1]);
        assert_eq!(p0.tools, 11);
        assert_eq!(p20.tools, p0.tools);
        assert_eq!(p20.tokens, p0.tokens);
        assert_eq!(r.builtin_tools.len() as u64, p0.tools);
        let task = |n: &str| r.tasks.iter().find(|t| t.name == n).unwrap();
        assert_eq!(task("typical").requests, 6);
        assert_eq!(task("large-output").requests, 5);
        let long = task("long-session");
        assert!(
            long.tokens_sent <= 5_000_000,
            "50 prompts sent {} tokens",
            long.tokens_sent
        );
        let uncached = long.tokens_sent - long.tokens_cached_est;
        assert!(
            (1..=545_000).contains(&uncached),
            "{uncached} uncached tokens"
        );
        for name in ["typical", "large-output"] {
            assert!(
                task(name).tokens_sent <= 150_000,
                "{name} exceeded 150k tokens"
            );
        }
        assert!(r.memory.idle.rss_kib > 0 && r.memory.after_turns.rss_kib > 0);
        assert_eq!(r.start.session_ready.n, 2);
        let table = render(&r);
        assert!(table.contains("| long-session | 50 | 50 |"), "{table}");
    }
}
