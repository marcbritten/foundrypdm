//! `reopen::reopen_writable` against a fake SolidCraft on loopback. The fake follows the same
//! protocol as `panel_fake.rs`: one connection, one scripted reply per request.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::connector::Reopen;
use pdm_agent_solidcraft::channel::{ChannelError, Connection, Endpoint};
use pdm_agent_solidcraft::reopen::reopen_writable;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread::JoinHandle;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const FILE: &str = "/w/a/box.sc";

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

/// Read the next request, check it is `engine.execute` of `command` with `params`, and answer it.
fn expect(r: &mut BufReader<TcpStream>, w: &mut TcpStream, command: &str, params: Value, result: Value) {
    let req = read_request(r);
    assert_eq!(req["method"], "engine.execute", "{req}");
    assert_eq!(req["params"], json!({"command": command, "params": params}), "{req}");
    send(w, json!({"id": req["id"], "ok": true, "result": result}));
}

/// Read the next request, check it is `engine.execute` of `command`, and refuse it.
fn expect_refused(r: &mut BufReader<TcpStream>, w: &mut TcpStream, command: &str, params: Value) {
    let req = read_request(r);
    assert_eq!(req["method"], "engine.execute", "{req}");
    assert_eq!(req["params"], json!({"command": command, "params": params}), "{req}");
    send(w, json!({"id": req["id"], "ok": false, "error": "refused by the test"}));
}

/// The fake ends here: the client sends no request after the last expected one.
fn no_more(r: &mut BufReader<TcpStream>) {
    let mut rest = String::new();
    let n = r.read_line(&mut rest).unwrap();
    assert_eq!(n, 0, "an unexpected request: {rest}");
}

fn run(
    script: impl FnOnce(&mut BufReader<TcpStream>, &mut TcpStream) + Send + 'static,
    lock_open: &dyn Fn(&Path) -> bool,
) -> pdm_agent_solidcraft::channel::Result<Reopen> {
    let (ep, app) = fake(script);
    let mut c = Connection::connect(&ep).unwrap();
    let result = reopen_writable(&mut c, Path::new(FILE), false, lock_open);
    drop(c);
    app.join().unwrap();
    result
}

fn no_lock(_: &Path) -> bool {
    false
}

#[test]
fn a_read_only_clean_active_design_is_closed_and_opened_writable() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false, "document_id": "d-1"}));
            expect(r, w, "document.close", json!({"document_id": "d-1"}), json!({}));
            expect(r, w, "doc.open", json!({"path": FILE, "read_only": false}), json!({}));
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": false, "unsaved": false, "document_id": "d-2"}));
            no_more(r);
        },
        &no_lock,
    );
    assert_eq!(result.unwrap(), Reopen::Reopened);
}

#[test]
fn a_writable_active_design_is_left_alone() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": false, "unsaved": true, "document_id": "d-1"}));
            no_more(r);
        },
        &no_lock,
    );
    assert_eq!(result.unwrap(), Reopen::Nothing);
}

#[test]
fn a_read_only_design_with_unsaved_changes_is_left_alone() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": true, "document_id": "d-1"}));
            no_more(r);
        },
        &no_lock,
    );
    assert_eq!(result.unwrap(), Reopen::Unsaved);
}

#[test]
fn a_design_with_no_unsaved_flag_is_not_closed() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "document_id": "d-1"}));
            no_more(r);
        },
        &no_lock,
    );
    assert!(matches!(result.unwrap(), Reopen::CannotTell(_)));
}

#[test]
fn without_a_document_id_nothing_is_closed() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false}));
            no_more(r);
        },
        &no_lock,
    );
    assert!(matches!(result.unwrap(), Reopen::CannotTell(_)));
}

#[test]
fn a_refused_close_stops_the_step() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false, "document_id": "d-1"}));
            expect_refused(r, w, "document.close", json!({"document_id": "d-1"}));
            no_more(r);
        },
        &no_lock,
    );
    match result.unwrap() {
        Reopen::CannotTell(why) => assert!(why.contains("did not close"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_failed_open_after_the_close_says_that_the_design_is_closed() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false, "document_id": "d-1"}));
            expect(r, w, "document.close", json!({"document_id": "d-1"}), json!({}));
            expect_refused(r, w, "doc.open", json!({"path": FILE, "read_only": false}));
            no_more(r);
        },
        &no_lock,
    );
    assert!(matches!(result.unwrap(), Reopen::Closed(_)));
}

#[test]
fn a_design_that_opens_read_only_again_is_not_reported_as_reopened() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false, "document_id": "d-1"}));
            expect(r, w, "document.close", json!({"document_id": "d-1"}), json!({}));
            expect(r, w, "doc.open", json!({"path": FILE, "read_only": false}), json!({}));
            expect(r, w, "doc.info", json!({}), json!({"path": FILE, "read_only": true, "unsaved": false, "document_id": "d-3"}));
            no_more(r);
        },
        &no_lock,
    );
    match result.unwrap() {
        Reopen::CannotTell(why) => assert!(why.contains("read-only again"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// Another design with the same file name, in another folder, is active. The tab list has the file.
fn other_folder_active(r: &mut BufReader<TcpStream>, w: &mut TcpStream) {
    expect(r, w, "doc.info", json!({}), json!({"path": "/w/b/box.sc", "read_only": true, "unsaved": false, "document_id": "d-2"}));
    expect(
        r,
        w,
        "document.list",
        json!({}),
        json!({
            "documents": [
                {"document_id": "d-2", "name": "box", "path": "/w/b/box.sc", "active": true, "dirty": false},
                {"document_id": "d-1", "name": "box", "path": FILE, "active": false, "dirty": false}
            ],
            "active_document_id": "d-2",
            "start_page": false
        }),
    );
}

#[test]
fn a_read_only_tab_in_the_background_is_only_reported() {
    let result = run(
        |r, w| {
            other_folder_active(r, w);
            no_more(r);
        },
        &no_lock,
    );
    assert_eq!(result.unwrap(), Reopen::Background);
}

#[test]
fn a_background_tab_with_a_lock_file_is_writable_already() {
    let lock_open = |_: &Path| true;
    let result = run(
        |r, w| {
            other_folder_active(r, w);
            no_more(r);
        },
        &lock_open,
    );
    assert_eq!(result.unwrap(), Reopen::Nothing);
}

#[test]
fn a_design_that_is_not_open_is_left_alone() {
    let result = run(
        |r, w| {
            expect(r, w, "doc.info", json!({}), json!({"path": "/w/x/other.sc", "read_only": true, "unsaved": false, "document_id": "d-5"}));
            expect(
                r,
                w,
                "document.list",
                json!({}),
                json!({
                    "documents": [{"document_id": "d-5", "name": "other", "path": "/w/x/other.sc", "active": true, "dirty": false}],
                    "active_document_id": "d-5",
                    "start_page": false
                }),
            );
            no_more(r);
        },
        &no_lock,
    );
    assert_eq!(result.unwrap(), Reopen::NotOpen);
}

#[test]
fn an_error_from_doc_info_is_an_error() {
    let (ep, app) = fake(|r, w| {
        let req = read_request(r);
        send(w, json!({"id": req["id"], "ok": false, "error": "unknown command doc.info"}));
        no_more(r);
    });
    let mut c = Connection::connect(&ep).unwrap();
    let result = reopen_writable(&mut c, Path::new(FILE), false, &no_lock);
    drop(c);
    app.join().unwrap();
    assert!(matches!(result, Err(ChannelError::Refused(_))), "{result:?}");
}
