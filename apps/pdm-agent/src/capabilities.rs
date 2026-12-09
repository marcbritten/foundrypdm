//! What the PDM server says about itself (`GET /capabilities`), read at sign-in and at each
//! `serve` start. The agent keeps the last answer in `server-capabilities.json` in its data folder,
//! writes it to the log, and shows it in `pdm-agent status` and `pdm-agent agent-status`. Nothing
//! changes the agent's behavior yet: a server without the route keeps the usual behavior.

use serde_json::{Map, Value, json};
use pdm_agent_http::CapabilitiesRead;
use std::path::Path;
use std::time::Duration;

/// The file in the data folder that keeps the last answer.
pub const FILE: &str = "server-capabilities.json";

const NOT_OFFERED: &str = "server capabilities: none. The server has no public GET /capabilities, so the agent keeps its usual behavior.";

/// The text for the log and the console, for one read.
pub fn line(read: &CapabilitiesRead) -> String {
    match read {
        CapabilitiesRead::Known(c) => known_text(c.api, c.version.as_deref(), &c.features),
        CapabilitiesRead::NotOffered => NOT_OFFERED.to_string(),
        CapabilitiesRead::Unknown(why) => unknown_text(why),
    }
}

fn known_text(api: Option<u64>, version: Option<&str>, features: &[String]) -> String {
    let api = api.map_or_else(|| "unknown".to_string(), |a| a.to_string());
    let version = version.unwrap_or("unknown");
    let features = if features.is_empty() { "none".to_string() } else { features.join(", ") };
    format!("server capabilities: API {api}, server version {version}, features: {features}")
}

fn unknown_text(why: &str) -> String {
    format!("server capabilities: not read ({why}). The agent keeps its usual behavior.")
}

/// Write the answer for `url` to `<data_dir>/server-capabilities.json`. The data folder is made
/// when it is missing. Errors are text that names the file.
pub fn keep(data_dir: &Path, url: &str, read: &CapabilitiesRead) -> Result<(), String> {
    let mut record = Map::new();
    record.insert("server".into(), json!(url));
    record.insert("read_at".into(), json!(crate::daemon::utc_now()));
    match read {
        CapabilitiesRead::Known(c) => {
            record.insert("answer".into(), json!("known"));
            record.insert("api".into(), json!(c.api));
            record.insert("version".into(), json!(c.version));
            record.insert("features".into(), json!(c.features));
        }
        CapabilitiesRead::NotOffered => {
            record.insert("answer".into(), json!("not_offered"));
        }
        CapabilitiesRead::Unknown(why) => {
            record.insert("answer".into(), json!("unknown"));
            record.insert("why".into(), json!(why));
        }
    }
    let path = data_dir.join(FILE);
    std::fs::create_dir_all(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    let text = serde_json::to_string_pretty(&Value::Object(record)).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Read the server's capabilities once, keep the answer when there is a data folder, and return
/// the line for the log. A read or keep failure never fails the caller.
pub fn read_and_keep(data_dir: Option<&Path>, url: &str, timeout: Duration) -> String {
    let read = pdm_agent_http::read_capabilities(url, timeout.min(Duration::from_secs(10)));
    let mut text = line(&read);
    if let Some(Err(e)) = data_dir.map(|dir| keep(dir, url, &read)) {
        text.push_str(&format!(" The answer was not kept: {e}."));
    }
    text
}

/// The last kept answer for `url`, with the time it was read. `None` when there is no file, it
/// can't be read or parsed, or it is for another server address.
pub fn kept_line(data_dir: &Path, url: &str) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join(FILE)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if v["server"].as_str()? != url {
        return None;
    }
    let body = match v["answer"].as_str()? {
        "known" => {
            let features: Vec<String> = v["features"]
                .as_array()
                .map(|items| items.iter().filter_map(|f| f.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            known_text(v["api"].as_u64(), v["version"].as_str(), &features)
        }
        "not_offered" => NOT_OFFERED.to_string(),
        "unknown" => unknown_text(v["why"].as_str().unwrap_or("reason not kept")),
        _ => return None,
    };
    Some(format!("{body} (read {})", v["read_at"].as_str().unwrap_or("unknown time")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_http::Capabilities;

    const URL: &str = "https://pdm.example";

    fn known() -> CapabilitiesRead {
        CapabilitiesRead::Known(Capabilities {
            api: Some(1),
            version: Some("0.1.0".into()),
            features: vec!["events_stream".into(), "nc_programs".into()],
        })
    }

    #[test]
    fn line_has_three_forms() {
        assert_eq!(
            line(&known()),
            "server capabilities: API 1, server version 0.1.0, features: events_stream, nc_programs"
        );
        let empty = CapabilitiesRead::Known(Capabilities::default());
        assert_eq!(line(&empty), "server capabilities: API unknown, server version unknown, features: none");
        assert_eq!(line(&CapabilitiesRead::NotOffered), NOT_OFFERED);
        assert_eq!(
            line(&CapabilitiesRead::Unknown("connection refused".into())),
            "server capabilities: not read (connection refused). The agent keeps its usual behavior."
        );
    }

    #[test]
    fn keep_then_kept_line_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("data");
        for read in [known(), CapabilitiesRead::NotOffered, CapabilitiesRead::Unknown("timed out".into())] {
            keep(&folder, URL, &read).unwrap();
            let kept = kept_line(&folder, URL).unwrap();
            assert!(kept.starts_with(&line(&read)), "{kept} / {}", line(&read));
            assert!(kept.ends_with(')') && kept.contains("(read "), "{kept}");
        }
        let text = std::fs::read_to_string(folder.join(FILE)).unwrap();
        assert!(text.contains("\"answer\": \"unknown\"") && text.contains("\"why\": \"timed out\""), "{text}");
    }

    #[test]
    fn kept_line_is_none_for_another_server_or_no_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(kept_line(dir.path(), URL), None);
        keep(dir.path(), URL, &known()).unwrap();
        assert_eq!(kept_line(dir.path(), "https://other.example"), None);
        assert!(kept_line(dir.path(), URL).is_some());
    }

    #[test]
    fn read_and_keep_never_fails_and_keeps_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing listens on a closed port: the read fails, the line says so, and the file keeps it.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let text = read_and_keep(Some(dir.path()), &url, Duration::from_secs(2));
        assert!(text.starts_with("server capabilities: not read ("), "{text}");
        assert!(kept_line(dir.path(), &url).is_some());
        assert!(!read_and_keep(None, &url, Duration::from_secs(2)).contains("not kept"));
    }
}
