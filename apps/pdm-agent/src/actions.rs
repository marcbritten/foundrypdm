//! User actions from the tray and the Explorer menu (plan `Agent-Tray-Explorer-Plan-2026-12-06.md`). Each runs the same code as the matching MCP change tool, with no Allow prompt, because the user clicked the item.

use crate::mcp_server::{Caller, PdmTools};
use pdm_agent_core::cam::pulled_status;
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::CamProgram;
use pdm_agent_core::workspace::{LocalState, SavedCheck};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// The agent settings that the actions read.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The folder the Post program item writes into. Default: the CAM job's own folder.
    pub post_dir: Option<PathBuf>,
    /// The file type of a posted program, such as `sbp`.
    pub program_extension: Option<String>,
}

/// What an action answers: whether it worked, and a title and text for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub ok: bool,
    pub title: String,
    pub text: String,
    /// Show the result in the tray too, also when the SolidCraft panel shows it: the user must act on it.
    pub tray: bool,
}

impl Outcome {
    /// The answer as the agent sends it to the tray or the Explorer menu.
    pub fn json(&self) -> Value {
        json!({"ok": self.ok, "title": self.title, "text": self.text, "tray": self.tray})
    }

    fn done(title: impl Into<String>, text: impl Into<String>) -> Outcome {
        Outcome { ok: true, title: title.into(), text: text.into(), tray: false }
    }

    fn failed(title: impl Into<String>, text: impl Into<String>) -> Outcome {
        Outcome { ok: false, title: title.into(), text: text.into(), tray: false }
    }
}

/// Every action the agent knows.
pub const NAMES: [&str; 12] = [
    "add",
    "checkout",
    "checkin",
    "checkin-keep",
    "undo-checkout",
    "get",
    "cam-push",
    "cam-refresh",
    "cam-post",
    "checkin-all",
    "get-all",
    "pull-programs",
];

/// Whether the action works on one file, which it is given by path.
pub fn needs_path(name: &str) -> bool {
    matches!(name, "add" | "checkout" | "checkin" | "checkin-keep" | "undo-checkout" | "get" | "cam-push" | "cam-refresh" | "cam-post")
}

/// The action's name in a failure title.
fn label(name: &str) -> &'static str {
    match name {
        "add" => "Add to PDM",
        "checkout" => "Check out",
        "checkin" | "checkin-keep" => "Check in",
        "undo-checkout" => "Undo check-out",
        "get" => "Get latest",
        "cam-push" => "Send to CAM",
        "cam-refresh" => "Refresh CAM job",
        "cam-post" => "Post program",
        "checkin-all" => "Check in all changed files",
        "get-all" => "Get latest for all files",
        "pull-programs" => "Pull released programs",
        _ => "Action",
    }
}

/// The file name of a path, with either kind of slash.
fn file_name(path: Option<&str>) -> &str {
    path.unwrap_or_default().rsplit(['/', '\\']).next().unwrap_or_default()
}

/// What the agent is doing, for the status while the action runs.
pub fn doing(name: &str, path: Option<&str>) -> String {
    let file = file_name(path);
    match name {
        "add" => format!("adding {file}"),
        "checkout" => format!("checking out {file}"),
        "checkin" | "checkin-keep" => format!("checking in {file}"),
        "undo-checkout" => format!("undoing the check-out of {file}"),
        "get" => format!("getting {file}"),
        "cam-push" => format!("sending {file} to CAM"),
        "cam-refresh" => format!("refreshing the CAM jobs of {file}"),
        "cam-post" => format!("posting {file}"),
        "checkin-all" => "checking in all changed files".into(),
        "get-all" => "getting the latest files".into(),
        "pull-programs" => "pulling released programs".into(),
        other => format!("doing {other}"),
    }
}

/// Refuses an unknown action, and a file action with no file, before anything is touched.
pub fn check(name: &str, path: Option<&str>) -> Result<(), Outcome> {
    if !NAMES.contains(&name) {
        return Err(Outcome::failed("Unknown action", format!("The PDM agent does not know the action {name}.")));
    }
    if needs_path(name) && path.is_none_or(|p| p.trim().is_empty()) {
        return Err(Outcome::failed(format!("{}: not done", label(name)), format!("The action {name} needs a file.")));
    }
    Ok(())
}

