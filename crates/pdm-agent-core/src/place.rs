//! The placement check of a CAM job's model (2026-12-12). A CAM program can import a body that sits in a
//! component at the component's own origin, or keep only one of several placed copies, with no message. So
//! the agent measures the bodies of the pinned design, and the CAM connector compares the imported model
//! with that box before it saves the job.

use crate::connector::extension_of;
use crate::registry::Registry;
use serde_json::{Value, json};
use std::path::Path;

/// The largest difference, in mm, between a value of the design's box and the CAM program's value.
pub const TOLERANCE_MM: f64 = 0.01;

/// One body of a design: its name and its box in mm, where the design puts it.
#[derive(Clone, Debug, PartialEq)]
pub struct BodyBox {
    pub name: String,
    pub min: [f64; 3],
    pub max: [f64; 3],
}

/// Measuring the bodies of a program's design files.
pub trait BodyBoxes: Send + Sync {
    /// The file types (lower case, no dot) it measures.
    fn extensions(&self) -> Vec<String>;
    /// Each body of the design at `design`, with its box. Err: why it could not measure every body, in one line.
    fn measure(&self, design: &Path) -> Result<Vec<BodyBox>, String>;
}

/// The box around all bodies: (min, max). None when there is no body.
pub fn union(bodies: &[BodyBox]) -> Option<([f64; 3], [f64; 3])> {
    let (first, rest) = bodies.split_first()?;
    let (mut min, mut max) = (first.min, first.max);
    for b in rest {
        min = std::array::from_fn(|i| min[i].min(b.min[i]));
        max = std::array::from_fn(|i| max[i].max(b.max[i]));
    }
    Some((min, max))
}

/// The `expect_bounds` argument of a CAM build or refresh: `{"min": [..], "max": [..], "tolerance_mm": TOLERANCE_MM}`.
pub fn expect_arg(min: [f64; 3], max: [f64; 3]) -> Value {
    json!({"min": min, "max": max, "tolerance_mm": TOLERANCE_MM})
}

/// What the check of one model will be.
#[derive(Clone, Debug, PartialEq)]
pub enum Expect {
    /// Check the model against this `expect_bounds` argument.
    Check(Value),
    /// A connector measures this type of file but could not measure this design: the note to show.
    NotRun(String),
    /// No connector measures this type of file: no check and no note.
    Skip,
}

/// The check for the design file at `design`. `what` names it in the note (the piece's project path).
/// The first connector whose `body_boxes()` measures the file's extension measures it.
pub fn expect_for(registry: &mut Registry, design: &Path, what: &str) -> Expect {
    let Some(ext) = extension_of(design) else { return Expect::Skip };
    let Some(provider) = registry.iter_mut().filter_map(|c| c.body_boxes()).find(|b| b.extensions().contains(&ext)) else {
        return Expect::Skip;
    };
    match provider.measure(design) {
        Ok(bodies) => match union(&bodies) {
            Some((min, max)) => Expect::Check(expect_arg(min, max)),
            None => Expect::NotRun(not_run_note(what, "it found no body")),
        },
        Err(why) => Expect::NotRun(not_run_note(what, &why)),
    }
}

/// The note that the placement check did not run, for `what` and the reason `why`.
pub fn not_run_note(what: &str, why: &str) -> String {
    format!("The agent could not measure the bodies of {what} ({why}). So it did not check that the CAM program put the model where the design puts it.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn body(name: &str, min: [f64; 3], max: [f64; 3]) -> BodyBox {
        BodyBox { name: name.into(), min, max }
    }

    #[test]
    fn the_union_is_the_box_around_every_body() {
        let bodies = [body("A", [0.0, 0.0, 0.0], [40.0, 30.0, 10.0]), body("B", [60.0, -5.0, 2.0], [100.0, 30.0, 10.0])];
        assert_eq!(union(&bodies), Some(([0.0, -5.0, 0.0], [100.0, 30.0, 10.0])));
        assert_eq!(union(&[]), None);
    }

    #[test]
    fn the_expect_argument_has_the_box_and_the_tolerance() {
        assert_eq!(
            expect_arg([0.0, 0.0, 20.0], [40.0, 30.0, 30.0]),
            json!({"min": [0.0, 0.0, 20.0], "max": [40.0, 30.0, 30.0], "tolerance_mm": 0.01})
        );
    }

    #[test]
    fn the_not_run_note_says_what_was_not_checked() {
        assert_eq!(
            not_run_note("Plate.sc", "solidcraft-cli eval stopped with exit code Some(1)"),
            "The agent could not measure the bodies of Plate.sc (solidcraft-cli eval stopped with exit code Some(1)). So it did not check that the CAM program put the model where the design puts it."
        );
    }
}
