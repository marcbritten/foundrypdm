//! `pdm-agent mcp --in-process` as a real process, driven by an MCP client over stdio. Change tools are
//! refused here (`PDM_AGENT_APPROVAL=deny`), since a test has no one to click Allow.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_mcp_lite::client::{LineTransport, McpClient};
use serde_json::json;
use std::process::Command;
use std::time::Duration;

#[test]
fn an_mcp_client_reads_the_pdm_and_a_change_is_refused_without_allow() {
    let root = tempfile::tempdir().unwrap();
    let server_dir = tempfile::tempdir().unwrap();
    {
        let s = MemoryServer::open_dir(server_dir.path()).unwrap();
        let who = Holder { user: "engineer".into(), host: "PC2".into() };
        s.add(&ProjectPath::new("Project A/Bracket.sc").unwrap(), b"v1", &who, &[]).unwrap();
    }

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pdm-agent"));
    cmd.arg("--root").arg(root.path()).arg("--dev-server").arg(server_dir.path()).arg("mcp").arg("--in-process").env("PDM_AGENT_APPROVAL", "deny").env("PDM_AGENT_DATA_DIR", root.path().join("agent-data"));
    let mut c = McpClient::start(Box::new(LineTransport::spawn_command(cmd).unwrap()), Duration::from_secs(20)).unwrap();
    assert_eq!(c.server_name, "pdm-agent");

    let tools = c.list_tools().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for want in ["pdm_status", "pdm_search", "pdm_check_out", "pdm_check_in"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }

    let found = c.call_tool("pdm_search", json!({"query": "bracket"})).unwrap();
    assert!(!found.is_error, "{}", found.text);
    assert_eq!(found.value()["items"][0]["path"], "Project A/Bracket.sc");

    let refused = c.call_tool("pdm_check_out", json!({"path": "Project A/Bracket.sc"})).unwrap();
    assert!(refused.is_error && refused.text.contains("Denied"), "{}", refused.text);
    drop(c);

    let s = MemoryServer::open_dir(server_dir.path()).unwrap();
    let item = s.find(&ProjectPath::new("Project A/Bracket.sc").unwrap()).unwrap().unwrap();
    assert!(item.lease.is_none(), "the refused check-out took no lease");
    assert!(!root.path().join("Project A").join("Bracket.sc").exists(), "and fetched nothing");
}
