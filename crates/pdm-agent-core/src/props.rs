//! Design properties: the text keys that a design program allows in a design (SolidCraft's
//! `project`, `part_number`, `revision`, `author`, `organization`, `description`, `material`,
//! `finish` and `license`), copied between the design and its item on the server.
//!
//! - `description` is the item's description. Each other key in [`SYNCED`] is an item property
//!   with the same key and the value type `text`.
//! - `part_number` goes to the server only in the create call of an add. It is never copied later.
//! - A connector that knows its program's file format reads and writes them
//!   ([`crate::connector::Connector::design_properties`]).
//! - For each key, [`three_way`] decides which side changed since the two last agreed.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const PART_NUMBER: &str = "part_number";
pub const DESCRIPTION: &str = "description";

/// The keys copied both ways, in the order of SolidCraft's Design Properties dialog.
pub const SYNCED: [&str; 8] = ["project", "revision", "author", "organization", "description", "material", "finish", "license"];

/// SolidCraft's limit for one text value, in bytes.
pub const MAX_TEXT_BYTES: usize = 4096;

/// What a design holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesignValues {
    /// Each key of [`SYNCED`], and [`PART_NUMBER`], that holds text. A key with no text is absent.
    pub values: BTreeMap<String, String>,
    /// The design's part number follows an expression (`part_number_expression`).
    pub part_number_expression: bool,
}

impl DesignValues {
    /// The text of `key`, or "" when it has none.
    pub fn get(&self, key: &str) -> &str {
        self.values.get(key).map(String::as_str).unwrap_or("")
    }
}

/// Reads and writes the design properties in one program's design files.
pub trait DesignProperties: Send + Sync {
    /// The file types (lower case, no dot) it handles.
    fn extensions(&self) -> Vec<String>;
    /// The design's own properties (never those of the parts it holds), from its bytes.
    fn read(&self, bytes: &[u8]) -> Result<DesignValues, String>;
    /// In one run, write each of `values` into the design at `file` ("" removes the key), and the
    /// design stamp `(key, id)` when given (the workspace writes the stamp on its own today). Nothing
    /// else in the design changes. On failure the file is as it was.
    fn write(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String>;
}

/// Whether `text` can go into a design: at most [`MAX_TEXT_BYTES`] bytes, and no control
/// character except new line, tab and carriage return.
pub fn fits_design(text: &str) -> Result<(), String> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("it is longer than {MAX_TEXT_BYTES} bytes"));
    }
    if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r')) {
        return Err("it has a control character".into());
    }
    Ok(())
}

/// A server property value as text: a string as it is, null as "", a number or true/false as its
/// JSON text. An array or an object is not text.
pub fn server_text(v: &Value) -> Result<String, String> {
    match v {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Array(_) | Value::Object(_) => Err("it is not text".into()),
    }
}

/// The text that the design and the server last agreed on for one key, and the version number
/// that the local file started from then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agreed {
    pub value: String,
    pub version: u32,
}

/// What to do with one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Both sides hold the same text.
    Agree,
    /// The design's text goes to the server.
    Push,
    /// The server's text goes into the design.
    Pull,
    /// Both sides changed to different text: the user chooses.
    Conflict,
}

/// One key's decision.
/// - `design` and `server`: each side's text now ("" for none).
/// - `placed`: the design's text when the agent last put the file in place (a download, a
///   check-in or a pull), `None` when not known.
/// - `agreed`: the last agreement, `None` when not known.
/// - `version`: the version number that the local file started from.
///
/// With no agreement, an empty side takes the other side's text, and two different texts are a
/// conflict. A design that changed since the agent placed it is never overwritten: against server
/// text it is a conflict. With an agreement, a side changed when it differs from its own last known text (`placed` for
/// the design, the agreed text for the server). When neither changed but the two differ, a
/// version newer than the agreement wins, and else the server's text wins.
pub fn three_way(design: &str, server: &str, placed: Option<&str>, agreed: Option<&Agreed>, version: u32) -> Step {
    if design == server {
        return Step::Agree;
    }
    let Some(a) = agreed else {
        // A design that changed since the agent put it in place is the user's edit: it never
        // takes the server's text without a question.
        let design_changed = placed.is_some_and(|p| design != p);
        return if server.is_empty() {
            Step::Push
        } else if design_changed {
            Step::Conflict
        } else if design.is_empty() {
            Step::Pull
        } else {
            Step::Conflict
        };
    };
    let design_changed = design != placed.unwrap_or(a.value.as_str());
    let server_changed = server != a.value;
    match (design_changed, server_changed) {
        (true, false) => Step::Push,
        (false, true) => Step::Pull,
        (true, true) => Step::Conflict,
        (false, false) => {
            if version > a.version {
                Step::Push
            } else {
                Step::Pull
            }
        }
    }
}

