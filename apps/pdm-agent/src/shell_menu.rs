//! The PDM submenu in Explorer: `shell-menu on | off | status`.
//!
//! - **What and where:** a "PDM" submenu on files, in `HKCU\Software\Classes\*\shell\PdmAgent`
//!   (the classic menu keys). Windows 11 shows it under "Show more options".
//! - **Files under the local root:** the menu key's `AppliesTo` filter shows it for files under the
//!   local root only. The CAM items also filter by file type.
//! - **One process for each file:** Explorer starts `pdm-agent-shell` once for each selected file.
//!   That program runs the action through the running agent (`pdm-agent action`).
//! - **When written:** at each agent start with the tray icon, so the paths stay current. Never with
//!   `--no-tray`. `shell-menu on` writes it too.
//! - **Off:** `shell-menu off` removes the menu and writes a marker file in the agent's data folder.
//!   The agent does not write the menu again while the marker is there. `shell-menu on` removes it.

use crate::{Failure, menu_dll, reg};
use pdm_agent_core::config::{AgentConfig, ConnectorKind};
use pdm_agent_menu_rule::{ITEMS, contract};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const COMMANDS: [&str; 1] = ["shell-menu"];
/// Where Explorer reads verbs for every file type.
pub const SHELL_BASE: &str = r"Software\Classes\*\shell";
/// Where Windows reads classes (the class key of the menu DLL goes here).
pub const CLASSES_BASE: &str = r"Software\Classes";
const MENU_KEY: &str = "PdmAgent";
/// The item value that names the menu DLL's class (the class id of the handler).
const VALUE_HANDLER: &str = "ExplorerCommandHandler";
/// Explorer hides a plain verb key above 15 selected files. With Player, it shows the PDM submenu for up to 100 files. The agent writes Player only with the menu DLL, because the static items hide above 15 files.
const VALUE_MULTI_SELECT: &str = "MultiSelectModel";
const MULTI_SELECT_PLAYER: &str = "Player";
const HELPER: &str = if cfg!(windows) { "pdm-agent-shell.exe" } else { "pdm-agent-shell" };
/// In the agent's data folder: the user turned the menu off.
const OFF_MARKER: &str = "shell-menu-off.txt";
/// ECF_SEPARATORBEFORE: a line above the item.
const SEPARATOR_BEFORE: u32 = 0x20;
#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Text(String),
    Dword(u32),
}

/// One registry value: the subkey under the menu key ("" for the menu key itself), the value name
/// ("" for the default value), and its data.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub subkey: String,
    pub name: String,
    pub data: Data,
}

fn text(subkey: &str, name: &str, value: &str) -> Entry {
    Entry { subkey: subkey.to_string(), name: name.to_string(), data: Data::Text(value.to_string()) }
}

/// The local root as the registry holds it: a full path on Windows, `\` only, no trailing `\`, no quote mark.
fn root_text(root: &Path) -> Result<String, String> {
    if cfg!(windows) && !root.is_absolute() {
        return Err(format!("{} isn't a full path", root.display()));
    }
    let text = root.to_string_lossy().replace('/', "\\");
    let text = text.trim_end_matches('\\');
    if text.contains('"') {
        return Err(format!("{} has a quote mark in it, which the Explorer menu can't hold", root.display()));
    }
    Ok(text.to_string())
}

/// The `AppliesTo` filter that shows a menu for files under `root`.
pub fn root_filter(root: &Path) -> Result<String, String> {
    let text = root_text(root)?;
    Ok(format!("System.ItemPathDisplay:~<\"{text}\\\""))
}

/// The `AppliesTo` filter for a file type: `None` when no extension is left.
pub fn ext_filter(exts: &[String]) -> Option<String> {
    let seen = pdm_agent_menu_rule::normalize_exts(exts);
    if seen.is_empty() {
        return None;
    }
    Some(seen.iter().map(|e| format!("System.FileExtension:=\".{e}\"")).collect::<Vec<_>>().join(" OR "))
}

