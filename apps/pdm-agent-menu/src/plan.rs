//! The decisions of the menu handler, as plain functions. No Windows calls here, so the tests run
//! on Windows and Linux.

use pdm_agent_core::store::State;
use pdm_agent_menu_rule::cache::{Lookup, StateCache};
use pdm_agent_menu_rule::{Item, MenuFacts, PATHS_SEEN_LIMIT, StateRead, contract, shows};
use std::path::PathBuf;

/// The values that the agent wrote on the menu key. None: the value is missing or has another type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Contract {
    pub version: Option<u32>,
    pub root: Option<String>,
    pub design_types: Option<String>,
    pub job_types: Option<String>,
}

/// What GetState answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Show,
    Hide,
    Pending,
}

/// The answer of GetState for one item and the selected paths. The reason is one short word for the log.
pub fn answer(
    verb: Option<&str>,
    contract: &Contract,
    paths: &[Option<PathBuf>],
    cache: &StateCache,
    ok_to_be_slow: bool,
) -> (Answer, &'static str) {
    let item = match verb.and_then(Item::from_key) {
        Some(item) => item,
        None => return (Answer::Show, "not-an-item"),
    };
    if contract.version != Some(contract::VERSION) {
        return (Answer::Show, "contract");
    }
    let root = match contract.root.as_deref().map(str::trim) {
        Some(r) if !r.is_empty() => r,
        _ => return (Answer::Show, "no-root"),
    };
    let mut files: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for path in paths {
        match path {
            Some(p) => files.push(p.clone()),
            None => return (Answer::Show, "not-a-file"),
        }
    }
    let facts = MenuFacts {
        root: PathBuf::from(root),
        design_exts: pdm_agent_menu_rule::contract::split_types(contract.design_types.as_deref().unwrap_or("")),
        job_exts: pdm_agent_menu_rule::contract::split_types(contract.job_types.as_deref().unwrap_or("")),
    };
    if files.is_empty() || files.len() >= PATHS_SEEN_LIMIT {
        let unread = StateRead::Unknown("not read".into());
        let show = shows(item, &files, &unread, &facts);
        return (to_answer(show), "types");
    }
    match cache.get(&State::file_path(&facts.root), ok_to_be_slow) {
        Lookup::Pending => (Answer::Pending, "pending"),
        Lookup::Ready(state) => {
            let reason = match state.as_ref() {
                StateRead::Known(_) => "state",
                StateRead::Unknown(_) => "unknown-state",
            };
            (to_answer(shows(item, &files, &state, &facts)), reason)
        }
    }
}

fn to_answer(show: bool) -> Answer {
    if show { Answer::Show } else { Answer::Hide }
}

