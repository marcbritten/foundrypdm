//! The design properties in a SolidCraft design (`.sc`): see `pdm_agent_core::props`.
//!
//! Checked against SolidCraft's source (`main` bc836a8729, crates/doc/src/metadata.rs and
//! crates/engine/src/cmd/metadata.rs):
//! - **Where:** the design's own top-level `metadata` object in `document.json`. A key holds text.
//!   A key that holds something else reads as absent, as SolidCraft reads it. Components carry
//!   their own metadata, which is never read here.
//! - **Writing** runs `document.metadata.set` with `values` (all or nothing, in one run), with the
//!   same CLI run code as the design stamp ([`crate::stamp`]). The write can carry the stamp too.
//!   The workspace writes the stamp on its own today. An empty text removes a key. A text
//!   `part_number` ends a `part_number_expression`, so the caller never sends one for such a design.
//! - SolidCraft 0.50.0 and later have every key the agent copies.

use crate::stamp::{document_json, run_metadata_set};
use pdm_agent_core::props::{fits_design, DesignProperties, DesignValues, PART_NUMBER, SYNCED};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The design properties that a `.sc` holds, from its bytes.
pub fn read_design_values(bytes: &[u8]) -> Result<DesignValues, String> {
    let doc = document_json(bytes)?;
    let v: Value = serde_json::from_slice(&doc).map_err(|e| format!("document.json doesn't parse: {e}"))?;
    let metadata = match v.get("metadata") {
        None | Some(Value::Null) => return Ok(DesignValues::default()),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("its metadata isn't an object".into()),
    };
    let mut out = DesignValues::default();
    for key in SYNCED.iter().copied().chain(std::iter::once(PART_NUMBER)) {
        if let Some(text) = metadata.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()) {
            out.values.insert(key.to_string(), text.to_string());
        }
    }
    out.part_number_expression = metadata.get("part_number_expression").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    Ok(out)
}

pub struct SolidCraftProperties {
    cli: PathBuf,
    extensions: Vec<String>,
}

impl SolidCraftProperties {
    pub fn new(cli: PathBuf, extensions: Vec<String>) -> SolidCraftProperties {
        SolidCraftProperties { cli, extensions }
    }
}

impl DesignProperties for SolidCraftProperties {
    fn extensions(&self) -> Vec<String> {
        self.extensions.clone()
    }

    fn read(&self, bytes: &[u8]) -> Result<DesignValues, String> {
        read_design_values(bytes)
    }

