//! The client against the server over in-process pipes and over TCP, and against a fake
//! Streamable HTTP server (JSON and server-sent-event answers, session header).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_mcp_lite::client::{Endpoint, LineTransport, McpClient, McpError};
use pdm_agent_mcp_lite::server::{Handler, Tool, ToolOutput, serve};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Echo;

impl Handler for Echo {
    fn server_info(&self) -> (String, String) {
        ("echo".into(), "1.0".into())
    }
    fn tools(&mut self) -> Vec<Tool> {
        vec![
            Tool { name: "echo".into(), description: "says it back".into(), input_schema: json!({"type": "object"}), read_only: true },
            Tool { name: "fail".into(), description: "always fails".into(), input_schema: json!({"type": "object"}), read_only: false },
        ]
    }
    fn call(&mut self, name: &str, arguments: &Value) -> Option<ToolOutput> {
        match name {
            "echo" => Some(ToolOutput::ok(json!({"said": arguments}))),
            "fail" => Some(ToolOutput::error("refused on purpose")),
            _ => None,
        }
    }
}

fn exercise(c: &mut McpClient) {
    assert_eq!((c.server_name.as_str(), c.server_version.as_str()), ("echo", "1.0"));
    let tools = c.list_tools().unwrap();
    assert_eq!(tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["echo", "fail"]);
    let r = c.call_tool("echo", json!({"x": 1})).unwrap();
    assert!(!r.is_error);
    assert_eq!(r.value(), json!({"said": {"x": 1}}));
    let r = c.call_tool("fail", json!({})).unwrap();
    assert!(r.is_error);
    assert_eq!(r.text, "refused on purpose");
    assert!(matches!(c.call_tool("nope", json!({})), Err(McpError::Rpc { code: -32602, .. })));
}

#[test]
fn client_and_server_over_pipes() {
    let (to_server_r, to_server_w) = std::io::pipe().unwrap();
    let (to_client_r, to_client_w) = std::io::pipe().unwrap();
    let server = std::thread::spawn(move || serve(&mut Echo, BufReader::new(to_server_r), to_client_w).unwrap());
    let mut c = McpClient::start(Box::new(LineTransport::from_rw(to_client_r, to_server_w)), Duration::from_secs(5)).unwrap();
    exercise(&mut c);
    drop(c);
    server.join().unwrap();
}

#[test]
fn client_and_server_over_tcp() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let _ = serve(&mut Echo, reader, stream);
    });
    let mut c = McpClient::connect(&Endpoint::Tcp { host: "127.0.0.1".into(), port }, Duration::from_secs(5)).unwrap();
    exercise(&mut c);
}

#[test]
fn a_request_from_the_server_is_answered_and_the_call_goes_on() {
    let (to_server_r, to_server_w) = std::io::pipe().unwrap();
    let (to_client_r, mut to_client_w) = std::io::pipe().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        let mut lines = BufReader::new(to_server_r).lines();
        let mut send = |v: Value| {
            to_client_w.write_all(format!("{v}\n").as_bytes()).unwrap();
            to_client_w.flush().unwrap();
        };
        while let Some(Ok(line)) = lines.next() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            log.lock().unwrap().push(msg.clone());
            match msg["method"].as_str() {
                Some("initialize") => send(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": "asker"}}})),
                Some("tools/call") => {
                    send(json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "working"}}));
                    send(json!({"jsonrpc": "2.0", "id": 99, "method": "roots/list"}));
                    send(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"content": [{"type": "text", "text": "done"}]}}));
                }
                _ => {}
            }
        }
    });
    let mut c = McpClient::start(Box::new(LineTransport::from_rw(to_client_r, to_server_w)), Duration::from_secs(5)).unwrap();
    assert_eq!(c.call_tool("t", json!({})).unwrap().text, "done");
    std::thread::sleep(Duration::from_millis(200));
    let answered = seen.lock().unwrap().iter().any(|m| m["id"] == 99 && m["error"]["code"] == -32601);
    assert!(answered, "the server's roots/list got a method-not-found answer");
}

