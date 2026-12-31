//! The PDM commands: add, check out, check in, undo a check-out, take over a check-out, get the latest, status, items.
//!
//! They run against the PDM server (the configuration's `[server]`, milestone M6), or, with
//! `--dev-server DIR`, against a development server kept in a folder. That one keeps the server's
//! rules (leases, kept versions, no stale base) but it isn't the PDM server.

use crate::mcp_server::Approver;
use crate::{Failure, cam_queue, registry};
use pdm_agent_core::cam::{CamRecords, post_job, push_to_cam, refresh_jobs, shop_news};
use pdm_agent_core::config::{AgentConfig, RebuiltBodies};
use pdm_agent_core::connector::{Connector, Operation};
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::props::{Conflict, Side, Step};
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_core::workspace::{CheckIn, LeaseSeen, LocalState, PropertiesView, Workspace, WorkspaceError};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

pub const COMMANDS: [&str; 22] = [
    "add", "checkout", "checkin", "undo-checkout", "take-over", "get", "properties", "status", "items", "split", "import", "mcp", "cam-push", "cam-jobs",
    "cam-refresh", "cam-status", "cam-post", "cam-programs", "cam-pull", "cam-queue", "cam-queue-sheet", "cam-queued",
];

/// Remove a flag from `args`; whether it was there.
fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    match args.iter().position(|a| a == flag) {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    }
}

/// Tell the user about check-outs a renewal couldn't keep, on stderr. Renewed ones are silent.
pub fn report_renewals(renewals: &[pdm_agent_core::workspace::Renewal]) {
    use pdm_agent_core::workspace::Renewal;
    for r in renewals {
        match r {
            Renewal::Renewed(_) => {}
            Renewal::Ended(path) => eprintln!(
                "note: the check-out of {path} ended on the server (undone in the web portal, or it lapsed). The local copy is read-only again."
            ),
            Renewal::TakenBack(path) => {
                eprintln!(
                    "note: the check-out of {path} ended on the server. The file has edits, is open in a program, or is missing here, so this PC checked it out again."
                )
            }
            Renewal::Lost { path, holder } => eprintln!(
                "warning: your check-out of {path} lapsed and {holder} has it now; your local edits are kept, but checking in will be refused until it's given back"
            ),
            Renewal::Failed { path, why } => eprintln!("warning: couldn't renew your check-out of {path}: {why}"),
        }
    }
}

/// The `solidcraft-cli` that the split runs: the `cli` setting of the first enabled SolidCraft
/// connector, else `solidcraft-cli` on the path (the rule that pdm-agent-solidcraft's connector uses).
pub(crate) fn solidcraft_cli(config: &AgentConfig) -> PathBuf {
    config
        .connectors
        .iter()
        .find(|c| c.enabled && c.kind == pdm_agent_core::config::ConnectorKind::Solidcraft)
        .and_then(|c| c.cli.clone())
        .unwrap_or_else(|| PathBuf::from("solidcraft-cli"))
}

/// The `rebuilt_bodies` setting of the first enabled SolidCraft connector, else `warn`.
pub(crate) fn solidcraft_rebuilt_bodies(config: &AgentConfig) -> RebuiltBodies {
    config
        .connectors
        .iter()
        .find(|c| c.enabled && c.kind == pdm_agent_core::config::ConnectorKind::Solidcraft)
        .map(|c| c.rebuilt_bodies)
        .unwrap_or_default()
}

