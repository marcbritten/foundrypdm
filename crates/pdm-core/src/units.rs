//! Organization default units: display, export/DXF and nesting, plus decimal places per unit.
//!
//! Lengths are always stored internally in millimetres; these settings only choose the unit the
//! portal displays and the unit written to exported flat-pattern DXF. An admin sets the
//! organization default (`organizations.settings->'units'`); a member may override the display and
//! export units for themselves, and a missing override follows the organization (see
//! `UserUnitPrefs`). The nesting unit is the fallback for a fresh nest panel; the panel's own
//! selector and the org's nest defaults (`NestDefaults.units`) still override it per job.

use serde_json::{Value, json};

use crate::PdmError;

/// The two length units the portal works in. Millimetres stay the stored unit; inches are the
/// alternative shops work in. (Centimetres and feet-inches may come later.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LengthUnit {
    /// Millimetres.
    #[serde(rename = "mm")]
    Mm,
    /// Inches.
    #[serde(rename = "in")]
    Inch,
}

impl LengthUnit {
    /// Parse a user-facing unit string. The names the settings forms and the nest panel offer are
    /// accepted, plus the usual spellings of each.
    pub fn parse(s: &str) -> Result<Self, PdmError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mm" | "millimetre" | "millimetres" | "millimeter" | "millimeters" | "metric" => {
                Ok(Self::Mm)
            }
            "in" | "inch" | "inches" | "imperial" => Ok(Self::Inch),
            other => Err(bad(&format!(
                "unit must be 'mm' or 'in', not '{other}'"
            ))),
        }
    }

    /// A stored value as read back: an unreadable unit reads as millimetres, so one stale entry
    /// does not discard the rest of the settings.
    pub fn from_stored(s: Option<&str>) -> Self {
        s.and_then(|s| Self::parse(s).ok()).unwrap_or(Self::Mm)
    }

    /// Millimetres per one of this unit (1 for mm, 25.4 for inches).
    pub fn mm_per(self) -> f64 {
        match self {
            Self::Mm => 1.0,
            Self::Inch => 25.4,
        }
    }

    /// The DXF `$INSUNITS` group-70 code for this unit (4 millimetres, 1 inch).
    pub fn insunits(self) -> i32 {
        match self {
            Self::Mm => 4,
            Self::Inch => 1,
        }
    }

    /// The short label the portal shows: "mm" or "in".
    pub fn label(self) -> &'static str {
        match self {
            Self::Mm => "mm",
            Self::Inch => "in",
        }
    }
}

/// Decimal places shown per unit. The defaults keep what the portal showed before the setting
/// existed: up to 2 decimals in millimetres, 3 in inches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Precision {
    /// Decimal places for millimetre lengths.
    #[serde(rename = "mm")]
    pub mm: u8,
    /// Decimal places for inch lengths.
    #[serde(rename = "in")]
    pub inch: u8,
}

impl Default for Precision {
    fn default() -> Self {
        Self { mm: 2, inch: 3 }
    }
}

impl Precision {
    fn parse(value: &Value) -> Result<Self, PdmError> {
        let obj = value
            .as_object()
            .ok_or_else(|| bad("precision must be an object with mm and in"))?;
        if let Some(key) = obj.keys().find(|k| *k != "mm" && *k != "in") {
            return Err(bad(&format!("unknown precision field {key}; expected mm and in")));
        }
        let places = |key: &str| -> Result<u8, PdmError> {
            let n = obj
                .get(key)
                .and_then(Value::as_u64)
                .filter(|n| *n <= 6)
                .ok_or_else(|| bad(&format!("{key} must be a whole number from 0 to 6")))?;
            Ok(n as u8)
        };
        Ok(Self {
            mm: places("mm")?,
            inch: places("in")?,
        })
    }
}

/// The organization's default units. Every field has a default, so a settings object that leaves
/// one out keeps the default; a stored object that no longer parses keeps the defaults too.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UnitSettings {
    /// The unit lengths are displayed in (bounding boxes, dimensions panel, measure, thicknesses).
    pub display: LengthUnit,
    /// The unit written to exported flat-pattern DXF (`$INSUNITS` and geometry scale) and
    /// production packages.
    pub export: LengthUnit,
    /// The unit a fresh nest panel starts in. The panel's own selector and the org's nest
    /// defaults override it per job.
    pub nest: LengthUnit,
    /// Decimal places per unit.
    pub precision: Precision,
}

