//! The PDM's own MCP server: what an AI agent (Claude, or any MCP client) may ask of the PDM.
//!
//! - **Read tools** run at once: status, search, item, history, BOM, where-used, connectors.
//! - **Change tools** (add, check out, check in, undo a check-out, get the latest, open, build and
//!   post a CAM job) run only after the user clicks Allow in the agent's own prompt, which names
//!   the exact action (for a post: the job, the program file and the post versions).
//!   - `pdm_cam_post` needs `shop_dir`: it posts only when every post the job reads is a current
//!     PDM shop file, writes only into the job's own folder, and refuses if the posts change
//!     between the prompt and the post.
//!   - The prompt can't be skipped from the MCP side.
//!   - A denied call changes nothing, and tells the client so.
//! - **Release and lifecycle changes** are not tools at all: they stay a person's click in the
//!   PDM.
//!
//! The always-running agent (`pdm-agent serve`, M5) serves these behind its per-user pipe, and
//! `pdm-agent mcp` is the bridge an MCP client starts. `pdm-agent mcp --in-process` still serves
//! them on its own stdio with the workspace in that process, for development and tests.

use pdm_agent_core::cam::{CamRecords, ShopPin, check_job, post_job, push_sheet_to_cam, push_to_cam, refused_program_extension, shop_news, shop_news_of};
use pdm_agent_core::config::RebuiltBodies;
use pdm_agent_core::connector::{ConnectorStatus, Operation};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::Item;
use pdm_agent_core::props::{Conflict, Side, Step};
use pdm_agent_core::workspace::{CheckIn, LocalState, PropertiesView, Workspace, WorkspaceError};
use pdm_agent_mcp_lite::server::{Handler, Tool, ToolOutput};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// The note that `pdm_bom` and `pdm_where_used` add when the PDM server keeps no version links.
const NO_LINKS: &str = "The PDM server keeps no version links, so this list is empty.";

/// Who asked for a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// An MCP client asked: the Allow prompt shows.
    Mcp,
    /// The user clicked a tray or Explorer item: no Allow prompt.
    User,
}

/// Asks the user to allow an action. The prompt belongs to the agent, not to the MCP client.
pub trait Approver {
    /// `question` names the exact action. `true` only when the user allowed it.
    fn approve(&self, question: &str) -> bool;

    /// A question during an action that the user started. Shown with the agent's own caption, not
    /// as an MCP client's request. `true` only for Yes.
    fn confirm(&self, question: &str) -> bool {
        self.approve(question)
    }
}

/// Refuses everything: for computers with no one to ask, and for tests.
pub struct DenyAll;

impl Approver for DenyAll {
    fn approve(&self, _question: &str) -> bool {
        false
    }
}

/// A Yes/No dialog from the agent, on top, with No as the default button, showing the question as
/// it is: for `mcp --in-process`, and for `serve` when it has no tray (the always-running agent
/// otherwise asks through its own window, [`crate::tray`]). Outside Windows it refuses.
pub struct Dialog;

impl Approver for Dialog {
    #[cfg(windows)]
    fn approve(&self, question: &str) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
        };
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let text = wide(question);
        let caption = wide("PDM agent: an MCP client asks");
        // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the call; a null
        // owner window is allowed.
        let answer = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
            )
        };
        answer == IDYES
    }

    #[cfg(not(windows))]
    fn approve(&self, _question: &str) -> bool {
        false
    }
}

pub struct PdmTools<'w, 's> {
    pub workspace: &'w mut Workspace<'s>,
    pub registry: &'w mut Registry,
    pub approver: Box<dyn Approver>,
    /// The configuration's `cam_jobs_dir`; `pdm_cam_push` needs it.
    pub cam_jobs_dir: Option<ProjectPath>,
    /// The configuration's `shop_dir`: with it, a job is built only from current PDM shop files.
    pub shop_dir: Option<ProjectPath>,
    /// The configuration's `floor_dir`: where `pdm_cam_pull` puts released programs.
    pub floor_dir: Option<std::path::PathBuf>,
    /// `solidcraft-cli`, for `pdm_split`: the SolidCraft connector's `cli` setting, else
    /// `solidcraft-cli` on the path.
    pub solidcraft_cli: std::path::PathBuf,
    /// The SolidCraft connector's `rebuilt_bodies` setting, for `pdm_split`.
    pub solidcraft_rebuilt_bodies: RebuiltBodies,
    /// The configuration's `[cam] runner_pool`: the pool `pdm_cam_queue` uses without a `pool`.
    pub cam_pool: Option<String>,
    /// The configuration's `program_extension`: with it, a posted program must have this type.
    pub program_extension: Option<String>,
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

fn tool(name: &str, description: &str, input_schema: Value, read_only: bool) -> Tool {
    Tool { name: name.into(), description: description.into(), input_schema, read_only }
}

fn path_arg() -> Value {
    json!({"type": "string", "description": "A project path (Project A/Bracket.sc) or a local file path"})
}

fn pins_json(pins: &[ShopPin]) -> Vec<String> {
    pins.iter().map(ToString::to_string).collect()
}

/// The program file `name` in `job`'s own folder: a plain file name with a type, never a path, and
/// never a CAM project (the job itself). It can't overwrite a file this PC tracks, or the job's
/// pinned model or STEP copy, and it can't take a type the agent keeps for its own files.
fn program_path(ws: &Workspace, job: &ProjectPath, name: &str, expected: Option<&str>) -> Result<ProjectPath, String> {
    let name = name.trim();
    let bad = name.is_empty()
        || name.len() > 120
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains(['/', '\\', ':'])
        || !name.contains('.')
        || name.to_ascii_lowercase().ends_with(".camproj");
    if bad {
        return Err(format!("`out` must be a plain file name with its type, such as {}.sbp (the program goes in the job's own folder)", job.stem()));
    }
    if let Some(why) = refused_program_extension(name, expected) {
        return Err(why);
    }
    let folder = job.as_str().rsplit_once('/').map(|(f, _)| f).ok_or("the job has no folder")?;
    let out = ProjectPath::new(&format!("{folder}/{name}"))?;
    check_program_target(ws, job, name, &out)?;
    Ok(out)
}

/// Refuses a program `name` at `out` when `out` is a file this PC tracks, or `job`'s pinned model
/// or STEP copy.
fn check_program_target(ws: &Workspace, job: &ProjectPath, name: &str, out: &ProjectPath) -> Result<(), String> {
    if ws.state().get(out).is_some() {
        return Err(format!("`out` {name} would overwrite {out}, a file this PC tracks in the PDM. Name the program another way."));
    }
    let records = CamRecords::load(ws.root()).map_err(|e| e.to_string())?;
    let pinned = records.jobs.get(&job.key()).is_some_and(|record| [&record.model, record.pinned_copy()].iter().any(|file| file.key() == out.key()));
    if pinned {
        return Err(format!("`out` {name} would overwrite {out}, the job's pinned model or STEP copy. Name the program another way."));
    }
    Ok(())
}

/// The program file `name` in the user's own post folder `dir`, after the same checks as a
/// program in the job's folder: the file can't be a file this PC tracks, or the job's pinned model
/// or STEP copy. The checks use the path as given and its real path, so a link into the local root
/// is checked too. A `..` part is refused, because the checks can't follow it into a folder that
/// isn't there yet.
fn program_in_folder(ws: &Workspace, job: &ProjectPath, dir: &str, name: &str) -> Result<PathBuf, String> {
    let dir = Path::new(dir);
    if dir.components().any(|c| c == Component::ParentDir) {
        return Err(format!("the post folder {} has a `..` part. Give the folder's full path.", dir.display()));
    }
    let file = std::path::absolute(dir).map_err(|e| format!("the post folder {}: {e}", dir.display()))?.join(name);
    let real = file.canonicalize().ok().or_else(|| {
        let folder = file.parent()?.canonicalize().ok()?;
        Some(folder.join(file.file_name()?))
    });
    let roots = [Some(ws.root().to_path_buf()), ws.root().canonicalize().ok()];
    for candidate in [Some(file.clone()), real].iter().flatten() {
        for root in roots.iter().flatten() {
            if let Some(out) = ProjectPath::from_local(root, candidate) {
                check_program_target(ws, job, name, &out)?;
            }
        }
    }
    Ok(file)
}

/// A nest's name as a folder name: each of `\ / : * ? " < > |` and each control character becomes
/// `-`; leading and trailing spaces and dots go; an empty result is `fallback`.
pub(crate) fn plain_folder_name(name: &str, fallback: &str) -> String {
    let mapped: String = name.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '-' } else { c }).collect();
    let plain = mapped.trim_matches(|c: char| c == ' ' || c == '.');
    if plain.is_empty() { fallback.to_string() } else { plain.to_string() }
}

/// After a check-out: the note about the design that its program has open, if any, and whether
/// the user must act on it. The connector makes a read-only open copy writable when it can. Never fails.
pub fn open_design_note(registry: &mut Registry, file: &Path) -> (Option<String>, bool) {
    let Some(connector) = registry.for_path(file) else {
        return (None, false);
    };
    let program = if connector.info().kind == "solidcraft" { "SolidCraft".to_string() } else { connector.info().id.clone() };
    let reopen = connector.reopen_writable(file);
    (reopen.note(&program), reopen.needs_user())
}

/// `out` with the problems that did not stop the change, under `warnings`, when there are any.
fn with_warnings(mut out: Value, warnings: Vec<String>) -> Value {
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    out
}

fn item_json(item: &Item) -> Value {
    json!({
        "id": item.id,
        "path": item.path.as_str(),
        "version": item.current.number,
        "checked_out_by": item.lease.as_ref().map(|l| l.holder.to_string()),
    })
}

impl PdmTools<'_, '_> {
    fn path(&self, args: &Value) -> Result<ProjectPath, String> {
        let text = args.get("path").and_then(Value::as_str).ok_or("`path` is required")?;
        self.workspace.resolve(Path::new(text)).map_err(|e| e.to_string())
    }

    fn item(&self, path: &ProjectPath) -> Result<Item, String> {
        let server = self.workspace.server();
        server.find(path).map_err(|e| e.to_string())?.ok_or_else(|| format!("{path} isn't in the PDM"))
    }

    /// A file in the project named by `key` (a project path or a local path under the root), which
    /// must exist: its project path and its local file.
    fn project_file(&self, args: &Value, key: &str) -> Result<(ProjectPath, std::path::PathBuf), String> {
        let text = args.get(key).and_then(Value::as_str).ok_or_else(|| format!("`{key}` is required"))?;
        let p = self.workspace.resolve(Path::new(text)).map_err(|e| e.to_string())?;
        let local = self.workspace.local_path(&p);
        if !local.is_file() {
            return Err(format!("{p} isn't there"));
        }
        Ok((p, local))
    }

    /// Ask the first connector that offers `op` now.
    fn connector_call(&mut self, op: Operation, args: &Value) -> Result<Value, String> {
        let id = self
            .registry
            .iter_mut()
            .find_map(|c| c.operations().contains(&op).then(|| c.info().id.clone()))
            .ok_or_else(|| format!("no connector offers {op} now (pdm_connectors says why)"))?;
        let c = self.registry.by_id(&id).ok_or_else(|| format!("no connector `{id}`"))?;
        c.call(op, args).map_err(|e| format!("{id}: {e}"))
    }

    fn ask(&self, question: String, by: Caller) -> Result<(), String> {
        if by == Caller::User {
            return Ok(());
        }
        if self.approver.approve(&format!("An MCP client asks the PDM agent to do this:\n\n{question}\n\nAllow it?")) {
            Ok(())
        } else {
            Err(format!("Denied: the user didn't allow \"{question}\" in the PDM agent's prompt. Nothing was changed."))
        }
    }

    /// The files that an add or check-in of `p` adds first, as text. Empty when the design links none.
    fn linked_to_add(&self, p: &ProjectPath) -> Vec<String> {
        self.workspace.link_plan(p).map(|plan| plan.files_to_add()).unwrap_or_default().iter().map(|x| x.as_str().to_string()).collect()
    }

    /// The keys that changed in the design and on the server, with both texts, as the properties view
    /// shows them. A key with no text on one side is not a conflict to show.
    fn properties_in_conflict(&self, path: &ProjectPath) -> Result<Vec<Conflict>, String> {
        let view = self.workspace.properties_view(path).map_err(|e| e.to_string())?;
        Ok(view
            .keys
            .iter()
            .filter(|k| k.step == Some(Step::Conflict))
            .filter_map(|k| Some(Conflict { key: k.key.clone(), design: k.design.clone()?, server: k.server.clone()? }))
            .collect())
    }

    /// Writes each file, then adds it to the PDM, stopping at the first failure. `written` gets every
    /// file this call wrote (before the write, so a partial file counts); `added` gets each item.
    fn write_and_add(&mut self, plan: Vec<(ProjectPath, Vec<u8>)>, written: &mut Vec<ProjectPath>, added: &mut Vec<Item>) -> Result<(), String> {
        for (path, bytes) in plan {
            let name = path.as_str().rsplit('/').next().unwrap_or_default().to_string();
            written.push(path.clone());
            let local = self.workspace.local_path(&path);
            std::fs::write(&local, &bytes).map_err(|e| format!("{name} could not be written: {}", e.to_string().trim_end_matches('.')))?;
            let item = self
                .workspace
                .add(&path)
                .map_err(|e| format!("{name} could not be added: {}", e.to_string().trim_end_matches('.')))?;
            added.push(item);
        }
        Ok(())
    }

    /// Deletes each file this call wrote that the PDM doesn't hold as an item.
    fn roll_back(&self, written: &[ProjectPath]) {
        for path in written {
            if matches!(self.workspace.server().find(path), Ok(None)) {
                let _ = std::fs::remove_file(self.workspace.local_path(path));
            }
        }
    }

