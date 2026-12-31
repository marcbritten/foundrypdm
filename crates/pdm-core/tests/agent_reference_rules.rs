//! The agent checks unresolved names with its own copy of the server's rule, so an agent and a
//! server can take different names. This test keeps the two the same: the same limits, and the
//! same answer for each name.

use pdm_agent_core::server::{
    MAX_OCCURRENCES, MAX_REFERENCES, MAX_UNRESOLVED_NAME, unresolved_name_fault,
};
use pdm_core::{
    MAX_REFERENCE_OCCURRENCES, MAX_UNRESOLVED_REFERENCE_NAME, MAX_VERSION_REFERENCES,
    UnresolvedReference, validate_unresolved_references,
};

#[test]
fn the_agent_and_the_server_use_the_same_limits() {
    assert_eq!(MAX_UNRESOLVED_NAME, MAX_UNRESOLVED_REFERENCE_NAME);
    assert_eq!(MAX_REFERENCES, MAX_VERSION_REFERENCES);
    assert_eq!(
        i32::try_from(MAX_OCCURRENCES),
        Ok(MAX_REFERENCE_OCCURRENCES)
    );
}

#[test]
fn the_agent_takes_a_name_exactly_when_the_server_does() {
    let names: Vec<String> = vec![
        String::new(),
        "a".into(),
        "Lib/bolt.sc".into(),
        "é".repeat(1024),
        "é".repeat(1025),
        "a".repeat(1024),
        "a".repeat(1025),
        "a\nb".into(),
        "a\tb".into(),
        "a\u{7f}b".into(),
        "日本語/部品.sc".into(),
    ];
    for name in &names {
        let server_takes = validate_unresolved_references(&[UnresolvedReference {
            name: name.clone(),
            occurrences: 1,
            kind: "model".into(),
            bom_types: Default::default(),
        }])
        .is_ok();
        assert_eq!(
            unresolved_name_fault(name).is_none(),
            server_takes,
            "the rules differ for a name of {} characters",
            name.chars().count()
        );
    }
}
