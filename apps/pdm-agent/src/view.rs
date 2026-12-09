//! The always-running agent's state as text: what `agent-status` prints, what the status window
//! shows, and the tray icon's tooltip. Built from the agent's `status` answer (JSON), so the
//! window and the command show the same thing.

use serde_json::Value;
use std::fmt::Write;

fn text(s: &Value, key: &str) -> String {
    match &s[key] {
        Value::String(t) => t.clone(),
        Value::Null => "-".into(),
        other => other.to_string(),
    }
}

fn list<'a>(s: &'a Value, section: &str, key: &str) -> &'a [Value] {
    s[section][key].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// Lines of `label: value`, then the local root's lists, then warnings.
pub fn status_text(s: &Value) -> String {
    let mut out = String::new();
    let mut line = |label: &str, value: String| {
        let _ = writeln!(out, "{:<14}{value}", format!("{label}:"));
    };
    line("state", text(s, "state"));
    line("signed in as", s["user"].as_str().unwrap_or("-").to_string());
    line("role", s["role"].as_str().unwrap_or("-").to_string());
    line("server", text(s, "server"));
    line("local root", text(s, "root"));
    line("process", format!("{}  (version {}), since {}", s["pid"], text(s, "version"), text(s, "started")));
    let busy = if s["busy"] == Value::Bool(true) { " (one in progress)" } else { "" };
    line("requests", format!("{}{busy}", s["requests"]));
    if let Some(doing) = s["doing"].as_str().filter(|d| !d.is_empty()) {
        line("busy", doing.to_string());
    }
    line("last check", s["last_check"].as_str().unwrap_or("-").to_string());
    line("last renewal", s["last_renewal"].as_str().unwrap_or("-").to_string());

    let checked_out = list(s, "local", "checked_out");
    let count = |state: &str| checked_out.iter().filter(|f| f["state"] == state).count();
    let mut parts = Vec::new();
    if count("changed") > 0 {
        parts.push(format!("{} to check in", count("changed")));
    }
    if count("unsaved") > 0 {
        parts.push(format!("{} with unsaved changes", count("unsaved")));
    }
    if count("not known") > 0 {
        parts.push(format!("{} not known if saved", count("not known")));
    }
    let total = if parts.is_empty() { checked_out.len().to_string() } else { format!("{}, {}", checked_out.len(), parts.join(", ")) };
    let _ = writeln!(out, "\nChecked out ({total}):");
    if checked_out.is_empty() {
        let _ = writeln!(out, "  none");
    }
    for f in checked_out {
        let state = match f["state"].as_str() {
            Some("changed") => "changed, not checked in yet",
            Some("missing") => "missing from this computer",
            _ => "unchanged",
        };
        // A note says what the state means for this file, in place of the state words.
        let words = f["note"].as_str().unwrap_or(state);
        let open = f["open_in"].as_str().map(|by| format!("; open in {by}")).unwrap_or_default();
        let _ = writeln!(out, "  {}  {words}{open}", f["path"].as_str().unwrap_or_default());
    }
    let mut section = |title: &str, items: Vec<String>| {
        if !items.is_empty() {
            let _ = writeln!(out, "\n{title} ({}):", items.len());
            for i in items {
                let _ = writeln!(out, "  {i}");
            }
        }
    };
    let strings = |key: &str| list(s, "local", key).iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
    section("Changed here without a check-out", strings("changed_not_checked_out"));
    section("Saved here, not in the PDM", strings("not_in_pdm"));
    let shown: Vec<&str> = checked_out.iter().filter_map(|f| f["path"].as_str()).collect();
    section(
        "Open in a program",
        list(s, "local", "open")
            .iter()
            .filter(|o| !shown.contains(&o["path"].as_str().unwrap_or_default()))
            .map(|o| format!("{}  {}", o["path"].as_str().unwrap_or_default(), o["by"].as_str().unwrap_or_default()))
            .collect(),
    );
    section("CAM models that aren't their pinned version (re-pin with cam-refresh)", strings("cam_models_replaced"));
    section("CAM job folders, latest first", strings("cam"));
    section("Warnings", s["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect());
    out
}

/// One tray menu item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Who,
    SignIn,
    CheckInAll,
    GetAll,
    PullPrograms,
    Portal,
    Folder,
    Show,
    Log,
    LoginStart,
    Stop,
}

/// A tray menu item, top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub cmd: Cmd,
    pub label: String,
    pub enabled: bool,
    pub checked: bool,
    pub separator_before: bool,
}

/// What the tray knows besides the status.
pub struct MenuFacts {
    /// `floor_dir` is set: Pull released programs is offered.
    pub floor: bool,
    /// A portal address is known: Open the portal is offered.
    pub portal: bool,
    /// The agent has a server to sign in to.
    pub can_sign_in: bool,
    /// The agent starts at Windows sign-in.
    pub login_start: bool,
}