    pub(crate) fn read_tool(&mut self, name: &str, args: &Value) -> Option<Result<Value, String>> {
        Some(match name {
            "pdm_status" => self.workspace.status().map_err(|e| e.to_string()).map(|lines| {
                let files: Vec<Value> = lines
                    .iter()
                    .map(|s| {
                        json!({
                            "path": s.path.as_str(),
                            "item": s.item,
                            "version": s.number,
                            "server_version": s.server_number,
                            "checked_out": s.checked_out,
                            "local": match s.local { LocalState::Unchanged => "unchanged", LocalState::Changed => "changed", LocalState::Missing => "missing" },
                            "checked_out_by_someone_else": s.leased_by.as_ref().map(ToString::to_string),
                            "properties_to_send": s.properties_to_send,
                            "properties_to_write": s.properties_to_write,
                        })
                    })
                    .collect();
                json!({"root": self.workspace.root().display().to_string(), "files": files})
            }),
            "pdm_search" => {
                let q = args.get("query").and_then(Value::as_str).unwrap_or_default().to_lowercase();
                self.workspace.server().items().map_err(|e| e.to_string()).map(|items| {
                    let found: Vec<Value> = items.iter().filter(|i| i.path.as_str().to_lowercase().contains(&q)).map(item_json).collect();
                    json!({"items": found})
                })
            }
            "pdm_item" => self.path(args).and_then(|p| {
                let item = self.item(&p)?;
                let local = self.workspace.state().get(&p).map(|f| json!({"version": f.number, "checked_out": f.checked_out}));
                let mut v = item_json(&item);
                v["local"] = local.unwrap_or(Value::Null);
                v["links"] = json!(item.current.links.len());
                Ok(v)
            }),
            "pdm_properties" => self.path(args).and_then(|p| self.workspace.properties_view(&p).map(|view| properties_json(&view)).map_err(|e| e.to_string())),
            "pdm_history" => self.path(args).and_then(|p| {
                let item = self.item(&p)?;
                let versions = self.workspace.server().versions(&item.id).map_err(|e| e.to_string())?;
                let list: Vec<Value> =
                    versions.iter().map(|v| json!({"version": v.number, "by": v.by.to_string(), "at": v.at, "sha256": v.sha256, "size": v.size})).collect();
                Ok(json!({"path": p.as_str(), "versions": list}))
            }),
            "pdm_bom" => self.path(args).and_then(|p| {
                let item = self.item(&p)?;
                let server = self.workspace.server();
                let mut rows = Vec::new();
                for link in &item.current.links {
                    let child = server.item(&link.item).map_err(|e| e.to_string())?;
                    let used = server.version_of(&link.item, &link.version).map_err(|e| e.to_string())?;
                    rows.push(json!({"path": child.path.as_str(), "version_used": used.number, "current_version": child.current.number}));
                }
                let mut out = json!({"path": p.as_str(), "version": item.current.number, "uses": rows});
                if !server.keeps_links() {
                    out["note"] = json!(NO_LINKS);
                }
                Ok(out)
            }),
            "pdm_where_used" => self.path(args).and_then(|p| {
                let item = self.item(&p)?;
                let users: Vec<Value> = self
                    .workspace
                    .server()
                    .items()
                    .map_err(|e| e.to_string())?
                    .iter()
                    .filter(|i| i.current.links.iter().any(|l| l.item == item.id))
                    .map(item_json)
                    .collect();
                let mut out = json!({"path": p.as_str(), "used_by": users});
                if !self.workspace.server().keeps_links() {
                    out["note"] = json!(NO_LINKS);
                }
                Ok(out)
            }),
            "pdm_cam_queued" => crate::cam_queue::listing(self.workspace.server(), self.workspace.root()).map(|jobs| json!({"jobs": jobs})),
            "pdm_cam_programs" => (|| {
                let job = args.get("job").and_then(Value::as_str);
                let list = self.workspace.server().cam_programs(job).map_err(|e| e.to_string())?;
                let pulled = pdm_agent_core::cam::pulled_status(self.workspace).map_err(|e| e.to_string())?;
                Ok(json!({
                    "programs": list,
                    "pulled": pulled.iter().map(|(p, states)| json!({
                        "record": p.record, "file": p.file, "job": p.job,
                        "now": states.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>(),
                }))
            })(),
            "pdm_cam_jobs" => CamRecords::load(self.workspace.root()).map_err(|e| e.to_string()).map(|records| {
                let server = self.workspace.server();
                let jobs: Vec<Value> = records
                    .jobs
                    .values()
                    .map(|j| {
                        let current = server.item(&j.item).ok().map(|i| i.current.number);
                        let last = records.posted.iter().rev().find(|p| p.job.key() == j.job.key()).map(|p| {
                            json!({"program": p.out, "shop_checked": p.shop_checked, "posts": pins_json(&p.posts), "warnings": p.warnings})
                        });
                        json!({
                            "job": j.job.as_str(),
                            "piece": j.piece.as_str(),
                            "pinned_version": j.number,
                            "current_version": current,
                            "connector": j.connector,
                            "template": j.template.as_ref().map(ToString::to_string),
                            "posts_when_built": pins_json(&j.posts),
                            "newer_shop_files": shop_news(self.workspace, j),
                            "last_posted": last,
                        })
                    })
                    .collect();
                let sheets: Vec<Value> = records
                    .sheets
                    .values()
                    .map(|j| {
                        let last = records.posted.iter().rev().find(|p| p.job.key() == j.job.key()).map(|p| {
                            json!({"program": p.out, "shop_checked": p.shop_checked, "posts": pins_json(&p.posts), "warnings": p.warnings})
                        });
                        json!({
                            "job": j.job.as_str(),
                            "sheet": j.sheet.as_str(),
                            "sheet_version": j.number,
                            "operations": j.built.get("operations").cloned().unwrap_or(Value::Null),
                            "connector": j.connector,
                            "template": j.template.as_ref().map(ToString::to_string),
                            "posts_when_built": pins_json(&j.posts),
                            "newer_shop_files": shop_news_of(self.workspace, j.template.as_ref(), &j.posts),
                            "last_posted": last,
                        })
                    })
                    .collect();
                json!({"jobs": jobs, "sheet_jobs": sheets})
            }),
            "pdm_cam_status" => self.path(args).and_then(|p| {
                let job = self.workspace.local_path(&p);
                let id = self
                    .registry
                    .iter_mut()
                    .find_map(|c| c.operations().contains(&Operation::CamJobStatus).then(|| c.info().id.clone()))
                    .ok_or("no CAM connector can read a job now")?;
                let c = self.registry.by_id(&id).ok_or("the CAM connector went away")?;
                c.call(Operation::CamJobStatus, &json!({"job": job.display().to_string()})).map_err(|e| e.to_string())
            }),
            "pdm_connectors" => {
                let list: Vec<Value> = self
                    .registry
                    .iter_mut()
                    .map(|c| {
                        let info = c.info().clone();
                        let status = match c.status() {
                            ConnectorStatus::Ready => "ready".to_string(),
                            ConnectorStatus::Limited(w) => format!("limited: {w}"),
                            ConnectorStatus::Off(w) => format!("off: {w}"),
                        };
                        let ops: Vec<&str> = c.operations().into_iter().map(Operation::name).collect();
                        json!({"id": info.id, "kind": info.kind, "extensions": info.extensions, "status": status, "operations": ops})
                    })
                    .collect();
                Ok(json!({"connectors": list}))
            }
            "pdm_cam_sheet_features" => (|| {
                let (_, dxf) = self.project_file(args, "dxf")?;
                let sheet = args.get("sheet").cloned().unwrap_or(Value::Null);
                self.connector_call(Operation::CamSheetFeatures, &json!({"dxf": dxf.display().to_string(), "sheet": sheet}))
            })(),
            "pdm_cam_template_tools" => self
                .connector_call(Operation::CamTemplateTools, &Value::Null)
                .map_err(|e| e.to_string()),
            _ => return None,
        })
    }

    pub(crate) fn change_tool(&mut self, name: &str, args: &Value, by: Caller) -> Option<Result<Value, String>> {
        let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
        Some(match name {
            "pdm_add" => self.path(args).and_then(|p| {
                let stamp = if self.workspace.stamps(&p) { " The agent first writes its PDM stamp into the design." } else { "" };
                let props = if self.workspace.copies_properties(&p) {
                    " It sends the design's part number, description and design properties to the server, and writes the server's part number into the design when the design has none."
                } else {
                    ""
                };
                let to_add = self.linked_to_add(&p);
                let first = if to_add.is_empty() { String::new() } else { format!(" It first adds the files the design links that are not in the PDM yet: {}.", to_add.join(", ")) };
                self.ask(format!("Add {p} to the PDM as a new item?{stamp}{props}{first}"), by)?;
                let added = self.workspace.add_noting(&p).map_err(|e| e.to_string())?;
                let added_first: Vec<&str> = added.references.added.iter().map(|x| x.as_str()).collect();
                let out = json!({
                    "added": p.as_str(), "item": added.item.id, "version": 1, "properties": added.properties.lines(),
                    "references": added.references.lines(), "added_first": added_first,
                });
                Ok(with_warnings(out, self.workspace.take_warnings()))
            }),
            "pdm_check_out" => self.path(args).and_then(|p| {
                self.ask(format!("Check out {p} (it becomes writable, and nobody else can check it in)?"), by)?;
                let out = self.workspace.check_out(&p).map_err(|e| e.to_string())?;
                let (open_design, action) = open_design_note(self.registry, &out.path);
                Ok(json!({"checked_out": p.as_str(), "version": out.number, "file": out.path.display().to_string(), "kept_changes_from_version": out.kept_changes_from, "properties": out.properties.lines(), "open_design": open_design, "open_design_action": action}))
            }),
            "pdm_take_over" => self.path(args).and_then(|p| {
                let from = match self.workspace.lease_seen(&p) {
                    Ok(pdm_agent_core::workspace::LeaseSeen::SameAccountElsewhere(h)) => Some(h),
                    _ => None,
                };
                let question = crate::daemon::take_over_question(self.workspace.server(), &p, from.as_ref());
                self.ask(question, by)?;
                let out = self.workspace.take_over(&p).map_err(|e| e.to_string())?;
                let (open_design, action) = open_design_note(self.registry, &out.path);
                Ok(json!({"checked_out": p.as_str(), "version": out.number, "file": out.path.display().to_string(), "kept_changes_from_version": out.kept_changes_from, "open_design": open_design, "open_design_action": action}))
            }),
            "pdm_check_in" => self.path(args).and_then(|p| {
                let keep = flag("keep_checked_out");
                let choice = match args.get("properties") {
                    None => None,
                    Some(Value::String(s)) if s == "design" => Some(Side::Design),
                    Some(Value::String(s)) if s == "server" => Some(Side::Server),
                    Some(_) => return Err("`properties` is `design` or `server`".into()),
                };
                let mut question = format!("Check in {p} as a new version{}?", if keep { ", keeping it checked out" } else { "" });
                let to_add = self.linked_to_add(&p);
                if !to_add.is_empty() {
                    question.push_str(&format!("\n\nIt first adds the files the design links that are not in the PDM yet: {}.", to_add.join(", ")));
                }
                // An MCP call's Allow prompt shows each key that changed on both sides, with both texts and the side that wins.
                let shown = if by == Caller::Mcp && choice.is_some() && self.workspace.copies_properties(&p) { self.properties_in_conflict(&p)? } else { Vec::new() };
                if let (Some(side), false) = (choice, shown.is_empty()) {
                    let who = if side == Side::Design { "design's" } else { "server's" };
                    let lines: Vec<String> = shown.iter().map(|c| format!("{}: design \"{}\", server \"{}\"", c.key, c.design, c.server)).collect();
                    question.push_str(&format!("\n\nDesign properties that changed in both places keep the {who} value:\n{}", lines.join("\n")));
                }
                self.ask(question, by)?;
                let approver = &self.approver;
                let mut confirm = |file: &Path, why: &str| {
                    let question = format!("Is {} saved?\n\nThe agent can't tell ({why}). Answer Yes only if it is saved.", pdm_agent_core::paths::for_display(file));
                    if by == Caller::User { approver.confirm(&question) } else { approver.approve(&question) }
                };
                let mut choose = |_: &ProjectPath, conflicts: &[Conflict]| -> Option<BTreeMap<String, Side>> {
                    match by {
                        Caller::User => choose_on_desktop(approver.as_ref(), &p, conflicts),
                        Caller::Mcp => mcp_choice(choice, &shown, conflicts),
                    }
                };
                let checked = self.workspace.check_in_choosing(&p, self.registry, &mut confirm, keep, &mut choose).map_err(|e| {
                    let text = e.to_string();
                    if by == Caller::Mcp && matches!(e, WorkspaceError::PropertyConflict { .. }) {
                        format!(
                            "{}. Call pdm_check_in again with properties: \"design\" or \"server\". Each choice is the user's: ask the user which value to keep.",
                            text.trim_end_matches('.')
                        )
                    } else {
                        text
                    }
                })?;
                let lines = checked.properties.lines();
                let references = checked.references.lines();
                let out = match checked.result {
                    CheckIn::NewVersion(v) => json!({"checked_in": p.as_str(), "version": v.number, "properties": lines, "references": references}),
                    CheckIn::Unchanged => json!({"checked_in": p.as_str(), "unchanged": true, "properties": lines, "references": references}),
                };
                Ok(with_warnings(out, self.workspace.take_warnings()))
            }),
            "pdm_undo_check_out" => self.path(args).and_then(|p| {
                let discard = flag("discard_changes");
                self.ask(format!("Undo the check-out of {p}{}?", if discard { " and DISCARD its local changes (the changed file moves to .pdm-agent/recovered)" } else { "" }), by)?;
                let kept = self.workspace.undo_check_out(&p, discard).map_err(|e| e.to_string())?;
                Ok(json!({"undone": p.as_str(), "discarded": discard, "kept_copy": kept.map(|k| k.display().to_string())}))
            }),
            "pdm_get_latest" => self.path(args).and_then(|p| {
                self.ask(format!("Get the latest version of {p} (the local copy is replaced)?"), by)?;
                let v = self.workspace.get_latest(&p).map_err(|e| e.to_string())?;
                Ok(json!({"path": p.as_str(), "version": v.number}))
            }),
            "pdm_cam_queue" => self.path(args).and_then(|p| {
                let pool = crate::cam_queue::pick_pool(args.get("pool").and_then(Value::as_str), self.cam_pool.as_deref())?;
                let post_out = args.get("post_out").and_then(Value::as_str);
                crate::cam_queue::check_offer(self.workspace.server())?;
                let then = post_out.map(|o| format!(", then post {o}")).unwrap_or_default();
                self.ask(format!("Queue a CAM build of {p} (its checked-in version) on pool {pool}{then}?"), by)?;
                let job = crate::cam_queue::queue_build(&*self.workspace, &pool, &p, post_out)?;
                Ok(crate::cam_queue::job_json(&job))
            }),
            "pdm_cam_queue_sheet" => (|| {
                let plan = args.get("plan").cloned().filter(Value::is_object).ok_or("`plan` is required: {dxf, job, operations}")?;
                let pool = crate::cam_queue::pick_pool(args.get("pool").and_then(Value::as_str), self.cam_pool.as_deref())?;
                let post_out = args.get("post_out").and_then(Value::as_str);
                crate::cam_queue::check_offer(self.workspace.server())?;
                let job_text = plan.get("job").and_then(Value::as_str).unwrap_or("?").to_string();
                let then = post_out.map(|o| format!(", then post {o}")).unwrap_or_default();
                self.ask(format!("Queue the CAM sheet job {job_text} on pool {pool}{then}?"), by)?;
                let job = crate::cam_queue::queue_sheet(&*self.workspace, &pool, plan, post_out)?;
                Ok(crate::cam_queue::job_json(&job))
            })(),
            "pdm_cam_pull" => (|| {
                let record = args.get("record").and_then(Value::as_str).ok_or("`record` is required: a program record's id from pdm_cam_programs")?;
                let dir = self.floor_dir.clone().ok_or("pulling programs needs floor_dir in the agent's configuration")?;
                let p = self.workspace.server().cam_program(record).map_err(|e| e.to_string())?;
                if !p.released() {
                    return Err(format!("{} isn't released to the floor; only programs the PE released are pulled", p.program));
                }
                let given = args.get("name").and_then(Value::as_str).unwrap_or(p.file_name());
                let name = pdm_agent_core::cam::plain_program_name(given).map_err(|e| e.to_string())?;
                let dest = dir.join(name);
                // Refused here, before the ask, when the file there is another job's or a changed copy.
                let earlier = pdm_agent_core::cam::check_floor_dest(self.workspace, &p, &dest, false).map_err(|e| e.to_string())?;
                let replacing = if earlier.is_some() { ", replacing this job's program pulled before" } else { "" };
                let released_by = p.release_by.as_deref().map(|b| format!(", released by {b}")).unwrap_or_default();
                let sheet = pdm_agent_core::cam::router_setup_sheet_of(&p.job).map(|s| format!(", with its setup sheet {} beside it", s.file_name())).unwrap_or_default();
                self.ask(format!("Pull the released program {} ({}{released_by}) to {}{sheet}{replacing}?", p.file_name(), p.job, dest.display()), by)?;
                let pulled = pdm_agent_core::cam::pull_program(self.workspace, record, &dest, false).map_err(|e| e.to_string())?;
                // The program is pulled. A setup sheet problem is reported, never a failed pull.
                let (setup_sheet, setup_note) = match pdm_agent_core::cam::pull_router_setup_sheet(self.workspace, &p, &dir, false) {
                    Ok(Some(pdm_agent_core::cam::SetupSheetPull::Pulled(file))) => (Some(file.display().to_string()), None),
                    Ok(Some(pdm_agent_core::cam::SetupSheetPull::Note(note))) => (None, Some(note)),
                    Ok(None) => (None, None),
                    Err(e) => (None, Some(e.to_string())),
                };
                let mut answer = json!({"pulled": pulled.program, "job": pulled.job, "file": pulled.file, "sha256": pulled.sha256, "read_only": true, "setup_sheet": setup_sheet});
                if let Some(note) = setup_note {
                    answer["setup_sheet_note"] = json!(note);
                }
                Ok(answer)
            })(),
            "pdm_cam_push" => self.path(args).and_then(|p| {
                let jobs_dir = self.cam_jobs_dir.clone().ok_or("no cam_jobs_dir in the agent's configuration")?;
                pdm_agent_core::cam::may_do_cam(self.workspace).map_err(|e| e.to_string())?;
                let number = self.item(&p)?.current.number;
                self.ask(format!("Build a CAM job for {p} from its checked-in version {number} (a pinned, read-only copy goes in the job folder)?"), by)?;
                let push = push_to_cam(self.workspace, self.registry, &jobs_dir, &p, None, self.shop_dir.as_ref()).map_err(|e| e.to_string())?;
                Ok(json!({
                    "job": push.job.display().to_string(),
                    "model": push.model.display().to_string(),
                    "step_copy": push.step_copy.as_ref().map(|s| json!({"pinned": s.pinned.display().to_string(), "refused": s.refused, "note": s.note})),
                    "place_note": push.place_note,
                    "rebuilt": push.rebuilt,
                    "version": push.number,
                    "connector": push.connector,
                    "repointed": push.result.get("repointed").cloned().unwrap_or(Value::Null),
                    "shop_checked": self.shop_dir.is_some(),
                    "server_record": cam_send_note(self.workspace),
                }))
            }),
            "pdm_split" => self.path(args).and_then(|p| {
                let item = self
                    .workspace
                    .server()
                    .find(&p)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("{p} is not in the PDM. Check the design in first, then split it."))?;
                let project = p.as_str().split('/').next().unwrap_or_default();
                self.ask(
                    format!("Split {p} (version {}) into parts? The agent adds or checks in one DXF item for each part in {project}/Parts/{}/.", item.current.number, p.stem()),
                    by,
                )?;
                let cli = pdm_agent_solidcraft::split::flow::InstalledCli::new(self.solidcraft_cli.clone()).with_rebuilt_bodies(self.solidcraft_rebuilt_bodies);
                let report = pdm_agent_solidcraft::split::flow::split_design(self.workspace, &p, &cli).map_err(|e| e.to_string())?;
                serde_json::to_value(&report).map_err(|e| e.to_string())
            }),
            "pdm_cam_refresh" => self.path(args).and_then(|p| {
                pdm_agent_core::cam::may_do_cam(self.workspace).map_err(|e| e.to_string())?;
                let number = self.item(&p)?.current.number;
                self.ask(format!("Bring the CAM jobs of {p} to its checked-in version {number}: replace each job's pinned copy, and import it again into each job?"), by)?;
                let done = pdm_agent_core::cam::refresh_jobs(self.workspace, self.registry, &p).map_err(|e| e.to_string())?;
                Ok(json!({
                    "jobs": done.iter().map(|r| json!({"job": r.job.as_str(), "pinned": r.pinned, "reimported": r.reimported, "note": r.note, "step_copy": r.step_copy, "place_note": r.place_note, "rebuilt": r.rebuilt})).collect::<Vec<_>>(),
                    "server_record": cam_send_note(self.workspace),
                }))
            }),
            "pdm_cam_sheet_job" => (|| {
                let jobs_dir = self.cam_jobs_dir.clone().ok_or("no cam_jobs_dir in the agent's configuration")?;
                pdm_agent_core::cam::may_do_cam(self.workspace).map_err(|e| e.to_string())?;
                let plan = args.get("plan").cloned().filter(Value::is_object).ok_or("`plan` is required: {dxf, job, operations}")?;
                let (dxf_p, _) = self.project_file(&plan, "dxf")?;
                let job_text = plan.get("job").and_then(Value::as_str).ok_or("the plan needs `job`, such as CAM/Sheets/Sheet 1/Sheet 1.camproj")?;
                let job = self.workspace.resolve(Path::new(job_text)).map_err(|e| e.to_string())?;
                if !job.key().starts_with(&format!("{}/", jobs_dir.key())) || !job.key().ends_with(".camproj") {
                    return Err(format!("the job must be a .camproj in the CAM jobs folder {jobs_dir}, not {job}"));
                }
                let kinds: Vec<String> = plan["operations"]
                    .as_array()
                    .map(|ops| ops.iter().map(|o| o["kind"].as_str().unwrap_or("?").replace('_', " ")).collect())
                    .unwrap_or_default();
                let target = if plan["mode"] == "router_3_stage" { "three router jobs with base" } else { "the sheet job" };
                self.ask(format!(
                    "Build {target} {job} from {dxf_p}, with {} operation(s): {}? (Depths from the model's layers; cut-outs last; nothing is posted.)",
                    kinds.len(),
                    kinds.join(", ")
                ), by)?;
                let push = push_sheet_to_cam(self.workspace, self.registry, &jobs_dir, &dxf_p, &job, plan, self.shop_dir.as_ref()).map_err(|e| e.to_string())?;
                let programs = push.result["programs"].as_array().map(|stages| {
                    stages.iter().cloned().map(|mut stage| {
                        let file = stage["job"].as_str().ok_or("the router stage has no job path")?;
                        let path = self.workspace.resolve(Path::new(file)).map_err(|e| e.to_string())?;
                        stage["job"] = json!(path.as_str());
                        Ok(stage)
                    }).collect::<Result<Vec<_>, String>>()
                }).transpose()?;
                Ok(json!({
                    "job": job.as_str(),
                    "file": push.job.display().to_string(),
                    "sheet": dxf_p.as_str(),
                    "sheet_version": push.sheet_number,
                    "programs": programs,
                    "setup_sheet": push.result["setup_sheet"],
                    "setup_sheet_file": push.setup_sheet_file,
                    "connector": push.connector,
                    "operations": push.result.get("operations").cloned().unwrap_or(Value::Null),
                    "template": push.result.get("template").cloned().unwrap_or(Value::Null),
                    "repointed": push.result.get("repointed").cloned().unwrap_or(Value::Null),
                    "shop_checked": self.shop_dir.is_some(),
                    "server_record": cam_send_note(self.workspace),
                }))
            })(),
            "pdm_cam_post" => self.path(args).and_then(|job| {
                let shop_dir = self.shop_dir.clone().ok_or("posting through the agent needs shop_dir in its configuration, so the posts can be checked")?;
                let jobs_dir = self.cam_jobs_dir.clone().ok_or("no cam_jobs_dir in the agent's configuration")?;
                if !job.key().starts_with(&format!("{}/", jobs_dir.key())) {
                    return Err(format!("{job} isn't in the CAM jobs folder {jobs_dir}"));
                }
                let name = args.get("out").and_then(Value::as_str).ok_or("`out` is required: the program's file name, such as Plate.sbp")?;
                let named = pdm_agent_core::cam::sheet_program_name(self.workspace, &job, name).map_err(|e| e.to_string())?;
                let out = program_path(self.workspace, &job, &named, self.program_extension.as_deref())?;
                // The user's own click may name a folder; an MCP client's out_dir is ignored.
                let (local_out, posted) = match (by, args.get("out_dir").and_then(Value::as_str)) {
                    (Caller::User, Some(dir)) => {
                        let file = program_in_folder(self.workspace, &job, dir, &named)?;
                        let shown = file.display().to_string();
                        (file, shown)
                    }
                    _ => (self.workspace.local_path(&out), out.as_str().to_string()),
                };
                let check = check_job(self.workspace, self.registry, &shop_dir, &job, None).map_err(|e| e.to_string())?;
                let replacing = if local_out.exists() { ", replacing the program already there" } else { "" };
                let note = if check.warnings.is_empty() { String::new() } else { format!("\n\nNote: {}", check.warnings.join("; ")) };
                let repointed: String = check
                    .repointed
                    .iter()
                    .map(|r| format!("\n\nThe job names {}, another computer's file. This computer's {} is used for this post only.", r.from, r.to))
                    .collect();
                self.ask(format!("Post the CAM job {job} to {posted}{replacing}, with the post {}?{note}{repointed}", pins_json(&check.posts).join(", ")), by)?;
                let done = post_job(self.workspace, self.registry, Some(&shop_dir), &job, &local_out, None, Some(&check.posts)).map_err(|e| e.to_string())?;
                let shop = done.shop.unwrap_or_default();
                Ok(json!({
                    "posted": posted,
                    "file": done.out.display().to_string(),
                    "record_id": done.record_id,
                    "posts": pins_json(&shop.posts),
                    "machines": shop.machines,
                    "warnings": shop.warnings,
                    "repointed": shop.repointed.iter().map(|r| json!({"setup": r.setup, "from": r.from, "to": r.to.as_str()})).collect::<Vec<_>>(),
                    "server_record": cam_send_note(self.workspace),
                }))
            }),
            "pdm_nest_sheet_pull" => (|| {
                let jobs_dir = self.cam_jobs_dir.clone().ok_or("no cam_jobs_dir in the agent's configuration")?;
                let id = args.get("nest").and_then(Value::as_str).ok_or("`nest` is required: the nest's id")?;
                let nest = self.workspace.server().nest(id).map_err(|e| e.to_string())?;
                if nest.status != "completed" {
                    return Err(format!("the nest is {}: only a completed nest has sheets", nest.status));
                }
                let have: Vec<u32> = nest.sheets.iter().map(|index| index + 1).collect();
                let listed = if have.is_empty() { "none".to_string() } else { have.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ") };
                let numbers = match args.get("sheet") {
                    None | Some(Value::Null) => have.clone(),
                    Some(v) => {
                        let n = v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or("`sheet` is a sheet number, such as 2")?;
                        if !have.contains(&n) {
                            return Err(format!("Sheet {n} is not on the nest {}. The nest has sheets {listed}.", nest.name));
                        }
                        vec![n]
                    }
                };
                if numbers.is_empty() {
                    return Err(format!("the nest {} has no sheets with a DXF", nest.name));
                }
                let folder = ProjectPath::new(&format!("{}/Nests/{}", jobs_dir.as_str(), plain_folder_name(&nest.name, &nest.id))).map_err(|e| e.to_string())?;
                let mut targets = Vec::new();
                for n in &numbers {
                    let [sidecar, old_sidecar] = pdm_agent_core::cam::nest_sidecar_names(&format!("Sheet {n}"));
                    targets.push(ProjectPath::new(&format!("{folder}/Sheet {n}.dxf")).map_err(|e| e.to_string())?);
                    targets.push(ProjectPath::new(&format!("{folder}/{sidecar}")).map_err(|e| e.to_string())?);
                    // A pull before 2026-12-08 wrote the old name. The check below refuses it too,
                    // so a folder never holds both names.
                    targets.push(ProjectPath::new(&format!("{folder}/{old_sidecar}")).map_err(|e| e.to_string())?);
                }
                for target in &targets {
                    if self.workspace.server().find(target).map_err(|e| e.to_string())?.is_some() {
                        return Err(format!(
                            "{target} is in the PDM already, from an earlier pull. A pull never replaces an item. Give the nest another name, or check the new sheet in over the old one by hand."
                        ));
                    }
                    if self.workspace.local_path(target).exists() {
                        return Err(format!("{target} is on this PC already, but not in the PDM. Move or delete it, then pull again."));
                    }
                }
                let mut downloads = Vec::new();
                for n in &numbers {
                    downloads.push((*n, self.workspace.server().nest_sheet_dxf(id, n - 1).map_err(|e| e.to_string())?));
                }
                let shown = numbers.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
                self.ask(format!("Pull sheet(s) {shown} of nest {} into {folder} and add them to the PDM?", nest.name), by)?;
                std::fs::create_dir_all(self.workspace.local_path(&folder)).map_err(|e| e.to_string())?;
                let mut plan = Vec::new();
                for (n, bytes) in downloads {
                    let dxf = ProjectPath::new(&format!("{folder}/Sheet {n}.dxf")).map_err(|e| e.to_string())?;
                    // The sheet's mounting holes (the nest's `MOUNT` layer) and the clearance
                    // they achieved, from the nest manifest; `null` when the nest placed none.
                    let mount = nest
                        .sheets
                        .iter()
                        .position(|s| *s + 1 == n)
                        .and_then(|pos| nest.sheet_mounts.get(pos).cloned().flatten());
                    let record = json!({
                        "nest": nest.id, "name": nest.name, "sheet": n,
                        "thickness_mm": nest.thickness_mm, "material": nest.material,
                        "mount": mount,
                    });
                    let [sidecar_name, _] = pdm_agent_core::cam::nest_sidecar_names(&format!("Sheet {n}"));
                    let sidecar = ProjectPath::new(&format!("{folder}/{sidecar_name}")).map_err(|e| e.to_string())?;
                    plan.push((dxf, bytes));
                    plan.push((sidecar, serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?));
                }
                let mut written = Vec::new();
                let mut added = Vec::new();
                if let Err(why) = self.write_and_add(plan, &mut written, &mut added) {
                    self.roll_back(&written);
                    let before = if added.is_empty() {
                        String::new()
                    } else {
                        format!(" Added before the failure: {}.", added.iter().map(|i: &Item| i.path.as_str()).collect::<Vec<_>>().join(", "))
                    };
                    return Err(format!("{why}.{before}"));
                }
                let sheets: Vec<Value> = added
                    .chunks(2)
                    .zip(&numbers)
                    .filter_map(|(pair, n)| match pair {
                        [dxf, sidecar] => Some(json!({
                            "sheet": n, "dxf": dxf.path.as_str(), "dxf_item": dxf.id,
                            "sidecar": sidecar.path.as_str(), "sidecar_item": sidecar.id,
                        })),
                        _ => None,
                    })
                    .collect();
                Ok(json!({"nest": nest.id, "name": nest.name, "folder": folder.as_str(), "thickness_mm": nest.thickness_mm, "sheets": sheets}))
            })(),
            "pdm_open" => self.path(args).and_then(|p| {
                let read_only = flag("read_only");
                let file = self.workspace.local_path(&p);
                self.ask(format!("Open {p}{} in its program?", if read_only { " read-only" } else { "" }), by)?;
                let c = self.registry.for_path(&file).ok_or_else(|| format!("no connector handles {p}"))?;
                let id = c.info().id.clone();
                c.open(&file, read_only).map_err(|e| format!("{id}: {e}"))?;
                Ok(json!({"opened": p.as_str(), "with": id, "read_only": read_only}))
            }),
            _ => return None,
        })
    }
}

/// What the PDM's MCP server tells a client about itself.
pub const INSTRUCTIONS: &str = concat!(
    "The PDM on this computer. Read tools answer at once. Tools that change anything ",
    "(add, check out, check in, undo a check-out, get the latest, open, build or post a CAM job, or pull a nest's sheets) ",
    "wait for the user to click Allow in the PDM agent's own prompt; a denied call changed ",
    "nothing. A CAM job is posted only with the shop's checked-in, current posts. Paths are ",
    "project paths like `Project A/Bracket.sc`, or local file paths."
);

/// The PDM's MCP tools. The same list whether or not the agent is ready.
pub fn tool_list() -> Vec<Tool> {
    let p = || json!({"path": path_arg()});
    vec![
        tool("pdm_status", "Every local copy: version, the server's version, checked out, changed.", schema(json!({}), &[]), true),
        tool("pdm_search", "Items whose project path contains the text.", schema(json!({"query": {"type": "string"}}), &[]), true),
        tool("pdm_item", "One item: current version, who has it checked out, the local copy.", schema(p(), &["path"]), true),
        tool(
            "pdm_properties",
            "One item's design properties: the design's text, the server's text, the last agreed text, and what the next check-out or check-in does with each key.",
            schema(p(), &["path"]),
            true,
        ),
        tool("pdm_history", "Every kept version of an item.", schema(p(), &["path"]), true),
        tool("pdm_bom", "What the item's current version uses (linked parts and their versions).", schema(p(), &["path"]), true),
        tool("pdm_where_used", "Items whose current version uses this item.", schema(p(), &["path"]), true),
        tool("pdm_connectors", "The programs the agent works with, their state and what they can do.", schema(json!({}), &[]), true),
        tool("pdm_cam_jobs", "CAM jobs built from PDM pieces (the piece version each pins, and the current one) and sheet jobs (the nested sheet each was built from, its operations).", schema(json!({}), &[]), true),
        tool(
            "pdm_cam_programs",
            "Posted CAM programs this account may see (the shop floor: those the PE released), and the programs pulled to this PC: as released, changed here, withdrawn, or replaced by a newer release.",
            schema(json!({"job": {"type": "string"}}), &[]),
            true,
        ),
        tool(
            "pdm_cam_queue",
            "Queue a CAM build of a piece's checked-in version on the PDM server, for a CAM PC's runner. With post_out, the runner posts the program too. The pool is pool, else the configured runner_pool. Asks the user.",
            schema(
                json!({
                    "path": path_arg(),
                    "pool": {"type": "string", "description": "The pool of CAM PCs, such as cam. Default: the configured runner_pool"},
                    "post_out": {"type": "string", "description": "Post the program after the build, under this file name, such as Plate.sbp"}
                }),
                &["path"],
            ),
            false,
        ),
        tool(
            "pdm_cam_queue_sheet",
            "Queue a CAM sheet job from a plan (as pdm_cam_sheet_job takes it) on the PDM server, for a CAM PC's runner. The pool and post_out work as in pdm_cam_queue. Asks the user.",
            schema(
                json!({
                    "plan": {"type": "object", "description": "The plan, as pdm_cam_sheet_job takes it"},
                    "pool": {"type": "string", "description": "The pool of CAM PCs. Default: the configured runner_pool"},
                    "post_out": {"type": "string", "description": "Post the program after the build, under this file name, such as Sheet 1.sbp"}
                }),
                &["plan"],
            ),
            false,
        ),
        tool(
            "pdm_cam_queued",
            "CAM jobs this PC queued on the PDM server: each job's status, read again from the server, and the CAM PC that has it.",
            schema(json!({}), &[]),
            true,
        ),
        tool(
            "pdm_cam_pull",
            "Pull a released CAM program (by its record id) into the floor folder, read-only. Never overwrites a file changed on this PC or another job's program. A router program also brings its setup sheet (the program order and the hold-down steps) into the same folder. Asks the user.",
            schema(json!({"record": {"type": "string"}, "name": {"type": "string"}}), &["record"]),
            false,
        ),
        tool("pdm_cam_status", "A CAM job's state: format, machine, operations, report; whether a window has it open.", schema(p(), &["path"]), true),
        tool("pdm_cam_push", "Build a CAM job for a piece from its checked-in version (never the working copy). Asks the user.", schema(p(), &["path"]), false),
        tool("pdm_split", "Split a SolidCraft design in the PDM into parts: one DXF item for each group of bodies that are the same flat panel. Reads the design's checked-in version, never the working copy. Asks the user.", schema(p(), &["path"]), false),
        tool(
            "pdm_cam_refresh",
            "Bring a piece's CAM jobs to its current checked-in version: replace each job's pinned copy, and have the CAM program import it again into the job. Asks the user.",
            schema(p(), &["path"]),
            false,
        ),
        tool(
            "pdm_cam_sheet_features",
            "Read a nested sheet DXF as CamCraft will cut it: every contour with its id, layer, role (mount / outline / feature / unknown), depth from the model's layer (MOUNT, OUTLINE and THROUGH = through, DEPTH_<mm> = blind), circle diameter, size and centre (the centre of each contour's box in mm from the sheet DXF's 0,0 corner); and the sheet template's tools. Use the ids in pdm_cam_sheet_job. Changes nothing.",
            schema(
                json!({
                    "dxf": {"type": "string", "description": "The nested sheet DXF, a project path"},
                    "sheet": {
                        "type": "object",
                        "description": "Optional. The sheet, mm: length along X, width along Y, thickness. Left out, the size comes from the sheet's STOCK border and the thickness from the nest (Sheet N.nest beside the DXF, which pdm_nest_sheet_pull writes). Given, it must match both.",
                        "properties": {"length": {"type": "number"}, "width": {"type": "number"}, "thickness": {"type": "number"}},
                        "required": ["length", "width", "thickness"]
                    }
                }),
                &["dxf"],
            ),
            true,
        ),
        tool(
            "pdm_cam_template_tools",
            "List the sheet template's tools (name and diameter), without a sheet. Changes nothing.",
            schema(json!({}), &[]),
            true,
        ),
        tool(
            "pdm_cam_sheet_job",
            "Build a CamCraft sheet job from a plan. With mode router_3_stage, saves one numbered job per stage the plan uses (mount_holes, then holes/pocket/inside_cut_out, then cut_out; a stage with no contours is skipped and the programs renumber) and returns the setup sheet. Use mount_holes for MOUNT, holes/pocket/inside_cut_out for THROUGH and DEPTH_<mm>, and cut_out for OUTLINE. Single job operations: holes (round contours, cut inside), pockets (blind contours, to the model's depth: with sheet.pockets on `pocket` (auto on CamCraft 0.29.0+), one 2D Pocket per operation that also takes the islands inside its pockets, reported as islands_added; on `circular`, round pockets only) and cut-outs (OUTLINE and THROUGH contours, through, held by tabs by part size (the shop's bands; vacuum past the last), or one hold the plan names; smallest parts first, inside cut-outs before any part is freed; always last; they ramp in along the cut at the shop's angle for the material and tool, with no lead, and their tool must be no wider than the gap the nest left between parts, pdm_cam_sheet_features' part_gap). The agent checks the plan against the sheet first and names every problem; machine, post, tools, work zero and through-cut allowance come from the shop's template and settings. Saves the job only: post it with pdm_cam_post. Asks the user.",
            schema(
                json!({
                    "plan": {
                        "type": "object",
                        "properties": {
                            "dxf": {"type": "string", "description": "The nested sheet DXF, a project path"},
                            "job": {"type": "string", "description": "The job to save, a .camproj in the CAM jobs folder; never one that exists"},
                            "sheet": {"type": "object", "description": "Optional. Left out, the size comes from the sheet's STOCK border and the thickness from the nest (Sheet N.nest beside the DXF, which pdm_nest_sheet_pull writes). Given, it must match both.", "properties": {"length": {"type": "number"}, "width": {"type": "number"}, "thickness": {"type": "number"}}, "required": ["length", "width", "thickness"]},
                            "material": {"type": "string", "enum": ["mdf", "plywood", "hardwood", "softwood", "acrylic", "hdpe", "plastics_pom", "aluminium_6061", "mild_steel", "stainless_304", "grey_cast_iron", "brass"], "description": "The sheet's material, a CamCraft word (none for particleboard, melamine or HPL): picks each tool's feed and stepdown from the shop's tool library (its row for the material, else its default row; the spindle speed too where the tool has a row for it), and the shop's cut-out ramp and plunge feed. Default: each tool's default row and the shop's default ramp and plunge"},
                            "mode": {"type": "string", "enum": ["single", "router_3_stage"]},
                            "operations": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "kind": {"type": "string", "enum": ["mount_holes", "holes", "pocket", "inside_cut_out", "cut_out"]},
                                        "tool": {"type": "string", "description": "A tool of the sheet template, by name (pdm_cam_sheet_features lists them)"},
                                        "chains": {"type": "array", "items": {"type": "string"}, "description": "Contour ids from pdm_cam_sheet_features"},
                                        "depth": {"description": "Only for contours whose layer gives no depth: \"through\" or mm. A depth that disagrees with the model's is refused."},
                                        "hold": {"type": "string", "enum": ["vacuum", "tabs", "onion_skin"], "description": "Cut-outs only: one hold for all its parts (vacuum = the table alone, cut fully through). Default: tabs by part size from the shop's bands, else the shop default"},
                                        "through_allowance_mm": {"type": "number", "description": "Through holes and cut-outs only: how far below the sheet to cut, mm (0 to 5). Default: the shop setting"}
                                    },
                                    "required": ["kind", "tool", "chains"]
                                }
                            }
                        },
                        "required": ["dxf", "job", "operations"]
                    }
                }),
                &["plan"],
            ),
            false,
        ),
        tool(
            "pdm_cam_post",
            "Post a CAM job (in the CAM jobs folder) to an NC program in the job's own folder. Only when every post the job reads is the shop's checked-in, current version; the prompt names them. For a sheet job, the agent puts the nest name in front of the program name, so Sheet 1.sbp becomes <nest name> Sheet 1.sbp. A name that already starts with the nest name is kept. Asks the user.",
            schema(
                json!({
                    "path": {"type": "string", "description": "The CAM job, such as CAM/Project A/Plate/Plate.camproj"},
                    "out": {"type": "string", "description": "The program's file name with its type, such as Plate.sbp; it goes in the job's folder"}
                }),
                &["path", "out"],
            ),
            false,
        ),
        tool(
            "pdm_nest_sheet_pull",
            "Pull a completed nest's sheets into the CAM jobs folder: one DXF and one record per sheet. The CAM jobs folder must be a project on the PDM server. Asks the user.",
            schema(
                json!({
                    "nest": {"type": "string", "description": "The nest's id"},
                    "sheet": {"type": "integer", "minimum": 1, "description": "One sheet number, from 1. Without it, every sheet with a DXF is pulled"}
                }),
                &["nest"],
            ),
            false,
        ),
        tool("pdm_add", "Put a local file under the PDM as a new item, after the files it links that are not in the PDM yet. Asks the user.", schema(p(), &["path"]), false),
        tool("pdm_check_out", "Check out an item (writable, nobody else can check in). Asks the user.", schema(p(), &["path"]), false),
        tool(
            "pdm_take_over",
            "Take over your own check-out of an item from the web portal or another PC. Asks the user.",
            schema(p(), &["path"]),
            false,
        ),
        tool(
            "pdm_check_in",
            "Check in a checked-out item as a new version. Refused while its program has unsaved changes. Asks the user. A file it links that has changes that are not checked in refuses the check-in. If design properties changed in the design and on the server, an MCP call is refused with the keys and both values. Call again with properties.",
            schema(
                json!({
                    "path": path_arg(),
                    "keep_checked_out": {"type": "boolean"},
                    "properties": {"type": "string", "enum": ["design", "server"], "description": "For design properties that changed in the design and on the server: keep the design's value or the server's value for every such key. Only after a check-in was refused for them."}
                }),
                &["path"],
            ),
            false,
        ),
        tool(
            "pdm_undo_check_out",
            "Give a check-out back. Local changes are kept unless discard_changes. A discard moves the changed file to .pdm-agent/recovered first. Asks the user.",
            schema(json!({"path": path_arg(), "discard_changes": {"type": "boolean"}}), &["path"]),
            false,
        ),
        tool("pdm_get_latest", "Bring the local copy to the current version, read-only. Asks the user.", schema(p(), &["path"]), false),
        tool(
            "pdm_open",
            "Open the local copy in its program (read-only if asked). Asks the user.",
            schema(json!({"path": path_arg(), "read_only": {"type": "boolean"}}), &["path"]),
            false,
        ),
    ]
}

