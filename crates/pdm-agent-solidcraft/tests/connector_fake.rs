//! The SolidCraft connector against a fake SolidCraft channel on loopback, and with no channel.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorStatus, Operation};
use pdm_agent_solidcraft::connector::SolidCraftConnector;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A fake app that answers every connection until the test ends, and records requests.
fn fake_app(control_dir: &Path) -> Arc<Mutex<Vec<Value>>> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::write(control_dir.join("current.port"), format!("{port}\n")).unwrap();
    std::fs::write(control_dir.join(format!("{port}.token")), format!("{TOKEN}\n")).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let log = Arc::clone(&log);
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut authed = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    if !authed {
                        if req["token"] != TOKEN {
                            let _ = writer.write_all(b"{\"ok\":false,\"error\":\"unauthorized: wrong token\"}\n");
                            return;
                        }
                        authed = true;
                    }
                    log.lock().unwrap().push(req.clone());
                    let result = match req["method"].as_str() {
                        Some("document.revision") => json!({"document_id": "d-1", "revision": 7}),
                        Some("ui.documents") => json!({
                            "documents": [{"name": "Bracket", "dirty": false, "drawing": null}, {"name": "Plate", "dirty": true, "drawing": null}],
                            "active": 1, "read_only": false
                        }),
                        Some("engine.execute") if req["params"]["command"] == "doc.open" => json!({"read_only": req["params"]["params"]["read_only"]}),
                        _ => {
                            let reply = json!({"id": req["id"], "ok": false, "error": "unknown method"});
                            writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
                            continue;
                        }
                    };
                    let reply = json!({"id": req["id"], "ok": true, "result": result});
                    writer.write_all(format!("{reply}\n").as_bytes()).unwrap();
                }
            });
        }
    });
    seen
}

fn connector(control_dir: &Path, program: &str) -> SolidCraftConnector {
    let dir = control_dir.display().to_string().replace('\\', "/");
    let config = AgentConfig::from_toml(&format!(
        "[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\ncontrol_dir = \"{dir}\"\nprogram = \"{program}\"\n"
    ))
    .unwrap();
    SolidCraftConnector::from_config(&config.connectors[0])
}

#[test]
fn with_the_channel_on_it_lists_tabs_and_opens_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let seen = fake_app(dir.path());
    let mut c = connector(dir.path(), "C:/no/such/solidcraft.exe");

    assert_eq!(c.status(), ConnectorStatus::Ready);
    assert_eq!(c.operations(), [Operation::Open, Operation::OpenReadOnly, Operation::OpenDocuments, Operation::Export].into_iter().collect());
    assert!(c.lock_convention().is_some());

    let docs = c.open_documents().unwrap();
    assert_eq!(docs.iter().map(|d| (d.name.as_str(), d.dirty, d.active)).collect::<Vec<_>>(), vec![("Bracket", Some(false), false), ("Plate", Some(true), true)]);

    c.open(Path::new("C:/PDM/Old/Bracket.sc"), true).unwrap();
    let opened = seen.lock().unwrap().iter().find(|r| r["method"] == "engine.execute").cloned().unwrap();
    assert_eq!(opened["params"], json!({"command": "doc.open", "params": {"path": "C:/PDM/Old/Bracket.sc", "read_only": true}}));

    // One connection, authenticated once, carried the whole conversation.
    let tokens = seen.lock().unwrap().iter().filter(|r| r.get("token").is_some()).count();
    assert_eq!(tokens, 1);
}

#[test]
fn with_the_channel_off_it_narrows_to_launching() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = connector(dir.path(), "C:/no/such/solidcraft.exe");

    assert!(matches!(c.status(), ConnectorStatus::Limited(why) if why.contains("current.port")));
    // The STEP export runs solidcraft-cli, so it is offered with the channel off too.
    assert_eq!(c.operations(), [Operation::Open, Operation::Export].into_iter().collect());
    assert!(matches!(c.open_documents(), Err(ConnectorError::Unsupported(Operation::OpenDocuments, _))));
    assert!(matches!(c.open(Path::new("C:/PDM/A.sc"), true), Err(ConnectorError::Unsupported(Operation::OpenReadOnly, _))));
    // A plain open falls back to launching the program; this one doesn't exist.
    match c.open(Path::new("C:/PDM/A.sc"), false) {
        Err(ConnectorError::Failed(why)) => assert!(why.contains("couldn't start"), "{why}"),
        other => panic!("expected a failed launch, got {other:?}"),
    }
}

#[test]
fn the_default_configuration_handles_solidcraft_files() {
    let config = AgentConfig::default_config();
    let c = SolidCraftConnector::from_config(&config.connectors[0]);
    assert_eq!(c.info().extensions, vec!["sc", "solidcraft"]);
    assert_eq!(c.info().kind, "solidcraft");
}

#[cfg(not(windows))]
#[test]
fn reopen_without_a_channel_says_it_cannot_tell() {
    use pdm_agent_core::connector::Reopen;
    let dir = tempfile::tempdir().unwrap();
    let mut c = connector(dir.path(), "C:/no/such/solidcraft.exe");
    assert!(matches!(c.reopen_writable(Path::new("/w/a/box.sc")), Reopen::CannotTell(_)));
}
