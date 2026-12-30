//! The import of a folder: `pdm-agent import <folder> [--dry-run]`. It plans the import of each
//! file, and without `--dry-run` it adds the planned files in order and writes a report. With
//! `--dry-run` it changes nothing.
//!
//! The walk ([`walk`]) lists the files. Each file is checked by the agent that holds the record
//! ([`check_json`]), either the always-running agent over its pipe or this process with the
//! workspace it opened. Both give the same answer, so the plan does not depend on the path.

use crate::Failure;
use crate::daemon::{self, ActionError};
use crate::pipe::{self, ConnectError, Endpoint};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::workspace::{AddMode, Imported, Plan, Skip, Workspace, WorkspaceError, stops_run};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

/// The import's choices, in one place.
///
/// - The folder must be under the local root. The walk ([`super::walk`]) refuses a folder outside
///   the root, and a folder that goes through a link.
/// - Every file that is not skipped becomes its own item, designs and other files alike. The walk
///   lists the files, and the import adds each one (PR 4).
/// - The two rules of `Workspace::import_check` apply to each file. A file in the PDM with other
///   bytes is skipped and reported. A file in a project that is not on the server is refused.
pub mod rules {
    use super::Row;

    /// An import writes nothing into a design. The user can ask for it with `--design-writes on`
    pub const DESIGN_WRITES: bool = false;
    /// Every file was planned, and none was refused.
    pub const EXIT_DONE: u8 = 0;
    /// The run stopped early before the rest were planned.
    pub const EXIT_STOPPED: u8 = 1;
    /// A row is refused or failed.
    pub const EXIT_NOT_ALL: u8 = 2;

    /// The exit code of a run: [`EXIT_STOPPED`] when it stopped early, else [`EXIT_NOT_ALL`] when a
    /// row is refused, else [`EXIT_DONE`].
    pub fn exit_code(rows: &[Row], stopped: bool) -> u8 {
        if stopped {
            EXIT_STOPPED
        } else if rows.iter().any(|r| matches!(r.result.as_str(), "refuse" | "refused" | "failed")) {
            EXIT_NOT_ALL
        } else {
            EXIT_DONE
        }
    }
}

/// One row of the report: one file, or one walk entry that is not checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub path: String,
    pub result: String,
    pub reason: String,
    pub item: String,
    pub part_number: String,
    pub version: String,
    pub references: String,
    pub unresolved: String,
    pub seconds: String,
}

impl Row {
    fn new(path: &str, result: &str, reason: String) -> Row {
        Row { path: path.to_string(), result: result.to_string(), reason, ..Row::default() }
    }
}

/// What the walk found for one name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    /// A symbolic link or a junction. Its target is not followed.
    Link(String),
    /// Skipped, for this reason.
    Skipped(String),
    /// A file whose name the PDM refuses, for this reason.
    BadName(String),
}

/// One walk entry. `path` is the project path text, with `/`. A folder that is skipped or is a
/// link ends with `/`, and its contents are not listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub kind: EntryKind,
}

/// Whether `name` matches `pattern`. `*` matches any run of characters, `?` one character, and
/// case is not counted.
pub fn skip_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut ni) = (0, 0);
    // Where the last `*` was, and the name position it has matched up to.
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        // A `*` in the pattern is always a wildcard, even where the name has a `*`.
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Two project paths or names are the same, without case.
fn same_text(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Whether the typed names and the real names of a folder are the same, without case.
pub fn same_names(typed: &[String], real: &[String]) -> bool {
    typed.len() == real.len() && typed.iter().zip(real).all(|(t, r)| same_text(t, r))
}

/// The project path of `folder` under `root`, as its names, with the case of the folder on disk.
/// Refused when the folder is not under the root, or when the typed path goes through a link.
fn project_part(root: &Path, folder: &Path) -> Result<Vec<String>, String> {
    let not_under = || format!("{} is not under the local root {}", folder.display(), root.display());
    let abs_root = std::path::absolute(root).map_err(|_| not_under())?;
    let abs_folder = std::path::absolute(folder).map_err(|_| not_under())?;
    let rel = abs_folder.strip_prefix(&abs_root).map_err(|_| not_under())?;
    let mut typed = Vec::new();
    for part in rel.components() {
        match part {
            Component::Normal(n) => typed.push(n.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(not_under()),
        }
    }
    let real_root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    let real_folder = folder.canonicalize().map_err(|e| format!("{}: {e}", folder.display()))?;
    let below = real_folder.strip_prefix(&real_root).map_err(|_| not_under())?;
    // The real names carry the case of the folders on disk. A typed name that differs from them
    // (other than by case) means that a part of the typed path is a link.
    let mut real = Vec::new();
    for part in below.components() {
        if let Component::Normal(n) = part {
            real.push(n.to_string_lossy().into_owned());
        }
    }
    if !same_names(&typed, &real) {
        return Err(format!("{} is a link to {}. Import the real folder", folder.display(), shown(&real_folder)));
    }
    Ok(real)
}

/// The path as text for a message. A Windows `\\?\` prefix is removed, and `\\?\UNC\` becomes `\\`.
fn shown(p: &Path) -> String {
    let text = p.display().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text
    }
}

/// What the walk checks for each name.
struct Rules<'a> {
    fixed: &'a [String],
    skip: &'a [String],
    sidecars: &'a [String],
    is_lock: &'a dyn Fn(&Path) -> bool,
}

/// The files and folders of `folder`, in the walk's order: the files of a folder in name order,
/// then its folders in name order, each folder walked in the same way.
///
/// `folder` is a local folder under `root`. `skip` holds the skip patterns (see
/// [`skip_matches`]). `fixed` holds the project paths of the agent's own folders, which are always
/// skipped. `sidecar_suffixes` holds the suffixes of an export's sidecar files, which are skipped.
/// `is_lock` tells a program's lock file.
///
/// A link is never followed. `file_type()` does not follow a link, and `is_symlink()` is true for
/// a symlink and a junction on Windows. A cloud placeholder file is not a link there, so the walk
/// needs no Windows code. The folder's type is read with `is_dir()`, which reads the target's
/// type without listing it.
pub fn walk(
    root: &Path,
    folder: &Path,
    skip: &[String],
    fixed: &[String],
    sidecar_suffixes: &[String],
    is_lock: &dyn Fn(&Path) -> bool,
) -> Result<Vec<Entry>, String> {
    let names = project_part(root, folder)?;
    let rules = Rules { fixed, skip, sidecars: sidecar_suffixes, is_lock };
    let prefix = names.join("/");
    let lower = prefix.to_lowercase();
    if fixed.iter().any(|f| lower == f.to_lowercase() || lower.starts_with(&format!("{}/", f.to_lowercase()))) {
        return Err(format!("{} is the agent's own folder. The import does not take it", folder.display()));
    }
    let mut out = Vec::new();
    visit(folder, &prefix, &rules, &mut out)?;
    Ok(out)
}

/// Lists one folder into `out` (see [`walk`]).
fn visit(dir: &Path, prefix: &str, rules: &Rules, out: &mut Vec<Entry>) -> Result<(), String> {
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for item in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let item = item.map_err(|e| format!("{}: {e}", dir.display()))?;
        let local = item.path();
        let child = |name: &str| if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
        let Ok(name) = item.file_name().into_string() else {
            let path = child(&item.file_name().to_string_lossy());
            out.push(Entry { path, kind: EntryKind::BadName("the name is not text".into()) });
            continue;
        };
        let ft = item.file_type().map_err(|e| format!("{}: {e}", local.display()))?;
        // Only the target's type is read here (`is_dir` follows a link). Nothing inside it is listed.
        let folder_like = ft.is_dir() || (ft.is_symlink() && local.is_dir());
        if folder_like { folders.push((name, local, ft)) } else { files.push((name, local, ft)) }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    folders.sort_by(|a, b| a.0.cmp(&b.0));
    let child = |name: &str| if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
    for (name, local, ft) in files.into_iter().chain(folders) {
        let path = child(&name);
        if ft.is_symlink() {
            // A link to a folder ends with `/`, like a folder.
            let slash = if local.is_dir() { "/" } else { "" };
            let target = std::fs::read_link(&local).map(|t| t.display().to_string()).unwrap_or_else(|_| "an unknown target".into());
            out.push(Entry { path: format!("{path}{slash}"), kind: EntryKind::Link(target) });
            continue;
        }
        if ft.is_dir() {
            if let Some(entry) = skipped_name(&path, &name, rules, true) {
                out.push(entry);
            } else {
                visit(&local, &path, rules, out)?;
            }
            continue;
        }
        if let Some(entry) = skipped_name(&path, &name, rules, false) {
            out.push(entry);
            continue;
        }
        let lower = name.to_lowercase();
        if rules.sidecars.iter().any(|s| lower.ends_with(&s.to_lowercase())) {
            out.push(Entry { path, kind: EntryKind::Skipped("a sidecar file of an export".into()) });
        } else if (rules.is_lock)(&local) {
            out.push(Entry { path, kind: EntryKind::Skipped("a program's lock file".into()) });
        } else {
            match ProjectPath::new(&path) {
                Ok(_) => out.push(Entry { path, kind: EntryKind::File }),
                Err(why) => out.push(Entry { path, kind: EntryKind::BadName(why) }),
            }
        }
    }
    Ok(())
}

/// The skipped entry for a name that the agent's own folders or the skip list hold, else `None`.
/// A folder's entry ends with `/`.
fn skipped_name(path: &str, name: &str, rules: &Rules, folder: bool) -> Option<Entry> {
    let text = if folder { format!("{path}/") } else { path.to_string() };
    if rules.fixed.iter().any(|f| same_text(f, path)) {
        return Some(Entry { path: text, kind: EntryKind::Skipped("the agent's own folder".into()) });
    }
    rules
        .skip
        .iter()
        .find(|p| skip_matches(p, name))
        .map(|p| Entry { path: text, kind: EntryKind::Skipped(format!("on the skip list ({p})")) })
}

