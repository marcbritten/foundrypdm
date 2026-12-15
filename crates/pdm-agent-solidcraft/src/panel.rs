//! The SolidCraft panel plugin (`foundrypdm-panel`) and its button requests.
//!
//! The plugin's source is `solidcraft-plugin/` in this repo. A button press appends a request to
//! the plugin's user settings file, `plugin-user-data/foundrypdm-panel.json` in SolidCraft's
//! settings folder. This module reads that file and checks each request.
//!
//! The agent only reads the file. It never writes, locks or creates it or its folder. SolidCraft
//! takes its lock with `try_lock`, so an agent write could fail the user's button press. The agent
//! keeps its own last-id state in its data folder, which [`save_last_id`] writes.

use pdm_agent_core::paths::ProjectPath;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::channel::Connection;

/// The plugin's id, as SolidCraft names it.
pub const PLUGIN_ID: &str = "foundrypdm-panel";
/// The plugin's tool that shows a status line in its panel.
pub const SHOW_STATUS: &str = "foundrypdm-panel.show-status";
/// How long each control channel call of [`show_in_solidcraft`] waits for its reply.
pub const SHOW_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// The largest settings file the agent reads. SolidCraft caps the map at 64 KiB.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// A press older than this when the agent reads it does not run. The user may no longer expect it.
pub const MAX_AGE_SECS: i64 = 120;

/// The operating system that decides where SolidCraft keeps its settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    MacOs,
    Other,
}

/// The operating system this agent runs on.
pub fn current() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Other
    }
}

/// The settings folder for `os`, the same rules as SolidCraft's `settings_dir()`
/// (`crates/engine/src/plugin/user_storage.rs` lines 16 to 35 at v0.65.0). `var` reads an environment variable and
/// `home` is the user's home folder.
pub fn settings_dir_for(os: Os, var: &dyn Fn(&str) -> Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(p) = var("SOLIDCRAFT_SETTINGS_DIR") {
        let p = PathBuf::from(p);
        return p.is_absolute().then_some(p);
    }
    match os {
        Os::Windows => var("APPDATA").map(|p| PathBuf::from(p).join("SolidCraft").join("data")),
        Os::MacOs => home.map(|h| h.join("Library/Application Support/SolidCraft")),
        Os::Other => var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home.map(|h| h.join(".local/share")))
            .map(|p| p.join("solidcraft")),
    }
}

/// The settings folder on this machine.
pub fn settings_dir() -> Option<PathBuf> {
    // `std::env::home_dir` is the only std call for the home folder.
    settings_dir_for(current(), &|k| std::env::var_os(k), std::env::home_dir())
}

/// The plugin's user settings file in `settings`.
pub fn requests_file(settings: &Path) -> PathBuf {
    settings.join("plugin-user-data").join(format!("{PLUGIN_ID}.json"))
}

/// One button press, as the plugin wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: u64,
    pub op: String,
    pub document_id: Option<String>,
    pub path: Option<String>,
    pub read_only: bool,
    pub unsaved: bool,
    pub at: Option<i64>,
}

/// Read the requests in a settings file. The file must be a JSON object. Elements without an
/// unsigned integer `id` are skipped. The result is sorted by id.
pub fn parse_requests(bytes: &[u8]) -> Result<Vec<Request>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| format!("the file is not JSON: {e}"))?;
    let obj = root.as_object().ok_or("the file is not a JSON object")?;
    let Some(list) = obj.get("requests") else {
        return Ok(Vec::new());
    };
    let list = list.as_array().ok_or("requests is not a list")?;
    let mut out: Vec<Request> = list.iter().filter_map(request_from).collect();
    out.sort_by_key(|r| r.id);
    Ok(out)
}

fn request_from(v: &Value) -> Option<Request> {
    let o = v.as_object()?;
    let id = o.get("id")?.as_u64()?;
    Some(Request {
        id,
        op: o.get("op").and_then(Value::as_str).unwrap_or_default().to_string(),
        document_id: o.get("document_id").and_then(Value::as_str).map(str::to_string),
        path: o.get("path").and_then(Value::as_str).map(str::to_string),
        read_only: o.get("read_only").and_then(Value::as_bool).unwrap_or(false),
        unsaved: o.get("unsaved").and_then(Value::as_bool).unwrap_or(false),
        at: o.get("at").and_then(Value::as_i64),
    })
}