/// Which side's text a user keeps for a key that changed on both sides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Design,
    Server,
}

/// A key that changed on both sides, with both texts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub key: String,
    pub design: String,
    pub server: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn agreed(value: &str, version: u32) -> Agreed {
        Agreed { value: value.into(), version }
    }

    #[test]
    fn three_way_equal_texts_agree() {
        assert_eq!(three_way("Oak", "Oak", None, None, 1), Step::Agree);
        assert_eq!(three_way("", "", None, None, 1), Step::Agree);
    }

    #[test]
    fn three_way_with_no_agreement() {
        assert_eq!(three_way("Oak", "", None, None, 1), Step::Push);
        assert_eq!(three_way("", "Oak", None, None, 1), Step::Pull);
        assert_eq!(three_way("Oak", "Maple", None, None, 1), Step::Conflict);
        // The user cleared the design since the agent placed it: ask, never pull.
        assert_eq!(three_way("", "Bob", Some("Ann"), None, 1), Step::Conflict);
        assert_eq!(three_way("", "Bob", Some(""), None, 1), Step::Pull);
        assert_eq!(three_way("Cy", "", Some("Ann"), None, 1), Step::Push);
    }

    #[test]
    fn three_way_design_changed_pushes() {
        let a = agreed("Oak", 3);
        assert_eq!(three_way("Teak", "Oak", Some("Oak"), Some(&a), 3), Step::Push);
    }

    #[test]
    fn three_way_server_changed_pulls() {
        let a = agreed("Oak", 3);
        assert_eq!(three_way("Oak", "Maple", Some("Oak"), Some(&a), 3), Step::Pull);
    }

    #[test]
    fn three_way_both_changed_conflicts() {
        let a = agreed("Oak", 3);
        assert_eq!(three_way("Teak", "Maple", Some("Oak"), Some(&a), 3), Step::Conflict);
    }

    #[test]
    fn three_way_neither_changed_uses_the_version() {
        let a = agreed("Oak", 3);
        assert_eq!(three_way("Teak", "Oak", Some("Teak"), Some(&a), 4), Step::Push);
        assert_eq!(three_way("Teak", "Oak", Some("Teak"), Some(&a), 3), Step::Pull);
    }

    #[test]
    fn three_way_placed_none_falls_back_to_the_agreed_text() {
        let a = agreed("Oak", 3);
        assert_eq!(three_way("Teak", "Oak", None, Some(&a), 3), Step::Push);
    }

    #[test]
    fn fits_design_checks_length_and_control_characters() {
        assert!(fits_design(&"a".repeat(4096)).is_ok());
        assert!(fits_design(&"a".repeat(4097)).is_err());
        assert!(fits_design("a\nb\tc\r").is_ok());
        assert!(fits_design("a\u{7}b").is_err());
    }

    #[test]
    fn server_text_converts_json_values() {
        assert_eq!(server_text(&Value::Null).unwrap(), "");
        assert_eq!(server_text(&serde_json::json!("x")).unwrap(), "x");
        assert_eq!(server_text(&serde_json::json!(5)).unwrap(), "5");
        assert_eq!(server_text(&serde_json::json!(2.5)).unwrap(), "2.5");
        assert_eq!(server_text(&serde_json::json!(true)).unwrap(), "true");
        assert!(server_text(&serde_json::json!([1])).is_err());
        assert!(server_text(&serde_json::json!({"a": 1})).is_err());
    }

    #[test]
    fn get_is_empty_for_an_absent_key() {
        let mut v = DesignValues::default();
        v.values.insert("author".into(), "Ann".into());
        assert_eq!(v.get("author"), "Ann");
        assert_eq!(v.get("license"), "");
    }
}
