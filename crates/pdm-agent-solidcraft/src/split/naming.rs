//! The name of each part: the longest common word prefix of its bodies' names.

use std::collections::HashSet;

/// A name that the PDM takes as a file name stem: each of `< > : " / \ | ? *` and each control
/// character becomes `_`, spaces and dots at the end go, a name longer than 200 bytes is cut at a
/// character boundary, an empty name becomes "Part", and a Windows device name (CON, PRN, AUX,
/// NUL, COM1 to COM9, LPT1 to LPT9, in any case) gets "Part " in front.
pub fn safe_name(name: &str) -> String {
    const MAX_BYTES: usize = 200;
    let mapped: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut cut = mapped.as_str();
    if cut.len() > MAX_BYTES {
        let mut end = MAX_BYTES;
        while !cut.is_char_boundary(end) {
            end -= 1;
        }
        cut = &cut[..end];
    }
    let trimmed = cut.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return "Part".to_string();
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed).to_ascii_uppercase();
    if is_device_name(&stem) {
        return format!("Part {trimmed}");
    }
    trimmed.to_string()
}

fn is_device_name(stem: &str) -> bool {
    match stem {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let number = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
            match number {
                Some(digits) => matches!(digits, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"),
                None => false,
            }
        }
    }
}

/// The longest common prefix, in whole words (split on whitespace), of `names`, joined with one
/// space. One name gives that name with its words joined by one space. No names give "".
pub fn common_word_prefix(names: &[&str]) -> String {
    let mut words = names.iter().map(|name| name.split_whitespace().collect::<Vec<&str>>());
    let Some(first) = words.next() else {
        return String::new();
    };
    let mut common = first;
    for other in words {
        let shared = common
            .iter()
            .zip(other.iter())
            .take_while(|(a, b)| a == b)
            .count();
        common.truncate(shared);
    }
    common.join(" ")
}

/// One name for each group of body names, in the same order.
///
/// 1. A group's name is the [`common_word_prefix`] of its body names, through [`safe_name`].
/// 2. If that prefix is empty, the group takes its first body name (through [`safe_name`]).
/// 3. and 4. See [`resolve_names`].
pub fn group_names(groups: &[Vec<String>]) -> Vec<String> {
    let candidates: Vec<String> = groups
        .iter()
        .map(|group| {
            let refs: Vec<&str> = group.iter().map(String::as_str).collect();
            let prefix = common_word_prefix(&refs);
            if prefix.is_empty() {
                safe_name(group.first().map(String::as_str).unwrap_or(""))
            } else {
                safe_name(&prefix)
            }
        })
        .collect();
    let first_bodies: Vec<String> = groups
        .iter()
        .map(|group| group.first().cloned().unwrap_or_default())
        .collect();
    resolve_names(&candidates, &first_bodies)
}

/// The final name of each part, from its candidate name and its first body name, in the same
/// order.
///
/// 1. If two or more parts have the same candidate (without case), each of them takes its first
///    body name (through [`safe_name`]) in its place.
/// 2. If two names are still the same (without case), the later ones get " (2)", " (3)" and so
///    on, in part order.
pub fn resolve_names(candidates: &[String], first_bodies: &[String]) -> Vec<String> {
    let first_names: Vec<String> = first_bodies.iter().map(|name| safe_name(name)).collect();
    let mut names: Vec<String> = candidates.to_vec();

    // Step 1: names that are shared (without case) take their first body name.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for name in &names {
        *counts.entry(name.to_lowercase()).or_insert(0) += 1;
    }
    for (name, first) in names.iter_mut().zip(first_names.iter()) {
        if counts.get(&name.to_lowercase()).copied().unwrap_or(0) > 1 {
            *name = first.clone();
        }
    }

    // Step 2: any name still used (without case) gets " (2)", " (3)" and so on.
    let mut used: HashSet<String> = HashSet::new();
    for name in names.iter_mut() {
        if used.contains(&name.to_lowercase()) {
            let base = name.clone();
            let mut n = 2;
            loop {
                let candidate = format!("{base} ({n})");
                if !used.contains(&candidate.to_lowercase()) {
                    *name = candidate;
                    break;
                }
                n += 1;
            }
        }
        used.insert(name.to_lowercase());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_common_prefix_of_words_is_the_name() {
        assert_eq!(common_word_prefix(&["Side L", "Side R"]), "Side");
        assert_eq!(
            common_word_prefix(&["Cubby Div 1", "Cubby Div 2", "Cubby Div 3", "Cubby Div 4", "Cubby Div 5"]),
            "Cubby Div"
        );
        assert_eq!(common_word_prefix(&["TB Front", "TB Front (1)"]), "TB Front");
        assert_eq!(common_word_prefix(&["Modesty"]), "Modesty");
        assert_eq!(common_word_prefix(&["Left", "Right"]), "");
        assert_eq!(common_word_prefix(&[]), "");
    }

    #[test]
    fn a_single_name_keeps_its_words_joined_by_one_space() {
        assert_eq!(common_word_prefix(&["Top   Panel"]), "Top Panel");
    }

    #[test]
    fn group_names_take_the_common_prefix() {
        assert_eq!(
            group_names(&[group(&["Side L", "Side R"])]),
            vec!["Side".to_string()]
        );
        assert_eq!(group_names(&[group(&["Modesty"])]), vec!["Modesty".to_string()]);
    }

    #[test]
    fn an_empty_prefix_takes_the_first_name() {
        assert_eq!(group_names(&[group(&["Left", "Right"])]), vec!["Left".to_string()]);
    }

    #[test]
    fn two_groups_with_different_prefixes_keep_them() {
        assert_eq!(
            group_names(&[group(&["Cubby Top", "Cubby Bottom"]), group(&["Cubby Div 1", "Cubby Div 2"])]),
            vec!["Cubby".to_string(), "Cubby Div".to_string()]
        );
    }

    #[test]
    fn duplicate_prefixes_fall_back_to_the_first_names() {
        assert_eq!(
            group_names(&[group(&["Panel A", "Panel B"]), group(&["Panel C", "Panel D"])]),
            vec!["Panel A".to_string(), "Panel C".to_string()]
        );
    }

    #[test]
    fn names_equal_without_case_get_a_number() {
        assert_eq!(
            group_names(&[group(&["Shelf"]), group(&["shelf"])]),
            vec!["Shelf".to_string(), "shelf (2)".to_string()]
        );
    }

    #[test]
    fn safe_name_replaces_reserved_characters() {
        assert_eq!(safe_name("A/B: C?"), "A_B_ C_");
    }

    #[test]
    fn safe_name_drops_trailing_spaces_and_dots() {
        assert_eq!(safe_name("Top. "), "Top");
    }

    #[test]
    fn safe_name_gives_part_for_an_empty_name() {
        assert_eq!(safe_name(""), "Part");
    }

    #[test]
    fn safe_name_guards_device_names() {
        assert_eq!(safe_name("con"), "Part con");
        assert_eq!(safe_name("COM3.dxf"), "Part COM3.dxf");
        assert_eq!(safe_name("COM10"), "COM10");
    }

    #[test]
    fn safe_name_cuts_long_names_at_a_character_boundary() {
        let long = "é".repeat(150);
        let out = safe_name(&long);
        assert!(out.len() <= 200);
        assert!(out.chars().all(|c| c == 'é'));
    }
}
