//! Revision labels in the A to Z, AA, AB order.
//!
//! The server picks every automatic label here, so the portal, a direct release and an approved
//! release agree. The next label follows the latest released label, skipping labels in use.
use std::collections::HashSet;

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
}