/// The readers and writers that a workspace uses, from the configuration. The same for every
/// command that opens the workspace, so that the commands decide the same way.
pub(crate) fn set_up(ws: &mut Workspace<'_>, config: &AgentConfig) {
    let reg = registry(config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    ws.set_sidecars(reg.sidecars());
    ws.set_design_properties(if config.design_properties { reg.design_properties() } else { Vec::new() });
    ws.set_design_links(if config.design_references { reg.design_links() } else { Vec::new() });
}

/// The server the PDM commands use, and who this agent is to it.
/// - `--dev-server DIR`: the development server kept in a folder; the holder is this computer's
///   user and name.
/// - Otherwise the configuration's `[server]`: the PDM server, signed in with the token
///   `pdm-agent sign-in` keeps in the Windows Credential Manager. The holder is the signed-in
///   user on this computer's name.
pub(crate) fn server_for(config: &AgentConfig, dev_server: Option<PathBuf>) -> Result<(Box<dyn Server>, Holder), Failure> {
    if let Some(dir) = dev_server {
        let server = MemoryServer::open_dir(&dir).map_err(|e| Failure::Other(format!("development server {}: {e}", dir.display())))?;
        return Ok((Box::new(server), Holder::this_computer()));
    }
    let sc = crate::signin::server_config(config)?;
    let stored = crate::signin::stored_sign_in(&sc.url)?;
    let server = pdm_agent_http::HttpServer::connect(&sc.url, &stored.token, crate::signin::timeout(sc))
        .map_err(|e| crate::signin::explain(&sc.url, e))?;
    let holder = server.holder(&Holder::this_computer().host);
    Ok((Box::new(server), holder))
}

pub fn run(config: AgentConfig, root: Option<PathBuf>, dev_server: Option<PathBuf>, mut args: Vec<String>) -> Result<(), Failure> {
    let keep = take_flag(&mut args, "--keep");
    let saved = take_flag(&mut args, "--saved");
    let other_design = take_flag(&mut args, "--other-design");
    let discard = take_flag(&mut args, "--discard");
    let replace = take_flag(&mut args, "--replace");
    let out_file = crate::take_option(&mut args, "--out").map_err(|()| Failure::Usage)?.map(PathBuf::from);
    let connector = crate::take_option(&mut args, "--connector").map_err(|()| Failure::Usage)?;
    let pool_opt = crate::take_option(&mut args, "--pool").map_err(|()| Failure::Usage)?;
    let post_opt = crate::take_option(&mut args, "--post").map_err(|()| Failure::Usage)?;
    let root = root
        .or_else(|| config.local_root.clone())
        .ok_or_else(|| Failure::Other("no local root: set local_root in the configuration, or pass --root DIR".into()))?;
    // An import plans the files with the server, but opens the workspace itself, only when no agent
    // runs (see `crate::import`).
    if args.first().map(String::as_str) == Some("import") {
        return crate::import::cli(&config, &root, dev_server, &args[1..]);
    }
    // The configured PDM server's address, for `status` to show what was kept at sign-in. No
    // development server, no line.
    let status_url = if dev_server.is_none() { crate::signin::server_config(&config).ok().map(|sc| sc.url.clone()) } else { None };
    let (server, holder) = server_for(&config, dev_server)?;
    let mut ws = Workspace::open(&root, server.as_ref(), holder).map_err(|e| Failure::Other(e.to_string()))?;
    // Renew this PC's check-outs whenever the agent runs (until the always-running agent, M5).
    let renewals = ws.renew_leases();
    report_renewals(&renewals);
    // Floor edits of pulled programs are logged (and queued for the server) first; then CAM
    // records that couldn't reach the server before go now (nothing to do when none wait).
    log_floor_edits_cli(&ws, std::time::Duration::from_secs(5));
    send_waiting_cam_records(&ws);
    set_up(&mut ws, &config);
    let err = |e: pdm_agent_core::workspace::WorkspaceError| Failure::Other(e.to_string());

    if args.first().map(String::as_str) == Some("mcp") && args.len() == 1 {
        return serve_mcp(&config, &mut ws);
    }

    let target = |ws: &Workspace, args: &[String]| -> Result<pdm_agent_core::paths::ProjectPath, Failure> {
        match args.get(1) {
            Some(t) if args.len() == 2 => ws.resolve(Path::new(t)).map_err(|e| Failure::Other(e.to_string())),
            _ => Err(Failure::Usage),
        }
    };

    match args.first().map(String::as_str) {
        Some("add") => {
            let path = target(&ws, &args)?;
            let added = ws.add_noting(&path).map_err(err)?;
            println!("added {path} as item {}, version 1 (now read-only)", added.item.id);
            print_lines(&added.properties.lines());
            print_lines(&added.references.lines());
            for w in ws.take_warnings() {
                eprintln!("warning: {w}");
            }
        }
        Some("checkout") => {
            let path = target(&ws, &args)?;
            let out = ws.check_out(&path).map_err(err)?;
            println!("checked out {path}, version {} (writable): {}", out.number, out.path.display());
            if let Some(n) = out.kept_changes_from {
                println!(
                    "note: your local changes were made on version {n} and were kept; check-in will be refused until you merge version {}",
                    out.number
                );
            }
            print_lines(&out.properties.lines());
            if let (Some(n), _) = crate::mcp_server::open_design_note(&mut crate::registry(&config), &out.path) {
                println!("note: {n}");
            }
        }
        Some("checkin") => {
            let path = target(&ws, &args)?;
            if other_design {
                // A person's explicit choice: this file is the next version of the item's design.
                ws.restamp_as_this_design(&path).map_err(err)?;
            }
            let mut reg = registry(&config);
            let mut confirm = |file: &Path, why: &str| {
                if !saved {
                    eprintln!("can't tell whether {} is saved: {why}", file.display());
                }
                saved
            };
            let mut choose = |p: &ProjectPath, conflicts: &[Conflict]| choose_on_terminal(p, conflicts);
            let checked = ws.check_in_choosing(&path, &mut reg, &mut confirm, keep, &mut choose).map_err(|e| {
                let hint = match &e {
                    WorkspaceError::NotConfirmedSaved { .. } => " (pass --saved to confirm it is saved)",
                    WorkspaceError::PropertyConflict { .. } if !std::io::stdin().is_terminal() => {
                        " (run the check-in on a terminal to choose, or keep the same value in both places)"
                    }
                    _ => "",
                };
                Failure::Other(format!("{e}{hint}"))
            })?;
            let lines = checked.properties.lines();
            match checked.result {
                CheckIn::NewVersion(v) => {
                    println!("checked in {path} as version {}{}", v.number, if keep { ", still checked out" } else { " (now read-only)" })
                }
                CheckIn::Unchanged => println!("{path} was unchanged: no new version{}", if keep { "" } else { ", check-out given back" }),
            }
            print_lines(&lines);
            print_lines(&checked.references.lines());
            for w in ws.take_warnings() {
                eprintln!("warning: {w}");
            }
        }
        Some("properties") => {
            let path = target(&ws, &args)?;
            let view = ws.properties_view(&path).map_err(err)?;
            print_properties(&view);
        }
        Some("undo-checkout") => {
            let path = target(&ws, &args)?;
            let kept = ws.undo_check_out(&path, discard).map_err(|e| {
                let hint = if matches!(e, pdm_agent_core::workspace::WorkspaceError::LocalChanges(_)) { " (pass --discard to drop them)" } else { "" };
                Failure::Other(format!("{e}{hint}"))
            })?;
            match kept {
                Some(kept) => println!("check-out of {path} undone, local changes discarded (your copy is in {})", kept.display()),
                None => println!("check-out of {path} undone{}", if discard { ", local changes discarded" } else { "" }),
            }
        }
        Some("take-over") => {
            let path = target(&ws, &args)?;
            let from = match ws.lease_seen(&path) {
                Ok(LeaseSeen::SameAccountElsewhere(h)) => Some(h),
                _ => None,
            };
            let question = crate::daemon::take_over_question(ws.server(), &path, from.as_ref());
            if !ask_on_terminal(&question) {
                return Err(Failure::Other(format!("take-over of {path} canceled: nothing changed")));
            }
            let out = ws.take_over(&path).map_err(err)?;
            println!("checked out {path} here");
            if let (Some(n), _) = crate::mcp_server::open_design_note(&mut crate::registry(&config), &out.path) {
                println!("note: {n}");
            }
        }
        Some("get") => {
            let path = target(&ws, &args)?;
            let v = ws.get_latest(&path).map_err(err)?;
            println!("got {path}, version {} (read-only)", v.number);
        }
        Some("status") if args.len() == 1 => {
            let lines = ws.status().map_err(err)?;
            if lines.is_empty() {
                println!("no files from the PDM under {}", root.display());
            }
            for s in lines {
                let mut notes = Vec::new();
                if s.checked_out {
                    notes.push("checked out".to_string());
                }
                match s.local {
                    LocalState::Changed => notes.push("changed".into()),
                    LocalState::Missing => notes.push("missing".into()),
                    LocalState::Unchanged => {}
                }
                match s.server_number {
                    Some(n) if n != s.number => notes.push(format!("server has version {n}")),
                    None => notes.push("server not reached".into()),
                    _ => {}
                }
                if let Some(h) = s.leased_by {
                    notes.push(format!("checked out by {h}"));
                }
                if !s.properties_to_send.is_empty() {
                    notes.push(waiting_properties(s.properties_to_send.len(), "to go to the server"));
                }
                if !s.properties_to_write.is_empty() {
                    notes.push(waiting_properties(s.properties_to_write.len(), "to go into the design"));
                }
                println!("{}  v{}  {}", s.path, s.number, if notes.is_empty() { "up to date".into() } else { notes.join(", ") });
            }
            let kept = match (&status_url, crate::pipe::Endpoint::from_env()) {
                (Some(url), Ok(ep)) => crate::capabilities::kept_line(&ep.data_dir, url),
                _ => None,
            };
            if let Some(line) = kept {
                println!("{line}");
            }
        }
        Some("cam-push") => {
            let piece = target(&ws, &args)?;
            let jobs_dir = cam_jobs_dir(&config)?;
            let mut reg = registry(&config);
            let shop = shop_dir(&config)?;
            let push = push_to_cam(&ws, &mut reg, &jobs_dir, &piece, connector.as_deref(), shop.as_ref()).map_err(|e| Failure::Other(e.to_string()))?;
            println!("built {} from {piece}, version {}, with {}", push.job.display(), push.number, push.connector);
            match &push.step_copy {
                None => println!("pinned model (read-only): {}", push.model.display()),
                Some(step) => {
                    println!("pinned model (read-only): {}", step.pinned.display());
                    println!("STEP copy for the CAM program (read-only): {}", push.model.display());
                    println!("{}", step.note);
                }
            }
            if let Some(note) = &push.place_note {
                println!("{note}");
            }
            if let Some(note) = &push.rebuilt {
                println!("{note}");
            }
            if shop.is_none() {
                println!("shop files not checked: no shop_dir in the configuration");
            }
            report_cam_send(&ws);
        }
        Some("cam-jobs") if args.len() == 1 => {
            let records = CamRecords::load(&root).map_err(|e| Failure::Other(e.to_string()))?;
            if records.jobs.is_empty() {
                println!("no CAM jobs under {}", root.display());
            }
            for job in records.jobs.values() {
                let current = server.item(&job.item).ok().map(|i| i.current.number);
                let note = match current {
                    Some(n) if n != job.number => format!("piece is at version {n}: cam-refresh {}", job.piece),
                    Some(_) => "up to date".into(),
                    None => "server not reached".into(),
                };
                println!("{}  pins {} v{}  ({note})", job.job, job.piece, job.number);
                if let Some(t) = &job.template {
                    println!("    built from template {t}");
                }
                for news in shop_news(&ws, job) {
                    println!("    {news}");
                }
                if let Some(last) = records.posted.iter().rev().find(|p| p.job.key() == job.job.key()) {
                    let with = if last.shop_checked {
                        last.posts.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
                    } else {
                        "shop files not checked".into()
                    };
                    println!("    last posted {} ({with})", last.out);
                }
            }
            if records.waiting() > 0 {
                println!("{} CAM record(s) wait for the server", records.waiting());
            }
            for o in records.outbox.iter().filter(|o| o.refused.is_some()) {
                println!("the server refused CAM record {} ({}): {}", o.record.id, o.record.job, o.refused.as_deref().unwrap_or_default());
            }
        }
        Some("cam-refresh") => {
            let piece = target(&ws, &args)?;
            let mut reg = registry(&config);
            let done = refresh_jobs(&ws, &mut reg, &piece).map_err(|e| Failure::Other(e.to_string()))?;
            if done.is_empty() {
                println!("{piece} has no CAM jobs");
            }
            for r in &done {
                if !r.pinned && !r.reimported && r.note.is_none() {
                    println!("{} already holds the current version", r.job);
                }
                if r.pinned {
                    println!("re-pinned the model of {} to the current version", r.job);
                }
                if r.reimported {
                    println!("imported the current version into {}", r.job);
                }
                if let Some(note) = &r.step_copy {
                    println!("{} now links a STEP copy of the design: {note}", r.job);
                }
                if let Some(note) = &r.note {
                    println!("{}: {note}", r.job);
                }
                if let Some(note) = &r.place_note {
                    println!("{}: {note}", r.job);
                }
                if let Some(note) = &r.rebuilt {
                    println!("{}: {note}", r.job);
                }
            }
            if done.iter().any(|r| r.pinned || r.reimported) {
                report_cam_send(&ws);
            }
        }
        Some("cam-status") => {
            let job = ws.local_path(&target(&ws, &args)?);
            let mut reg = registry(&config);
            let c = cam_connector(&mut reg, connector.as_deref(), Operation::CamJobStatus)?;
            let v = c.call(Operation::CamJobStatus, &serde_json::json!({"job": job.display().to_string()})).map_err(|e| Failure::Other(e.to_string()))?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()));
        }
        Some("cam-post") => {
            let job = target(&ws, &args)?;
            let out = out_file.ok_or_else(|| Failure::Other("cam-post needs --out FILE, the NC file to write".into()))?;
            let file = out.file_name().and_then(|f| f.to_str()).ok_or_else(|| Failure::Other(format!("--out {} has no file name", out.display())))?;
            let named = pdm_agent_core::cam::sheet_program_name(&ws, &job, file).map_err(|e| Failure::Other(e.to_string()))?;
            let out = out.with_file_name(named);
            let shop = shop_dir(&config)?;
            let mut reg = registry(&config);
            let done = post_job(&ws, &mut reg, shop.as_ref(), &job, &out, connector.as_deref(), None).map_err(|e| Failure::Other(e.to_string()))?;
            println!("posted {} with {}", done.out.display(), done.connector);
            match &done.shop {
                Some(check) => {
                    let posts: Vec<String> = check.posts.iter().map(ToString::to_string).collect();
                    println!("post(s): {}", posts.join(", "));
                    for w in &check.warnings {
                        eprintln!("warning: {w}");
                    }
                }
                None => println!("shop files not checked: no shop_dir in the configuration"),
            }
            report_cam_send(&ws);
        }
        Some("cam-programs") if args.len() <= 2 => {
            let list = server.cam_programs(args.get(1).map(String::as_str)).map_err(|e| Failure::Other(e.to_string()))?;
            if list.is_empty() {
                println!("no posted programs this account may see");
            }
            for p in &list {
                let state = p.release_state.as_deref().unwrap_or("not released");
                let by = match (&p.release_by, &p.release_at) {
                    (Some(b), Some(a)) => format!(" by {b} at {a}"),
                    _ => String::new(),
                };
                let outdated = if p.outdated { ", outdated (newer piece or post)" } else { "" };
                let piece = p.piece_number.map(|n| format!(", piece v{n}")).unwrap_or_default();
                println!("{}  {}  ({}){piece}  {state}{by}{outdated}", p.id, p.file_name(), p.job);
                if let Some(note) = &p.release_note {
                    println!("    note: {note}");
                }
            }
            let pulled = pdm_agent_core::cam::pulled_status(&ws).map_err(|e| Failure::Other(e.to_string()))?;
            if !pulled.is_empty() {
                println!("pulled to this PC:");
            }
            for (p, states) in pulled {
                let now: Vec<String> = states.iter().map(ToString::to_string).collect();
                println!("  {}  (record {}): {}", p.file, p.record, now.join("; "));
            }
        }
        Some("cam-pull") if args.len() == 2 => {
            let record = &args[1];
            let program = server
                .cam_program(record)
                .map_err(|e| Failure::Other(e.to_string()))?;
            let dest = match out_file {
                Some(f) => f,
                None => {
                    let dir = config
                        .floor_dir
                        .clone()
                        .ok_or_else(|| Failure::Other("cam-pull needs --out FILE, or floor_dir in the configuration".into()))?;
                    dir.join(
                        pdm_agent_core::cam::plain_program_name(program.file_name())
                            .map_err(|e| Failure::Other(e.to_string()))?,
                    )
                }
            };
            if replace {
                // A floor edit about to be replaced is logged first, however new.
                log_floor_edits_cli(&ws, std::time::Duration::ZERO);
                send_waiting_cam_records(&ws);
            }
            let pulled = pdm_agent_core::cam::pull_program(&ws, record, &dest, replace).map_err(|e| Failure::Other(e.to_string()))?;
            println!("pulled {} ({}) to {} (read-only)", pulled.program, pulled.job, pulled.file);
            // A router program also brings its setup sheet. A problem with it does not fail the pull.
            if let Some(dir) = dest.parent() {
                match pdm_agent_core::cam::pull_router_setup_sheet(&ws, &program, dir, replace) {
                    Ok(Some(pdm_agent_core::cam::SetupSheetPull::Pulled(file))) => {
                        println!("setup sheet: {} (read-only)", file.display())
                    }
                    Ok(Some(pdm_agent_core::cam::SetupSheetPull::Note(note))) => {
                        println!("setup sheet: {note}")
                    }
                    Ok(None) => {}
                    Err(e) => println!("setup sheet not pulled: {e}"),
                }
            }
        }
        Some("items") if args.len() == 1 => {
            for item in server.items().map_err(|e| Failure::Other(e.to_string()))? {
                let lease = item.lease.map(|l| format!(", checked out by {}", l.holder)).unwrap_or_default();
                println!("{}  {}  v{}{lease}", item.id, item.path, item.current.number);
            }
        }
        Some("cam-queue") => {
            let piece = target(&ws, &args)?;
            let pool = cam_queue::pick_pool(pool_opt.as_deref(), config.cam.as_ref().and_then(|c| c.runner_pool.as_deref())).map_err(Failure::Other)?;
            let job = cam_queue::queue_build(&ws, &pool, &piece, post_opt.as_deref()).map_err(Failure::Other)?;
            println!("queued {} ({}) for {piece} on pool {pool}; a CAM PC's runner claims it", job.id, job.kind);
        }
        Some("cam-queue-sheet") => {
            let file = args.get(1).filter(|_| args.len() == 2).ok_or(Failure::Usage)?;
            let text = std::fs::read_to_string(file).map_err(|e| Failure::Other(format!("{file}: {e}")))?;
            let plan: serde_json::Value = serde_json::from_str(&text).map_err(|e| Failure::Other(format!("{file}: {e}")))?;
            let pool = cam_queue::pick_pool(pool_opt.as_deref(), config.cam.as_ref().and_then(|c| c.runner_pool.as_deref())).map_err(Failure::Other)?;
            let job = cam_queue::queue_sheet(&ws, &pool, plan, post_opt.as_deref()).map_err(Failure::Other)?;
            println!("queued {} ({}) on pool {pool}; a CAM PC's runner claims it", job.id, job.kind);
        }
        Some("cam-queued") if args.len() == 1 => {
            let rows = cam_queue::read_all(ws.server(), ws.root()).map_err(Failure::Other)?;
            if rows.is_empty() {
                println!("no CAM jobs queued from this PC");
            }
            for (q, job) in &rows {
                println!("{}", cam_queue::describe(q, job.as_ref()));
            }
        }
        Some("split") => {
            let design = target(&ws, &args)?;
            let cli = pdm_agent_solidcraft::split::flow::InstalledCli::new(solidcraft_cli(&config)).with_rebuilt_bodies(solidcraft_rebuilt_bodies(&config));
            let report = pdm_agent_solidcraft::split::flow::split_design(&mut ws, &design, &cli).map_err(|e| Failure::Other(e.to_string()))?;
            println!("{}", serde_json::to_string_pretty(&report).map_err(|e| Failure::Other(e.to_string()))?);
        }
        _ => return Err(Failure::Usage),
    }
    Ok(())
}

