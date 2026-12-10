//! The fixed prefix of a session: the system prompt and the tool definitions that start
//! every model request of the session, built here and only here. `session/new` sends what
//! [`session_prefix`] builds, `sandcrab-agent --context-report` prints it part by part
//! ([`report`]), and the context budget test (`sandcrab-bench`, issue #25) counts it.

use std::fmt::Write as _;

use sandcrab_sdk::ToolDefinition;
use serde_json::Value;

use super::server::SessionDirs;
use crate::engine::context::estimate_tokens;
use crate::prompt::{MountInfo, PromptContext, system_prompt};
use crate::tools::anthropic_tools;

/// The `template` a host-sandbox session reports (journal, `ready`, system prompt).
pub const HOST_TEMPLATE: &str = "host";
/// The network of a host-sandbox session, as its system prompt words it.
pub const HOST_NETWORK: &str = "whatever the caller's environment allows";

/// What starts every model request of a session, in the order sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Prefix {
    pub system: String,
    /// Tool definitions in the model API's shape: the place's tools, then the MCP tools.
    pub tools: Vec<Value>,
}

/// The system prompt's context for a session in `dirs`, its working directory first.
/// `tools` is left empty: [`session_prefix`] fills it in.
#[must_use]
pub fn prompt_context(
    template: &str,
    network: &str,
    host_sandbox: bool,
    dirs: &SessionDirs,
) -> PromptContext {
    PromptContext {
        template: template.to_owned(),
        cwd: dirs.cwd.display().to_string(),
        mounts: dirs
            .all
            .iter()
            .map(|d| MountInfo {
                guest_path: d.path.display().to_string(),
                read_only: d.read_only,
                description: "host directory, at the same path as on the host".into(),
            })
            .collect(),
        network: network.to_owned(),
        ports: Vec::new(),
        tools: Vec::new(),
        mcp_servers: Vec::new(),
        one_shot: false,
        keep_alive_secs: 0,
        cache_dir: None,
        host_sandbox,
    }
}

/// A session's prefix: the place's tools (`builtin`), the MCP tools' definitions (`mcp`,
/// as [`crate::mcp::McpTools::definitions`] gives them) and the client's appended text.
/// The same inputs give the same bytes (it is the cached prefix).
#[must_use]
pub fn session_prefix(
    mut ctx: PromptContext,
    builtin: &[ToolDefinition],
    mcp: &[Value],
    appended: Option<&str>,
) -> Prefix {
    let servers: std::collections::BTreeSet<_> = mcp
        .iter()
        .filter_map(|d| {
            d["name"]
                .as_str()?
                .strip_prefix("mcp__")?
                .split_once("__")
                .map(|(server, _)| server.to_owned())
        })
        .collect();
    if ctx.mcp_servers.is_empty() {
        ctx.mcp_servers = servers.into_iter().collect();
    }
    let (_, tools) =
        crate::catalog::ToolCatalog::build(anthropic_tools(builtin), &Default::default());
    fixed_prefix(ctx, tools, appended)
}

pub(crate) fn fixed_prefix(
    mut ctx: PromptContext,
    tools: Vec<Value>,
    appended: Option<&str>,
) -> Prefix {
    ctx.tools = tools
        .iter()
        .filter_map(|d| d["name"].as_str().map(str::to_owned))
        .collect();
    Prefix {
        system: session_system_prompt(&ctx, appended),
        tools,
    }
}

/// What the prefix of an `acp --host-sandbox` session is built from, besides its
/// directories, MCP tools and appended text. `SandboxHost::open` opens a host-sandbox
/// session with these values and [`host_sandbox_prefix`] builds from the same ones, so the
/// context budget counts what the binary sends.
#[derive(Debug, Clone)]
pub struct HostPlace {
    pub template: &'static str,
    pub network: &'static str,
    pub tools: Vec<ToolDefinition>,
    pub host_sandbox: bool,
}

/// The one [`HostPlace`] of a host-sandbox session.
#[must_use]
pub fn host_place() -> HostPlace {
    HostPlace {
        template: HOST_TEMPLATE,
        network: HOST_NETWORK,
        tools: sandcrab_sdk::tool_definitions(),
        host_sandbox: true,
    }
}

/// The prefix of an `acp --host-sandbox` session in `dirs`, with these MCP tools and no
/// appended text: what the context budget is measured on.
#[must_use]
pub fn host_sandbox_prefix(dirs: &SessionDirs, mcp: &[Value]) -> Prefix {
    let place = host_place();
    session_prefix(
        prompt_context(place.template, place.network, place.host_sandbox, dirs),
        &place.tools,
        mcp,
        None,
    )
}

