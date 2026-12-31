//! Required properties of a production release.
//!
//! An organization names the property keys that a production release needs. The check reads the
//! release snapshot. A key is missing when the snapshot has no value for it, or the value is null,
//! or the value is text that is empty or only white space. The key `description` means the item's
//! description.
//!
//! The rule is chosen by the kind of the design: a part, an assembly or a drawing. The kind comes
//! from the file type when the type names it. Otherwise it comes from the uses that the client
//! reported at check-in.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{PdmError, version_filename};

/// The kinds of design that a release rule can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesignKind {
    Part,
    Assembly,
    Drawing,
}

impl DesignKind {
    /// The three kinds, in the order of the wire format.
    pub const ALL: [DesignKind; 3] = [DesignKind::Part, DesignKind::Assembly, DesignKind::Drawing];

    /// The word of the kind on the wire and in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            DesignKind::Part => "part",
            DesignKind::Assembly => "assembly",
            DesignKind::Drawing => "drawing",
        }
    }

    /// The kind with this word, or None for any other word.
    pub fn parse(word: &str) -> Option<DesignKind> {
        DesignKind::ALL.into_iter().find(|k| k.as_str() == word)
    }

    /// The kind in a sentence, with its article: "a part", "an assembly", "a drawing".
    fn with_article(self) -> &'static str {
        match self {
            DesignKind::Part => "a part",
            DesignKind::Assembly => "an assembly",
            DesignKind::Drawing => "a drawing",
        }
    }
}

/// What the PDM knows about one version, for its kind. `uses_design` and `draws_design` say
/// whether the version has a design use or a drawing use that the client reported.
#[derive(Debug, Clone, Copy)]
pub struct KindEvidence<'a> {
    /// The file name of the version, with its native format as extension.
    pub filename: &'a str,
    /// The version uses at least one other design (a `model` or `assembly` use that is not only
    /// a `reference` use).
    pub uses_design: bool,
    /// The version has a `drawing` use.
    pub draws_design: bool,
    /// Whether the design has bodies of its own. None when the client did not say.
    pub own_bodies: Option<bool>,
    /// Whether the client reported the designs that it uses.
    pub references_reported: Option<bool>,
}

/// A kind that the evidence gives. `assumed` is true for a part that the client did not report
/// the uses of. Without the uses, a design is a part by guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindFound {
    pub kind: DesignKind,
    pub assumed: bool,
}

/// File extensions that name a drawing (lower case).
const DRAWING_EXTS: [&str; 4] = ["scdwg", "slddrw", "idw", "catdrawing"];
/// File extensions that name an assembly (lower case).
const ASSEMBLY_EXTS: [&str; 4] = ["scasm", "sldasm", "iam", "catproduct"];
/// File extensions that name a part (lower case).
const PART_EXTS: [&str; 4] = ["scprt", "sldprt", "ipt", "catpart"];
/// Design file extensions that do not name a kind. The kind comes from the evidence (lower case).
const OTHER_DESIGN_EXTS: [&str; 27] = [
    "sc",
    "solidcraft",
    "solvecraft",
    "step",
    "stp",
    "igs",
    "iges",
    "fcstd",
    "3dm",
    "3mf",
    "stl",
    "obj",
    "glb",
    "gltf",
    "prt",
    "x_t",
    "f3d",
    "f3z",
    "sat",
    "sab",
    "smt",
    "smb",
    "jt",
    "cgr",
    "wrl",
    "pvz",
    "onshape-bundle",
];
/// File extensions of the designs that the agent copies the design properties of (lower case).
/// These are the default file types of its SolidCraft connector. A test compares the two lists.
const DESIGN_PROPERTY_EXTS: [&str; 2] = ["sc", "solidcraft"];
/// The property keys that the agent copies between a design and its item. A test compares this list
/// with the agent's list.
const DESIGN_PROPERTY_KEYS: [&str; 8] =
    ["project", "revision", "author", "organization", "description", "material", "finish", "license"];

