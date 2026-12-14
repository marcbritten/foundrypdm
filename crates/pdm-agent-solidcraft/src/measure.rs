//! The box of each body of a SolidCraft design, from `solidcraft-cli eval` ([`pdm_agent_core::place`]).
//!
//! `eval` writes a JSON file with `bodies[]`, each with `name` and `bbox: {min, max}` in mm. It exits 1
//! when a body cannot be measured. Then the totals are partial, so no list is used.

use crate::stamp::run_limited;
use pdm_agent_core::place::{BodyBox, BodyBoxes};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The boxes of a design's bodies, from the `solidcraft-cli` at `cli`, each run for at most `limit`.
pub struct CliBodyBoxes {
    pub cli: PathBuf,
    pub limit: Duration,
}

impl BodyBoxes for CliBodyBoxes {
    fn extensions(&self) -> Vec<String> {
        vec!["sc".into()]
    }

    fn measure(&self, design: &Path) -> Result<Vec<BodyBox>, String> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let work = std::env::temp_dir().join(format!("pdm-agent-eval-{}-{nanos}", std::process::id()));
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
            boxes_from_eval(&eval)
        })();
        let _ = std::fs::remove_dir_all(&work);
        result
    }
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

    #[test]
    fn a_cli_that_does_not_start_is_refused_by_name() {
        let m = CliBodyBoxes { cli: PathBuf::from("/no/such/solidcraft-cli"), limit: Duration::from_secs(10) };
        let e = m.measure(Path::new("Plate.sc")).unwrap_err();
        assert!(e.contains("couldn't start"), "{e}");
    }
}