impl Handler for PdmTools<'_, '_> {
    fn server_info(&self) -> (String, String) {
        ("pdm-agent".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn instructions(&self) -> Option<String> {
        Some(INSTRUCTIONS.into())
    }

    fn tools(&mut self) -> Vec<Tool> {
        tool_list()
    }

    fn call(&mut self, name: &str, args: &Value) -> Option<ToolOutput> {
        // A long-running agent keeps its check-outs alive. Warnings go to stderr: stdout is the
        // MCP channel.
        if let Some(renewals) = self.workspace.renew_leases_if_due(pdm_agent_core::workspace::RENEW_EVERY) {
            crate::pdm::report_renewals(&renewals);
        }
        let result = match self.read_tool(name, args) {
            Some(r) => r,
            None => self.change_tool(name, args, Caller::Mcp)?,
        };
        Some(match result {
            Ok(v) => ToolOutput::ok(v),
            Err(e) => ToolOutput::error(e),
        })
    }
}

/// The MCP server when the agent can't act: not signed in, the server unreachable, the agent not
/// running. It still says who it is and lists the tools; every tool call answers `why`.
pub struct NotReady {
    pub why: String,
}

impl Handler for NotReady {
    fn server_info(&self) -> (String, String) {
        ("pdm-agent".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn instructions(&self) -> Option<String> {
        Some(INSTRUCTIONS.into())
    }

    fn tools(&mut self) -> Vec<Tool> {
        tool_list()
    }

    fn call(&mut self, name: &str, _args: &Value) -> Option<ToolOutput> {
        tool_list().iter().any(|t| t.name == name).then(|| ToolOutput::error(self.why.clone()))
    }
}


/// The step's name in `pdm_properties`: "same", "push", "pull" or "ask".
fn step_name(step: Step) -> &'static str {
    match step {
        Step::Agree => "same",
        Step::Push => "push",
        Step::Pull => "pull",
        Step::Conflict => "ask",
    }
}

/// `pdm_properties`' answer for one item's design properties.
fn properties_json(view: &PropertiesView) -> Value {
    json!({
        "path": view.path.as_str(),
        "on": view.on,
        "keys": view.keys.iter().map(|k| json!({
            "key": k.key,
            "design": k.design,
            "server": k.server,
            "agreed": k.agreed,
            "next": k.step.map(step_name),
            "waiting_push": k.waiting_push,
            "waiting_pull": k.waiting_pull,
            "skipped": k.skipped,
        })).collect::<Vec<Value>>(),
        "design_part_number": view.design_part_number,
        "item_part_number": view.item_part_number,
        "part_number_expression": view.part_number_expression,
        "notes": view.notes,
    })
}

/// The desktop's questions (a tray or Explorer action) for keys that changed on both sides. For each key,
/// Yes keeps the design's value. No asks about the server's value: Yes keeps it, and No stops the check-in
/// with nothing changed. A prompt that fails answers No, so it never picks a side.
fn choose_on_desktop(approver: &dyn Approver, path: &ProjectPath, conflicts: &[Conflict]) -> Option<BTreeMap<String, Side>> {
    let list: Vec<String> = conflicts.iter().map(|c| format!("{}: design \"{}\", server \"{}\"", c.key, c.design, c.server)).collect();
    let list = list.join("\n");
    let mut chosen = BTreeMap::new();
    for c in conflicts {
        let design_question = format!(
            "{path}: these design properties changed in the design and on the server:\n\n{list}\n\nKeep the design's value of {}, \"{}\"?\n\nYes sends it to the server. No asks about the server's value.",
            c.key, c.design
        );
        if approver.confirm(&design_question) {
            chosen.insert(c.key.clone(), Side::Design);
            continue;
        }
        let server_question = format!(
            "{path}: keep the server's value of {}, \"{}\"?\n\nYes writes it into the design before the check-in. No stops the check-in, and nothing changes.",
            c.key, c.server
        );
        if !approver.confirm(&server_question) {
            return None;
        }
        chosen.insert(c.key.clone(), Side::Server);
    }
    Some(chosen)
}

/// The choice of an MCP call that named a side: that side for every conflict, only when the Allow prompt
/// showed each conflict with the same texts. Else `None`, and the check-in stops.
fn mcp_choice(choice: Option<Side>, shown: &[Conflict], conflicts: &[Conflict]) -> Option<BTreeMap<String, Side>> {
    let side = choice?;
    if conflicts.iter().any(|c| !shown.contains(c)) {
        return None;
    }
    Some(conflicts.iter().map(|c| (c.key.clone(), side)).collect())
}

/// Send the waiting CAM records; what happened, for a tool's answer.
fn cam_send_note(ws: &Workspace) -> Value {
    match pdm_agent_core::cam::send_cam_records(ws) {
        Ok(sent) => json!({"sent": sent.sent, "waiting": sent.waiting, "why": sent.why, "refused": sent.refused.iter().map(|(id, why)| json!({"id": id, "why": why})).collect::<Vec<_>>()}),
        Err(e) => json!({"error": e.to_string()}),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use pdm_agent_core::server::BomType;
    use super::*;
    use pdm_agent_core::config::AgentConfig;
    use pdm_agent_core::files::FilesConnector;
    use pdm_agent_core::links::{DesignLinks, FileLink};
    use pdm_agent_core::props::{DesignProperties, DesignValues, SYNCED};
    use std::sync::Arc;
    use pdm_agent_core::server::{Holder, Link, LinkKind, MemoryServer, Server};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Answers from a script, and remembers each question.
    struct Scripted {
        answers: RefCell<Vec<bool>>,
        asked: Rc<RefCell<Vec<String>>>,
    }

    impl Approver for Scripted {
        fn approve(&self, q: &str) -> bool {
            self.asked.borrow_mut().push(q.to_string());
            let mut a = self.answers.borrow_mut();
            if a.is_empty() { false } else { a.remove(0) }
        }
    }

    fn registry() -> Registry {
        let c = AgentConfig::from_toml("[[connector]]\nid = \"drawings\"\nkind = \"files\"\nextensions = [\"pdf\"]\nprogram = \"C:/no/viewer.exe\"\n").unwrap();
        Registry::new(vec![Box::new(FilesConnector::from_config(&c.connectors[0]))])
    }

    fn me() -> Holder {
        Holder { user: "designer".into(), host: "PC1".into() }
    }

    #[test]
    fn read_tools_answer_and_change_tools_wait_for_allow() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let part = server.add(&ProjectPath::new("Parts/Pin.sc").unwrap(), b"pin", &me(), &[]).unwrap();
        server
            .add(&ProjectPath::new("Asm/Hinge.sc").unwrap(), b"hinge", &me(), &[Link { item: part.id.clone(), version: part.current.id.clone(), kind: LinkKind::Model, bom_type: BomType::Normal }])
            .unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![false, true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let names: Vec<String> = tools.tools().into_iter().map(|t| t.name).collect();
        assert!(names.iter().all(|n| n.starts_with("pdm_") && !n.contains('.')), "{names:?}");

        let found = tools.call("pdm_search", &json!({"query": "hinge"})).unwrap();
        assert_eq!(found.structured.unwrap()["items"][0]["path"], "Asm/Hinge.sc");
        let bom = tools.call("pdm_bom", &json!({"path": "Asm/Hinge.sc"})).unwrap().structured.unwrap();
        assert_eq!(bom["uses"][0]["path"], "Parts/Pin.sc");
        let used = tools.call("pdm_where_used", &json!({"path": "Parts/Pin.sc"})).unwrap().structured.unwrap();
        assert_eq!(used["used_by"][0]["path"], "Asm/Hinge.sc");
        assert!(asked.borrow().is_empty(), "read tools never ask");

        // Denied: nothing changes, and the client is told.
        let out = tools.call("pdm_check_out", &json!({"path": "Asm/Hinge.sc"})).unwrap();
        assert!(out.is_error && out.text.contains("Denied") && out.text.contains("Nothing was changed"), "{}", out.text);
        assert!(server.find(&ProjectPath::new("Asm/Hinge.sc").unwrap()).unwrap().unwrap().lease.is_none());

        // Allowed: done.
        let out = tools.call("pdm_check_out", &json!({"path": "Asm/Hinge.sc"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(asked.borrow().len(), 2);
        assert!(asked.borrow()[1].contains("Check out Asm/Hinge.sc"), "{:?}", asked.borrow());
        assert!(server.find(&ProjectPath::new("Asm/Hinge.sc").unwrap()).unwrap().unwrap().lease.is_some());
        let status = tools.call("pdm_status", &json!({})).unwrap().structured.unwrap();
        assert_eq!(status["files"].as_array().unwrap().len(), 2, "the assembly and its part are local now");
    }

    #[test]
    fn check_in_asks_for_the_action_and_for_saved_when_no_program_can_tell() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let drawing = ProjectPath::new("Bracket.pdf").unwrap();
        std::fs::write(ws.local_path(&drawing), b"v1").unwrap();
        ws.add(&drawing).unwrap();
        ws.check_out(&drawing).unwrap();
        std::fs::write(ws.local_path(&drawing), b"v2").unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        // Allow the check-in, then say "no, not saved".
        let approver = Scripted { answers: RefCell::new(vec![true, false]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
        let out = tools.call("pdm_check_in", &json!({"path": "Bracket.pdf"})).unwrap();
        assert!(out.is_error && out.text.contains("can't tell whether"), "{}", out.text);
        assert_eq!(asked.borrow().len(), 2);
        assert!(asked.borrow()[1].starts_with("Is ") && asked.borrow()[1].contains("saved"), "{:?}", asked.borrow());
        assert_eq!(server.find(&drawing).unwrap().unwrap().current.number, 1);
    }

    /// The links of a fake design type (`.lk`): its bytes are JSON with a `links` list, as in the core's tests.
    struct LkLinks;

    impl DesignLinks for LkLinks {
        fn extensions(&self) -> Vec<String> {
            vec!["lk".into()]
        }

        fn read(&self, bytes: &[u8]) -> Result<Vec<FileLink>, String> {
            let v: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            let links = v["links"].as_array().into_iter().flatten().filter_map(Value::as_str);
            Ok(links.map(|path| FileLink { path: path.to_string(), from_drawing: false, count: 1, bom_type: BomType::Normal, unknown_bom_type: None }).collect())
        }
    }

    #[test]
    fn pdm_add_asks_with_the_linked_file_it_adds_first_and_says_it_back() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_design_links(vec![Arc::new(LkLinks)]);
        for (path, bytes) in [("Parts/Pin.sc", b"pin".to_vec()), ("Asm/Hinge.lk", br#"{"links": ["../Parts/Pin.sc"]}"#.to_vec())] {
            let file = ws.local_path(&ProjectPath::new(path).unwrap());
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        // Denied first, then allowed.
        let approver = Scripted { answers: RefCell::new(vec![false, true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_add", &json!({"path": "Asm/Hinge.lk"})).unwrap();
        assert!(out.is_error && out.text.contains("Denied"), "{}", out.text);
        assert!(server.find(&ProjectPath::new("Asm/Hinge.lk").unwrap()).unwrap().is_none());
        assert!(server.find(&ProjectPath::new("Parts/Pin.sc").unwrap()).unwrap().is_none(), "a denied add adds nothing");
        assert!(asked.borrow()[0].contains("It first adds the files the design links that are not in the PDM yet: Parts/Pin.sc."), "{:?}", asked.borrow());

        let out = tools.call("pdm_add", &json!({"path": "Asm/Hinge.lk"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let answer = out.structured.unwrap();
        assert_eq!(answer["added_first"], json!(["Parts/Pin.sc"]));
        let references = answer["references"].as_array().unwrap();
        assert!(references.iter().any(|line| line.as_str().unwrap().contains("Parts/Pin.sc")), "{answer}");
        assert!(server.find(&ProjectPath::new("Parts/Pin.sc").unwrap()).unwrap().is_some());
        assert!(server.find(&ProjectPath::new("Asm/Hinge.lk").unwrap()).unwrap().is_some());
    }

    #[test]
    fn a_user_action_asks_nothing_and_an_mcp_check_out_still_asks() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let hinge = ProjectPath::new("Hinge.sc").unwrap();
        std::fs::write(ws.local_path(&hinge), b"hinge").unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let added = tools.change_tool("pdm_add", &json!({"path": "Hinge.sc"}), Caller::User).unwrap();
        assert!(added.is_ok(), "{added:?}");
        assert!(asked.borrow().is_empty(), "a user's click asks nothing: {:?}", asked.borrow());
        assert!(server.find(&hinge).unwrap().is_some());

        let out = tools.call("pdm_check_out", &json!({"path": "Hinge.sc"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(asked.borrow().len(), 1, "an MCP client's check-out still asks once");
    }

    #[test]
    fn pdm_take_over_asks_and_moves_the_lease() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let hinge = ProjectPath::new("Hinge.sc").unwrap();
        std::fs::write(ws.local_path(&hinge), b"hinge").unwrap();
        ws.add(&hinge).unwrap();
        let item = server.find(&hinge).unwrap().unwrap().id;
        server.lease_as(&item, &Holder { user: me().user, host: "browser-pc".into() });
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));

        // Refused: the lease stays on the other computer.
        {
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(DenyAll), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let out = tools.call("pdm_take_over", &json!({"path": "Hinge.sc"})).unwrap();
            assert!(out.is_error && out.text.contains("Denied") && out.text.contains("Nothing was changed"), "{}", out.text);
        }
        assert_eq!(server.find(&hinge).unwrap().unwrap().lease.unwrap().holder.host, "browser-pc");

        // Allowed: the lease moves to this computer, and the question names where it was.
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
        let out = tools.call("pdm_take_over", &json!({"path": "Hinge.sc"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(asked.borrow().len(), 1, "{:?}", asked.borrow());
        assert!(asked.borrow()[0].starts_with("An MCP client") && asked.borrow()[0].contains("Take over your check-out of Hinge.sc from browser-pc?"), "{:?}", asked.borrow());
        assert_eq!(out.structured.unwrap()["checked_out"], "Hinge.sc");
        assert_eq!(server.find(&hinge).unwrap().unwrap().lease.unwrap().holder.host, me().host);
        assert!(ws.state().get(&hinge).unwrap().checked_out);
    }

    #[test]
    fn unknown_tools_and_bad_paths() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(DenyAll), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
        assert!(tools.call("pdm_release", &json!({})).is_none(), "release is never a tool");
        let out = tools.call("pdm_item", &json!({})).unwrap();
        assert!(out.is_error && out.text.contains("`path` is required"));
        let out = tools.call("pdm_item", &json!({"path": "Nope.sc"})).unwrap();
        assert!(out.is_error && out.text.contains("isn't in the PDM"));
    }

    /// A server with one nest named "Panel A" (sheets 1 and 2 have DXFs), with the nest's status.
    fn nest_bed(status: &str) -> (tempfile::TempDir, MemoryServer) {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let info = pdm_agent_core::server::NestInfo {
            id: "n1".into(),
            name: "Panel A".into(),
            status: status.into(),
            thickness_mm: Some(18.0),
            material: Some("Birch ply".into()),
            sheet_mounts: vec![None, None],
            sheets: vec![0, 1],
        };
        server.add_nest(info, vec![(0, b"DXF ONE".to_vec()), (1, b"DXF TWO".to_vec())]);
        (root, server)
    }

    fn panel_folder(root: &tempfile::TempDir) -> std::path::PathBuf {
        root.path().join("CAM").join("Nests").join("Panel A")
    }

    #[test]
    fn nest_sheet_pull_writes_every_sheet_and_adds_it_to_the_pdm() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(asked.borrow().len(), 1, "one ask for the whole pull");

        let folder = panel_folder(&root);
        assert_eq!(std::fs::read(folder.join("Sheet 1.dxf")).unwrap(), b"DXF ONE");
        assert_eq!(std::fs::read(folder.join("Sheet 2.dxf")).unwrap(), b"DXF TWO");
        let sidecar: Value = serde_json::from_slice(&std::fs::read(folder.join("Sheet 1.nest")).unwrap()).unwrap();
        assert_eq!(sidecar, json!({"nest": "n1", "name": "Panel A", "sheet": 1, "thickness_mm": 18.0, "material": "Birch ply", "mount": null}));
        let sidecar2: Value = serde_json::from_slice(&std::fs::read(folder.join("Sheet 2.nest")).unwrap()).unwrap();
        assert_eq!(sidecar2["sheet"], 2);

        for file in ["CAM/Nests/Panel A/Sheet 1.dxf", "CAM/Nests/Panel A/Sheet 1.nest", "CAM/Nests/Panel A/Sheet 2.dxf", "CAM/Nests/Panel A/Sheet 2.nest"] {
            let item = server.find(&ProjectPath::new(file).unwrap()).unwrap().unwrap_or_else(|| panic!("{file} is not an item"));
            assert_eq!(item.current.number, 1, "{file} is version 1");
        }

        let answer = out.structured.unwrap();
        assert_eq!(answer["nest"], "n1");
        assert_eq!(answer["name"], "Panel A");
        assert_eq!(answer["folder"], "CAM/Nests/Panel A");
        assert_eq!(answer["thickness_mm"], 18.0);
        let sheets = answer["sheets"].as_array().unwrap();
        assert_eq!(sheets.len(), 2);
        let dxf1 = server.find(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.dxf").unwrap()).unwrap().unwrap();
        let side1 = server.find(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.nest").unwrap()).unwrap().unwrap();
        assert_eq!(sheets[0]["sheet"], 1);
        assert_eq!(sheets[0]["dxf"], "CAM/Nests/Panel A/Sheet 1.dxf");
        assert_eq!(sheets[0]["dxf_item"], dxf1.id.as_str());
        assert_eq!(sheets[0]["sidecar"], "CAM/Nests/Panel A/Sheet 1.nest");
        assert_eq!(sheets[0]["sidecar_item"], side1.id.as_str());
        assert_eq!(sheets[1]["sheet"], 2);
    }

    #[test]
    fn a_pulled_sheet_sidecar_carries_the_mount_holes_the_nest_placed() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let info = pdm_agent_core::server::NestInfo {
            id: "n3".into(),
            name: "Panel A".into(),
            status: "completed".into(),
            thickness_mm: Some(18.0),
            material: Some("Birch ply".into()),
            sheet_mounts: vec![
                Some(pdm_agent_core::server::NestMount {
                    outside_tool_diameter_mm: None,
                    holes: vec![
                        pdm_agent_core::server::NestMountHole { x: 20.0, y: 20.0, diameter_mm: 8.0 },
                        pdm_agent_core::server::NestMountHole { x: 2418.4, y: 1199.2, diameter_mm: 8.0 },
                    ],
                    achieved_clearance_mm: Some(12.5),
                    enough_room: true,
                    note: None,
                }),
                None,
            ],
            sheets: vec![0, 1],
        };
        server.add_nest(info, vec![(0, b"DXF ONE".to_vec()), (1, b"DXF TWO".to_vec())]);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n3"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let folder = panel_folder(&root);
        // The holes the nest placed on the sheet ride in its sidecar, for the CAM side to read.
        let sidecar: Value = serde_json::from_slice(&std::fs::read(folder.join("Sheet 1.nest")).unwrap()).unwrap();
        assert_eq!(
            sidecar["mount"],
            json!({
                "holes": [
                    {"x": 20.0, "y": 20.0, "diameter_mm": 8.0},
                    {"x": 2418.4, "y": 1199.2, "diameter_mm": 8.0},
                ],
                "achieved_clearance_mm": 12.5,
                "enough_room": true,
                "note": null,
            })
        );
        let sidecar2: Value = serde_json::from_slice(&std::fs::read(folder.join("Sheet 2.nest")).unwrap()).unwrap();
        assert!(sidecar2["mount"].is_null(), "a sheet the nest placed no hole on says null");
    }

    #[test]
    fn nest_sheet_pull_with_a_sheet_pulls_only_that_sheet() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1", "sheet": 2})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let folder = panel_folder(&root);
        assert_eq!(std::fs::read(folder.join("Sheet 2.dxf")).unwrap(), b"DXF TWO");
        assert!(folder.join("Sheet 2.nest").is_file());
        assert!(!folder.join("Sheet 1.dxf").exists());
        assert!(!folder.join("Sheet 1.nest").exists());
        let answer = out.structured.unwrap();
        let sheets = answer["sheets"].as_array().unwrap();
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0]["sheet"], 2);
    }

    #[test]
    fn a_nest_that_is_not_completed_is_refused() {
        let (root, server) = nest_bed("cutting");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("the nest is cutting: only a completed nest has sheets"), "{}", out.text);
        assert!(!root.path().join("CAM").join("Nests").exists(), "nothing was written");
    }

    #[test]
    fn an_unknown_sheet_is_refused_naming_the_sheets() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1", "sheet": 3})).unwrap();
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains('1') && out.text.contains('2'), "the answer names the sheets the nest has: {}", out.text);
        assert!(!panel_folder(&root).exists(), "nothing was written");
    }

    #[test]
    fn an_existing_target_file_is_refused_before_anything_is_written() {
        let (root, server) = nest_bed("completed");
        let folder = panel_folder(&root);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Sheet 1.dxf"), b"old").unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("Sheet 1.dxf") && out.text.contains("is on this PC already, but not in the PDM. Move or delete it, then pull again."), "{}", out.text);
        assert_eq!(std::fs::read(folder.join("Sheet 1.dxf")).unwrap(), b"old", "the file on disk is kept");
        assert!(!folder.join("Sheet 2.dxf").exists(), "nothing else was written");
        assert!(!folder.join("Sheet 1.nest").exists(), "nothing else was written");
        assert!(asked.borrow().is_empty(), "refused before the ask");
    }

    #[test]
    fn an_existing_pdm_item_at_a_target_path_is_refused_before_anything_is_written() {
        let (root, server) = nest_bed("completed");
        server.add(&ProjectPath::new("CAM/Nests/Panel A/Sheet 2.dxf").unwrap(), b"x", &me(), &[]).unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("Sheet 2.dxf is in the PDM already, from an earlier pull. A pull never replaces an item."), "{}", out.text);
        assert!(!panel_folder(&root).join("Sheet 1.dxf").exists(), "nothing was written");
        assert!(!panel_folder(&root).join("Sheet 2.dxf").exists(), "nothing was written");
    }

    #[test]
    fn nest_sheet_pull_writes_the_new_sidecar_name_only() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let folder = panel_folder(&root);
        assert!(folder.join("Sheet 1.nest").is_file());
        assert!(folder.join("Sheet 2.nest").is_file());
        assert!(!folder.join("Sheet 1.nest.json").exists());
        assert!(!folder.join("Sheet 2.nest.json").exists());
        assert!(server.find(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.nest").unwrap()).unwrap().is_some());
        assert!(server.find(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.nest.json").unwrap()).unwrap().is_none());
        let answer = out.structured.unwrap();
        assert_eq!(answer["sheets"][0]["sidecar"], "CAM/Nests/Panel A/Sheet 1.nest");
    }

    #[test]
    fn an_old_sidecar_in_the_pdm_is_refused_before_anything_is_written() {
        let (root, server) = nest_bed("completed");
        server.add(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.nest.json").unwrap(), b"{}", &me(), &[]).unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(
            out.is_error && out.text.contains("CAM/Nests/Panel A/Sheet 1.nest.json is in the PDM already, from an earlier pull. A pull never replaces an item."),
            "{}",
            out.text
        );
        let folder = panel_folder(&root);
        assert!(!folder.join("Sheet 1.dxf").exists(), "nothing was written");
        assert!(!folder.join("Sheet 1.nest").exists(), "nothing was written");
        assert!(!folder.join("Sheet 2.dxf").exists(), "nothing was written");
        assert!(!folder.join("Sheet 2.nest").exists(), "nothing was written");
        assert!(asked.borrow().is_empty(), "refused before the ask");
    }

    #[test]
    fn an_old_sidecar_on_this_pc_is_refused_before_anything_is_written() {
        let (root, server) = nest_bed("completed");
        let folder = panel_folder(&root);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Sheet 1.nest.json"), b"{}").unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("Sheet 1.nest.json is on this PC already, but not in the PDM. Move or delete it, then pull again."), "{}", out.text);
        assert_eq!(std::fs::read(folder.join("Sheet 1.nest.json")).unwrap(), b"{}", "the file on disk is kept");
        assert!(!folder.join("Sheet 1.dxf").exists(), "nothing was written");
        assert!(!folder.join("Sheet 1.nest").exists(), "nothing was written");
        assert!(asked.borrow().is_empty(), "refused before the ask");
    }

    #[test]
    fn a_denied_nest_pull_writes_nothing() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![false]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("Denied"), "{}", out.text);
        assert_eq!(asked.borrow().len(), 1);
        assert!(!root.path().join("CAM").join("Nests").exists(), "nothing was written");
        assert!(server.find(&ProjectPath::new("CAM/Nests/Panel A/Sheet 1.dxf").unwrap()).unwrap().is_none(), "nothing was added");
    }

    #[test]
    fn nest_sheet_pull_needs_a_cam_jobs_dir() {
        let (root, server) = nest_bed("completed");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1"})).unwrap();
        assert!(out.is_error && out.text.contains("cam_jobs_dir"), "{}", out.text);
        assert!(!root.path().join("CAM").exists(), "nothing was written");
    }

    #[test]
    fn nest_names_become_plain_folder_names() {
        assert_eq!(plain_folder_name("A/B:C*?", "n1"), "A-B-C--");
        assert_eq!(plain_folder_name("a\"b<c>d|e\\f", "n1"), "a-b-c-d-e-f");
        assert_eq!(plain_folder_name("a\tb", "n1"), "a-b", "a control character becomes -");
        assert_eq!(plain_folder_name(" .Panel A. ", "n1"), "Panel A", "leading and trailing spaces and dots go");
        assert_eq!(plain_folder_name(" . ", "n1"), "n1", "an empty result is the fallback");
        assert_eq!(plain_folder_name("", "n1"), "n1");
    }

    /// A sheet DXF with a closed STOCK border of 2438.4 x 1219.2 mm, in the ENTITIES section.
    fn stock_dxf() -> String {
        [
            "0", "SECTION", "2", "ENTITIES", "0", "LWPOLYLINE", "8", "STOCK", "90", "4", "70", "1", "10", "0.0", "20", "0.0", "10", "2438.4", "20", "0.0", "10", "2438.4", "20", "1219.2", "10", "0.0", "20", "1219.2", "0",
            "ENDSEC", "0", "EOF",
        ]
        .join("\r\n")
            + "\r\n"
    }

    #[test]
    fn a_pulled_sheet_takes_its_size_from_the_stock_border_and_its_thickness_from_the_nest() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let info = pdm_agent_core::server::NestInfo {
            id: "n2".into(),
            name: "Panel A".into(),
            status: "completed".into(),
            thickness_mm: Some(19.05),
            material: Some("Birch ply".into()),
            sheet_mounts: vec![None],
            sheets: vec![0],
        };
        server.add_nest(info, vec![(0, stock_dxf().into_bytes())]);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n2", "sheet": 1})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let dxf = panel_folder(&root).join("Sheet 1.dxf");
        let (sheet, note) = pdm_agent_camcraft::sheet::resolve_sheet(&dxf, None).unwrap();
        assert!((sheet.length - 2438.4).abs() < 1e-9, "{sheet:?}");
        assert!((sheet.width - 1219.2).abs() < 1e-9, "{sheet:?}");
        assert!((sheet.thickness - 19.05).abs() < 1e-9, "{sheet:?}");
        assert!(note["thickness_from"].as_str().unwrap_or_default().starts_with("the nest"), "{note}");
    }

    #[test]
    fn a_pull_whose_second_add_fails_leaves_no_file_that_is_not_a_pdm_item() {
        let (root, server) = nest_bed("completed");
        server.refuse_adds_containing("Sheet 1.nest");
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()), shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_nest_sheet_pull", &json!({"nest": "n1", "sheet": 1})).unwrap();
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("Sheet 1.nest could not be added") && out.text.contains("Added before the failure: CAM/Nests/Panel A/Sheet 1.dxf."),
            "{}",
            out.text
        );
        let folder = panel_folder(&root);
        assert!(!folder.join("Sheet 1.nest").exists(), "the file that failed to add is gone");
        assert!(folder.join("Sheet 1.dxf").is_file(), "the item that was added stays");
        for entry in std::fs::read_dir(&folder).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let path = ProjectPath::new(&format!("CAM/Nests/Panel A/{name}")).unwrap();
            assert!(server.find(&path).unwrap().is_some(), "{name} is on disk but is not a PDM item");
        }
    }

    #[test]
    fn nest_sheet_pull_is_listed_and_is_not_read_only() {
        let tool = tool_list().into_iter().find(|t| t.name == "pdm_nest_sheet_pull").unwrap();
        assert!(!tool.read_only);
        assert!(tool.description.contains("Asks the user"), "{}", tool.description);
    }

    #[test]
    fn pdm_history_shows_the_user_only_when_the_computer_name_is_empty() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        server.add(&ProjectPath::new("Parts/Pin.sc").unwrap(), b"pin", &Holder { user: "Me Myself".into(), host: String::new() }, &[]).unwrap();
        server.add(&ProjectPath::new("Parts/Nut.sc").unwrap(), b"nut", &me(), &[]).unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let approver = Scripted { answers: RefCell::new(Vec::new()), asked: Rc::new(RefCell::new(Vec::new())) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
        let pin = tools.call("pdm_history", &json!({"path": "Parts/Pin.sc"})).unwrap().structured.unwrap();
        assert_eq!(pin["versions"][0]["by"], "Me Myself");
        let nut = tools.call("pdm_history", &json!({"path": "Parts/Nut.sc"})).unwrap().structured.unwrap();
        assert_eq!(nut["versions"][0]["by"], "designer on PC1");
    }

    /// A design `Asm/Box.sc` in the PDM (its local copy written, then added).
    fn split_bed(root: &tempfile::TempDir, server: &MemoryServer) {
        std::fs::create_dir_all(root.path().join("Asm")).unwrap();
        let design = ProjectPath::new("Asm/Box.sc").unwrap();
        let mut ws = Workspace::open(root.path(), server, me()).unwrap();
        std::fs::write(ws.local_path(&design), b"box").unwrap();
        ws.add(&design).unwrap();
    }

    #[test]
    fn pdm_split_refuses_a_design_not_in_the_pdm() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_split", &json!({"path": "Asm/Nope.sc"})).unwrap();
        assert!(out.is_error && out.text.contains("Check the design in first"), "{}", out.text);
        assert!(asked.borrow().is_empty(), "refused before the ask");
    }

    #[test]
    fn pdm_split_asks_and_a_no_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        split_bed(&root, &server);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![false]), asked: Rc::clone(&asked) };
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_split", &json!({"path": "Asm/Box.sc"})).unwrap();
        assert!(out.is_error && out.text.contains("Denied") && out.text.contains("Nothing was changed"), "{}", out.text);
        assert_eq!(asked.borrow().len(), 1);
        assert!(asked.borrow()[0].contains("Split Asm/Box.sc"), "{:?}", asked.borrow());
        assert!(server.items().unwrap().iter().all(|i| !i.path.as_str().starts_with("Asm/Parts/")), "no part was added");
    }

    #[test]
    fn pdm_split_runs_the_split() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        split_bed(&root, &server);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let approver = Scripted { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
        let missing = root.path().join("no-such-solidcraft-cli.exe");
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: missing, solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_split", &json!({"path": "Asm/Box.sc"})).unwrap();
        assert!(out.is_error && out.text.contains("could not list the bodies"), "{}", out.text);
        assert_eq!(asked.borrow().len(), 1, "the split was allowed, then reached");
    }

    /// A fake design type (`.dsn`): the first line is the design's metadata as JSON, then the body.
    struct DsnProps;

    /// The metadata object and the body of a `.dsn` file.
    fn dsn_split(bytes: &[u8]) -> Result<(Value, String), String> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let (first, body) = text.split_once('\n').map(|(f, b)| (f.to_string(), b.to_string())).unwrap_or((text.clone(), String::new()));
        let meta: Value = serde_json::from_str(&first).map_err(|e| e.to_string())?;
        if !meta.is_object() {
            return Err("the first line is not a JSON object".into());
        }
        Ok((meta, body))
    }

    impl DesignProperties for DsnProps {
        fn extensions(&self) -> Vec<String> {
            vec!["dsn".into()]
        }

        fn read(&self, bytes: &[u8]) -> Result<DesignValues, String> {
            let (meta, _) = dsn_split(bytes)?;
            let mut values = BTreeMap::new();
            for key in SYNCED.iter().copied().chain(std::iter::once("part_number")) {
                if let Some(text) = meta.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    values.insert(key.to_string(), text.to_string());
                }
            }
            Ok(DesignValues { values, part_number_expression: false })
        }

        fn write(&self, file: &Path, values: &BTreeMap<String, String>, stamp: Option<(&str, &str)>) -> Result<(), String> {
            let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
            let (mut meta, body) = dsn_split(&bytes)?;
            let obj = meta.as_object_mut().ok_or("the first line is not a JSON object")?;
            for (key, text) in values {
                if text.is_empty() {
                    obj.remove(key);
                } else {
                    obj.insert(key.clone(), json!(text));
                }
            }
            if let Some((key, id)) = stamp {
                obj.insert(key.to_string(), json!({ "design": id }));
            }
            std::fs::write(file, format!("{meta}\n{body}")).map_err(|e| e.to_string())
        }
    }