impl Default for UnitSettings {
    fn default() -> Self {
        Self {
            display: LengthUnit::Mm,
            export: LengthUnit::Mm,
            // The nest panel's built-in default is inches; keeping it here means an organization
            // that never touched the setting sees no change.
            nest: LengthUnit::Inch,
            precision: Precision::default(),
        }
    }
}

impl UnitSettings {
    /// A stored value as read back (`organizations.settings->'units'`). Each part that is missing
    /// or no longer valid reads as its default.
    pub fn from_stored(value: Option<&Value>) -> Self {
        let mut out = Self::default();
        let Some(obj) = value.and_then(Value::as_object) else {
            return out;
        };
        if let Some(v) = obj.get("display") {
            out.display = v.as_str().and_then(|s| LengthUnit::parse(s).ok()).unwrap_or(out.display);
        }
        if let Some(v) = obj.get("export") {
            out.export = v.as_str().and_then(|s| LengthUnit::parse(s).ok()).unwrap_or(out.export);
        }
        if let Some(v) = obj.get("nest") {
            out.nest = v.as_str().and_then(|s| LengthUnit::parse(s).ok()).unwrap_or(out.nest);
        }
        if let Some(v) = obj.get("precision").and_then(Value::as_object) {
            if let Ok(p) = Precision::parse(&Value::Object(v.clone())) {
                out.precision = p;
            }
        }
        out
    }

    /// Apply a partial update: only the fields present in `patch` change, an unknown field is
    /// refused, and each present field is validated. Used for `PUT /settings/units` so a save
    /// that leaves a field out keeps the stored value.
    pub fn apply_patch(&mut self, patch: &Value) -> Result<(), PdmError> {
        let obj = patch
            .as_object()
            .ok_or_else(|| bad("expected an object with display, export, nest and/or precision"))?;
        if let Some(key) = obj
            .keys()
            .find(|k| !matches!(k.as_str(), "display" | "export" | "nest" | "precision"))
        {
            return Err(bad(&format!(
                "unknown field {key}; expected display, export, nest and/or precision"
            )));
        }
        if let Some(v) = obj.get("display") {
            self.display = parse_unit_field("display", v)?;
        }
        if let Some(v) = obj.get("export") {
            self.export = parse_unit_field("export", v)?;
        }
        if let Some(v) = obj.get("nest") {
            self.nest = parse_unit_field("nest", v)?;
        }
        if let Some(v) = obj.get("precision") {
            self.precision = Precision::parse(v)?;
        }
        Ok(())
    }

    /// The whole object as stored JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "display": self.display.label(),
            "export": self.export.label(),
            "nest": self.nest.label(),
            "precision": { "mm": self.precision.mm, "in": self.precision.inch },
        })
    }

    /// The units this user actually gets: their own overrides where they set one, the
    /// organization default otherwise.
    pub fn with_user_overrides(&self, user: &UserUnitPrefs) -> Self {
        Self {
            display: user.display.unwrap_or(self.display),
            export: user.export.unwrap_or(self.export),
            nest: self.nest,
            precision: self.precision,
        }
    }
}

/// A user's own unit overrides. `None` follows the organization default. Only the display and
/// export units can be overridden: the nesting unit is chosen per job in the panel, and the
/// precision is the organization's.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UserUnitPrefs {
    /// The user's display unit, or `None` to follow the organization.
    pub display: Option<LengthUnit>,
    /// The user's export unit, or `None` to follow the organization.
    pub export: Option<LengthUnit>,
}

impl UserUnitPrefs {
    /// Parse a request body: an object with `display` and `export`, each "mm", "in" or null.
    /// A missing or null field clears that override (follow the organization again). An unknown
    /// field is refused.
    pub fn parse(value: &Value) -> Result<Self, PdmError> {
        let obj = value
            .as_object()
            .ok_or_else(|| bad("expected an object with display and export"))?;
        if let Some(key) = obj.keys().find(|k| *k != "display" && *k != "export") {
            return Err(bad(&format!("unknown field {key}; expected display and export")));
        }
        let one = |key: &str| -> Result<Option<LengthUnit>, PdmError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => {
                    let s = v
                        .as_str()
                        .ok_or_else(|| bad(&format!("{key} must be 'mm', 'in' or null")))?;
                    Ok(Some(LengthUnit::parse(s)?))
                }
            }
        };
        Ok(Self {
            display: one("display")?,
            export: one("export")?,
        })
    }

    /// The overrides as JSON: each field "mm", "in" or null.
    pub fn to_json(&self) -> Value {
        json!({
            "display": self.display.map(|u| u.label()),
            "export": self.export.map(|u| u.label()),
        })
    }
}

