//! Serve tools over newline-delimited JSON-RPC (the MCP stdio transport).

use crate::PROTOCOL_VERSION;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// A tool the server offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// A JSON Schema object for the arguments.
    pub input_schema: Value,
    /// The tool only reads (MCP's `readOnlyHint`).
    pub read_only: bool,
}

/// What a tool call gives back.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub is_error: bool,
    pub text: String,
    /// Sent as `structuredContent` when it is an object.
    pub structured: Option<Value>,
}

impl ToolOutput {
    /// A result: the value as text (pretty JSON) and, when it is an object, as structured content.
    pub fn ok(value: Value) -> ToolOutput {
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        ToolOutput { is_error: false, text, structured: value.is_object().then_some(value) }
    }

    /// A tool error the caller (an agent) should read: the tool ran and refused or failed.
    pub fn error(text: impl Into<String>) -> ToolOutput {
        ToolOutput { is_error: true, text: text.into(), structured: None }
    }
}

/// What a server does.
pub trait Handler {
    /// The server's name and version, for `initialize`.
    fn server_info(&self) -> (String, String);
    /// Text for the client on how to use the server.
    fn instructions(&self) -> Option<String> {
        None
    }
    fn tools(&mut self) -> Vec<Tool>;
    /// Run a tool. `None` when there is no tool by that name.
    fn call(&mut self, name: &str, arguments: &Value) -> Option<ToolOutput>;
}

/// Answer one message. `None` for notifications and anything that needs no reply.
pub fn handle(handler: &mut dyn Handler, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str);
    let Some(method) = method else {
        // A response to something we never asked, or not a request at all.
        return id.map(|id| error(id, -32600, "not a request"));
    };
    let id = id?; // notifications get no reply
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let (name, version) = handler.server_info();
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
            // Answer with the client's revision when it is one we know, else ours.
            let protocol = if ["2025-06-18", "2025-03-26", "2024-11-05"].contains(&asked) { asked } else { PROTOCOL_VERSION };
            let mut r = json!({
                "protocolVersion": protocol,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": name, "version": version}
            });
            if let Some(text) = handler.instructions() {
                r["instructions"] = Value::String(text);
            }
            r
        }
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<Value> = handler
                .tools()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                        "annotations": {"readOnlyHint": t.read_only}
                    })
                })
                .collect();
            json!({"tools": tools})
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error(id, -32602, "tools/call needs a tool name"));
            };
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let Some(out) = handler.call(name, &arguments) else {
                return Some(error(id, -32602, &format!("no tool named {name}")));
            };
            let mut r = json!({"content": [{"type": "text", "text": out.text}], "isError": out.is_error});
            if let Some(s) = out.structured {
                r["structuredContent"] = s;
            }
            r
        }
        other => return Some(error(id, -32601, &format!("method not found: {other}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Serve until the input ends. One JSON-RPC message per line in, one per line out.
pub fn serve<R: BufRead, W: Write>(handler: &mut dyn Handler, input: R, mut output: W) -> std::io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(_)) => Some(error(Value::Null, -32600, "batches aren't supported")),
            Ok(msg) => handle(handler, &msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        if let Some(reply) = reply {
            let mut out = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
            out.push(b'\n');
            output.write_all(&out)?;
            output.flush()?;
        }
    }
    Ok(())
}