/// The approver for a change that this terminal's user starts: the Yes/No dialog, or none when
/// `PDM_AGENT_APPROVAL=deny`.
fn terminal_approver() -> Box<dyn Approver> {
    use crate::mcp_server::{DenyAll, Dialog};
    match std::env::var("PDM_AGENT_APPROVAL").as_deref() {
        Ok("deny") => Box::new(DenyAll),
        _ => Box::new(Dialog),
    }
}

/// A question for the user who typed the command, answered on the terminal with y or n. No answer
/// is no. `PDM_AGENT_APPROVAL=deny` answers no without asking.
fn ask_on_terminal(question: &str) -> bool {
    use std::io::{BufRead, Write};
    if std::env::var("PDM_AGENT_APPROVAL").as_deref() == Ok("deny") {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Prints each line with two spaces in front.
fn print_lines(lines: &[String]) {
    for line in lines {
        println!("  {line}");
    }
}

/// One line for the waiting design property keys: "1 design property waits ..." or "N design properties wait ...".
fn waiting_properties(n: usize, tail: &str) -> String {
    if n == 1 { format!("1 design property waits {tail}") } else { format!("{n} design properties wait {tail}") }
}

/// A design property text for a line: `none` when empty, else the text in quotes.
fn quoted_text(text: &str) -> String {
    if text.is_empty() { "none".into() } else { format!("\"{text}\"") }
}

/// The step's words for `properties`.
fn step_words(step: Option<Step>) -> &'static str {
    match step {
        Some(Step::Agree) => "same",
        Some(Step::Push) => "send to the server",
        Some(Step::Pull) => "write into the design",
        Some(Step::Conflict) => "ask at check-in",
        None => "not known",
    }
}

/// `pdm-agent properties <file>`: the design properties of one item on both sides, and what the next
/// check-out or check-in does with each key.
fn print_properties(view: &PropertiesView) {
    if !view.on {
        println!("design properties are not copied for {} (no connector reads them, or design_properties is off)", view.path);
        return;
    }
    println!("{}: design properties", view.path);
    for k in &view.keys {
        let text = |t: &Option<String>| match t {
            Some(t) => quoted_text(t),
            None => "not read".into(),
        };
        let mut line = format!(
            "  {}: design {}, server {}, agreed {}, next: {}",
            k.key,
            text(&k.design),
            text(&k.server),
            text(&k.agreed),
            step_words(k.step)
        );
        if let Some(w) = &k.waiting_push {
            line.push_str(&format!(" (waits to go to the server: {})", quoted_text(w)));
        }
        if let Some(w) = &k.waiting_pull {
            line.push_str(&format!(" (waits to go into the design: {})", quoted_text(w)));
        }
        if let Some(why) = &k.skipped {
            line.push_str(&format!(" (not copied: {why})"));
        }
        println!("{line}");
    }
    let number = |t: &Option<String>| match t {
        Some(t) if !t.is_empty() => format!("\"{t}\""),
        _ => "none".into(),
    };
    let expression = if view.part_number_expression { " (follows an expression)" } else { "" };
    println!("  part number: design {}, item {}{expression}", number(&view.design_part_number), number(&view.item_part_number));
    for note in &view.notes {
        println!("  {note}");
    }
}

/// The terminal's choice for keys that changed in the design and on the server: `d` keeps the design's
/// value, `s` the server's, and anything else cancels the check-in. `PDM_AGENT_APPROVAL=deny` cancels
/// without asking.
fn choose_on_terminal(path: &ProjectPath, conflicts: &[Conflict]) -> Option<BTreeMap<String, Side>> {
    use std::io::{BufRead, Write};
    if std::env::var("PDM_AGENT_APPROVAL").as_deref() == Ok("deny") {
        return None;
    }
    println!("These design properties of {path} changed in the design and on the server:");
    for c in conflicts {
        println!("  {}: design \"{}\", server \"{}\"", c.key, c.design, c.server);
    }
    let mut chosen = BTreeMap::new();
    for c in conflicts {
        print!("Keep the design's value of {} (d), the server's value (s), or cancel the check-in (c)? [d/s/C] ", c.key);
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return None;
        }
        chosen.insert(c.key.clone(), side_from_answer(&line)?);
    }
    Some(chosen)
}