/// A path in quotes, for a command line. Absolute on Windows, no quote mark in it.
fn quoted(p: &Path) -> Result<String, String> {
    if cfg!(windows) && !p.is_absolute() {
        return Err(format!("{} isn't a full path", p.display()));
    }
    if p.to_string_lossy().contains('"') {
        return Err(format!("{} has a quote mark in it, which the Explorer menu can't hold", p.display()));
    }
    Ok(format!("\"{}\"", p.display()))
}

/// The command of one item: the helper, the configuration if any, the action, and the file.
pub fn command(helper: &Path, config: Option<&Path>, action: &str) -> Result<String, String> {
    let mut parts = vec![quoted(helper)?];
    if let Some(c) = config {
        parts.push(format!("--config {}", quoted(c)?));
    }
    parts.push(action.to_string());
    parts.push("\"%1\"".to_string());
    Ok(parts.join(" "))
}

/// Every value of the menu, for files under `root`. `design_exts` and `job_exts` set the CAM items.
pub fn entries(helper: &Path, config: Option<&Path>, root: &Path, design_exts: &[String], job_exts: &[String]) -> Result<Vec<Entry>, String> {
    let mut out = vec![text("", "MUIVerb", "PDM"), text("", "SubCommands", ""), text("", "AppliesTo", &root_filter(root)?)];
    let design = ext_filter(design_exts);
    let jobs = ext_filter(job_exts);
    for (key, label, action) in ITEMS {
        let base = format!(r"shell\{key}");
        out.push(text(&base, "MUIVerb", label));
        out.push(text(&format!(r"{base}\command"), "", &command(helper, config, action)?));
        let applies = match key {
            "07-cam-push" => {
                out.push(Entry { subkey: base.clone(), name: "CommandFlags".into(), data: Data::Dword(SEPARATOR_BEFORE) });
                design.clone()
            }
            "08-cam-refresh" => design.clone(),
            "09-cam-post" => jobs.clone(),
            _ => None,
        };
        if let Some(filter) = applies {
            out.push(text(&base, "AppliesTo", &filter));
        }
    }
    Ok(out)
}

/// The class key of the menu DLL under `classes`.
fn class_key(classes: &str) -> String {
    format!(r"{classes}\CLSID\{}", contract::guid_text(contract::CLSID))
}

/// Only the PDM menu key and the PDM class key may be removed: `<base>\PdmAgent` and `<classes>\CLSID\<class id>`.
/// `classes` is `Software\Classes`, or a test key under `Software\pdm-agent-tests\<one name>`.
fn removable(key: &str) -> bool {
    if key == format!(r"{SHELL_BASE}\{MENU_KEY}") || key == class_key(CLASSES_BASE) {
        return true;
    }
    const TEST_PREFIX: &str = r"Software\pdm-agent-tests\";
    let Some(rest) = key.strip_prefix(TEST_PREFIX) else { return false };
    let menu_suffix = format!(r"\{MENU_KEY}");
    let class_suffix = format!(r"\CLSID\{}", contract::guid_text(contract::CLSID));
    let name = rest.strip_suffix(menu_suffix.as_str()).or_else(|| rest.strip_suffix(class_suffix.as_str()));
    match name {
        Some(name) => !name.is_empty() && !name.contains('\\'),
        None => false,
    }
}

/// Write the class key of the menu DLL under `classes` (`Software\Classes`, or a test key), replacing an older one.
pub fn install_class(classes: &str, dll: &Path) -> Result<(), String> {
    let key = class_key(classes);
    if !removable(&key) {
        return Err(format!("refusing to write {key}: it isn't the PDM class key"));
    }
    remove_class(classes)?;
    reg::set_string(&key, "", "PDM menu")?;
    let inproc = format!(r"{key}\InprocServer32");
    reg::set_string(&inproc, "", &dll.display().to_string())?;
    reg::set_string(&inproc, "ThreadingModel", "Apartment")
}