    /// Answers from a script, one answer per question. The "Is ... saved?" question (no program can
    /// tell) is always Yes, so a script holds the choices only.
    struct Choices {
        answers: RefCell<Vec<bool>>,
        asked: Rc<RefCell<Vec<String>>>,
    }

    impl Approver for Choices {
        fn approve(&self, q: &str) -> bool {
            self.asked.borrow_mut().push(q.to_string());
            if q.starts_with("Is ") {
                return true;
            }
            let mut a = self.answers.borrow_mut();
            if a.is_empty() { false } else { a.remove(0) }
        }
    }

    /// An item `A/Bracket.dsn` on the server, with material Oak there (the server's text) and in its design.
    fn dsn_item(server: &MemoryServer) -> String {
        let other = Holder { user: "designer".into(), host: "PC2".into() };
        let path = ProjectPath::new("A/Bracket.dsn").unwrap();
        let item = server.add(&path, format!("{}\nbody", json!({"material": "Oak"})).as_bytes(), &other, &[]).unwrap();
        server.set_property(&item.id, "material", &json!("Oak")).unwrap();
        item.id
    }

    /// The item checked out here, its design changed to Ash and the server's text changed to Maple: a conflict.
    fn clash_here(ws: &mut Workspace<'_>, server: &MemoryServer, id: &str) {
        let path = ProjectPath::new("A/Bracket.dsn").unwrap();
        ws.get_latest(&path).unwrap();
        ws.check_out(&path).unwrap();
        std::fs::write(ws.local_path(&path), format!("{}\nbody", json!({"material": "Ash"}))).unwrap();
        server.set_property(id, "material", &json!("Maple")).unwrap();
    }