    fn write(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
        for (key, text) in values {
            if key != PART_NUMBER && !SYNCED.contains(&key.as_str()) {
                return Err(format!("`{key}` isn't a design property the agent writes"));
            }
            if !text.is_empty() {
                fits_design(text).map_err(|e| format!("`{key}`: {e}"))?;
            }
        }
        if values.is_empty() && stamp.is_none() {
            return Ok(());
        }
        let mut map = Map::new();
        for (key, text) in values {
            map.insert(key.clone(), Value::String(text.clone()));
        }
        if let Some((key, id)) = stamp {
            map.insert(key.to_string(), serde_json::json!({"design": id}));
        }
        run_metadata_set(&self.cli, file, serde_json::json!({"values": map}), "the design properties")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::stamp::tests::zip;
    use pdm_agent_core::stamp::StampRead;

    const KEY: &str = "com.example.pdm-test";
    const STAMP_ID: &str = "0123456789abcdef0123456789abcdef";

    fn texts(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn props(cli: &str) -> SolidCraftProperties {
        SolidCraftProperties::new(PathBuf::from(cli), vec!["sc".into()])
    }

    #[test]
    fn the_designs_own_keys_are_read() {
        let doc = serde_json::json!({
            "features": [],
            "metadata": {
                "project": "Bracket",
                "revision": "B",
                "author": "Ann",
                "organization": "UC",
                "description": "Bracket, left",
                "material": "6061-T6",
                "finish": "Anodised",
                "license": "Internal",
                "part_number": "PN-000042",
                "com.example.tool": { "x": 1 },
                KEY: { "design": STAMP_ID },
                "cache_level": 5,
            },
            "components": [ { "metadata": { "material": "Steel", "author": "Other", "part_number": "CHILD" } } ],
        });
        let sc = zip(&[("document.json", doc.to_string().as_bytes(), true), ("container.json", br#"{"format":"solidcraft-container/1"}"#, false)]);
        let v = read_design_values(&sc).unwrap();
        assert_eq!(
            v.values,
            texts(&[
                ("project", "Bracket"),
                ("revision", "B"),
                ("author", "Ann"),
                ("organization", "UC"),
                ("description", "Bracket, left"),
                ("material", "6061-T6"),
                ("finish", "Anodised"),
                ("license", "Internal"),
                ("part_number", "PN-000042"),
            ])
        );
        assert!(!v.part_number_expression);
    }

    #[test]
    fn text_only_and_no_empty_text() {
        let doc = serde_json::json!({
            "metadata": { "author": 42, "revision": "", "project": null, "part_number_expression": "'P-' + n" },
        });
        let v = read_design_values(doc.to_string().as_bytes()).unwrap();
        assert!(v.values.is_empty());
        assert!(v.part_number_expression);

        let doc = serde_json::json!({ "metadata": { "part_number_expression": "" } });
        let v = read_design_values(doc.to_string().as_bytes()).unwrap();
        assert!(!v.part_number_expression);
    }

    #[test]
    fn no_metadata_is_no_values() {
        let none = serde_json::json!({ "features": [] });
        assert_eq!(read_design_values(none.to_string().as_bytes()).unwrap(), DesignValues::default());
        let null = serde_json::json!({ "features": [], "metadata": null });
        assert_eq!(read_design_values(null.to_string().as_bytes()).unwrap(), DesignValues::default());
        let array = serde_json::json!({ "features": [], "metadata": [] });
        assert!(read_design_values(array.to_string().as_bytes()).is_err());
        // A plain JSON .sc (not a ZIP) reads too.
        let plain = serde_json::json!({ "metadata": { "material": "Oak" } });
        assert_eq!(read_design_values(plain.to_string().as_bytes()).unwrap().get("material"), "Oak");
    }

    #[test]
    fn what_doesnt_read_is_an_error() {
        assert!(read_design_values(b"\x00\x01binary").is_err());
        let sc = zip(&[("document.json", br#"{"metadata":{"material":"Oak"}}"#, true)]);
        let truncated = &sc[..sc.len() - 30];
        assert!(read_design_values(truncated).is_err());
        assert!(read_design_values(&zip(&[("container.json", b"{}", false)])).is_err(), "no document.json");
    }

    #[test]
    fn a_write_checks_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bracket.sc");
        std::fs::write(&file, b"{}").unwrap();
        let p = props("/nonexistent/solidcraft-cli");

        let unknown = p.write(&file, &texts(&[("cache_level", "5")]), None).unwrap_err();
        assert!(unknown.contains("isn't a design property the agent writes"), "{unknown}");
        assert!(!unknown.contains("couldn't run"));

        let long = "a".repeat(4097);
        let too_long = p.write(&file, &texts(&[("material", long.as_str())]), None).unwrap_err();
        assert!(!too_long.contains("couldn't run"), "{too_long}");

        let control = p.write(&file, &texts(&[("material", "a\u{7}b")]), None).unwrap_err();
        assert!(!control.contains("couldn't run"), "{control}");

        assert!(p.write(&file, &BTreeMap::new(), None).is_ok(), "nothing to write runs nothing");

        let missing = p.write(&file, &texts(&[("material", "Oak")]), None).unwrap_err();
        assert!(missing.contains("couldn't run"), "{missing}");
    }

    /// Writes and removes values through the installed `solidcraft-cli`, in place, beside the
    /// design stamp. Only with `PDM_LIVE_SOLIDCRAFT=1`, and with `PDM_TEST_SC_STAMP_DESIGN`
    /// naming a small SolidCraft design with no PDM stamp.
    #[test]
    fn live_properties_are_written_in_place_with_the_stamp() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(sample) = std::env::var_os("PDM_TEST_SC_STAMP_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_STAMP_DESIGN to a small SolidCraft design with no PDM stamp");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        match std::process::Command::new(&cli).arg("--version").output() {
            Ok(out) => eprintln!("solidcraft-cli --version: {}", String::from_utf8_lossy(&out.stdout).trim()),
            Err(e) => eprintln!("solidcraft-cli --version: {e}"),
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bracket.sc");
        std::fs::copy(&sample, &file).unwrap();
        std::fs::write(dir.path().join("bracket.sc.bak"), b"the user's own backup").unwrap();
        let p = SolidCraftProperties::new(cli.clone(), vec!["sc".into()]);

        let first = texts(&[
            ("material", "6061-T6"),
            ("description", "Bracket, left"),
            ("part_number", "PN-000042"),
            ("author", "Line one\nLine two"),
        ]);
        p.write(&file, &first, Some((KEY, STAMP_ID))).unwrap();
        let after = std::fs::read(&file).unwrap();
        let read = p.read(&after).unwrap();
        for (k, v) in &first {
            assert_eq!(read.get(k), v.as_str(), "{k}");
        }
        assert_eq!(crate::stamp::read_stamp(&after, KEY), StampRead::Stamped(STAMP_ID.into()));

        p.write(&file, &texts(&[("material", "")]), None).unwrap();
        let cleared = std::fs::read(&file).unwrap();
        let read = p.read(&cleared).unwrap();
        assert_eq!(read.get("material"), "");
        assert!(!read.values.contains_key("material"));
        assert_eq!(read.get("description"), "Bracket, left");
        assert_eq!(read.get("part_number"), "PN-000042");
        assert_eq!(read.get("author"), "Line one\nLine two");
        assert_eq!(crate::stamp::read_stamp(&cleared, KEY), StampRead::Stamped(STAMP_ID.into()));

        assert_eq!(std::fs::read(dir.path().join("bracket.sc.bak")).unwrap(), b"the user's own backup");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "no leftovers: {names:?}");

        // Compare with a plain save of the sample by the same CLI, without the metadata.
        let plain_dir = tempfile::tempdir().unwrap();
        let plain = plain_dir.path().join("bracket.sc");
        std::fs::copy(&sample, &plain).unwrap();
        let empty = plain_dir.path().join("empty.json");
        std::fs::write(&empty, b"{\"commands\": []}").unwrap();
        let status = std::process::Command::new(&cli)
            .arg("run")
            .arg(&empty)
            .arg("--in")
            .arg(&plain)
            .arg("--save")
            .arg(&plain)
            .arg("--quiet")
            .arg("--allow-errors")
            .status()
            .unwrap();
        assert!(status.success(), "a plain save by {}: {status}", cli.display());
        let plain_bytes = std::fs::read(&plain).unwrap();
        let mut before: Value = serde_json::from_slice(&document_json(&plain_bytes).unwrap()).unwrap();
        let mut now: Value = serde_json::from_slice(&document_json(&cleared).unwrap()).unwrap();
        before.as_object_mut().unwrap().remove("metadata");
        now.as_object_mut().unwrap().remove("metadata");
        assert_eq!(before, now, "only the metadata changed, against a plain save by the same solidcraft-cli");
    }
}
