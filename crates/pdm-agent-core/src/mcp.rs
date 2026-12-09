//! MCP connector settings shared by the connector and plugins: the plugin tool profile, argument
//! templates and result pointers. The live connector is in the `pdm-agent-mcp-connector` crate.
//!
//! - **A program's own server, mapped** (profile `mapped`): the configuration maps each PDM
//!   operation to one of the server's tools, with an argument template and a JSON pointer into
//!   the result. Fusion's desktop server, CamCraft's MCP and SolidCraft's MCP are examples.
//! - **A PDM plugin** (profile `plugin`): an MCP server, in any language, that serves the tools
//!   below itself. No mapping needed.
//!
//! **The plugin profile.** Tool names are `pdm_connector_<operation>`. Arguments and results:
//!
//! | Tool | Arguments | Result |
//! |---|---|---|
//! | `pdm_connector_open_documents` | `{}` | `{documents: [{name, path?, dirty?, read_only?, active?}]}` |
//! | `pdm_connector_open` | `{path}` | anything |
//! | `pdm_connector_open_read_only` | `{path}` | anything |
//! | `pdm_connector_save` | `{path?}` | anything |
//! | `pdm_connector_export` | `{source, target, format}` | anything |
//! | `pdm_connector_thumbnail` | `{source, target}` | anything |
//! | `pdm_connector_read_item_id` | `{path}` | `{item}` (null when none) |
//! | `pdm_connector_write_item_id` | `{path, item}` | anything |
//! | `pdm_connector_cam_build_job` | `{job, model?, template?}` | `{template, ...}`: the template's full path, which `shop_dir` checks |
//! | `pdm_connector_cam_job_status` | `{job}` | anything |
//! | `pdm_connector_cam_post` | `{job, out}` | `{posted}`: the file written |
//! | `pdm_connector_cam_job_files` | `{job}` | `{posts: [{setup, kind: "file" \| "named", path \| name}], machines: [{setup, label, embedded}], problems: [text]}`: every post the saved job reads when posted, and whether each machine entry carries the machine. With `shop_dir` set the agent won't build or post through a CAM connector without it |
//! | `pdm_connector_cam_sheet_features` | `{dxf, sheet: {length, width, thickness}}` | `{chains: [{id, layer, role, depth, circle_diameter, size, centre_from_sheet_corner}], tools: [{name, diameter}]}`: changes nothing |
//! | `pdm_connector_cam_build_sheet_job` | `{plan: {dxf, job, sheet, material?, operations: [{kind: "holes" \| "pocket" \| "cut_out", tool, chains, depth?}]}}` | `{job, template, operations, ...}` |
//!
//! A tool that fails answers with MCP's `isError`, with the reason as text. A mapped tool given no
//! argument template gets the same arguments as the plugin tool.

use crate::connector::Operation;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The tool a plugin serves for an operation: `pdm_connector_open_read_only`. Underscores only, as
/// MCP clients (and the Claude API) accept in tool names; distinct from the PDM's own MCP tools.
pub fn plugin_tool_name(op: Operation) -> String {
    format!("pdm_connector_{}", op.name())
}

/// The arguments an operation's tool gets when no template says otherwise: the variables as an
/// object.
pub fn default_arguments(vars: &BTreeMap<&str, Value>) -> Value {
    Value::Object(vars.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<Map<String, Value>>())
}

/// Fill a tool's argument template. A string that is exactly `{name}` becomes that value with its
/// own type; `{name}` inside a longer string is replaced by the value's text. Unknown names are
/// left as they are, so a mistake shows in the tool's own error.
pub fn fill_arguments(template: &Value, vars: &BTreeMap<&str, Value>) -> Value {
    match template {
        Value::String(s) => {
            if let Some(name) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}'))
                && let Some(v) = vars.get(name)
            {
                return v.clone();
            }
            let mut out = s.clone();
            for (name, v) in vars {
                let text = match v {
                    Value::String(t) => t.clone(),
                    other => other.to_string(),
                };
                out = out.replace(&format!("{{{name}}}"), &text);
            }
            Value::String(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|i| fill_arguments(i, vars)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), fill_arguments(v, vars))).collect()),
        other => other.clone(),
    }
}

/// The value an operation needs from a tool's result: the whole result, or what the mapping's
/// JSON pointer names.
pub fn pick_result<'a>(result: &'a Value, pointer: Option<&str>) -> Option<&'a Value> {
    match pointer {
        None | Some("") => Some(result),
        Some(p) => result.pointer(p),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn templates_keep_types_and_fill_text() {
        let vars: BTreeMap<&str, Value> =
            [("path", json!("C:/PDM/A.f3d")), ("read_only", json!(true)), ("format", json!("step"))].into_iter().collect();
        let template = json!({
            "file": "{path}",
            "readOnly": "{read_only}",
            "note": "export {path} as {format}",
            "list": ["{format}", 3],
            "keep": "{unknown}"
        });
        assert_eq!(
            fill_arguments(&template, &vars),
            json!({
                "file": "C:/PDM/A.f3d",
                "readOnly": true,
                "note": "export C:/PDM/A.f3d as step",
                "list": ["step", 3],
                "keep": "{unknown}"
            })
        );
        assert_eq!(default_arguments(&vars), json!({"path": "C:/PDM/A.f3d", "read_only": true, "format": "step"}));
    }

    #[test]
    fn results_are_picked_by_pointer() {
        let r = json!({"document": {"path": "C:/a.f3d"}});
        assert_eq!(pick_result(&r, Some("/document/path")), Some(&json!("C:/a.f3d")));
        assert_eq!(pick_result(&r, None), Some(&r));
        assert_eq!(pick_result(&r, Some("/missing")), None);
    }

    #[test]
    fn plugin_tool_names() {
        assert_eq!(plugin_tool_name(Operation::OpenReadOnly), "pdm_connector_open_read_only");
    }
}