/// One file's check, as the driver reads it from [`check_json`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckRow {
    pub path: String,
    /// `add`, `skip` or `refuse`.
    pub plan: String,
    pub reason: String,
    pub item: String,
    pub version: Option<u64>,
    pub recorded: bool,
    /// The file is in the PDM with the same bytes (a skip of the same bytes, not of other bytes).
    pub same: bool,
    pub links: Vec<String>,
}

/// The order in which an import adds the files that it plans to add. A file comes after the files
/// of the import that it links, at every level. Each file comes once, a cycle is cut, and the
/// walk's order decides between the rest. The result holds indexes of `checks`, with plan `add`
/// only.
pub fn order(checks: &[CheckRow]) -> Vec<usize> {
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for (i, c) in checks.iter().enumerate().filter(|(_, c)| c.plan == "add") {
        index.entry(c.path.to_lowercase()).or_insert(i);
    }
    fn visit(i: usize, checks: &[CheckRow], index: &BTreeMap<String, usize>, seen: &mut [bool], out: &mut Vec<usize>) {
        if seen[i] {
            return;
        }
        seen[i] = true;
        for link in &checks[i].links {
            if let Some(&j) = index.get(&link.to_lowercase()) {
                visit(j, checks, index, seen, out);
            }
        }
        out.push(i);
    }
    let mut seen = vec![false; checks.len()];
    let mut out = Vec::new();
    for (i, c) in checks.iter().enumerate() {
        if c.plan == "add" {
            visit(i, checks, &index, &mut seen, &mut out);
        }
    }
    out
}

/// One file's check, with the driver's view of the answer.
enum Answer {
    Plan(CheckRow),
    /// The agent refused the file, for this reason. The run goes on.
    Refused(String),
    /// The agent could not check the file, or the run must stop. The run stops here.
    Stopped(String),
}

