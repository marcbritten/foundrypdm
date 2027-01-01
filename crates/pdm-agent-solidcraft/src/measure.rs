//! The box of each body of a SolidCraft design, from `solidcraft-cli eval` ([`pdm_agent_core::place`]).
//!
//! `eval` writes a JSON file with `bodies[]`, each with `name` and `bbox: {min, max}` in mm. It exits 1
//! when a body cannot be measured. Then the totals are partial, so no list is used.

use crate::rebuilt::{self, REBUILT_KEY};
use crate::stamp::run_limited;
use pdm_agent_core::config::RebuiltBodies;
use pdm_agent_core::place::{BodyBox, BodyBoxes, Rebuilt};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The boxes of a design's bodies, from the `solidcraft-cli` at `cli`, each run for at most `limit`.
/// `rebuilt_bodies` is the connector's setting for a design that the CLI rebuilt differently.
pub struct CliBodyBoxes {
    pub cli: PathBuf,
    pub limit: Duration,
    pub rebuilt_bodies: RebuiltBodies,
}

/// What the agent does with a changed body when the setting refuses it.
const REFUSE_DID: &str = "The connector setting rebuilt_bodies is \"refuse\", so the agent builds or refreshes no CAM job from this version.";
/// What the agent does with a changed body when the setting only warns.
const WARN_DID: &str = "solidcraft-cli measured the rebuilt bodies, so the agent did not check that the CAM program put the model where the design puts it. A CAM program that reads the design itself imports the bodies as they were saved, and a STEP copy has the rebuilt bodies.";
/// What the agent says when only a sketch changed.
const NO_BODY_DID: &str = "No body changed.";

impl BodyBoxes for CliBodyBoxes {
    fn extensions(&self) -> Vec<String> {
        vec!["sc".into()]
    }

    fn measure(&self, design: &Path) -> Result<Vec<BodyBox>, String> {
        self.measure_rebuilt(design).0
    }

    /// One `eval` run gives both the boxes and the list of what the CLI rebuilt differently.
    fn measure_rebuilt(&self, design: &Path) -> (Result<Vec<BodyBox>, String>, Option<Rebuilt>) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let work = std::env::temp_dir().join(format!("pdm-agent-eval-{}-{nanos}", std::process::id()));
        let mut rebuilt = None;
        let result = (|| {
            std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
            let json = work.join("eval.json");
            let mut cmd = Command::new(&self.cli);
            cmd.arg("eval").arg(design).arg("--json-out").arg(&json).arg("--quiet");
            let (code, stderr, timed_out) = run_limited(cmd, self.limit).map_err(|e| format!("couldn't start {}: {e}", self.cli.display()))?;
            if timed_out {
                return Err(format!("solidcraft-cli eval took longer than {} s", self.limit.as_secs()));
            }
            if code != Some(0) {
                return Err(format!("solidcraft-cli eval stopped with exit code {code:?}: {}", last_chars(&stderr, 300)));
            }
            let text = std::fs::read_to_string(&json).map_err(|e| format!("{}: {e}", json.display()))?;
            let eval: Value = serde_json::from_str(&text).map_err(|e| format!("eval.json doesn't parse: {e}"))?;
            // The list is kept even when the boxes do not read: a changed body still counts.
            let sketches = std::fs::read(design).map(|b| rebuilt::sketch_names(&b)).unwrap_or_default();
            let name = design.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| design.display().to_string());
            rebuilt = rebuilt_of(&eval, &sketches, self.rebuilt_bodies, &name);
            boxes_from_eval(&eval)
        })();
        let _ = std::fs::remove_dir_all(&work);
        (result, rebuilt)
    }
}

/// What `eval` said it rebuilt differently in the design named `name`, with its sketch names, as the
/// placement check reads it. None when the report has no list, or the list is empty.
pub fn rebuilt_of(eval: &Value, sketches: &BTreeSet<String>, rebuilt_bodies: RebuiltBodies, name: &str) -> Option<Rebuilt> {
    eval.get(REBUILT_KEY).and_then(Value::as_array)?;
    let sorted = rebuilt::Rebuilt::sort(rebuilt::listed(eval), sketches);
    if sorted.is_empty() {
        return None;
    }
    let bodies = sorted.changes_bodies();
    let (refuse, did) = match (bodies, rebuilt_bodies) {
        (false, _) => (false, NO_BODY_DID),
        (true, RebuiltBodies::Refuse) => (true, REFUSE_DID),
        (true, RebuiltBodies::Warn) => (false, WARN_DID),
    };
    Some(Rebuilt { note: sorted.note(name, did, rebuilt::WHAT_TO_DO), bodies, refuse })
}

/// The last `n` characters of `text`, trimmed.
fn last_chars(text: &str, n: usize) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