/// Remove the class key of the menu DLL under `classes`; `false` when it wasn't there.
pub fn remove_class(classes: &str) -> Result<bool, String> {
    let key = class_key(classes);
    if !removable(&key) {
        return Err(format!("refusing to remove {key}: it isn't the PDM class key"));
    }
    reg::delete_tree(&key)
}

/// The values for the menu DLL: the contract and the selection model on the menu key, and the class id on each item.
pub fn handler_entries(root: &Path, design_exts: &[String], job_exts: &[String], log: &Path) -> Result<Vec<Entry>, String> {
    let mut out = vec![
        Entry { subkey: String::new(), name: contract::VALUE_CONTRACT.into(), data: Data::Dword(contract::VERSION) },
        text("", contract::VALUE_ROOT, &root_text(root)?),
        text("", contract::VALUE_DESIGN_TYPES, &contract::join_types(design_exts)),
        text("", contract::VALUE_JOB_TYPES, &contract::join_types(job_exts)),
        text("", contract::VALUE_LOG, &log.to_string_lossy()),
        text("", VALUE_MULTI_SELECT, MULTI_SELECT_PLAYER),
    ];
    for (key, _, _) in ITEMS {
        out.push(text(&format!(r"shell\{key}"), VALUE_HANDLER, &contract::guid_text(contract::CLSID)));
    }
    Ok(out)
}

/// The menu to write: the static entries, plus the handler entries only when the DLL check passed.
fn compose(
    static_entries: Vec<Entry>,
    dll: &Result<PathBuf, String>,
    root: &Path,
    design_exts: &[String],
    job_exts: &[String],
    log: &Path,
) -> Result<Vec<Entry>, String> {
    let mut entries = static_entries;
    if dll.is_ok() {
        entries.extend(handler_entries(root, design_exts, job_exts, log)?);
    }
    Ok(entries)
}

/// Write the menu under `base`, replacing an older one.
pub fn install(base: &str, entries: &[Entry]) -> Result<(), String> {
    remove(base)?;
    let menu = format!(r"{base}\{MENU_KEY}");
    for e in entries {
        let key = if e.subkey.is_empty() { menu.clone() } else { format!(r"{menu}\{}", e.subkey) };
        match &e.data {
            Data::Text(t) => reg::set_string(&key, &e.name, t)?,
            Data::Dword(v) => reg::set_dword(&key, &e.name, *v)?,
        }
    }
    Ok(())
}

/// Remove the menu under `base`; `false` when it wasn't there.
pub fn remove(base: &str) -> Result<bool, String> {
    let key = format!(r"{base}\{MENU_KEY}");
    if !removable(&key) {
        return Err(format!("refusing to remove {key}: it isn't the PDM menu key"));
    }
    reg::delete_tree(&key)
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Turned off with `shell-menu off`: nothing written.
    Off,
    /// Written: for files in this root.
    Written(String),
    Failed(String),
}

/// The helper program, beside this one.
fn helper_path() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    me.parent().map(|d| d.join(HELPER)).ok_or_else(|| format!("{} has no folder", me.display()))
}

fn exts_of(cfg: &AgentConfig, kind: ConnectorKind) -> Vec<String> {
    cfg.enabled().filter(|c| c.kind == kind).flat_map(|c| c.effective_extensions()).collect()
}

/// The file types of the SolidCraft connectors: the design files.
fn design_exts(cfg: &AgentConfig) -> Vec<String> {
    exts_of(cfg, ConnectorKind::Solidcraft)
}

/// The file types of the CamCraft connectors: the job files.
fn job_exts(cfg: &AgentConfig) -> Vec<String> {
    exts_of(cfg, ConnectorKind::Camcraft)
}

fn build(helper: &Path, config: Option<&Path>, root: &Path, cfg: &AgentConfig) -> Result<Vec<Entry>, String> {
    entries(helper, config, root, &design_exts(cfg), &job_exts(cfg))
}

