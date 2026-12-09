//! MCP connectors: a program reached through an MCP server on this computer.
//!
//! - **Mapped** (profile `mapped`): a program's own server (Fusion's desktop server, CamCraft's
//!   MCP, SolidCraft's MCP). The configuration maps each PDM operation to one of its tools.
//! - **Plugin** (profile `plugin`): a server written for the PDM, serving `pdm_connector_<operation>`
//!   tools (see `pdm_agent_core::mcp` for the profile, and the `pdm-example-plugin` binary in this
//!   crate for a working one).
//!
//! The connector connects when first asked and reads the server's `tools/list`. An operation is
//! offered only when its tool is there, so a server that drops a tool between releases turns
//! off that operation alone. A connection that fails is dropped and made again on the next ask.

use pdm_agent_core::config::{ConnectorConfig, McpProfile, ToolMapping};
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, OpenDocument, Operation, Result};
use pdm_agent_core::mcp::{default_arguments, fill_arguments, pick_result, plugin_tool_name};
use pdm_agent_mcp_lite::client::{Endpoint, McpClient, McpError};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one tool call may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub struct McpConnector {
    info: ConnectorInfo,
    endpoint: std::result::Result<Endpoint, String>,
    profile: McpProfile,
    mapping: BTreeMap<Operation, ToolMapping>,
    client: Option<McpClient>,
    /// The server's tool names, from the last connection.
    tools: BTreeSet<String>,
    timeout: Duration,
}

