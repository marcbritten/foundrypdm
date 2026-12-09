//! The MCP connector against the reference plugin (a real stdio process), as a plugin and as a
//! mapped server, and against MCP servers installed on this computer when they are there.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorStatus, Operation};
use pdm_agent_core::registry::Registry;
use pdm_agent_core::workspace::{SavedCheck, saved_check};
use pdm_agent_mcp_connector::McpConnector;
use pdm_agent_mcp_lite::client::{Endpoint, McpClient};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const PLUGIN: &str = env!("CARGO_BIN_EXE_pdm-example-plugin");

fn toml_str(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn connector(toml: &str) -> McpConnector {
    let config = AgentConfig::from_toml(toml).unwrap();
    McpConnector::from_config(&config.connectors[0])
}

fn plugin_config(state: &Path) -> String {
    format!(
        "[[connector]]\nid = \"example\"\nkind = \"mcp\"\nprofile = \"plugin\"\nextensions = [\"exd\"]\ncommand = [\"{}\", \"--state\", \"{}\"]\n",
        toml_str(Path::new(PLUGIN)),
        toml_str(state)
    )
}

#[test]
fn a_plugin_offers_exactly_the_tools_it_serves() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = connector(&plugin_config(&dir.path().join("state.json")));
    assert_eq!(c.status(), ConnectorStatus::Ready);
    let ops = c.operations();
    for op in [Operation::OpenDocuments, Operation::Open, Operation::OpenReadOnly, Operation::Save, Operation::ReadItemId, Operation::WriteItemId] {
        assert!(ops.contains(&op), "{op} missing from {ops:?}");
    }
    assert!(!ops.contains(&Operation::Export), "the plugin serves no export tool");
    assert!(matches!(c.export(Path::new("a"), Path::new("b"), "step"), Err(ConnectorError::Unsupported(Operation::Export, _))));

    let file = dir.path().join("Bracket.exd");
    c.open(&file, false).unwrap();
    let docs = c.open_documents().unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!((docs[0].name.as_str(), docs[0].dirty, docs[0].active), ("Bracket", Some(false), true));

    assert_eq!(c.read_item_id(&file).unwrap(), None);
    c.write_item_id(&file, &json!({"item": "i7", "version": 3})).unwrap();
    assert_eq!(c.read_item_id(&file).unwrap(), Some(json!({"item": "i7", "version": 3})));
    assert_eq!(c.call(Operation::Save, &json!({"path": toml_str(&file)})).unwrap()["dirty"], json!(false));
}

#[test]
fn a_plugin_that_says_unsaved_stops_a_check_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.json");
    let file = dir.path().join("Bracket.exd");
    std::fs::write(&file, b"x").unwrap();
    let mut c = connector(&plugin_config(&state));
    c.open(&file, false).unwrap();

    // The user edits in the program (another connection to the same program state).
    let mut other = McpClient::connect(&Endpoint::Stdio { program: PLUGIN.into(), args: vec!["--state".into(), toml_str(&state)] }, Duration::from_secs(10)).unwrap();
    assert!(!other.call_tool("example_edit", json!({"path": toml_str(&file)})).unwrap().is_error);

    let mut reg = Registry::new(vec![Box::new(c)]);
    assert!(matches!(saved_check(&mut reg, &file), SavedCheck::Unsaved { document, connector } if document == "Bracket" && connector == "example"));
    other.call_tool("pdm_connector_save", json!({"path": toml_str(&file)})).unwrap();
    assert_eq!(saved_check(&mut reg, &file), SavedCheck::Saved);
}

#[test]
fn a_mapped_server_uses_its_own_tool_names_and_a_missing_tool_turns_off_only_its_operation() {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        r#"
[[connector]]
id = "native"
kind = "mcp"
extensions = ["exd"]
command = ["{plugin}", "--state", "{state}"]

[connector.operations.open]
tool = "app_open"
arguments = {{ file = "{{path}}", mode = "edit" }}

[connector.operations.open_read_only]
tool = "app_open"
arguments = {{ file = "{{path}}", mode = "view" }}

[connector.operations.open_documents]
tool = "app_docs"
result = "/payload/list"

[connector.operations.export]
tool = "app_export_that_does_not_exist"
"#,
        plugin = toml_str(Path::new(PLUGIN)),
        state = toml_str(&dir.path().join("state.json"))
    );
    let mut c = connector(&toml);
    match c.status() {
        ConnectorStatus::Limited(why) => assert!(why.contains("export") && why.contains("app_export_that_does_not_exist"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(c.operations(), [Operation::Open, Operation::OpenReadOnly, Operation::OpenDocuments].into_iter().collect());

    let file = dir.path().join("Plate.exd");
    c.open(&file, true).unwrap();
    let docs = c.open_documents().unwrap();
    assert_eq!((docs[0].name.as_str(), docs[0].read_only), ("Plate", Some(true)));
    assert!(matches!(c.export(&file, &file, "step"), Err(ConnectorError::Unsupported(Operation::Export, _))));
}

#[test]
fn a_server_that_wont_start_is_off_by_name() {
    let mut c = connector("[[connector]]\nid = \"gone\"\nkind = \"mcp\"\nprofile = \"plugin\"\ncommand = [\"C:/no/such/plugin.exe\"]\n");
    assert!(matches!(c.status(), ConnectorStatus::Off(why) if why.contains("plugin.exe")));
    assert!(c.operations().is_empty());
    assert!(matches!(c.open_documents(), Err(ConnectorError::Off(_))));
}

/// CamCraft's own MCP server, when it is installed here: its `get_job` mapped as the CAM job status.
#[test]
fn camcrafts_mcp_mapped_when_installed() {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        eprintln!("skipped: no LOCALAPPDATA");
        return;
    };
    let exe_buf = Path::new(&local).join("Programs").join("camcraft").join("camcraft-cli.exe");
    let exe = exe_buf.as_path();
    if !exe.exists() {
        eprintln!("skipped: {} isn't here", exe.display());
        return;
    }
    let toml = format!(
        "[[connector]]\nid = \"camcraft-mcp\"\nkind = \"mcp\"\nextensions = [\"camproj\"]\ncommand = [\"{}\", \"mcp\"]\n[connector.operations.cam_job_status]\ntool = \"get_job\"\n",
        toml_str(exe)
    );
    let mut c = connector(&toml);
    assert_eq!(c.status(), ConnectorStatus::Ready);
    assert_eq!(c.operations(), [Operation::CamJobStatus].into_iter().collect());
    let job = c.call(Operation::CamJobStatus, &json!({})).unwrap();
    assert!(job.is_object(), "get_job gives an object: {job}");
    assert!(c.tool_list().unwrap().len() > 50, "CamCraft serves its full tool table");
}