/// The body boxes of an `eval` answer: `bodies` is an array, and each body has a `name` and a `bbox` with
/// `min` and `max`, arrays of three finite numbers each. Err: why the answer gives no boxes.
pub fn boxes_from_eval(eval: &Value) -> Result<Vec<BodyBox>, String> {
    let bodies = eval.get("bodies").and_then(Value::as_array).ok_or_else(|| "eval gave no body list".to_string())?;
    bodies
        .iter()
        .map(|body| {
            let name = body.get("name").and_then(Value::as_str).ok_or_else(|| "eval gave no name for a body".to_string())?;
            let point = |key: &str| -> Option<[f64; 3]> {
                let a = body.get("bbox")?.get(key)?.as_array()?;
                if a.len() != 3 {
                    return None;
                }
                let mut out = [0.0; 3];
                for (o, x) in out.iter_mut().zip(a) {
                    *o = x.as_f64().filter(|n| n.is_finite())?;
                }
                Some(out)
            };
            match (point("min"), point("max")) {
                (Some(min), Some(max)) => Ok(BodyBox { name: name.to_string(), min, max }),
                _ => Err(format!("eval gave no box for the body {name}")),
            }
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_body_gives_its_box() {
        let eval = json!({"bodies": [
            {"name": "Base", "bbox": {"min": [0, 0, 0], "max": [40, 30, 10]}},
            {"name": "Arm", "bbox": {"min": [60.5, 0, 0], "max": [100, 30, 10.25]}}
        ]});
        let boxes = boxes_from_eval(&eval).unwrap();
        assert_eq!(
            boxes,
            vec![
                BodyBox { name: "Base".into(), min: [0.0, 0.0, 0.0], max: [40.0, 30.0, 10.0] },
                BodyBox { name: "Arm".into(), min: [60.5, 0.0, 0.0], max: [100.0, 30.0, 10.25] },
            ]
        );
    }

    #[test]
    fn a_body_without_a_box_is_named() {
        let eval = json!({"bodies": [{"name": "Base", "bbox": {"min": [0, 0, 0], "max": [40, 30, 10]}}, {"name": "Lid", "bbox": {"min": [0, 0]}}]});
        let e = boxes_from_eval(&eval).unwrap_err();
        assert!(e.contains("eval gave no box for the body Lid"), "{e}");
    }

    #[test]
    fn an_answer_with_no_body_list_is_refused() {
        assert!(boxes_from_eval(&json!({})).unwrap_err().contains("eval gave no body list"));
        assert!(boxes_from_eval(&json!({"bodies": "Base"})).unwrap_err().contains("eval gave no body list"));
    }

    fn sketch_set() -> BTreeSet<String> {
        ["Right".to_string()].into_iter().collect()
    }

    const BODY_LINE: &str = "Pin came out differently when this version of SolidCraft rebuilt the design (10 faces saved, 12 rebuilt; volume 141.372 mm³ saved): the design is used without it";
    const SKETCH_LINE: &str = "Right: its constraints are not solved in this version of SolidCraft";

    #[test]
    fn no_list_or_an_empty_list_gives_no_rebuilt() {
        let none = json!({"bodies": []});
        assert!(rebuilt_of(&none, &sketch_set(), RebuiltBodies::Warn, "Plate.sc").is_none());
        let empty = json!({"bodies": [], "rebuilt_differently": []});
        assert!(rebuilt_of(&empty, &sketch_set(), RebuiltBodies::Refuse, "Plate.sc").is_none());
    }

    #[test]
    fn a_changed_body_warns_or_refuses_by_the_setting() {
        let eval = json!({"rebuilt_differently": [BODY_LINE]});
        let warn = rebuilt_of(&eval, &sketch_set(), RebuiltBodies::Warn, "Plate.sc").unwrap();
        assert!(warn.bodies && !warn.refuse, "{warn:?}");
        assert!(warn.note.contains(WARN_DID) && warn.note.contains("Plate.sc"), "{}", warn.note);

        let refuse = rebuilt_of(&eval, &sketch_set(), RebuiltBodies::Refuse, "Plate.sc").unwrap();
        assert!(refuse.bodies && refuse.refuse, "{refuse:?}");
        assert!(refuse.note.contains(REFUSE_DID), "{}", refuse.note);
    }

    #[test]
    fn a_changed_sketch_is_no_body_change() {
        let eval = json!({"rebuilt_differently": [SKETCH_LINE]});
        let r = rebuilt_of(&eval, &sketch_set(), RebuiltBodies::Refuse, "Plate.sc").unwrap();
        assert!(!r.bodies && !r.refuse, "{r:?}");
        assert!(r.note.contains("No body changed."), "{}", r.note);
    }

    #[test]
    fn a_cli_that_does_not_start_is_refused_by_name() {
        let m = CliBodyBoxes { cli: PathBuf::from("/no/such/solidcraft-cli"), limit: Duration::from_secs(10), rebuilt_bodies: RebuiltBodies::Warn };
        let e = m.measure(Path::new("Plate.sc")).unwrap_err();
        assert!(e.contains("couldn't start"), "{e}");
    }
}