/// Reads one answer of the agent for `path`.
fn answer(path: &str, got: Result<Value, String>) -> Answer {
    let v = match got {
        Ok(v) => v,
        Err(text) => return Answer::Stopped(text),
    };
    let text = v["text"].as_str().unwrap_or("the PDM agent gave no reason").to_string();
    if v["busy"] == true {
        return Answer::Stopped("the PDM agent is busy with other work. Try the import again later".into());
    }
    if v["ok"] != true {
        return if v["stop"] == true { Answer::Stopped(text) } else { Answer::Refused(text) };
    }
    let plan = v["plan"].as_str().unwrap_or_default().to_string();
    if !matches!(plan.as_str(), "add" | "skip" | "refuse") {
        return Answer::Stopped(format!("the PDM agent gave no plan for {path}"));
    }
    let links = v["links"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    Answer::Plan(CheckRow {
        path: path.to_string(),
        plan,
        reason: v["reason"].as_str().unwrap_or_default().to_string(),
        item: v["item"].as_str().unwrap_or_default().to_string(),
        version: v["version"].as_u64(),
        recorded: v["recorded"] == true,
        same: v["same"] == true,
        links,
    })
}

/// The answer to one step for one file. `Err` means the agent could not be asked.
pub trait Doer {
    /// One step for one file: "check" in this PR. Err(text) means the agent could not be asked.
    fn call(&mut self, step: &str, path: &str, design_writes: bool) -> Result<Value, String>;
    /// Waits between two checks of a file whose add may still run. The default waits 5 seconds.
    fn pause(&mut self) {
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// The row of a file that was checked, before the order changes it.
fn row_of(c: &CheckRow) -> Row {
    let version = c.version.map(|v| v.to_string()).unwrap_or_default();
    Row {
        path: c.path.clone(),
        result: c.plan.clone(),
        reason: c.reason.clone(),
        item: c.item.clone(),
        version,
        ..Row::default()
    }
}

/// `prefix` and the plan's reason, with the reason in parentheses when there is one.
fn with_reason(prefix: &str, extra: &str) -> String {
    if extra.is_empty() { prefix.to_string() } else { format!("{prefix} ({extra})") }
}

/// One progress line for a checked file.
fn progress(n: usize, total: usize, result: &str, path: &str, reason: &str) {
    if reason.is_empty() {
        println!("[{n}/{total}] {result} {path}");
    } else {
        println!("[{n}/{total}] {result} {path} ({reason})");
    }
}

/// The plan of a run: the rows, the checks behind them and the row of each check.
pub struct Planned {
    pub rows: Vec<Row>,
    pub checks: Vec<CheckRow>,
    /// The row of each check, by index in `checks`.
    pub check_row: Vec<usize>,
    pub stopped: bool,
}

/// Checks each file of the walk, then the linked files outside the folder, and sets `add first`
/// on each file that an add of the run links. `say` prints a progress line for each check.
fn plan(entries: &[Entry], doer: &mut dyn Doer, say: bool) -> Planned {
    let total = entries.iter().filter(|e| e.kind == EntryKind::File).count();
    let mut rows: Vec<Row> = Vec::new();
    let mut checks: Vec<CheckRow> = Vec::new();
    // For each check, its row, and whether its file is outside the folder.
    let mut check_row: Vec<usize> = Vec::new();
    let mut outside: Vec<bool> = Vec::new();
    let mut checked = 0;
    let mut stopped = false;

    for e in entries {
        match &e.kind {
            EntryKind::Link(target) => rows.push(Row::new(&e.path, "refuse", format!("a link to {target}, not followed"))),
            EntryKind::BadName(why) => rows.push(Row::new(&e.path, "refuse", why.clone())),
            EntryKind::Skipped(why) => rows.push(Row::new(&e.path, "skip", why.clone())),
            EntryKind::File if stopped => rows.push(Row::new(&e.path, "not run", String::new())),
            EntryKind::File => match answer(&e.path, doer.call("check", &e.path, rules::DESIGN_WRITES)) {
                Answer::Plan(c) => {
                    checked += 1;
                    if say {
                        progress(checked, total, &c.plan, &c.path, &c.reason);
                    }
                    rows.push(row_of(&c));
                    check_row.push(rows.len() - 1);
                    outside.push(false);
                    checks.push(c);
                }
                Answer::Refused(text) => {
                    checked += 1;
                    if say {
                        progress(checked, total, "refuse", &e.path, &text);
                    }
                    rows.push(Row::new(&e.path, "refuse", text));
                }
                Answer::Stopped(text) => {
                    stopped = true;
                    rows.push(Row::new(&e.path, "not run", text));
                }
            },
        }
    }

    // The linked files that are not in the walk, at every level. Each is checked once.
    let mut seen: BTreeSet<String> = entries.iter().map(|e| e.path.trim_end_matches('/').to_lowercase()).collect();
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let mut discovered = 0;
    let mut scanned = 0;
    'outside: while !stopped {
        while scanned < checks.len() {
            for link in &checks[scanned].links {
                if seen.insert(link.to_lowercase()) {
                    queue.push_back((link.clone(), checks[scanned].path.clone()));
                    discovered += 1;
                }
            }
            scanned += 1;
        }
        let Some((path, linker)) = queue.pop_front() else { break };
        let prefix = format!("linked by {linker}, outside the import folder");
        match answer(&path, doer.call("check", &path, rules::DESIGN_WRITES)) {
            Answer::Plan(c) => {
                checked += 1;
                let reason = with_reason(&prefix, &c.reason);
                if say {
                    progress(checked, total + discovered, &c.plan, &c.path, &reason);
                }
                let mut row = row_of(&c);
                row.reason = reason;
                rows.push(row);
                check_row.push(rows.len() - 1);
                outside.push(true);
                checks.push(c);
            }
            Answer::Refused(text) => {
                checked += 1;
                let reason = with_reason(&prefix, &text);
                if say {
                    progress(checked, total + discovered, "refuse", &path, &reason);
                }
                rows.push(Row::new(&path, "refuse", reason));
            }
            Answer::Stopped(text) => {
                stopped = true;
                rows.push(Row::new(&path, "not run", with_reason(&prefix, &text)));
                // The files still waiting in the queue are not checked.
                for (waiting, waiting_linker) in queue.drain(..) {
                    rows.push(Row::new(&waiting, "not run", format!("linked by {waiting_linker}, outside the import folder")));
                }
                break 'outside;
            }
        }
    }

    // A file that an add of the import links is added first. The reason names the first file that
    // links it, in check order.
    for j in order(&checks) {
        let target = checks[j].path.to_lowercase();
        let linker = checks.iter().enumerate().find(|(i, c)| *i != j && c.plan == "add" && c.links.iter().any(|l| l.to_lowercase() == target));
        if let Some((_, c)) = linker {
            let row = &mut rows[check_row[j]];
            row.result = "add first".into();
            row.reason = if outside[j] {
                format!("linked by {}, outside the import folder", c.path)
            } else {
                format!("linked by {}", c.path)
            };
        }
    }
    Planned { rows, checks, check_row, stopped }
}

/// Plans the import of the walk's entries. The rows are the walk's rows in walk order, then the
/// linked files outside the folder. The bool says whether the run stopped early.
pub fn dry_run(entries: &[Entry], doer: &mut dyn Doer) -> (Vec<Row>, bool) {
    let planned = plan(entries, doer, true);
    (planned.rows, planned.stopped)
}

/// How many times an import checks a file again after its add was busy or failed. The checks are
/// 5 seconds apart (see [`Doer::pause`]).
const POLLS: u32 = 120;

/// The outcome of one add step, after the waits of the import.
enum Step {
    /// The agent's answer to the add.
    Answer(Value),
    /// A check after a long wait found the file in the PDM and recorded here: the check's answer.
    Waited(Value),
    /// The import gives up on the file, for this text.
    Failed(String),
    /// The agent says the run must stop (its answer, or the agent is gone), for this text.
    Stopped(String),
}

/// The text of an answer: its `text`, else its `reason`.
fn text_of(v: &Value) -> String {
    v["text"].as_str().or_else(|| v["reason"].as_str()).filter(|t| !t.is_empty()).unwrap_or("the PDM agent gave no reason").to_string()
}

/// One add step for `path`. When the agent is busy, or the call fails, the file is checked again
/// every 5 seconds, up to [`POLLS`] times. A check ends the wait when it finds the file in the PDM
/// with the same bytes and recorded here. A check that says the file still is to add makes one more
/// add call. The run stops when a check says so, when three checks in a row fail, or when a check
/// fails because the agent is not running.
fn add_step(doer: &mut dyn Doer, path: &str, design_writes: bool) -> Step {
    let got = doer.call("add", path, design_writes);
    let mut last = match got {
        Ok(v) if v["busy"] != true => return Step::Answer(v),
        Ok(v) => text_of(&v),
        Err(e) => e,
    };
    let mut errors = 0;
    for _ in 0..POLLS {
        doer.pause();
        let got = doer.call("check", path, rules::DESIGN_WRITES);
        errors = if got.is_err() { errors + 1 } else { 0 };
        match got {
            Err(e) if e.contains("not running") || errors >= 3 => return Step::Stopped(e),
            Err(e) => last = e,
            Ok(v) if v["busy"] == true => last = text_of(&v),
            Ok(v) if v["ok"] == true && v["plan"] == "skip" && v["same"] == true && v["recorded"] == true => return Step::Waited(v),
            Ok(v) if v["ok"] == true && v["plan"] == "add" => {
                return match doer.call("add", path, design_writes) {
                    Ok(v) if v["busy"] != true => Step::Answer(v),
                    Ok(v) => Step::Failed(text_of(&v)),
                    Err(e) => Step::Failed(e),
                };
            }
            Ok(v) if v["ok"] != true && v["stop"] == true => return Step::Stopped(text_of(&v)),
            Ok(v) if v["ok"] == true && v["plan"] == "skip" && v["same"] == true => last = text_of(&v),
            Ok(v) => return Step::Failed(text_of(&v)),
        }
    }
    Step::Failed(last)
}

/// The result word of an added file: `added first` for a row that the plan had as `add first`.
fn added_word(before: &str) -> &'static str {
    if before == "add first" { "added first" } else { "added" }
}

/// The columns that an add answer gives: the item, its part number, the version and the reference
/// counts.
fn fill(row: &mut Row, v: &Value) {
    row.item = v["item"].as_str().unwrap_or_default().to_string();
    row.part_number = v["part_number"].as_str().unwrap_or_default().to_string();
    row.version = v["version"].as_u64().map(|n| n.to_string()).unwrap_or_default();
    row.references = v["references"].as_u64().map(|n| n.to_string()).unwrap_or_default();
    row.unresolved = v["unresolved"].as_u64().map(|n| n.to_string()).unwrap_or_default();
}

/// The rows of a run, and which of them still wait for their step.
struct Run {
    rows: Vec<Row>,
    /// A row whose step (an add, or a record) is still to do.
    pending: Vec<bool>,
    printed: Vec<bool>,
}

impl Run {
    /// Prints a progress line for each row that has its result and was not printed before.
    fn show(&mut self) {
        let total = self.rows.len();
        for i in 0..total {
            if self.pending[i] || self.printed[i] {
                continue;
            }
            self.printed[i] = true;
            let row = &self.rows[i];
            let part = if row.part_number.is_empty() { String::new() } else { format!(" ({})", row.part_number) };
            println!("[{}/{}] {} {}{part}", i + 1, total, row.result, row.path);
        }
    }

    /// A file that an add of this run added, because the file links it. Its row gets `added as a
    /// link`, unless its result already starts with `added`, and it is not waited for. Else the
    /// run gets a row for it. A row the walk skipped gets the same result.
    fn link_added(&mut self, linker: &str, path: &str) {
        match self.rows.iter().position(|r| r.path.to_lowercase() == path.to_lowercase()) {
            Some(i) => {
                if !self.rows[i].result.starts_with("added") {
                    self.rows[i].result = "added as a link".into();
                    self.rows[i].reason = format!("added with {linker}");
                }
                self.pending[i] = false;
            }
            None => {
                self.rows.push(Row::new(path, "added as a link", format!("added with {linker}, outside the import folder")));
                self.pending.push(false);
                self.printed.push(false);
            }
        }
    }
}

/// Links the files that an add added first, as the answer names them (`added_links`). It is read
/// on a good answer and on a failed one.
fn link_answered(run: &mut Run, path: &str, v: &Value) {
    let linked: Vec<String> = v["added_links"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    for link in linked {
        run.link_added(path, &link);
    }
}

/// The import: plans the files as [`dry_run`] does, then adds each planned file in the order of
/// [`order`]. A file in the PDM with the same bytes and no record here is recorded, and it is
/// `skipped`. Nothing is added when the plan stopped. The bool says whether the run stopped early.
pub fn import(entries: &[Entry], doer: &mut dyn Doer, design_writes: bool) -> (Vec<Row>, bool) {
    let planned = plan(entries, doer, false);
    let mut stopped = planned.stopped;
    let check_row = planned.check_row;
    let checks = planned.checks;
    // The checks that need a call: the adds in order, then the records of files in the PDM.
    let mut steps: Vec<usize> = if stopped { Vec::new() } else { order(&checks) };
    for (i, c) in checks.iter().enumerate() {
        if c.plan == "skip" && c.same && !c.recorded && !steps.contains(&i) {
            steps.push(i);
        }
    }
    let mut run = Run { rows: planned.rows, pending: Vec::new(), printed: Vec::new() };
    run.pending = vec![false; run.rows.len()];
    for &i in &steps {
        run.pending[check_row[i]] = true;
    }
    for i in 0..run.rows.len() {
        if run.pending[i] {
            continue;
        }
        let word = match run.rows[i].result.as_str() {
            "refuse" => "refused",
            "skip" => "skipped",
            "add" | "add first" => "not run",
            other => other,
        }
        .to_string();
        run.rows[i].result = word;
    }
    run.printed = vec![false; run.rows.len()];
    run.show();

    for i in steps {
        let r = check_row[i];
        if !run.pending[r] {
            continue;
        }
        run.pending[r] = false;
        if stopped {
            run.rows[r].result = "not run".into();
            continue;
        }
        let path = run.rows[r].path.clone();
        let before = run.rows[r].result.clone();
        let started = Instant::now();
        let outcome = add_step(doer, &path, design_writes);
        run.rows[r].seconds = format!("{:.2}", started.elapsed().as_secs_f64());
        match outcome {
            Step::Waited(v) => {
                fill(&mut run.rows[r], &v);
                if before == "skip" {
                    run.rows[r].result = "skipped".into();
                    run.rows[r].reason = "recorded after a long wait".into();
                } else {
                    run.rows[r].result = added_word(&before).into();
                    run.rows[r].reason = "the agent added it after a long wait".into();
                }
            }
            Step::Failed(text) => {
                run.rows[r].result = "failed".into();
                run.rows[r].reason = text;
            }
            Step::Stopped(text) => {
                run.rows[r].result = "failed".into();
                run.rows[r].reason = text;
                stopped = true;
            }
            Step::Answer(v) if v["ok"] != true => {
                run.rows[r].result = "failed".into();
                run.rows[r].reason = text_of(&v);
                stopped |= v["stop"] == true;
                link_answered(&mut run, &path, &v);
            }
            Step::Answer(v) => {
                let result = v["result"].as_str().unwrap_or_default().to_string();
                match result.as_str() {
                    "added" => {
                        run.rows[r].result = added_word(&before).into();
                        fill(&mut run.rows[r], &v);
                        // The plan's reason (for example `linked by`) stays, with the answer's notes.
                        let notes = v["reason"].as_str().unwrap_or_default();
                        if !notes.is_empty() {
                            let plan_reason = run.rows[r].reason.clone();
                            run.rows[r].reason = if plan_reason.is_empty() { notes.to_string() } else { format!("{plan_reason} ({notes})") };
                        }
                        link_answered(&mut run, &path, &v);
                    }
                    "skipped" | "refused" => {
                        run.rows[r].result = result.clone();
                        fill(&mut run.rows[r], &v);
                        run.rows[r].reason = v["reason"].as_str().unwrap_or_default().to_string();
                    }
                    _ => {
                        run.rows[r].result = "failed".into();
                        run.rows[r].reason = format!("the PDM agent gave no result for {path}");
                    }
                }
            }
        }
        run.show();
    }
    // A row still waiting after a stop is not run.
    for i in 0..run.rows.len() {
        if run.pending[i] {
            run.pending[i] = false;
            run.rows[i].result = "not run".into();
        }
    }
    run.show();
    (run.rows, stopped)
}

/// The JSON of one check, for the driver. `ws` changes nothing.
pub fn check_json(ws: &Workspace, path: &str) -> Value {
    let p = match ProjectPath::new(path) {
        Ok(p) => p,
        Err(text) => return json!({ "ok": false, "stop": false, "text": text }),
    };
    match ws.import_check(&p) {
        Err(e) => json!({ "ok": false, "stop": stops_run(&e), "text": e.to_string() }),
        Ok(c) => {
            let recorded = ws.state().get(&p).is_some();
            let links: Vec<String> = c.links.iter().map(ToString::to_string).collect();
            let same = matches!(c.plan, Plan::Skip(Skip::Same { .. }));
            let (plan, reason, item, version) = match &c.plan {
                Plan::Add => ("add", String::new(), String::new(), Value::Null),
                Plan::Skip(Skip::Same { item, number, .. }) => ("skip", format!("in the PDM as version {number}"), item.clone(), json!(number)),
                Plan::Skip(Skip::OtherBytes { item, number }) => {
                    ("skip", format!("in the PDM with other bytes (version {number})"), item.clone(), json!(number))
                }
                Plan::Refuse(text) => ("refuse", text.clone(), String::new(), Value::Null),
            };
            json!({
                "ok": true,
                "path": p.to_string(),
                "plan": plan,
                "reason": reason,
                "item": item,
                "version": version,
                "recorded": recorded,
                "same": same,
                "links": links,
            })
        }
    }
}

/// The part number of an item on the server, or empty.
fn part_number_of(ws: &Workspace, item: &str) -> String {
    ws.server().item_fields(item).ok().and_then(|f| f.part_number).unwrap_or_default()
}

/// One file's import, as the agent answers the `add` step. With `design_writes` false, nothing is
/// written into the design. The answer names what was done (see [`import`]).
pub fn import_json(ws: &mut Workspace, path: &str, design_writes: bool) -> Value {
    let p = match ProjectPath::new(path) {
        Ok(p) => p,
        Err(text) => return json!({ "ok": false, "stop": false, "text": text }),
    };
    match ws.import_file(&p, AddMode { design_writes }) {
        Err(e) => {
            // An add that failed after it added its links names them, so the driver links them too.
            let added_links: Vec<String> = match &e {
                WorkspaceError::AfterAdding { added, .. } => added.iter().map(ToString::to_string).collect(),
                _ => Vec::new(),
            };
            json!({ "ok": false, "stop": stops_run(&e), "text": e.to_string(), "added_links": added_links })
        }
        Ok(Imported::Added(added)) => {
            let mut parts = added.properties.lines();
            parts.extend(added.references.lines());
            parts.extend(ws.take_warnings());
            let item = added.item.id.clone();
            json!({
                "ok": true,
                "path": p.to_string(),
                "result": "added",
                "reason": parts.join(" "),
                "item": item,
                "part_number": part_number_of(ws, &item),
                "version": 1,
                "references": added.references.sent,
                "unresolved": added.references.unresolved.len(),
                "added_links": added.references.added.iter().map(ToString::to_string).collect::<Vec<_>>(),
            })
        }
        Ok(Imported::Recorded { item, number }) => json!({
            "ok": true,
            "path": p.to_string(),
            "result": "skipped",
            "reason": format!("in the PDM with the same bytes. This computer records it now as version {number}"),
            "item": item,
            "part_number": part_number_of(ws, &item),
            "version": number,
        }),
        Ok(Imported::Skipped(why)) => json!({ "ok": true, "path": p.to_string(), "result": "skipped", "reason": why }),
        Ok(Imported::Refused(why)) => json!({ "ok": true, "path": p.to_string(), "result": "refused", "reason": why }),
    }
}

/// One step as the worker of the always-running agent runs it: `check` plans the file, and `add`
/// imports it (see [`import_json`]).
pub fn serve(ws: &mut Workspace, step: &str, path: &str, design_writes: bool) -> Value {
    match step {
        "check" => check_json(ws, path),
        "add" => import_json(ws, path, design_writes),
        other => json!({ "ok": false, "stop": true, "text": format!("unknown import step {other}") }),
    }
}

/// The steps go to the always-running agent over its pipe.
pub struct PipeDoer<'a> {
    pub ep: &'a Endpoint,
}

impl Doer for PipeDoer<'_> {
    fn call(&mut self, step: &str, path: &str, design_writes: bool) -> Result<Value, String> {
        daemon::import_step(self.ep, step, path, design_writes).map_err(|e| match e {
            ActionError::NotRunning => "the PDM agent is not running".to_string(),
            ActionError::Failed(text) => text,
        })
    }
}

