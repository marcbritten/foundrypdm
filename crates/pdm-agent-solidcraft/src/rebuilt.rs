//! What SolidCraft rebuilt differently in a design, as the agent reads it.
//! The rules are in `pdm_solidcraft_rebuilt`. This module adds the agent's what-to-do text and reads the sketch names from a `.sc` file.

use crate::stamp::document_json;
use std::collections::BTreeSet;

pub use pdm_solidcraft_rebuilt::{listed, warned, Rebuilt, REBUILT_KEY};

/// What the user does next, at the end of each note.
pub const WHAT_TO_DO: &str = "Open the design in SolidCraft (the version of the agent's solidcraft-cli), compare it with the bodies saved in it, and save it. Then check it in, or add it if it is not in the PDM yet.";

/// The names of the sketch features of the design `bytes`: each entry of `features` in its `document.json`
/// whose `type` is "sketch" and whose `name` is a text. Empty when the design does not read.
/// Use `crate::stamp::document_json` to get `document.json` (ZIP or plain JSON).
pub fn sketch_names(bytes: &[u8]) -> BTreeSet<String> {
    let Ok(doc) = document_json(bytes) else {
        return BTreeSet::new();
    };
    pdm_solidcraft_rebuilt::sketch_names(&doc)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stamp::tests::zip;

    #[test]
    fn sketch_names_read_a_design_file() {
        let doc = serde_json::json!({
            "features": [
                { "type": "sketch", "name": "Loose" },
                { "type": "extrude", "name": "Extrude1" },
                { "type": "sketch", "name": "Pin Sketch" },
            ]
        });
        let container = zip(&[("document.json", doc.to_string().as_bytes(), true)]);
        let expected: BTreeSet<String> = ["Loose", "Pin Sketch"].iter().map(|n| n.to_string()).collect();
        assert_eq!(sketch_names(&container), expected);
        assert!(sketch_names(b"\x00\x01 not a design").is_empty());
    }
}