/// Write the menu, with the state menu when the DLL passes its check. Returns the text for the log.
fn write_menu(data_dir: &Path, helper: &Path, config: Option<&Path>, root: &Path, cfg: &AgentConfig) -> Result<String, String> {
    let static_entries = build(helper, config, root, cfg)?;
    let dll = menu_dll::source()
        .and_then(|s| menu_dll::place(&s, data_dir))
        .and_then(|copy| menu_dll::verify(&copy).map(|()| copy));
    let dll = match dll {
        Ok(copy) => match install_class(CLASSES_BASE, &copy) {
            Ok(()) => Ok(copy),
            Err(e) => {
                let _ = remove_class(CLASSES_BASE);
                Err(e)
            }
        },
        Err(e) => Err(e),
    };
    let log = data_dir.join(menu_dll::MENU_DIR).join(menu_dll::LOG_NAME);
    let entries = compose(static_entries, &dll, root, &design_exts(cfg), &job_exts(cfg), &log)?;
    install(SHELL_BASE, &entries)?;
    if dll.is_err() {
        let _ = remove_class(CLASSES_BASE);
    }
    let (deleted, in_use) = menu_dll::prune(data_dir, dll.as_ref().ok().map(PathBuf::as_path));
    let old = format!("Old DLL copies: {deleted} deleted, {in_use} still in use.");
    Ok(match &dll {
        Ok(copy) => format!("for files in {}, with the state menu ({}). {old}", root.display(), copy.display()),
        Err(why) => format!("for files in {}. Every item shows, because the state menu did not load: {why}. {old}", root.display()),
    })
}

/// Written at each agent start with the tray icon (never with `--no-tray`), unless turned off.
pub fn at_start(data_dir: &Path, root: &Path, config: Option<&Path>, cfg: &AgentConfig) -> Outcome {
    if data_dir.join(OFF_MARKER).exists() {
        return Outcome::Off;
    }
    let helper = match helper_path() {
        Ok(h) => h,
        Err(e) => return Outcome::Failed(e),
    };
    if !helper.is_file() {
        return Outcome::Failed(format!("{} isn't there, so the Explorer menu isn't written", helper.display()));
    }
    match write_menu(data_dir, &helper, config, root, cfg) {
        Ok(text) => Outcome::Written(text),
        Err(e) => Outcome::Failed(e),
    }
}

/// `shell-menu on | off | status`. `config` is the global `--config`; `root` is the global `--root`.
pub fn run(args: &[String], config: Option<&Path>, cfg: &AgentConfig, root: Option<PathBuf>) -> Result<(), Failure> {
    let verb = match args {
        [verb] if matches!(verb.as_str(), "on" | "off" | "status") => verb.as_str(),
        _ => return Err(Failure::Usage),
    };
    let data_dir = crate::endpoint()?.data_dir;
    match verb {
        "on" => on(&data_dir, config, cfg, root),
        "off" => off(&data_dir),
        _ => status(&data_dir),
    }
}

fn on(data_dir: &Path, config: Option<&Path>, cfg: &AgentConfig, root: Option<PathBuf>) -> Result<(), Failure> {
    let root = root
        .or_else(|| cfg.local_root.clone())
        .ok_or_else(|| Failure::Other("the Explorer menu needs a local root: set local_root in the configuration, or pass --root DIR".into()))?;
    let config = config.map(|c| std::path::absolute(c).map_err(|e| Failure::Other(format!("{}: {e}", c.display())))).transpose()?;
    let marker = data_dir.join(OFF_MARKER);
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::Other(format!("{}: {e}", marker.display()))),
    }
    let helper = helper_path().map_err(Failure::Other)?;
    if !helper.is_file() {
        return Err(Failure::Other(format!("{} isn't there, so the Explorer menu can't be written", helper.display())));
    }
    let text = write_menu(data_dir, &helper, config.as_deref(), &root, cfg).map_err(Failure::Other)?;
    println!("The PDM menu is in Explorer now, {text} Windows 11 shows it under Show more options.");
    Ok(())
}

