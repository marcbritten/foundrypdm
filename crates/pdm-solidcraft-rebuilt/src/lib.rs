//! SolidCraft's texts about a design that it rebuilt with another shape than the one saved in it.
//!
//! SolidCraft 0.77.0 and later can rebuild a saved design with another shape. It names each changed body and
//! sketch in the `rebuilt_differently` list of its JSON report, and on stderr. The agent and the server's worker
//! read these texts with the same rules. A line counts as a sketch line only in SolidCraft's two sketch forms and
//! for an exact sketch name. Every other line counts as a changed body.

use serde_json::Value;
use std::collections::BTreeSet;

/// The key of the list in a solidcraft-cli report.
pub const REBUILT_KEY: &str = "rebuilt_differently";

/// The texts of the `rebuilt_differently` list of a solidcraft-cli report, in order. Empty when the report is
/// not an object or has no such list. Entries that are not texts are left out.
pub fn listed(report: &Value) -> Vec<String> {
    report
        .get(REBUILT_KEY)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The texts of SolidCraft's warnings about a rebuilt sketch or body, from the stderr text of a
/// `solidcraft-cli` run. A line counts when its text after `: warning: ` holds
/// ` came out differently when this version of SolidCraft rebuilt the design (` or ends with
/// `: its constraints are not solved in this version of SolidCraft`. The texts only, in order.
/// SolidCraft puts these lines on stderr alone when the design has no saved model, so the JSON
/// report has no list. Lines without `: warning: ` are left out.
pub fn warned(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| line.split_once(": warning: ").map(|(_, text)| text))
        .filter(|text| {
            text.contains(
                " came out differently when this version of SolidCraft rebuilt the design (",
            ) || text.ends_with(": its constraints are not solved in this version of SolidCraft")
        })
        .map(str::to_string)
        .collect()
}

