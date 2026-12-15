//! The FoundryPDM panel for SolidCraft.
//!
//! The buttons hand each request to the local FoundryPDM agent through this plugin's user settings.
//! The plugin has no network and no file access.
//! The agent only reads the settings file.

wit_bindgen::generate!({ path: "wit", world: "panel-plugin" });

use craft::plugin::types::{CommandFailure, Datum, FieldFailure, PluginError, Value as Cell};
use craft::plugin::ui::{self, ButtonSpec, Declarations, DockZone, Field, FieldKind, FormSpec, Layout, Node, PanelSpec, UiEvent, Widget};
use craft::plugin::{clock, commands, user_storage};
use serde_json::{Value, json};

struct Plugin;

/// The one docked panel this plugin declares in `runtime.ui`.
const PANEL: &str = "pdm";
/// How many requests the plugin keeps, newest last.
const KEEP: usize = 20;

impl exports::craft::plugin::entry::Guest for Plugin {
    fn execute(entry: String, params: String) -> Result<String, PluginError> {
        let params: Value = serde_json::from_str(&params).map_err(|e| invalid("params", e))?;
        match entry.as_str() {
            "checkout" | "checkin" | "undo-checkout" | "get-latest" => request(&entry),
            "show-status" => {
                let text = params["text"].as_str().ok_or_else(|| invalid("text", "the text to show"))?;
                ui::set_data(PANEL, &[Datum { path: "/status/state".into(), value: Cell::Text(text.into()) }])?;
                Ok(json!({"shown": text}).to_string())
            }
            "pending" => {
                let requests = stored_requests(user_storage::get("requests")?)?;
                Ok(json!({"requests": requests, "last_id": last_id()?}).to_string())
            }
            "open-panel" => {
                ui::show_panel(PANEL, true)?;
                Ok(json!({"open": true}).to_string())
            }
            "close-panel" => {
                ui::show_panel(PANEL, false)?;
                Ok(json!({"open": false}).to_string())
            }
            _ => Err(invalid("entry", format!("no entry `{entry}`"))),
        }
    }
}

/// Record one button press: the design it was made on, then the panel shows it.
fn request(op: &str) -> Result<String, PluginError> {
    let info = doc_info()?;
    let mut requests = stored_requests(user_storage::get("requests")?)?;
    // The next id is above the stored last id and above every id in the list, so an id is never
    // used twice, even when the two keys do not agree.
    let highest = requests.iter().filter_map(|r| r["id"].as_u64()).max().unwrap_or(0);
    let id = last_id()?.max(highest) + 1;
    requests.push(json!({
        "id": id,
        "op": op,
        "document_id": info["document_id"],
        "path": info["path"],
        "read_only": info["read_only"],
        "unsaved": info["unsaved"],
        "at": clock::now(),
    }));
    let excess = requests.len().saturating_sub(KEEP);
    requests.drain(..excess);
    user_storage::set("requests", &Value::Array(requests).to_string())?;
    user_storage::set("last_id", &id.to_string())?;
    // The panel is a view. A failure to show it does not fail the request.
    let _ = ui::set_data(
        PANEL,
        &[
            Datum { path: "/status/last".into(), value: Cell::Text(format!("Sent {op} #{id}")) },
            Datum { path: "/status/doc".into(), value: Cell::Text(doc_text(&info)) },
        ],
    );
    let _ = ui::show_panel(PANEL, true);
    Ok(json!({"id": id, "op": op}).to_string())
}

/// The design the plugin runs on, as `doc.info` reports it.
fn doc_info() -> Result<Value, PluginError> {
    let reply = commands::run("doc.info", "{}")?;
    serde_json::from_str(&reply).map_err(|e| PluginError::CommandFailed(CommandFailure { command: "doc.info".into(), reason: e.to_string() }))
}

/// The design's path, or "(not saved)" when it has none yet.
fn doc_text(info: &Value) -> String {
    info["path"].as_str().unwrap_or("(not saved)").to_string()
}

/// The stored request list, oldest first. An absent key is an empty list.
fn stored_requests(stored: Option<String>) -> Result<Vec<Value>, PluginError> {
    match stored {
        None => Ok(Vec::new()),
        Some(text) => {
            let value: Value = serde_json::from_str(&text).map_err(|e| invalid("requests", e))?;
            Ok(value.as_array().cloned().unwrap_or_default())
        }
    }
}

/// The highest request id used so far, or 0 when none is stored.
fn last_id() -> Result<u64, PluginError> {
    match user_storage::get("last_id")? {
        None => Ok(0),
        Some(text) => serde_json::from_str(&text).map_err(|e| invalid("last_id", e)),
    }
}

impl exports::craft::plugin::ui_provider::Guest for Plugin {
    /// The same panel as `runtime.ui` in plugin.json.
    fn describe() -> Declarations {
        let button = |label: &str, entry: &str| ButtonSpec { label: label.into(), icon: None, entry: entry.into() };
        let field = |key: &str, label: &str| Field { key: key.into(), label: label.into(), kind: FieldKind::Text, choices: vec![], on_change: None };
        let nodes = vec![
            Node { widget: Widget::Group(vec![1, 2]) },
            Node {
                widget: Widget::Toolbar(vec![
                    button("Check out", "checkout"),
                    button("Check in", "checkin"),
                    button("Undo check-out", "undo-checkout"),
                    button("Get latest", "get-latest"),
                ]),
            },
            Node {
                widget: Widget::Form(FormSpec {
                    bind: "/status".into(),
                    fields: vec![field("state", "Result"), field("last", "Last request"), field("doc", "Design")],
                }),
            },
        ];
        let panel = PanelSpec { id: PANEL.into(), title: "FoundryPDM".into(), zones: vec![DockZone::Right], layout: Layout { root: 0, nodes } };
        Declarations { ui_version: 1, panels: vec![panel], workspaces: vec![] }
    }

    fn on_event(_event: UiEvent) -> Result<(), PluginError> {
        Ok(())
    }

    fn on_enter(_workspace: String) -> Result<(), PluginError> {
        Ok(())
    }

    fn on_exit(_workspace: String) -> Result<(), PluginError> {
        Ok(())
    }
}

fn invalid(field: &str, reason: impl ToString) -> PluginError {
    PluginError::InvalidInput(FieldFailure { field: field.into(), reason: reason.to_string() })
}

export!(Plugin);