fn item(cmd: Cmd, label: &str, enabled: bool, separator_before: bool) -> MenuItem {
    MenuItem { cmd, label: label.to_string(), enabled, checked: false, separator_before }
}

/// The tray menu's items for the agent's status (`None` when it does not answer).
pub fn menu_items(s: Option<&Value>, facts: &MenuFacts) -> Vec<MenuItem> {
    let ready = s.is_some_and(|s| s["state"] == "ready");
    let state = s.and_then(|s| s["state"].as_str()).unwrap_or_default();
    let user = s.and_then(|s| s["user"].as_str()).filter(|u| !u.is_empty());
    let role = s.and_then(|s| s["role"].as_str()).filter(|r| !r.is_empty());
    let who = match (s, user, role) {
        (None, _, _) => "The PDM agent is not answering".to_string(),
        (Some(_), Some(user), Some(role)) => format!("Signed in as {user} ({role})"),
        (Some(_), Some(user), None) => format!("Signed in as {user}"),
        (Some(_), None, _) if state.contains("not signed in") => "Not signed in".to_string(),
        (Some(_), None, _) => {
            if state.chars().count() > 60 {
                format!("Not connected: {}...", state.chars().take(60).collect::<String>())
            } else {
                format!("Not connected: {state}")
            }
        }
    };
    let mut items = vec![item(Cmd::Who, &who, false, false)];
    if facts.can_sign_in && s.is_some() && user.is_none() && state != "starting" {
        items.push(item(Cmd::SignIn, "Sign in", true, false));
    }
    if matches!(role, None | Some("editor" | "admin")) {
        items.push(item(Cmd::CheckInAll, "Check in all changed files", ready, true));
    }
    items.push(item(Cmd::GetAll, "Get latest for all files", ready, false));
    if facts.floor {
        items.push(item(Cmd::PullPrograms, "Pull released programs", ready, false));
    }
    if facts.portal {
        items.push(item(Cmd::Portal, "Open the portal", true, true));
    }
    items.push(item(Cmd::Folder, "Open the PDM folder", true, !facts.portal));
    items.push(item(Cmd::Show, "Show status", true, false));
    items.push(item(Cmd::Log, "Open the log", true, false));
    items.push(MenuItem { cmd: Cmd::LoginStart, label: "Start at Windows sign-in".into(), enabled: true, checked: facts.login_start, separator_before: true });
    items.push(item(Cmd::Stop, "Stop the agent", true, true));
    items
}

/// The tray icon's tooltip (Windows keeps 127 characters).
pub fn tooltip(s: Option<&Value>) -> String {
    let t = match s {
        None => "PDM agent: not answering".to_string(),
        Some(s) if s["state"] == "ready" && s["doing"].as_str().is_some_and(|d| !d.is_empty()) => {
            format!("PDM agent: busy: {}", s["doing"].as_str().unwrap_or_default())
        }
        Some(s) if s["state"] == "ready" => {
            let checked_out = list(s, "local", "checked_out");
            let to_check_in = checked_out.iter().filter(|f| f["state"] == "changed").count();
            let unsaved = checked_out.iter().filter(|f| f["state"] == "unsaved").count();
            let not_known = checked_out.iter().filter(|f| f["state"] == "not known").count();
            let mut t = format!("PDM agent: ready, {} checked out", checked_out.len());
            if to_check_in > 0 {
                let _ = write!(t, ", {to_check_in} to check in");
            }
            if unsaved > 0 {
                let _ = write!(t, ", {unsaved} with unsaved changes");
            }
            if not_known > 0 {
                let _ = write!(t, ", {not_known} not known if saved");
            }
            let changed = list(s, "local", "changed_not_checked_out").len();
            if changed > 0 {
                let _ = write!(t, ", {changed} changed without a check-out");
            }
            let models = list(s, "local", "cam_models_replaced").len();
            if models > 0 {
                let _ = write!(t, ", {models} CAM model(s) replaced");
            }
            t
        }
        Some(s) => format!("PDM agent: {}", s["state"].as_str().unwrap_or("?")),
    };
    if t.chars().count() > 127 { t.chars().take(124).collect::<String>() + "..." } else { t }
}

