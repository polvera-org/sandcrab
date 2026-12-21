//! Session-local catalog of deferred tool definitions.
mod schema;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub const CORE_TOOLS: &[&str] = &[
    "bash",
    "file_read",
    "file_write",
    "file_edit",
    "file_delete",
    "file_move",
    "list_dir",
    "glob",
    "grep",
];
pub const TOOL_SEARCH: &str = "tool_search";
pub const TOOL_CALL: &str = "tool_call";

#[derive(Debug)]
pub struct DeferredTool {
    definition: Value,
    category: String,
    remote: String,
    sdk_tool: bool,
}
#[derive(Debug, Default)]
pub struct ToolCatalog {
    servers: Vec<String>,
    entries: BTreeMap<String, DeferredTool>,
}

impl ToolCatalog {
    pub fn build(
        definitions: Vec<Value>,
        origins: &HashMap<String, (String, String)>,
    ) -> (Self, Vec<Value>) {
        Self::assemble(definitions, origins, true)
    }

    /// Application executors own their schemas and tool names. Only the SDK
    /// executor uses built-in grouping and the guest protocol's typed parser.
    pub(crate) fn assemble(
        definitions: Vec<Value>,
        origins: &HashMap<String, (String, String)>,
        sdk: bool,
    ) -> (Self, Vec<Value>) {
        let mut catalog = Self::default();
        let mut direct = Vec::new();
        for d in definitions {
            let name = d["name"].as_str().unwrap_or_default().to_owned();
            let group = match name.as_str() {
                _ if !sdk => None,
                "process_start" | "process_poll" | "process_list" | "process_kill"
                | "process_stdin" => Some("processes"),
                "upload" | "download" => Some("transfer"),
                _ => None,
            };
            let origin = origins
                .get(&name)
                .cloned()
                .or_else(|| group.map(|g| (g.to_owned(), name.clone())));
            if let Some((category, remote)) = origin {
                catalog.entries.insert(
                    name.clone(),
                    DeferredTool {
                        sdk_tool: sdk && !name.starts_with("mcp__"),
                        definition: d,
                        category,
                        remote,
                    },
                );
            } else {
                direct.push(d);
            }
        }
        direct.push(json!({"name":TOOL_SEARCH,"description":"Find deferred tools and their schemas.","input_schema":{"type":"object","properties":{"query":{"type":"string"},"server":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":20}}}}));
        direct.push(json!({"name":TOOL_CALL,"description":"Run a deferred tool.","input_schema":{"type":"object","properties":{"name":{"type":"string"},"arguments":{"type":"object"}},"required":["name"]}}));
        (catalog, direct)
    }
    pub fn set_servers(&mut self, servers: Vec<String>) {
        self.servers = servers;
    }
    pub fn search(&self, input: &Value) -> Value {
        let q = input["query"].as_str().unwrap_or("").trim().to_lowercase();
        let server = input["server"].as_str();
        let limit = match input
            .get("limit")
            .filter(|v| !v.is_null())
            .map(Value::as_u64)
        {
            None => 5,
            Some(Some(n @ 1..=20)) => n,
            _ => {
                return json!({"error":{"code":"invalid_arguments","message":"limit must be 1..20"}});
            }
        };
        let mut groups: BTreeMap<&String, usize> = self.servers.iter().map(|s| (s, 0)).collect();
        let mut matches = Vec::new();
        for (name, t) in &self.entries {
            *groups.entry(&t.category).or_insert(0) += 1;
            if server.is_some_and(|s| !s.eq_ignore_ascii_case(&t.category)) {
                continue;
            }
            let fields = format!(
                "{} {} {} {} {}",
                name,
                t.remote,
                t.category,
                t.definition["description"],
                t.definition["input_schema"]["properties"]
            )
            .to_lowercase();
            let score = q.split_whitespace().filter(|w| fields.contains(w)).count();
            if q.is_empty() || score > 0 {
                matches.push((
                    std::cmp::Reverse((
                        name.eq_ignore_ascii_case(&q),
                        name.to_lowercase().contains(&q),
                        score,
                    )),
                    name,
                    &t.definition,
                ));
            }
        }
        if q.is_empty() && server.is_none() {
            return json!({"categories":groups});
        }
        matches.sort_by_key(|(score, name, _)| (*score, *name));
        if matches.is_empty() {
            return json!({"hint":"Search an available category or server","categories":groups});
        }
        json!({"tools":matches.into_iter().take(limit as usize).map(|(_,_,d)|d).collect::<Vec<_>>()})
    }
    pub fn prepare_call(&self, input: &Value) -> Result<(String, Value), Value> {
        let name = input["name"].as_str().unwrap_or("");
        if CORE_TOOLS.contains(&name) {
            return Err(json!({"error":{"code":"use_direct_tool","message":name}}));
        }
        let Some(t) = self.entries.get(name) else {
            let mut names = self.entries.keys().collect::<Vec<_>>();
            names.sort_by_key(|n| {
                std::cmp::Reverse(
                    n.chars()
                        .zip(name.chars())
                        .take_while(|(a, b)| a == b)
                        .count(),
                )
            });
            names.truncate(3);
            return Err(json!({"error":{"code":"unknown_tool","suggestions":names}}));
        };
        let schema = &t.definition["input_schema"];
        let invalid = |message: String| json!({"error":{"code":"invalid_arguments","message":message,"input_schema":schema}});
        let args = match &input["arguments"] {
            Value::Null => json!({}),
            Value::String(s) => {
                serde_json::from_str(s).map_err(|_| invalid("$: expected object".into()))?
            }
            v => v.clone(),
        };
        if !args.is_object() {
            return Err(invalid("$: expected object".into()));
        }
        schema::validate(schema, &args).map_err(invalid)?;
        if t.sdk_tool {
            sandcrab_sdk::ToolCall::from_method_params(name, args.clone())
                .map_err(|e| invalid(format!("$: {e}")))?;
        }
        Ok((name.to_owned(), args))
    }
}

/// Recover the displayed identity of a journaled catalog call.
pub fn unwrap_tool_call(name: &str, input: &Value) -> (String, Value) {
    if name == TOOL_CALL
        && let Some(inner) = input["name"].as_str()
    {
        let args = match &input["arguments"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            Value::Null => json!({}),
            v => v.clone(),
        };
        return (inner.to_owned(), args);
    }
    (name.to_owned(), input.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> ToolCatalog {
        let schema = json!({"type":"object","required":["items"],"properties":{"items":{"type":"array","minItems":1,"items":{"$ref":"#/$defs/item"}}},"additionalProperties":false,"$defs":{"item":{"type":"integer","minimum":1,"maximum":3,"enum":[1,3]}}});
        let mut defs = crate::tools::anthropic_tools(&sandcrab_sdk::tool_definitions());
        defs.push(
            json!({"name":"mcp__app__send","description":"Deliver parcels","input_schema":schema}),
        );
        ToolCatalog::build(
            defs,
            &HashMap::from([(
                "mcp__app__send".into(),
                ("app".into(), "send.message".into()),
            )]),
        )
        .0
    }
    #[test]
    fn discovery_returns_schemas_and_inventory() {
        let catalog = catalog();
        assert_eq!(
            catalog.search(&json!({}))["categories"],
            json!({"processes":5,"transfer":2,"app":1})
        );
        for q in ["DELIVER", "items", "send.message"] {
            let result = catalog.search(&json!({"server":"app","query":q,"limit":1}));
            assert_eq!(
                result["tools"][0]["input_schema"]["required"],
                json!(["items"])
            );
        }
        assert!(catalog.search(&json!({"query":"zzzz_unlisted"}))["hint"].is_string());
        for limit in [0, 21] {
            assert_eq!(
                catalog.search(&json!({"limit":limit}))["error"]["code"],
                "invalid_arguments"
            );
        }
        // An explicit null is a missing limit (default 5), like null query or server.
        let tools = catalog.search(&json!({"server":"processes","limit":null}));
        assert!(tools.get("error").is_none(), "{tools}");
        assert_eq!(tools["tools"].as_array().unwrap().len(), 5);
    }
    #[test]
    fn schema_passes_through_what_the_subset_cannot_judge() {
        let validate = super::schema::validate;
        // A local pointer outside `$defs`, as the Zod converter writes for reused sub-schemas.
        let pointer = json!({"type":"object","properties":{
            "home":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]},
            "work":{"$ref":"#/properties/home"}}});
        assert!(validate(&pointer, &json!({"home":{"city":"a"},"work":{"city":"b"}})).is_ok());
        assert!(validate(&pointer, &json!({"work":{"city":1}})).is_err());
        assert!(validate(&pointer, &json!({"work":{}})).is_err());
        // A recursive tree through the root reference.
        let tree = json!({"type":"object","required":["name"],"properties":{
            "name":{"type":"string"},"children":{"type":"array","items":{"$ref":"#"}}}});
        let valid = json!({"name":"a","children":[{"name":"b","children":[{"name":"c"}]}]});
        assert!(validate(&tree, &valid).is_ok());
        assert!(validate(&tree, &json!({"name":"a","children":[{"name":2}]})).is_err());
        // References that cannot be resolved locally are left to the MCP server.
        for reference in ["https://example.com/schema.json", "#/$defs/missing"] {
            let remote = json!({"type":"object","properties":{"x":{"$ref":reference}}});
            assert!(validate(&remote, &json!({"x":{"any":"thing"}})).is_ok());
        }
        // `patternProperties` keys are not judged by `additionalProperties`.
        let patterned = json!({"type":"object","properties":{"id":{"type":"string"}},
            "patternProperties":{"^x-":{"type":"string"}},"additionalProperties":false});
        assert!(validate(&patterned, &json!({"id":"1","x-trace":"t"})).is_ok());
        assert!(validate(&patterned, &json!({"id":1})).is_err());
    }
    #[test]
    fn schema_errors_include_path_and_contract() {
        let catalog = catalog();
        for arguments in [
            json!({}),
            json!([]),
            json!("broken"),
            json!({"items":[]}),
            json!({"items":[2]}),
            json!({"items":[4]}),
            json!({"items":["1"]}),
            json!({"items":[1],"extra":true}),
        ] {
            let err = catalog
                .prepare_call(&json!({"name":"mcp__app__send","arguments":arguments}))
                .unwrap_err();
            assert_eq!(err["error"]["code"], "invalid_arguments");
            assert!(err["error"]["message"].as_str().unwrap().starts_with('$'));
            assert!(err["error"]["input_schema"].is_object());
        }
        let (_, args) = catalog
            .prepare_call(&json!({"name":"mcp__app__send","arguments":"{\"items\":[3]}"}))
            .unwrap();
        assert_eq!(args, json!({"items":[3]}));
        assert_eq!(
            catalog.prepare_call(&json!({"name":"bash"})).unwrap_err()["error"]["code"],
            "use_direct_tool"
        );
        assert_eq!(
            catalog
                .prepare_call(&json!({"name":"process_star"}))
                .unwrap_err()["error"]["suggestions"][0],
            "process_start"
        );
    }
    #[test]
    fn schema_combinations() {
        for (schema, invalid, valid) in [
            (
                json!({"anyOf":[{"const":1},{"const":2}]}),
                json!(0),
                json!(1),
            ),
            (
                json!({"oneOf":[{"type":"integer"},{"minimum":1}]}),
                json!(2),
                json!(0),
            ),
            (
                json!({"allOf":[{"exclusiveMinimum":1},{"exclusiveMaximum":3}]}),
                json!(3),
                json!(2),
            ),
            (json!({"not":{"const":1}}), json!(1), json!(2)),
            (
                json!({"minLength":2,"maxLength":3}),
                json!("a"),
                json!("áé"),
            ),
        ] {
            assert!(super::schema::validate(&schema, &invalid).is_err());
            assert!(super::schema::validate(&schema, &valid).is_ok());
        }
    }
}
