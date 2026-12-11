//! The rule for the PDM submenu in Explorer.
//!
//! The rule decides which items of the menu show for the selected files. It reads the agent's
//! state file and the file types of the connectors. It does not run any action. The agent still
//! checks each action when the user clicks it, so a menu that shows too much or too little is
//! never a danger on its own.
//!
//! Explorer gives at most [`PATHS_SEEN_LIMIT`] paths when the menu opens. With that many or more
//! files, the rule looks only at the types. Explorer asks again on the click with all the paths.
//!
//! When the state is missing, unreadable or newer, every item that fits the file types shows.
//!
//! The crate has no Windows code, so its tests run on Windows and Linux. The menu DLL and the
//! agent both use it.

pub mod cache;
pub mod contract;

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::store::{STATE_FORMAT, State};
use std::path::{Path, PathBuf};

/// The items of the PDM submenu, in menu order: the item key, the label, and the action that
/// the helper runs. `shell_menu.rs` in the agent writes these keys.
pub const ITEMS: [(&str, &str, &str); 9] = [
    ("01-add", "Add to PDM", "add"),
    ("02-checkout", "Check out", "checkout"),
    ("03-checkin", "Check in", "checkin"),
    ("04-checkin-keep", "Check in and keep checked out", "checkin-keep"),
    ("05-undo", "Undo check-out", "undo-checkout"),
    ("06-get", "Get latest", "get"),
    ("07-cam-push", "Send to CAM", "cam-push"),
    ("08-cam-refresh", "Refresh CAM job", "cam-refresh"),
    ("09-cam-post", "Post program", "cam-post"),
];

/// Explorer gives `GetState` at most this many paths when the menu opens (spike check 3,
/// 2026-12-07). With this many or more, the selection can hold more files than the rule sees.
pub const PATHS_SEEN_LIMIT: usize = 16;

/// A larger state file is not read: every item shows.
pub const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// One menu item. The order is the order of [`ITEMS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Add,
    CheckOut,
    CheckIn,
    CheckInKeep,
    UndoCheckout,
    GetLatest,
    CamPush,
    CamRefresh,
    CamPost,
}

impl Item {
    /// All items, in the order of ITEMS.
    pub const ALL: [Item; 9] = [
        Item::Add,
        Item::CheckOut,
        Item::CheckIn,
        Item::CheckInKeep,
        Item::UndoCheckout,
        Item::GetLatest,
        Item::CamPush,
        Item::CamRefresh,
        Item::CamPost,
    ];

    /// The item of a key in ITEMS ("01-add" gives Add). Any other text: None.
    pub fn from_key(key: &str) -> Option<Item> {
        ITEMS.iter().position(|(k, _, _)| *k == key).and_then(|i| Item::ALL.get(i).copied())
    }

    /// Its key in ITEMS.
    pub fn key(self) -> &'static str {
        ITEMS[self as usize].0
    }

    /// Its label in ITEMS.
    pub fn label(self) -> &'static str {
        ITEMS[self as usize].1
    }
}

/// Extensions in one form: lower case, no leading dot, no empty entry, no repeat, in first-seen
/// order. `[".SC", "sc", "", "."]` gives `["sc"]`.
pub fn normalize_exts(exts: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in exts {
        let lower = raw.to_lowercase();
        let ext = lower.strip_prefix('.').unwrap_or(lower.as_str());
        if ext.is_empty() || out.iter().any(|s| s == ext) {
            continue;
        }
        out.push(ext.to_string());
    }
    out
}

/// The file fits the types: its extension, in lower case, is in `normalize_exts(exts)`. An empty
/// list (after normalize) fits every file. A file with no extension fits only an empty list.
pub fn fits_types(file: &Path, exts: &[String]) -> bool {
    let wanted = normalize_exts(exts);
    if wanted.is_empty() {
        return true;
    }
    match file.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let ext = ext.to_lowercase();
            wanted.contains(&ext)
        }
        None => false,
    }
}

/// The state as the menu knows it.
#[derive(Debug)]
pub enum StateRead {
    Known(State),
    /// Missing, unreadable, too large or newer: every item that fits the types shows.
    Unknown(String),
}