/// Whether the tray shows the warning icon: not ready, a file changed without a check-out, or a
/// pinned CAM model replaced.
pub fn needs_attention(s: Option<&Value>) -> bool {
    match s {
        None => true,
        Some(s) => {
            s["state"] != "ready"
                || !list(s, "local", "changed_not_checked_out").is_empty()
                || !list(s, "local", "cam_models_replaced").is_empty()
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "pid": 4242, "version": "0.1.0", "started": "2026-11-24T14:00:00Z", "root": "C:\\PDM",
            "server": "https://pdm.example", "state": "ready", "user": "designer@example", "busy": false,
            "requests": 3, "last_check": "2026-11-24T14:05:00Z", "last_renewal": "2026-11-24T14:00:01Z",
            "warnings": ["2026-11-24T14:03:00Z lost the check-out of A/Hinge.sc"],
            "local": {
                "checked_out": [
                    { "path": "A/Plate.sc", "state": "changed", "open_in": "SolidCraft 0.47.0 (designer on PC1)" },
                    { "path": "A/Bracket.sc", "state": "unchanged", "open_in": null }
                ],
                "changed_not_checked_out": ["A/Hinge.sc (changed)"],
                "not_in_pdm": ["A/New.sc"],
                "open": [
                    { "path": "A/Plate.sc", "by": "SolidCraft 0.47.0 (designer on PC1)" },
                    { "path": "A/Base.sc", "by": "SolidCraft 0.47.0 (designer on PC1)" }
                ],
                "cam": ["14:02:03 CAM/A/Plate/Plate.sbp saved"],
                "cam_models_replaced": []
            }
        })
    }

    #[test]
    fn the_text_shows_every_part() {
        let t = status_text(&sample());
        for want in [
            "state:        ready",
            "requests:     3\n",
            "last renewal: 2026-11-24T14:00:01Z",
            "Checked out (2, 1 to check in):",
            "  A/Plate.sc  changed, not checked in yet; open in SolidCraft 0.47.0 (designer on PC1)",
            "  A/Bracket.sc  unchanged",
            "Changed here without a check-out (1):\n  A/Hinge.sc (changed)",
            "Saved here, not in the PDM (1):\n  A/New.sc",
            "Open in a program (1):\n  A/Base.sc  SolidCraft",
            "CAM job folders, latest first (1):",
            "Warnings (1):",
        ] {
            assert!(t.contains(want), "missing {want:?} in:\n{t}");
        }
        let bare = status_text(&json!({ "state": "starting", "requests": 0 }));
        assert!(bare.contains("Checked out (0):\n  none") && !bare.contains("Warnings"), "{bare}");
    }

    #[test]
    fn tooltip_and_icon() {
        let s = sample();
        assert_eq!(tooltip(Some(&s)), "PDM agent: ready, 2 checked out, 1 to check in, 1 changed without a check-out");
        assert!(needs_attention(Some(&s)));
        let mut calm = s.clone();
        calm["local"]["changed_not_checked_out"] = json!([]);
        assert!(!needs_attention(Some(&calm)));
        calm["local"]["cam_models_replaced"] = json!(["CAM/A/Plate/model/Plate.sc (pinned v1)"]);
        assert!(needs_attention(Some(&calm)));
        assert!(tooltip(Some(&calm)).ends_with("1 CAM model(s) replaced"), "{}", tooltip(Some(&calm)));
        assert!(status_text(&calm).contains("CAM models that aren't their pinned version"));
        assert_eq!(tooltip(None), "PDM agent: not answering");
        let long = json!({ "state": "x".repeat(300) });
        assert_eq!(tooltip(Some(&long)).chars().count(), 127);
        assert!(needs_attention(Some(&long)) && needs_attention(None));
    }

    #[test]
    fn unsaved_and_not_known_files_show_their_note_and_count() {
        let mut s = sample();
        s["local"]["checked_out"] = json!([
            { "path": "A/Plate.sc", "state": "changed", "note": null, "open_in": "SolidCraft 0.57.0 (designer on PC1)" },
            { "path": "A/Bracket.sc", "state": "unsaved", "note": "unsaved changes in SolidCraft 0.57.0. Save it before you check it in.", "open_in": "SolidCraft 0.57.0 (designer on PC1)" },
            { "path": "A/Base.sc", "state": "not known", "note": "not known if it is saved: the agent has not asked the program yet", "open_in": "SolidCraft 0.57.0 (designer on PC1)" }
        ]);
        s["local"]["changed_not_checked_out"] = json!([]);
        let t = status_text(&s);
        for want in [
            "Checked out (3, 1 to check in, 1 with unsaved changes, 1 not known if saved):",
            "  A/Bracket.sc  unsaved changes in SolidCraft 0.57.0. Save it before you check it in.; open in SolidCraft 0.57.0 (designer on PC1)",
            "  A/Base.sc  not known if it is saved: the agent has not asked the program yet; open in SolidCraft 0.57.0 (designer on PC1)",
        ] {
            assert!(t.contains(want), "missing {want:?} in:\n{t}");
        }
        assert_eq!(
            tooltip(Some(&s)),
            "PDM agent: ready, 3 checked out, 1 to check in, 1 with unsaved changes, 1 not known if saved"
        );
    }

    fn labels(items: &[MenuItem]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    fn find(items: &[MenuItem], cmd: Cmd) -> &MenuItem {
        items.iter().find(|i| i.cmd == cmd).unwrap()
    }

    fn facts(floor: bool, portal: bool, can_sign_in: bool, login_start: bool) -> MenuFacts {
        MenuFacts { floor, portal, can_sign_in, login_start }
    }

    #[test]
    fn a_ready_editor_sees_every_item() {
        let mut s = sample();
        s["role"] = json!("editor");
        let items = menu_items(Some(&s), &facts(true, true, true, true));
        assert_eq!(
            labels(&items),
            [
                "Signed in as designer@example (editor)",
                "Check in all changed files",
                "Get latest for all files",
                "Pull released programs",
                "Open the portal",
                "Open the PDM folder",
                "Show status",
                "Open the log",
                "Start at Windows sign-in",
                "Stop the agent",
            ]
        );
        assert!(find(&items, Cmd::PullPrograms).enabled && find(&items, Cmd::CheckInAll).separator_before);
        assert!(find(&items, Cmd::LoginStart).checked && !find(&items, Cmd::Who).enabled);
        assert!(!find(&items, Cmd::Folder).separator_before);
    }

    #[test]
    fn a_viewer_has_no_check_in_all() {
        let mut s = sample();
        s["role"] = json!("viewer");
        let items = menu_items(Some(&s), &facts(true, false, false, false));
        assert!(items.iter().all(|i| i.cmd != Cmd::CheckInAll));
        assert!(find(&items, Cmd::Folder).separator_before, "no portal: the folder item opens the group");
        assert!(!find(&items, Cmd::LoginStart).checked);
    }

    #[test]
    fn not_signed_in_offers_sign_in_and_disables_the_actions() {
        let s = json!({ "state": "not signed in to https://pdm.example", "user": null, "role": null });
        let items = menu_items(Some(&s), &facts(false, true, true, false));
        assert_eq!(find(&items, Cmd::Who).label, "Not signed in");
        assert!(find(&items, Cmd::SignIn).enabled);
        assert!(!find(&items, Cmd::GetAll).enabled);
        assert!(find(&items, Cmd::CheckInAll).separator_before && !find(&items, Cmd::CheckInAll).enabled);
        let starting = json!({ "state": "starting", "user": null });
        assert!(menu_items(Some(&starting), &facts(false, false, true, false)).iter().all(|i| i.cmd != Cmd::SignIn));
    }

    #[test]
    fn an_agent_that_does_not_answer_disables_everything_it_could_do() {
        let items = menu_items(None, &facts(true, true, true, false));
        assert_eq!(find(&items, Cmd::Who).label, "The PDM agent is not answering");
        assert!(items.iter().all(|i| i.cmd != Cmd::SignIn));
        assert!(!find(&items, Cmd::GetAll).enabled && !find(&items, Cmd::PullPrograms).enabled);
        assert!(find(&items, Cmd::Show).enabled && find(&items, Cmd::Stop).enabled);
    }

    #[test]
    fn a_long_state_is_cut_in_the_who_line() {
        let s = json!({ "state": "x".repeat(100), "user": null });
        let who = find(&menu_items(Some(&s), &facts(false, false, false, false)), Cmd::Who).label.clone();
        assert_eq!(who, format!("Not connected: {}...", "x".repeat(60)));
    }

    #[test]
    fn no_floor_and_no_portal_leave_those_items_out() {
        let items = menu_items(Some(&sample()), &facts(false, false, false, false));
        assert!(items.iter().all(|i| i.cmd != Cmd::PullPrograms && i.cmd != Cmd::Portal));
        assert!(find(&items, Cmd::Folder).separator_before);
    }

    #[test]
    fn a_busy_agent_shows_its_action_in_the_tooltip_and_the_status() {
        let mut s = sample();
        s["doing"] = json!("checking in all changed files");
        assert_eq!(tooltip(Some(&s)), "PDM agent: busy: checking in all changed files");
        assert!(status_text(&s).contains("busy:") && status_text(&s).contains("checking in all changed files\n"));
        s["doing"] = json!("");
        assert!(tooltip(Some(&s)).starts_with("PDM agent: ready"));
        assert!(!status_text(&s).lines().any(|l| l.starts_with("busy:")));
        let mut long = sample();
        long["doing"] = json!("y".repeat(300));
        assert_eq!(tooltip(Some(&long)).chars().count(), 127);
    }

    #[test]
    fn the_role_line_shows_the_role_or_a_dash() {
        let mut s = sample();
        s["role"] = json!("editor");
        assert!(status_text(&s).lines().any(|l| l.starts_with("role:") && l.ends_with("editor")));
        assert!(status_text(&sample()).lines().any(|l| l.starts_with("role:") && l.ends_with(" -")));
    }
}