/// The prefix of a sandboxed `acp` session (a Sandcrab sandbox on `template` with `network`,
/// not `--host-sandbox`) in `dirs`, with these MCP tools and no appended text. Its system
/// prompt carries the sandbox-only text a host-sandbox prefix leaves out, so the context budget
/// measures it too. Command-line-only lines (published ports, one-shot, cache directory) are
/// not in it.
#[must_use]
pub fn sandbox_prefix(template: &str, network: &str, dirs: &SessionDirs, mcp: &[Value]) -> Prefix {
    session_prefix(
        prompt_context(template, network, false, dirs),
        &sandcrab_sdk::tool_definitions(),
        mcp,
        None,
    )
}

/// The session's system prompt: the agent's own, what it must know about this front end,
/// then the client's text.
pub(crate) fn session_system_prompt(ctx: &PromptContext, appended: Option<&str>) -> String {
    let mut s = system_prompt(ctx);
    s.push_str(
        "\n# Approvals\nThe user may be asked to approve a tool call before it runs. A call \
         that was not approved returns the error `permission_denied`: do not repeat it \
         unchanged; take another approach or say what you need.\n",
    );
    if let Some(text) = appended {
        s.push('\n');
        s.push_str(text);
        if !text.ends_with('\n') {
            s.push('\n');
        }
    }
    s
}

/// One part of a prefix, as text sent to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// `system: # Tools`, `tool: bash`, ...
    pub name: String,
    pub text: String,
}

impl Prefix {
    /// The system prompt cut at its `# ` headings, then each tool definition as compact
    /// JSON. The system parts joined give the system prompt back.
    #[must_use]
    pub fn parts(&self) -> Vec<Part> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut name = "system: (opening)".to_owned();
        for (at, _) in self.system.match_indices("\n# ") {
            let cut = at + 1;
            if cut > start {
                parts.push(Part {
                    name: std::mem::take(&mut name),
                    text: self.system[start..cut].to_owned(),
                });
            }
            let line_end = self.system[cut..]
                .find('\n')
                .map_or(self.system.len(), |n| cut + n);
            name = format!("system: {}", &self.system[cut..line_end]);
            start = cut;
        }
        if start < self.system.len() {
            parts.push(Part {
                name,
                text: self.system[start..].to_owned(),
            });
        }
        for t in &self.tools {
            parts.push(Part {
                name: format!("tool: {}", t["name"].as_str().unwrap_or("?")),
                text: t.to_string(),
            });
        }
        parts
    }

    /// Bytes of the system prompt plus the tool definitions as one compact JSON array.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.system.len() + Value::Array(self.tools.clone()).to_string().len()
    }
}