/// The last request id that the agent handled, or `None` when it has no state.
pub fn load_last_id(file: &Path) -> Option<u64> {
    let bytes = std::fs::read(file).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get("last_id")?.as_u64()
}

/// Save the last request id. The file is written to `<file>.tmp` and renamed over `file`.
pub fn save_last_id(file: &Path, id: u64) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, json!({ "last_id": id }).to_string())?;
    std::fs::rename(&tmp, file)
}

/// Where the agent starts. A stored id wins. Without one, the agent starts after the highest
/// request that is there now, so no old request runs at the first start.
pub fn start_id(stored: Option<u64>, requests: &[Request]) -> u64 {
    stored.or_else(|| requests.iter().map(|r| r.id).max()).unwrap_or(0)
}

/// The requests after `last`, in id order. When the list's highest id is below `last`, the
/// plugin's data was reset: the result is every request, and the flag is `true`.
pub fn new_requests(last: u64, requests: &[Request]) -> (Vec<Request>, bool) {
    match requests.iter().map(|r| r.id).max() {
        Some(highest) if highest < last => (requests.to_vec(), true),
        _ => {
            let mut out: Vec<Request> = requests.iter().filter(|r| r.id > last).cloned().collect();
            out.sort_by_key(|r| r.id);
            (out, false)
        }
    }
}

/// What the agent does with one request.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Run the agent action `action` on `path`.
    Run { action: &'static str, path: PathBuf },
    /// Do not run it. Show `title` and `text`.
    Refuse { title: String, text: String },
}

/// Why a request is too old to run, or `None` when it may run. `at` is the time the plugin wrote
/// the press, and `now` is the current time, both in Unix seconds.
pub fn age_refusal(at: Option<i64>, now: i64) -> Option<String> {
    let Some(at) = at else {
        return Some("The request has no time, so the PDM agent did not run it. Press the button again.".into());
    };
    let age = now.saturating_sub(at);
    (age > MAX_AGE_SECS).then(|| {
        format!("The request is {age} s old, so the PDM agent did not run it. It runs only requests up to {MAX_AGE_SECS} s old. Press the button again.")
    })
}

/// Check one request before the agent runs it. `root` is the PDM folder and `now` is the current
/// time in Unix seconds.
pub fn check(req: &Request, root: &Path, now: i64) -> Verdict {
    let (action, label) = match req.op.as_str() {
        "checkout" => ("checkout", "Check out"),
        "checkin" => ("checkin", "Check in"),
        "undo-checkout" => ("undo-checkout", "Undo check-out"),
        "get-latest" => ("get", "Get latest"),
        other => {
            return Verdict::Refuse {
                title: "PDM request: not done".into(),
                text: format!("The PDM agent does not know the request {other}."),
            };
        }
    };
    let refuse = |text: String| Verdict::Refuse { title: format!("{label}: not done"), text };
    if let Some(text) = age_refusal(req.at, now) {
        return refuse(text);
    }
    let Some(path) = req.path.as_deref().filter(|p| !p.trim().is_empty()) else {
        return refuse("The design is not saved. Save it in the PDM folder first.".into());
    };
    if req.op == "checkin" && req.unsaved {
        // The file name, with either kind of separator.
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        return Verdict::Refuse {
            title: "Check in: not done".into(),
            text: format!("{name} has changes that are not saved. Save the design first."),
        };
    }
    let local = Path::new(path);
    let in_pdm = local.is_absolute() && ProjectPath::from_local(root, local).is_some();
    if !in_pdm {
        return refuse(format!("{path} is not in the PDM folder {}.", root.display()));
    }
    Verdict::Run { action, path: PathBuf::from(path) }
}

/// The text of a panel status line: the title, a period, and the text.
pub fn panel_text(title: &str, text: &str) -> String {
    format!("{title}. {text}")
}