/// The steps run on a workspace that this process opened, when no agent is running.
pub struct LocalDoer<'a, 'w> {
    pub ws: &'a mut Workspace<'w>,
}

impl Doer for LocalDoer<'_, '_> {
    fn call(&mut self, step: &str, path: &str, design_writes: bool) -> Result<Value, String> {
        Ok(serve(self.ws, step, path, design_writes))
    }
}

/// The report's header line.
const HEADER: &str = "path\tresult\treason\titem\tpart_number\tversion\treferences\tunresolved\tseconds";

/// Writes the rows as TSV. A tab, a carriage return or a new line in a field becomes a space.
pub fn write_report(rows: &[Row], file: &Path) -> io::Result<()> {
    let clean = |s: &str| s.chars().map(|c| if matches!(c, '\t' | '\r' | '\n') { ' ' } else { c }).collect::<String>();
    let mut out = String::new();
    out.push_str(HEADER);
    out.push('\n');
    for r in rows {
        let fields = [&r.path, &r.result, &r.reason, &r.item, &r.part_number, &r.version, &r.references, &r.unresolved, &r.seconds];
        let line: Vec<String> = fields.iter().map(|f| clean(f.as_str())).collect();
        out.push_str(&line.join("\t"));
        out.push('\n');
    }
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, out)
}

/// The summary line: the rows, what each would do, and the rows not run when the run stopped.
fn summary(rows: &[Row], stopped: bool) -> String {
    let count = |words: &[&str]| rows.iter().filter(|r| words.contains(&r.result.as_str())).count();
    let not_run = if stopped { format!(", {} not run", count(&["not run"])) } else { String::new() };
    format!(
        "{} paths: {} to add, {} to skip, {} refused{not_run}.",
        rows.len(),
        count(&["add", "add first"]),
        count(&["skip"]),
        count(&["refuse"])
    )
}

/// The summary line of an import: the rows, what was done to them, and the rows not run.
fn import_summary(rows: &[Row], stopped: bool) -> String {
    let count = |words: &[&str]| rows.iter().filter(|r| words.contains(&r.result.as_str())).count();
    let not_run = if stopped { format!(", {} not run", count(&["not run"])) } else { String::new() };
    format!(
        "{} paths: {} added, {} skipped, {} refused, {} failed{not_run}.",
        rows.len(),
        count(&["added", "added first", "added as a link"]),
        count(&["skipped"]),
        count(&["refused"]),
        count(&["failed"]),
    )
}

/// The top folders whose project is not on the PDM server, with the number of files refused in
/// each, in the order they first appear.
fn no_project(rows: &[Row]) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for r in rows.iter().filter(|r| r.result == "refuse" && r.reason.contains("is not on the PDM server, so")) {
        let Some((top, _)) = r.path.split_once('/') else { continue };
        match out.iter_mut().find(|(t, _)| t == top) {
            Some(entry) => entry.1 += 1,
            None => out.push((top.to_string(), 1)),
        }
    }
    out
}

/// The report of a run that has no `--report`: a file in the agent's data folder, named by the
/// time of the run (UTC).
fn default_report(ep: &Endpoint) -> io::Result<PathBuf> {
    let dir = ep.data_dir.join("imports");
    std::fs::create_dir_all(&dir)?;
    // The clock text is `2026-11-24T17:15:26Z`.
    let stamp = pdm_agent_core::lock::utc_now();
    let name = format!("import-{}-{}.tsv", stamp[..10].replace('-', ""), stamp[11..19].replace(':', ""));
    Ok(dir.join(name))
}

/// Whether the always-running agent answers on this computer.
fn agent_running(ep: &Endpoint) -> Result<bool, Failure> {
    match pipe::connect(ep, Duration::from_secs(5)) {
        Ok(_) => Ok(true),
        Err(ConnectError::NotRunning) => Ok(false),
        Err(ConnectError::Io(e)) => Err(Failure::Other(format!("the PDM agent's pipe: {e}"))),
    }
}

/// Whether two paths name the same folder. Two paths that canonicalize name the same folder when
/// their real paths are equal. When one does not canonicalize, the paths must be equal as text.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// The running agent must work in `root`. Its paths are project paths in its own local root, so a
/// check in another root would act on other files. Nothing is checked when the roots differ, or
/// when the agent's root cannot be read.
fn check_agent_root(ep: &Endpoint, root: &Path) -> Result<(), Failure> {
    let status = daemon::control(ep, "status")
        .map_err(|why| Failure::Other(format!("the running PDM agent's status cannot be read ({why}). Nothing was checked")))?;
    let agent_root = status["root"].as_str().filter(|r| !r.is_empty()).ok_or_else(|| {
        Failure::Other("the running PDM agent's status gives no local root. Nothing was checked".into())
    })?;
    if same_folder(Path::new(agent_root), root) {
        return Ok(());
    }
    Err(Failure::Other(format!(
        "the running PDM agent works in {agent_root}, not in {}. Import a folder of the agent's local root, or stop the agent first",
        root.display()
    )))
}

/// The local folder of the command's `<folder>`: an absolute path, or a project path under the
/// local root (`.` is the root itself).
fn folder_of(root: &Path, text: &str) -> Result<PathBuf, Failure> {
    if Path::new(text).is_absolute() {
        return Ok(PathBuf::from(text));
    }
    if text.is_empty() || text == "." {
        return Ok(root.to_path_buf());
    }
    let project = ProjectPath::new(text).map_err(Failure::Other)?;
    Ok(project.to_local(root))
}