/// The side that a terminal answer names: `d` or `design` the design, `s` or `server` the server. Any other
/// answer (also an empty line) is `None`, which cancels.
fn side_from_answer(answer: &str) -> Option<Side> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "d" | "design" => Some(Side::Design),
        "s" | "server" => Some(Side::Server),
        _ => None,
    }
}

/// `pdm-agent mcp`: serve the PDM's MCP tools on stdio until the client closes it. Change tools
/// ask the user in a dialog; `PDM_AGENT_APPROVAL=deny` refuses them all (for computers with no one
/// at the screen, and for tests). There is no setting that allows them all.
fn serve_mcp(config: &AgentConfig, ws: &mut Workspace) -> Result<(), Failure> {
    use crate::mcp_server::PdmTools;
    let approver = terminal_approver();
    let mut reg = registry(config);
    let cam_jobs_dir = config.cam_jobs_dir.as_deref().and_then(|d| ProjectPath::new(d).ok());
    let shop_dir = config.shop_dir.as_deref().and_then(|d| ProjectPath::new(d).ok());
    let mut tools = PdmTools {
        workspace: ws,
        registry: &mut reg,
        approver,
        cam_jobs_dir,
        shop_dir,
        floor_dir: config.floor_dir.clone(),
        solidcraft_cli: solidcraft_cli(config),
        solidcraft_rebuilt_bodies: solidcraft_rebuilt_bodies(config),
        cam_pool: config.cam.as_ref().and_then(|c| c.runner_pool.clone()),
        program_extension: config.program_extension.clone(),
    };
    let stdin = std::io::stdin();
    pdm_agent_mcp_lite::server::serve(&mut tools, std::io::BufReader::new(stdin.lock()), std::io::stdout().lock())
        .map_err(|e| Failure::Other(format!("MCP server: {e}")))
}