/// Read state.json bytes. More than MAX_STATE_BYTES: Unknown. Not JSON of `State`: Unknown.
/// `format` greater than `STATE_FORMAT`: Unknown. Else Known.
pub fn parse_state(bytes: &[u8]) -> StateRead {
    parse_state_limited(bytes, MAX_STATE_BYTES)
}

fn parse_state_limited(bytes: &[u8], limit: u64) -> StateRead {
    if bytes.len() as u64 > limit {
        return StateRead::Unknown(format!("the state is larger than {limit} bytes"));
    }
    let state: State = match serde_json::from_slice(bytes) {
        Ok(s) => s,
        Err(e) => return StateRead::Unknown(format!("the state doesn't read: {e}")),
    };
    if state.format > STATE_FORMAT {
        return StateRead::Unknown(format!("the state is format {}, newer than {STATE_FORMAT}", state.format));
    }
    StateRead::Known(state)
}

/// Read the state file. Missing or unreadable: Unknown. Larger than MAX_STATE_BYTES (by its
/// metadata, before the read): Unknown. Else parse_state.
pub fn read_state(path: &Path) -> StateRead {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return StateRead::Unknown(format!("{}: {e}", path.display())),
    };
    if meta.len() > MAX_STATE_BYTES {
        return StateRead::Unknown(format!("{} is larger than {MAX_STATE_BYTES} bytes", path.display()));
    }
    match std::fs::read(path) {
        Ok(bytes) => parse_state(&bytes),
        Err(e) => StateRead::Unknown(format!("{}: {e}", path.display())),
    }
}

/// What the rule needs besides the state: the local root and the file types of the connectors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuFacts {
    pub root: PathBuf,
    /// The types of the SolidCraft connectors (Send to CAM, Refresh CAM job).
    pub design_exts: Vec<String>,
    /// The types of the CamCraft connectors (Post program).
    pub job_exts: Vec<String>,
}