fn bad(msg: &str) -> PdmError {
    PdmError::BadRequest(msg.to_string())
}

/// One unit field of a units patch: the value must be a "mm"/"in" string.
fn parse_unit_field(key: &str, v: &Value) -> Result<LengthUnit, PdmError> {
    let s = v
        .as_str()
        .ok_or_else(|| bad(&format!("{key} must be 'mm' or 'in'")))?;
    LengthUnit::parse(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_the_old_behaviour() {
        let d = UnitSettings::default();
        assert_eq!(d.display, LengthUnit::Mm);
        assert_eq!(d.export, LengthUnit::Mm);
        // The nest panel's built-in default is inches.
        assert_eq!(d.nest, LengthUnit::Inch);
        assert_eq!(d.precision, Precision { mm: 2, inch: 3 });
    }

    #[test]
    fn units_parse_the_names_the_forms_offer() {
        assert_eq!(LengthUnit::parse("mm").ok(), Some(LengthUnit::Mm));
        assert_eq!(LengthUnit::parse("in").ok(), Some(LengthUnit::Inch));
        assert_eq!(LengthUnit::parse("Inches").ok(), Some(LengthUnit::Inch));
        assert_eq!(LengthUnit::parse("metric").ok(), Some(LengthUnit::Mm));
        assert!(LengthUnit::parse("cm").is_err());
        assert_eq!(LengthUnit::Mm.mm_per(), 1.0);
        assert_eq!(LengthUnit::Inch.mm_per(), 25.4);
        assert_eq!(LengthUnit::Mm.insunits(), 4);
        assert_eq!(LengthUnit::Inch.insunits(), 1);
    }

    #[test]
    fn stored_values_read_leniently() {
        // Nothing stored: the defaults.
        assert_eq!(UnitSettings::from_stored(None), UnitSettings::default());
        // A stale unit reads as millimetres; the other fields survive.
        let v = json!({ "display": "furlong", "export": "in", "nest": "mm" });
        let s = UnitSettings::from_stored(Some(&v));
        assert_eq!(s.display, LengthUnit::Mm);
        assert_eq!(s.export, LengthUnit::Inch);
        assert_eq!(s.nest, LengthUnit::Mm);
    }

    #[test]
    fn patches_change_only_what_they_carry() {
        let mut s = UnitSettings::default();
        assert!(s.apply_patch(&json!({ "display": "in" })).is_ok());
        assert_eq!(s.display, LengthUnit::Inch);
        assert_eq!(s.export, LengthUnit::Mm);
        assert!(s
            .apply_patch(&json!({ "precision": { "mm": 1, "in": 4 } }))
            .is_ok());
        assert_eq!(s.precision.mm, 1);
        assert_eq!(s.precision.inch, 4);
        // An unknown field or a bad value is refused, and nothing changes.
        assert!(s.apply_patch(&json!({ "colour": "red" })).is_err());
        assert!(s.apply_patch(&json!({ "display": "ft" })).is_err());
        assert!(s.apply_patch(&json!({ "precision": { "mm": 9 } })).is_err());
        assert_eq!(s.display, LengthUnit::Inch);
    }

    #[test]
    fn user_overrides_win_where_set() {
        let org = UnitSettings {
            display: LengthUnit::Mm,
            export: LengthUnit::Mm,
            nest: LengthUnit::Inch,
            precision: Precision::default(),
        };
        let user = UserUnitPrefs {
            display: Some(LengthUnit::Inch),
            export: None,
        };
        let eff = org.with_user_overrides(&user);
        assert_eq!(eff.display, LengthUnit::Inch);
        assert_eq!(eff.export, LengthUnit::Mm);
        assert_eq!(eff.nest, LengthUnit::Inch);
    }

    #[test]
    fn user_prefs_accept_nulls_and_refuse_junk() {
        let p = UserUnitPrefs::parse(&json!({ "display": "in", "export": null })).ok();
        assert_eq!(
            p,
            Some(UserUnitPrefs {
                display: Some(LengthUnit::Inch),
                export: None,
            })
        );
        assert!(UserUnitPrefs::parse(&json!({ "display": 3 })).is_err());
        assert!(UserUnitPrefs::parse(&json!({ "nest": "in" })).is_err());
    }

    #[test]
    fn json_round_trips() {
        let s = UnitSettings {
            display: LengthUnit::Inch,
            export: LengthUnit::Inch,
            nest: LengthUnit::Mm,
            precision: Precision { mm: 1, inch: 4 },
        };
        let back = UnitSettings::from_stored(Some(&s.to_json()));
        assert_eq!(back, s);
    }
}