/// The extension of a file name, in lower case. Empty when the name has no extension.
fn extension_of(filename: &str) -> String {
    std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// The kind of a version, or None for a file that is never checked (documents, images, and so on).
///
/// A file type that names a kind wins. Otherwise the uses decide: an assembly uses another design,
/// a drawing has a drawing use and no bodies of its own, and any other design is a part. A part
/// is assumed when the client did not report its uses.
pub fn design_kind(evidence: &KindEvidence<'_>) -> Option<KindFound> {
    let ext = extension_of(evidence.filename);
    let named = |kind| Some(KindFound { kind, assumed: false });
    if DRAWING_EXTS.contains(&ext.as_str()) {
        return named(DesignKind::Drawing);
    }
    if ASSEMBLY_EXTS.contains(&ext.as_str()) {
        return named(DesignKind::Assembly);
    }
    if PART_EXTS.contains(&ext.as_str()) {
        return named(DesignKind::Part);
    }
    if !OTHER_DESIGN_EXTS.contains(&ext.as_str()) {
        return None;
    }
    // Only a part is a guess: the uses that make an assembly or a drawing are reported uses.
    if evidence.uses_design {
        return named(DesignKind::Assembly);
    }
    if evidence.draws_design && evidence.own_bodies != Some(true) {
        return named(DesignKind::Drawing);
    }
    Some(KindFound {
        kind: DesignKind::Part,
        assumed: evidence.references_reported != Some(true),
    })
}

/// The kind of a stored version, from its file name and its native format (the same name that
/// the agent and the portal show). Any case is allowed in the extension.
pub fn design_kind_of_version(
    filename: &str,
    native_format: &str,
    uses_design: bool,
    draws_design: bool,
    own_bodies: Option<bool>,
    references_reported: Option<bool>,
) -> Option<KindFound> {
    let name = version_filename(filename, native_format);
    design_kind(&KindEvidence {
        filename: &name,
        uses_design,
        draws_design,
        own_bodies,
        references_reported,
    })
}

/// When a release refuses, or only warns about, a missing property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequireMode {
    /// No check.
    #[default]
    Off,
    /// The release goes ahead, and the answer lists the missing keys.
    Warn,
    /// A production release is refused while a key is missing.
    Strict,
}

/// The rule of one kind: the mode and the keys that a production release needs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KindRule {
    pub mode: RequireMode,
    pub keys: Vec<String>,
}

impl KindRule {
    /// What the rule checks: its mode and its keys. None for a rule that checks nothing.
    fn checked(&self) -> Option<(RequireMode, &[String])> {
        (self.mode != RequireMode::Off && !self.keys.is_empty())
            .then_some((self.mode, self.keys.as_slice()))
    }
}

/// The rules of all three kinds. The default has every kind off, with no keys.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct RequiredProperties {
    pub part: KindRule,
    pub assembly: KindRule,
    pub drawing: KindRule,
}

/// The most keys that one kind may name.
pub const MAX_REQUIRED_PROPERTIES: usize = 50;
/// The most characters that one key may have.
pub const MAX_REQUIRED_PROPERTY_KEY: usize = 200;

impl RequiredProperties {
    /// The rule of one kind.
    pub fn rule(&self, kind: DesignKind) -> &KindRule {
        match kind {
            DesignKind::Part => &self.part,
            DesignKind::Assembly => &self.assembly,
            DesignKind::Drawing => &self.drawing,
        }
    }

    /// The rules from the stored setting, an object with one entry per kind. Each kind is read on
    /// its own. A missing or unreadable kind gives its default, and does not change the others.
    pub fn from_stored(stored: Option<&Value>) -> Self {
        let read = |kind: DesignKind| -> KindRule {
            stored
                .and_then(|s| s.get(kind.as_str()))
                .and_then(|v| serde_json::from_value::<KindRule>(v.clone()).ok())
                .unwrap_or_default()
        };
        RequiredProperties {
            part: read(DesignKind::Part),
            assembly: read(DesignKind::Assembly),
            drawing: read(DesignKind::Drawing),
        }
    }
}

/// Checks one rule from a client. Each key is trimmed. The result is refused when a key is empty,
/// when a key is given twice, when there are too many keys, or when a key is too long. An empty
/// list is allowed.
pub fn clean_rule(kind: DesignKind, rule: &KindRule) -> Result<KindRule, PdmError> {
    let kind = kind.as_str();
    if rule.keys.len() > MAX_REQUIRED_PROPERTIES {
        return Err(PdmError::Validation(format!(
            "The {kind} rule has {} keys. The limit is {MAX_REQUIRED_PROPERTIES}. Remove some keys.",
            rule.keys.len()
        )));
    }
    let mut keys: Vec<String> = Vec::with_capacity(rule.keys.len());
    for raw in &rule.keys {
        let key = raw.trim();
        if key.is_empty() {
            return Err(PdmError::Validation(format!(
                "The {kind} rule has an empty property key. Give each key a name, or remove it."
            )));
        }
        if key.chars().count() > MAX_REQUIRED_PROPERTY_KEY {
            return Err(PdmError::Validation(format!(
                "The {kind} rule has the property key \"{key}\". A key may have at most {MAX_REQUIRED_PROPERTY_KEY} characters."
            )));
        }
        if keys.iter().any(|k| k == key) {
            return Err(PdmError::Validation(format!(
                "The {kind} rule names the property \"{key}\" twice. Name each key once."
            )));
        }
        keys.push(key.to_string());
    }
    Ok(KindRule { mode: rule.mode, keys })
}