/// A failed action's answer. The check-in refusal for another design gets the reason it needs.
fn not_done(name: &str, why: String) -> Outcome {
    let mut text = why;
    if matches!(name, "checkin" | "checkin-keep") && text.contains("--other-design") {
        text.push_str(" Stop the PDM agent first, because the command line cannot work while the agent runs.");
    }
    Outcome::failed(format!("{}: not done", label(name)), text)
}

/// The first sentences of a check-out: the file, its version, and what the user can do now. A
/// design that SolidCraft had open read-only gets the note the agent made about it.
fn checkout_text(v: &Value) -> String {
    let head = format!("{} is checked out to you at version {}.", show(v, "checked_out"), show(v, "version"));
    match v["open_design"].as_str() {
        Some(note) => format!("{head} {note}"),
        None => format!("{head} You can change it now."),
    }
}

/// The answer to a check-out. The tray also gets it when the user must act on the design that
/// SolidCraft had open.
fn checkout_outcome(v: &Value) -> Outcome {
    let mut text = checkout_text(v);
    if let Some(k) = v["kept_changes_from_version"].as_u64() {
        text.push_str(&format!(" Your changes from version {k} are kept. Check-in is refused until you merge version {}.", show(v, "version")));
    }
    Outcome { tray: v["open_design_action"] == true, ..Outcome::done("Checked out", with_properties(text, v)) }
}

/// `text`, then each line that the design property step reported (`properties` in a tool's
/// result), so the user sees a pull that waits or a part number that the agent wrote. Then each
/// line of the reference step (`references`): the files a design links, and the ones added first.
fn with_properties(mut text: String, v: &Value) -> String {
    for line in v["properties"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        text.push(' ');
        text.push_str(line);
    }
    for line in v["references"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        text.push(' ');
        text.push_str(line);
    }
    text
}

/// Runs the MCP change tool `tool` as the user's own action (no Allow prompt).
fn call(tools: &mut PdmTools<'_, '_>, tool: &str, args: Value) -> Result<Value, String> {
    tools.change_tool(tool, &args, Caller::User).unwrap_or_else(|| Err(format!("the PDM has no tool {tool}")))
}

/// `text` with each warning of a tool's answer added (a problem that did not stop the change).
fn and_warnings(v: &Value, mut text: String) -> String {
    for w in v["warnings"].as_array().map(Vec::as_slice).unwrap_or_default() {
        text.push_str(&format!(" Warning: {}", w.as_str().unwrap_or_default()));
    }
    text
}

