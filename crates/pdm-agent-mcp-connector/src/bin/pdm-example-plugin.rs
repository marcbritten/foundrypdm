//! A reference PDM plugin: an MCP server on stdio that serves the plugin profile
//! (`pdm_connector_*` tools) for a pretend program that keeps a list of open documents.
//!
//! Use it as a template for a real plugin, and as the test double for the MCP connector.
//!
//! ```text
//! pdm-example-plugin [--state FILE]
//! ```
//!
//! With `--state`, the open documents and item ids are kept in that JSON file, so several runs
//! (several connections) share them. Item ids are also what `write_item_id` keeps: a real plugin
//! would store them in the document itself.
//!
//! Besides the profile it serves tools under other names (`app_open`, `app_docs`) to try a
//! mapped configuration, and `example_edit`, which marks a document as having unsaved changes.

use pdm_agent_mcp_lite::server::{Handler, Tool, ToolOutput, serve};
use serde_json::{Value, json};
use std::io::BufReader;
use std::path::PathBuf;

struct Plugin {
    state_file: Option<PathBuf>,
    state: Value,
}

impl Plugin {
    fn load(&mut self) {
        if let Some(f) = &self.state_file
            && let Ok(bytes) = std::fs::read(f)
            && let Ok(v) = serde_json::from_slice(&bytes)
        {
            self.state = v;
        }
        if self.state.get("documents").is_none() {
            self.state["documents"] = json!([]);
        }
        if self.state.get("items").is_none() {
            self.state["items"] = json!({});
        }
    }

    fn save(&self) -> Result<(), String> {
        match &self.state_file {
            Some(f) => std::fs::write(f, self.state.to_string()).map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    fn documents(&mut self) -> &mut Vec<Value> {
        if !self.state["documents"].is_array() {
            self.state["documents"] = json!([]);
        }
        match self.state.get_mut("documents").and_then(Value::as_array_mut) {
            Some(docs) => docs,
            None => unreachable!("documents was just made an array"),
        }
    }

    fn open(&mut self, path: &str, read_only: bool) -> ToolOutput {
        if path.is_empty() {
            return ToolOutput::error("`path` is required");
        }
        let name = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let docs = self.documents();
        for d in docs.iter_mut() {
            d["active"] = json!(false);
        }
        match docs.iter_mut().find(|d| same_path(&d["path"], path)) {
            Some(d) => d["active"] = json!(true),
            None => docs.push(json!({"name": name, "path": path, "dirty": false, "read_only": read_only, "active": true})),
        }
        self.finish(json!({"opened": path, "read_only": read_only}))
    }

    fn set_dirty(&mut self, path: &str, dirty: bool) -> ToolOutput {
        let found = self.documents().iter_mut().find(|d| same_path(&d["path"], path)).map(|d| d["dirty"] = json!(dirty)).is_some();
        if !found {
            return ToolOutput::error(format!("{path} isn't open"));
        }
        self.finish(json!({"path": path, "dirty": dirty}))
    }

    fn finish(&self, value: Value) -> ToolOutput {
        match self.save() {
            Ok(()) => ToolOutput::ok(value),
            Err(e) => ToolOutput::error(format!("couldn't keep the state: {e}")),
        }
    }
}

/// Whether two path strings name the same file: `\` and `/` alike, letter case ignored on Windows.
/// A plugin must compare paths the way the file system does; the agent may spell them either way.
fn same_path(a: &Value, b: &str) -> bool {
    a.as_str().is_some_and(|a| key(a) == key(b))
}

/// One spelling of a path, for comparing and as a map key.
fn key(s: &str) -> String {
    let s = s.replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

fn tool(name: &str, description: &str, input_schema: Value, read_only: bool) -> Tool {
    Tool { name: name.into(), description: description.into(), input_schema, read_only }
}

impl Handler for Plugin {
    fn server_info(&self) -> (String, String) {
        ("pdm-example-plugin".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn instructions(&self) -> Option<String> {
        Some("A reference PDM plugin for a pretend program. It serves the pdm_connector_* tools.".into())
    }

    fn tools(&mut self) -> Vec<Tool> {
        let path = json!({"path": {"type": "string"}});
        vec![
            tool("pdm_connector_open_documents", "The open documents, with unsaved flags.", schema(json!({}), &[]), true),
            tool("pdm_connector_open", "Open a document.", schema(path.clone(), &["path"]), false),
            tool("pdm_connector_open_read_only", "Open a document read-only.", schema(path.clone(), &["path"]), false),
            tool("pdm_connector_save", "Save a document (clears its unsaved flag).", schema(path.clone(), &[]), false),
            tool("pdm_connector_read_item_id", "The PDM item id kept for a document.", schema(path.clone(), &["path"]), true),
            tool(
                "pdm_connector_write_item_id",
                "Keep the PDM item id for a document.",
                schema(json!({"path": {"type": "string"}, "item": {}}), &["path", "item"]),
                false,
            ),
            tool("app_open", "Open a file (native names, for mapping).", schema(json!({"file": {"type": "string"}, "mode": {"type": "string"}}), &["file"]), false),
            tool("app_docs", "The open files (native shape, for mapping).", schema(json!({}), &[]), true),
            tool("example_edit", "Mark a document as having unsaved changes (for tests).", schema(path, &["path"]), false),
        ]
    }

    fn call(&mut self, name: &str, args: &Value) -> Option<ToolOutput> {
        self.load();
        let path = args.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
        Some(match name {
            "pdm_connector_open_documents" => ToolOutput::ok(json!({"documents": self.state["documents"].clone()})),
            "pdm_connector_open" => self.open(&path, false),
            "pdm_connector_open_read_only" => self.open(&path, true),
            "pdm_connector_save" => {
                let target = if path.is_empty() {
                    self.documents().iter().find(|d| d["active"] == true).and_then(|d| d["path"].as_str()).map(str::to_string).unwrap_or_default()
                } else {
                    path
                };
                self.set_dirty(&target, false)
            }
            "pdm_connector_read_item_id" => ToolOutput::ok(json!({"item": self.state["items"].get(key(&path)).cloned().unwrap_or(Value::Null)})),
            "pdm_connector_write_item_id" => {
                self.state["items"][key(&path)] = args.get("item").cloned().unwrap_or(Value::Null);
                self.finish(json!({"path": path}))
            }
            "app_open" => {
                let file = args.get("file").and_then(Value::as_str).unwrap_or_default().to_string();
                let read_only = args.get("mode").and_then(Value::as_str) == Some("view");
                self.open(&file, read_only)
            }
            "app_docs" => ToolOutput::ok(json!({"payload": {"list": self.state["documents"].clone()}})),
            "example_edit" => self.set_dirty(&path, true),
            _ => return None,
        })
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let state_file = match args.as_slice() {
        [] => None,
        [flag, file] if flag == "--state" => Some(PathBuf::from(file)),
        _ => {
            eprintln!("usage: pdm-example-plugin [--state FILE]");
            std::process::exit(2);
        }
    };
    let mut plugin = Plugin { state_file, state: json!({}) };
    let stdin = std::io::stdin();
    if let Err(e) = serve(&mut plugin, BufReader::new(stdin.lock()), std::io::stdout().lock()) {
        eprintln!("pdm-example-plugin: {e}");
        std::process::exit(1);
    }
}