/// The keys of `keys` that the snapshot does not give a value, in the order of `keys`. The key
/// `description` reads the item's description. A null value, and text that is empty or only white
/// space, count as missing. 0, false, an empty list and an empty object are values.
pub fn missing_properties(snapshot: &Value, keys: &[String]) -> Vec<String> {
    keys.iter()
        .filter(|key| !has_value(snapshot, key))
        .cloned()
        .collect()
}

/// Whether the snapshot gives a value for the key (see [`missing_properties`]).
fn has_value(snapshot: &Value, key: &str) -> bool {
    let value = if key == "description" {
        snapshot.get("description")
    } else {
        snapshot
            .get("properties")
            .and_then(|list| list.as_array())
            .and_then(|list| {
                list.iter()
                    .find(|p| p.get("key").and_then(|k| k.as_str()) == Some(key))
            })
            .and_then(|p| p.get("value"))
    };
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true,
    }
}

/// The result of the check of one version against the rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequiredPropertiesCheck {
    /// The kind of the version, or None when the file is never checked.
    pub kind: Option<DesignKind>,
    /// The kind is a guess, and an assembly would be checked in another way.
    pub kind_assumed: bool,
    pub mode: RequireMode,
    /// The keys of the rule. Empty when the mode is off.
    pub required: Vec<String>,
    /// The keys of `required` that have no value, in the order of `required`.
    pub missing: Vec<String>,
    /// The keys of `missing` that the design can also give. An agent with the default settings
    /// copies them from the design properties at a check-in. Empty for a file type whose design
    /// properties such an agent does not copy.
    pub from_design: Vec<String>,
}