/// The configuration's `shop_dir`, when set: CAM jobs are then built and posted only from current
/// PDM shop files.
fn shop_dir(config: &AgentConfig) -> Result<Option<ProjectPath>, Failure> {
    config.shop_dir.as_deref().map(|d| ProjectPath::new(d).map_err(|e| Failure::Other(format!("shop_dir: {e}")))).transpose()
}

/// The configuration's `cam_jobs_dir`, which pushing to CAM needs.
fn cam_jobs_dir(config: &AgentConfig) -> Result<ProjectPath, Failure> {
    let dir = config
        .cam_jobs_dir
        .as_deref()
        .ok_or_else(|| Failure::Other("no cam_jobs_dir in the configuration: say which project folder CAM jobs go in".into()))?;
    ProjectPath::new(dir).map_err(|e| Failure::Other(format!("cam_jobs_dir: {e}")))
}

/// A connector that offers `op`: the one named, or the first that does.
fn cam_connector<'r>(reg: &'r mut Registry, id: Option<&str>, op: Operation) -> Result<&'r mut Box<dyn Connector>, Failure> {
    let id = match id {
        Some(id) => id.to_string(),
        None => reg
            .iter_mut()
            .find_map(|c| c.operations().contains(&op).then(|| c.info().id.clone()))
            .ok_or_else(|| Failure::Other(format!("no connector offers {op} now (see `pdm-agent connectors`)")))?,
    };
    reg.by_id(&id).ok_or_else(|| Failure::Other(format!("no connector `{id}`")))
}