/// The command line for one file: the item's command template with its last `"%1"` (with the
/// quote marks) replaced by the path in quote marks. None: no `"%1"` in the template, or a quote
/// mark in the path.
pub fn command_line(template: &str, path: &str) -> Option<String> {
    if path.contains('"') {
        return None;
    }
    let token = "\"%1\"";
    let at = template.rfind(token)?;
    let before = template.get(..at)?;
    let after = template.get(at + token.len()..)?;
    Some(format!("{before}\"{path}\"{after}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pdm_agent_core::store::{LocalFile, STATE_FORMAT};
    use pdm_agent_core::paths::ProjectPath;
    use std::path::Path;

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

    /// A root with `Folder/Bracket.sc` checked in, and the state file written.
    fn root_with_state() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State { format: STATE_FORMAT, files: Default::default(), account: None };
        state.put(local("Folder/Bracket.sc", false));
        state.save(dir.path()).unwrap();
        dir
    }

    fn good(root: &Path) -> Contract {
        Contract {
            version: Some(1),
            root: Some(root.to_string_lossy().into_owned()),
            design_types: Some("sc".into()),
            job_types: Some("camproj".into()),
        }
    }

    fn some(paths: &[PathBuf]) -> Vec<Option<PathBuf>> {
        paths.iter().map(|p| Some(p.clone())).collect()
    }

    #[test]
    fn a_missing_or_unknown_verb_shows() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let f = [Some(dir.path().join("Folder").join("Bracket.sc"))];
        assert_eq!(answer(None, &good(dir.path()), &f, &cache, true), (Answer::Show, "not-an-item"));
        assert_eq!(answer(Some("nope"), &good(dir.path()), &f, &cache, true), (Answer::Show, "not-an-item"));
    }

    #[test]
    fn a_bad_contract_shows_every_item() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let file = dir.path().join("Folder").join("Bracket.sc");
        let f = [Some(file)];
        for version in [None, Some(0), Some(2)] {
            let c = Contract { version, ..good(dir.path()) };
            assert_eq!(answer(Some("01-add"), &c, &f, &cache, true), (Answer::Show, "contract"));
        }
        for root in [None, Some("  ".to_string())] {
            let c = Contract { root, ..good(dir.path()) };
            assert_eq!(answer(Some("01-add"), &c, &f, &cache, true), (Answer::Show, "no-root"));
        }
    }

    #[test]
    fn a_path_with_no_file_system_path_shows() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let paths = [Some(dir.path().join("Folder").join("Bracket.sc")), None];
        assert_eq!(answer(Some("01-add"), &good(dir.path()), &paths, &cache, true), (Answer::Show, "not-a-file"));
    }

    #[test]
    fn the_rule_hides_and_shows_by_state() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let bracket = dir.path().join("Folder").join("Bracket.sc");
        let new_file = dir.path().join("Folder").join("New.sc");
        let c = good(dir.path());
        assert_eq!(answer(Some("01-add"), &c, &some(std::slice::from_ref(&bracket)), &cache, true), (Answer::Hide, "state"));
        assert_eq!(answer(Some("02-checkout"), &c, &some(std::slice::from_ref(&bracket)), &cache, true), (Answer::Show, "state"));
        assert_eq!(answer(Some("01-add"), &c, &some(std::slice::from_ref(&new_file)), &cache, true), (Answer::Show, "state"));
    }

    #[test]
    fn a_cold_cache_is_pending_for_a_caller_that_may_not_be_slow() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let f = some(&[dir.path().join("Folder").join("Bracket.sc")]);
        let c = good(dir.path());
        assert_eq!(answer(Some("01-add"), &c, &f, &cache, false).0, Answer::Pending);
        assert_ne!(answer(Some("01-add"), &c, &f, &cache, true).0, Answer::Pending);
        assert_ne!(answer(Some("01-add"), &c, &f, &cache, false).0, Answer::Pending);
    }

    #[test]
    fn sixteen_or_more_paths_follow_the_types_only() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let c = good(dir.path());
        let dxf: Vec<PathBuf> = (0..16).map(|i| dir.path().join("Folder").join(format!("Part{i}.dxf"))).collect();
        assert_eq!(answer(Some("07-cam-push"), &c, &some(&dxf), &cache, false), (Answer::Hide, "types"));
        let sc: Vec<PathBuf> = (0..16).map(|i| dir.path().join("Folder").join(format!("New{i}.sc"))).collect();
        assert_eq!(answer(Some("03-checkin"), &c, &some(&sc), &cache, false), (Answer::Show, "types"));
    }

    #[test]
    fn the_post_item_follows_the_job_types() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let f = some(&[dir.path().join("Folder").join("Bracket.sc")]);
        assert_eq!(answer(Some("09-cam-post"), &good(dir.path()), &f, &cache, true).0, Answer::Hide);
    }

    #[test]
    fn a_missing_state_file_shows_with_unknown_state() {
        let dir = tempfile::tempdir().unwrap();
        let cache = StateCache::new();
        let f = some(&[dir.path().join("Folder").join("Bracket.sc")]);
        assert_eq!(answer(Some("01-add"), &good(dir.path()), &f, &cache, true), (Answer::Show, "unknown-state"));
    }

    #[test]
    fn the_command_line_replaces_the_last_quoted_placeholder() {
        let template = r#""C:\bin\pdm-agent-shell.exe" --config "C:\cfg\agent.toml" add "%1""#;
        let path = r"C:\PDM Root\a b%1%.sc";
        assert_eq!(
            command_line(template, path).unwrap(),
            r#""C:\bin\pdm-agent-shell.exe" --config "C:\cfg\agent.toml" add "C:\PDM Root\a b%1%.sc""#
        );
    }

    #[test]
    fn the_command_line_refuses_a_template_or_path_it_cannot_use() {
        assert_eq!(command_line("x add %1", "a"), None);
        assert_eq!(command_line(r#"x add "%1""#, r#"a"b"#), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_contract_root_with_forward_slashes_still_finds_the_state() {
        let dir = root_with_state();
        let cache = StateCache::new();
        let f = some(&[dir.path().join("Folder").join("Bracket.sc")]);
        let slashed = dir.path().to_string_lossy().replace('\\', "/");
        let c = Contract { root: Some(slashed), ..good(dir.path()) };
        assert_eq!(answer(Some("01-add"), &c, &f, &cache, true).0, Answer::Hide);
    }
}
