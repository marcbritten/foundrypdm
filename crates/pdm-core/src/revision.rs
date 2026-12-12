//! Revision labels. A production release takes labels in the A to Z, AA, AB order. A preliminary
//! release takes labels P1, P2 and so on. Production labels follow production labels only, so a
//! preliminary release does not use up a letter.
//!
//! The server picks every automatic label here, so the portal, a direct release and an approved
//! release agree. The next label follows the latest released label, skipping labels in use.
use std::collections::HashSet;

/// The kind of a release. A production release is the release that existed before preliminary
/// releases. A preliminary release sends a version out for approval first. Its labels are P1, P2 and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseKind {
    Production,
    Preliminary,
}

impl ReleaseKind {
    /// "production" or "preliminary", as stored in `file_revisions.kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            ReleaseKind::Production => "production",
            ReleaseKind::Preliminary => "preliminary",
        }
    }

    /// The kind for a stored or sent text: exactly "production" or "preliminary". None for anything else.
    pub fn parse(s: &str) -> Option<ReleaseKind> {
        match s {
            "production" => Some(ReleaseKind::Production),
            "preliminary" => Some(ReleaseKind::Preliminary),
            _ => None,
        }
    }
}

/// The number of a preliminary label: "P1" gives 1, "P10" gives 10. None for any other label. A
/// label has P, then 1 to 9 digits, and the first digit is not zero.
pub fn preliminary_number(label: &str) -> Option<u64> {
    let digits = label.strip_prefix('P')?;
    if digits.is_empty() || digits.len() > 9 || digits.starts_with('0') {
        return None;
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// True for a label that has the form of a preliminary label: P and one or more digits. It
/// includes "P0" and "P01", which `preliminary_number` refuses.
pub fn looks_preliminary(label: &str) -> bool {
    label
        .strip_prefix('P')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Check a label that a user typed for a release of this kind. Ok for an empty label, which the
/// server replaces. Err with the reason otherwise.
pub fn check_typed_label(kind: ReleaseKind, label: &str) -> Result<(), String> {
    match kind {
        ReleaseKind::Production if looks_preliminary(label) => Err(format!(
            "revision label '{label}' has the form of a preliminary label (P and a number). \
             Choose another label, or make a preliminary release."
        )),
        ReleaseKind::Preliminary if preliminary_number(label).is_none() => Err(
            "a preliminary release takes a label of the form P and a number, such as P1. \
             Leave the label empty to get the next one."
                .to_string(),
        ),
        _ => Ok(()),
    }
}

/// The next automatic label for a release of `kind`. `releases` holds the item's labels with
/// their kinds, in release order, the latest last. `reserved` holds labels that pending approval
/// requests ask for, of any kind.
pub fn next_label(
    kind: ReleaseKind,
    releases: &[(String, ReleaseKind)],
    reserved: &[String],
) -> String {
    match kind {
        ReleaseKind::Production => {
            // Production labels follow production labels only. Preliminary labels are skipped.
            let production: Vec<String> = releases
                .iter()
                .filter(|(_, k)| *k == ReleaseKind::Production)
                .map(|(label, _)| label.clone())
                .collect();
            let others: Vec<String> = reserved
                .iter()
                .cloned()
                .chain(
                    releases
                        .iter()
                        .filter(|(_, k)| *k == ReleaseKind::Preliminary)
                        .map(|(label, _)| label.clone()),
                )
                .collect();
            next_revision_label(&production, &others)
        }
        ReleaseKind::Preliminary => {
            let used: HashSet<&str> = releases
                .iter()
                .map(|(label, _)| label.as_str())
                .chain(reserved.iter().map(String::as_str))
                .collect();
            let highest = releases
                .iter()
                .filter(|(_, k)| *k == ReleaseKind::Preliminary)
                .filter_map(|(label, _)| preliminary_number(label))
                .max()
                .unwrap_or(0);
            let mut n = highest + 1;
            while used.contains(format!("P{n}").as_str()) {
                n += 1;
            }
            format!("P{n}")
        }
    }
}

/// The label at a place in the order: 0 is "A", 25 is "Z", 26 is "AA", 51 is "AZ", 52 is "BA".
pub fn alpha_label(index: usize) -> String {
    let mut n = index + 1;
    let mut s = String::new();
    while n > 0 {
        n -= 1;
        s.insert(0, char::from(b'A' + (n % 26) as u8));
        n /= 26;
    }
    s
}

/// The place of a label in the order, or `None` when the label is not in it (such as "1" or
/// "a"). Labels longer than six letters are treated as not in the order.
pub fn alpha_index(label: &str) -> Option<usize> {
    if label.is_empty() || label.len() > 6 || !label.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let n = label
        .bytes()
        .fold(0usize, |n, b| n * 26 + usize::from(b - b'A' + 1));
    Some(n - 1)
}

/// The next automatic label. `released` holds the item's labels in release order, the latest
/// last. `reserved` holds labels that pending approval requests ask for. The next label is the
/// one after the latest, when the latest is in the order. When it is not (a label typed by hand,
/// such as "1"), the count of labels decides. A released or reserved label is skipped.
pub fn next_revision_label(released: &[String], reserved: &[String]) -> String {
    let used: HashSet<&str> = released
        .iter()
        .chain(reserved)
        .map(String::as_str)
        .collect();
    let mut index = match released.last().and_then(|l| alpha_index(l)) {
        Some(i) => i + 1,
        None => released.len(),
    };
    loop {
        let label = alpha_label(index);
        if !used.contains(label.as_str()) {
            return label;
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn labels_run_a_to_z_then_aa() {
        let cases = [
            (0, "A"),
            (1, "B"),
            (25, "Z"),
            (26, "AA"),
            (51, "AZ"),
            (52, "BA"),
            (701, "ZZ"),
            (702, "AAA"),
        ];
        for (i, label) in cases {
            assert_eq!(alpha_label(i), label);
            assert_eq!(alpha_index(label), Some(i));
        }
        for label in ["", "a", "1", "A1", "ABCDEFG", "É"] {
            assert_eq!(alpha_index(label), None, "{label:?}");
        }
    }

    #[test]
    fn the_next_label_follows_the_latest_release() {
        assert_eq!(next_revision_label(&[], &[]), "A");
        assert_eq!(
            next_revision_label(&labels(&["A"]), &labels(&["B"])),
            "C",
            "a label that a pending request asks for is skipped"
        );
        assert_eq!(next_revision_label(&labels(&["A", "B"]), &[]), "C");
        assert_eq!(
            next_revision_label(&labels(&["Y", "Z"]), &[]),
            "AA",
            "AA follows Z"
        );
        assert_eq!(next_revision_label(&labels(&["Z", "AA"]), &[]), "AB");
        assert_eq!(
            next_revision_label(&labels(&["A", "Q"]), &[]),
            "R",
            "after a typed label"
        );
        assert_eq!(
            next_revision_label(&labels(&["C", "A"]), &[]),
            "B",
            "the latest release, not the highest"
        );
        assert_eq!(
            next_revision_label(&labels(&["B", "A"]), &[]),
            "C",
            "a label in use is skipped"
        );
        assert_eq!(
            next_revision_label(&labels(&["A", "1"]), &[]),
            "C",
            "a label outside the order: count, then skip"
        );
    }

    fn rel(l: &[(&str, ReleaseKind)]) -> Vec<(String, ReleaseKind)> {
        l.iter().map(|(s, k)| (s.to_string(), *k)).collect()
    }

    #[test]
    fn release_kind_round_trips_its_text() {
        for kind in [ReleaseKind::Production, ReleaseKind::Preliminary] {
            assert_eq!(ReleaseKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ReleaseKind::parse("Production"), None);
        assert_eq!(ReleaseKind::parse(""), None);
    }

    #[test]
    fn preliminary_labels_have_a_number_and_no_leading_zero() {
        for (label, n) in [("P1", 1), ("P10", 10), ("P999999999", 999_999_999)] {
            assert_eq!(preliminary_number(label), Some(n), "{label}");
            assert!(looks_preliminary(label), "{label}");
        }
        for label in [
            "P", "P0", "P01", "p1", "P1A", "AP1", "P1234567890", "A", "",
        ] {
            assert_eq!(preliminary_number(label), None, "{label:?}");
        }
        for label in ["P0", "P01", "P007", "P1"] {
            assert!(looks_preliminary(label), "{label:?}");
        }
        for label in ["P", "A", "PA", "1", "p1", "AP1"] {
            assert!(!looks_preliminary(label), "{label:?}");
        }
    }

    #[test]
    fn typed_labels_must_match_their_kind() {
        for label in ["P1", "P01", "P0"] {
            assert!(
                check_typed_label(ReleaseKind::Production, label).is_err(),
                "{label}"
            );
        }
        for label in ["A", "PA", "1"] {
            assert!(
                check_typed_label(ReleaseKind::Production, label).is_ok(),
                "{label}"
            );
        }
        for label in ["P1", "P12"] {
            assert!(
                check_typed_label(ReleaseKind::Preliminary, label).is_ok(),
                "{label}"
            );
        }
        for label in ["A", "P0", "P01", "p1"] {
            assert!(
                check_typed_label(ReleaseKind::Preliminary, label).is_err(),
                "{label}"
            );
        }
        let refused = check_typed_label(ReleaseKind::Production, "P1").err();
        assert!(refused.is_some_and(|m| m.contains("has the form of a preliminary label")));
    }

    #[test]
    fn preliminary_and_production_labels_follow_their_own_kind() {
        let p = ReleaseKind::Preliminary;
        let pr = ReleaseKind::Production;
        assert_eq!(next_label(p, &rel(&[]), &[]), "P1");
        assert_eq!(next_label(p, &rel(&[("P1", p)]), &[]), "P2");
        assert_eq!(
            next_label(pr, &rel(&[("P1", p), ("P2", p)]), &[]),
            "A",
            "production follows production only"
        );
        assert_eq!(
            next_label(p, &rel(&[("P1", p), ("P2", p), ("A", pr)]), &[]),
            "P3"
        );
        assert_eq!(
            next_label(
                pr,
                &rel(&[("P1", p), ("P2", p), ("A", pr), ("P3", p)]),
                &[]
            ),
            "B"
        );
    }

    #[test]
    fn next_label_skips_reserved_and_used_labels() {
        let p = ReleaseKind::Preliminary;
        let pr = ReleaseKind::Production;
        assert_eq!(
            next_label(p, &rel(&[("P1", p)]), &labels(&["P2"])),
            "P3",
            "a label that a pending request asks for is skipped"
        );
        assert_eq!(
            next_label(p, &rel(&[("P1", p), ("P2", pr)]), &[]),
            "P3",
            "a production row with a P label is skipped"
        );
        assert_eq!(next_label(pr, &rel(&[("P1", p)]), &labels(&["A"])), "B");
        assert_eq!(
            next_label(p, &rel(&[("P1", p), ("P5", p)]), &[]),
            "P6",
            "a typed preliminary label moves the count on"
        );
    }
}