fn off(data_dir: &Path) -> Result<(), Failure> {
    std::fs::create_dir_all(data_dir).map_err(|e| Failure::Other(format!("{}: {e}", data_dir.display())))?;
    let marker = data_dir.join(OFF_MARKER);
    std::fs::write(&marker, format!("turned off at {} with pdm-agent shell-menu off\n", crate::daemon::utc_now()))
        .map_err(|e| Failure::Other(format!("{}: {e}", marker.display())))?;
    remove(SHELL_BASE).map_err(Failure::Other)?;
    remove_class(CLASSES_BASE).map_err(Failure::Other)?;
    let (_, in_use) = menu_dll::prune(data_dir, None);
    println!("The PDM menu is removed from Explorer. The agent does not write it again until you run pdm-agent shell-menu on.");
    if in_use > 0 {
        if in_use == 1 {
            println!("1 copy of the menu DLL is still in use by Explorer. The agent deletes it at a later start.");
        } else {
            println!("{in_use} copies of the menu DLL are still in use by Explorer. The agent deletes them at a later start.");
        }
    }
    Ok(())
}

fn status(data_dir: &Path) -> Result<(), Failure> {
    let menu = format!(r"{SHELL_BASE}\{MENU_KEY}");
    if reg::key_exists(&menu).map_err(Failure::Other)? {
        let applies = reg::get_string(&menu, "AppliesTo").map_err(Failure::Other)?.unwrap_or_default();
        let add = reg::get_string(&format!(r"{menu}\shell\01-add\command"), "").map_err(Failure::Other)?.unwrap_or_default();
        println!("Explorer menu: on");
        println!("  AppliesTo:     {applies}");
        println!("  Add to PDM:    {add}");
    } else {
        println!("Explorer menu: off");
    }
    let handler = reg::get_string(&format!(r"{menu}\shell\01-add"), VALUE_HANDLER).map_err(Failure::Other)?;
    let dll = reg::get_string(&format!(r"{}\InprocServer32", class_key(CLASSES_BASE)), "").map_err(Failure::Other)?;
    match (handler, dll) {
        (Some(_), Some(dll)) => println!("  State menu:    on ({dll})"),
        _ => println!("  State menu:    off"),
    }
    let turned_off = data_dir.join(OFF_MARKER).is_file();
    println!("turned off with shell-menu off: {}", if turned_off { "yes" } else { "no" });
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn sample() -> Vec<Entry> {
        entries(
            Path::new(r"C:\bin\pdm-agent-shell.exe"),
            Some(Path::new(r"C:\cfg\agent.toml")),
            Path::new("C:/PDM Root"),
            &strings(&["sc", ".Solidcraft"]),
            &strings(&["camproj"]),
        )
        .unwrap()
    }

    fn find<'a>(entries: &'a [Entry], subkey: &str, name: &str) -> Option<&'a Data> {
        entries.iter().find(|e| e.subkey == subkey && e.name == name).map(|e| &e.data)
    }

    fn text_of<'a>(entries: &'a [Entry], subkey: &str, name: &str) -> Option<&'a str> {
        match find(entries, subkey, name)? {
            Data::Text(t) => Some(t.as_str()),
            Data::Dword(_) => None,
        }
    }

    #[test]
    fn the_menu_entries_are_in_the_table_order() {
        let e = sample();
        assert_eq!(text_of(&e, "", "AppliesTo"), Some(r#"System.ItemPathDisplay:~<"C:\PDM Root\""#));
        assert_eq!(text_of(&e, "", "MUIVerb"), Some("PDM"));
        assert_eq!(text_of(&e, "", "SubCommands"), Some(""));
        let labels: Vec<(&str, &str)> = e
            .iter()
            .filter(|x| x.name == "MUIVerb" && !x.subkey.is_empty())
            .map(|x| (x.subkey.as_str(), if let Data::Text(t) = &x.data { t.as_str() } else { "" }))
            .collect();
        let want = [
            ("shell\\01-add", "Add to PDM"),
            ("shell\\02-checkout", "Check out"),
            ("shell\\03-checkin", "Check in"),
            ("shell\\04-checkin-keep", "Check in and keep checked out"),
            ("shell\\05-undo", "Undo check-out"),
            ("shell\\06-get", "Get latest"),
            ("shell\\07-cam-push", "Send to CAM"),
            ("shell\\08-cam-refresh", "Refresh CAM job"),
            ("shell\\09-cam-post", "Post program"),
        ];
        assert_eq!(labels, want);
    }

    #[test]
    fn the_commands_and_the_item_filters_are_right() {
        let e = sample();
        assert_eq!(
            text_of(&e, r"shell\01-add\command", ""),
            Some(r#""C:\bin\pdm-agent-shell.exe" --config "C:\cfg\agent.toml" add "%1""#)
        );
        assert_eq!(find(&e, r"shell\07-cam-push", "CommandFlags"), Some(&Data::Dword(0x20)));
        assert_eq!(
            text_of(&e, r"shell\07-cam-push", "AppliesTo"),
            Some(r#"System.FileExtension:=".sc" OR System.FileExtension:=".solidcraft""#)
        );
        assert_eq!(text_of(&e, r"shell\08-cam-refresh", "AppliesTo"), Some(r#"System.FileExtension:=".sc" OR System.FileExtension:=".solidcraft""#));
        assert_eq!(text_of(&e, r"shell\09-cam-post", "AppliesTo"), Some(r#"System.FileExtension:=".camproj""#));
        assert_eq!(find(&e, r"shell\01-add", "AppliesTo"), None);
    }

    #[test]
    fn no_design_types_means_no_filter_on_the_design_items() {
        let e = entries(Path::new(r"C:\bin\a.exe"), None, Path::new("C:/PDM Root"), &[], &strings(&["camproj"])).unwrap();
        assert_eq!(find(&e, r"shell\07-cam-push", "AppliesTo"), None);
        assert_eq!(find(&e, r"shell\08-cam-refresh", "AppliesTo"), None);
        assert!(find(&e, r"shell\09-cam-post", "AppliesTo").is_some());
    }

    #[test]
    fn with_no_config_the_command_has_no_config_part() {
        let e = entries(Path::new(r"C:\bin\pdm-agent-shell.exe"), None, Path::new("C:/PDM Root"), &[], &[]).unwrap();
        assert_eq!(text_of(&e, r"shell\01-add\command", ""), Some(r#""C:\bin\pdm-agent-shell.exe" add "%1""#));
    }

    #[test]
    fn ext_filter_cleans_its_input() {
        assert_eq!(ext_filter(&strings(&[".SC", "sc", "", "."])), Some(r#"System.FileExtension:=".sc""#.to_string()));
        assert_eq!(ext_filter(&strings(&["", "."])), None);
    }

    #[test]
    fn a_quote_mark_is_refused() {
        assert!(root_filter(Path::new(r#"C:\a"b"#)).unwrap_err().contains("quote mark"));
        assert!(command(Path::new(r#"C:\a"b\x.exe"#), None, "add").unwrap_err().contains("quote mark"));
    }

    #[cfg(windows)]
    #[test]
    fn a_relative_root_is_refused_on_windows() {
        assert!(root_filter(Path::new("PDM")).unwrap_err().contains("isn't a full path"));
        assert!(command(Path::new("pdm-agent-shell.exe"), None, "add").unwrap_err().contains("isn't a full path"));
    }

    #[test]
    fn only_the_pdm_menu_key_is_removable() {
        let class = class_key(CLASSES_BASE);
        let test_class = r"Software\pdm-agent-tests\x\CLSID\{97352123-8987-424D-8E7C-BD7BCFE1393E}";
        for key in [r"Software\Classes\*\shell\PdmAgent", r"Software\pdm-agent-tests\x\PdmAgent", class.as_str(), test_class] {
            assert!(removable(key), "{key}");
        }
        let inproc = format!(r"{class}\InprocServer32");
        for key in [
            r"Software\Classes\*\shell",
            r"Software\Classes\*\shell\Other",
            r"Software\pdm-agent-tests\x\y\PdmAgent",
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            r"Software\pdm-agent-tests\PdmAgent",
            r"Software\pdm-agent-tests\\PdmAgent",
            r"Software\Classes\CLSID",
            r"Software\Classes\CLSID\{00000000-0000-0000-0000-000000000000}",
            inproc.as_str(),
            r"Software\pdm-agent-tests\x\y\CLSID\{97352123-8987-424D-8E7C-BD7BCFE1393E}",
        ] {
            assert!(!removable(key), "{key}");
        }
    }

    #[test]
    fn the_menu_key_path_is_the_contract_path() {
        assert_eq!(format!(r"{SHELL_BASE}\{MENU_KEY}"), pdm_agent_menu_rule::contract::MENU_KEY_PATH);
    }

    #[cfg(windows)]
    #[test]
    fn handler_entries_hold_the_contract_values() {
        let log = Path::new(r"C:\data\menu\menu.log");
        let e = handler_entries(Path::new("C:/PDM Root"), &strings(&["sc", ".Solidcraft"]), &strings(&["camproj"]), log).unwrap();
        assert_eq!(text_of(&e, "", "PdmLocalRoot"), Some(r"C:\PDM Root"));
        assert_eq!(find(&e, "", "PdmMenuContract"), Some(&Data::Dword(1)));
        assert_eq!(text_of(&e, "", "PdmDesignTypes"), Some("sc;solidcraft"));
        assert_eq!(text_of(&e, "", "PdmJobTypes"), Some("camproj"));
        assert_eq!(text_of(&e, "", "PdmMenuLog"), Some(r"C:\data\menu\menu.log"));
        assert_eq!(text_of(&e, "", "MultiSelectModel"), Some("Player"));
        assert_eq!(e.len(), 6 + 9);
        for (key, _, _) in ITEMS {
            assert_eq!(text_of(&e, &format!(r"shell\{key}"), "ExplorerCommandHandler"), Some("{97352123-8987-424D-8E7C-BD7BCFE1393E}"));
        }
    }

    #[test]
    fn compose_adds_the_handler_entries_only_when_the_dll_passes() {
        let root = Path::new("C:/PDM Root");
        let log = Path::new(r"C:\data\menu\menu.log");
        let statics = entries(Path::new(r"C:\bin\pdm-agent-shell.exe"), None, root, &[], &[]).unwrap();
        let failed: Result<PathBuf, String> = Err("the DLL didn't load".into());
        let without = compose(statics.clone(), &failed, root, &[], &[], log).unwrap();
        assert_eq!(without, statics);
        assert!(find(&without, "", "PdmMenuContract").is_none());
        assert!(without.iter().all(|x| x.name != "ExplorerCommandHandler"));
        assert!(find(&without, "", "MultiSelectModel").is_none());
        let passed: Result<PathBuf, String> = Ok(PathBuf::from(r"C:\data\menu\pdm-menu-0123456789abcdef.dll"));
        let with = compose(statics.clone(), &passed, root, &[], &[], log).unwrap();
        assert_eq!(with.len(), statics.len() + 6 + 9);
        assert!(find(&with, "", "PdmMenuContract").is_some());
        assert!(with.iter().any(|x| x.name == "ExplorerCommandHandler"));
        assert_eq!(text_of(&with, "", "MultiSelectModel"), Some("Player"));
    }

    /// Test only: the `CLSID` subkey of a test key, so the test key can be removed. Refuses any other key.
    #[cfg(windows)]
    fn delete_test_clsid(base: &str) {
        assert!(base.starts_with(r"Software\pdm-agent-tests\"), "{base} isn't a test key");
        reg::delete_tree(&format!(r"{base}\CLSID")).unwrap();
    }

    /// A round trip on a throwaway key under `HKCU\Software\pdm-agent-tests` (never the real class key).
    #[cfg(windows)]
    #[test]
    fn the_class_key_and_the_handler_round_trip_on_a_test_key() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = format!(r"Software\pdm-agent-tests\{}-{nanos}", std::process::id());
        let class = class_key(&base);
        let dll = Path::new(r"C:\x\pdm-menu-test.dll");
        install_class(&base, dll).unwrap();
        assert_eq!(reg::get_string(&class, "").unwrap().as_deref(), Some("PDM menu"));
        let inproc = format!(r"{class}\InprocServer32");
        assert_eq!(reg::get_string(&inproc, "").unwrap().as_deref(), Some(r"C:\x\pdm-menu-test.dll"));
        assert_eq!(reg::get_string(&inproc, "ThreadingModel").unwrap().as_deref(), Some("Apartment"));
        assert!(remove_class(&base).unwrap());
        assert!(!remove_class(&base).unwrap());

        let root = Path::new("C:/PDM Root");
        let statics = entries(Path::new(r"C:\bin\pdm-agent-shell.exe"), None, root, &strings(&["sc"]), &[]).unwrap();
        let passed: Result<PathBuf, String> = Ok(dll.to_path_buf());
        let all = compose(statics, &passed, root, &strings(&["sc"]), &[], Path::new(r"C:\data\menu\menu.log")).unwrap();
        install(&base, &all).unwrap();
        let handler = reg::get_string(&format!(r"{base}\PdmAgent\shell\01-add"), "ExplorerCommandHandler").unwrap();
        assert_eq!(handler.as_deref(), Some("{97352123-8987-424D-8E7C-BD7BCFE1393E}"));
        assert!(remove(&base).unwrap());
        delete_test_clsid(&base);
        reg::delete_test_key(&base).unwrap();
    }

    #[test]
    fn the_off_marker_stops_the_start_without_touching_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(OFF_MARKER), "off").unwrap();
        let cfg = AgentConfig::default_config();
        assert_eq!(at_start(dir.path(), Path::new("C:/PDM"), None, &cfg), Outcome::Off);
    }

    /// A round trip on a throwaway key under `HKCU\Software\pdm-agent-tests` (never the real menu).
    #[cfg(windows)]
    #[test]
    fn the_menu_is_written_read_and_removed_on_a_test_key() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = format!(r"Software\pdm-agent-tests\{}-{nanos}", std::process::id());
        let menu = format!(r"{base}\{MENU_KEY}");
        install(&base, &sample()).unwrap();
        assert!(reg::key_exists(&menu).unwrap());
        assert_eq!(reg::get_string(&menu, "MUIVerb").unwrap().as_deref(), Some("PDM"));
        assert_eq!(reg::get_string(&menu, "AppliesTo").unwrap().as_deref(), Some(r#"System.ItemPathDisplay:~<"C:\PDM Root\""#));
        assert_eq!(
            reg::get_string(&format!(r"{menu}\shell\01-add\command"), "").unwrap().as_deref(),
            Some(r#""C:\bin\pdm-agent-shell.exe" --config "C:\cfg\agent.toml" add "%1""#)
        );
        assert!(reg::key_exists(&format!(r"{menu}\shell\07-cam-push")).unwrap());
        install(&base, &sample()).unwrap();
        assert!(remove(&base).unwrap());
        assert!(!reg::key_exists(&menu).unwrap());
        assert!(!remove(&base).unwrap());
        reg::delete_test_key(&base).unwrap();
    }
}