/// Checks a snapshot against the rules, for the kind that the evidence gives. With no kind, or
/// with the mode off, nothing is required and nothing is missing. `filename` is the file name of
/// the version, with its native format as extension.
pub fn check_required_properties(
    rules: &RequiredProperties,
    found: Option<KindFound>,
    filename: &str,
    snapshot: &Value,
) -> RequiredPropertiesCheck {
    let Some(found) = found else {
        return RequiredPropertiesCheck {
            kind: None,
            kind_assumed: false,
            mode: RequireMode::Off,
            required: Vec::new(),
            missing: Vec::new(),
            from_design: Vec::new(),
        };
    };
    let rule = rules.rule(found.kind);
    let kind_assumed = found.assumed && rules.assembly.checked() != rules.part.checked();
    let (required, missing) = if rule.mode == RequireMode::Off {
        (Vec::new(), Vec::new())
    } else {
        (rule.keys.clone(), missing_properties(snapshot, &rule.keys))
    };
    let from_design: Vec<String> = if DESIGN_PROPERTY_EXTS.contains(&extension_of(filename).as_str()) {
        missing
            .iter()
            .filter(|key| DESIGN_PROPERTY_KEYS.contains(&key.as_str()))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    RequiredPropertiesCheck {
        kind: Some(found.kind),
        kind_assumed,
        mode: rule.mode,
        required,
        missing,
        from_design,
    }
}

impl RequiredPropertiesCheck {
    /// The refusal text of a strict check with missing keys. None in every other case. The text
    /// names the part, the kind, and the missing keys. It names the design properties only for
    /// the keys in `from_design`.
    pub fn refusal(&self, part_number: &str) -> Option<String> {
        if self.mode != RequireMode::Strict || self.missing.is_empty() {
            return None;
        }
        let article = self.kind.map_or("a part", DesignKind::with_article);
        let assumed = if self.kind_assumed {
            "The PDM took this design for a part, because its client did not report the designs that it uses. "
        } else {
            ""
        };
        let hint = if self.from_design.is_empty() {
            "Set each value on the item page. Then release again.".to_string()
        } else {
            format!(
                "Set each value on the item page, or set {} in the design properties and check in the design with the agent. Then release again.",
                self.from_design.join(", ")
            )
        };
        Some(format!(
            "{part_number} was not released. A production release of {article} needs a value for: {}. {assumed}{hint}",
            self.missing.join(", ")
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;

    fn evidence(filename: &str) -> KindEvidence<'_> {
        KindEvidence {
            filename,
            uses_design: false,
            draws_design: false,
            own_bodies: None,
            references_reported: Some(true),
        }
    }

    fn kind_of(filename: &str) -> Option<DesignKind> {
        design_kind(&evidence(filename)).map(|f| f.kind)
    }

    #[test]
    fn the_file_type_names_the_kind_first() {
        for ext in ["scdwg", "slddrw", "idw", "catdrawing"] {
            assert_eq!(kind_of(&format!("a.{ext}")), Some(DesignKind::Drawing), "{ext}");
        }
        for ext in ["scasm", "sldasm", "iam", "catproduct"] {
            assert_eq!(kind_of(&format!("a.{ext}")), Some(DesignKind::Assembly), "{ext}");
        }
        for ext in ["scprt", "sldprt", "ipt", "catpart"] {
            assert_eq!(kind_of(&format!("a.{ext}")), Some(DesignKind::Part), "{ext}");
        }
    }

    #[test]
    fn the_file_type_wins_over_the_uses() {
        let with_uses = KindEvidence {
            filename: "a.sldprt",
            uses_design: true,
            draws_design: true,
            own_bodies: Some(false),
            references_reported: Some(true),
        };
        assert_eq!(
            design_kind(&with_uses),
            Some(KindFound { kind: DesignKind::Part, assumed: false })
        );
    }

    #[test]
    fn extensions_are_read_in_any_case() {
        assert_eq!(kind_of("A.SLDASM"), Some(DesignKind::Assembly));
        assert_eq!(kind_of("Panel.Sc"), Some(DesignKind::Part));
    }

    #[test]
    fn a_design_with_a_design_use_is_an_assembly() {
        let e = KindEvidence { uses_design: true, ..evidence("box.sc") };
        assert_eq!(
            design_kind(&e),
            Some(KindFound { kind: DesignKind::Assembly, assumed: false })
        );
    }

    #[test]
    fn a_design_with_a_drawing_use_and_no_bodies_is_a_drawing() {
        let e = KindEvidence { draws_design: true, own_bodies: Some(false), ..evidence("sheet.sc") };
        assert_eq!(design_kind(&e).map(|f| f.kind), Some(DesignKind::Drawing));
        let e = KindEvidence { draws_design: true, own_bodies: None, ..evidence("sheet.sc") };
        assert_eq!(design_kind(&e).map(|f| f.kind), Some(DesignKind::Drawing));
    }

    #[test]
    fn a_design_with_a_drawing_use_and_bodies_is_a_part() {
        let e = KindEvidence { draws_design: true, own_bodies: Some(true), ..evidence("plate.sc") };
        assert_eq!(design_kind(&e).map(|f| f.kind), Some(DesignKind::Part));
    }

    #[test]
    fn a_design_with_no_uses_is_a_part() {
        assert_eq!(kind_of("plate.step"), Some(DesignKind::Part));
    }

    #[test]
    fn a_part_without_reported_references_is_an_assumed_kind() {
        let e = KindEvidence { references_reported: None, ..evidence("plate.sc") };
        assert_eq!(
            design_kind(&e),
            Some(KindFound { kind: DesignKind::Part, assumed: true })
        );
        let e = KindEvidence { references_reported: Some(false), ..evidence("x.sc") };
        assert_eq!(
            design_kind(&e),
            Some(KindFound { kind: DesignKind::Part, assumed: true })
        );
    }

    #[test]
    fn an_assembly_or_a_drawing_is_never_assumed() {
        let e = KindEvidence { references_reported: None, uses_design: true, ..evidence("x.sc") };
        assert_eq!(
            design_kind(&e),
            Some(KindFound { kind: DesignKind::Assembly, assumed: false })
        );
        let e = KindEvidence {
            references_reported: None,
            draws_design: true,
            own_bodies: Some(false),
            ..evidence("sheet.sc")
        };
        assert_eq!(
            design_kind(&e),
            Some(KindFound { kind: DesignKind::Drawing, assumed: false })
        );
    }

    #[test]
    fn other_files_are_never_checked() {
        for name in ["spec.pdf", "parts.dxf", "parts.dwg", "data.json", "notes.txt", "photo.png", "README"] {
            assert_eq!(kind_of(name), None, "{name}");
        }
    }

    #[test]
    fn version_filename_decides_the_kind() {
        // A file named .step with a native format of sc is a design (the stored name is .sc).
        let found = design_kind_of_version("plate.step", "SC", false, false, None, Some(true));
        assert_eq!(found.map(|f| f.kind), Some(DesignKind::Part));
        let found = design_kind_of_version("plate.sldprt", "", false, false, None, Some(true));
        assert_eq!(found.map(|f| f.kind), Some(DesignKind::Part));
        assert_eq!(design_kind_of_version("spec.pdf", "", false, false, None, None), None);
    }

    #[test]
    fn the_lists_of_the_converters_give_a_kind() {
        for ext in crate::DUTCHMAN_EXTS
            .iter()
            .chain(crate::CAD_CONVERT_EXTS.iter())
            .chain(crate::MESH_EXTS.iter())
            .chain(crate::PREVIEW_DIRECT_EXTS.iter().filter(|e| **e != "json"))
            .chain(crate::PREVIEW_CONVERT_EXTS.iter().filter(|e| **e != "ipj"))
        {
            assert!(kind_of(&format!("x.{ext}")).is_some(), "{ext} gives no kind");
        }
    }

    #[test]
    fn a_missing_value_is_null_or_blank_text_only() {
        let snapshot = json!({
            "part_number": "P-1",
            "description": "  ",
            "properties": [
                { "key": "material", "value_type": "text", "value": "oak" },
                { "key": "finish", "value_type": "text", "value": null },
                { "key": "note", "value_type": "text", "value": "   " },
                { "key": "count", "value_type": "number", "value": 0 },
                { "key": "flag", "value_type": "bool", "value": false },
                { "key": "tags", "value_type": "list", "value": [] },
                { "key": "extra", "value_type": "map", "value": {} },
                { "key": "description", "value_type": "text", "value": "a property" },
            ],
        });
        let keys: Vec<String> = [
            "material", "finish", "note", "count", "flag", "tags", "extra", "absent", "description",
        ]
        .iter()
        .map(|k| k.to_string())
        .collect();
        assert_eq!(
            missing_properties(&snapshot, &keys),
            vec!["finish", "note", "absent", "description"]
        );
    }

    #[test]
    fn the_description_key_reads_the_item_description_only() {
        let snapshot = json!({
            "description": "Panel",
            "properties": [{ "key": "description", "value_type": "text", "value": "other" }],
        });
        assert!(missing_properties(&snapshot, &["description".to_string()]).is_empty());
        let empty = json!({ "description": "", "properties": [] });
        assert_eq!(missing_properties(&empty, &["description".to_string()]), vec!["description"]);
    }

    #[test]
    fn keys_compare_exactly() {
        let snapshot = json!({
            "properties": [{ "key": "Material", "value_type": "text", "value": "oak" }],
        });
        assert_eq!(missing_properties(&snapshot, &["material".to_string()]), vec!["material"]);
    }

    #[test]
    fn clean_rule_trims_and_keeps_the_order() {
        let rule = KindRule {
            mode: RequireMode::Warn,
            keys: vec!["  material ".into(), "finish".into()],
        };
        let clean = clean_rule(DesignKind::Part, &rule).expect("clean");
        assert_eq!(clean.keys, vec!["material", "finish"]);
        assert_eq!(clean.mode, RequireMode::Warn);
    }

    #[test]
    fn clean_rule_allows_an_empty_list_in_any_mode() {
        let rule = KindRule { mode: RequireMode::Strict, keys: vec![] };
        assert_eq!(clean_rule(DesignKind::Drawing, &rule).expect("clean"), rule);
    }

    #[test]
    fn clean_rule_refuses_bad_keys_and_names_the_kind() {
        let text = |rule: KindRule| match clean_rule(DesignKind::Assembly, &rule) {
            Err(PdmError::Validation(m)) => m,
            other => panic!("not refused: {other:?}"),
        };
        let mode = RequireMode::Strict;
        assert_eq!(
            text(KindRule { mode, keys: vec!["  ".into()] }),
            "The assembly rule has an empty property key. Give each key a name, or remove it."
        );
        assert_eq!(
            text(KindRule { mode, keys: vec!["a".into(), " a ".into()] }),
            "The assembly rule names the property \"a\" twice. Name each key once."
        );
        let long = "k".repeat(MAX_REQUIRED_PROPERTY_KEY + 1);
        assert!(text(KindRule { mode, keys: vec![long] }).contains("at most 200 characters"));
        let many: Vec<String> = (0..=MAX_REQUIRED_PROPERTIES).map(|i| format!("k{i}")).collect();
        assert_eq!(
            text(KindRule { mode, keys: many }),
            "The assembly rule has 51 keys. The limit is 50. Remove some keys."
        );
        let exact = "k".repeat(MAX_REQUIRED_PROPERTY_KEY);
        assert!(clean_rule(DesignKind::Part, &KindRule { mode, keys: vec![exact] }).is_ok());
    }

    #[test]
    fn from_stored_reads_each_kind_on_its_own() {
        let stored = json!({
            "part": { "mode": "strict", "keys": ["material"] },
            "assembly": { "mode": "shout", "keys": ["x"] },
        });
        let rules = RequiredProperties::from_stored(Some(&stored));
        assert_eq!(rules.part, KindRule { mode: RequireMode::Strict, keys: vec!["material".into()] });
        assert_eq!(rules.assembly, KindRule::default());
        assert_eq!(rules.drawing, KindRule::default());
        assert_eq!(RequiredProperties::from_stored(None), RequiredProperties::default());
    }

    #[test]
    fn kind_assumed_needs_different_part_and_assembly_rules() {
        let found = Some(KindFound { kind: DesignKind::Part, assumed: true });
        let snapshot = json!({ "properties": [] });
        let mut rules = RequiredProperties {
            part: KindRule { mode: RequireMode::Warn, keys: vec!["material".into()] },
            ..RequiredProperties::default()
        };
        // The default assembly rule is off, so the two rules differ.
        assert!(check_required_properties(&rules, found, "a.sc", &snapshot).kind_assumed);
        rules.assembly = rules.part.clone();
        assert!(!check_required_properties(&rules, found, "a.sc", &snapshot).kind_assumed);
        let sure = Some(KindFound { kind: DesignKind::Part, assumed: false });
        assert!(!check_required_properties(&rules, sure, "a.sc", &snapshot).kind_assumed);
        // Two rules that check nothing do not differ, also when their lists or modes do.
        rules.part.mode = RequireMode::Off;
        rules.assembly = KindRule { mode: RequireMode::Strict, keys: vec![] };
        assert!(!check_required_properties(&rules, found, "a.sc", &snapshot).kind_assumed);
    }

    #[test]
    fn a_check_with_no_kind_or_mode_off_requires_nothing() {
        let snapshot = json!({ "properties": [] });
        let mut rules = RequiredProperties {
            part: KindRule { mode: RequireMode::Strict, keys: vec!["material".into()] },
            ..RequiredProperties::default()
        };
        let none = check_required_properties(&rules, None, "a.sc", &snapshot);
        assert_eq!(none.kind, None);
        assert_eq!(none.mode, RequireMode::Off);
        assert!(none.required.is_empty() && none.missing.is_empty());
        rules.part.mode = RequireMode::Off;
        let off = check_required_properties(
            &rules,
            Some(KindFound { kind: DesignKind::Part, assumed: false }),
            "a.sc",
            &snapshot,
        );
        assert!(off.required.is_empty() && off.missing.is_empty());
        assert_eq!(off.mode, RequireMode::Off);
    }

    #[test]
    fn the_refusal_text_names_the_part_the_kind_and_the_keys() {
        let snapshot = json!({ "properties": [{ "key": "material", "value_type": "text", "value": "" }] });
        let rules = RequiredProperties {
            assembly: KindRule {
                mode: RequireMode::Strict,
                keys: vec!["material".into(), "finish".into()],
            },
            ..RequiredProperties::default()
        };
        let check = check_required_properties(
            &rules,
            Some(KindFound { kind: DesignKind::Assembly, assumed: false }),
            "a.sc",
            &snapshot,
        );
        assert_eq!(
            check.refusal("SC-7").as_deref(),
            Some(
                "SC-7 was not released. A production release of an assembly needs a value for: material, finish. Set each value on the item page, or set material, finish in the design properties and check in the design with the agent. Then release again."
            )
        );
    }

    #[test]
    fn the_refusal_text_says_when_the_kind_is_assumed() {
        let snapshot = json!({ "properties": [] });
        let rules = RequiredProperties {
            part: KindRule { mode: RequireMode::Strict, keys: vec!["material".into()] },
            ..RequiredProperties::default()
        };
        let check = check_required_properties(
            &rules,
            Some(KindFound { kind: DesignKind::Part, assumed: true }),
            "a.sc",
            &snapshot,
        );
        assert_eq!(
            check.refusal("SC-7").as_deref(),
            Some(
                "SC-7 was not released. A production release of a part needs a value for: material. The PDM took this design for a part, because its client did not report the designs that it uses. Set each value on the item page, or set material in the design properties and check in the design with the agent. Then release again."
            )
        );
    }

    #[test]
    fn the_hint_names_the_design_only_for_a_file_and_a_key_that_the_agent_copies() {
        let snapshot = json!({ "properties": [] });
        let keys = vec!["material".to_string(), "erp.cost_center".to_string()];
        let rules = RequiredProperties {
            part: KindRule { mode: RequireMode::Strict, keys: keys.clone() },
            assembly: KindRule { mode: RequireMode::Strict, keys: keys.clone() },
            drawing: KindRule { mode: RequireMode::Strict, keys },
        };
        let design_hint = "Set each value on the item page, or set material in the design properties and check in the design with the agent. Then release again.";
        let item_hint = "Set each value on the item page. Then release again.";

        // A `.sc` file that holds only a drawing is a drawing, and the agent copies its properties.
        let only_a_drawing =
            KindEvidence { draws_design: true, own_bodies: Some(false), ..evidence("d.sc") };
        for (evidence, kind) in [
            (evidence("a.sc"), DesignKind::Part),
            (evidence("P.SOLIDCRAFT"), DesignKind::Part),
            (only_a_drawing, DesignKind::Drawing),
        ] {
            let filename = evidence.filename;
            let check = check_required_properties(&rules, design_kind(&evidence), filename, &snapshot);
            assert_eq!(check.kind, Some(kind), "{filename}");
            assert_eq!(check.from_design, vec!["material"], "{filename}");
            let text = check.refusal("P-1").expect("refused");
            assert!(text.ends_with(design_hint), "{filename}: {text}");
        }

        for filename in ["a.scdwg", "a.scasm", "a.scprt", "a.step", "a.sldprt"] {
            let found = design_kind(&evidence(filename));
            let check = check_required_properties(&rules, found, filename, &snapshot);
            assert_eq!(check.missing.len(), 2, "{filename}");
            assert!(check.from_design.is_empty(), "{filename}");
            let text = check.refusal("P-1").expect("refused");
            assert!(text.ends_with(item_hint), "{filename}: {text}");
            assert!(!text.contains("design properties"), "{filename}: {text}");
        }

        let found = Some(KindFound { kind: DesignKind::Drawing, assumed: false });
        let check = check_required_properties(&rules, found, "a.scdwg", &snapshot);
        assert_eq!(
            check.refusal("D-1").as_deref(),
            Some(
                "D-1 was not released. A production release of a drawing needs a value for: material, erp.cost_center. Set each value on the item page. Then release again."
            )
        );
    }

    #[test]
    fn the_design_property_lists_are_the_agents() {
        assert_eq!(DESIGN_PROPERTY_KEYS, pdm_agent_core::props::SYNCED);
        assert_eq!(
            DESIGN_PROPERTY_EXTS,
            pdm_agent_core::config::ConnectorKind::Solidcraft.default_extensions()
        );
    }

    #[test]
    fn only_a_strict_check_with_missing_keys_refuses() {
        let snapshot = json!({ "properties": [] });
        let mut rules = RequiredProperties {
            drawing: KindRule { mode: RequireMode::Warn, keys: vec!["material".into()] },
            ..RequiredProperties::default()
        };
        let found = Some(KindFound { kind: DesignKind::Drawing, assumed: false });
        let warn = check_required_properties(&rules, found, "a.sc", &snapshot);
        assert_eq!(warn.missing, vec!["material"]);
        assert_eq!(warn.refusal("D-1"), None);
        rules.drawing.mode = RequireMode::Strict;
        let strict = check_required_properties(&rules, found, "a.sc", &json!({ "properties": [{ "key": "material", "value_type": "text", "value": "oak" }] }));
        assert_eq!(strict.refusal("D-1"), None);
    }
}
