//! `panel::show_status` against a fake SolidCraft on loopback. The fake follows the same protocol
//! as `channel_fake.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_solidcraft::channel::{Connection, Endpoint};
use pdm_agent_solidcraft::panel::{SHOW_STATUS, show_status};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A fake app: accepts one connection and hands it to `script`.
fn fake(script: impl FnOnce(&mut BufReader<TcpStream>, &mut TcpStream) + Send + 'static) -> (Endpoint, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        script(&mut reader, &mut writer);
    });
    (Endpoint { port, token: TOKEN.into(), token_file: None }, handle)
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn send(writer: &mut TcpStream, v: Value) {
    writer.write_all(format!("{v}\n").as_bytes()).unwrap();
    writer.flush().unwrap();
}

/// The active design is the request's design: the status line is shown.
#[test]
fn the_status_is_shown_when_the_design_is_active() {
    let (ep, app) = fake(|r, w| {
        let list = read_request(r);
        assert_eq!(list["method"], "engine.execute");
        assert_eq!(list["params"], json!({"command": "document.list", "params": {}}));
        send(
            w,
            json!({"id": list["id"], "ok": true, "result": {
                "documents": [{"document_id": "d-1", "name": "box", "path": "/pdm/Job/box.sc", "active": true, "dirty": false}],
                "active_document_id": "d-1",
                "start_page": false
            }}),
        );

        let tools = read_request(r);
        assert_eq!(tools["params"], json!({"command": "plugin.tools", "params": {"name": "foundrypdm-panel.show-status"}}));
        send(w, json!({"id": tools["id"], "ok": true, "result": {"tools": [{"name": SHOW_STATUS, "approval": "appr-7"}]}}));

        let show = read_request(r);
        assert_eq!(
            show["params"],
            json!({"command": "foundrypdm-panel.show-status", "params": {"approval": "appr-7", "params": {"text": "Checked out. box.sc is yours."}}})
        );
        send(w, json!({"id": show["id"], "ok": true, "result": {}}));
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert!(show_status(&mut c, "/pdm/Job/box.sc", "Checked out. box.sc is yours.", false).unwrap());
    drop(c);
    app.join().unwrap();
}

/// Another design is active: only the list is asked, and nothing is shown.
#[test]
fn nothing_is_shown_when_another_design_is_active() {
    let (ep, app) = fake(|r, w| {
        let list = read_request(r);
        send(
            w,
            json!({"id": list["id"], "ok": true, "result": {
                "documents": [
                    {"document_id": "d-1", "name": "box", "path": "/pdm/Job/box.sc", "active": false, "dirty": false},
                    {"document_id": "d-2", "name": "lid", "path": "/pdm/Job/lid.sc", "active": true, "dirty": false}
                ],
                "active_document_id": "d-2",
                "start_page": false
            }}),
        );
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert!(!show_status(&mut c, "/pdm/Job/box.sc", "text", false).unwrap());
    drop(c);
    app.join().unwrap();
}

/// The plugin is not installed or is off: the tool list is empty, and no show call is sent.
#[test]
fn nothing_is_shown_when_the_plugin_has_no_tool() {
    let (ep, app) = fake(|r, w| {
        let list = read_request(r);
        send(
            w,
            json!({"id": list["id"], "ok": true, "result": {
                "documents": [{"document_id": "d-1", "name": "box", "path": "/pdm/Job/box.sc", "active": true, "dirty": false}],
                "active_document_id": "d-1",
                "start_page": false
            }}),
        );
        let tools = read_request(r);
        assert_eq!(tools["method"], "engine.execute");
        send(w, json!({"id": tools["id"], "ok": true, "result": {"tools": []}}));
        // No third request: the connection closes when the client drops it.
        let mut rest = String::new();
        let n = r.read_line(&mut rest).unwrap();
        assert_eq!(n, 0, "no show call: {rest}");
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert!(!show_status(&mut c, "/pdm/Job/box.sc", "text", false).unwrap());
    drop(c);
    app.join().unwrap();
}