/// The names of the sketch features in the bytes of a design's `document.json`: each entry of `features`
/// whose `type` is "sketch" and whose `name` is a text. Empty when the bytes are not JSON. The caller
/// unpacks `document.json` from the design file first.
pub fn sketch_names(document_json: &[u8]) -> BTreeSet<String> {
    let Ok(v) = serde_json::from_slice::<Value>(document_json) else {
        return BTreeSet::new();
    };
    v.get("features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("sketch"))
        .filter_map(|f| f.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// What SolidCraft rebuilt differently in one design.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rebuilt {
    /// Every line, in SolidCraft's order.
    pub lines: Vec<String>,
    /// The lines about a body: every line that is not a sketch line (see [`Rebuilt::sort`]).
    pub bodies: Vec<String>,
    /// The lines about a sketch of the design.
    pub sketches: Vec<String>,
}

impl Rebuilt {
    /// Sort SolidCraft's `lines`. A line is a sketch line only when it is one of SolidCraft's two sketch forms
    /// for a name that is exactly one of `sketches` (the design's sketch names):
    /// - `<name> came out differently when this version of SolidCraft rebuilt the design (<what>): it is shown as rebuilt`,
    ///   where `<what>` starts with `moved by up to ` or `its constraints are `
    /// - `<name>: its constraints are not solved in this version of SolidCraft`
    ///
    /// Every other line is a body line, also a line in a form that a later SolidCraft changes. So the sort fails
    /// closed: an unknown line counts as a changed body.
    pub fn sort(lines: Vec<String>, sketches: &BTreeSet<String>) -> Rebuilt {
        let mut bodies = Vec::new();
        let mut sketch_lines = Vec::new();
        for line in &lines {
            if sketches.iter().any(|name| is_sketch_line(line, name)) {
                sketch_lines.push(line.clone());
            } else {
                bodies.push(line.clone());
            }
        }
        Rebuilt {
            lines,
            bodies,
            sketches: sketch_lines,
        }
    }

    /// True when SolidCraft named no change.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// True when at least one line is about a body.
    pub fn changes_bodies(&self) -> bool {
        !self.bodies.is_empty()
    }

    /// SolidCraft's lines, joined with " | ".
    pub fn said(&self) -> String {
        self.lines.join(" | ")
    }

    /// A note for the user: "SolidCraft rebuilt {design} with another shape than the one saved in it.{did} SolidCraft said: {said}. {what_to_do}".
    /// When `did` is empty, leave it and its space out. When `what_to_do` is empty, the note ends after "SolidCraft said: {said}.".
    pub fn note(&self, design: &str, did: &str, what_to_do: &str) -> String {
        let did = if did.is_empty() {
            String::new()
        } else {
            format!(" {did}")
        };
        let said = format!(
            "SolidCraft rebuilt {design} with another shape than the one saved in it.{did} SolidCraft said: {}.",
            self.said()
        );
        if what_to_do.is_empty() {
            said
        } else {
            format!("{said} {what_to_do}")
        }
    }
}

/// True when `line` is one of SolidCraft's two sketch forms for the sketch `name`.
fn is_sketch_line(line: &str, name: &str) -> bool {
    let Some(rest) = line.strip_prefix(name) else {
        return false;
    };
    if let Some(rest) = rest
        .strip_prefix(" came out differently when this version of SolidCraft rebuilt the design (")
    {
        let Some(what) = rest.strip_suffix("): it is shown as rebuilt") else {
            return false;
        };
        return what.starts_with("moved by up to ") || what.starts_with("its constraints are ");
    }
    rest == ": its constraints are not solved in this version of SolidCraft"
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn sketches() -> BTreeSet<String> {
        set(&["Loose", "Pin Sketch", "Right", "Panel"])
    }

    #[test]
    fn listed_reads_the_texts_in_order() {
        let report = serde_json::json!({ "rebuilt_differently": ["first", "second"] });
        assert_eq!(
            listed(&report),
            vec!["first".to_string(), "second".to_string()]
        );

        let none = serde_json::json!({ "results": [], "total_ms": 4 });
        assert!(listed(&none).is_empty());

        let with_number = serde_json::json!({ "rebuilt_differently": ["first", 3, "second"] });
        assert_eq!(
            listed(&with_number),
            vec!["first".to_string(), "second".to_string()]
        );

        let array = serde_json::json!(["rebuilt_differently"]);
        assert!(listed(&array).is_empty());
    }

    #[test]
    fn warned_reads_the_rebuilt_lines_of_stderr_in_order() {
        let moved = "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";
        let constraints = "Right: its constraints are not solved in this version of SolidCraft";

        assert_eq!(
            warned(&format!("/path/to/s.sc: warning: {moved}\n")),
            vec![moved.to_string()]
        );
        assert_eq!(
            warned(&format!("/a/b.sc: warning: {constraints}\n")),
            vec![constraints.to_string()]
        );
        assert!(
            warned("/a/b.sc: warning: a font is missing\n").is_empty(),
            "another kind of warning"
        );
        assert!(
            warned(&format!("{moved}\n")).is_empty(),
            "a line with no `: warning: `"
        );
        assert!(warned("").is_empty());

        let two = format!("/a/b.sc: warning: {moved}\n/a/b.sc: warning: {constraints}\n");
        assert_eq!(
            warned(&two),
            vec![moved.to_string(), constraints.to_string()],
            "two lines keep their order"
        );

        let colon_path = format!("C:/x: y/b.sc: warning: {moved}");
        assert_eq!(
            warned(&colon_path),
            vec![moved.to_string()],
            "the split is at the first `: warning: `"
        );
    }

    #[test]
    fn sketch_names_are_the_sketch_features() {
        let doc = serde_json::json!({
            "features": [
                { "type": "sketch", "name": "Loose" },
                { "type": "extrude", "name": "Extrude1" },
                { "type": "sketch", "name": "Pin Sketch" },
                { "type": "sketch" },
            ]
        });
        let expected = set(&["Loose", "Pin Sketch"]);
        assert_eq!(sketch_names(doc.to_string().as_bytes()), expected);
        assert!(
            sketch_names(b"\x00\x01 not a design").is_empty(),
            "bad bytes give an empty set"
        );
        assert!(
            sketch_names(br#"{ "features": "none" }"#).is_empty(),
            "no feature list"
        );
    }

    #[test]
    fn each_line_goes_to_its_side() {
        let sk = sketches();
        let body_lines = [
            "Pin came out differently when this version of SolidCraft rebuilt the design (its corner at (2.356, 104.136, 0.000) moved or is gone; volume 141.372 mm³ saved, 141.372 mm³ rebuilt): the rebuilt body is used",
            "Pin came out differently when this version of SolidCraft rebuilt the design (10 faces saved, 12 rebuilt; volume 141.372 mm³ saved): the design is used without it",
            "Pin2 (10 × 5 × 2 mm) was not in the design when it was saved: this version of SolidCraft builds it from the same steps. It is used",
            "Pin was saved as Pin1. Another body now has that name",
            "Panel's press-in hardware (Insert1) came out differently when this version of SolidCraft rebuilt the design (length 3.000 mm saved, 3.500 mm rebuilt): it is shown as rebuilt",
            "Extrude2 builds Pin again, which the version that saved this design last could not: the copy it kept, Base1, is left out",
            "Loose changed in a way that this agent does not know",
        ];
        for line in body_lines {
            let r = Rebuilt::sort(vec![line.to_string()], &sk);
            assert_eq!(r.bodies, vec![line.to_string()], "a body line: {line}");
            assert!(r.sketches.is_empty(), "a body line: {line}");
        }

        // A name that is not in the design's sketches: the line is about a body.
        let not_a_sketch = "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";
        let r = Rebuilt::sort(vec![not_a_sketch.to_string()], &set(&["Pin"]));
        assert_eq!(r.bodies, vec![not_a_sketch.to_string()]);
        let prefix = "Pin Sketch came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt";
        let r = Rebuilt::sort(vec![prefix.to_string()], &set(&["Pin"]));
        assert_eq!(r.bodies, vec![prefix.to_string()], "a prefix is not a name");

        let sketch_lines = [
            "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt",
            "Pin Sketch came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm, and its constraints are no longer solved): it is shown as rebuilt",
            "Loose came out differently when this version of SolidCraft rebuilt the design (its constraints are no longer solved): it is shown as rebuilt",
            "Right: its constraints are not solved in this version of SolidCraft",
        ];
        for line in sketch_lines {
            let r = Rebuilt::sort(vec![line.to_string()], &sk);
            assert_eq!(r.sketches, vec![line.to_string()], "a sketch line: {line}");
            assert!(r.bodies.is_empty(), "a sketch line: {line}");
        }
    }

    #[test]
    fn sort_keeps_the_order_and_the_answers() {
        let sk = sketches();
        let lines = vec![
            "Loose came out differently when this version of SolidCraft rebuilt the design (moved by up to 0.505 mm): it is shown as rebuilt".to_string(),
            "Pin was saved as Pin1. Another body now has that name".to_string(),
            "Right: its constraints are not solved in this version of SolidCraft".to_string(),
        ];
        let r = Rebuilt::sort(lines.clone(), &sk);
        assert_eq!(r.lines, lines, "the input order is kept");
        assert_eq!(r.bodies, vec![lines[1].clone()]);
        assert_eq!(r.sketches, vec![lines[0].clone(), lines[2].clone()]);
        assert!(!r.is_empty());
        assert!(r.changes_bodies());

        let sketch_only = Rebuilt::sort(vec![lines[2].clone()], &sk);
        assert!(!sketch_only.is_empty());
        assert!(!sketch_only.changes_bodies());

        let none = Rebuilt::default();
        assert!(none.is_empty());
        assert!(!none.changes_bodies());
    }

    #[test]
    fn note_says_the_design_the_lines_and_what_to_do() {
        let r = Rebuilt::sort(
            vec!["A changed".into(), "B changed".into()],
            &BTreeSet::new(),
        );
        let with_did = r.note(
            "Bracket.sc",
            "So the agent did not write its design id into it.",
            "Do the next thing.",
        );
        assert_eq!(
            with_did,
            "SolidCraft rebuilt Bracket.sc with another shape than the one saved in it. So the agent did not write its design id into it. SolidCraft said: A changed | B changed. Do the next thing."
        );
        let without = r.note("Bracket.sc", "", "Do the next thing.");
        assert_eq!(
            without,
            "SolidCraft rebuilt Bracket.sc with another shape than the one saved in it. SolidCraft said: A changed | B changed. Do the next thing."
        );
        let no_action = r.note("Bracket.sc", "", "");
        assert_eq!(
            no_action,
            "SolidCraft rebuilt Bracket.sc with another shape than the one saved in it. SolidCraft said: A changed | B changed."
        );
    }
}