/// Whether two paths name the same file. `\` and `/` are the same separator, and one trailing
/// separator is ignored. With `ignore_case`, the case does not count.
pub fn same_path(a: &str, b: &str, ignore_case: bool) -> bool {
    let norm = |s: &str| {
        let s = s.replace('\\', "/");
        let s = s.strip_suffix('/').unwrap_or(&s).to_string();
        if ignore_case { s.to_lowercase() } else { s }
    };
    norm(a) == norm(b)
}

/// Whether the request's design is the active design, from SolidCraft's `document.list` reply.
/// The active design is the one with `active_document_id`. Without a match, it is the one marked
/// `active`. With a `path`, the path decides. Without one, the `document_id` decides, so a design
/// that was never saved still matches.
pub fn is_active(list: &Value, path: Option<&str>, document_id: Option<&str>, ignore_case: bool) -> bool {
    let docs: &[Value] = list["documents"].as_array().map_or(&[], |v| v.as_slice());
    let by_id = list["active_document_id"].as_str().and_then(|id| docs.iter().find(|d| d["document_id"].as_str() == Some(id)));
    let doc = by_id.or_else(|| docs.iter().find(|d| d["active"] == true));
    match path.filter(|p| !p.trim().is_empty()) {
        Some(path) => match doc.and_then(|d| d["path"].as_str()) {
            Some(p) => same_path(p, path, ignore_case),
            None => false,
        },
        None => match document_id {
            Some(id) => doc.is_some_and(|d| d["document_id"].as_str() == Some(id)),
            None => false,
        },
    }
}

/// Show `text` in the plugin's panel, when the request's design is the active design. `Ok(false)`
/// when the design is not active or the plugin is not installed or is off.
pub fn show_status(conn: &mut Connection, req: &Request, text: &str, ignore_case: bool) -> crate::channel::Result<bool> {
    let list = conn.execute("document.list", json!({}))?;
    if !is_active(&list, req.path.as_deref(), req.document_id.as_deref(), ignore_case) {
        return Ok(false);
    }
    let tools = conn.execute("plugin.tools", json!({ "name": SHOW_STATUS }))?;
    let Some(approval) = tools["tools"][0]["approval"].as_str() else {
        return Ok(false);
    };
    conn.execute(SHOW_STATUS, json!({ "approval": approval, "params": { "text": text } }))?;
    Ok(true)
}