/// A text value of a tool's answer. Other values are written as JSON.
fn show(v: &Value, key: &str) -> String {
    match &v[key] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn project_path(tools: &PdmTools<'_, '_>, path: &str) -> Result<ProjectPath, String> {
    tools.workspace.resolve(Path::new(path)).map_err(|e| e.to_string())
}

/// Runs one user action. The name and the path are checked first; the same code as the MCP
/// change tool runs, with no Allow prompt. A question that the action needs goes to the user.
pub fn run(tools: &mut PdmTools<'_, '_>, settings: &Settings, name: &str, path: Option<&str>) -> Outcome {
    if let Err(refused) = check(name, path) {
        return refused;
    }
    let path = path.unwrap_or_default();
    match name {
        "add" => match call(tools, "pdm_add", json!({"path": path})) {
            Ok(v) => Outcome::done("Added to the PDM", and_warnings(&v, with_properties(format!("{} is in the PDM as version 1. The file is read-only now.", show(&v, "added")), &v))),
            Err(why) => not_done(name, why),
        },
        "checkout" => match call(tools, "pdm_check_out", json!({"path": path})) {
            Ok(v) => checkout_outcome(&v),
            Err(why) => not_done(name, why),
        },
        "checkin" | "checkin-keep" => {
            let keep = name == "checkin-keep";
            let args = if keep { json!({"path": path, "keep_checked_out": true}) } else { json!({"path": path}) };
            match call(tools, "pdm_check_in", args) {
                Ok(v) => {
                    let p = show(&v, "checked_in");
                    if v["unchanged"] == true {
                        let tail = if keep { "" } else { " The check-out is given back." };
                        Outcome::done("Checked in", with_properties(format!("{p} did not change, so the PDM made no new version.{tail}"), &v))
                    } else if keep {
                        Outcome::done("Checked in", and_warnings(&v, with_properties(format!("{p} is version {} now. It is still checked out to you.", show(&v, "version")), &v)))
                    } else {
                        Outcome::done("Checked in", and_warnings(&v, with_properties(format!("{p} is version {} now. The file is read-only now.", show(&v, "version")), &v)))
                    }
                }
                Err(why) => not_done(name, why),
            }
        }
        "undo-checkout" => undo_checkout(tools, path),
        "get" => match call(tools, "pdm_get_latest", json!({"path": path})) {
            Ok(v) => Outcome::done("Got the latest version", format!("{} is at version {} now. The file is read-only.", show(&v, "path"), show(&v, "version"))),
            Err(why) => not_done(name, why),
        },
        "cam-push" => match call(tools, "pdm_cam_push", json!({"path": path})) {
            Ok(v) => Outcome::done("Sent to CAM", format!("The CAM job is {}. It uses checked-in version {}.", show(&v, "job"), show(&v, "version"))),
            Err(why) => not_done(name, why),
        },
        "cam-refresh" => cam_refresh(tools, path),
        "cam-post" => cam_post(tools, settings, path),
        "checkin-all" => checkin_all(tools),
        "get-all" => get_all(tools),
        "pull-programs" => pull_programs(tools),
        other => Outcome::failed("Unknown action", format!("The PDM agent does not know the action {other}.")),
    }
}

/// Gives a check-out back. A changed local copy is discarded only when the user says Yes.
fn undo_checkout(tools: &mut PdmTools<'_, '_>, path: &str) -> Outcome {
    let name = "undo-checkout";
    let p = match project_path(tools, path) {
        Ok(p) => p,
        Err(why) => return not_done(name, why),
    };
    let changed = match tools.workspace.state().get(&p) {
        Some(lf) if lf.checked_out => {
            let local = tools.workspace.local_path(&p);
            local.is_file() && matches!(sha256_file(&local), Ok((digest, _)) if digest != lf.sha256)
        }
        _ => false,
    };
    if changed {
        let question = format!(
            "Discard your changes to {p}?\n\nYes: the agent moves your changed file to .pdm-agent/recovered and gives the check-out back.\nNo: nothing changes. The file stays checked out, with your changes."
        );
        if !tools.approver.confirm(&question) {
            return Outcome::done("Undo check-out canceled", format!("Nothing changed. {p} is still checked out to you, with your changes."));
        }
    }
    match call(tools, "pdm_undo_check_out", json!({"path": p.to_string(), "discard_changes": changed})) {
        Ok(v) => {
            let mut text = format!("The check-out of {p} is undone.");
            if let Some(kept) = v["kept_copy"].as_str() {
                text.push_str(&format!(" Your changed file is in {kept}."));
            }
            Outcome::done("Check-out undone", text)
        }
        Err(why) => not_done(name, why),
    }
}

/// Brings the piece's CAM jobs to its checked-in version, one line per job.
fn cam_refresh(tools: &mut PdmTools<'_, '_>, path: &str) -> Outcome {
    let name = "cam-refresh";
    let p = match project_path(tools, path) {
        Ok(p) => p,
        Err(why) => return not_done(name, why),
    };
    match call(tools, "pdm_cam_refresh", json!({"path": p.to_string()})) {
        Ok(v) => {
            let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
            if jobs.is_empty() {
                return Outcome::done("CAM jobs refreshed", format!("{p} has no CAM jobs."));
            }
            let lines: Vec<String> = jobs
                .iter()
                .map(|r| {
                    let what = if r["pinned"] == true {
                        "model pinned again".to_string()
                    } else if r["reimported"] == true {
                        "model imported again".to_string()
                    } else {
                        r["note"].as_str().filter(|n| !n.is_empty()).map_or_else(|| "already current".to_string(), str::to_string)
                    };
                    format!("{}: {what}", show(r, "job"))
                })
                .collect();
            Outcome::done("CAM jobs refreshed", lines.join("\n"))
        }
        Err(why) => not_done(name, why),
    }
}

/// Posts the CAM job to a program named after the job, in the post folder when one is set.
fn cam_post(tools: &mut PdmTools<'_, '_>, settings: &Settings, path: &str) -> Outcome {
    let name = "cam-post";
    let raw = settings.program_extension.as_deref().unwrap_or_default().trim();
    let ext = raw.strip_prefix('.').unwrap_or(raw);
    if ext.is_empty() {
        return Outcome::failed("Post program: not done", "Post program needs program_extension in the agent settings, such as sbp. Ask the PDM admin to set it.");
    }
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let mut args = json!({"path": path, "out": format!("{stem}.{ext}")});
    if let Some(dir) = &settings.post_dir {
        args["out_dir"] = json!(dir.display().to_string());
    }
    match call(tools, "pdm_cam_post", args) {
        Ok(v) => {
            let mut text = format!("The program is {}.", show(&v, "file"));
            let warnings: Vec<&str> = v["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !warnings.is_empty() {
                text.push_str(&format!(" Note: {}", warnings.join("; ")));
            }
            Outcome::done("Program posted", text)
        }
        Err(why) => not_done(name, why),
    }
}

/// Checks in every checked-out file that has changes, after one question for the list.
fn checkin_all(tools: &mut PdmTools<'_, '_>) -> Outcome {
    let name = "checkin-all";
    let statuses = match tools.workspace.status() {
        Ok(s) => s,
        Err(e) => return not_done(name, e.to_string()),
    };
    let changed: Vec<ProjectPath> = statuses.iter().filter(|s| s.checked_out && s.local == LocalState::Changed).map(|s| s.path.clone()).collect();
    if changed.is_empty() {
        return Outcome::done("Nothing to check in", "No checked-out file has changes.");
    }
    // A file with unsaved changes in its program is not checked in. Other files are checked in as before.
    let mut unsaved: Vec<(String, String)> = Vec::new();
    let mut to_check: Vec<String> = Vec::new();
    for p in &changed {
        let local = tools.workspace.local_path(p);
        match pdm_agent_core::workspace::saved_check(tools.registry, &local) {
            SavedCheck::Unsaved { connector, .. } => unsaved.push((p.to_string(), connector)),
            SavedCheck::Saved | SavedCheck::CantTell(_) => to_check.push(p.to_string()),
        }
    }
    let unsaved_line = |(p, connector): &(String, String)| format!("{p} (unsaved changes in {connector})");
    if to_check.is_empty() {
        let lines: Vec<String> = unsaved.iter().map(unsaved_line).collect();
        return Outcome::failed("Save your changes first", format!("These files have unsaved changes. Save them, then check them in again.\n{}", lines.join("\n")));
    }
    let n = to_check.len();
    let mut listed: Vec<String> = to_check.iter().take(20).cloned().collect();
    if n > 20 {
        listed.push(format!("and {} more", n - 20));
    }
    let mut question = format!("Check in these {n} changed files?\n\n{}", listed.join("\n"));
    if !unsaved.is_empty() {
        let mut skipped: Vec<String> = unsaved.iter().take(20).map(unsaved_line).collect();
        if unsaved.len() > 20 {
            skipped.push(format!("and {} more", unsaved.len() - 20));
        }
        question.push_str(&format!("\n\nThese files have unsaved changes, so they are not checked in:\n{}", skipped.join("\n")));
    }
    if !tools.approver.confirm(&question) {
        return Outcome::done("Check-in canceled", "Nothing was checked in.");
    }
    let mut lines = Vec::new();
    let mut done = 0;
    for p in &to_check {
        match call(tools, "pdm_check_in", json!({"path": p})) {
            Ok(v) => {
                done += 1;
                if v["unchanged"] == true {
                    lines.push(format!("{p}: no change"));
                } else {
                    lines.push(and_warnings(&v, format!("{p}: version {}", show(&v, "version"))));
                }
            }
            Err(why) => lines.push(format!("{p}: {why}")),
        }
    }
    for (p, connector) in &unsaved {
        lines.push(format!("{p}: not checked in, unsaved changes in {connector}"));
    }
    let total = changed.len();
    let ok = done == n && unsaved.is_empty();
    Outcome { ok, title: format!("Checked in {done} of {total} files"), text: lines.join("\n"), tray: false }
}

/// Gets the latest version of every file that is behind the server and not checked out.
fn get_all(tools: &mut PdmTools<'_, '_>) -> Outcome {
    let name = "get-all";
    let statuses = match tools.workspace.status() {
        Ok(s) => s,
        Err(e) => return not_done(name, e.to_string()),
    };
    let behind: Vec<String> = statuses
        .iter()
        .filter(|s| !s.checked_out && s.local == LocalState::Unchanged && s.server_number.is_some_and(|n| n > s.number))
        .map(|s| s.path.to_string())
        .collect();
    if behind.is_empty() {
        return Outcome::done("Nothing to get", "Every file is at the latest version.");
    }
    let n = behind.len();
    let mut lines = Vec::new();
    let mut got = 0;
    for p in &behind {
        match call(tools, "pdm_get_latest", json!({"path": p})) {
            Ok(v) => {
                got += 1;
                lines.push(format!("{p}: version {}", show(&v, "version")));
            }
            Err(why) => lines.push(format!("{p}: {why}")),
        }
    }
    Outcome { ok: got == n, title: format!("Got {got} of {n} files"), text: lines.join("\n"), tray: false }
}

/// Pulls each released program that is not in the floor folder yet, the latest release of each job.
fn pull_programs(tools: &mut PdmTools<'_, '_>) -> Outcome {
    let name = "pull-programs";
    let Some(floor) = tools.floor_dir.as_ref().map(|d| d.display().to_string()) else {
        return Outcome::failed("Pull released programs: not done", "Pull released programs needs floor_dir in the agent settings. Ask the PDM admin to set it.");
    };
    let listed = match tools.workspace.server().cam_programs(None) {
        Ok(l) => l,
        Err(e) => return not_done(name, e.to_string()),
    };
    let mut latest: BTreeMap<String, CamProgram> = BTreeMap::new();
    for p in listed.into_iter().filter(|p| p.released()) {
        let newer = match latest.get(&p.job) {
            Some(old) => old.release_at < p.release_at,
            None => true,
        };
        if newer {
            latest.insert(p.job.clone(), p);
        }
    }
    let pulled = match pulled_status(tools.workspace) {
        Ok(v) => v,
        Err(e) => return not_done(name, e.to_string()),
    };
    let have: HashSet<String> = pulled.into_iter().map(|(p, _)| p.record).collect();
    let todo: Vec<CamProgram> = latest.into_values().filter(|p| !have.contains(&p.id)).collect();
    if todo.is_empty() {
        return Outcome::done("No new programs", format!("Every released program is in {floor} already."));
    }
    let n = todo.len();
    let mut lines = Vec::new();
    let mut pulled_count = 0;
    let mut sheets_listed: HashSet<String> = HashSet::new();
    for p in &todo {
        match call(tools, "pdm_cam_pull", json!({"record": p.id})) {
            Ok(v) => {
                pulled_count += 1;
                lines.extend(pull_lines(&v, &mut sheets_listed));
            }
            Err(why) => lines.push(format!("{}: {why}", p.file_name())),
        }
    }
    Outcome { ok: pulled_count == n, title: format!("Pulled {pulled_count} of {n} programs"), text: lines.join("\n"), tray: false }
}

/// The lines for one answer of `pdm_cam_pull`. The programs of one router job share a setup
/// sheet, so each sheet is named once per call (`sheets_listed` keeps the names already listed).
fn pull_lines(v: &Value, sheets_listed: &mut HashSet<String>) -> Vec<String> {
    let mut lines = vec![format!("{}: pulled", show(v, "file"))];
    if let Some(sheet) = v["setup_sheet"].as_str()
        && sheets_listed.insert(sheet.to_string())
    {
        lines.push(format!("{sheet}: setup sheet pulled"));
    }
    if let Some(note) = v["setup_sheet_note"].as_str() {
        lines.push(format!("{}: setup sheet: {note}", show(v, "file")));
    }
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_property_lines_follow_the_text() {
        let v = json!({"properties": ["Wrote the server's values into the design: material.", "Part number A-1 is another item's."]});
        assert_eq!(
            with_properties("Bracket.sc is checked out.".into(), &v),
            "Bracket.sc is checked out. Wrote the server's values into the design: material. Part number A-1 is another item's."
        );
        assert_eq!(with_properties("No lines.".into(), &json!({})), "No lines.");
    }

    #[test]
    fn the_reference_lines_follow_the_property_lines() {
        let v = json!({"properties": ["Part number A-1 is another item's."], "references": ["The agent added Parts/Pin.sc to the PDM first, because the design links it."]});
        assert_eq!(
            with_properties("Hinge.sc is in the PDM as version 1.".into(), &v),
            "Hinge.sc is in the PDM as version 1. Part number A-1 is another item's. The agent added Parts/Pin.sc to the PDM first, because the design links it."
        );
    }

    #[test]
    fn the_pull_lines_name_each_setup_sheet_once_and_each_note() {
        let mut listed = HashSet::new();
        let first =
            json!({"file": "Sheet 1 0b9e-1-mount.sbp", "setup_sheet": "Sheet 1 0b9e-setup.md"});
        assert_eq!(
            pull_lines(&first, &mut listed),
            vec![
                "Sheet 1 0b9e-1-mount.sbp: pulled",
                "Sheet 1 0b9e-setup.md: setup sheet pulled"
            ]
        );
        let second =
            json!({"file": "Sheet 1 0b9e-3-outside.sbp", "setup_sheet": "Sheet 1 0b9e-setup.md"});
        assert_eq!(
            pull_lines(&second, &mut listed),
            vec!["Sheet 1 0b9e-3-outside.sbp: pulled"]
        );
        let noted = json!({"file": "Sheet 2 7c1d-1-mount.sbp", "setup_sheet": null, "setup_sheet_note": "the setup sheet CAM/Nests/Panels/Sheet 2 7c1d-setup.md is not in the PDM, so only the program was pulled"});
        assert_eq!(
            pull_lines(&noted, &mut listed),
            vec![
                "Sheet 2 7c1d-1-mount.sbp: pulled",
                "Sheet 2 7c1d-1-mount.sbp: setup sheet: the setup sheet CAM/Nests/Panels/Sheet 2 7c1d-setup.md is not in the PDM, so only the program was pulled"
            ]
        );
        let plain = json!({"file": "Cube.sbp", "setup_sheet": null});
        assert_eq!(pull_lines(&plain, &mut listed), vec!["Cube.sbp: pulled"]);
    }

    #[test]
    fn only_the_file_actions_need_a_path() {
        assert!(needs_path("checkin"));
        assert!(needs_path("cam-post"));
        assert!(!needs_path("pull-programs"));
        assert!(!needs_path("checkin-all"));
        assert!(!needs_path("format-disk"));
    }

    #[test]
    fn a_checkout_nobody_reopens_says_it_can_be_changed() {
        let plain = json!({"checked_out": "Asm/Hinge.sc", "version": 3, "open_design": null});
        assert_eq!(checkout_text(&plain), "Asm/Hinge.sc is checked out to you at version 3. You can change it now.");
        let reopened = json!({"checked_out": "Asm/Hinge.sc", "version": 3, "open_design": "SolidCraft had the design open read-only."});
        assert_eq!(checkout_text(&reopened), "Asm/Hinge.sc is checked out to you at version 3. SolidCraft had the design open read-only.");
    }

    #[test]
    fn a_checkout_that_the_user_must_act_on_also_goes_to_the_tray() {
        let act = json!({"checked_out": "Asm/Hinge.sc", "version": 3, "open_design": "SolidCraft has the design open.", "open_design_action": true});
        let out = checkout_outcome(&act);
        assert!(out.ok && out.tray);
        assert_eq!(out.json()["tray"], true);
        let plain = json!({"checked_out": "Asm/Hinge.sc", "version": 3, "open_design": null, "open_design_action": false});
        assert!(!checkout_outcome(&plain).tray);
    }

    #[test]
    fn the_busy_text_names_the_file_only() {
        assert_eq!(doing("checkout", Some("Asm/Hinge.sc")), "checking out Hinge.sc");
        assert_eq!(doing("get", Some(r"C:\PDM\Asm\Hinge.sc")), "getting Hinge.sc");
        assert_eq!(doing("checkin-all", None), "checking in all changed files");
    }

    #[test]
    fn an_outcome_is_sent_as_json() {
        assert_eq!(Outcome::done("T", "x").json(), json!({"ok": true, "title": "T", "text": "x", "tray": false}));
        assert_eq!(Outcome::failed("F", "y").json()["ok"], false);
    }

    #[test]
    fn unknown_names_and_missing_files_are_refused_first() {
        let unknown = check("format-disk", None).unwrap_err();
        assert!(!unknown.ok && unknown.title == "Unknown action", "{unknown:?}");
        let missing = check("checkout", None).unwrap_err();
        assert_eq!(missing.title, "Check out: not done");
        assert!(missing.text.contains("needs a file"), "{missing:?}");
        assert!(check("pull-programs", None).is_ok());
    }
}