/// `pdm-agent [...] import <folder> [--dry-run] [--report <file>] [--design-writes on|off]`. `rest`
/// holds the arguments after `import`. With `--dry-run` the command changes nothing. Else it adds
/// the files of the folder (see [`import`]).
pub fn cli(config: &AgentConfig, root: &Path, dev_server: Option<PathBuf>, rest: &[String]) -> Result<(), Failure> {
    let mut args = rest.to_vec();
    let report = crate::take_option(&mut args, "--report").map_err(|()| Failure::Usage)?.map(PathBuf::from);
    let design_writes = match crate::take_option(&mut args, "--design-writes").map_err(|()| Failure::Usage)?.as_deref() {
        None => rules::DESIGN_WRITES,
        Some("on") => true,
        Some("off") => false,
        Some(_) => return Err(Failure::Usage),
    };
    let dry = args.iter().any(|a| a == "--dry-run");
    args.retain(|a| a != "--dry-run");
    if args.len() != 1 {
        return Err(Failure::Usage);
    }
    let folder = folder_of(root, &args[0])?;

    let reg = crate::registry(config);
    let locks = reg.lock_conventions();
    let is_lock = |p: &Path| locks.iter().any(|c| c.document_for(p).is_some());
    let sidecars: Vec<String> = reg.sidecars().into_iter().map(|s| s.suffix).collect();
    let mut fixed = vec![pdm_agent_core::store::STATE_DIR.to_string()];
    if let Some(dir) = &config.cam_jobs_dir {
        fixed.push(ProjectPath::new(dir).map_err(|e| Failure::Other(format!("cam_jobs_dir: {e}")))?.to_string());
    }
    let entries = walk(root, &folder, &config.import_skip, &fixed, &sidecars, &is_lock).map_err(Failure::Other)?;

    let ep = pipe::Endpoint::from_env().map_err(|e| Failure::Other(format!("the PDM agent's data folder: {e}")))?;
    let run = |doer: &mut dyn Doer| if dry { dry_run(&entries, doer) } else { import(&entries, doer, design_writes) };
    let running = agent_running(&ep)?;
    if running {
        check_agent_root(&ep, root)?;
    }
    let (rows, stopped) = if running {
        run(&mut PipeDoer { ep: &ep })
    } else {
        // The same set-up as the other commands, so that both doers decide the same way. Renewal
        // and the CAM and floor work are not run here.
        let (server, holder) = crate::pdm::server_for(config, dev_server)?;
        let mut ws = Workspace::open(root, server.as_ref(), holder).map_err(|e| Failure::Other(e.to_string()))?;
        crate::pdm::set_up(&mut ws, config);
        run(&mut LocalDoer { ws: &mut ws })
    };

    let file = match report {
        Some(file) => file,
        None => default_report(&ep).map_err(|e| Failure::Other(format!("the import's report folder: {e}")))?,
    };
    write_report(&rows, &file).map_err(|e| Failure::Other(format!("{}: {e}", file.display())))?;
    println!("{}", if dry { summary(&rows, stopped) } else { import_summary(&rows, stopped) });
    for (top, k) in no_project(&rows) {
        println!("No project {top} on the PDM server: {k} files refused. Projects are made in the portal first.");
    }
    println!("Report: {}", file.display());
    io::stdout().flush().ok();
    match rules::exit_code(&rows, stopped) {
        rules::EXIT_DONE => Ok(()),
        code => Err(Failure::Exit(code)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use pdm_agent_core::server::BomType;
    use super::*;
    use pdm_agent_core::server::MemoryServer;
    use std::sync::Arc;

    fn file(path: &str, kind: EntryKind) -> Entry {
        Entry { path: path.into(), kind }
    }

    /// The entries as `path => kind`, for an exact comparison.
    fn shape(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| {
                let kind = match &e.kind {
                    EntryKind::File => "file".to_string(),
                    EntryKind::Link(t) => format!("link to {t}"),
                    EntryKind::Skipped(why) => format!("skipped: {why}"),
                    EntryKind::BadName(_) => "bad name".to_string(),
                };
                format!("{} => {kind}", e.path)
            })
            .collect()
    }

    #[test]
    fn same_folder_compares_real_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("other")).unwrap();
        assert!(same_folder(&dir.path().join("sub/.."), dir.path()));
        assert!(!same_folder(&dir.path().join("sub"), &dir.path().join("other")));
        // Paths that do not exist are compared as text.
        assert!(same_folder(&dir.path().join("missing"), &dir.path().join("missing")));
        assert!(!same_folder(&dir.path().join("missing"), &dir.path().join("other-missing")));
    }

    #[cfg(unix)]
    #[test]
    fn same_folder_follows_a_symlink_to_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("alias")).unwrap();
        assert!(same_folder(&dir.path().join("alias"), &dir.path().join("real")));
    }

    fn no_lock(_: &Path) -> bool {
        false
    }

    fn defaults() -> Vec<String> {
        ["*.bak", "~$*", ".*", "Thumbs.db", "desktop.ini"].iter().map(|p| p.to_string()).collect()
    }

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let f = root.join(rel);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, bytes).unwrap();
    }

    fn check(path: &str, plan: &str, links: &[&str]) -> CheckRow {
        CheckRow { path: path.into(), plan: plan.into(), links: links.iter().map(|l| l.to_string()).collect(), ..CheckRow::default() }
    }

    #[test]
    fn each_default_pattern_skips_its_names() {
        for (pattern, name) in [("*.bak", "old.bak"), ("~$*", "~$Plate.sc"), (".*", ".git"), ("Thumbs.db", "Thumbs.db"), ("desktop.ini", "desktop.ini")] {
            assert!(skip_matches(pattern, name), "{pattern} / {name}");
        }
        for pattern in defaults() {
            assert!(!skip_matches(&pattern, "Plate.sc"), "{pattern} matched Plate.sc");
        }
    }

    #[test]
    fn a_star_in_the_pattern_is_a_wildcard_even_where_the_name_has_a_star() {
        assert!(skip_matches("~$*", "~$*x"));
        assert!(skip_matches("a*b", "a*xb"));
        assert!(skip_matches("*", "*"));
        assert!(!skip_matches("a*b", "a*x"));
    }

    #[test]
    fn a_windows_prefix_is_not_shown_in_a_message() {
        assert_eq!(shown(Path::new(r"\\?\C:\Lib\far.txt")), r"C:\Lib\far.txt");
        assert_eq!(shown(Path::new(r"\\?\UNC\srv\share\a.txt")), r"\\srv\share\a.txt");
        assert_eq!(shown(Path::new("/home/a.txt")), "/home/a.txt");
    }

    #[test]
    fn a_busy_agent_stops_the_run() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut doer = fake(vec![("P/a.sc", Ok(json!({"ok": false, "busy": true, "stop": false, "text": "still busy"})))]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(stopped);
        assert_eq!(rows[0].result, "not run");
        assert_eq!(rows[0].reason, "the PDM agent is busy with other work. Try the import again later");
        assert_eq!(rows[1].result, "not run");
        assert_eq!(doer.calls, vec!["P/a.sc"]);
    }

    #[test]
    fn a_stop_outside_the_folder_gives_each_queued_file_a_not_run_row() {
        let entries = vec![entry("P/asm.lk")];
        let mut doer = fake(vec![
            ("P/asm.lk", Ok(plan_json("add", "", &["Lib/bolt.lk", "Lib/nut.lk"]))),
            ("Lib/bolt.lk", Ok(json!({"ok": false, "stop": true, "text": "signed out"}))),
        ]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(stopped);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].path, "Lib/bolt.lk");
        assert_eq!(rows[1].result, "not run");
        assert_eq!(rows[2].path, "Lib/nut.lk");
        assert_eq!(rows[2].result, "not run");
        assert_eq!(rows[2].reason, "linked by P/asm.lk, outside the import folder");
        assert_eq!(doer.calls, vec!["P/asm.lk", "Lib/bolt.lk"]);
    }

    #[test]
    fn the_matcher_ignores_case_and_reads_question_marks() {
        assert!(skip_matches("*.bak", "OLD.BAK"));
        assert!(skip_matches("thumbs.db", "Thumbs.DB"));
        assert!(skip_matches("a?c", "abc"));
        assert!(!skip_matches("a?c", "ac"));
        assert!(!skip_matches("*.bak", "bak"));
        assert!(!skip_matches("~$*", "Plate~$"));
        assert!(!skip_matches(".*", "a.b"));
    }

    #[test]
    fn the_walk_lists_files_then_folders_in_name_order_and_skips_what_it_should() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "Proj/b.sc", b"b");
        write(root.path(), "Proj/a.sc", b"a");
        write(root.path(), "Proj/old.bak", b"x");
        write(root.path(), "Proj/Thumbs.db", b"x");
        write(root.path(), "Proj/.hidden", b"x");
        write(root.path(), "Proj/lock.sc~lock", b"x");
        write(root.path(), "Proj/export.sc.sidecar", b"x");
        write(root.path(), "Proj/CAM/job.sc", b"x");
        write(root.path(), "Proj/sub/c.sc", b"c");
        write(root.path(), "Proj/Old.Sub/d.sc", b"d");
        let is_lock = |p: &Path| p.to_string_lossy().ends_with(".sc~lock");
        let fixed = vec!["Proj/CAM".to_string()];
        let sidecars = vec![".sidecar".to_string()];
        let entries = walk(root.path(), &root.path().join("Proj"), &defaults(), &fixed, &sidecars, &is_lock).unwrap();
        assert_eq!(
            shape(&entries),
            vec![
                "Proj/.hidden => skipped: on the skip list (.*)",
                "Proj/Thumbs.db => skipped: on the skip list (Thumbs.db)",
                "Proj/a.sc => file",
                "Proj/b.sc => file",
                "Proj/export.sc.sidecar => skipped: a sidecar file of an export",
                "Proj/lock.sc~lock => skipped: a program's lock file",
                "Proj/old.bak => skipped: on the skip list (*.bak)",
                "Proj/CAM/ => skipped: the agent's own folder",
                "Proj/Old.Sub/d.sc => file",
                "Proj/sub/c.sc => file",
            ]
        );
    }

    // A trailing dot is a bad name here. Windows drops the dot from a file name, so this is Linux only.
    #[cfg(unix)]
    #[test]
    fn a_bad_name_is_refused_and_a_lock_file_is_skipped_without_a_default_list() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "Proj/bad.", b"x");
        write(root.path(), "Proj/ok.sc", b"x");
        let entries = walk(root.path(), &root.path().join("Proj"), &[], &[], &[], &no_lock).unwrap();
        assert!(matches!(entries[0].kind, EntryKind::BadName(_)), "{entries:?}");
        assert_eq!(entries[1], file("Proj/ok.sc", EntryKind::File));
    }

    #[test]
    fn a_folder_name_is_the_same_without_case() {
        assert!(same_names(&["proj".to_string()], &["Proj".to_string()]));
        assert!(!same_names(&["proj".to_string()], &["Other".to_string()]));
        assert!(!same_names(&["a".to_string(), "b".to_string()], &["a".to_string()]));
    }

    #[test]
    fn the_folder_argument_inside_an_agent_folder_is_refused() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "Proj/CAM/job/a.sc", b"a");
        write(root.path(), ".pdm-agent/state.json", b"{}");
        let fixed = vec!["Proj/CAM".to_string(), ".pdm-agent".to_string()];
        for folder in ["Proj/CAM", "Proj/CAM/job", ".pdm-agent"] {
            let err = walk(root.path(), &root.path().join(folder), &[], &fixed, &[], &no_lock).unwrap_err();
            assert!(err.contains("is the agent's own folder"), "{folder}: {err}");
        }
        assert!(walk(root.path(), &root.path().join("Proj"), &[], &fixed, &[], &no_lock).is_ok());
    }

    #[test]
    fn the_folder_is_refused_when_it_is_outside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let err = walk(root.path(), other.path(), &[], &[], &[], &no_lock).unwrap_err();
        assert!(err.contains("is not under the local root"), "{err}");
    }

    #[test]
    fn the_local_root_itself_is_allowed() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "Proj/a.sc", b"a");
        write(root.path(), "loose.sc", b"l");
        let entries = walk(root.path(), root.path(), &[], &[], &[], &no_lock).unwrap();
        assert_eq!(shape(&entries), vec!["loose.sc => file".to_string(), "Proj/a.sc => file".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_listed_and_never_followed() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "Proj/real/a.sc", b"a");
        write(root.path(), "Proj/real.sc", b"r");
        std::os::unix::fs::symlink(root.path().join("Proj/real.sc"), root.path().join("Proj/file-link.sc")).unwrap();
        std::os::unix::fs::symlink(root.path().join("Proj/real"), root.path().join("Proj/folder-link")).unwrap();
        let entries = walk(root.path(), &root.path().join("Proj"), &[], &[], &[], &no_lock).unwrap();
        let got: Vec<(String, bool)> = entries.iter().map(|e| (e.path.clone(), matches!(e.kind, EntryKind::Link(_)))).collect();
        assert!(got.contains(&("Proj/file-link.sc".to_string(), true)), "{got:?}");
        assert!(got.contains(&("Proj/folder-link/".to_string(), true)), "{got:?}");
        assert!(!entries.iter().any(|e| e.path != "Proj/folder-link/" && e.path.starts_with("Proj/folder-link/")), "{got:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_argument_through_a_link_is_refused() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), "real/a.sc", b"a");
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("alias")).unwrap();
        let err = walk(root.path(), &root.path().join("alias"), &[], &[], &[], &no_lock).unwrap_err();
        assert!(err.contains("is a link to") && err.contains("Import the real folder"), "{err}");
    }

    #[test]
    fn order_puts_the_linked_files_first_at_every_level() {
        let checks = vec![
            check("P/asm.lk", "add", &["P/mid.lk"]),
            check("P/mid.lk", "add", &["P/bolt.lk"]),
            check("P/bolt.lk", "add", &[]),
            check("P/other.lk", "add", &[]),
        ];
        let names: Vec<&str> = order(&checks).into_iter().map(|i| checks[i].path.as_str()).collect();
        assert_eq!(names, vec!["P/bolt.lk", "P/mid.lk", "P/asm.lk", "P/other.lk"]);
    }

    #[test]
    fn order_cuts_a_cycle_and_lists_each_file_once() {
        let checks = vec![check("P/a.lk", "add", &["P/b.lk"]), check("P/b.lk", "add", &["P/a.lk"]), check("P/skip.lk", "skip", &["P/a.lk"])];
        let names: Vec<&str> = order(&checks).into_iter().map(|i| checks[i].path.as_str()).collect();
        assert_eq!(names, vec!["P/b.lk", "P/a.lk"]);
    }

    /// A driver's fake agent: answers each file from a table, and records the calls.
    struct Fake {
        answers: BTreeMap<String, Result<Value, String>>,
        calls: Vec<String>,
    }

    impl Doer for Fake {
        fn call(&mut self, step: &str, path: &str, _design_writes: bool) -> Result<Value, String> {
            assert_eq!(step, "check");
            self.calls.push(path.to_string());
            self.answers.get(path).cloned().unwrap_or_else(|| Ok(plan_json("add", "", &[])))
        }
    }

    fn plan_json(plan: &str, reason: &str, links: &[&str]) -> Value {
        json!({ "ok": true, "plan": plan, "reason": reason, "item": "", "version": null, "recorded": false, "links": links })
    }

    fn fake(list: Vec<(&str, Result<Value, String>)>) -> Fake {
        Fake { answers: list.into_iter().map(|(p, a)| (p.to_string(), a)).collect(), calls: Vec::new() }
    }

    fn entry(path: &str) -> Entry {
        file(path, EntryKind::File)
    }

    #[test]
    fn dry_run_gives_each_result_and_keeps_the_walk_order() {
        let entries = vec![
            file("P/a.sc", EntryKind::File),
            file("P/b.sc", EntryKind::Skipped("on the skip list (*.bak)".into())),
            file("P/c.sc", EntryKind::Link("x".into())),
            file("P/d.sc", EntryKind::File),
            file("P/e.sc", EntryKind::File),
        ];
        let mut doer = fake(vec![
            ("P/a.sc", Ok(plan_json("add", "", &[]))),
            ("P/d.sc", Ok(plan_json("skip", "in the PDM as version 2", &[]))),
            ("P/e.sc", Ok(json!({"ok": false, "stop": false, "text": "bad file"}))),
        ]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(!stopped);
        let got: Vec<(&str, &str)> = rows.iter().map(|r| (r.path.as_str(), r.result.as_str())).collect();
        assert_eq!(got, vec![("P/a.sc", "add"), ("P/b.sc", "skip"), ("P/c.sc", "refuse"), ("P/d.sc", "skip"), ("P/e.sc", "refuse")]);
        assert_eq!(rows[4].reason, "bad file");
        assert_eq!(doer.calls, vec!["P/a.sc", "P/d.sc", "P/e.sc"]);
    }

    #[test]
    fn a_stop_leaves_the_rest_not_run_and_gives_the_stop_text() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc"), entry("P/c.sc")];
        let mut doer = fake(vec![("P/b.sc", Ok(json!({"ok": false, "stop": true, "text": "the server cannot be reached"})))]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(stopped);
        let got: Vec<(&str, &str, &str)> = rows.iter().map(|r| (r.path.as_str(), r.result.as_str(), r.reason.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("P/a.sc", "add", ""),
                ("P/b.sc", "not run", "the server cannot be reached"),
                ("P/c.sc", "not run", ""),
            ]
        );
        assert_eq!(doer.calls, vec!["P/a.sc", "P/b.sc"]);
    }

    #[test]
    fn a_call_that_fails_stops_the_run() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut doer = fake(vec![("P/a.sc", Err("the pipe broke".into()))]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(stopped);
        assert_eq!(rows[0].result, "not run");
        assert_eq!(rows[0].reason, "the pipe broke");
        assert_eq!(rows[1].result, "not run");
    }

    #[test]
    fn a_refusal_that_does_not_stop_the_run_goes_on() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut doer = fake(vec![("P/a.sc", Ok(json!({"ok": false, "stop": false, "text": "one file"})))]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(!stopped);
        assert_eq!(rows[0].result, "refuse");
        assert_eq!(rows[1].result, "add");
    }

    #[test]
    fn a_linked_file_outside_the_folder_gets_a_row_and_add_first() {
        let entries = vec![entry("P/asm.lk")];
        let mut doer = fake(vec![
            ("P/asm.lk", Ok(plan_json("add", "", &["Lib/bolt.lk"]))),
            ("Lib/bolt.lk", Ok(plan_json("add", "", &["Lib/nut.lk"]))),
            ("Lib/nut.lk", Ok(plan_json("skip", "in the PDM as version 1", &[]))),
        ]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(!stopped);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].result, "add");
        assert_eq!(rows[1].path, "Lib/bolt.lk");
        assert_eq!(rows[1].result, "add first");
        assert_eq!(rows[1].reason, "linked by P/asm.lk, outside the import folder");
        assert_eq!(rows[2].path, "Lib/nut.lk");
        assert_eq!(rows[2].result, "skip");
        assert!(rows[2].reason.starts_with("linked by Lib/bolt.lk, outside the import folder"), "{}", rows[2].reason);
    }

    #[test]
    fn a_walk_file_linked_by_another_add_is_add_first() {
        let entries = vec![entry("P/asm.lk"), entry("P/bolt.lk")];
        let mut doer = fake(vec![("P/asm.lk", Ok(plan_json("add", "", &["P/bolt.lk"]))), ("P/bolt.lk", Ok(plan_json("add", "", &[])))]);
        let (rows, _) = dry_run(&entries, &mut doer);
        assert_eq!(rows[0].result, "add");
        assert_eq!(rows[1].result, "add first");
        assert_eq!(rows[1].reason, "linked by P/asm.lk");
    }

    #[test]
    fn a_stop_outside_the_folder_gives_that_file_a_row() {
        let entries = vec![entry("P/asm.lk")];
        let mut doer = fake(vec![
            ("P/asm.lk", Ok(plan_json("add", "", &["Lib/bolt.lk"]))),
            ("Lib/bolt.lk", Ok(json!({"ok": false, "stop": true, "text": "signed out"}))),
        ]);
        let (rows, stopped) = dry_run(&entries, &mut doer);
        assert!(stopped);
        assert_eq!(rows[1].result, "not run");
        assert!(rows[1].reason.ends_with("(signed out)"), "{}", rows[1].reason);
    }

    #[test]
    fn write_report_has_the_header_and_escapes_fields() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.tsv");
        let rows = vec![Row { path: "P/a\tb.sc".into(), result: "refuse".into(), reason: "line one\nline two\r".into(), ..Row::default() }];
        write_report(&rows, &file).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap(), HEADER);
        assert_eq!(lines.next().unwrap(), "P/a b.sc\trefuse\tline one line two \t\t\t\t\t\t");
        assert_eq!(text.lines().count(), 2);
        assert_eq!(HEADER, "path\tresult\treason\titem\tpart_number\tversion\treferences\tunresolved\tseconds");
    }

    #[test]
    fn the_exit_code_is_0_for_all_done_2_for_a_refusal_and_1_for_a_stop() {
        let add = Row { path: "a".into(), result: "add".into(), ..Row::default() };
        let refused = Row { path: "b".into(), result: "refuse".into(), ..Row::default() };
        assert_eq!(rules::exit_code(std::slice::from_ref(&add), false), 0);
        assert_eq!(rules::exit_code(&[add.clone(), refused], false), 2);
        assert_eq!(rules::exit_code(&[add], true), 1);
    }

    #[test]
    fn the_summary_and_the_no_project_lines_count_the_rows() {
        let rows = vec![
            Row::new("A/x.sc", "add", String::new()),
            Row::new("A/y.sc", "skip", "in the PDM".into()),
            Row::new("B/z.sc", "refuse", "project \"B\" is not on the PDM server, so B/z.sc was not added.".into()),
            Row::new("B/w.sc", "refuse", "project \"B\" is not on the PDM server, so B/w.sc was not added.".into()),
            Row::new("C/q.sc", "not run", String::new()),
        ];
        assert_eq!(summary(&rows, false), "5 paths: 1 to add, 1 to skip, 2 refused.");
        assert_eq!(summary(&rows, true), "5 paths: 1 to add, 1 to skip, 2 refused, 1 not run.");
        assert_eq!(no_project(&rows), vec![("B".to_string(), 2)]);
    }

    #[test]
    fn check_json_answers_the_plan_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        server.set_projects(&["Proj"]);
        write(dir.path(), "Proj/a.sc", b"one");
        let mut ws = Workspace::open(dir.path(), &server, pdm_agent_core::server::Holder { user: "u".into(), host: "h".into() }).unwrap();
        let v = check_json(&ws, "Proj/a.sc");
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["plan"], "add", "{v}");
        ws.add(&ProjectPath::new("Proj/a.sc").unwrap()).unwrap();
        let v = check_json(&ws, "Proj/a.sc");
        assert_eq!(v["plan"], "skip", "{v}");
        assert_eq!(v["reason"], "in the PDM as version 1", "{v}");
        assert_eq!(v["version"], 1, "{v}");
        assert_eq!(v["recorded"], true, "{v}");
        let bad = check_json(&ws, "Proj/../a.sc");
        assert_eq!(bad["ok"], false, "{bad}");
        let missing = check_json(&ws, "Proj/none.sc");
        assert_eq!(missing["ok"], true, "{missing}");
        assert_eq!(missing["plan"], "refuse", "{missing}");
        assert_eq!(missing["reason"], "the file is not on this computer", "{missing}");
    }

    #[test]
    fn serve_refuses_an_unknown_step() {
        let dir = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(dir.path(), &server, pdm_agent_core::server::Holder { user: "u".into(), host: "h".into() }).unwrap();
        let v = serve(&mut ws, "bogus", "Proj/a.sc", false);
        assert_eq!(v["ok"], false);
        assert_eq!(v["stop"], true);
        assert_eq!(v["text"], "unknown import step bogus");
    }

    #[test]
    fn serve_adds_a_file_and_answers_what_was_done() {
        let dir = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        server.set_projects(&["Proj"]);
        write(dir.path(), "Proj/a.sc", b"one");
        let mut ws = Workspace::open(dir.path(), &server, pdm_agent_core::server::Holder { user: "u".into(), host: "h".into() }).unwrap();
        let v = serve(&mut ws, "add", "Proj/a.sc", false);
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["result"], "added", "{v}");
        assert_eq!(v["version"], 1, "{v}");
        assert!(!v["item"].as_str().unwrap_or_default().is_empty(), "{v}");
        assert_eq!(v["added_links"], json!([]), "{v}");
        let again = serve(&mut ws, "add", "Proj/a.sc", false);
        assert_eq!(again["result"], "skipped", "{again}");
        assert_eq!(again["reason"], "in the PDM as version 1", "{again}");
        let check = serve(&mut ws, "check", "Proj/a.sc", false);
        assert_eq!(check["same"], true, "{check}");
    }

    /// An agent whose answers come from a queue per file and step. A step with no answer left
    /// gets the default: a plan of add, or an added answer. `calls` keeps the steps in order.
    #[derive(Default)]
    struct Agent {
        checks: BTreeMap<String, VecDeque<Result<Value, String>>>,
        adds: BTreeMap<String, VecDeque<Result<Value, String>>>,
        calls: Vec<String>,
    }

    impl Agent {
        fn check(mut self, path: &str, answers: Vec<Result<Value, String>>) -> Agent {
            self.checks.insert(path.into(), answers.into());
            self
        }

        fn add(mut self, path: &str, answers: Vec<Result<Value, String>>) -> Agent {
            self.adds.insert(path.into(), answers.into());
            self
        }

        fn adds(&self) -> Vec<String> {
            self.calls.iter().filter(|c| c.starts_with("add ")).cloned().collect()
        }
    }

    impl Doer for Agent {
        fn call(&mut self, step: &str, path: &str, _design_writes: bool) -> Result<Value, String> {
            self.calls.push(format!("{step} {path}"));
            let table = if step == "check" { &mut self.checks } else { &mut self.adds };
            if let Some(next) = table.get_mut(path).and_then(VecDeque::pop_front) {
                return next;
            }
            Ok(if step == "check" { plan_json("add", "", &[]) } else { added_json(path, &[]) })
        }

        fn pause(&mut self) {}
    }

    fn added_json(path: &str, links: &[&str]) -> Value {
        json!({
            "ok": true,
            "path": path,
            "result": "added",
            "reason": "",
            "item": format!("item-{path}"),
            "part_number": "PN-1",
            "version": 1,
            "references": 0,
            "unresolved": 0,
            "added_links": links,
        })
    }

    fn added_with(path: &str, links: &[&str]) -> Result<Value, String> {
        Ok(added_json(path, links))
    }

    fn busy() -> Result<Value, String> {
        Ok(json!({ "ok": false, "busy": true, "stop": false, "text": "The PDM agent is still busy with this file." }))
    }

    fn skip_same(path: &str) -> Result<Value, String> {
        Ok(json!({ "ok": true, "path": path, "plan": "skip", "reason": "in the PDM as version 1", "item": "i", "version": 1, "recorded": true, "same": true, "links": [] }))
    }

    #[test]
    fn import_adds_the_linked_file_first() {
        let entries = vec![entry("P/asm.lk"), entry("P/bolt.lk")];
        let mut agent = Agent::default().check("P/asm.lk", vec![Ok(plan_json("add", "", &["P/bolt.lk"]))]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(agent.adds(), vec!["add P/bolt.lk", "add P/asm.lk"]);
        assert_eq!(rows[0].result, "added");
        assert_eq!(rows[1].result, "added first");
        assert_eq!(rows[1].reason, "linked by P/asm.lk");
    }

    #[test]
    fn a_linked_file_inside_the_folder_that_an_add_added_is_a_link_and_not_called() {
        let entries = vec![entry("P/asm.lk"), entry("P/bolt.lk")];
        let mut agent = Agent::default().add("P/asm.lk", vec![added_with("P/asm.lk", &["P/bolt.lk"])]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(agent.adds(), vec!["add P/asm.lk"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].result, "added");
        assert_eq!(rows[1].result, "added as a link");
        assert_eq!(rows[1].reason, "added with P/asm.lk");
    }

    #[test]
    fn a_linked_file_outside_the_folder_that_an_add_added_gets_a_new_row() {
        let entries = vec![entry("P/asm.lk")];
        let mut agent = Agent::default().add("P/asm.lk", vec![added_with("P/asm.lk", &["Lib/bolt.lk"])]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].path, "Lib/bolt.lk");
        assert_eq!(rows[1].result, "added as a link");
        assert_eq!(rows[1].reason, "added with P/asm.lk, outside the import folder");
        assert_eq!(agent.adds(), vec!["add P/asm.lk"]);
    }

    #[test]
    fn skips_and_refusals_are_final_without_a_call() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc"), entry("P/c.sc"), file("P/d.bak", EntryKind::Skipped("on the skip list (*.bak)".into()))];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(json!({ "ok": true, "plan": "skip", "reason": "in the PDM with other bytes (version 2)", "same": false, "recorded": false, "links": [] }))])
            .check("P/b.sc", vec![Ok(json!({ "ok": true, "plan": "refuse", "reason": "the file is empty (0 bytes)", "links": [] }))])
            .check("P/c.sc", vec![Ok(json!({ "ok": true, "plan": "skip", "reason": "in the PDM as version 1", "same": true, "recorded": true, "links": [] }))]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        let got: Vec<&str> = rows.iter().map(|r| r.result.as_str()).collect();
        assert_eq!(got, vec!["skipped", "refused", "skipped", "skipped"]);
        assert!(agent.adds().is_empty(), "{:?}", agent.calls);
    }

    #[test]
    fn a_file_in_the_pdm_with_the_same_bytes_and_no_record_is_recorded_by_an_add_call() {
        let entries = vec![entry("P/r.sc")];
        let mut agent = Agent::default()
            .check("P/r.sc", vec![Ok(json!({ "ok": true, "plan": "skip", "reason": "in the PDM as version 1", "item": "i1", "version": 1, "same": true, "recorded": false, "links": [] }))])
            .add(
                "P/r.sc",
                vec![Ok(json!({
                    "ok": true,
                    "path": "P/r.sc",
                    "result": "skipped",
                    "reason": "in the PDM with the same bytes. This computer records it now as version 1",
                    "item": "i1",
                    "part_number": "PN-9",
                    "version": 1,
                }))],
            );
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(agent.adds(), vec!["add P/r.sc"]);
        assert_eq!(rows[0].result, "skipped");
        assert_eq!(rows[0].reason, "in the PDM with the same bytes. This computer records it now as version 1");
        assert_eq!(rows[0].item, "i1");
        assert_eq!(rows[0].version, "1");
    }

    #[test]
    fn a_failed_add_goes_on_and_a_stop_leaves_the_rest_not_run() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc"), entry("P/c.sc"), entry("P/d.sc")];
        let mut agent = Agent::default()
            .add("P/b.sc", vec![Ok(json!({ "ok": false, "stop": false, "text": "bad file" }))])
            .add("P/c.sc", vec![Ok(json!({ "ok": false, "stop": true, "text": "signed out" }))]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(stopped);
        let got: Vec<(&str, &str)> = rows.iter().map(|r| (r.result.as_str(), r.reason.as_str())).collect();
        assert_eq!(got, vec![("added", ""), ("failed", "bad file"), ("failed", "signed out"), ("not run", "")]);
        assert_eq!(rules::exit_code(&rows, stopped), rules::EXIT_STOPPED);
        assert_eq!(agent.adds(), vec!["add P/a.sc", "add P/b.sc", "add P/c.sc"]);
    }

    #[test]
    fn a_stop_in_the_plan_adds_nothing() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc"), entry("P/c.sc")];
        let mut agent = Agent::default().check("P/b.sc", vec![Ok(json!({ "ok": false, "stop": true, "text": "the server cannot be reached" }))]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(stopped);
        let got: Vec<&str> = rows.iter().map(|r| r.result.as_str()).collect();
        assert_eq!(got, vec!["not run", "not run", "not run"]);
        assert!(agent.adds().is_empty());
    }

    #[test]
    fn a_busy_add_then_a_check_that_finds_the_file_in_the_pdm_is_added() {
        let entries = vec![entry("P/a.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), skip_same("P/a.sc")])
            .add("P/a.sc", vec![busy()]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(agent.adds(), vec!["add P/a.sc"]);
        assert_eq!(rows[0].result, "added");
        assert_eq!(rows[0].reason, "the agent added it after a long wait");
    }

    #[test]
    fn a_busy_add_then_a_check_that_says_add_makes_one_more_add_call() {
        let entries = vec![entry("P/a.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Ok(plan_json("add", "", &[]))])
            .add("P/a.sc", vec![busy(), added_with("P/a.sc", &[])]);
        let (rows, _) = import(&entries, &mut agent, false);
        assert_eq!(agent.adds(), vec!["add P/a.sc", "add P/a.sc"]);
        assert_eq!(rows[0].result, "added");
    }

    #[test]
    fn an_error_during_an_add_is_checked_again_until_the_file_is_in_the_pdm() {
        let entries = vec![entry("P/a.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Err("the pipe broke".into()), skip_same("P/a.sc")])
            .add("P/a.sc", vec![Err("the pipe broke".into())]);
        let (rows, _) = import(&entries, &mut agent, false);
        assert_eq!(agent.adds(), vec!["add P/a.sc"]);
        assert_eq!(rows[0].result, "added");
    }

    #[test]
    fn a_file_still_busy_after_120_checks_fails_with_the_last_text() {
        let entries = vec![entry("P/a.sc")];
        let mut answers = vec![Ok(plan_json("add", "", &[]))];
        answers.extend((0..POLLS).map(|_| busy()));
        let mut agent = Agent::default().check("P/a.sc", answers).add("P/a.sc", vec![busy()]);
        let (rows, _) = import(&entries, &mut agent, false);
        assert_eq!(rows[0].result, "failed");
        assert_eq!(rows[0].reason, "The PDM agent is still busy with this file.");
        let checks = agent.calls.iter().filter(|c| c.starts_with("check ")).count();
        assert_eq!(checks, 1 + POLLS as usize);
    }

    #[test]
    fn an_added_row_gets_its_columns_and_seconds() {
        let entries = vec![entry("P/a.sc")];
        let mut agent = Agent::default();
        let (rows, _) = import(&entries, &mut agent, false);
        assert_eq!(rows[0].result, "added");
        assert_eq!(rows[0].item, "item-P/a.sc");
        assert_eq!(rows[0].part_number, "PN-1");
        assert_eq!(rows[0].version, "1");
        assert_eq!(rows[0].references, "0");
        assert_eq!(rows[0].unresolved, "0");
        assert!(rows[0].seconds.contains('.'), "{}", rows[0].seconds);
    }

    #[test]
    fn the_exit_codes_of_an_import_are_0_for_all_done_2_for_a_refusal_or_failure_and_1_for_a_stop() {
        let row = |result: &str| Row { path: "a".into(), result: result.into(), ..Row::default() };
        assert_eq!(rules::exit_code(&[row("added"), row("skipped")], false), 0);
        assert_eq!(rules::exit_code(&[row("added"), row("refused")], false), 2);
        assert_eq!(rules::exit_code(&[row("added"), row("failed")], false), 2);
        assert_eq!(rules::exit_code(&[row("added"), row("failed")], true), 1);
    }

    #[test]
    fn the_import_summary_counts_the_rows() {
        let rows: Vec<Row> = ["added", "added first", "added as a link", "skipped", "refused", "failed", "not run"].iter().map(|r| Row {
            path: "a".into(),
            result: (*r).into(),
            ..Row::default()
        })
        .collect();
        assert_eq!(import_summary(&rows, false), "7 paths: 3 added, 1 skipped, 1 refused, 1 failed.");
        assert_eq!(import_summary(&rows, true), "7 paths: 3 added, 1 skipped, 1 refused, 1 failed, 1 not run.");
    }

    /// The links of a `.lk` file in these tests: `{"links": ["bolt.lk"]}`, relative to its folder.
    struct LkLinks;

    impl pdm_agent_core::links::DesignLinks for LkLinks {
        fn extensions(&self) -> Vec<String> {
            vec!["lk".into()]
        }

        fn read(&self, bytes: &[u8]) -> Result<Vec<pdm_agent_core::links::FileLink>, String> {
            let v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            Ok(v["links"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str()).map(|p| pdm_agent_core::links::FileLink { path: p.into(), from_drawing: false, count: 1, bom_type: BomType::Normal, unknown_bom_type: None }).collect())
                .unwrap_or_default())
        }
    }

    fn skip_planned(item: &str, version: u32, recorded: bool) -> Value {
        json!({ "ok": true, "plan": "skip", "reason": "in the PDM as version 1", "item": item, "version": version, "recorded": recorded, "same": true, "links": [] })
    }

    #[test]
    fn a_walk_skipped_file_that_an_add_links_is_a_link_row() {
        let entries = vec![entry("P/asm.lk"), file("P/old.bak", EntryKind::Skipped("on the skip list (*.bak)".into()))];
        let mut agent = Agent::default().add("P/asm.lk", vec![added_with("P/asm.lk", &["P/old.bak"])]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(rows[1].result, "added as a link");
        assert_eq!(rows[1].reason, "added with P/asm.lk");
        assert_eq!(agent.adds(), vec!["add P/asm.lk"]);
    }

    #[test]
    fn a_failed_add_that_added_links_gives_them_their_link_rows() {
        let entries = vec![entry("P/asm.lk"), entry("P/bolt.lk")];
        let mut agent = Agent::default().add("P/asm.lk", vec![Ok(json!({ "ok": false, "stop": false, "text": "refused", "added_links": ["P/bolt.lk"] }))]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(rows[0].result, "failed");
        assert_eq!(rows[0].reason, "refused");
        assert_eq!(rows[1].result, "added as a link");
        assert_eq!(rows[1].reason, "added with P/asm.lk");
        assert_eq!(agent.adds(), vec!["add P/asm.lk"]);
    }

    #[test]
    fn import_json_names_the_links_of_an_add_that_failed_after_them() {
        let dir = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        server.set_projects(&["Proj"]);
        server.refuse_references(true);
        write(dir.path(), "Proj/bolt.lk", br#"{"links": []}"#);
        write(dir.path(), "Proj/asm.lk", br#"{"links": ["bolt.lk"]}"#);
        let mut ws = Workspace::open(dir.path(), &server, pdm_agent_core::server::Holder { user: "u".into(), host: "h".into() }).unwrap();
        ws.set_design_links(vec![Arc::new(LkLinks)]);
        let v = import_json(&mut ws, "Proj/asm.lk", false);
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(v["stop"], false, "{v}");
        assert_eq!(v["added_links"], json!(["Proj/bolt.lk"]), "{v}");
    }

    #[test]
    fn a_poll_answer_that_says_stop_ends_the_run() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Ok(json!({ "ok": false, "stop": true, "text": "signed out" }))])
            .add("P/a.sc", vec![busy()]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(stopped);
        assert_eq!(rows[0].result, "failed");
        assert_eq!(rows[0].reason, "signed out");
        assert_eq!(rows[1].result, "not run");
        assert_eq!(agent.adds(), vec!["add P/a.sc"]);
    }

    #[test]
    fn three_errors_in_a_row_during_the_polls_stop_the_run() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Err("the pipe broke".into()), Err("the pipe broke".into()), Err("the pipe broke".into())])
            .add("P/a.sc", vec![Err("the pipe broke".into())]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(stopped);
        assert_eq!(rows[0].result, "failed");
        assert_eq!(rows[0].reason, "the pipe broke");
        assert_eq!(rows[1].result, "not run");
        // The plan checks both files, then three polls of the first file.
        assert_eq!(agent.calls.iter().filter(|c| c.starts_with("check ")).count(), 5);
    }

    #[test]
    fn an_error_that_says_the_agent_is_not_running_stops_at_once() {
        let entries = vec![entry("P/a.sc"), entry("P/b.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Err("the PDM agent is not running".into())])
            .add("P/a.sc", vec![Err("the PDM agent is not running".into())]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(stopped);
        assert_eq!(rows[0].reason, "the PDM agent is not running");
        assert_eq!(rows[1].result, "not run");
        // The plan checks both files, then one poll of the first file.
        assert_eq!(agent.calls.iter().filter(|c| c.starts_with("check ")).count(), 3);
    }

    #[test]
    fn a_record_step_that_waits_is_skipped_with_its_item_and_version() {
        let entries = vec![entry("P/r.sc")];
        let mut agent = Agent::default()
            .check("P/r.sc", vec![Ok(skip_planned("i1", 1, false)), Ok(skip_planned("i1", 1, true))])
            .add("P/r.sc", vec![busy()]);
        let (rows, stopped) = import(&entries, &mut agent, false);
        assert!(!stopped);
        assert_eq!(agent.adds(), vec!["add P/r.sc"]);
        assert_eq!(rows[0].result, "skipped");
        assert_eq!(rows[0].reason, "recorded after a long wait");
        assert_eq!(rows[0].item, "i1");
        assert_eq!(rows[0].version, "1");
    }

    #[test]
    fn a_poll_that_finds_no_record_yet_is_not_done_and_an_add_row_gets_the_check_item() {
        let entries = vec![entry("P/a.sc")];
        let mut agent = Agent::default()
            .check("P/a.sc", vec![Ok(plan_json("add", "", &[])), Ok(skip_planned("i9", 1, false)), Ok(skip_planned("i9", 1, true))])
            .add("P/a.sc", vec![busy()]);
        let (rows, _) = import(&entries, &mut agent, false);
        assert_eq!(rows[0].result, "added");
        assert_eq!(rows[0].reason, "the agent added it after a long wait");
        assert_eq!(rows[0].item, "i9");
        assert_eq!(rows[0].version, "1");
        assert_eq!(agent.calls.iter().filter(|c| c.starts_with("check ")).count(), 3);
        assert_eq!(agent.adds(), vec!["add P/a.sc"]);
    }
}