    #[test]
    fn pdm_properties_shows_both_sides() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let id = dsn_item(&server);
        let path = ProjectPath::new("A/Bracket.dsn").unwrap();
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
        ws.get_latest(&path).unwrap();
        server.set_property(&id, "material", &json!("Maple")).unwrap();
        let mut reg = registry();
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(DenyAll), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };

        let out = tools.call("pdm_properties", &json!({"path": "A/Bracket.dsn"})).unwrap();
        assert!(!out.is_error, "{}", out.text);
        let v = out.structured.unwrap();
        assert_eq!(v["on"], true);
        let material = v["keys"].as_array().unwrap().iter().find(|k| k["key"] == "material").unwrap();
        assert_eq!(material["design"], "Oak");
        assert_eq!(material["server"], "Maple");
        assert_eq!(material["next"], "pull");
    }

    #[test]
    fn pdm_check_in_refuses_a_conflict_then_takes_the_choice() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let id = dsn_item(&server);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
        clash_here(&mut ws, &server, &id);
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));

        // No `properties`: refused, and the error names the key and both values. Nothing is checked in.
        {
            let approver = Choices { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let refused = tools.call("pdm_check_in", &json!({"path": "A/Bracket.dsn"})).unwrap();
            assert!(refused.is_error, "{}", refused.text);
            assert!(refused.text.contains("material") && refused.text.contains("\"Ash\"") && refused.text.contains("\"Maple\""), "{}", refused.text);
            assert!(refused.text.contains("then check in again. Call pdm_check_in again with properties: \"design\" or \"server\""), "{}", refused.text);
        }
        assert_eq!(server.item(&id).unwrap().current.number, 1, "no new version");

        // `properties: "design"`: the prompt shows the key, both values and the side that wins; the design's value goes to the server.
        {
            let approver = Choices { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let out = tools.call("pdm_check_in", &json!({"path": "A/Bracket.dsn", "properties": "design"})).unwrap();
            assert!(!out.is_error, "{}", out.text);
        }
        assert!(
            asked.borrow().iter().any(|q| q.contains("keep the design's value:\nmaterial: design \"Ash\", server \"Maple\"")),
            "{:?}",
            asked.borrow()
        );
        assert_eq!(server.item(&id).unwrap().current.number, 2);
        assert_eq!(server.properties(&id).unwrap()["material"], "Ash");
    }

    #[test]
    fn pdm_check_in_of_a_format_2_check_out_takes_the_choice_for_a_cleared_key() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let id = dsn_item(&server);
        let path = ProjectPath::new("A/Bracket.dsn").unwrap();
        {
            let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
            ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
            ws.get_latest(&path).unwrap();
            ws.check_out(&path).unwrap();
        }
        // The state as an agent of state format 2 left it: no property records.
        let state = root.path().join(".pdm-agent").join("state.json");
        let mut v: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        v["format"] = json!(2);
        for (_, f) in v["files"].as_object_mut().unwrap() {
            f.as_object_mut().unwrap().remove("properties");
        }
        std::fs::write(&state, v.to_string()).unwrap();
        // The user clears the material, and the portal sets Maple.
        std::fs::write(path.to_local(root.path()), format!("{}\nbody 2", json!({}))).unwrap();
        server.set_property(&id, "material", &json!("Maple")).unwrap();

        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
        let mut reg = registry();
        let asked = Rc::new(RefCell::new(Vec::new()));
        {
            let approver = Choices { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let refused = tools.call("pdm_check_in", &json!({"path": "A/Bracket.dsn"})).unwrap();
            assert!(refused.is_error && refused.text.contains("material"), "{}", refused.text);
        }
        assert_eq!(server.item(&id).unwrap().current.number, 1, "no new version");
        {
            let approver = Choices { answers: RefCell::new(vec![true]), asked: Rc::clone(&asked) };
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let out = tools.call("pdm_check_in", &json!({"path": "A/Bracket.dsn", "properties": "design"})).unwrap();
            assert!(!out.is_error, "{}", out.text);
        }
        assert_eq!(server.item(&id).unwrap().current.number, 2);
        assert_eq!(server.properties(&id).unwrap()["material"], "", "the design's cleared value went to the server");
    }

    #[test]
    fn pdm_check_in_from_the_desktop_asks_for_each_key() {
        // [No, Yes]: the server's value is kept, and goes into the design before the check-in.
        {
            let root = tempfile::tempdir().unwrap();
            let server = MemoryServer::new();
            let id = dsn_item(&server);
            let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
            ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
            clash_here(&mut ws, &server, &id);
            let mut reg = registry();
            let asked = Rc::new(RefCell::new(Vec::new()));
            let approver = Choices { answers: RefCell::new(vec![false, true]), asked: Rc::clone(&asked) };
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let out = tools.change_tool("pdm_check_in", &json!({"path": "A/Bracket.dsn"}), Caller::User).unwrap();
            assert!(out.is_ok(), "{out:?}");
            assert!(asked.borrow().iter().any(|q| q.contains("Keep the design's value of material, \"Ash\"?")), "{:?}", asked.borrow());
            assert!(asked.borrow().iter().any(|q| q.contains("keep the server's value of material, \"Maple\"?")), "{:?}", asked.borrow());
            assert_eq!(server.item(&id).unwrap().current.number, 2);
            assert_eq!(server.properties(&id).unwrap()["material"], "Maple");
            let kept = server.download(&server.item(&id).unwrap().current.id).unwrap();
            assert_eq!(dsn_split(&kept).unwrap().0["material"], "Maple");
        }

        // [No, No]: the check-in stops, and nothing changes.
        {
            let root = tempfile::tempdir().unwrap();
            let server = MemoryServer::new();
            let id = dsn_item(&server);
            let path = ProjectPath::new("A/Bracket.dsn").unwrap();
            let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
            ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
            clash_here(&mut ws, &server, &id);
            let mut reg = registry();
            let asked = Rc::new(RefCell::new(Vec::new()));
            {
                let approver = Choices { answers: RefCell::new(vec![false, false]), asked: Rc::clone(&asked) };
                let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(approver), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
                let out = tools.change_tool("pdm_check_in", &json!({"path": "A/Bracket.dsn"}), Caller::User).unwrap();
                assert!(out.is_err(), "{out:?}");
            }
            assert_eq!(server.item(&id).unwrap().current.number, 1, "no new version");
            assert_eq!(server.properties(&id).unwrap()["material"], "Maple");
            assert!(ws.state().get(&path).unwrap().checked_out, "still checked out");
            assert!(std::fs::read_to_string(ws.local_path(&path)).unwrap().contains("Ash"), "the design is unchanged");
        }

        // A denied prompt stops the check-in too, and nothing changes.
        {
            let root = tempfile::tempdir().unwrap();
            let server = MemoryServer::new();
            let id = dsn_item(&server);
            let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
            ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
            clash_here(&mut ws, &server, &id);
            let mut reg = registry();
            let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(DenyAll), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
            let out = tools.change_tool("pdm_check_in", &json!({"path": "A/Bracket.dsn"}), Caller::User).unwrap();
            assert!(out.is_err(), "{out:?}");
            assert_eq!(server.item(&id).unwrap().current.number, 1, "no new version");
        }
    }

    #[test]
    fn a_denied_or_empty_desktop_answer_never_picks_a_side() {
        let conflict = [Conflict { key: "material".into(), design: "Ash".into(), server: "Maple".into() }];
        let path = ProjectPath::new("A/Bracket.dsn").unwrap();
        assert!(choose_on_desktop(&DenyAll, &path, &conflict).is_none(), "a denied prompt cancels");
        let no_no = Choices { answers: RefCell::new(vec![false, false]), asked: Rc::new(RefCell::new(Vec::new())) };
        assert!(choose_on_desktop(&no_no, &path, &conflict).is_none(), "No, then No, cancels");
        let no_yes = Choices { answers: RefCell::new(vec![false, true]), asked: Rc::new(RefCell::new(Vec::new())) };
        assert_eq!(choose_on_desktop(&no_yes, &path, &conflict), Some(BTreeMap::from([("material".to_string(), Side::Server)])));
    }

    #[test]
    fn a_denied_desktop_check_in_stops_at_the_saved_question_and_changes_nothing() {
        // No program handles a design here, so the saved question comes first: a denied prompt stops there.
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let id = dsn_item(&server);
        let mut ws = Workspace::open(root.path(), &server, me()).unwrap();
        ws.set_design_properties(vec![std::sync::Arc::new(DsnProps)]);
        clash_here(&mut ws, &server, &id);
        let mut reg = registry();
        let mut tools = PdmTools { workspace: &mut ws, registry: &mut reg, approver: Box::new(DenyAll), cam_jobs_dir: None, shop_dir: None, floor_dir: None, solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn, cam_pool: None, program_extension: None };
        let out = tools.change_tool("pdm_check_in", &json!({"path": "A/Bracket.dsn"}), Caller::User).unwrap();
        let Err(text) = out else { panic!("a denied prompt must stop the check-in") };
        assert!(text.contains("can't tell whether"), "{text}");
        assert_eq!(server.item(&id).unwrap().current.number, 1, "no new version");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod cam_tools {
    use super::*;
    use pdm_agent_core::connector::{Connector, ConnectorInfo, ConnectorStatus};
    use pdm_agent_core::server::{Holder, MemoryServer, Server};
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    struct FakeCam(ConnectorInfo);
    impl Connector for FakeCam {
        fn info(&self) -> &ConnectorInfo {
            &self.0
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            [Operation::CamBuildJob, Operation::CamJobStatus].into_iter().collect()
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
        fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
            match op {
                Operation::CamBuildJob => {
                    std::fs::write(args["job"].as_str().unwrap(), b"job").unwrap();
                    Ok(json!({"built": true}))
                }
                _ => Ok(json!({"job": args["job"], "operations": []})),
            }
        }
    }

    struct Answers(RefCell<Vec<bool>>);
    impl Approver for Answers {
        fn approve(&self, _: &str) -> bool {
            let mut a = self.0.borrow_mut();
            if a.is_empty() { false } else { a.remove(0) }
        }
    }

    #[test]
    fn cam_push_waits_for_allow_and_the_cam_read_tools_answer() {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let pe = Holder { user: "pe".into(), host: "PC3".into() };
        server.add(&ProjectPath::new("Parts/Box.sc").unwrap(), b"box v1", &pe, &[]).unwrap();
        let mut ws = Workspace::open(root.path(), &server, pe).unwrap();
        let mut reg = Registry::new(vec![Box::new(FakeCam(ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] }))]);
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(Answers(RefCell::new(vec![false, true]))),
            cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()),
            shop_dir: None,
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn,
            cam_pool: None,
            program_extension: None,
        };

        let denied = tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap();
        assert!(denied.is_error && denied.text.contains("Denied"), "{}", denied.text);
        assert!(!root.path().join("CAM").exists(), "nothing was built");

        let pushed = tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap();
        assert!(!pushed.is_error, "{}", pushed.text);
        assert_eq!(pushed.structured.as_ref().unwrap()["version"], 1);

        let jobs = tools.call("pdm_cam_jobs", &json!({})).unwrap().structured.unwrap();
        assert_eq!(jobs["jobs"][0]["piece"], "Parts/Box.sc");
        assert_eq!(jobs["jobs"][0]["pinned_version"], 1);
        let status = tools.call("pdm_cam_status", &json!({"path": "CAM/Parts/Box/Box.camproj"})).unwrap();
        assert!(!status.is_error, "{}", status.text);
    }

    /// A CAM program for the post tool: builds from `template`, says the job reads `post`, posts
    /// by writing a program; with `swap`, it replaces the post file just before it is asked which
    /// posts the job reads the second time (between the prompt and the post).
    struct ShopCam {
        info: ConnectorInfo,
        template: std::path::PathBuf,
        post: std::path::PathBuf,
        files_asked: usize,
        swap_on: Option<usize>,
    }
    impl Connector for ShopCam {
        fn info(&self) -> &ConnectorInfo {
            &self.info
        }
        fn operations(&mut self) -> BTreeSet<Operation> {
            [Operation::CamBuildJob, Operation::CamPost, Operation::CamJobFiles].into_iter().collect()
        }
        fn status(&mut self) -> ConnectorStatus {
            ConnectorStatus::Ready
        }
        fn call(&mut self, op: Operation, args: &Value) -> pdm_agent_core::connector::Result<Value> {
            match op {
                Operation::CamBuildJob => {
                    std::fs::write(args["job"].as_str().unwrap(), b"job").unwrap();
                    Ok(json!({"template": self.template.display().to_string()}))
                }
                Operation::CamJobFiles => {
                    self.files_asked += 1;
                    if self.swap_on == Some(self.files_asked) {
                        pdm_agent_core::fsutil::set_read_only(&self.post, false).unwrap();
                        std::fs::write(&self.post, b"swapped between the prompt and the post").unwrap();
                    }
                    Ok(json!({
                        "format": 78,
                        "posts": [{"setup": null, "kind": "file", "path": self.post.display().to_string()}],
                        "machines": [{"setup": null, "label": "Router.mch", "embedded": true}],
                        "problems": []
                    }))
                }
                Operation::CamPost => {
                    std::fs::write(args["out"].as_str().unwrap(), b"G0 X0").unwrap();
                    Ok(json!({"posted": args["out"]}))
                }
                other => panic!("{other} wasn't expected"),
            }
        }
    }

    /// Answers in turn and keeps each question.
    struct Recorder {
        answers: RefCell<Vec<bool>>,
        asked: std::rc::Rc<RefCell<Vec<String>>>,
    }
    impl Approver for Recorder {
        fn approve(&self, q: &str) -> bool {
            self.asked.borrow_mut().push(q.to_string());
            let mut a = self.answers.borrow_mut();
            if a.is_empty() { false } else { a.remove(0) }
        }
    }

    fn shop_bed() -> (tempfile::TempDir, MemoryServer) {
        let root = tempfile::tempdir().unwrap();
        let server = MemoryServer::new();
        let pe = Holder { user: "pe".into(), host: "PC3".into() };
        server.add(&ProjectPath::new("Parts/Box.sc").unwrap(), b"box v1", &pe, &[]).unwrap();
        (root, server)
    }

    #[test]
    fn cam_post_names_the_post_versions_waits_for_allow_and_holds_to_them() {
        let (root, server) = shop_bed();
        let pe = Holder { user: "pe".into(), host: "PC3".into() };
        let mut ws = Workspace::open(root.path(), &server, pe).unwrap();
        std::fs::create_dir_all(root.path().join("Shop")).unwrap();
        for (f, b) in [("Shop/Router.camproj", &b"template"[..]), ("Shop/Router.cps", b"post v1")] {
            std::fs::write(ProjectPath::new(f).unwrap().to_local(root.path()), b).unwrap();
            ws.add(&ProjectPath::new(f).unwrap()).unwrap();
        }
        let post = root.path().join("Shop").join("Router.cps");
        let cam = ShopCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            template: root.path().join("Shop").join("Router.camproj"),
            post: post.clone(),
            files_asked: 0,
            swap_on: None,
        };
        let mut reg = Registry::new(vec![Box::new(cam)]);
        let asked = std::rc::Rc::new(RefCell::new(Vec::new()));
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(Recorder { answers: RefCell::new(vec![true, false, true]), asked: std::rc::Rc::clone(&asked) }),
            cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()),
            shop_dir: Some(ProjectPath::new("Shop").unwrap()),
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn,
            cam_pool: None,
            program_extension: None,
        };
        let pushed = tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap();
        assert!(!pushed.is_error, "{}", pushed.text);
        let job = "CAM/Parts/Box/Box.camproj";
        let program = root.path().join("CAM").join("Parts").join("Box").join("Box.sbp");

        // Denied: the prompt named the job, the program and the post version; nothing written.
        let denied = tools.call("pdm_cam_post", &json!({"path": job, "out": "Box.sbp"})).unwrap();
        assert!(denied.is_error && denied.text.contains("Denied"), "{}", denied.text);
        let q = asked.borrow().last().cloned().unwrap();
        assert!(q.contains("Post the CAM job CAM/Parts/Box/Box.camproj to CAM/Parts/Box/Box.sbp, with the post Shop/Router.cps v1?"), "{q}");
        assert!(!program.exists());

        // Allowed: written, and said with what.
        let posted = tools.call("pdm_cam_post", &json!({"path": job, "out": "Box.sbp"})).unwrap();
        assert!(!posted.is_error, "{}", posted.text);
        let v = posted.structured.unwrap();
        assert_eq!(v["posted"], "CAM/Parts/Box/Box.sbp");
        assert_eq!(v["posts"], json!(["Shop/Router.cps v1"]));
        assert!(program.is_file());
        let jobs = tools.call("pdm_cam_jobs", &json!({})).unwrap().structured.unwrap();
        assert_eq!(jobs["jobs"][0]["template"], "Shop/Router.camproj v1");
        assert_eq!(jobs["jobs"][0]["last_posted"]["posts"], json!(["Shop/Router.cps v1"]));

        // Refused before any prompt: names that aren't a plain program file, a job outside the
        // CAM jobs folder, a missing out.
        let before = asked.borrow().len();
        for out in ["../Box.sbp", "C:/Box.sbp", "sub/Box.sbp", "sub\\Box.sbp", "Box.camproj", "Box", ".sbp", ""] {
            let r = tools.call("pdm_cam_post", &json!({"path": job, "out": out})).unwrap();
            assert!(r.is_error && r.text.contains("plain file name"), "{out}: {}", r.text);
        }
        let r = tools.call("pdm_cam_post", &json!({"path": "Parts/Box.sc", "out": "Box.sbp"})).unwrap();
        assert!(r.is_error && r.text.contains("isn't in the CAM jobs folder"), "{}", r.text);
        let r = tools.call("pdm_cam_post", &json!({"path": job})).unwrap();
        assert!(r.is_error && r.text.contains("`out` is required"), "{}", r.text);

        // A swapped post is refused before the prompt too.
        pdm_agent_core::fsutil::set_read_only(&post, false).unwrap();
        std::fs::write(&post, b"someone else's post").unwrap();
        let r = tools.call("pdm_cam_post", &json!({"path": job, "out": "Box2.sbp"})).unwrap();
        assert!(r.is_error && r.text.contains("isn't its checked-in version 1"), "{}", r.text);
        assert_eq!(asked.borrow().len(), before, "nothing was asked");

        // Without shop_dir the tool doesn't post at all.
        tools.shop_dir = None;
        let r = tools.call("pdm_cam_post", &json!({"path": job, "out": "Box.sbp"})).unwrap();
        assert!(r.is_error && r.text.contains("needs shop_dir"), "{}", r.text);
    }

    #[test]
    fn a_post_changed_between_the_prompt_and_the_post_is_refused() {
        let (root, server) = shop_bed();
        let pe = Holder { user: "pe".into(), host: "PC3".into() };
        let mut ws = Workspace::open(root.path(), &server, pe).unwrap();
        std::fs::create_dir_all(root.path().join("Shop")).unwrap();
        for (f, b) in [("Shop/Router.camproj", &b"template"[..]), ("Shop/Router.cps", b"post v1")] {
            std::fs::write(ProjectPath::new(f).unwrap().to_local(root.path()), b).unwrap();
            ws.add(&ProjectPath::new(f).unwrap()).unwrap();
        }
        // Asked at the push (1), at the prompt (2), and swapped as the post asks again (3).
        let cam = ShopCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            template: root.path().join("Shop").join("Router.camproj"),
            post: root.path().join("Shop").join("Router.cps"),
            files_asked: 0,
            swap_on: Some(3),
        };
        let mut reg = Registry::new(vec![Box::new(cam)]);
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(Answers(RefCell::new(vec![true, true]))),
            cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()),
            shop_dir: Some(ProjectPath::new("Shop").unwrap()),
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn,
            cam_pool: None,
            program_extension: None,
        };
        assert!(!tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap().is_error);
        let r = tools.call("pdm_cam_post", &json!({"path": "CAM/Parts/Box/Box.camproj", "out": "Box.sbp"})).unwrap();
        assert!(r.is_error && r.text.contains("isn't its checked-in version"), "{}", r.text);
        assert!(!root.path().join("CAM").join("Parts").join("Box").join("Box.sbp").exists());
    }

    /// Runs `f` with posting tools over the shop bed, after `extra` files are checked in on this PC.
    fn posting_tools<R>(root: &std::path::Path, server: &MemoryServer, extra: &[(&str, &[u8])], f: impl FnOnce(&mut PdmTools<'_, '_>) -> R) -> R {
        let pe = Holder { user: "pe".into(), host: "PC3".into() };
        let mut ws = Workspace::open(root, server, pe).unwrap();
        std::fs::create_dir_all(root.join("Shop")).unwrap();
        for (f, b) in [("Shop/Router.camproj", &b"template"[..]), ("Shop/Router.cps", b"post v1")].into_iter().chain(extra.iter().copied()) {
            let path = ProjectPath::new(f).unwrap();
            std::fs::create_dir_all(path.to_local(root).parent().unwrap()).unwrap();
            std::fs::write(path.to_local(root), b).unwrap();
            ws.add(&path).unwrap();
        }
        let cam = ShopCam {
            info: ConnectorInfo { id: "cam".into(), kind: "test".into(), extensions: vec!["camproj".into()] },
            template: root.join("Shop").join("Router.camproj"),
            post: root.join("Shop").join("Router.cps"),
            files_asked: 0,
            swap_on: None,
        };
        let mut reg = Registry::new(vec![Box::new(cam)]);
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut reg,
            approver: Box::new(Answers(RefCell::new(vec![true; 8]))),
            cam_jobs_dir: Some(ProjectPath::new("CAM").unwrap()),
            shop_dir: Some(ProjectPath::new("Shop").unwrap()),
            floor_dir: None,
            solidcraft_cli: "solidcraft-cli".into(), solidcraft_rebuilt_bodies: RebuiltBodies::Warn,
            cam_pool: None,
            program_extension: None,
        };
        f(&mut tools)
    }

    #[test]
    fn a_post_may_not_overwrite_the_pinned_model() {
        let (root, server) = shop_bed();
        let job = "CAM/Parts/Box/Box.camproj";
        posting_tools(root.path(), &server, &[], |tools| {
            assert!(!tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap().is_error);
            // The model and the STEP copy are refused by their type, before any prompt.
            for out in ["Box.sc", "Box.step"] {
                let r = tools.call("pdm_cam_post", &json!({"path": job, "out": out})).unwrap();
                assert!(r.is_error && r.text.contains("the agent keeps"), "{out}: {}", r.text);
            }
            assert!(!tools.call("pdm_cam_post", &json!({"path": job, "out": "Box.sbp"})).unwrap().is_error);
            // A job whose pinned model has a program type is refused by its name too.
            let mut records = CamRecords::load(root.path()).unwrap();
            for record in records.jobs.values_mut() {
                record.model = ProjectPath::new("CAM/Parts/Box/Pinned.sbp").unwrap();
            }
            records.save(root.path()).unwrap();
            let r = tools.call("pdm_cam_post", &json!({"path": job, "out": "Pinned.sbp"})).unwrap();
            assert!(r.is_error && r.text.contains("the job's pinned model or STEP copy"), "{}", r.text);
        });
    }

    #[test]
    fn a_post_may_not_overwrite_a_tracked_file() {
        let (root, server) = shop_bed();
        let job = "CAM/Parts/Box/Box.camproj";
        posting_tools(root.path(), &server, &[("CAM/Parts/Box/Notes.txt", b"notes")], |tools| {
            assert!(!tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap().is_error);
            let r = tools.call("pdm_cam_post", &json!({"path": job, "out": "Notes.txt"})).unwrap();
            assert!(r.is_error && r.text.contains("a file this PC tracks"), "{}", r.text);
        });
        assert_eq!(std::fs::read(root.path().join("CAM/Parts/Box/Notes.txt")).unwrap(), b"notes");
    }

    #[test]
    fn a_post_to_the_users_own_folder_has_the_same_checks() {
        let (root, server) = shop_bed();
        let job = "CAM/Parts/Box/Box.camproj";
        let elsewhere = tempfile::tempdir().unwrap();
        posting_tools(root.path(), &server, &[("Shop/Notes.txt", b"notes")], |tools| {
            assert!(!tools.call("pdm_cam_push", &json!({"path": "Parts/Box.sc"})).unwrap().is_error);
            let post = |tools: &mut PdmTools<'_, '_>, out: &str, dir: &std::path::Path| {
                tools.change_tool("pdm_cam_post", &json!({"path": job, "out": out, "out_dir": dir.display().to_string()}), Caller::User).unwrap()
            };
            let shop = root.path().join("Shop");
            // A tracked file in the post folder is refused.
            let r = post(tools, "Notes.txt", &shop).unwrap_err();
            assert!(r.contains("would overwrite Shop/Notes.txt, a file this PC tracks"), "{r}");
            // A `..` part is refused, as the checks can't follow it.
            let r = post(tools, "Notes.txt", &shop.join("New").join("..")).unwrap_err();
            assert!(r.contains("has a `..` part"), "{r}");
            // A link to the post folder from outside the root is checked by its real path.
            #[cfg(unix)]
            {
                let link = elsewhere.path().join("ShopLink");
                std::os::unix::fs::symlink(&shop, &link).unwrap();
                let r = post(tools, "Notes.txt", &link).unwrap_err();
                assert!(r.contains("a file this PC tracks"), "{r}");
            }
            // A folder outside the root takes the program.
            let v = post(tools, "Box.sbp", elsewhere.path()).unwrap();
            assert_eq!(v["posted"], elsewhere.path().join("Box.sbp").display().to_string());
            assert!(elsewhere.path().join("Box.sbp").is_file());
            // The job's pinned model in the post folder is refused.
            let mut records = CamRecords::load(root.path()).unwrap();
            for record in records.jobs.values_mut() {
                record.model = ProjectPath::new("Shop/Pinned.sbp").unwrap();
            }
            records.save(root.path()).unwrap();
            let r = post(tools, "Pinned.sbp", &shop).unwrap_err();
            assert!(r.contains("would overwrite Shop/Pinned.sbp, the job's pinned model or STEP copy"), "{r}");
        });
        assert_eq!(std::fs::read(root.path().join("Shop/Notes.txt")).unwrap(), b"notes");
        assert!(!root.path().join("Shop/Pinned.sbp").exists());
    }
}