/// Whether `item` shows for the selected `files`.
pub fn shows(item: Item, files: &[PathBuf], state: &StateRead, facts: &MenuFacts) -> bool {
    // 1. The types. Every file must fit the connector's types.
    let types_fit = match item {
        Item::CamPush | Item::CamRefresh => files.iter().all(|f| fits_types(f, &facts.design_exts)),
        Item::CamPost => files.iter().all(|f| fits_types(f, &facts.job_exts)),
        _ => true,
    };
    if !types_fit {
        return false;
    }
    // 2. Explorer shows fewer paths than it may hold. The click checks all of them again.
    if files.is_empty() || files.len() >= PATHS_SEEN_LIMIT {
        return true;
    }
    // 3. No usable state: show what fits the types.
    let known = match state {
        StateRead::Known(s) => s,
        StateRead::Unknown(_) => return true,
    };
    // 4. A file outside the local root, or a state that does not hold it: show the item.
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let Some(path) = ProjectPath::from_local(&facts.root, file) else {
            return true;
        };
        entries.push(known.get(&path));
    }
    // 5. The item, for every file.
    match item {
        Item::Add => entries.iter().all(|e| e.is_none()),
        Item::CheckOut => entries.iter().all(|e| e.is_some_and(|f| !f.checked_out)),
        Item::CheckIn | Item::CheckInKeep | Item::UndoCheckout => entries.iter().all(|e| e.is_some_and(|f| f.checked_out)),
        Item::GetLatest | Item::CamPush | Item::CamRefresh => entries.iter().all(|e| e.is_some()),
        Item::CamPost => true,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pdm_agent_core::store::LocalFile;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn local(path: &str, checked_out: bool) -> LocalFile {
        LocalFile {
            path: ProjectPath::new(path).unwrap(),
            item: format!("it-{path}"),
            version: "v-1".into(),
            number: 1,
            sha256: "0".repeat(64),
            checked_out,
            design: Default::default(),
            properties: Default::default(),
        }
    }

    /// A state file under `root` with these entries, read back the way the menu reads it.
    fn saved(root: &Path, entries: &[(&str, bool)]) -> StateRead {
        let mut state = State { format: STATE_FORMAT, files: Default::default(), account: None };
        for (path, out) in entries {
            state.put(local(path, *out));
        }
        state.save(root).unwrap();
        read_state(&State::file_path(root))
    }

    fn facts(root: &Path) -> MenuFacts {
        MenuFacts { root: root.to_path_buf(), design_exts: strings(&["sc"]), job_exts: strings(&["camproj"]) }
    }

    /// The nine answers, in the order of Item::ALL.
    fn all_items(files: &[PathBuf], state: &StateRead, facts: &MenuFacts) -> [bool; 9] {
        let mut out = [false; 9];
        for (i, item) in Item::ALL.iter().enumerate() {
            out[i] = shows(*item, files, state, facts);
        }
        out
    }

    /// The standard state: a checked-in design, a checked-out design, a checked-in job and a
    /// checked-out job, and a checked-in DXF.
    fn standard(root: &Path) -> StateRead {
        saved(
            root,
            &[("Folder/Bracket.sc", false), ("Folder/Held.sc", true), ("Folder/Part.camproj", false), ("Folder/Held.camproj", true), ("Folder/Part.dxf", false)],
        )
    }

    #[test]
    fn the_table_gives_each_item_for_each_kind_of_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        // Order: Add, CheckOut, CheckIn, CheckInKeep, UndoCheckout, GetLatest, CamPush, CamRefresh, CamPost.
        let new_sc = [root.join("Folder").join("New.sc")];
        assert_eq!(all_items(&new_sc, &state, &f), [true, false, false, false, false, false, false, false, false]);
        let checked_in_sc = [root.join("Folder").join("Bracket.sc")];
        assert_eq!(all_items(&checked_in_sc, &state, &f), [false, true, false, false, false, true, true, true, false]);
        let checked_out_sc = [root.join("Folder").join("Held.sc")];
        assert_eq!(all_items(&checked_out_sc, &state, &f), [false, false, true, true, true, true, true, true, false]);
        let new_job = [root.join("Folder").join("New.camproj")];
        assert_eq!(all_items(&new_job, &state, &f), [true, false, false, false, false, false, false, false, true]);
        let checked_in_job = [root.join("Folder").join("Part.camproj")];
        assert_eq!(all_items(&checked_in_job, &state, &f), [false, true, false, false, false, true, false, false, true]);
        let checked_out_job = [root.join("Folder").join("Held.camproj")];
        assert_eq!(all_items(&checked_out_job, &state, &f), [false, false, true, true, true, true, false, false, true]);
    }

    #[test]
    fn a_mixed_selection_shows_neither_add_nor_check_out_nor_get_latest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let mixed = [root.join("Folder").join("New.sc"), root.join("Folder").join("Bracket.sc")];
        assert!(!shows(Item::Add, &mixed, &state, &f));
        assert!(!shows(Item::CheckOut, &mixed, &state, &f));
        assert!(!shows(Item::GetLatest, &mixed, &state, &f));
    }

    #[test]
    fn sixteen_or_more_paths_follow_the_types_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let new16: Vec<PathBuf> = (0..16).map(|i| root.join("Folder").join(format!("New{i}.sc"))).collect();
        let new17: Vec<PathBuf> = (0..17).map(|i| root.join("Folder").join(format!("New{i}.sc"))).collect();
        assert!(shows(Item::CheckIn, &new16, &state, &f));
        assert!(shows(Item::CheckIn, &new17, &state, &f));
        assert!(shows(Item::Add, &new17, &state, &f));
        let dxf16: Vec<PathBuf> = (0..16).map(|i| root.join("Folder").join(format!("Part{i}.dxf"))).collect();
        assert!(!shows(Item::CamPush, &dxf16, &state, &f));
    }

    #[test]
    fn the_types_apply_to_the_cam_items() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let sc = [root.join("Folder").join("Bracket.sc")];
        let dxf = [root.join("Folder").join("Part.dxf")];
        let job = [root.join("Folder").join("Part.camproj")];
        let plain = [root.join("Folder").join("Bracket.sc")];
        assert!(shows(Item::CamPush, &sc, &state, &f));
        assert!(!shows(Item::CamPush, &dxf, &state, &f));
        let no_design = MenuFacts { design_exts: vec![], ..f.clone() };
        assert!(shows(Item::CamPush, &dxf, &state, &no_design));
        assert!(shows(Item::CamPost, &job, &state, &f));
        assert!(!shows(Item::CamPost, &plain, &state, &f));
        let no_job = MenuFacts { job_exts: vec![], ..f.clone() };
        assert!(shows(Item::CamPost, &plain, &state, &no_job));
    }

    #[test]
    fn an_unknown_state_shows_every_item_that_fits_the_types() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let f = facts(root);
        let sc = [root.join("Folder").join("Bracket.sc")];
        let state_file = State::file_path(root);
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        let mut reads = vec![read_state(&root.join("missing").join("state.json"))];
        std::fs::write(&state_file, b"{not json").unwrap();
        reads.push(read_state(&state_file));
        let newer = format!(r#"{{"format": {}, "files": {{}}}}"#, STATE_FORMAT + 1);
        std::fs::write(&state_file, newer).unwrap();
        reads.push(read_state(&state_file));
        let mut state = State::default();
        state.put(local("Folder/Bracket.sc", false));
        let good = serde_json::to_vec(&state).unwrap();
        reads.push(parse_state_limited(&good, 10));
        for read in &reads {
            assert!(matches!(read, StateRead::Unknown(_)), "{read:?}");
            // Every item but Post program, which needs a job file.
            assert_eq!(all_items(&sc, read, &f), [true, true, true, true, true, true, true, true, false]);
        }
        assert!(matches!(parse_state(&good), StateRead::Known(_)));
    }

    #[test]
    fn a_file_outside_the_root_shows_every_item_that_fits_the_types() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = [outside_dir.path().join("Bracket.sc")];
        assert_eq!(all_items(&outside, &state, &f), [true, true, true, true, true, true, true, true, false]);
        let outside_job = [outside_dir.path().join("Part.camproj")];
        assert!(shows(Item::CamPost, &outside_job, &state, &f));
    }

    #[test]
    fn the_state_key_is_the_agent_core_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let file = [root.join("Folder").join("Bracket.sc")];
        assert!(shows(Item::CheckOut, &file, &state, &f));
        assert!(!shows(Item::Add, &file, &state, &f));
    }

    #[cfg(windows)]
    #[test]
    fn the_state_key_ignores_letter_case_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = standard(root);
        let f = facts(root);
        let upper = [root.join("FOLDER").join("BRACKET.SC")];
        assert!(shows(Item::CheckOut, &upper, &state, &f));
        assert!(!shows(Item::Add, &upper, &state, &f));
    }

    #[test]
    fn extensions_are_cleaned_and_matched_without_case() {
        assert_eq!(normalize_exts(&strings(&[".SC", "sc", "", "."])), strings(&["sc"]));
        assert!(fits_types(Path::new("a.Sc"), &strings(&["SC"])));
        assert!(!fits_types(Path::new("a.dxf"), &strings(&["SC"])));
        assert!(!fits_types(Path::new("noext"), &strings(&["SC"])));
        assert!(fits_types(Path::new("a.Sc"), &[]));
        assert!(fits_types(Path::new("a.dxf"), &[]));
        assert!(fits_types(Path::new("noext"), &[]));
    }

    #[test]
    fn item_keys_and_order_agree() {
        for (key, _, _) in ITEMS {
            let item = Item::from_key(key).unwrap();
            assert_eq!(item.key(), key);
        }
        assert_eq!(Item::from_key("nope"), None);
        let order: Vec<&str> = Item::ALL.iter().map(|i| i.key()).collect();
        let table: Vec<&str> = ITEMS.iter().map(|(k, _, _)| *k).collect();
        assert_eq!(order, table);
        assert_eq!(Item::CamPost.label(), "Post program");
    }
}