/// Show a status line in SolidCraft's panel. `false` on any error, or when the design is not
/// shown there. The design is found by the request's path, or by its `document_id` when the
/// request has no path.
pub fn show_in_solidcraft(req: &Request, text: &str) -> bool {
    let Ok(ep) = crate::channel::discover() else {
        return false;
    };
    let Ok(mut conn) = Connection::connect(&ep) else {
        return false;
    };
    // A short wait: a busy window must not hold the agent's watch, or its stop, for minutes.
    conn.set_reply_wait(SHOW_WAIT);
    show_status(&mut conn, req, text, cfg!(windows)).unwrap_or(false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        move |k: &str| map.get(k).cloned()
    }

    /// An absolute path on this system: `/x` on Unix, `C:/x` on Windows.
    fn abs(p: &str) -> String {
        if cfg!(windows) { format!("C:{p}") } else { p.to_string() }
    }

    /// A fixed "now" in Unix seconds, so the age tests do not depend on the clock.
    const NOW: i64 = 1_765_400_000;

    fn req(id: u64, op: &str, path: Option<&str>) -> Request {
        Request { id, op: op.into(), document_id: None, path: path.map(str::to_string), read_only: false, unsaved: false, at: Some(NOW) }
    }

    #[test]
    fn the_age_limit_refuses_a_missing_or_old_time_and_runs_the_rest() {
        assert_eq!(MAX_AGE_SECS, 120);
        assert_eq!(
            age_refusal(None, NOW),
            Some("The request has no time, so the PDM agent did not run it. Press the button again.".into())
        );
        assert!(age_refusal(Some(NOW - 121), NOW).is_some_and(|t| t.starts_with("The request is 121 s old")));
        assert_eq!(age_refusal(Some(NOW - 120), NOW), None);
        assert_eq!(age_refusal(Some(NOW + 30), NOW), None);
    }

    #[test]
    fn an_old_request_is_refused_with_its_age() {
        let mut r = req(1, "checkout", Some(&abs("/pdm/Job/a.sc")));
        r.at = Some(NOW - 600);
        assert_eq!(
            check(&r, Path::new(&abs("/pdm")), NOW),
            Verdict::Refuse {
                title: "Check out: not done".into(),
                text: "The request is 600 s old, so the PDM agent did not run it. It runs only requests up to 120 s old. Press the button again.".into(),
            }
        );
    }

    #[test]
    fn the_windows_settings_folder_is_under_appdata() {
        let e = env(&[("APPDATA", "/r/AppData/Roaming")]);
        assert_eq!(settings_dir_for(Os::Windows, &e, None), Some(PathBuf::from("/r/AppData/Roaming/SolidCraft/data")));
        assert_eq!(settings_dir_for(Os::Windows, &env(&[]), None), None);
    }

    #[test]
    fn the_macos_settings_folder_is_under_the_home_folder() {
        let e = env(&[]);
        assert_eq!(settings_dir_for(Os::MacOs, &e, Some("/h/u".into())), Some(PathBuf::from("/h/u/Library/Application Support/SolidCraft")));
        assert_eq!(settings_dir_for(Os::MacOs, &e, None), None);
    }

    #[test]
    fn the_other_settings_folder_uses_xdg_data_home_or_the_home_folder() {
        let xdg = env(&[("XDG_DATA_HOME", abs("/x/data").as_str())]);
        assert_eq!(settings_dir_for(Os::Other, &xdg, Some("/h/u".into())), Some(PathBuf::from(abs("/x/data")).join("solidcraft")));
        let rel = env(&[("XDG_DATA_HOME", "data")]);
        assert_eq!(settings_dir_for(Os::Other, &rel, Some("/h/u".into())), Some(PathBuf::from("/h/u/.local/share/solidcraft")));
        assert_eq!(settings_dir_for(Os::Other, &env(&[]), None), None);
    }

    #[test]
    fn the_override_wins_when_absolute_and_gives_none_otherwise() {
        let over = env(&[("SOLIDCRAFT_SETTINGS_DIR", abs("/o/sc").as_str()), ("XDG_DATA_HOME", "/x")]);
        assert_eq!(settings_dir_for(Os::Other, &over, Some("/h".into())), Some(PathBuf::from(abs("/o/sc"))));
        let rel = env(&[("SOLIDCRAFT_SETTINGS_DIR", "sc"), ("XDG_DATA_HOME", "/x")]);
        assert_eq!(settings_dir_for(Os::Other, &rel, Some("/h".into())), None);
        let empty = env(&[("SOLIDCRAFT_SETTINGS_DIR", ""), ("APPDATA", "/r")]);
        assert_eq!(settings_dir_for(Os::Windows, &empty, None), None);
        assert_eq!(settings_dir_for(Os::MacOs, &empty, Some("/h".into())), None);
    }

    #[test]
    fn the_requests_file_is_in_the_plugin_user_data_folder() {
        assert_eq!(requests_file(Path::new("/s")), PathBuf::from("/s/plugin-user-data/foundrypdm-panel.json"));
    }

    #[test]
    fn a_good_file_parses_and_sorts_by_id() {
        let bytes = br#"{"last_id": 3, "requests": [
            {"id": 3, "op": "checkin", "document_id": "d-3", "path": "/p/b.sc", "read_only": false, "unsaved": true, "at": 5},
            {"id": 1, "op": "checkout", "document_id": "d-1", "path": "/p/a.sc", "read_only": true, "unsaved": false, "at": 4}
        ]}"#;
        let list = parse_requests(bytes).unwrap();
        assert_eq!(list.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(list[0], Request { id: 1, op: "checkout".into(), document_id: Some("d-1".into()), path: Some("/p/a.sc".into()), read_only: true, unsaved: false, at: Some(4) });
        assert!(list[1].unsaved);
    }

    #[test]
    fn a_file_without_requests_is_empty_and_a_bad_one_is_an_error() {
        assert_eq!(parse_requests(br#"{"last_id": 0}"#).unwrap(), Vec::new());
        assert!(parse_requests(b"[]").is_err());
        assert!(parse_requests(b"not json").is_err());
        assert!(parse_requests(br#"{"requests": {"id": 1}}"#).is_err());
        assert!(parse_requests(br#"{"requests": null}"#).is_err());
    }

    #[test]
    fn bad_elements_are_skipped_and_odd_fields_get_defaults() {
        let bytes = br#"{"requests": [
            "text", {"op": "checkout"}, {"id": -1, "op": "checkout"}, {"id": "2"},
            {"id": 7, "path": null, "read_only": "yes", "unsaved": 1, "document_id": 4}
        ]}"#;
        let list = parse_requests(bytes).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], Request { id: 7, op: String::new(), document_id: None, path: None, read_only: false, unsaved: false, at: None });
    }

    #[test]
    fn the_start_id_is_the_stored_id_then_the_highest_request_then_zero() {
        let reqs = [req(2, "checkout", None), req(5, "checkin", None)];
        assert_eq!(start_id(Some(9), &reqs), 9);
        assert_eq!(start_id(None, &reqs), 5);
        assert_eq!(start_id(None, &[]), 0);
    }

    #[test]
    fn new_requests_are_the_ones_after_the_last_id() {
        let reqs = [req(1, "checkout", None), req(2, "checkin", None), req(3, "undo-checkout", None)];
        let (new, reset) = new_requests(1, &reqs);
        assert!(!reset);
        assert_eq!(new.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn nothing_new_gives_an_empty_list() {
        let reqs = [req(1, "checkout", None)];
        assert_eq!(new_requests(1, &reqs), (Vec::new(), false));
        assert_eq!(new_requests(4, &[]), (Vec::new(), false));
    }

    #[test]
    fn a_reset_gives_every_request() {
        let reqs = [req(1, "checkout", None), req(2, "checkin", None)];
        let (all, reset) = new_requests(10, &reqs);
        assert!(reset);
        assert_eq!(all, reqs.to_vec());
    }

    #[test]
    fn the_last_id_survives_a_restart_and_a_bad_file_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("solidcraft-panel.json");
        assert_eq!(load_last_id(&file), None);
        save_last_id(&file, 42).unwrap();
        assert_eq!(load_last_id(&file), Some(42));
        assert!(!dir.path().join("sub").join("solidcraft-panel.json.tmp").exists());
        std::fs::write(&file, b"{bad").unwrap();
        assert_eq!(load_last_id(&file), None);
    }

    #[test]
    fn a_request_that_is_not_saved_is_refused_by_name() {
        let root = Path::new("/pdm");
        assert_eq!(
            check(&req(1, "checkout", None), root, NOW),
            Verdict::Refuse { title: "Check out: not done".into(), text: "The design is not saved. Save it in the PDM folder first.".into() }
        );
        assert!(matches!(check(&req(1, "get-latest", Some("  ")), root, NOW), Verdict::Refuse { title, .. } if title == "Get latest: not done"));
    }

    #[test]
    fn an_unsaved_check_in_is_refused_with_the_file_name() {
        let mut r = req(1, "checkin", Some("/pdm/Job/box.sc"));
        r.unsaved = true;
        assert_eq!(
            check(&r, Path::new("/pdm"), NOW),
            Verdict::Refuse { title: "Check in: not done".into(), text: "box.sc has changes that are not saved. Save the design first.".into() }
        );
    }

    #[test]
    fn a_path_outside_the_pdm_folder_is_refused() {
        let (root, elsewhere) = (abs("/pdm"), abs("/elsewhere/a.sc"));
        let root = Path::new(&root);
        let outside = check(&req(1, "checkout", Some(&elsewhere)), root, NOW);
        let text = format!("{elsewhere} is not in the PDM folder {}.", root.display());
        assert_eq!(outside, Verdict::Refuse { title: "Check out: not done".into(), text });
        let relative = check(&req(1, "checkout", Some("Job/a.sc")), root, NOW);
        assert!(matches!(relative, Verdict::Refuse { title, .. } if title == "Check out: not done"));
        let same_folder = check(&req(1, "checkout", Some(&abs("/pdm"))), root, NOW);
        assert!(matches!(same_folder, Verdict::Refuse { .. }));
    }

    #[test]
    fn an_unknown_op_is_refused() {
        assert_eq!(
            check(&req(1, "nonsense", Some("/pdm/a.sc")), Path::new("/pdm"), NOW),
            Verdict::Refuse { title: "PDM request: not done".into(), text: "The PDM agent does not know the request nonsense.".into() }
        );
    }

    #[test]
    fn each_known_op_runs_its_action() {
        let (root, file) = (abs("/pdm"), abs("/pdm/Job/a.sc"));
        let cases = [("checkout", "checkout"), ("checkin", "checkin"), ("undo-checkout", "undo-checkout"), ("get-latest", "get")];
        for (op, action) in cases {
            assert_eq!(check(&req(1, op, Some(&file)), Path::new(&root), NOW), Verdict::Run { action, path: PathBuf::from(&file) }, "{op}");
        }
    }

    #[test]
    fn panel_text_joins_title_and_text() {
        assert_eq!(panel_text("Checked out", "box.sc is yours."), "Checked out. box.sc is yours.");
    }

    #[test]
    fn same_path_ignores_separators_and_one_trailing_slash() {
        assert!(same_path("C:\\w\\A.sc", "C:/w/A.sc", false));
        assert!(same_path("/w/Job/", "/w/Job", false));
        assert!(!same_path("/w/Job//", "/w/Job", false));
        assert!(!same_path("/w/a.sc", "/w/A.sc", false));
        assert!(same_path("/w/a.sc", "/w/A.sc", true));
    }

    fn listing(active_id: Option<&str>, docs: Value) -> Value {
        json!({"documents": docs, "active_document_id": active_id, "start_page": false})
    }

    #[test]
    fn the_active_design_is_the_one_with_the_active_id() {
        let docs = json!([
            {"document_id": "d-1", "name": "a", "path": "/pdm/a.sc", "active": false, "dirty": false},
            {"document_id": "d-2", "name": "b", "path": "/pdm/b.sc", "active": true, "dirty": false}
        ]);
        assert!(is_active(&listing(Some("d-1"), docs.clone()), Some("/pdm/a.sc"), None, false));
        assert!(!is_active(&listing(Some("d-1"), docs.clone()), Some("/pdm/b.sc"), None, false));
        assert!(is_active(&listing(None, docs.clone()), Some("/pdm/b.sc"), None, false));
    }

    #[test]
    fn an_active_design_with_no_path_is_not_the_request() {
        let docs = json!([{"document_id": "d-1", "name": "new", "path": null, "active": true, "dirty": true}]);
        assert!(!is_active(&listing(Some("d-1"), docs), Some("/pdm/new.sc"), None, false));
    }

    #[test]
    fn the_case_rule_applies_to_the_active_path() {
        let docs = json!([{"document_id": "d-1", "name": "a", "path": "/PDM/A.sc", "active": true, "dirty": false}]);
        assert!(!is_active(&listing(Some("d-1"), docs.clone()), Some("/pdm/a.sc"), None, false));
        assert!(is_active(&listing(Some("d-1"), docs), Some("/pdm/a.sc"), None, true));
    }

    #[test]
    fn an_unsaved_design_is_found_by_its_document_id_when_there_is_no_path() {
        let docs = json!([{"document_id": "d-7", "name": "new", "path": null, "active": true, "dirty": true}]);
        assert!(is_active(&listing(Some("d-7"), docs.clone()), None, Some("d-7"), false));
        assert!(!is_active(&listing(Some("d-7"), docs.clone()), None, Some("d-8"), false));
        assert!(!is_active(&listing(Some("d-7"), docs.clone()), None, None, false));
        assert!(!is_active(&listing(Some("d-7"), docs.clone()), Some("  "), None, false));
        // The path decides when there is one, even when the document_id matches.
        let saved = json!([{"document_id": "d-7", "name": "a", "path": "/pdm/a.sc", "active": true, "dirty": false}]);
        assert!(!is_active(&listing(Some("d-7"), saved), Some("/pdm/other.sc"), Some("d-7"), false));
    }

}
