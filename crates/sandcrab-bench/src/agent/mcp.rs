//! A fake MCP server (streamable HTTP, JSON answers) offering `n` generated tools shaped
//! like a typical project-tracker server's: a two-sentence description and five described
//! parameters each.

use serde_json::{Value, json};

use super::http::{Reply, Server};

const VERBS: [&str; 10] = [
    "list",
    "get",
    "create",
    "update",
    "delete",
    "search",
    "archive",
    "assign",
    "comment_on",
    "lock",
];
const NOUNS: [&str; 12] = [
    "issues",
    "pull_requests",
    "branches",
    "releases",
    "labels",
    "milestones",
    "projects",
    "workflows",
    "deployments",
    "secrets",
    "users",
    "teams",
];

/// The `i`th generated tool.
#[must_use]
pub fn tool(i: usize) -> Value {
    let verb = VERBS[i % VERBS.len()];
    let noun = NOUNS[(i / VERBS.len()) % NOUNS.len()];
    let name = if i < VERBS.len() * NOUNS.len() {
        format!("{verb}_{noun}")
    } else {
        format!("{verb}_{noun}_{i}")
    };
    let readable = noun.replace('_', " ");
    json!({
        "name": name,
        "description": format!(
            "{} {readable} in a project of the connected account. Returns the matching {readable} \
             as JSON with their ids, titles, states and timestamps; use `page` and `per_page` to \
             walk long lists.",
            capitalize(&verb.replace('_', " ")),
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "owner": {"type": "string", "description": "Account or organisation that owns the project."},
                "project": {"type": "string", "description": "Project name, without the owner."},
                "query": {"type": "string", "description": format!("Filter or identifier of the {readable} to act on.")},
                "page": {"type": "integer", "minimum": 1, "description": "Page number, from 1."},
                "per_page": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Results per page, at most 100."},
            },
            "required": ["owner", "project"],
        },
    })
}

fn capitalize(w: &str) -> String {
    let mut c = w.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Start a server with `n` tools. Its session entry for ACP `session/new` is
/// [`session_entry`].
pub fn start(n: usize) -> std::io::Result<Server> {
    let tools: Vec<Value> = (0..n).map(tool).collect();
    Server::start(move |req| {
        let Ok(v) = serde_json::from_slice::<Value>(&req.body) else {
            return Reply::empty("405 Method Not Allowed");
        };
        let answer = |result: Value| json!({"jsonrpc": "2.0", "id": v["id"], "result": result});
        match v["method"].as_str().unwrap_or("") {
            "initialize" => Reply::json(&answer(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "tracker", "version": "1"},
            })))
            .with_header("mcp-session-id", "bench"),
            "tools/list" => Reply::json(&answer(json!({"tools": tools}))),
            "tools/call" => Reply::json(&answer(json!({
                "content": [{"type": "text", "text": "[]"}],
                "isError": false,
            }))),
            m if m.starts_with("notifications/") => Reply::empty("202 Accepted"),
            _ => Reply::empty("405 Method Not Allowed"),
        }
    })
}

/// The ACP `mcpServers` entry for a server.
#[must_use]
pub fn session_entry(server: &Server) -> Value {
    json!({"type": "http", "name": "tracker", "url": format!("{}/mcp", server.url), "headers": []})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_unique() {
        let names: std::collections::BTreeSet<String> = (0..300)
            .map(|i| tool(i)["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names.len(), 300);
        assert_eq!(tool(0)["name"], "list_issues");
        assert_eq!(tool(13)["name"], "update_pull_requests");
    }

    #[test]
    fn a_tool_is_a_few_hundred_bytes() {
        let len = tool(5).to_string().len();
        assert!((600..1000).contains(&len), "{len}");
    }
}