/// `sandcrab-agent --context-report`: the prefix part by part, with bytes and the agent's own
/// token estimate (the one its context accounting uses).
#[must_use]
pub fn report(prefix: &Prefix, cwd: &str) -> String {
    let parts = prefix.parts();
    let rows: Vec<(String, usize, u64)> = parts
        .iter()
        .map(|p| {
            (
                p.name.clone(),
                p.text.len(),
                estimate_tokens(&Value::String(p.text.clone())),
            )
        })
        .collect();
    let width = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(10);
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Fixed prefix of an `acp --host-sandbox` session in {cwd}, no MCP tools:\n\
         the system prompt and the tool definitions, resent with every model request.\n"
    );
    let _ = writeln!(
        s,
        "{:<width$}  {:>7}  {:>11}",
        "part", "bytes", "est. tokens"
    );
    let (mut system, mut tools) = ((0, 0), (0, 0));
    for (name, bytes, est) in &rows {
        let _ = writeln!(s, "{name:<width$}  {bytes:>7}  {est:>11}");
        let sum = if name.starts_with("system: ") {
            &mut system
        } else {
            &mut tools
        };
        sum.0 += bytes;
        sum.1 += est;
    }
    let _ = writeln!(s);
    let _ = writeln!(
        s,
        "{:<width$}  {:>7}  {:>11}",
        "system prompt", system.0, system.1
    );
    let _ = writeln!(
        s,
        "{:<width$}  {:>7}  {:>11}",
        format!("tool definitions ({})", prefix.tools.len()),
        tools.0,
        tools.1
    );
    let _ = writeln!(
        s,
        "{:<width$}  {:>7}  {:>11}",
        "fixed prefix",
        system.0 + tools.0,
        system.1 + tools.1
    );
    s.push_str(
        "\nest. tokens: the agent's own estimate (about 3 bytes per token, on the high side), \
         not a provider's count.\nThe budget enforced in CI counts o200k_base tokens; see \
         docs/bench/agent-baseline.md.\nDeferred tool schemas are returned by tool_search.\n",
    );
    s
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::acp::server::DirSpec;

    fn dirs() -> SessionDirs {
        let work = DirSpec {
            path: PathBuf::from("/srv/run/work"),
            read_only: false,
        };
        SessionDirs {
            cwd: work.path.clone(),
            all: vec![work.clone()],
            mounts: vec![work],
        }
    }

    fn mcp_tool(name: &str) -> Value {
        json!({"name": name, "description": "Send it.", "input_schema": {"type": "object", "properties": {}}})
    }

    #[test]
    fn the_system_prompt_takes_the_clients_text_and_the_mcp_tools() {
        let ctx = PromptContext {
            template: "base".into(),
            cwd: "/w".into(),
            network: "disabled".into(),
            tools: vec!["bash".into()],
            mcp_servers: vec!["app".into()],
            ..PromptContext::default()
        };
        let a = session_system_prompt(&ctx, Some("You are Ada."));
        assert!(a.starts_with(&system_prompt(&ctx)));
        assert!(a.contains("permission_denied") && a.contains("Host MCP servers: app"));
        assert!(a.ends_with("\nYou are Ada.\n"));
        assert_eq!(a, session_system_prompt(&ctx, Some("You are Ada.")));
        assert!(!session_system_prompt(&ctx, None).contains("mcp__"));
    }

    #[test]
    fn a_session_prefix_lists_the_builtin_tools_then_the_mcp_tools() {
        let builtin = sandcrab_sdk::tool_definitions();
        let p = host_sandbox_prefix(&dirs(), &[mcp_tool("mcp__app__send")]);
        assert_eq!(p.tools.len(), 11);
        assert_eq!(p.tools[0]["name"], builtin[0].name);
        assert!(p.system.contains("Host MCP servers: app"));
        assert!(!p.system.contains("mcp__app__send"));
        assert!(p.system.contains("Working directory: /srv/run/work"));
        assert!(p.system.contains(HOST_NETWORK));
        assert!(p.system.contains("the program that started you"));

        let bare = host_sandbox_prefix(&dirs(), &[]);
        assert_eq!(bare.tools, p.tools);
        assert!(!bare.system.contains("mcp__"));
        assert_eq!(
            bare,
            host_sandbox_prefix(&dirs(), &[]),
            "same inputs, same bytes"
        );
    }

    #[test]
    fn the_parts_add_up_to_the_prefix() {
        let p = host_sandbox_prefix(&dirs(), &[mcp_tool("mcp__app__send")]);
        let parts = p.parts();
        let system: String = parts
            .iter()
            .filter(|x| x.name.starts_with("system: "))
            .map(|x| x.text.as_str())
            .collect();
        assert_eq!(system, p.system);
        let names: Vec<&str> = parts.iter().map(|x| x.name.as_str()).collect();
        for want in [
            "system: (opening)",
            "system: # Environment",
            "system: # Tools",
            "system: # How to work",
            "system: # Approvals",
            "system: # On-demand tools",
            "tool: bash",
            "tool: tool_search",
        ] {
            assert!(names.contains(&want), "{want} not in {names:?}");
        }
        let tools: usize = parts
            .iter()
            .filter(|x| x.name.starts_with("tool: "))
            .map(|x| x.text.len())
            .sum();
        // The array adds its brackets and one comma between definitions.
        assert_eq!(p.bytes(), p.system.len() + tools + 2 + p.tools.len() - 1);
    }

    #[test]
    fn the_report_names_every_part_and_the_totals() {
        let p = host_sandbox_prefix(&dirs(), &[]);
        let r = report(&p, "/srv/run/work");
        assert!(r.contains("session in /srv/run/work"), "{r}");
        for part in p.parts() {
            assert!(r.contains(&part.name), "{} not in:\n{r}", part.name);
        }
        let system = p.system.len();
        let total_line = r
            .lines()
            .find(|l| l.starts_with("fixed prefix"))
            .expect("a total line");
        let numbers: Vec<usize> = total_line
            .split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect();
        let tools: usize = p.tools.iter().map(|t| t.to_string().len()).sum();
        assert_eq!(numbers[0], system + tools, "{total_line}");
        assert!(r.contains(&format!("tool definitions ({})", p.tools.len())));
        assert!(r.contains("o200k_base"));
    }
}