/// A fake Streamable HTTP server: one request per connection.
fn fake_http(log: Arc<Mutex<Vec<(String, Value)>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut headers = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let msg: Value = serde_json::from_slice(&body).unwrap();
            log.lock().unwrap().push((headers.to_ascii_lowercase(), msg.clone()));
            let respond = |stream: &mut TcpStream, status: &str, ct: &str, extra: &str, body: String| {
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n", body.len());
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body.as_bytes()).unwrap();
            };
            match msg["method"].as_str() {
                Some("initialize") => respond(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    "Mcp-Session-Id: s-123\r\n",
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": "fake-http", "version": "9"}}}).to_string(),
                ),
                Some("notifications/initialized") => respond(&mut stream, "202 Accepted", "application/json", "", String::new()),
                Some("tools/list") => {
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"data": "listing"}});
                    let answer = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": [{"name": "fusion_like", "inputSchema": {"type": "object"}}]}});
                    respond(&mut stream, "200 OK", "text/event-stream", "", format!("event: message\ndata: {note}\n\nevent: message\ndata: {answer}\n\n"));
                }
                Some("tools/call") => respond(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    "",
                    json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"content": [{"type": "text", "text": "{\"documents\": []}"}]}}).to_string(),
                ),
                _ => respond(&mut stream, "400 Bad Request", "text/plain", "", "unexpected".into()),
            }
        }
    });
    port
}

#[test]
fn streamable_http_with_json_events_and_a_session() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let port = fake_http(Arc::clone(&log));
    let mut c = McpClient::connect(&Endpoint::Http { url: format!("http://127.0.0.1:{port}/mcp") }, Duration::from_secs(5)).unwrap();
    assert_eq!(c.server_name, "fake-http");
    let tools = c.list_tools().unwrap();
    assert_eq!(tools[0].name, "fusion_like");
    assert_eq!(c.call_tool("fusion_like", json!({})).unwrap().value(), json!({"documents": []}));

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 4);
    assert!(!log[0].0.contains("mcp-session-id"), "the first request has no session yet");
    for (headers, msg) in &log[1..] {
        assert!(headers.contains("mcp-session-id: s-123"), "{} lacks the session: {headers}", msg["method"]);
        assert!(headers.contains("mcp-protocol-version: 2025-06-18"), "{headers}");
        assert!(headers.contains("accept: application/json, text/event-stream"), "{headers}");
    }
}

#[test]
fn an_http_error_status_is_named() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // Read the whole request first, so the close doesn't reset the client mid-send.
        let mut reader = BufReader::new(s.try_clone().unwrap());
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).unwrap();
        s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\nConnection: close\r\n\r\nno way").unwrap();
    });
    match McpClient::connect(&Endpoint::Http { url: format!("http://127.0.0.1:{port}/mcp") }, Duration::from_secs(5)) {
        Err(McpError::Http { status: 403, body }) => assert_eq!(body, "no way"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("expected an HTTP error"),
    }
}

#[test]
fn a_redirect_is_never_followed() {
    // The place a redirect points to: it must never be reached.
    let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
    let elsewhere_port = elsewhere.local_addr().unwrap().port();
    elsewhere.set_nonblocking(true).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(s.try_clone().unwrap());
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).unwrap();
        let reply = format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{elsewhere_port}/mcp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        s.write_all(reply.as_bytes()).unwrap();
    });
    match McpClient::connect(&Endpoint::Http { url: format!("http://127.0.0.1:{port}/mcp") }, Duration::from_secs(5)) {
        Err(McpError::Http { status: 302, body }) => assert!(body.contains("doesn't follow"), "{body}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("a redirect was followed"),
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(elsewhere.accept().is_err(), "nothing reached the redirect's target");
}

#[test]
fn a_tcp_client_lets_go_when_done_so_a_one_client_server_serves_the_next() {
    // Like CamCraft's live port: one client at a time, the next served once the first is gone.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let reader = BufReader::new(stream.try_clone().unwrap());
            let _ = serve(&mut Echo, reader, stream);
        }
    });
    // Many clients, because the fault this guards against came only now and then: on Windows a
    // socket copy made just after the connect could fail to shut down, and the server then waited.
    for _ in 0..50 {
        let mut c = McpClient::connect(&Endpoint::Tcp { host: "127.0.0.1".into(), port }, Duration::from_secs(3)).unwrap();
        assert_eq!(c.list_tools().unwrap().len(), 2);
    }
}