/// Send the CAM records waiting for the server and say what happened (after a CAM command).
fn report_cam_send(ws: &Workspace) {
    match pdm_agent_core::cam::send_cam_records(ws) {
        Ok(sent) => {
            if let Some(line) = sent.summary() {
                println!("{line}");
            }
        }
        Err(e) => eprintln!("warning: the CAM records couldn't be read: {e}"),
    }
}

/// Before any PDM command: send CAM records left waiting, when there are any; a note on stderr.
fn send_waiting_cam_records(ws: &Workspace) {
    let waiting = pdm_agent_core::cam::CamRecords::load(ws.root()).map(|r| r.waiting()).unwrap_or(0);
    if waiting == 0 {
        return;
    }
    match pdm_agent_core::cam::send_cam_records(ws) {
        Ok(sent) => {
            if let Some(line) = sent.summary() {
                eprintln!("note: {line}");
            }
        }
        Err(e) => eprintln!("warning: the CAM records couldn't be read: {e}"),
    }
}

/// Log floor edits of pulled programs: in the agent's log (as the always-running agent does) and
/// as a note here; each is queued for the server too.
fn log_floor_edits_cli(ws: &Workspace, settle: std::time::Duration) {
    match pdm_agent_core::cam::log_floor_edits(ws, settle) {
        Ok(found) => {
            for f in found {
                let line = f.log_line(&ws.holder().host);
                if let Ok(ep) = crate::pipe::Endpoint::from_env() {
                    crate::daemon::note_in_log(&ep, &line);
                }
                eprintln!("note: {line}");
            }
        }
        Err(e) => eprintln!("warning: couldn't check the pulled programs for floor edits: {e}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn solidcraft_cli_is_the_cli_of_the_solidcraft_connector() {
        let c = AgentConfig::from_toml("[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\ncli = \"C:/Tools/solidcraft-cli.exe\"\n").unwrap();
        assert_eq!(solidcraft_cli(&c), PathBuf::from("C:/Tools/solidcraft-cli.exe"));
    }

    #[test]
    fn solidcraft_cli_is_the_path_name_when_the_connector_has_no_cli() {
        let c = AgentConfig::from_toml("[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\n").unwrap();
        assert_eq!(solidcraft_cli(&c), PathBuf::from("solidcraft-cli"));
    }

    #[test]
    fn solidcraft_cli_skips_a_disabled_solidcraft_connector() {
        let c = AgentConfig::from_toml(
            "[[connector]]\nid = \"old\"\nkind = \"solidcraft\"\nenabled = false\nextensions = [\"old\"]\ncli = \"C:/Old/solidcraft-cli.exe\"\n\n\
             [[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\nextensions = [\"sc\"]\ncli = \"C:/New/solidcraft-cli.exe\"\n",
        )
        .unwrap();
        assert_eq!(solidcraft_cli(&c), PathBuf::from("C:/New/solidcraft-cli.exe"));

        let only_disabled = AgentConfig::from_toml("[[connector]]\nid = \"old\"\nkind = \"solidcraft\"\nenabled = false\ncli = \"C:/Old/solidcraft-cli.exe\"\n").unwrap();
        assert_eq!(solidcraft_cli(&only_disabled), PathBuf::from("solidcraft-cli"));
    }

    #[test]
    fn solidcraft_rebuilt_bodies_is_the_setting_of_the_solidcraft_connector() {
        let refuse = AgentConfig::from_toml("[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\nrebuilt_bodies = \"refuse\"\n").unwrap();
        assert_eq!(solidcraft_rebuilt_bodies(&refuse), RebuiltBodies::Refuse);
        let unset = AgentConfig::from_toml("[[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\n").unwrap();
        assert_eq!(solidcraft_rebuilt_bodies(&unset), RebuiltBodies::Warn);
        let disabled_first = AgentConfig::from_toml(
            "[[connector]]\nid = \"old\"\nkind = \"solidcraft\"\nenabled = false\nextensions = [\"old\"]\nrebuilt_bodies = \"refuse\"\n\n\
             [[connector]]\nid = \"solidcraft\"\nkind = \"solidcraft\"\nextensions = [\"sc\"]\n",
        )
        .unwrap();
        assert_eq!(solidcraft_rebuilt_bodies(&disabled_first), RebuiltBodies::Warn);
    }

    #[test]
    fn the_terminal_answer_keeps_a_side_or_cancels() {
        assert_eq!(side_from_answer("d\n"), Some(Side::Design));
        assert_eq!(side_from_answer("design"), Some(Side::Design));
        assert_eq!(side_from_answer(" S \n"), Some(Side::Server));
        assert_eq!(side_from_answer("server\r\n"), Some(Side::Server));
        assert_eq!(side_from_answer("\n"), None, "an empty line cancels");
        assert_eq!(side_from_answer("c\n"), None);
        assert_eq!(side_from_answer("yes\n"), None);
    }
}
