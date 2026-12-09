//! The channel client against a fake SolidCraft on loopback that follows
//! SolidCraft's `docs/control-protocol.md`: token on the first line only, replies by id, event
//! lines with no id.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_solidcraft::channel::{ChannelError, Connection, Endpoint, Event, Revision};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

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

#[test]
fn token_goes_on_the_first_request_only() {
    let (ep, app) = fake(|r, w| {
        let first = read_request(r);
        assert_eq!(first["token"], TOKEN);
        assert_eq!(first["method"], "document.revision");
        send(w, json!({"id": first["id"], "ok": true, "result": {"document_id": "d-1", "revision": 3}}));

        let second = read_request(r);
        assert!(second.get("token").is_none(), "later requests leave the token out");
        assert_eq!(second["method"], "engine.execute");
        assert_eq!(second["params"], json!({"command": "doc.open", "params": {"path": "C:/w/A.sc", "read_only": true}}));
        send(w, json!({"id": second["id"], "ok": true, "result": {"read_only": true}}));
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert_eq!(c.revision().unwrap(), Revision { document_id: "d-1".into(), revision: 3 });
    assert_eq!(c.open(std::path::Path::new("C:/w/A.sc"), true).unwrap(), json!({"read_only": true}));
    app.join().unwrap();
}

#[test]
fn a_bad_token_is_refused_by_name() {
    let (ep, app) = fake(|r, w| {
        let _ = read_request(r);
        send(w, json!({"ok": false, "error": "unauthorized: wrong token"}));
    });
    let mut c = Connection::connect(&ep).unwrap();
    match c.revision() {
        Err(ChannelError::Refused(e)) => assert!(e.starts_with("unauthorized"), "{e}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    app.join().unwrap();
}

#[test]
fn events_between_replies_are_kept_in_order() {
    let (ep, app) = fake(|r, w| {
        let sub = read_request(r);
        assert_eq!(sub["method"], "control.subscribe");
        send(w, json!({"id": sub["id"], "ok": true, "result": {"document_id": "d-1", "revision": 3}}));
        send(w, json!({"event": "design.changed", "params": {"document_id": "d-1", "revision": 4}}));
        send(w, json!({"event": "design.saved", "params": {"document_id": "d-1", "path": "C:/w/A.sc", "previous_path": null}}));

        let docs = read_request(r);
        assert_eq!(docs["method"], "ui.documents");
        send(w, json!({"event": "design.changed", "params": {"document_id": "d-2", "revision": 5}}));
        send(w, json!({"id": docs["id"], "ok": true, "result": {"active": 0}}));
        send(w, json!({"event": "something.new", "params": {"x": 1}}));
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert_eq!(c.subscribe().unwrap().revision, 3);
    assert_eq!(c.documents().unwrap(), json!({"active": 0}));

    let wait = Duration::from_secs(2);
    let mut got = Vec::new();
    while let Some(e) = c.next_event(wait).unwrap() {
        got.push(e);
        if got.len() == 4 {
            break;
        }
    }
    assert_eq!(
        got,
        vec![
            Event::DesignChanged(Revision { document_id: "d-1".into(), revision: 4 }),
            Event::DesignSaved { document_id: "d-1".into(), path: Some("C:/w/A.sc".into()), previous_path: None },
            Event::DesignChanged(Revision { document_id: "d-2".into(), revision: 5 }),
            Event::Other { event: "something.new".into(), params: json!({"x": 1}) },
        ]
    );
    app.join().unwrap();
}

#[test]
fn a_line_cut_by_the_wait_is_finished_later() {
    let (ep, app) = fake(|r, w| {
        let sub = read_request(r);
        send(w, json!({"id": sub["id"], "ok": true, "result": {"document_id": "d-1", "revision": 1}}));
        let line = format!("{}\n", json!({"event": "design.changed", "params": {"document_id": "d-1", "revision": 2}}));
        let (a, b) = line.split_at(line.len() / 2);
        w.write_all(a.as_bytes()).unwrap();
        w.flush().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        w.write_all(b.as_bytes()).unwrap();
        w.flush().unwrap();
        // Keep the connection open until the client has read it.
        let mut rest = String::new();
        let _ = r.read_line(&mut rest);
    });
    let mut c = Connection::connect(&ep).unwrap();
    c.subscribe().unwrap();
    assert_eq!(c.next_event(Duration::from_millis(100)).unwrap(), None);
    let e = c.next_event(Duration::from_secs(3)).unwrap();
    assert_eq!(e, Some(Event::DesignChanged(Revision { document_id: "d-1".into(), revision: 2 })));
    drop(c);
    app.join().unwrap();
}

#[test]
fn still_running_and_busy_are_not_failures() {
    let (ep, app) = fake(|r, w| {
        let a = read_request(r);
        send(w, json!({"id": a["id"], "ok": false, "running": true, "error": "timeout: fillet is still running; it will still apply"}));
        let b = read_request(r);
        send(w, json!({"id": b["id"], "ok": false, "busy": true, "error": "busy: request 1 is running"}));
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert!(matches!(c.execute("solid.fillet", json!({})), Err(ChannelError::StillRunning(_))));
    assert!(matches!(c.revision(), Err(ChannelError::Busy(_))));
    app.join().unwrap();
}

#[test]
fn a_closed_connection_is_a_protocol_error() {
    let (ep, app) = fake(|r, _w| {
        let _ = read_request(r);
    });
    let mut c = Connection::connect(&ep).unwrap();
    assert!(matches!(c.revision(), Err(ChannelError::Protocol(_))));
    app.join().unwrap();
}

#[test]
fn nothing_listening_is_not_running() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let ep = Endpoint { port, token: TOKEN.into(), token_file: None };
    assert!(matches!(Connection::connect(&ep), Err(ChannelError::NotRunning(_))));
}
