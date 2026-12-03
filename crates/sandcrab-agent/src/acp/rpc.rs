//! JSON-RPC 2.0 framing for the ACP transport: one message per line, UTF-8, no embedded
//! newline. Pure: bytes in, [`Incoming`] out; values out, lines out.

use serde_json::{Value, json};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// ACP: authentication is required before this operation.
pub const AUTH_REQUIRED: i64 = -32000;
/// ACP: a session (or another resource) was not found.
pub const RESOURCE_NOT_FOUND: i64 = -32002;

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    #[must_use]
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(INVALID_REQUEST, message)
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    #[must_use]
    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    #[must_use]
    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(
            AUTH_REQUIRED,
            format!("Authentication required: {}", message.into()),
        )
    }

    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(RESOURCE_NOT_FOUND, message)
    }

    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut e = json!({"code": self.code, "message": self.message});
        if let Some(d) = &self.data {
            e["data"] = d.clone();
        }
        e
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// One line from the peer.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// A request: must be answered with `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// The answer to one of our own requests.
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
    /// Not a JSON-RPC message: answer with this error (`id` is `null` when the line had
    /// none that could be read).
    Invalid {
        id: Value,
        error: RpcError,
    },
}

/// A request id is a string or a number (`null` is tolerated on input, never produced).
fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_number() || id.is_null()
}

/// Read one line. Blank lines are the caller's to skip.
#[must_use]
pub fn parse(line: &[u8]) -> Incoming {
    let invalid = |id: Value, code: i64, message: &str| Incoming::Invalid {
        id,
        error: RpcError::new(code, message),
    };
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return invalid(
            Value::Null,
            PARSE_ERROR,
            "Parse error: the line is not JSON",
        );
    };
    let Value::Object(mut o) = v else {
        let message = if v.is_array() {
            "Invalid request: batches are not supported"
        } else {
            "Invalid request: a message must be a JSON object"
        };
        return invalid(Value::Null, INVALID_REQUEST, message);
    };
    let id = o.remove("id");
    let reply_id = id.clone().filter(valid_id).unwrap_or(Value::Null);
    if id.as_ref().is_some_and(|i| !valid_id(i)) {
        return invalid(
            Value::Null,
            INVALID_REQUEST,
            "Invalid request: `id` must be a string or a number",
        );
    }
    if o.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return invalid(
            reply_id,
            INVALID_REQUEST,
            "Invalid request: `jsonrpc` must be \"2.0\"",
        );
    }
    match o.remove("method") {
        Some(Value::String(method)) => {
            let params = o.remove("params").unwrap_or(Value::Null);
            if !(params.is_object() || params.is_array() || params.is_null()) {
                return invalid(
                    reply_id,
                    INVALID_REQUEST,
                    "Invalid request: `params` must be an object or an array",
                );
            }
            match id {
                Some(id) if !id.is_null() => Incoming::Request { id, method, params },
                _ => Incoming::Notification { method, params },
            }
        }
        Some(_) => invalid(
            reply_id,
            INVALID_REQUEST,
            "Invalid request: `method` must be a string",
        ),
        None => {
            let Some(id) = id else {
                return invalid(
                    Value::Null,
                    INVALID_REQUEST,
                    "Invalid request: neither a method nor an id",
                );
            };
            if let Some(e) = o.remove("error") {
                let error = RpcError {
                    code: e["code"].as_i64().unwrap_or(INTERNAL_ERROR),
                    message: e["message"].as_str().unwrap_or("error").to_owned(),
                    data: e.get("data").cloned(),
                };
                return Incoming::Response {
                    id,
                    result: Err(error),
                };
            }
            match o.remove("result") {
                Some(result) => Incoming::Response {
                    id,
                    result: Ok(result),
                },
                None => invalid(
                    reply_id,
                    INVALID_REQUEST,
                    "Invalid request: neither a method, a result nor an error",
                ),
            }
        }
    }
}