impl McpConnector {
    pub fn from_config(config: &ConnectorConfig) -> McpConnector {
        let endpoint = match (&config.url, config.command.split_first()) {
            (Some(url), _) => Endpoint::from_url(url).map_err(|e| e.to_string()),
            (None, Some((program, args))) => Ok(Endpoint::Stdio { program: program.clone(), args: args.to_vec() }),
            (None, None) => Err("no url or command".into()),
        };
        McpConnector {
            info: ConnectorInfo { id: config.id.clone(), kind: config.kind.name().into(), extensions: config.effective_extensions() },
            endpoint,
            profile: config.profile(),
            mapping: config.operations.clone(),
            client: None,
            tools: BTreeSet::new(),
            timeout: CALL_TIMEOUT,
        }
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// The operations the configuration asks for: the mapped ones, or every one for a plugin.
    pub fn configured(&self) -> BTreeSet<Operation> {
        match self.profile {
            McpProfile::Mapped => self.mapping.keys().copied().collect(),
            McpProfile::Plugin => Operation::ALL.into_iter().collect(),
        }
    }

    /// The server tool for an operation.
    fn tool_for(&self, op: Operation) -> Option<String> {
        match self.profile {
            McpProfile::Mapped => self.mapping.get(&op).map(|m| m.tool.clone()),
            McpProfile::Plugin => Some(plugin_tool_name(op)),
        }
    }

    /// Connect and read the tool list, when not connected.
    fn ensure(&mut self) -> std::result::Result<&mut McpClient, String> {
        if self.client.is_none() {
            let endpoint = self.endpoint.clone()?;
            let mut client = McpClient::connect(&endpoint, self.timeout).map_err(|e| e.to_string())?;
            self.tools = client.list_tools().map_err(|e| e.to_string())?.into_iter().map(|t| t.name).collect();
            self.client = Some(client);
        }
        self.client.as_mut().ok_or_else(|| "not connected".to_string())
    }

    /// The server's tools (connecting first). For setting up a mapping.
    pub fn tool_list(&mut self) -> std::result::Result<Vec<pdm_agent_mcp_lite::client::ToolInfo>, String> {
        self.ensure()?.list_tools().map_err(|e| e.to_string())
    }

    /// Call a server tool by name, for development and for mapping set-up.
    pub fn call_tool(&mut self, name: &str, args: Value) -> std::result::Result<pdm_agent_mcp_lite::client::ToolResult, String> {
        let result = self.ensure()?.call_tool(name, args);
        self.drop_on_transport_error(&result);
        result.map_err(|e| e.to_string())
    }

    fn drop_on_transport_error<T>(&mut self, result: &std::result::Result<T, McpError>) {
        if let Err(e) = result
            && !matches!(e, McpError::Rpc { .. })
        {
            self.client = None;
        }
    }

    /// Run an operation: its tool with filled arguments, then the mapping's result pointer.
    fn run(&mut self, op: Operation, vars: BTreeMap<&str, Value>) -> Result<Value> {
        let Some(tool) = self.tool_for(op) else {
            return Err(ConnectorError::Unsupported(op, "the configuration maps no tool to it".into()));
        };
        self.ensure().map_err(ConnectorError::Off)?;
        if !self.tools.contains(&tool) {
            return Err(ConnectorError::Unsupported(op, format!("the server doesn't offer the tool `{tool}`")));
        }
        let mapping = self.mapping.get(&op);
        let args = match mapping.map(|m| &m.arguments) {
            Some(template) if !template.is_null() => fill_arguments(template, &vars),
            _ => default_arguments(&vars),
        };
        let pointer = mapping.and_then(|m| m.result.clone());
        let client = self.client.as_mut().ok_or_else(|| ConnectorError::Off("not connected".into()))?;
        let result = client.call_tool(&tool, args);
        self.drop_on_transport_error(&result);
        let result = result.map_err(|e| ConnectorError::Failed(format!("{tool}: {e}")))?;
        if result.is_error {
            return Err(ConnectorError::Failed(format!("{tool}: {}", result.text)));
        }
        let value = result.value();
        pick_result(&value, pointer.as_deref())
            .cloned()
            .ok_or_else(|| ConnectorError::Failed(format!("{tool}: the result has nothing at {}", pointer.unwrap_or_default())))
    }
}

fn path_value(path: &Path) -> Value {
    Value::String(path.to_string_lossy().to_string())
}

/// Read documents from a result: `{documents: [...]}` or a bare array.
pub fn parse_documents(value: &Value) -> Vec<OpenDocument> {
    let list = value.get("documents").unwrap_or(value);
    list.as_array()
        .map(|docs| {
            docs.iter()
                .filter_map(|d| {
                    let path = d.get("path").and_then(Value::as_str).map(PathBuf::from);
                    let name = d
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| path.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().to_string()))?;
                    Some(OpenDocument {
                        name,
                        path,
                        dirty: d.get("dirty").and_then(Value::as_bool),
                        read_only: d.get("read_only").and_then(Value::as_bool),
                        active: d.get("active").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Connector for McpConnector {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }

    fn operations(&mut self) -> BTreeSet<Operation> {
        if self.ensure().is_err() {
            return BTreeSet::new();
        }
        self.configured().into_iter().filter(|op| self.tool_for(*op).is_some_and(|t| self.tools.contains(&t))).collect()
    }

    fn status(&mut self) -> ConnectorStatus {
        if let Err(e) = self.ensure() {
            return ConnectorStatus::Off(e);
        }
        if self.profile == McpProfile::Plugin {
            return ConnectorStatus::Ready;
        }
        let missing: Vec<String> = self
            .mapping
            .iter()
            .filter(|(_, m)| !self.tools.contains(&m.tool))
            .map(|(op, m)| format!("{op} (tool `{}`)", m.tool))
            .collect();
        if missing.is_empty() {
            ConnectorStatus::Ready
        } else {
            ConnectorStatus::Limited(format!("the server doesn't offer: {}", missing.join(", ")))
        }
    }

    fn open_documents(&mut self) -> Result<Vec<OpenDocument>> {
        let v = self.run(Operation::OpenDocuments, BTreeMap::new())?;
        Ok(parse_documents(&v))
    }

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        let mut vars = BTreeMap::new();
        vars.insert("path", path_value(path));
        if read_only {
            // A mapped server may only have `open`, with a read-only flag in its template.
            let op = if self.tool_for(Operation::OpenReadOnly).is_some() { Operation::OpenReadOnly } else { Operation::Open };
            if op == Operation::Open {
                vars.insert("read_only", Value::Bool(true));
            }
            return self.run(op, vars).map(|_| ());
        }
        self.run(Operation::Open, vars).map(|_| ())
    }

    fn export(&mut self, source: &Path, target: &Path, format: &str) -> Result<()> {
        let vars = [("source", path_value(source)), ("target", path_value(target)), ("format", Value::String(format.into()))].into_iter().collect();
        self.run(Operation::Export, vars).map(|_| ())
    }

    fn read_item_id(&mut self, path: &Path) -> Result<Option<Value>> {
        let v = self.run(Operation::ReadItemId, [("path", path_value(path))].into_iter().collect())?;
        let item = v.get("item").cloned().unwrap_or(v);
        Ok(if item.is_null() { None } else { Some(item) })
    }

    fn write_item_id(&mut self, path: &Path, item: &Value) -> Result<()> {
        let vars = [("path", path_value(path)), ("item", item.clone())].into_iter().collect();
        self.run(Operation::WriteItemId, vars).map(|_| ())
    }

    fn call(&mut self, op: Operation, args: &Value) -> Result<Value> {
        let vars: BTreeMap<&str, Value> = match args {
            Value::Object(map) => map.iter().map(|(k, v)| (k.as_str(), v.clone())).collect(),
            Value::Null => BTreeMap::new(),
            other => [("value", other.clone())].into_iter().collect(),
        };
        self.run(op, vars)
    }
}

/// A short description of a connector's endpoint, for listings.
pub fn describe(config: &ConnectorConfig) -> String {
    match (&config.url, config.command.is_empty()) {
        (Some(url), _) => url.clone(),
        (None, false) => format!("stdio: {}", config.command.join(" ")),
        (None, true) => "-".into(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn documents_parse_from_either_shape() {
        let v = json!({"documents": [{"name": "A", "path": "C:/w/A.f3d", "dirty": true, "active": true}, {"path": "C:/w/B.f3d"}, {"x": 1}]});
        let docs = parse_documents(&v);
        assert_eq!(docs.len(), 2);
        assert_eq!((docs[0].name.as_str(), docs[0].dirty, docs[0].active), ("A", Some(true), true));
        assert_eq!((docs[1].name.as_str(), docs[1].dirty), ("B", None));
        assert_eq!(parse_documents(&json!([{"name": "C"}])).len(), 1);
        assert!(parse_documents(&json!("nothing")).is_empty());
    }
}
