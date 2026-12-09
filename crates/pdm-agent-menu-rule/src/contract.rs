//! The contract between the agent, which writes the menu keys, and the menu DLL, which reads them.

use crate::{Item, normalize_exts};

/// The class id of the menu handler in pdm_menu.dll: {97352123-8987-424D-8E7C-BD7BCFE1393E}.
pub const CLSID: u128 = 0x97352123_8987_424d_8e7c_bd7bcfe1393e;
/// The contract version that this build writes and reads. A DLL that finds another value shows every item.
pub const VERSION: u32 = 1;
/// The menu key under HKEY_CURRENT_USER.
pub const MENU_KEY_PATH: &str = r"Software\Classes\*\shell\PdmAgent";
/// Values on the menu key that the agent writes for the DLL.
pub const VALUE_CONTRACT: &str = "PdmMenuContract"; // REG_DWORD
pub const VALUE_ROOT: &str = "PdmLocalRoot"; // REG_SZ, the local root
pub const VALUE_DESIGN_TYPES: &str = "PdmDesignTypes"; // REG_SZ, for example "sc;solidcraft"
pub const VALUE_JOB_TYPES: &str = "PdmJobTypes"; // REG_SZ, for example "camproj"
pub const VALUE_LOG: &str = "PdmMenuLog"; // REG_SZ, a full file path; missing or empty: no log
/// Values on each item key (`<menu>\shell\<item key>`), written today by shell_menu.rs.
pub const VALUE_LABEL: &str = "MUIVerb";
pub const VALUE_FLAGS: &str = "CommandFlags";

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` in upper case, as the registry holds a class id.
pub fn guid_text(value: u128) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
        (value >> 96) as u32,
        (value >> 80) as u16,
        (value >> 64) as u16,
        (value >> 48) as u16,
        (value & 0xFFFF_FFFF_FFFF) as u64
    )
}

/// A GUID of its own for each item, for `GetCanonicalName`: CLSID XOR (index in Item::ALL + 1).
pub fn canonical_name(item: Item) -> u128 {
    let index = Item::ALL.iter().position(|i| *i == item).unwrap_or(0);
    CLSID ^ (index as u128 + 1)
}

/// The types for the registry: `normalize_exts`, joined with ";". Empty list: "".
pub fn join_types(exts: &[String]) -> String {
    normalize_exts(exts).join(";")
}

/// The types from the registry: split on ";", trim each part, then `normalize_exts`.
pub fn split_types(value: &str) -> Vec<String> {
    let parts: Vec<String> = value.split(';').map(|p| p.trim().to_string()).collect();
    normalize_exts(&parts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn guid_text_formats_the_braced_upper_case_form() {
        assert_eq!(
            guid_text(0x76557095_12dd_4ded_b645_52444ae44743),
            "{76557095-12DD-4DED-B645-52444AE44743}"
        );
        assert_eq!(guid_text(CLSID), "{97352123-8987-424D-8E7C-BD7BCFE1393E}");
    }

    #[test]
    fn canonical_names_are_distinct_and_not_the_class_id() {
        let names: Vec<u128> = Item::ALL.iter().map(|i| canonical_name(*i)).collect();
        for (i, a) in names.iter().enumerate() {
            assert_ne!(*a, CLSID);
            for b in names.iter().skip(i + 1) {
                assert_ne!(a, b);
            }
        }
        assert_eq!(names.len(), 9);
    }

    #[test]
    fn types_round_trip_through_the_registry_text() {
        let joined = join_types(&[".SC".to_string(), "Solidcraft".to_string(), String::new()]);
        assert_eq!(joined, "sc;solidcraft");
        assert_eq!(split_types(&joined), vec!["sc".to_string(), "solidcraft".to_string()]);
        assert!(split_types("").is_empty());
        assert_eq!(split_types(" sc ; ;CAMPROJ"), vec!["sc".to_string(), "camproj".to_string()]);
        assert_eq!(join_types(&[]), "");
    }
}