#[must_use]
pub fn response(id: &Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e.to_json()}),
    }
}

#[must_use]
pub fn request(id: &Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

#[must_use]
pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// The key of a request id in a table of pending requests: `1` and `"1"` are different ids.
#[must_use]
pub fn id_key(id: &Value) -> String {
    id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_notifications_and_responses() {
        let r = parse(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"a":1}}"#);
        assert_eq!(
            r,
            Incoming::Request {
                id: json!(1),
                method: "initialize".into(),
                params: json!({"a": 1}),
            }
        );
        let r = parse(br#"{"jsonrpc":"2.0","id":"x","method":"m"}"#);
        assert!(
            matches!(r, Incoming::Request { ref id, ref params, .. } if id == "x" && params.is_null())
        );
        let r = parse(br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#);
        assert!(
            matches!(r, Incoming::Notification { ref method, .. } if method == "session/cancel")
        );
        let r = parse(br#"{"jsonrpc":"2.0","id":7,"result":{"outcome":{"outcome":"cancelled"}}}"#);
        assert!(matches!(r, Incoming::Response { ref id, result: Ok(_) } if id == 7));
        let r = parse(br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"nope"}}"#);
        assert!(
            matches!(r, Incoming::Response { result: Err(ref e), .. } if e.code == METHOD_NOT_FOUND && e.message == "nope")
        );
        // A `null` result is a result.
        let r = parse(br#"{"jsonrpc":"2.0","id":7,"result":null}"#);
        assert!(matches!(
            r,
            Incoming::Response {
                result: Ok(Value::Null),
                ..
            }
        ));
    }

    #[test]
    fn malformed_lines_become_errors_with_the_id_when_it_can_be_read() {
        let code = |line: &[u8]| match parse(line) {
            Incoming::Invalid { id, error } => (id, error.code),
            other => panic!("{other:?}"),
        };
        assert_eq!(code(b"not json"), (Value::Null, PARSE_ERROR));
        assert_eq!(
            code(b"{\"jsonrpc\":\"2.0\",\"id\":1,"),
            (Value::Null, PARSE_ERROR)
        );
        assert_eq!(code(b"\xff\xfe"), (Value::Null, PARSE_ERROR));
        assert_eq!(code(b"[]"), (Value::Null, INVALID_REQUEST));
        assert_eq!(code(b"42"), (Value::Null, INVALID_REQUEST));
        assert_eq!(
            code(br#"{"id":3,"method":"m"}"#),
            (json!(3), INVALID_REQUEST)
        );
        assert_eq!(
            code(br#"{"jsonrpc":"2.0","id":3,"method":5}"#),
            (json!(3), INVALID_REQUEST)
        );
        assert_eq!(
            code(br#"{"jsonrpc":"2.0","id":3,"method":"m","params":"x"}"#),
            (json!(3), INVALID_REQUEST)
        );
        assert_eq!(
            code(br#"{"jsonrpc":"2.0","id":{"a":1},"method":"m"}"#),
            (Value::Null, INVALID_REQUEST)
        );
        assert_eq!(
            code(br#"{"jsonrpc":"2.0"}"#),
            (Value::Null, INVALID_REQUEST)
        );
        assert_eq!(
            code(br#"{"jsonrpc":"2.0","id":4}"#),
            (json!(4), INVALID_REQUEST)
        );
    }

    #[test]
    fn outgoing_shapes() {
        assert_eq!(
            response(&json!(1), Ok(json!({}))),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}})
        );
        let e = RpcError::auth_required("no key").with_data(json!({"k": 1}));
        assert_eq!(
            response(&json!("a"), Err(e)),
            json!({"jsonrpc": "2.0", "id": "a", "error": {
                "code": -32000, "message": "Authentication required: no key", "data": {"k": 1},
            }})
        );
        assert_ne!(id_key(&json!(1)), id_key(&json!("1")));
    }
}
