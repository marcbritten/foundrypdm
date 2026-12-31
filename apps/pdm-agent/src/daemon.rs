//! The always-running agent (milestone M5, part 2): `pdm-agent serve`, and the commands that
//! talk to it (`mcp` as the bridge, `stop`, `agent-status`).
//!
//! - **One worker thread owns everything that acts:** the server connection, the workspace (and
//!   so the local root's lock), the connectors and the Allow prompt. Requests reach it in order;
//!   only JSON crosses threads.
//! - **The worker keeps going whatever the state:** not signed in, the server unreachable, the
//!   local root busy. It reports the state and answers each tool call with it, and tries again
//!   every tick. When the kept sign-in changes (`sign-in`, `sign-out`), it drops the server and
//!   the workspace and opens them again.
//! - **Leases are renewed on a timer** (hourly), and the results go to the log file, since an
//!   agent started at login has no console.
//! - **`status` and `stop`** are answered off the worker, so they work while an Allow prompt is
//!   open. `stop` lets the current request finish.
//! - **Part 3:** the server is checked on every tick (a revoked sign-in reopens, an outage shows in
//!   the state), the local root is watched (saves, open documents, CAM job folders; see
//!   [`crate::activity`]), and notices for the tray are kept in the status.
//! - **Automatic check-in:** with `auto_checkin`, the worker checks in a complete export save on its own and shows
//!   a tray notice ([`pdm_agent_core::export`]).

use crate::Failure;
use crate::activity::{Activity, Local, Note};
use crate::cam_queue;
use crate::mcp_server::{Approver, NotReady, PdmTools};
use crate::pipe::{self, ConnectError, CreateError, Endpoint, Listener, Mode, PipeStream, ServeLock};
use pdm_agent_core::config::{AgentConfig, RunnerConfig};
use pdm_agent_core::export::{AutoCheckIn, EXPORT_QUIET, PendingExports, SIDECAR_WAIT, auto_check_in};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{Holder, MemoryServer, Server, ServerError};
use pdm_agent_core::store::State;
use pdm_agent_core::watch::{FolderEvent, SaveWatcher, WatchOptions};
use pdm_agent_core::workspace::{LeaseSeen, Renewal, Workspace, WorkspaceError};
use serde_json::{Value, json};
use pdm_agent_http::tokens::TokenStore;
use pdm_agent_solidcraft::panel::{self, Request, Verdict};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Connections at once, most of them short (a handshake must finish in 3 s); more wait.
const MAX_CONNECTIONS: usize = 64;
/// MCP sessions at once (each open MCP client holds one). Control requests don't count, so
/// `stop` and `agent-status` always get through.
const MAX_MCP: usize = 16;
/// Kept renewal warnings, newest last.
const MAX_WARNINGS: usize = 20;
/// Kept notices for the tray, newest last.
const MAX_NOTICES: usize = 20;
/// User actions waiting at once (each holds a connection); the next one is told at once, so
/// `status` and `stop` always get through.
const MAX_ACTIONS: usize = 32;
/// How long a connection waits for the worker's answer to an action.
const ACTION_WAIT: Duration = Duration::from_secs(600);
/// How long a connection waits for the worker's answer to one import step (one file's check).
pub const IMPORT_WAIT: Duration = Duration::from_secs(30 * 60);
/// How long the local root's files must be quiet before a save is read.
const QUIET: Duration = Duration::from_millis(750);
/// How often the worker wakes while export files wait for their automatic check-in.
const EXPORT_POLL: Duration = Duration::from_millis(250);
/// The log's size past which it is set aside at the next start.
const LOG_LIMIT: u64 = 5 * 1024 * 1024;

/// Where the agent's server comes from.
#[derive(Clone, Debug)]
pub enum Source {
    /// A development server kept in a folder (`--dev-server`). No sign-in.
    Dev(PathBuf),
    /// The PDM server, signed in with the token kept for `url`.
    Http { url: String, timeout: Duration },
}

/// What `serve` needs. Everything that acts is made inside the worker from these.
pub struct Options {
    pub config: AgentConfig,
    pub root: PathBuf,
    pub source: Source,
    /// How often check-outs are renewed.
    pub renew_every: Duration,
    /// How often the worker wakes with nothing to do: retry a failed start, notice a changed
    /// sign-in, renew when due.
    pub tick: Duration,
    pub store: Arc<dyn TokenStore + Send + Sync>,
    /// Makes the Allow prompt, inside the worker.
    pub approver: Box<dyn Fn() -> Box<dyn Approver> + Send>,
    /// The SolidCraft panel watch. None: no panel watch.
    pub panel: Option<PanelWatch>,
}

/// The plugin settings file that the panel watch reads, and how it shows a result in SolidCraft:
/// `show(request, text)` is true when the panel showed it. The request's path, or its `document_id`
/// when it has no path, finds the design.
pub struct PanelWatch {
    pub file: PathBuf,
    pub show: fn(&Request, &str) -> bool,
}

/// Something the tray shows once, as a notification.
#[derive(Clone, Debug)]
struct Notice {
    seq: u64,
    note: Note,
}

/// What `agent-status` and the status window show.
#[derive(Clone, Debug, Default)]
struct Status {
    started: String,
    root: String,
    server: String,
    state: String,
    user: Option<String>,
    /// The user's role on the server (`editor`, `viewer`, ...); none for a development server.
    role: Option<String>,
    busy: bool,
    /// What the worker is doing for a user action, in words (none when idle).
    doing: Option<String>,
    requests: u64,
    last_renewal: Option<String>,
    /// The last time the server answered the periodic check (or the open).
    last_check: Option<String>,
    warnings: Vec<String>,
    local: Local,
    notices: Vec<Notice>,
    next_notice: u64,
}

impl Status {
    fn json(&self) -> Value {
        json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "started": self.started,
            "root": self.root,
            "server": self.server,
            "state": self.state,
            "user": self.user,
            "role": self.role,
            "busy": self.busy,
            "doing": self.doing,
            "requests": self.requests,
            "last_renewal": self.last_renewal,
            "last_check": self.last_check,
            "warnings": self.warnings,
            "local": self.local.json(),
            "notices": self.notices.iter().map(|n| json!({ "seq": n.seq, "warning": n.note.warning, "title": n.note.title, "text": n.note.text })).collect::<Vec<_>>(),
        })
    }
}

type Shared = Arc<Mutex<Status>>;

fn with<T>(status: &Shared, f: impl FnOnce(&mut Status) -> T) -> T {
    f(&mut status.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Keep `note` for the tray (numbered, so each is shown once).
fn notify(status: &Shared, note: Note) {
    with(status, |s| {
        s.next_notice += 1;
        let seq = s.next_notice;
        s.notices.push(Notice { seq, note });
        let over = s.notices.len().saturating_sub(MAX_NOTICES);
        s.notices.drain(..over);
    });
}

fn warn(status: &Shared, text: String) {
    with(status, |s| {
        s.warnings.push(format!("{} {text}", utc_now()));
        let over = s.warnings.len().saturating_sub(MAX_WARNINGS);
        s.warnings.drain(..over);
    });
}

/// The agent's log file, one line per event.
#[derive(Clone)]
pub struct Log(Arc<Mutex<Option<std::fs::File>>>);

impl Log {
    /// Past [`LOG_LIMIT`] the log is moved to `agent.log.1` (replacing the one before) when it is
    /// opened, so an agent that starts at every sign-in doesn't grow it for ever.
    fn open(path: &std::path::Path) -> Log {
        if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
        Log(Arc::new(Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(path).ok())))
    }

    pub fn line(&self, text: &str) {
        if let Some(f) = self.0.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            let _ = writeln!(f, "{} {text}", utc_now());
        }
    }
}

/// Now, as `2026-11-24T17:15:26Z`.
pub fn utc_now() -> String {
    pdm_agent_core::lock::utc_now()
}

/// Write one line to the agent's log without a running agent: a start that failed (at sign-in
/// nobody sees the console).
pub fn note_in_log(ep: &Endpoint, text: &str) {
    let _ = std::fs::create_dir_all(&ep.data_dir);
    Log::open(&ep.log_file()).line(text);
}

/// A request for the worker.
enum Job {
    Mcp { msg: Value, reply: Sender<Option<Value>> },
    /// A user action from the tray or the Explorer menu; `reply` gets its answer (see
    /// [`crate::actions`]). `notice`: the worker posts a tray notice when the action works. The
    /// panel watch sets it false and shows the result itself.
    Action { name: String, path: Option<String>, reply: Sender<Value>, notice: bool },
    /// One step of an import (`pdm-agent import`), for one file. `reply` gets the step's answer
    /// (see [`crate::import::serve`]).
    Import { step: String, path: String, design_writes: bool, reply: Sender<Value> },
    /// What the folder watcher saw in the local root.
    Folder(Vec<FolderEvent>),
    Stop,
}

/// How `serve` ended before serving.
pub enum Started {
    /// Another agent already serves this user and data folder.
    AlreadyRunning(Value),
}

/// Which check found the other holder: the data folder lock, or the pipe name.
#[derive(Clone, Copy)]
enum HeldBy {
    Lock,
    Pipe,
}

/// Decide what a `serve` that found the other holder does on this pass. `Some` means `serve` must
/// return that answer: the other agent answered `status`, or the deadline passed. `None` means
/// keep waiting.
fn wait_or_report(ep: &Endpoint, until: Instant, held_by: HeldBy) -> Option<Result<Option<Started>, Failure>> {
    match control(ep, "status") {
        Ok(status) => Some(Ok(Some(Started::AlreadyRunning(status)))),
        Err(why) if Instant::now() >= until => Some(Err(match held_by {
            HeldBy::Lock => Failure::Other(format!(
                "another PDM agent holds this data folder, but its status did not answer within 10 s ({why}). Not starting."
            )),
            HeldBy::Pipe => Failure::Other(format!("another program holds the PDM agent's pipe name and isn't the agent ({why}); not starting")),
        })),
        Err(_) => None,
    }
}

/// Run the agent until `stop`. `Ok(Some(..))` when one was already running.
pub fn serve(ep: &Endpoint, mut opts: Options) -> Result<Option<Started>, Failure> {
    pipe::prepare_data_dir(&ep.data_dir).map_err(|e| Failure::Other(format!("{}: {e}", ep.data_dir.display())))?;
    // One deadline for both waits below. A holder may start at the same moment and not answer yet.
    let until = Instant::now() + Duration::from_secs(10);
    // One agent per data folder. The lock is held until this function ends, and it is taken before
    // the socket is touched, so only this agent can remove a stale socket. It is declared before the
    // listener, so the listener's socket file goes first. A `serve` that waits tries again to take
    // the lock, so it starts when the other agent dies during its start or ends.
    let _serve_lock = loop {
        match ServeLock::take(ep) {
            Ok(Some(lock)) => break lock,
            Ok(None) => {
                if let Some(answer) = wait_or_report(ep, until, HeldBy::Lock) {
                    return answer;
                }
            }
            Err(e) => return Err(Failure::Other(format!("can't lock the PDM agent's data folder: {e}"))),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut listener = loop {
        match Listener::create(ep) {
            Ok(l) => break l,
            Err(CreateError::InUse) => {
                if let Some(answer) = wait_or_report(ep, until, HeldBy::Pipe) {
                    return answer;
                }
            }
            Err(CreateError::Io(e)) => return Err(Failure::Other(format!("can't create the PDM agent's pipe: {e}"))),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let token = Arc::new(pipe::random_hex(32).map_err(|e| Failure::Other(e.to_string()))?);
    pipe::write_token(ep, &token).map_err(|e| Failure::Other(format!("{}: {e}", ep.token_file().display())))?;
    let log = Log::open(&ep.log_file());
    let status: Shared = Arc::new(Mutex::new(Status {
        started: utc_now(),
        root: opts.root.display().to_string(),
        server: match &opts.source {
            Source::Dev(d) => format!("development server {}", d.display()),
            Source::Http { url, .. } => url.clone(),
        },
        state: "starting".into(),
        ..Status::default()
    }));
    log.line(&format!("started, process {}, root {}, server {}", std::process::id(), opts.root.display(), with(&status, |s| s.server.clone())));
    if let Source::Http { url, timeout } = &opts.source {
        // Read the server's capabilities in the background, so a slow or missing server never
        // delays the start. The agent's behavior does not depend on the answer.
        let (log, url, timeout, data_dir) = (log.clone(), url.clone(), *timeout, ep.data_dir.clone());
        std::thread::spawn(move || log.line(&crate::capabilities::read_and_keep(Some(data_dir.as_path()), &url, timeout)));
    }
    println!("the PDM agent is running (process {}); `pdm-agent stop` ends it, `pdm-agent agent-status` shows it", std::process::id());

    let (jobs, inbox) = mpsc::channel::<Job>();
    let stopping = Arc::new(AtomicBool::new(false));
    let watcher = {
        let mut options = crate::registry(&opts.config).watch_options(QUIET);
        options.any_type_under = [&opts.config.cam_jobs_dir, &opts.config.shop_dir]
            .into_iter()
            .filter_map(|d| d.as_deref().and_then(|d| ProjectPath::new(d).ok()))
            .map(|d| d.to_local(&opts.root))
            .collect();
        let (root, jobs, stopping, log, retry) = (opts.root.clone(), jobs.clone(), Arc::clone(&stopping), log.clone(), opts.tick);
        std::thread::spawn(move || watch_root(&root, &options, &jobs, &stopping, &log, retry))
    };
    let panel = opts.panel.take();
    let panel_thread = match panel {
        Some(panel) => {
            log.line(&format!("the SolidCraft panel watch reads {}", panel.file.display()));
            let state = ep.data_dir.join("solidcraft-panel.json");
            let (root, jobs, stopping, status, log) = (opts.root.clone(), jobs.clone(), Arc::clone(&stopping), Arc::clone(&status), log.clone());
            Some(std::thread::spawn(move || panel_watch(panel, state, root, jobs, stopping, status, log)))
        }
        None => {
            log.line("the SolidCraft panel watch is off");
            None
        }
    };
    let worker = {
        let (status, log, stopping, ep) = (Arc::clone(&status), log.clone(), Arc::clone(&stopping), ep.clone());
        std::thread::spawn(move || {
            worker(opts, inbox, &status, &log);
            // Wake the accept loop so `serve` can return.
            stopping.store(true, Ordering::SeqCst);
            let _ = pipe::connect(&ep, Duration::from_secs(1));
        })
    };

    let active = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::new(AtomicUsize::new(0));
    let actions = Arc::new(AtomicUsize::new(0));
    while !stopping.load(Ordering::SeqCst) {
        while active.load(Ordering::SeqCst) >= MAX_CONNECTIONS && !stopping.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(e) => {
                log.line(&format!("accept: {e}"));
                continue;
            }
        };
        if stopping.load(Ordering::SeqCst) {
            break;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (token, jobs, status, log, active, sessions, actions) = (
            Arc::clone(&token),
            jobs.clone(),
            Arc::clone(&status),
            log.clone(),
            Arc::clone(&active),
            Arc::clone(&sessions),
            Arc::clone(&actions),
        );
        std::thread::spawn(move || {
            connection(stream, &token, &jobs, &status, &log, &sessions, &actions);
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
    let _ = worker.join();
    let _ = watcher.join();
    if let Some(panel_thread) = panel_thread {
        let _ = panel_thread.join();
    }
    let _ = std::fs::remove_file(ep.token_file());
    log.line("stopped");
    Ok(None)
}

/// How often the panel watch looks at the plugin's settings file.
const PANEL_POLL: Duration = Duration::from_millis(250);

/// The file's size and modified time when it was last read.
type Stamp = (u64, Option<std::time::SystemTime>);

/// Read the plugin's settings file when it changed since `seen`. `None` when the file is missing,
/// unchanged, too big or not readable. A file that cannot be read is logged once for its stamp.
fn read_panel_file(file: &Path, seen: &mut Option<Stamp>, log: &Log) -> Option<Vec<Request>> {
    let meta = std::fs::metadata(file).ok()?;
    let stamp: Stamp = (meta.len(), meta.modified().ok());
    if *seen == Some(stamp) {
        return None;
    }
    *seen = Some(stamp);
    if meta.len() > panel::MAX_FILE_BYTES {
        log.line(&format!("the SolidCraft panel file is {} bytes, over the {} byte limit; not read", meta.len(), panel::MAX_FILE_BYTES));
        return None;
    }
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            log.line(&format!("the SolidCraft panel file could not be read: {e}"));
            return None;
        }
    };
    match panel::parse_requests(&bytes) {
        Ok(list) => Some(list),
        Err(why) => {
            log.line(&format!("the SolidCraft panel file could not be read: {why}"));
            None
        }
    }
}

/// Run each SolidCraft panel button press once, in id order, and show its result. The agent only
/// reads the plugin's file. Its last handled id is kept in `state`.
fn panel_watch(panel: PanelWatch, state: PathBuf, root: PathBuf, jobs: Sender<Job>, stopping: Arc<AtomicBool>, status: Shared, log: Log) {
    let mut seen: Option<Stamp> = None;
    // The first read must succeed or find no file. A file that does not read is tried again when
    // it changes, so a failed read never counts as "no request yet".
    let at_start = loop {
        if stopping.load(Ordering::SeqCst) {
            return;
        }
        if !panel.file.exists() {
            break Vec::new();
        }
        if let Some(list) = read_panel_file(&panel.file, &mut seen, &log) {
            break list;
        }
        std::thread::sleep(PANEL_POLL);
    };
    let stored = panel::load_last_id(&state);
    let mut last = panel::start_id(stored, &at_start);
    if stored.is_none()
        && let Err(e) = panel::save_last_id(&state, last)
    {
        log.line(&format!("the SolidCraft panel watch could not save its last id: {e}"));
    }
    // A press made while the agent was stopped is in the file already: the first pass handles it.
    // At the very first start, `start_id` takes every request in the file as handled.
    let mut first = Some(at_start);
    while !stopping.load(Ordering::SeqCst) {
        let requests = match first.take() {
            Some(list) => list,
            None => {
                std::thread::sleep(PANEL_POLL);
                match read_panel_file(&panel.file, &mut seen, &log) {
                    Some(list) => list,
                    None => continue,
                }
            }
        };
        let (new, reset) = panel::new_requests(last, &requests);
        if reset {
            let first = new.first().map_or(0, |r| r.id);
            log.line(&format!("the panel plugin's requests started again at id {first}"));
        } else if let Some(first) = new.first()
            && first.id > last + 1
        {
            log.line(&format!("the SolidCraft panel requests {} to {} were missed", last + 1, first.id - 1));
        }
        for req in new {
            if stopping.load(Ordering::SeqCst) {
                return;
            }
            // Saved first, so that a request runs at most once. A request whose id cannot be saved
            // does not run, because a restart would run it again.
            last = req.id;
            if let Err(e) = panel::save_last_id(&state, last) {
                log.line(&format!("panel request {}: could not save the last id, so it did not run: {e}", req.id));
                let text = format!("The PDM agent could not save its record of the requests, so it did not run this request. {e}");
                notify(&status, Note { warning: true, title: "PDM request: not done".into(), text });
                continue;
            }
            log.line(&format!("panel request {}: {} {}", req.id, req.op, req.path.as_deref().unwrap_or("(not saved)")));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let (ok, tray, title, text) = match panel::check(&req, &root, now) {
                Verdict::Refuse { title, text } => (false, false, title, text),
                Verdict::Run { action, path } => {
                    let (reply, answer) = mpsc::channel();
                    let job = Job::Action { name: action.into(), path: Some(path.display().to_string()), reply, notice: false };
                    if jobs.send(job).is_err() {
                        return;
                    }
                    match answer.recv_timeout(ACTION_WAIT) {
                        Ok(v) => (
                            v["ok"] == true,
                            v["tray"] == true,
                            v["title"].as_str().unwrap_or_default().to_string(),
                            v["text"].as_str().unwrap_or_default().to_string(),
                        ),
                        Err(RecvTimeoutError::Timeout) => (
                            false,
                            false,
                            "The PDM agent is still busy".to_string(),
                            "The PDM agent is still busy with this request. Its result comes as a notice from the tray.".to_string(),
                        ),
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            let shown = (panel.show)(&req, &panel::panel_text(&title, &text));
            if shown && tray {
                notify(&status, Note { warning: !ok, title: title.clone(), text: text.clone() });
                log.line(&format!("panel request {}: shown in the SolidCraft panel and the tray", req.id));
            } else if shown {
                log.line(&format!("panel request {}: shown in the SolidCraft panel", req.id));
            } else {
                notify(&status, Note { warning: !ok, title: title.clone(), text: text.clone() });
                log.line(&format!("panel request {}: shown in the tray", req.id));
            }
            if ok {
                log.line(&format!("panel request {}: done", req.id));
            } else {
                log.line(&format!("panel request {}: failed: {text}", req.id));
            }
        }
    }
}

/// Watch the local root until the agent stops, and hand what changes to the worker. A root that
/// can't be watched yet (a drive not there yet at sign-in) is tried again every `retry`.
fn watch_root(root: &std::path::Path, options: &WatchOptions, jobs: &Sender<Job>, stopping: &AtomicBool, log: &Log, retry: Duration) {
    let mut told = false;
    let mut w = loop {
        let started = std::fs::create_dir_all(root)
            .map_err(|e| e.to_string())
            .and_then(|()| SaveWatcher::new(root, options.clone()).map_err(|e| e.to_string()));
        match started {
            Ok(w) => {
                if told {
                    log.line(&format!("watching {} now", root.display()));
                }
                break w;
            }
            Err(e) => {
                if !told {
                    let why = format!("can't watch {} yet ({e}); trying again every {} s", root.display(), retry.as_secs().max(1));
                    log.line(&why);
                    let _ = jobs.send(Job::Folder(vec![FolderEvent::Error(why)]));
                    told = true;
                }
                let until = Instant::now() + retry;
                while Instant::now() < until {
                    if stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    };
    let open = w.scan_locks(root);
    if !open.is_empty() && jobs.send(Job::Folder(open)).is_err() {
        return;
    }
    while !stopping.load(Ordering::SeqCst) {
        let events = w.poll(Duration::from_millis(500));
        if !events.is_empty() && jobs.send(Job::Folder(events)).is_err() {
            return;
        }
    }
}

/// Counts an MCP session while it lasts.
struct Session<'a>(&'a AtomicUsize);

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts a user action waiting at the worker while it lasts.
struct ActionSlot<'a>(&'a AtomicUsize);

impl Drop for ActionSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs one user action on the worker, and waits for its answer (see [`crate::actions`]).
fn run_action(ask: &Value, jobs: &Sender<Job>, log: &Log, actions: &AtomicUsize) -> Value {
    if actions.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIONS {
        actions.fetch_sub(1, Ordering::SeqCst);
        return json!({
            "ok": false,
            "busy": true,
            "title": "The PDM agent is busy",
            "text": format!("The PDM agent has {MAX_ACTIONS} actions waiting. Try again when they are done."),
        });
    }
    let _slot = ActionSlot(actions);
    let name = ask["action"].as_str().unwrap_or_default().to_string();
    let path = ask["path"].as_str().map(str::to_string);
    if !crate::actions::NAMES.contains(&name.as_str()) {
        return json!({"ok": false, "title": "Unknown action", "text": format!("The PDM agent does not know the action {name}.")});
    }
    log.line(&format!("action {name} asked"));
    let (reply, answer) = mpsc::channel();
    if jobs.send(Job::Action { name: name.clone(), path, reply, notice: true }).is_err() {
        return stopped_answer();
    }
    match answer.recv_timeout(ACTION_WAIT) {
        Ok(v) => v,
        Err(RecvTimeoutError::Timeout) => json!({
            "ok": false,
            "busy": true,
            "title": "The PDM agent is still busy",
            "text": "The PDM agent is still busy with this action. Its result comes as a notice from the tray.",
        }),
        Err(RecvTimeoutError::Disconnected) => stopped_answer(),
    }
}

/// Runs one import step on the worker, and waits for its answer (see [`crate::import`]). Nothing
/// is noticed in the tray.
fn run_import(ask: &Value, jobs: &Sender<Job>, log: &Log) -> Value {
    let step = ask["step"].as_str().unwrap_or_default().to_string();
    let path = ask["path"].as_str().unwrap_or_default().to_string();
    let design_writes = ask["design_writes"].as_bool().unwrap_or(false);
    log.line(&format!("import {step} asked"));
    let (reply, answer) = mpsc::channel();
    if jobs.send(Job::Import { step, path, design_writes, reply }).is_err() {
        return json!({ "ok": false, "stop": true, "text": "The PDM agent stopped before it checked this file." });
    }
    match answer.recv_timeout(IMPORT_WAIT) {
        Ok(v) => v,
        Err(RecvTimeoutError::Timeout) => json!({ "ok": false, "busy": true, "stop": false, "text": "The PDM agent is still busy with this file." }),
        Err(RecvTimeoutError::Disconnected) => json!({ "ok": false, "stop": true, "text": "The PDM agent stopped before it checked this file." }),
    }
}

/// The answer to an action that the agent stopped before it did.
fn stopped_answer() -> Value {
    json!({
        "ok": false,
        "title": "The PDM agent stopped",
        "text": "The PDM agent stopped before it did this action. Nothing was changed. Start the agent, then try again.",
    })
}

/// One client: the handshake, then MCP lines or one control request.
fn connection(mut s: PipeStream, token: &str, jobs: &Sender<Job>, status: &Shared, log: &Log, sessions: &AtomicUsize, actions: &AtomicUsize) {
    let hello = json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
    let mut session = None;
    let admit = |mode: Mode| {
        if mode == Mode::Mcp {
            if sessions.fetch_add(1, Ordering::SeqCst) >= MAX_MCP {
                sessions.fetch_sub(1, Ordering::SeqCst);
                return Err(format!("too many MCP clients at once (at most {MAX_MCP})"));
            }
            session = Some(Session(sessions));
        }
        Ok(())
    };
    let mode = match pipe::server_handshake(&mut s, token, &hello, admit) {
        Ok(m) => m,
        Err(pipe::Refused::Closed) => return,
        Err(pipe::Refused::Because(why)) => {
            log.line(&format!("refused a connection: {why}"));
            return;
        }
    };
    let _session = session;
    match mode {
        Mode::Control => {
            let deadline = Instant::now() + pipe::HANDSHAKE_WITHIN;
            let Ok(line) = s.read_line_by(deadline, pipe::MAX_SMALL_LINE) else { return };
            let ask: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            let answer = match ask["control"].as_str() {
                Some("status") => with(status, |st| st.json()),
                Some("stop") => {
                    log.line("stop asked");
                    let _ = jobs.send(Job::Stop);
                    json!({ "stopping": true })
                }
                Some("action") => run_action(&ask, jobs, log, actions),
                Some("import") => run_import(&ask, jobs, log),
                _ => json!({ "error": "unknown control request" }),
            };
            let _ = s.write_json(&answer);
        }
        Mode::Mcp => {
            let Ok(reader) = s.try_clone() else { return };
            let mut reader = BufReader::new(reader);
            loop {
                let line = match pipe::read_line(&mut reader, pipe::MAX_LINE) {
                    Ok(Some(l)) => l,
                    Ok(None) => return,
                    Err(e) => {
                        log.line(&format!("an MCP connection ended: {e}"));
                        return;
                    }
                };
                if line.trim().is_empty() {
                    continue;
                }
                let reply = match serde_json::from_str::<Value>(&line) {
                    Ok(Value::Array(_)) => Some(rpc_error(Value::Null, -32600, "batches aren't supported")),
                    Ok(msg) => {
                        let (tx, rx) = mpsc::channel();
                        if jobs.send(Job::Mcp { msg, reply: tx }).is_err() {
                            return;
                        }
                        match rx.recv() {
                            Ok(r) => r,
                            Err(_) => return, // the agent is stopping
                        }
                    }
                    Err(e) => Some(rpc_error(Value::Null, -32700, &format!("not JSON: {e}"))),
                };
                if let Some(r) = reply
                    && s.write_json(&r).is_err()
                {
                    return;
                }
            }
        }
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The server, who this agent is to it, and a fingerprint of the sign-in it used.
struct Connected {
    server: Box<dyn Server>,
    holder: Holder,
    signed_in: Option<String>,
}

/// A fingerprint of a token (never the token itself).
fn token_fingerprint(token: &str) -> String {
    pipe::hex(&pipe::hmac_sha256(b"pdm-agent sign-in", token.as_bytes())[..8])
}

/// The fingerprint of the sign-in kept for the configured server now; `None` for a development
/// server, when not signed in, or when the store can't be read.
fn current_fingerprint(opts: &Options) -> Option<String> {
    match &opts.source {
        Source::Dev(_) => None,
        Source::Http { url, .. } => opts.store.get(url).ok().flatten().map(|t| token_fingerprint(&t.token)),
    }
}

fn connect_source(opts: &Options) -> Result<Connected, String> {
    let host = Holder::this_computer().host;
    match &opts.source {
        Source::Dev(dir) => {
            let server = MemoryServer::open_dir(dir).map_err(|e| format!("development server {}: {e}", dir.display()))?;
            Ok(Connected { server: Box::new(server), holder: Holder::this_computer(), signed_in: None })
        }
        Source::Http { url, timeout } => {
            let stored = opts.store.get(url)?.ok_or_else(|| format!("not signed in to {url}: run `pdm-agent sign-in`"))?;
            let server = pdm_agent_http::HttpServer::connect(url, &stored.token, *timeout).map_err(|e| format!("{url}: {e}"))?;
            let holder = server.holder(&host);
            Ok(Connected { server: Box::new(server), holder, signed_in: Some(token_fingerprint(&stored.token)) })
        }
    }
}

fn log_renewals(renewals: &[Renewal], status: &Shared, log: &Log) {
    let mut renewed = 0;
    for r in renewals {
        if matches!(r, Renewal::Renewed(_)) {
            renewed += 1;
            continue;
        }
        tell_renewal(r, status, log);
    }
    if renewed > 0 {
        log.line(&format!("renewed {renewed} check-out(s)"));
    }
    with(status, |s| s.last_renewal = Some(utc_now()));
}

/// Tell about one check-out's change: the log, and the tray for a lost, ended or taken-back one.
/// Used by the renewal and by the lease watch, so both say the same.
fn tell_renewal(r: &Renewal, status: &Shared, log: &Log) {
    let warning = match r {
        Renewal::Renewed(_) => return,
        Renewal::Ended(path) => format!(
            "the check-out of {path} ended on the server (undone in the web portal, or it lapsed). The local copy is read-only again."
        ),
        Renewal::TakenBack(path) => format!(
            "the check-out of {path} ended on the server. The file has edits, is open in a program, or is missing here, so this PC checked it out again."
        ),
        Renewal::Lost { path, holder } => format!("lost the check-out of {path}: {holder} has it now. Local edits are kept."),
        Renewal::Failed { path, why } => format!("couldn't renew the check-out of {path}: {why}"),
    };
    log.line(&warning);
    if matches!(r, Renewal::Lost { .. } | Renewal::Ended(_) | Renewal::TakenBack(_)) {
        let title = if matches!(r, Renewal::Lost { .. }) { "Check-out lost" } else { "Check-out ended" };
        notify(status, Note { warning: true, title: title.into(), text: warning.clone() });
    }
    warn(status, warning);
}

/// Not ready: answer every request with `why` until the next tick, or until the kept sign-in
/// changes (that request is kept for the next try). `false` when asked to stop.
fn not_ready(opts: &Options, inbox: &Receiver<Job>, pending: &mut Option<Job>, activity: &mut Activity, why: String) -> bool {
    let seen = current_fingerprint(opts);
    let mut handler = NotReady { why };
    let until = Instant::now() + opts.tick;
    loop {
        let job = match pending.take() {
            Some(j) => Ok(j),
            None => inbox.recv_timeout(until.saturating_duration_since(Instant::now())),
        };
        match job {
            Ok(Job::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(Job::Mcp { msg, reply }) => {
                if current_fingerprint(opts) != seen {
                    *pending = Some(Job::Mcp { msg, reply });
                    return true;
                }
                let _ = reply.send(pdm_agent_mcp_lite::server::handle(&mut handler, &msg));
            }
            Ok(Job::Action { name, path, reply, notice }) => {
                if current_fingerprint(opts) != seen {
                    *pending = Some(Job::Action { name, path, reply, notice });
                    return true;
                }
                let _ = reply.send(json!({"ok": false, "title": "The PDM agent cannot work now", "text": handler.why.clone()}));
            }
            Ok(Job::Import { step, path, design_writes, reply }) => {
                if current_fingerprint(opts) != seen {
                    *pending = Some(Job::Import { step, path, design_writes, reply });
                    return true;
                }
                let _ = reply.send(json!({"ok": false, "stop": true, "text": handler.why.clone()}));
            }
            Ok(Job::Folder(events)) => activity.defer(events),
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

/// The agent's state as last set, with a notice when it changes between ready and not.
#[derive(Default)]
struct States {
    last: String,
}

impl States {
    fn set(&mut self, status: &Shared, log: &Log, state: String, user: Option<String>) {
        if state != self.last {
            log.line(&format!("state: {state}"));
            if state == "ready" {
                if !self.last.is_empty() {
                    notify(status, Note { warning: false, title: "PDM agent".into(), text: "Ready again.".into() });
                }
            } else {
                notify(status, Note { warning: true, title: "The PDM agent can't work now".into(), text: state.clone() });
            }
            self.last.clone_from(&state);
        }
        with(status, |s| {
            s.state = state;
            s.user = user;
        });
    }
}

/// Bring the status's view of the local root up to date, and keep the notices it raised.
fn publish(activity: &mut Activity, state: &State, mut notes: Vec<Note>, status: &Shared, log: &Log) {
    let (local, more) = activity.summary(state);
    notes.extend(more);
    with(status, |s| s.local = local);
    for n in notes {
        log.line(&format!("{}: {}", n.title, n.text));
        if n.warning {
            warn(status, format!("{}: {}", n.title, n.text));
        }
        notify(status, n);
    }
}

/// Saved files of a connector with `auto_checkin` wait for their check-in, when a sidecar file is beside them.
/// A sidecar written after its file queues the file too. A file with no sidecar is not an add-in's export
/// (a STEP copy for CAM, an export by hand), so it does not wait.
fn queue_exports(exports: &mut PendingExports, registry: &mut Registry, events: &[FolderEvent]) {
    for event in events {
        match event {
            FolderEvent::Saved { path, sha256, .. } => {
                let waits = registry
                    .for_path(path)
                    .is_some_and(|c| c.auto_checkin() && c.sidecar().is_some_and(|spec| spec.path_for(path).is_file()));
                if waits {
                    exports.saved(path.clone(), sha256.clone(), Instant::now());
                }
            }
            FolderEvent::SidecarChanged { export } => {
                // The same check as for a save: the sidecar, by the configured name, must be there.
                let waits = registry
                    .for_path(export)
                    .is_some_and(|c| c.auto_checkin() && c.sidecar().is_some_and(|spec| spec.path_for(export).is_file()));
                if waits && let Ok((sha256, _)) = sha256_file(export) {
                    exports.saved(export.clone(), sha256, Instant::now());
                }
            }
            FolderEvent::Removed { path } => exports.removed(path),
            _ => {}
        }
    }
}

/// The project path of a file under the local root, else its full path, for a message.
fn shown_path(root: &Path, file: &Path) -> String {
    match ProjectPath::from_local(root, file) {
        Some(path) => path.to_string(),
        None => file.display().to_string(),
    }
}

/// Check in the export files whose save is complete, and tell the user in the tray.
fn run_exports(exports: &mut PendingExports, tools: &mut PdmTools<'_, '_>, activity: &mut Activity, status: &Shared, log: &Log) {
    let now = Instant::now();
    let due = exports.due(now, EXPORT_QUIET);
    if due.is_empty() {
        return;
    }
    let mut notes = Vec::new();
    for due in due {
        match auto_check_in(tools.workspace, tools.registry, &due.path, &due.sha256) {
            AutoCheckIn::CheckedIn { path, number } => notes.push(Note {
                warning: false,
                title: "Checked in".into(),
                text: format!("{path} is version {number} in the PDM. You still hold the check-out."),
            }),
            AutoCheckIn::Added { path, .. } => notes.push(Note {
                warning: false,
                title: "Added to the PDM".into(),
                text: format!("{path} is version 1 in the PDM. It is checked out to you."),
            }),
            AutoCheckIn::Unchanged(path) => log.line(&format!("automatic check-in: {path} is unchanged")),
            AutoCheckIn::Wait(why) => {
                if now.saturating_duration_since(due.first) >= SIDECAR_WAIT {
                    let shown = shown_path(tools.workspace.root(), &due.path);
                    notes.push(Note { warning: true, title: "Not checked in".into(), text: format!("{shown}: {why}. The agent stopped waiting.") });
                } else {
                    exports.wait_again(due, now);
                }
            }
            AutoCheckIn::Skipped { path, why } => {
                notes.push(Note { warning: true, title: "Not checked in".into(), text: format!("{path}: {why}") });
            }
            AutoCheckIn::Failed { path, why } => {
                notes.push(Note { warning: true, title: "Automatic check-in failed".into(), text: format!("{path}: {why}") });
            }
            AutoCheckIn::Ignored(_) => {}
        }
        for w in tools.workspace.take_warnings() {
            notes.push(Note { warning: true, title: "Item properties not written".into(), text: w });
        }
    }
    publish(activity, tools.workspace.state(), notes, status, log);
}

/// The worker: open, serve, and open again when the sign-in changes; until `Stop`.
fn worker(opts: Options, inbox: Receiver<Job>, status: &Shared, log: &Log) {
    let cam_jobs_dir = opts.config.cam_jobs_dir.as_deref().and_then(|d| ProjectPath::new(d).ok());
    let mut activity = Activity::new(&opts.root, cam_jobs_dir.clone());
    let mut pending: Option<Job> = None;
    let mut states = States::default();
    // Saved export files waiting for their automatic check-in. They stay through a reopen after a
    // sign-in change.
    let mut exports = PendingExports::default();
    let settings = crate::actions::Settings { post_dir: opts.config.post_dir.clone(), program_extension: opts.config.program_extension.clone() };
    loop {
        // Open what the agent acts with, or say why it can't.
        let conn = match connect_source(&opts) {
            Ok(c) => c,
            Err(why) => {
                with(status, |s| s.role = None);
                states.set(status, log, why.clone(), None);
                if !not_ready(&opts, &inbox, &mut pending, &mut activity, why) {
                    return;
                }
                continue;
            }
        };
        with(status, |s| s.role = conn.server.role());
        let mut ws = match Workspace::open(&opts.root, conn.server.as_ref(), conn.holder.clone()) {
            Ok(ws) => ws,
            Err(e) => {
                let why = e.to_string();
                states.set(status, log, why.clone(), Some(conn.holder.user.clone()));
                if !not_ready(&opts, &inbox, &mut pending, &mut activity, why) {
                    return;
                }
                continue;
            }
        };
        let user = conn.holder.user.clone();
        let mut registry = crate::registry(&opts.config);
        let mut monitor = crate::monitor::Monitor::default();
        ws.set_lock_conventions(registry.lock_conventions());
        ws.set_design_stamp(opts.config.design_stamp_key.clone(), registry.design_stamps());
        ws.set_sidecars(registry.sidecars());
        ws.set_design_properties(if opts.config.design_properties { registry.design_properties() } else { Vec::new() });
        ws.set_design_links(if opts.config.design_references { registry.design_links() } else { Vec::new() });
        log_renewals(&ws.renew_leases(), status, log);
        with(status, |s| s.last_check = Some(utc_now()));
        states.set(status, log, "ready".into(), Some(user.clone()));
        let mut notes = activity.look_at_open(ws.state());
        let deferred = activity.take_deferred();
        notes.extend(activity.on_events(ws.state(), &deferred, &utc_now()));
        publish(&mut activity, ws.state(), notes, status, log);
        let mut last_check = Instant::now();
        // Withdrawn programs already warned about (record ids), so each is warned about once.
        let mut warned_withdrawn = std::collections::HashSet::new();
        let mut cam_asks = CamAsks::default();
        warn_withdrawn(&ws, &mut warned_withdrawn, status, log);
        let mut lease = LeaseWatch::default();
        log_floor_edits(&ws, floor_settle(opts.tick), log);
        let shop_dir = opts.config.shop_dir.as_deref().and_then(|d| ProjectPath::new(d).ok());
        let mut tools = PdmTools {
            workspace: &mut ws,
            registry: &mut registry,
            approver: (opts.approver)(),
            cam_jobs_dir: cam_jobs_dir.clone(),
            shop_dir,
            floor_dir: opts.config.floor_dir.clone(),
            solidcraft_cli: crate::pdm::solidcraft_cli(&opts.config),
        solidcraft_rebuilt_bodies: crate::pdm::solidcraft_rebuilt_bodies(&opts.config),
            cam_pool: opts.config.cam.as_ref().and_then(|c| c.runner_pool.clone()),
            program_extension: opts.config.program_extension.clone(),
        };
        loop {
            let job = match pending.take() {
                Some(j) => Ok(j),
                None => inbox.recv_timeout(if !exports.is_empty() {
                    opts.tick.min(EXPORT_POLL)
                } else if activity.any_open() {
                    opts.tick.min(Duration::from_secs(1))
                } else {
                    opts.tick
                }),
            };
            let changed = current_fingerprint(&opts) != conn.signed_in;
            match job {
                Ok(Job::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Job::Mcp { msg, reply }) if changed => {
                    log.line("the kept sign-in changed; opening again");
                    pending = Some(Job::Mcp { msg, reply });
                    break;
                }
                Ok(Job::Action { name, path, reply, notice }) if changed => {
                    log.line("the kept sign-in changed; opening again");
                    pending = Some(Job::Action { name, path, reply, notice });
                    break;
                }
                Ok(Job::Import { step, path, design_writes, reply }) if changed => {
                    log.line("the kept sign-in changed; opening again");
                    pending = Some(Job::Import { step, path, design_writes, reply });
                    break;
                }
                Err(RecvTimeoutError::Timeout) if changed => {
                    log.line("the kept sign-in changed; opening again");
                    break;
                }
                Ok(Job::Mcp { msg, reply }) => {
                    if let Some(r) = tools.workspace.renew_leases_if_due(opts.renew_every) {
                        log_renewals(&r, status, log);
                    }
                    with(status, |s| {
                        s.busy = true;
                        s.requests += 1;
                    });
                    let answer = pdm_agent_mcp_lite::server::handle(&mut tools, &msg);
                    with(status, |s| s.busy = false);
                    let _ = reply.send(answer);
                    publish(&mut activity, tools.workspace.state(), Vec::new(), status, log);
                }
                Ok(Job::Action { name, path, reply, notice }) => {
                    if let Some(r) = tools.workspace.renew_leases_if_due(opts.renew_every) {
                        log_renewals(&r, status, log);
                    }
                    with(status, |s| {
                        s.busy = true;
                        s.requests += 1;
                        s.doing = Some(crate::actions::doing(&name, path.as_deref()));
                    });
                    let outcome = crate::actions::run(&mut tools, &settings, &name, path.as_deref());
                    with(status, |s| {
                        s.busy = false;
                        s.doing = None;
                    });
                    let delivered = reply.send(outcome.json()).is_ok();
                    if outcome.ok {
                        log.line(&format!("action {name}: done"));
                        // The panel watch shows its own result, unless it stopped waiting.
                        if notice || !delivered {
                            notify(status, Note { warning: false, title: outcome.title.clone(), text: outcome.text.clone() });
                        }
                    } else {
                        log.line(&format!("action {name}: failed: {}", outcome.text));
                    }
                    if !outcome.ok && !delivered {
                        // Nobody is waiting for the answer any more: the tray must say why.
                        notify(status, Note { warning: true, title: outcome.title.clone(), text: outcome.text.clone() });
                    }
                    publish(&mut activity, tools.workspace.state(), Vec::new(), status, log);
                }
                Ok(Job::Import { step, path, design_writes, reply }) => {
                    if let Some(r) = tools.workspace.renew_leases_if_due(opts.renew_every) {
                        log_renewals(&r, status, log);
                    }
                    let file = path.rsplit('/').next().unwrap_or_default().to_string();
                    let doing = if step == "add" { format!("importing {file}") } else { format!("checking {file} for the import") };
                    with(status, |s| {
                        s.busy = true;
                        s.requests += 1;
                        s.doing = Some(doing);
                    });
                    let answer = crate::import::serve(tools.workspace, &step, &path, design_writes);
                    with(status, |s| {
                        s.busy = false;
                        s.doing = None;
                    });
                    let _ = reply.send(answer);
                    publish(&mut activity, tools.workspace.state(), Vec::new(), status, log);
                }
                Ok(Job::Folder(events)) => {
                    queue_exports(&mut exports, tools.registry, &events);
                    let notes = activity.on_events(tools.workspace.state(), &events, &utc_now());
                    publish(&mut activity, tools.workspace.state(), notes, status, log);
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Files changed with no event (a missed one) show up here at the latest.
                    publish(&mut activity, tools.workspace.state(), Vec::new(), status, log);
                }
            }
            if monitor.step(&mut activity, tools.registry) {
                publish(&mut activity, tools.workspace.state(), Vec::new(), status, log);
            }
            if !exports.is_empty() {
                run_exports(&mut exports, &mut tools, &mut activity, status, log);
            }
            // Duties when due, whatever woke the worker: the server check, then renewal.
            if last_check.elapsed() >= opts.tick {
                last_check = Instant::now();
                // Floor edits are logged whether or not the server answers; only sending waits.
                log_floor_edits(tools.workspace, floor_settle(opts.tick), log);
                match tools.workspace.server().check() {
                    Ok(()) => {
                        with(status, |s| {
                            s.last_check = Some(utc_now());
                            s.role = tools.workspace.server().role();
                        });
                        states.set(status, log, "ready".into(), Some(user.clone()));
                        send_waiting_cam_records(tools.workspace, log);
                        send_waiting_properties(tools.workspace, log);
                        warn_withdrawn(tools.workspace, &mut warned_withdrawn, status, log);
                        cam_duties(&mut tools, opts.config.runner.as_ref(), &mut cam_asks, status, log);
                        if opts.config.lease_watch {
                            lease_watch(tools.workspace, &mut lease, status, log);
                        }
                    }
                    Err(ServerError::SignInRefused) => {
                        log.line("the server refused the sign-in; opening again");
                        break;
                    }
                    Err(e) => states.set(status, log, e.to_string(), Some(user.clone())),
                }
            }
            if let Some(r) = tools.workspace.renew_leases_if_due(opts.renew_every) {
                log_renewals(&r, status, log);
            }
        }
    }
}

/// Ask the running agent to plan one import step for one file (`check` in this PR). It waits up
/// to [`IMPORT_WAIT`] for the answer, as [`action`] does.
pub fn import_step(ep: &Endpoint, step: &str, path: &str, design_writes: bool) -> Result<Value, ActionError> {
    let mut s = match pipe::connect(ep, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(ConnectError::NotRunning) => return Err(ActionError::NotRunning),
        Err(ConnectError::Io(e)) => return Err(ActionError::Failed(format!("the PDM agent's pipe: {e}"))),
    };
    let token = ep.read_token().map_err(|e| ActionError::Failed(format!("the PDM agent's token file: {e}")))?;
    pipe::client_handshake(&mut s, &token, Mode::Control).map_err(ActionError::Failed)?;
    let ask = json!({ "control": "import", "step": step, "path": path, "design_writes": design_writes });
    s.write_json(&ask).map_err(|e| ActionError::Failed(e.to_string()))?;
    let deadline = Instant::now() + IMPORT_WAIT + Duration::from_secs(30);
    let line = s.read_line_by(deadline, pipe::MAX_LINE as usize).map_err(|e| ActionError::Failed(e.to_string()))?;
    serde_json::from_str(&line).map_err(|e| ActionError::Failed(e.to_string()))
}

/// Ask the running agent one control request (`status`, `stop`).
pub fn control(ep: &Endpoint, what: &str) -> Result<Value, String> {
    let mut s = match pipe::connect(ep, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(ConnectError::NotRunning) => return Err("the PDM agent isn't running".into()),
        Err(ConnectError::Io(e)) => return Err(format!("the PDM agent's pipe: {e}")),
    };
    let token = ep.read_token().map_err(|e| format!("the PDM agent's token file: {e}"))?;
    pipe::client_handshake(&mut s, &token, Mode::Control)?;
    s.write_json(&json!({ "control": what })).map_err(|e| e.to_string())?;
    let line = s.read_line_by(Instant::now() + Duration::from_secs(10), 64 * 1024).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

/// Why a user action could not be asked of the running agent.
#[derive(Debug)]
pub enum ActionError {
    /// No agent is running on this computer.
    NotRunning,
    /// The agent could not be reached or did not answer; the text says why.
    Failed(String),
}

/// Ask the running agent to do one user action, and wait up to `wait` for its answer.
pub fn action(ep: &Endpoint, name: &str, path: Option<&str>, wait: Duration) -> Result<Value, ActionError> {
    let mut s = match pipe::connect(ep, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(ConnectError::NotRunning) => return Err(ActionError::NotRunning),
        Err(ConnectError::Io(e)) => return Err(ActionError::Failed(format!("the PDM agent's pipe: {e}"))),
    };
    let token = ep.read_token().map_err(|e| ActionError::Failed(format!("the PDM agent's token file: {e}")))?;
    pipe::client_handshake(&mut s, &token, Mode::Control).map_err(ActionError::Failed)?;
    s.write_json(&json!({ "control": "action", "action": name, "path": path })).map_err(|e| ActionError::Failed(e.to_string()))?;
    let deadline = Instant::now() + wait + Duration::from_secs(30);
    let line = s.read_line_by(deadline, 64 * 1024).map_err(|e| ActionError::Failed(e.to_string()))?;
    serde_json::from_str(&line).map_err(|e| ActionError::Failed(e.to_string()))
}

/// `pdm-agent mcp`: the bridge between an MCP client on stdio and the running agent. It never
/// opens the workspace. When the agent can't be reached it still answers `initialize` and
/// `tools/list`, and each tool call says why it can't run; it tries again on the next message.
pub fn bridge(ep: &Endpoint) -> Result<(), Failure> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut out = std::io::stdout().lock();
    let mut link: Option<(BufReader<PipeStream>, PipeStream)> = None;
    loop {
        let line = match pipe::read_line(&mut input, pipe::MAX_LINE) {
            Ok(Some(l)) => l,
            Ok(None) => return Ok(()),
            Err(e) => return Err(Failure::Other(format!("stdin: {e}"))),
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(_)) => Some(rpc_error(Value::Null, -32600, "batches aren't supported")),
            Ok(msg) => forward(ep, &mut link, &msg),
            Err(e) => Some(rpc_error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        if let Some(r) = reply {
            let mut bytes = serde_json::to_vec(&r).map_err(|e| Failure::Other(e.to_string()))?;
            bytes.push(b'\n');
            out.write_all(&bytes).and_then(|()| out.flush()).map_err(|e| Failure::Other(format!("stdout: {e}")))?;
        }
    }
}

fn open_link(ep: &Endpoint) -> Result<(BufReader<PipeStream>, PipeStream), String> {
    let mut s = match pipe::connect(ep, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(ConnectError::NotRunning) => {
            return Err("the PDM agent isn't running on this computer; start it with `pdm-agent serve`".into());
        }
        Err(ConnectError::Io(e)) => return Err(format!("the PDM agent's pipe: {e}")),
    };
    let token = ep.read_token().map_err(|e| format!("the PDM agent's token file: {e}"))?;
    pipe::client_handshake(&mut s, &token, Mode::Mcp)?;
    let reader = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
    Ok((reader, s))
}

/// Send one message to the agent and bring back its answer (`None` for a notification).
fn forward(ep: &Endpoint, link: &mut Option<(BufReader<PipeStream>, PipeStream)>, msg: &Value) -> Option<Value> {
    let expects_reply = msg.get("id").is_some();
    // A broken link found on writing delivered nothing, so one fresh try is safe.
    for _ in 0..2 {
        if link.is_none() {
            match open_link(ep) {
                Ok(l) => *link = Some(l),
                Err(why) => return pdm_agent_mcp_lite::server::handle(&mut NotReady { why }, msg),
            }
        }
        let Some((reader, writer)) = link.as_mut() else { continue };
        if writer.write_json(msg).is_err() {
            *link = None;
            continue;
        }
        if !expects_reply {
            return None;
        }
        return match pipe::read_line(reader, u64::MAX) {
            Ok(Some(line)) => serde_json::from_str(&line).ok().or_else(|| Some(rpc_error(msg["id"].clone(), -32603, "the agent's answer isn't JSON"))),
            _ => {
                // It may have acted before it went away: say so rather than send it again.
                *link = None;
                let why = "the PDM agent stopped while answering; it may have done it already. Check with pdm_status".to_string();
                pdm_agent_mcp_lite::server::handle(&mut NotReady { why }, msg)
            }
        };
    }
    pdm_agent_mcp_lite::server::handle(&mut NotReady { why: "couldn't reach the PDM agent".into() }, msg)
}


/// How long a pulled copy must be left alone before its change is logged: the tick, at most 5 s.
fn floor_settle(tick: Duration) -> Duration {
    tick.min(Duration::from_secs(5))
}

/// Decided 2026-11-25: log a floor edit of a pulled program (the agent's log, and a record for the
/// PE on the server); the edited program is never sent.
fn log_floor_edits(ws: &Workspace, settle: Duration, log: &Log) {
    match pdm_agent_core::cam::log_floor_edits(ws, settle) {
        Ok(found) => {
            for f in found {
                log.line(&f.log_line(&ws.holder().host));
            }
        }
        Err(e) => log.line(&format!("couldn't check the pulled programs for floor edits: {e}")),
    }
}

/// The lease watch's state, kept by the worker for one open workspace.
#[derive(Default)]
struct LeaseWatch {
    /// The newest audit row read. `None` until the first call.
    cursor: Option<i64>,
    /// The holder text last noticed, by item id. An entry is removed when the lease is this PC's
    /// or free, so a later holder is noticed again.
    seen: BTreeMap<String, String>,
    /// The server has no audit route: the watch is off until the agent starts again.
    no_route_logged: bool,
    /// The first call has read the leases of the check-outs and the edited files.
    started: bool,
}

/// The audit actions that change who holds a lease.
const LEASE_ACTIONS: [&str; 3] = ["item.checkout", "item.undo_checkout", "item.checkin"];

/// Audit pages read on one tick, at most.
const AUDIT_PAGES_PER_TICK: usize = 5;

/// The lease watch, on the worker's tick with the server answering. The first call reads the
/// leases of the check-outs here and of the edited files. Later calls read the audit log since the
/// last call, and each tracked item it names gets one lease read. What the user is told is in
/// [`check_lease`].
fn lease_watch(ws: &mut Workspace, watch: &mut LeaseWatch, status: &Shared, log: &Log) {
    if watch.no_route_logged {
        return;
    }
    if !watch.started {
        match ws.server().audit_since(None) {
            Ok(page) => watch.cursor = Some(page.next),
            Err(e) => {
                audit_failed(&e, watch, log);
                return;
            }
        }
        for (path, item) in records(ws) {
            let here = ws.state().get(&path).is_some_and(|lf| lf.checked_out);
            match ws.has_local_edits(&path) {
                Ok(edited) if here || edited => check_lease(ws, &path, &item, watch, status, log),
                Ok(_) => {}
                Err(e) => log.line(&format!("the lease of {path} couldn't be checked: {e}")),
            }
        }
        watch.started = true;
        return;
    }
    let mut cursor = watch.cursor;
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for _ in 0..AUDIT_PAGES_PER_TICK {
        let page = match ws.server().audit_since(cursor) {
            Ok(page) => page,
            Err(e) => {
                audit_failed(&e, watch, log);
                return;
            }
        };
        changed.extend(page.rows.iter().filter(|r| LEASE_ACTIONS.contains(&r.action.as_str())).filter_map(|r| r.item.clone()));
        cursor = Some(page.next);
        if !page.more {
            break;
        }
    }
    watch.cursor = cursor;
    for (path, item) in records(ws) {
        if changed.contains(&item) {
            check_lease(ws, &path, &item, watch, status, log);
        }
    }
}

/// Every record's path and item id.
fn records(ws: &Workspace) -> Vec<(ProjectPath, String)> {
    ws.state().files.values().map(|lf| (lf.path.clone(), lf.item.clone())).collect()
}

/// An audit read that failed. No route means an older server: the watch stops, with one line. Any
/// other error is logged, and the next tick tries again.
fn audit_failed(e: &ServerError, watch: &mut LeaseWatch, log: &Log) {
    if matches!(e, ServerError::NoRoute(_)) {
        watch.no_route_logged = true;
        log.line("this PDM server has no audit route; the lease watch is off");
    } else {
        log.line(&format!("the lease watch couldn't read the audit log: {e}"));
    }
}

/// Read one tracked file's lease and act on it:
/// - Held by this account on another computer, and not checked out here: one notice to check the
///   check-out in the web portal or on that PC, or to take it over here.
/// - Held elsewhere, and checked out here: the check-out is lost, as the renewal says.
/// - Free, and checked out here: the check-out ends here when the local copy can end, or the lease
///   is taken back otherwise, as the renewal does.
/// - Held here, or held by another account on a file not checked out here: nothing.
///
/// A holder is noticed once: the same holder text on the next tick says nothing.
fn check_lease(ws: &mut Workspace, path: &ProjectPath, item: &str, watch: &mut LeaseWatch, status: &Shared, log: &Log) {
    let seen = match ws.lease_seen(path) {
        Ok(seen) => seen,
        Err(e) => {
            log.line(&format!("the lease of {path} couldn't be read: {e}"));
            return;
        }
    };
    let here = ws.state().get(path).is_some_and(|lf| lf.checked_out);
    let holder = match &seen {
        LeaseSeen::SameAccountElsewhere(h) | LeaseSeen::OtherAccount(h) => h.clone(),
        LeaseSeen::Here | LeaseSeen::Free => {
            watch.seen.remove(item);
            if seen == LeaseSeen::Free && here {
                free_check_out(ws, path, status, log);
            }
            return;
        }
    };
    let text = holder.to_string();
    if watch.seen.get(item) == Some(&text) {
        return;
    }
    watch.seen.insert(item.to_string(), text);
    if here {
        tell_renewal(&Renewal::Lost { path: path.clone(), holder }, status, log);
    } else if matches!(seen, LeaseSeen::SameAccountElsewhere(_)) {
        let place = if is_portal(ws.server(), &holder) { "in the web portal".to_string() } else { format!("on {}", holder.host) };
        let text = format!(
            "You checked out {path} {place}. This PC can't check it in until that check-out ends. Run `pdm-agent take-over {path}` to take it over here."
        );
        log.line(&text);
        notify(status, Note { warning: false, title: "Checked out elsewhere".into(), text });
    }
}

/// A check-out here whose lease is free on the server. It ends here when
/// [`Workspace::may_end_here`] is true. Otherwise the check-out is made again here, as the renewal
/// does. A lease that another computer holds by then is reported as lost. This never takes over a
/// lease: a take-over asks the user first.
fn free_check_out(ws: &mut Workspace, path: &ProjectPath, status: &Shared, log: &Log) {
    match ws.may_end_here(path) {
        Ok(true) => match ws.end_check_out_here(path) {
            Ok(_) => tell_renewal(&Renewal::Ended(path.clone()), status, log),
            Err(e) => log.line(&format!("the check-out of {path} couldn't be ended here: {e}")),
        },
        Ok(false) => match ws.check_out(path) {
            Ok(_) => tell_renewal(&Renewal::TakenBack(path.clone()), status, log),
            Err(WorkspaceError::Server(ServerError::LeasedByOther(l))) => {
                tell_renewal(&Renewal::Lost { path: path.clone(), holder: l.holder }, status, log)
            }
            Err(e) => log.line(&format!("the check-out of {path} couldn't be taken back: {e}")),
        },
        Err(e) => log.line(&format!("the check-out of {path} couldn't be checked: {e}")),
    }
}

/// Whether `holder` is the web portal: the server's own host name, as the portal reports it.
fn is_portal(server: &dyn Server, holder: &Holder) -> bool {
    server.portal_host().is_some_and(|host| host.eq_ignore_ascii_case(&holder.host))
}

/// The question before a take-over, naming where the check-out is now.
pub fn take_over_question(server: &dyn Server, path: &ProjectPath, from: Option<&Holder>) -> String {
    let place = match from {
        Some(h) if is_portal(server, h) => "the web portal".to_string(),
        Some(h) => h.host.clone(),
        None => "another computer".to_string(),
    };
    format!("Take over your check-out of {path} from {place}? Unsaved work there is not checked in.")
}

/// Decided 2026-11-25: when a program pulled to this PC is withdrawn, warn at once (a tray notice
/// and the log), while its copy is still here; once per withdrawal. Checked when the agent opens
/// and on every tick the server answers (one listing of the programs). A program released again
/// and withdrawn later is warned about again. The copy is left where it is.
fn warn_withdrawn(ws: &Workspace, warned: &mut std::collections::HashSet<String>, status: &Shared, log: &Log) {
    let Ok(now) = pdm_agent_core::cam::withdrawn_pulls(ws) else { return };
    let ids: std::collections::HashSet<String> = now.iter().map(|(p, _)| p.record.clone()).collect();
    warned.retain(|id| ids.contains(id));
    for (p, state) in now {
        if warned.insert(p.record.clone()) {
            let name = std::path::Path::new(&p.file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.program.clone());
            log.line(&format!("program {state} on the server, still on this PC: {} (record {})", p.file, p.record));
            notify(
                status,
                Note {
                    warning: true,
                    title: "Program withdrawn".into(),
                    text: format!(
                        "{name} ({}) is {state} on the server, but the copy pulled to this PC is still at {}. Check with the PE before running it.",
                        p.job, p.file
                    ),
                },
            );
        }
    }
}

/// On the tick, with the server answering: send CAM records left waiting, and log what happened.
fn send_waiting_cam_records(ws: &Workspace, log: &Log) {
    let waiting = pdm_agent_core::cam::CamRecords::load(ws.root()).map(|r| r.waiting()).unwrap_or(0);
    if waiting == 0 {
        return;
    }
    match pdm_agent_core::cam::send_cam_records(ws) {
        Ok(sent) => {
            if let Some(line) = sent.summary() {
                log.line(&line);
            }
        }
        Err(e) => log.line(&format!("the CAM records couldn't be read: {e}")),
    }
}

/// On the tick, with the server answering: send the design values that wait, and log what went.
fn send_waiting_properties(ws: &mut Workspace, log: &Log) {
    match ws.send_waiting_properties() {
        Ok(sent) => {
            for (path, note) in sent {
                if !note.pushed.is_empty() {
                    log.line(&format!("{path}: sent the design's values to the server: {}", note.pushed.join(", ")));
                }
            }
        }
        Err(e) => log.line(&format!("the waiting design values could not be sent: {e}")),
    }
}

/// When this runner last asked the server for a job, and whether it said the server has no jobs.
#[derive(Default)]
struct CamAsks {
    last: Option<Instant>,
    no_route_logged: bool,
    runner_id: Option<String>,
}

fn runner_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("runner-{}-{}", std::process::id(), nanos)
}

/// The CAM duties on a tick with the server answering: queued jobs that finished get a note, and
/// the runner asks for a job when it is due and runs the one it gets. Nothing here waits for a
/// person.
fn cam_duties(tools: &mut PdmTools<'_, '_>, runner: Option<&RunnerConfig>, asks: &mut CamAsks, status: &Shared, log: &Log) {
    let root = tools.workspace.root().to_path_buf();
    match cam_queue::finished(tools.workspace.server(), &root) {
        Ok(done) => {
            for (q, job) in done {
                log.line(&format!("queued CAM job {} for {} is {}", q.id, q.what, job.status));
                notify(status, cam_queue::note_for(&q, &job));
            }
        }
        Err(e) => log.line(&format!("the queued CAM jobs couldn't be read: {e}")),
    }
    let Some(cfg) = runner else { return };
    if asks.last.is_some_and(|t| t.elapsed() < Duration::from_secs(cfg.every_seconds)) {
        return;
    }
    asks.last = Some(Instant::now());
    if asks.runner_id.is_none() {
        asks.runner_id = Some(runner_id());
    }
    if let Some(runner_id) = &asks.runner_id {
        if let Err(e) = cam_queue::report_runner(tools, cfg, runner_id) {
            log.line(&format!("the runner report was not sent: {e}"));
        }
    }
    let job = match cam_queue::claim(tools.workspace.server(), cfg) {
        Ok(job) => job,
        Err(ServerError::NoRoute(_)) => {
            if !asks.no_route_logged {
                asks.no_route_logged = true;
                log.line("this PDM server has no agent jobs; the runner waits");
            }
            return;
        }
        Err(e) => {
            log.line(&format!("the runner couldn't claim a job: {e}"));
            return;
        }
    };
    asks.no_route_logged = false;
    let Some(job) = job else { return };
    with(status, |s| {
        s.busy = true;
        s.doing = Some(format!("running CAM job {}", job.id));
    });
    let _ = cam_queue::run_claimed(tools, cfg, &job, &|line: &str| log.line(line));
    with(status, |s| {
        s.busy = false;
        s.doing = None;
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pdm_agent_http::tokens::{MemoryTokenStore, StoredToken};

    #[test]
    fn utc_now_looks_right() {
        let now = utc_now();
        assert_eq!(now.len(), 20, "{now}");
        assert!(now.starts_with("20") && now.ends_with('Z') && now.as_bytes()[10] == b'T', "{now}");
    }

    /// Allows everything, and remembers each question.
    struct AllowAll(Arc<Mutex<Vec<String>>>);

    impl Approver for AllowAll {
        fn approve(&self, question: &str) -> bool {
            self.0.lock().unwrap().push(question.to_string());
            true
        }
    }

    fn options(root: &std::path::Path, source: Source, store: Arc<dyn TokenStore + Send + Sync>, asked: &Arc<Mutex<Vec<String>>>) -> Options {
        let asked = Arc::clone(asked);
        Options {
            config: AgentConfig::default(),
            root: root.to_path_buf(),
            source,
            renew_every: Duration::from_secs(3600),
            tick: Duration::from_millis(200),
            store,
            approver: Box::new(move || -> Box<dyn Approver> { Box::new(AllowAll(Arc::clone(&asked))) }),
            panel: None,
        }
    }

    fn start(ep: &Endpoint, opts: Options) -> std::thread::JoinHandle<bool> {
        let theirs = ep.clone();
        let h = std::thread::spawn(move || matches!(serve(&theirs, opts), Ok(None)));
        let until = Instant::now() + Duration::from_secs(10);
        while control(ep, "status").is_err() {
            assert!(Instant::now() < until, "the agent didn't start");
            std::thread::sleep(Duration::from_millis(20));
        }
        h
    }

    /// Wait until the agent's state matches.
    fn state_becomes(ep: &Endpoint, want: impl Fn(&str) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let s = control(ep, "status").unwrap();
            if want(s["state"].as_str().unwrap_or_default()) {
                return s;
            }
            assert!(Instant::now() < until, "state stayed {}", s["state"]);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ask(link: &mut (BufReader<PipeStream>, PipeStream), msg: Value) -> Value {
        link.1.write_json(&msg).unwrap();
        serde_json::from_str(&pipe::read_line(&mut link.0, pipe::MAX_LINE).unwrap().unwrap()).unwrap()
    }

    fn call(id: u64, tool: &str, args: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": args } })
    }

    fn stop_and_wait(ep: &Endpoint, h: std::thread::JoinHandle<bool>) {
        assert_eq!(control(ep, "stop").unwrap()["stopping"], true);
        let until = Instant::now() + Duration::from_secs(10);
        while !h.is_finished() {
            assert!(Instant::now() < until, "the agent didn't stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(h.join().unwrap(), "serve ended cleanly");
    }

    /// Four `serve` calls at once: one agent starts, and the other three report it as running.
    #[cfg(unix)]
    #[test]
    fn four_serves_at_once_start_one_agent() {
        let (data, root, server_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        drop(MemoryServer::open_dir(server_dir.path()).unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(MemoryTokenStore::default());
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut threads: Vec<std::thread::JoinHandle<bool>> = Vec::new();
        for _ in 0..4 {
            let (theirs, barrier) = (ep.clone(), Arc::clone(&barrier));
            let opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), store.clone(), &asked);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                match serve(&theirs, opts) {
                    Ok(Some(Started::AlreadyRunning(_))) => true,
                    Ok(None) => false,
                    Err(Failure::Other(m)) => panic!("serve failed: {m}"),
                    Err(_) => panic!("serve failed"),
                }
            }));
        }

        // Wait for the one agent that won, then for the three that lost.
        let until = Instant::now() + Duration::from_secs(30);
        while control(&ep, "status").is_err() {
            assert!(Instant::now() < until, "no agent started");
            std::thread::sleep(Duration::from_millis(20));
        }
        state_becomes(&ep, |s| s == "ready");
        let until = Instant::now() + Duration::from_secs(30);
        while threads.iter().filter(|h| h.is_finished()).count() < 3 {
            assert!(Instant::now() < until, "three serves didn't return");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(threads.iter().filter(|h| h.is_finished()).count(), 3, "exactly three serves returned");
        let winner = threads.iter().position(|h| !h.is_finished()).unwrap();
        let winner = threads.remove(winner);
        for h in threads {
            assert!(h.join().unwrap(), "a serve that lost the start reports AlreadyRunning");
        }

        assert_eq!(control(&ep, "stop").unwrap()["stopping"], true);
        let until = Instant::now() + Duration::from_secs(30);
        while !winner.is_finished() {
            assert!(Instant::now() < until, "the agent didn't stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!winner.join().unwrap(), "the agent that started served, then stopped");
    }

    /// The agent that holds the lock dies before it answers: a waiting serve takes the lock and starts.
    #[cfg(unix)]
    #[test]
    fn a_serve_starts_when_the_holder_dies_during_its_start() {
        let (data, root, server_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        drop(MemoryServer::open_dir(server_dir.path()).unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        pipe::prepare_data_dir(&ep.data_dir).unwrap();
        let lock = ServeLock::take(&ep).unwrap().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1000));
            drop(lock);
        });
        let asked = Arc::new(Mutex::new(Vec::new()));
        let opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked);
        let theirs = ep.clone();
        let h = std::thread::spawn(move || matches!(serve(&theirs, opts), Ok(None)));
        let until = Instant::now() + Duration::from_secs(8);
        while control(&ep, "status").is_err() {
            assert!(Instant::now() < until, "no agent started within 8 s, although the lock was free after 1 s");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(control(&ep, "stop").unwrap()["stopping"], true);
        assert!(h.join().unwrap(), "the waiting serve served, then stopped");
    }

    /// Through the real pipe: the agent starts, answers MCP, asks before a change, refuses a
    /// client without the token, refuses a second start, and stops.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn the_agent_serves_mcp_through_its_pipe_and_stops() {
        let (data, root, server_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let hinge = ProjectPath::new("Asm/Hinge.sc").unwrap();
        {
            let s = MemoryServer::open_dir(server_dir.path()).unwrap();
            s.add(&hinge, b"hinge", &Holder { user: "designer".into(), host: "PC1".into() }, &[]).unwrap();
        }
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(MemoryTokenStore::default());
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), store.clone(), &asked));
        let s = state_becomes(&ep, |s| s == "ready");
        assert_eq!(s["user"], Holder::this_computer().user);
        assert!(s["role"].is_null(), "a development server has no role: {s}");

        // A second start finds this one.
        let again = serve(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), store.clone(), &asked));
        assert!(matches!(again, Ok(Some(Started::AlreadyRunning(_)))));

        let mut link = open_link(&ep).unwrap();
        let init = ask(&mut link, json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }));
        assert_eq!(init["result"]["serverInfo"]["name"], "pdm-agent");
        let out = ask(&mut link, call(2, "pdm_check_out", json!({ "path": "Asm/Hinge.sc" })));
        assert_eq!(out["result"]["isError"], false, "{out}");
        assert!(asked.lock().unwrap()[0].contains("Check out Asm/Hinge.sc"), "{:?}", asked.lock().unwrap());
        assert!(MemoryServer::open_dir(server_dir.path()).unwrap().find(&hinge).unwrap().unwrap().lease.is_some());

        // A client that can't prove it holds the token is refused, and learns nothing.
        let mut raw = pipe::connect(&ep, Duration::from_secs(2)).unwrap();
        raw.write_json(&json!({ "pdm_agent": 1, "nonce": "0".repeat(32) })).unwrap();
        let first = raw.read_line_by(Instant::now() + Duration::from_secs(3), 4096).unwrap();
        assert!(!first.contains(&ep.read_token().unwrap()));
        raw.write_json(&json!({ "proof": "0".repeat(64), "mode": "mcp" })).unwrap();
        let refused: Value = serde_json::from_str(&raw.read_line_by(Instant::now() + Duration::from_secs(3), 4096).unwrap()).unwrap();
        assert_eq!(refused["ok"], false, "{refused}");

        let s = control(&ep, "status").unwrap();
        assert_eq!(s["requests"], 2);
        drop(link);
        stop_and_wait(&ep, h);
        assert!(!ep.token_file().exists(), "the token file goes with the agent");
        let log = std::fs::read_to_string(ep.log_file()).unwrap();
        assert!(log.contains("started") && log.contains("state: ready") && log.contains("refused a connection") && log.contains("stopped"), "{log}");
        let e = open_link(&ep).err().unwrap();
        assert!(e.contains("isn't running"), "{e}");
    }

    /// Something holding the agent's pipe name without the token is refused before anything but
    /// a random nonce goes to it.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn an_impostor_on_the_pipe_name_learns_nothing() {
        let data = tempfile::tempdir().unwrap();
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let token = "a".repeat(64);
        std::fs::write(ep.token_file(), &token).unwrap();
        let mut impostor = Listener::create(&ep).ok().unwrap();
        let heard = std::thread::spawn(move || {
            let mut s = impostor.accept().unwrap();
            let mut lines = vec![s.read_line_by(Instant::now() + Duration::from_secs(3), 4096).unwrap()];
            s.write_json(&json!({ "nonce": "1".repeat(32), "proof": "2".repeat(64) })).unwrap();
            if let Ok(more) = s.read_line_by(Instant::now() + Duration::from_secs(2), 4096) {
                lines.push(more);
            }
            lines
        });
        let e = open_link(&ep).err().unwrap();
        assert!(e.contains("couldn't prove it is the agent"), "{e}");
        let lines = heard.join().unwrap();
        assert_eq!(lines.len(), 1, "the bridge sent nothing after the failed proof: {lines:?}");
        assert!(!lines[0].contains(&token), "{lines:?}");
    }

    /// Not signed in, then signed in to a server that can't be reached: the agent notices the
    /// kept sign-in change on the next request, with no restart.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn a_changed_sign_in_is_noticed_without_a_restart() {
        let (data, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let url = "http://127.0.0.1:9";
        let store = Arc::new(MemoryTokenStore::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let source = Source::Http { url: url.into(), timeout: Duration::from_secs(2) };
        let h = start(&ep, options(root.path(), source, store.clone(), &asked));
        state_becomes(&ep, |s| s.contains("not signed in"));
        let mut link = open_link(&ep).unwrap();
        let out = ask(&mut link, call(1, "pdm_status", json!({})));
        assert_eq!(out["result"]["isError"], true);
        assert!(out["result"]["content"][0]["text"].as_str().unwrap().contains("pdm-agent sign-in"), "{out}");
        let listed = ask(&mut link, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
        assert!(listed["result"]["tools"].as_array().unwrap().len() > 10, "tools are listed even when not ready");

        store.put(url, &StoredToken { token: "pdm_test".into(), user: "me@scratch.test".into(), expires_at: None }).unwrap();
        let out = ask(&mut link, call(3, "pdm_status", json!({})));
        let text = out["result"]["content"][0]["text"].as_str().unwrap().to_string();
        assert!(!text.contains("not signed in") && text.contains(url), "{text}");
        let s = state_becomes(&ep, |s| !s.contains("not signed in"));
        assert!(s["state"].as_str().unwrap().contains(url), "{s}");
        assert!(asked.lock().unwrap().is_empty());
        drop(link);
        stop_and_wait(&ep, h);
    }

    /// Allows, but only once the test opens the gate; says when it was asked.
    #[derive(Clone)]
    struct Gate {
        asked: Arc<AtomicBool>,
        open: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl Approver for Gate {
        fn approve(&self, _question: &str) -> bool {
            self.asked.store(true, Ordering::SeqCst);
            let (lock, cv) = &*self.open;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            true
        }
    }

    fn dev_bed() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir, Endpoint) {
        let (data, root, server_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let s = MemoryServer::open_dir(server_dir.path()).unwrap();
        s.add(&ProjectPath::new("Asm/Hinge.sc").unwrap(), b"hinge", &Holder { user: "designer".into(), host: "PC1".into() }, &[]).unwrap();
        let ep = Endpoint::in_dir(data.path()).unwrap();
        (data, root, server_dir, ep)
    }

    /// While an Allow prompt is open (the worker waits on it), `agent-status` shows it busy and
    /// `stop` is answered; the request finishes when the prompt is answered, then the agent stops.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn status_and_stop_answer_while_a_prompt_is_open() {
        let (_data, root, server_dir, ep) = dev_bed();
        let gate = Gate { asked: Arc::new(AtomicBool::new(false)), open: Arc::new((Mutex::new(false), std::sync::Condvar::new())) };
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new())));
        let g = gate.clone();
        opts.approver = Box::new(move || -> Box<dyn Approver> { Box::new(g.clone()) });
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");

        let client_ep = ep.clone();
        let checkout = std::thread::spawn(move || {
            let mut link = open_link(&client_ep).unwrap();
            ask(&mut link, call(1, "pdm_check_out", json!({ "path": "Asm/Hinge.sc" })))
        });
        let until = Instant::now() + Duration::from_secs(10);
        while !gate.asked.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "the prompt wasn't raised");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(control(&ep, "status").unwrap()["busy"], true);
        assert_eq!(control(&ep, "stop").unwrap()["stopping"], true);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!h.is_finished(), "the agent waits for the request in progress");

        let (lock, cv) = &*gate.open;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let out = checkout.join().unwrap();
        assert_eq!(out["result"]["isError"], false, "{out}");
        let until = Instant::now() + Duration::from_secs(10);
        while !h.is_finished() {
            assert!(Instant::now() < until, "the agent didn't stop after the request");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(h.join().unwrap());
        let lease = MemoryServer::open_dir(server_dir.path()).unwrap().find(&ProjectPath::new("Asm/Hinge.sc").unwrap()).unwrap().unwrap().lease;
        assert!(lease.is_some(), "the check-out that was allowed went through");
    }

    /// At most 16 MCP clients at once; the 17th is told why; control requests still get in.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn mcp_sessions_are_capped_but_control_gets_in() {
        let (_data, root, server_dir, ep) = dev_bed();
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new()))));
        let mut links: Vec<_> = (0..MAX_MCP).map(|_| open_link(&ep).unwrap()).collect();
        let e = open_link(&ep).err().unwrap();
        assert!(e.contains("too many MCP clients"), "{e}");
        assert_eq!(control(&ep, "status").unwrap()["state"], "ready");
        links.pop();
        // The freed session is counted down when its connection ends.
        let until = Instant::now() + Duration::from_secs(5);
        let again = loop {
            match open_link(&ep) {
                Ok(l) => break l,
                Err(e) => assert!(Instant::now() < until, "{e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        drop((links, again));
        stop_and_wait(&ep, h);
        let log = std::fs::read_to_string(ep.log_file()).unwrap();
        assert!(!log.contains("closed the pipe"), "probes and wake-ups aren't logged as refusals: {log}");
    }

    fn status_until(ep: &Endpoint, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let s = control(ep, "status").unwrap();
            if want(&s) {
                return s;
            }
            assert!(Instant::now() < until, "timed out waiting for {what}: {s}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn has(list: &Value, text: &str) -> bool {
        list.as_array().into_iter().flatten().any(|v| v.to_string().contains(text))
    }

    /// The watched root, through the real agent: a checked-out file edited, a file changed without
    /// a check-out (warned once), a new file, a CAM job folder; the agent's own get isn't an edit.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn the_agent_follows_saves_in_its_root() {
        let (_data, root, server_dir, ep) = dev_bed();
        {
            let s = MemoryServer::open_dir(server_dir.path()).unwrap();
            s.add(&ProjectPath::new("Asm/Plate.sc").unwrap(), b"plate", &Holder { user: "designer".into(), host: "PC1".into() }, &[]).unwrap();
        }
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new())));
        opts.config = AgentConfig::default_config();
        opts.config.cam_jobs_dir = Some("CAM".into());
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");
        let mut link = open_link(&ep).unwrap();
        let out = ask(&mut link, call(1, "pdm_check_out", json!({ "path": "Asm/Hinge.sc" })));
        assert_eq!(out["result"]["isError"], false, "{out}");
        let out = ask(&mut link, call(2, "pdm_get_latest", json!({ "path": "Asm/Plate.sc" })));
        assert_eq!(out["result"]["isError"], false, "{out}");
        status_until(&ep, "the check-out to show", |s| s["local"]["checked_out"][0]["state"] == "unchanged");
        // Long enough for the watcher to have reported the agent's own writes.
        std::thread::sleep(Duration::from_millis(1500));
        let s = control(&ep, "status").unwrap();
        assert_eq!(s["local"]["checked_out"][0]["path"], "Asm/Hinge.sc");
        assert!(s["local"]["changed_not_checked_out"].as_array().unwrap().is_empty(), "the agent's own get is no edit: {s}");

        // Edited while checked out: waiting to be checked in, and no warning.
        std::fs::write(root.path().join("Asm").join("Hinge.sc"), b"hinge, edited").unwrap();
        status_until(&ep, "the edit to show", |s| s["local"]["checked_out"][0]["state"] == "changed");

        // Written over without a check-out (the read-only attribute cleared first).
        let plate = root.path().join("Asm").join("Plate.sc");
        let mut perm = std::fs::metadata(&plate).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&plate, perm).unwrap();
        std::fs::write(&plate, b"plate, edited without a check-out").unwrap();
        let s = status_until(&ep, "the change without a check-out", |s| has(&s["local"]["changed_not_checked_out"], "Asm/Plate.sc (changed)"));
        assert!(has(&s["notices"], "Changed without a check-out"), "{s}");
        assert!(has(&s["warnings"], "Asm/Plate.sc was changed here"), "{s}");

        // A new design, and a posted program in a CAM job folder.
        std::fs::write(root.path().join("Asm").join("New.sc"), b"new").unwrap();
        std::fs::create_dir_all(root.path().join("CAM").join("Asm").join("Plate")).unwrap();
        std::fs::write(root.path().join("CAM").join("Asm").join("Plate").join("Plate.sbp"), b"program").unwrap();
        let s = status_until(&ep, "the new file and the CAM program", |s| {
            has(&s["local"]["not_in_pdm"], "Asm/New.sc") && has(&s["local"]["cam"], "CAM/Asm/Plate/Plate.sbp saved")
        });
        let warned = s["notices"].as_array().unwrap().iter().filter(|n| n["title"] == "Changed without a check-out").count();
        assert_eq!(warned, 1, "warned once: {s}");
        let text = crate::view::status_text(&s);
        assert!(text.contains("changed, not checked in yet") && text.contains("Saved here, not in the PDM (1)"), "{text}");
        drop(link);
        stop_and_wait(&ep, h);
    }

    /// A server that answers `/me` as `mode` says: `ok`, `down` (503) or `revoked` (401).
    fn fake_me(mode: Arc<Mutex<&'static str>>) -> String {
        use std::io::{Read, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let (status, body) = match *mode.lock().unwrap() {
                    "ok" => ("200 OK", r#"{"user":{"id":"u1","email":"me@scratch.test"}}"#),
                    "revoked" => ("401 Unauthorized", r#"{"error":{"message":"invalid token"}}"#),
                    _ => ("503 Service Unavailable", r#"{"error":{"message":"down for a moment"}}"#),
                };
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        url
    }

    /// The periodic check: an outage shows in the state (the root stays open) and is noticed;
    /// back again is noticed; a revoked sign-in reopens and shows "refused".
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn the_periodic_check_follows_the_server() {
        let (data, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let mode = Arc::new(Mutex::new("ok"));
        let url = fake_me(Arc::clone(&mode));
        let store = Arc::new(MemoryTokenStore::default());
        store.put(&url, &StoredToken { token: "pdm_test".into(), user: "me@scratch.test".into(), expires_at: None }).unwrap();
        let source = Source::Http { url: url.clone(), timeout: Duration::from_secs(2) };
        let h = start(&ep, options(root.path(), source, store, &Arc::new(Mutex::new(Vec::new()))));
        let s = state_becomes(&ep, |s| s == "ready");
        assert_eq!(s["user"], "me@scratch.test");
        assert!(s["last_check"].as_str().unwrap().starts_with("20"), "{s}");

        *mode.lock().unwrap() = "down";
        let s = state_becomes(&ep, |s| s.contains("can't be reached"));
        assert!(s["state"].as_str().unwrap().contains("503"), "{s}");
        assert_eq!(s["user"], "me@scratch.test", "still open while the server is away: {s}");
        assert!(has(&s["notices"], "can't work now"), "{s}");

        *mode.lock().unwrap() = "ok";
        let s = state_becomes(&ep, |s| s == "ready");
        assert!(has(&s["notices"], "Ready again"), "{s}");

        *mode.lock().unwrap() = "revoked";
        let s = state_becomes(&ep, |s| s.contains("refused the sign-in"));
        assert!(s["state"].as_str().unwrap().contains("pdm-agent sign-in"), "{s}");
        assert_eq!(s["user"], Value::Null, "{s}");

        *mode.lock().unwrap() = "ok";
        state_becomes(&ep, |s| s == "ready");
        stop_and_wait(&ep, h);
        let log = std::fs::read_to_string(ep.log_file()).unwrap();
        assert!(log.contains("the server refused the sign-in; opening again"), "{log}");
    }

    fn notices_titled(ep: &Endpoint, title: &str) -> Vec<Value> {
        let s = control(ep, "status").unwrap();
        s["notices"].as_array().into_iter().flatten().filter(|n| n["title"] == title).cloned().collect()
    }

    fn wait_for_notice(ep: &Endpoint, title: &str) -> Vec<Value> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let found = notices_titled(ep, title);
            if !found.is_empty() {
                return found;
            }
            assert!(Instant::now() < until, "no notice {title:?}: {}", control(ep, "status").unwrap());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// With `auto_checkin`, a save whose sidecar names its content is checked in on its own, and a new
    /// export with its sidecar is added and checked out.
    #[test]
    fn an_export_with_a_matching_sidecar_is_checked_in_on_its_own() {
        use pdm_agent_core::hash::sha256_bytes;
        let (_data, root, server_dir, ep) = dev_bed();
        {
            let s = MemoryServer::open_dir(server_dir.path()).unwrap();
            s.add(&ProjectPath::new("Asm/Desk.step").unwrap(), b"step v1", &Holder { user: "designer".into(), host: "PC1".into() }, &[]).unwrap();
        }
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new())));
        opts.config = AgentConfig::from_toml(
            "[[connector]]\nid = \"cad-export\"\nkind = \"export\"\nextensions = [\"step\"]\nauto_checkin = true\n[connector.sidecar]\nsuffix = \".sidecar.json\"\nsha256_field = \"sha256\"\ndesign_field = \"design\"\n",
        )
        .unwrap();
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");
        let mut link = open_link(&ep).unwrap();
        let out = ask(&mut link, call(1, "pdm_check_out", json!({ "path": "Asm/Desk.step" })));
        assert_eq!(out["result"]["isError"], false, "{out}");

        // The sidecar first, then the file: the save is complete once the file is written.
        let asm = root.path().join("Asm");
        std::fs::write(asm.join("Desk.step.sidecar.json"), json!({ "sha256": sha256_bytes(b"step v2"), "design": "D1" }).to_string()).unwrap();
        std::fs::write(asm.join("Desk.step"), b"step v2").unwrap();
        let found = wait_for_notice(&ep, "Checked in");
        assert!(found[0]["text"].as_str().unwrap().contains("Asm/Desk.step is version 2"), "{}", found[0]);

        std::fs::write(asm.join("New.step.sidecar.json"), json!({ "sha256": sha256_bytes(b"new"), "design": "D2" }).to_string()).unwrap();
        std::fs::write(asm.join("New.step"), b"new").unwrap();
        let found = wait_for_notice(&ep, "Added to the PDM");
        assert!(found[0]["text"].as_str().unwrap().contains("Asm/New.step is version 1"), "{}", found[0]);
        assert_eq!(notices_titled(&ep, "Checked in").len(), 1, "one save is one check-in");

        drop(link);
        stop_and_wait(&ep, h);
    }

    /// A save with no sidecar does not queue its export, and a sidecar written later does. Without `auto_checkin`,
    /// nothing queues.
    #[test]
    fn a_late_sidecar_queues_its_export_and_a_save_with_none_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let export = dir.path().join("Desk.step");
        std::fs::write(&export, b"v1").unwrap();
        let toml = "[[connector]]\nid = \"cad-export\"\nkind = \"export\"\nextensions = [\"step\"]\nauto_checkin = true\n[connector.sidecar]\nsuffix = \".sidecar.json\"\nsha256_field = \"sha256\"\ndesign_field = \"design\"\n";

        let mut registry = crate::registry(&AgentConfig::from_toml(toml).unwrap());
        let mut exports = PendingExports::default();
        let saved = [FolderEvent::Saved { path: export.clone(), sha256: "x".into(), len: 2 }];
        queue_exports(&mut exports, &mut registry, &saved);
        assert!(exports.is_empty(), "a save with no sidecar must not wait");
        queue_exports(&mut exports, &mut registry, &[FolderEvent::SidecarChanged { export: export.clone() }]);
        assert!(exports.is_empty(), "a sidecar event with no sidecar file there must not queue");

        std::fs::write(dir.path().join("Desk.step.sidecar.json"), "{}").unwrap();
        queue_exports(&mut exports, &mut registry, &[FolderEvent::SidecarChanged { export: export.clone() }]);
        assert!(!exports.is_empty(), "a sidecar written later must queue its export");

        let off = toml.replace("auto_checkin = true", "auto_checkin = false");
        let mut registry = crate::registry(&AgentConfig::from_toml(&off).unwrap());
        let mut exports = PendingExports::default();
        queue_exports(&mut exports, &mut registry, &[FolderEvent::SidecarChanged { export: export.clone() }]);
        assert!(exports.is_empty(), "without auto_checkin nothing queues");
    }

    /// With `auto_checkin`, a sidecar written after its export still checks the export in. The save comes
    /// first with no sidecar, so it does not wait. The sidecar written later queues the export.
    #[test]
    fn an_export_whose_sidecar_comes_later_is_checked_in_on_its_own() {
        use pdm_agent_core::hash::sha256_bytes;
        let (_data, root, server_dir, ep) = dev_bed();
        {
            let s = MemoryServer::open_dir(server_dir.path()).unwrap();
            s.add(&ProjectPath::new("Asm/Desk.step").unwrap(), b"step v1", &Holder { user: "designer".into(), host: "PC1".into() }, &[]).unwrap();
        }
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new())));
        opts.config = AgentConfig::from_toml(
            "[[connector]]\nid = \"cad-export\"\nkind = \"export\"\nextensions = [\"step\"]\nauto_checkin = true\n[connector.sidecar]\nsuffix = \".sidecar.json\"\nsha256_field = \"sha256\"\ndesign_field = \"design\"\n",
        )
        .unwrap();
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");
        let mut link = open_link(&ep).unwrap();
        let out = ask(&mut link, call(1, "pdm_check_out", json!({ "path": "Asm/Desk.step" })));
        assert_eq!(out["result"]["isError"], false, "{out}");

        // The file first, then the sidecar a while later: the sidecar completes the save.
        let asm = root.path().join("Asm");
        std::fs::write(asm.join("Desk.step"), b"step v2").unwrap();
        std::thread::sleep(Duration::from_secs(4));
        std::fs::write(asm.join("Desk.step.sidecar.json"), json!({ "sha256": sha256_bytes(b"step v2"), "design": "D1" }).to_string()).unwrap();
        let found = wait_for_notice(&ep, "Checked in");
        assert!(found[0]["text"].as_str().unwrap().contains("Asm/Desk.step is version 2"), "{}", found[0]);

        drop(link);
        stop_and_wait(&ep, h);
    }

    /// A floor edit of a pulled copy is logged by the always-running agent on its tick, once, and
    /// its record reaches the (development) server; the program there is unchanged.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn the_agent_logs_a_floor_edit_on_its_tick() {
        use pdm_agent_core::server::{CamEvent, CamRecord};
        let (data, root, server_dir, floor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = floor.path().join("Cube.sbp");
        let id = CamRecord::new_id();
        {
            let server = MemoryServer::open_dir(server_dir.path()).unwrap();
            let bytes = b"G0 X0\nMS,2.0\n";
            let record = CamRecord {
                id: id.clone(),
                event: CamEvent::Posted { program: "CAM/A/Cube/Cube.sbp".into(), sha256: pdm_agent_core::hash::sha256_bytes(bytes), size: bytes.len() as u64, router_sheet: None },
                job: ProjectPath::new("CAM/A/Cube/Cube.camproj").unwrap(),
                piece: None,
                posts: Vec::new(),
                machines: Vec::new(),
                connector: "camcraft".into(),
                connector_version: String::new(),
                shop_checked: true,
                warnings: Vec::new(),
                workstation: "PE-PC".into(),
                at: 1_795_600_000,
            };
            server.record_cam(&record, Some(bytes)).unwrap();
            server.set_released(&id, true).unwrap();
            let ws = Workspace::open(root.path(), &server, Holder { user: "floor".into(), host: "ROUTER-PC".into() }).unwrap();
            pdm_agent_core::cam::pull_program(&ws, &id, &file, false).unwrap();
        }
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new()))));
        state_becomes(&ep, |s| s == "ready");
        pdm_agent_core::fsutil::set_read_only(&file, false).unwrap();
        std::fs::write(&file, b"G0 X0\nMS,1.5\n").unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let log = loop {
            let log = std::fs::read_to_string(ep.log_file()).unwrap_or_default();
            if log.contains("floor edit:") {
                break log;
            }
            assert!(Instant::now() < until, "not logged: {log}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(log.contains("+1 -1 lines") && log.contains(&file.display().to_string()), "{log}");
        std::thread::sleep(Duration::from_millis(800));
        stop_and_wait(&ep, h);
        let log = std::fs::read_to_string(ep.log_file()).unwrap();
        assert_eq!(log.matches("floor edit:").count(), 1, "logged once: {log}");
        let server = MemoryServer::open_dir(server_dir.path()).unwrap();
        assert!(server.cam_records().iter().any(|r| matches!(&r.event, CamEvent::FloorEdit { program_record, .. } if *program_record == id)), "recorded for the PE");
        assert_eq!(server.cam_program_bytes(&id).unwrap(), b"G0 X0\nMS,2.0\n");
    }

    /// A program pulled to this PC and withdrawn since: warned about when the agent opens, once
    /// (decided 2026-11-25: warn at once).
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn a_withdrawn_program_still_on_this_pc_is_warned_about_once() {
        use pdm_agent_core::server::{CamEvent, CamRecord};
        let (data, root, server_dir, floor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = floor.path().join("Cube.sbp");
        {
            let server = MemoryServer::open_dir(server_dir.path()).unwrap();
            let bytes = b"G0 X0";
            let id = CamRecord::new_id();
            let record = CamRecord {
                id: id.clone(),
                event: CamEvent::Posted { program: "CAM/A/Cube/Cube.sbp".into(), sha256: pdm_agent_core::hash::sha256_bytes(bytes), size: 5, router_sheet: None },
                job: ProjectPath::new("CAM/A/Cube/Cube.camproj").unwrap(),
                piece: None,
                posts: Vec::new(),
                machines: Vec::new(),
                connector: "camcraft".into(),
                connector_version: String::new(),
                shop_checked: true,
                warnings: Vec::new(),
                workstation: "PE-PC".into(),
                at: 1_795_600_000,
            };
            server.record_cam(&record, Some(bytes)).unwrap();
            server.set_released(&id, true).unwrap();
            let ws = Workspace::open(root.path(), &server, Holder { user: "floor".into(), host: "ROUTER-PC".into() }).unwrap();
            pdm_agent_core::cam::pull_program(&ws, &id, &file, false).unwrap();
            drop(ws);
            server.set_released(&id, false).unwrap();
        }
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new()))));
        state_becomes(&ep, |s| s == "ready");
        let found = wait_for_notice(&ep, "Program withdrawn");
        let text = found[0]["text"].as_str().unwrap();
        assert!(text.contains("Cube.sbp") && text.contains("withdrawn") && text.contains(&file.display().to_string()), "{text}");
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(notices_titled(&ep, "Program withdrawn").len(), 1, "warned about once, not on every tick");
        stop_and_wait(&ep, h);
        assert!(file.exists(), "the copy is left where it is");
        assert!(std::fs::read_to_string(ep.log_file()).unwrap().contains("still on this PC"));
    }

    /// Against the PDM server when `PDM_LIVE_SERVER`, `PDM_LIVE_TOKEN_PE` (an editor),
    /// `PDM_LIVE_TOKEN_FLOOR` (a viewer) and `PDM_LIVE_ITEM` (an item on the server with a checked-in
    /// version) are set; otherwise "skipped". The PE records and releases a
    /// program, the floor pulls it, the always-running floor agent runs, the PE withdraws it: the
    /// agent warns within its tick. The kept sign-in is a memory store, never Credential Manager.
    #[test]
    fn live_a_program_withdrawn_while_the_floor_agent_runs_is_warned_about_at_once() {
        use pdm_agent_core::server::Server;
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        let (Some(url), Some(pe), Some(floor_token), Some(item)) = (var("PDM_LIVE_SERVER"), var("PDM_LIVE_TOKEN_PE"), var("PDM_LIVE_TOKEN_FLOOR"), var("PDM_LIVE_ITEM")) else {
            eprintln!("skipped live withdrawal: set PDM_LIVE_SERVER, PDM_LIVE_TOKEN_PE, PDM_LIVE_TOKEN_FLOOR and PDM_LIVE_ITEM");
            return;
        };
        let base = url.trim_end_matches('/').to_string();
        let call = |method: &str, path: &str, body: Value| {
            ureq::request(method, &format!("{base}{path}"))
                .set("Authorization", &format!("Bearer {pe}"))
                .set("Content-Type", "application/json")
                .send_string(&body.to_string())
                .unwrap_or_else(|e| panic!("{method} {path}: {e}"))
        };
        let bytes = format!("G0 X0 ; live withdrawal {}", pdm_agent_core::server::CamRecord::new_id());
        let sha = pdm_agent_core::hash::sha256_bytes(bytes.as_bytes());
        let id = pdm_agent_core::server::CamRecord::new_id();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let pe_server = pdm_agent_http::HttpServer::connect(&url, &pe, Duration::from_secs(30)).unwrap();
        let piece = pe_server.item(&item).unwrap();
        let record = pdm_agent_core::server::CamRecord {
            id: id.clone(),
            event: pdm_agent_core::server::CamEvent::Posted { program: "CAM/Live/Withdraw/Job.sbp".into(), sha256: sha.clone(), size: bytes.len() as u64, router_sheet: None },
            job: pdm_agent_core::paths::ProjectPath::new("CAM/Live/Withdraw/Job.camproj").unwrap(),
            piece: Some(pdm_agent_core::server::CamPieceRef { item: piece.id.clone(), version: piece.current.id.clone(), sha256: piece.current.sha256.clone() }),
            posts: Vec::new(),
            machines: Vec::new(),
            connector: "camcraft".into(),
            connector_version: String::new(),
            shop_checked: true,
            warnings: Vec::new(),
            workstation: "PE-PC".into(),
            at: now,
        };
        pe_server.record_cam(&record, Some(bytes.as_bytes())).unwrap();
        call("POST", &format!("/nc-programs/{id}/release"), json!({ "note": "live test", "acknowledge": true }));

        let (data, root, floor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = floor.path().join("Job.sbp");
        {
            let server = pdm_agent_http::HttpServer::connect(&url, &floor_token, Duration::from_secs(30)).unwrap();
            assert_eq!(server.role().as_deref(), Some("viewer"), "the floor token is a viewer's");
            let holder = server.holder("ROUTER-PC");
            let ws = Workspace::open(root.path(), &server, holder).unwrap();
            pdm_agent_core::cam::pull_program(&ws, &id, &file, false).unwrap();
        }
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let store = Arc::new(MemoryTokenStore::default());
        store.put(&url, &StoredToken { token: floor_token.clone(), user: String::new(), expires_at: None }).unwrap();
        let h = start(&ep, options(root.path(), Source::Http { url: url.clone(), timeout: Duration::from_secs(30) }, store, &Arc::new(Mutex::new(Vec::new()))));
        state_becomes(&ep, |s| s == "ready");
        std::thread::sleep(Duration::from_millis(600));
        assert!(notices_titled(&ep, "Program withdrawn").is_empty(), "released: no warning");

        let withdrawn_at = Instant::now();
        call("POST", &format!("/nc-programs/{id}/withdraw"), json!({ "note": "live test" }));
        let found = wait_for_notice(&ep, "Program withdrawn");
        let took = withdrawn_at.elapsed();
        assert!(found[0]["text"].as_str().unwrap().contains("Job.sbp"), "{found:?}");
        eprintln!("warned {} ms after the withdrawal (tick {} ms)", took.as_millis(), 200);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(notices_titled(&ep, "Program withdrawn").len(), 1, "once");
        stop_and_wait(&ep, h);
    }

    /// Against the PDM server when `PDM_LIVE_SERVER`, `PDM_LIVE_TOKEN_PE` (an editor),
    /// `PDM_LIVE_TOKEN_FLOOR` (a viewer) and `PDM_LIVE_ITEM` (an item on the server with a checked-in
    /// version) are set; otherwise "skipped". The PE records and releases a
    /// program, the floor pulls it, the always-running floor agent runs, the floor edits the copy:
    /// the agent logs it and the PE reads it on the server, with the lines; the program there is
    /// unchanged. With `PDM_LIVE_COMPOSE` (the scratch stack's compose file) too, the server is
    /// stopped, the copy edited again (logged at once), and the record arrives once it is back.
    #[test]
    fn live_a_floor_edit_is_logged_and_reaches_the_pe() {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        use pdm_agent_core::server::Server;
        let (Some(url), Some(pe), Some(floor_token), Some(item)) = (var("PDM_LIVE_SERVER"), var("PDM_LIVE_TOKEN_PE"), var("PDM_LIVE_TOKEN_FLOOR"), var("PDM_LIVE_ITEM")) else {
            eprintln!("skipped live floor edit: set PDM_LIVE_SERVER, PDM_LIVE_TOKEN_PE, PDM_LIVE_TOKEN_FLOOR and PDM_LIVE_ITEM");
            return;
        };
        let base = url.trim_end_matches('/').to_string();
        let post = |path: &str, body: Value| {
            ureq::post(&format!("{base}{path}"))
                .set("Authorization", &format!("Bearer {pe}"))
                .set("Content-Type", "application/json")
                .send_string(&body.to_string())
                .unwrap_or_else(|e| panic!("POST {path}: {e}"))
        };
        let edits_of = |id: &str| -> Vec<Value> {
            match ureq::get(&format!("{base}/nc-programs/{id}/floor-edits")).set("Authorization", &format!("Bearer {pe}")).call() {
                Ok(r) => serde_json::from_str::<Value>(&r.into_string().unwrap()).unwrap()["floor_edits"].as_array().cloned().unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        };
        let program = "G0 X0 Y0\nMS,2.0,0.5\nJ2,10,10\n";
        let sha = pdm_agent_core::hash::sha256_bytes(program.as_bytes());
        let id = pdm_agent_core::server::CamRecord::new_id();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let pe_server = pdm_agent_http::HttpServer::connect(&url, &pe, Duration::from_secs(30)).unwrap();
        let piece = pe_server.item(&item).unwrap();
        let record = pdm_agent_core::server::CamRecord {
            id: id.clone(),
            event: pdm_agent_core::server::CamEvent::Posted { program: "CAM/Live/Edit/Job.sbp".into(), sha256: sha.clone(), size: program.len() as u64, router_sheet: None },
            job: pdm_agent_core::paths::ProjectPath::new("CAM/Live/Edit/Job.camproj").unwrap(),
            piece: Some(pdm_agent_core::server::CamPieceRef { item: piece.id.clone(), version: piece.current.id.clone(), sha256: piece.current.sha256.clone() }),
            posts: Vec::new(),
            machines: Vec::new(),
            connector: "camcraft".into(),
            connector_version: String::new(),
            shop_checked: true,
            warnings: Vec::new(),
            workstation: "PE-PC".into(),
            at: now,
        };
        pe_server.record_cam(&record, Some(program.as_bytes())).unwrap();
        post(&format!("/nc-programs/{id}/release"), json!({ "note": "live test", "acknowledge": true }));

        let (data, root, floor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = floor.path().join("Job.sbp");
        {
            let server = pdm_agent_http::HttpServer::connect(&url, &floor_token, Duration::from_secs(30)).unwrap();
            let ws = Workspace::open(root.path(), &server, server.holder("ROUTER-PC")).unwrap();
            pdm_agent_core::cam::pull_program(&ws, &id, &file, false).unwrap();
        }
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let store = Arc::new(MemoryTokenStore::default());
        store.put(&url, &StoredToken { token: floor_token.clone(), user: String::new(), expires_at: None }).unwrap();
        let h = start(&ep, options(root.path(), Source::Http { url: url.clone(), timeout: Duration::from_secs(30) }, store, &Arc::new(Mutex::new(Vec::new()))));
        state_becomes(&ep, |s| s == "ready");

        let edit = |text: &str| {
            pdm_agent_core::fsutil::set_read_only(&file, false).unwrap();
            std::fs::write(&file, text).unwrap();
        };
        let logged = |n: usize| {
            let until = Instant::now() + Duration::from_secs(15);
            loop {
                let log = std::fs::read_to_string(ep.log_file()).unwrap_or_default();
                if log.matches("floor edit:").count() >= n {
                    return log;
                }
                assert!(Instant::now() < until, "floor edit {n} not logged: {log}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let on_server = |n: usize, within: Duration| {
            let until = Instant::now() + within;
            loop {
                let found = edits_of(&id);
                if found.len() >= n {
                    return found;
                }
                assert!(Instant::now() < until, "floor edit {n} didn't reach the server");
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        edit("G0 X0 Y0\nMS,1.5,0.5\nJ2,10,10\n");
        let log = logged(1);
        assert!(log.contains("+1 -1 lines") && log.contains("the program isn't sent"), "{log}");
        let found = on_server(1, Duration::from_secs(15));
        let lines: Vec<String> = found[0]["lines"].as_array().unwrap().iter().map(|l| format!("{}{} {}", l["op"].as_str().unwrap(), l["at"], l["text"].as_str().unwrap())).collect();
        assert_eq!(lines, ["-2 MS,2.0,0.5", "+2 MS,1.5,0.5"], "{found:?}");
        // The always-running agent names this PC (its own holder), not the label used for the pull.
        if let Some(w) = found[0]["workstation"].as_str() {
            assert_eq!(w, pdm_agent_core::server::Holder::this_computer().host.as_str());
        }
        let program_now = ureq::get(&format!("{base}/nc-programs/{id}/file")).set("Authorization", &format!("Bearer {pe}")).call().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut program_now.into_reader(), &mut bytes).unwrap();
        assert_eq!(bytes, program.as_bytes(), "the program on the server is unchanged");

        if let Some(compose) = var("PDM_LIVE_COMPOSE") {
            let docker = |what: &str| {
                let ok = std::process::Command::new("docker").args(["compose", "-f", &compose, what, "pdm"]).status().unwrap().success();
                assert!(ok, "docker compose {what}");
            };
            docker("stop");
            edit("G0 X0 Y0\nMS,1.0,0.5\nJ2,10,10\n");
            logged(2);
            docker("start");
            let found = on_server(2, Duration::from_secs(90));
            assert!(found[0]["lines"].to_string().contains("MS,1.0,0.5"), "{found:?}");
            eprintln!("the edit made while the server was down arrived after it came back");
        }
        stop_and_wait(&ep, h);
    }

    /// Against the PDM server when `PDM_LIVE_SERVER`, `PDM_LIVE_TOKEN_A` and `PDM_LIVE_TOKEN_A2`
    /// (two tokens of the same user) are set; otherwise "skipped". The kept sign-in is a memory
    /// store, never the Windows Credential Manager.
    #[test]
    fn live_the_agent_follows_the_kept_sign_in() {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
        let (Some(url), Some(first), Some(second)) = (var("PDM_LIVE_SERVER"), var("PDM_LIVE_TOKEN_A"), var("PDM_LIVE_TOKEN_A2")) else {
            eprintln!("skipped live agent: set PDM_LIVE_SERVER, PDM_LIVE_TOKEN_A and PDM_LIVE_TOKEN_A2");
            return;
        };
        let (data, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let store = Arc::new(MemoryTokenStore::default());
        let keep = |t: &str| StoredToken { token: t.into(), user: String::new(), expires_at: None };
        store.put(&url, &keep(&first)).unwrap();
        let source = Source::Http { url: url.clone(), timeout: Duration::from_secs(30) };
        let h = start(&ep, options(root.path(), source, store.clone(), &Arc::new(Mutex::new(Vec::new()))));
        let s = state_becomes(&ep, |s| s == "ready");
        let who = s["user"].as_str().unwrap().to_string();
        assert!(who.contains('@'), "{s}");
        let mut link = open_link(&ep).unwrap();
        let ok = |out: &Value| out["result"]["isError"] == false;
        let out = ask(&mut link, call(1, "pdm_search", json!({ "query": "" })));
        assert!(ok(&out), "{out}");

        // Signed in again elsewhere (the second token kept, the first revoked): no restart.
        store.put(&url, &keep(&second)).unwrap();
        pdm_agent_http::sign_out(&url, &first, Duration::from_secs(30)).unwrap();
        // The real server's answer to a revoked token is the distinct "refused" error.
        let refused = pdm_agent_http::HttpServer::connect(&url, &first, Duration::from_secs(30)).err();
        assert_eq!(refused, Some(pdm_agent_core::server::ServerError::SignInRefused), "{refused:?}");
        let out = ask(&mut link, call(2, "pdm_search", json!({ "query": "" })));
        assert!(ok(&out), "{out}");
        assert_eq!(control(&ep, "status").unwrap()["user"], who.as_str());

        // Signed out: every call says so, and the state shows it.
        store.delete(&url).unwrap();
        let out = ask(&mut link, call(3, "pdm_search", json!({ "query": "" })));
        assert!(!ok(&out) && out["result"]["content"][0]["text"].as_str().unwrap().contains("not signed in"), "{out}");
        state_becomes(&ep, |s| s.contains("not signed in"));
        drop(link);
        stop_and_wait(&ep, h);
        let log = std::fs::read_to_string(ep.log_file()).unwrap();
        assert!(log.contains("the kept sign-in changed"), "{log}");

        // The periodic check against the real server: fine, then refused once the token is
        // revoked (the second token, revoked here at the end).
        let server = pdm_agent_http::HttpServer::connect(&url, &second, Duration::from_secs(30)).unwrap();
        server.check().unwrap();
        pdm_agent_http::sign_out(&url, &second, Duration::from_secs(30)).unwrap();
        assert_eq!(server.check(), Err(pdm_agent_core::server::ServerError::SignInRefused));
    }

    /// Answers in turn (Yes when none is left), and keeps each question.
    struct Answers {
        answers: Arc<Mutex<Vec<bool>>>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Approver for Answers {
        fn approve(&self, question: &str) -> bool {
            self.asked.lock().unwrap().push(question.to_string());
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() { true } else { answers.remove(0) }
        }
    }

    const WAIT: Duration = Duration::from_secs(30);

    /// A user's click needs no Allow prompt; the MCP client's call still asks.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn a_user_action_needs_no_allow_prompt_but_mcp_still_asks() {
        let (_data, root, server_dir, ep) = dev_bed();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked);
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");

        let got = action(&ep, "get", Some("Asm/Hinge.sc"), WAIT).unwrap();
        assert_eq!(got["ok"], true, "{got}");
        let out = action(&ep, "checkout", Some("Asm/Hinge.sc"), WAIT).unwrap();
        assert_eq!(out["ok"], true, "{out}");
        let local = root.path().join("Asm").join("Hinge.sc");
        assert!(!std::fs::metadata(&local).unwrap().permissions().readonly(), "checked out: writable");
        assert!(asked.lock().unwrap().is_empty(), "a user's click asks nothing: {:?}", asked.lock().unwrap());
        assert_eq!(notices_titled(&ep, "Checked out").len(), 1, "the result is a notice");

        let mut link = open_link(&ep).unwrap();
        let undone = ask(&mut link, call(1, "pdm_undo_check_out", json!({ "path": "Asm/Hinge.sc" })));
        assert_eq!(undone["result"]["isError"], false, "{undone}");
        assert_eq!(asked.lock().unwrap().len(), 1, "an MCP client's undo asks once");

        let again = action(&ep, "checkin", Some("Asm/Hinge.sc"), WAIT).unwrap();
        assert_eq!(again["ok"], false, "{again}");
        assert!(again["text"].as_str().unwrap().contains("isn't checked out"), "{again}");
        drop(link);
        stop_and_wait(&ep, h);
    }

    /// Write the plugin's settings file the way SolidCraft does: a temporary file, then a rename.
    fn write_panel(file: &Path, v: Value) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(&tmp, file).unwrap();
    }

    /// The SolidCraft panel watch runs each button press once, in id order, and keeps its last id
    /// across a restart. The plugin's file is only read.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn the_panel_watch_runs_each_request_once_in_order() {
        let (_data, root, server_dir, ep) = dev_bed();
        let settings = tempfile::tempdir().unwrap();
        let file = settings.path().join("plugin-user-data").join("foundrypdm-panel.json");
        let asked = Arc::new(Mutex::new(Vec::new()));
        let panel_opts = || {
            let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked);
            opts.panel = Some(PanelWatch { file: file.clone(), show: |_, _| false });
            opts
        };
        let state_file = ep.data_dir.join("solidcraft-panel.json");
        let a = root.path().join("a.txt").display().to_string();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let req = |id: u64, op: &str, path: Value| json!({"id": id, "op": op, "document_id": "d-1", "path": path, "read_only": false, "unsaved": false, "at": now});

        std::fs::write(root.path().join("a.txt"), b"plain text").unwrap();
        let h = start(&ep, panel_opts());
        state_becomes(&ep, |s| s == "ready");
        assert_eq!(action(&ep, "add", Some("a.txt"), WAIT).unwrap()["ok"], true);

        write_panel(&file, json!({"last_id": 3, "requests": [req(1, "checkout", json!(a)), req(2, "nonsense", json!(a)), req(3, "checkin", Value::Null)]}));
        let before = std::fs::read(&file).unwrap();
        let checked = wait_for_notice(&ep, "Checked out");
        let refused = wait_for_notice(&ep, "PDM request: not done");
        let unsaved = wait_for_notice(&ep, "Check in: not done");
        assert_eq!(notices_titled(&ep, "Checked out").len(), 1, "{}", control(&ep, "status").unwrap());
        let seq = |n: &[Value]| n[0]["seq"].as_u64().unwrap();
        assert!(seq(&checked) < seq(&refused) && seq(&refused) < seq(&unsaved), "notices in order");

        let state: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(state["last_id"], 3, "{state}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "the plugin's file is not changed");
        stop_and_wait(&ep, h);

        // A press made while no agent runs is handled at the next start. A new agent starts at
        // the last id, so no old request runs again.
        write_panel(
            &file,
            json!({"last_id": 5, "requests": [
                req(1, "checkout", json!(a)), req(2, "nonsense", json!(a)), req(3, "checkin", Value::Null), req(4, "undo-checkout", json!(a)),
                {"id": 5, "op": "get-latest", "document_id": "d-1", "path": a, "read_only": false, "unsaved": false, "at": now - 600}
            ]}),
        );
        let h = start(&ep, panel_opts());
        state_becomes(&ep, |s| s == "ready");
        let undone = wait_for_notice(&ep, "Check-out undone");
        assert_eq!(undone.len(), 1, "{undone:?}");
        // Request 5 is 600 s old, so it is refused.
        wait_for_notice(&ep, "Get latest: not done");
        std::thread::sleep(Duration::from_millis(1000));
        assert!(notices_titled(&ep, "Checked out").is_empty(), "a restart runs no old request");
        assert!(notices_titled(&ep, "PDM request: not done").is_empty(), "a restart runs no old request");
        let state: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(state["last_id"], 5, "{state}");
        stop_and_wait(&ep, h);
    }

    /// A changed copy is kept until the user says Yes to discarding it.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn undo_check_out_asks_before_it_discards() {
        let (_data, root, server_dir, ep) = dev_bed();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked);
        let answers = Arc::new(Mutex::new(vec![false, true]));
        let (a, q) = (Arc::clone(&answers), Arc::clone(&asked));
        opts.approver = Box::new(move || -> Box<dyn Approver> { Box::new(Answers { answers: Arc::clone(&a), asked: Arc::clone(&q) }) });
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");
        assert_eq!(action(&ep, "get", Some("Asm/Hinge.sc"), WAIT).unwrap()["ok"], true);
        assert_eq!(action(&ep, "checkout", Some("Asm/Hinge.sc"), WAIT).unwrap()["ok"], true);
        let local = root.path().join("Asm").join("Hinge.sc");
        std::fs::write(&local, b"hinge, changed here").unwrap();

        let first = action(&ep, "undo-checkout", Some("Asm/Hinge.sc"), WAIT).unwrap();
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["title"], "Undo check-out canceled", "{first}");
        assert_eq!(std::fs::read(&local).unwrap(), b"hinge, changed here", "the changed file is kept");

        let second = action(&ep, "undo-checkout", Some("Asm/Hinge.sc"), WAIT).unwrap();
        assert_eq!(second["ok"], true, "{second}");
        assert_eq!(second["title"], "Check-out undone", "{second}");
        assert!(second["text"].as_str().unwrap().contains("Your changed file is in"), "{second}");

        let questions = asked.lock().unwrap();
        assert_eq!(questions.len(), 2, "{questions:?}");
        assert!(questions.iter().all(|q| q.starts_with("Discard your changes to")), "{questions:?}");
        drop(questions);
        stop_and_wait(&ep, h);
    }

    /// Not signed in: an action is answered with the reason, and nothing is done.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn actions_wait_while_the_agent_cannot_work() {
        let (data, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ep = Endpoint::in_dir(data.path()).unwrap();
        let url = "http://127.0.0.1:9";
        let asked = Arc::new(Mutex::new(Vec::new()));
        let source = Source::Http { url: url.into(), timeout: Duration::from_secs(2) };
        let h = start(&ep, options(root.path(), source, Arc::new(MemoryTokenStore::default()), &asked));
        state_becomes(&ep, |s| s.contains("not signed in"));
        let out = action(&ep, "get", Some("A/B.sc"), WAIT).unwrap();
        assert_eq!(out["ok"], false, "{out}");
        assert!(out["text"].as_str().unwrap().contains("not signed in"), "{out}");
        stop_and_wait(&ep, h);
    }

    /// An import step is answered with the file's plan or its add, and raises no tray notice.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn an_import_check_answers_the_plan_and_raises_no_notice() {
        let (_data, root, server_dir, ep) = dev_bed();
        std::fs::create_dir_all(root.path().join("Asm")).unwrap();
        std::fs::write(root.path().join("Asm").join("Hinge.sc"), b"hinge").unwrap();
        std::fs::write(root.path().join("Asm").join("Bolt.sc"), b"bolt").unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked));
        state_becomes(&ep, |s| s == "ready");
        let notices_before = control(&ep, "status").unwrap()["notices"].as_array().unwrap().len();

        let same = import_step(&ep, "check", "Asm/Hinge.sc", false).unwrap();
        assert_eq!(same["ok"], true, "{same}");
        assert_eq!(same["plan"], "skip", "{same}");
        assert_eq!(same["reason"], "in the PDM as version 1", "{same}");
        let new = import_step(&ep, "check", "Asm/Bolt.sc", false).unwrap();
        assert_eq!(new["ok"], true, "{new}");
        assert_eq!(new["plan"], "add", "{new}");
        let added = import_step(&ep, "add", "Asm/Bolt.sc", false).unwrap();
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["result"], "added", "{added}");
        assert_eq!(added["version"], 1, "{added}");
        let unknown = import_step(&ep, "bogus", "Asm/Bolt.sc", false).unwrap();
        assert_eq!(unknown["stop"], true, "{unknown}");

        let notices_after = control(&ep, "status").unwrap()["notices"].as_array().unwrap().len();
        assert_eq!(notices_after, notices_before, "an import step raises no tray notice");
        stop_and_wait(&ep, h);
    }

    /// An unknown action and a file action with no file are refused.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn unknown_actions_and_missing_files_are_refused() {
        let (_data, root, server_dir, ep) = dev_bed();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let h = start(&ep, options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &asked));
        state_becomes(&ep, |s| s == "ready");
        let unknown = action(&ep, "format-disk", None, WAIT).unwrap();
        assert_eq!(unknown["ok"], false, "{unknown}");
        assert_eq!(unknown["title"], "Unknown action", "{unknown}");
        let no_file = action(&ep, "checkout", None, WAIT).unwrap();
        assert_eq!(no_file["ok"], false, "{no_file}");
        assert!(no_file["text"].as_str().unwrap().contains("needs a file"), "{no_file}");
        stop_and_wait(&ep, h);
    }

    /// A queued action, when the agent stops, is answered "stopped" and nothing is changed.
    #[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
    #[test]
    fn a_queued_action_gets_an_answer_when_the_agent_stops() {
        let (_data, root, server_dir, ep) = dev_bed();
        let gate = Gate { asked: Arc::new(AtomicBool::new(false)), open: Arc::new((Mutex::new(false), std::sync::Condvar::new())) };
        let mut opts = options(root.path(), Source::Dev(server_dir.path().to_path_buf()), Arc::new(MemoryTokenStore::default()), &Arc::new(Mutex::new(Vec::new())));
        let g = gate.clone();
        opts.approver = Box::new(move || -> Box<dyn Approver> { Box::new(g.clone()) });
        let h = start(&ep, opts);
        state_becomes(&ep, |s| s == "ready");
        assert_eq!(action(&ep, "get", Some("Asm/Hinge.sc"), WAIT).unwrap()["ok"], true);
        assert_eq!(action(&ep, "checkout", Some("Asm/Hinge.sc"), WAIT).unwrap()["ok"], true);
        std::fs::write(root.path().join("Asm").join("Hinge.sc"), b"changed here").unwrap();

        let first_ep = ep.clone();
        let first = std::thread::spawn(move || action(&first_ep, "undo-checkout", Some("Asm/Hinge.sc"), WAIT).unwrap());
        let until = Instant::now() + Duration::from_secs(10);
        while !gate.asked.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "the question wasn't asked");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(control(&ep, "stop").unwrap()["stopping"], true);
        let second_ep = ep.clone();
        let second = std::thread::spawn(move || action(&second_ep, "get", Some("Asm/Hinge.sc"), WAIT).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        {
            let (lock, cv) = &*gate.open;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let first = first.join().unwrap();
        assert_eq!(first["ok"], true, "{first}");
        let second = second.join().unwrap();
        assert_eq!(second["title"], "The PDM agent stopped", "{second}");
        assert!(h.join().unwrap(), "serve ended cleanly");
    }

    fn lease_watch_me() -> Holder {
        Holder { user: "pe".into(), host: "PE-PC".into() }
    }

    /// The same account, on the web portal's browser.
    fn lease_watch_portal() -> Holder {
        Holder { user: "pe".into(), host: "browser-pc".into() }
    }

    /// Adds `name` to the PDM from this PC, and returns its path and item id.
    fn lease_watch_add(ws: &mut Workspace, name: &str) -> (ProjectPath, String) {
        let path = ProjectPath::new(name).unwrap();
        std::fs::write(ws.local_path(&path), b"v1").unwrap();
        let item = ws.add(&path).unwrap();
        (path, item.id)
    }

    fn lease_watch_notices(status: &Shared, title: &str) -> Vec<String> {
        with(status, |s| s.notices.iter().filter(|n| n.note.title == title).map(|n| n.note.text.clone()).collect())
    }

    fn lease_watch_status() -> Shared {
        Arc::new(Mutex::new(Status::default()))
    }

    /// A server with no audit route, as an older PDM server has. Everything else is the memory
    /// server's.
    struct NoAudit(MemoryServer);

    impl Server for NoAudit {
        fn item(&self, id: &str) -> pdm_agent_core::server::Result<pdm_agent_core::server::Item> {
            self.0.item(id)
        }
        fn find(&self, path: &ProjectPath) -> pdm_agent_core::server::Result<Option<pdm_agent_core::server::Item>> {
            self.0.find(path)
        }
        fn version_of(&self, item: &str, id: &str) -> pdm_agent_core::server::Result<pdm_agent_core::server::Version> {
            self.0.version_of(item, id)
        }
        fn download(&self, version: &str) -> pdm_agent_core::server::Result<Vec<u8>> {
            self.0.download(version)
        }
        fn add(
            &self,
            path: &ProjectPath,
            bytes: &[u8],
            by: &Holder,
            links: &[pdm_agent_core::server::Link],
        ) -> pdm_agent_core::server::Result<pdm_agent_core::server::Item> {
            self.0.add(path, bytes, by, links)
        }
        fn check_out(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<pdm_agent_core::server::Lease> {
            self.0.check_out(item, holder)
        }
        fn release(&self, item: &str, holder: &Holder) -> pdm_agent_core::server::Result<()> {
            self.0.release(item, holder)
        }
        fn check_in(
            &self,
            item: &str,
            base: &str,
            bytes: &[u8],
            holder: &Holder,
            links: &[pdm_agent_core::server::Link],
            keep_lease: bool,
        ) -> pdm_agent_core::server::Result<pdm_agent_core::server::Version> {
            self.0.check_in(item, base, bytes, holder, links, keep_lease)
        }
        fn items(&self) -> pdm_agent_core::server::Result<Vec<pdm_agent_core::server::Item>> {
            self.0.items()
        }
        fn versions(&self, item: &str) -> pdm_agent_core::server::Result<Vec<pdm_agent_core::server::Version>> {
            self.0.versions(item)
        }
    }

    #[test]
    fn a_portal_check_out_gives_one_notice() {
        let (root, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, lease_watch_me()).unwrap();
        let (path, item) = lease_watch_add(&mut ws, "Hinge.sc");
        let (status, log, mut watch) = (lease_watch_status(), Log::open(&logs.path().join("agent.log")), LeaseWatch::default());
        lease_watch(&mut ws, &mut watch, &status, &log);
        server.lease_as(&item, &lease_watch_portal());
        lease_watch(&mut ws, &mut watch, &status, &log);
        lease_watch(&mut ws, &mut watch, &status, &log);
        let notes = lease_watch_notices(&status, "Checked out elsewhere");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(&format!("You checked out {path} on browser-pc")), "{}", notes[0]);
        assert!(notes[0].contains("pdm-agent take-over Hinge.sc"), "{}", notes[0]);
        assert!(with(&status, |s| s.notices.iter().all(|n| !n.note.warning)), "the notice is not a warning");
        assert!(!ws.state().get(&path).unwrap().checked_out);
    }

    #[test]
    fn an_undo_elsewhere_ends_an_unchanged_check_out_here() {
        let (root, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, lease_watch_me()).unwrap();
        let (path, item) = lease_watch_add(&mut ws, "Hinge.sc");
        ws.check_out(&path).unwrap();
        let (status, log, mut watch) = (lease_watch_status(), Log::open(&logs.path().join("agent.log")), LeaseWatch::default());
        lease_watch(&mut ws, &mut watch, &status, &log);
        server.drop_lease(&item);
        lease_watch(&mut ws, &mut watch, &status, &log);
        assert!(!ws.state().get(&path).unwrap().checked_out, "the check-out ended here");
        assert!(ws.local_path(&path).metadata().unwrap().permissions().readonly(), "the file is read-only again");
        let notes = lease_watch_notices(&status, "Check-out ended");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("Hinge.sc") && notes[0].contains("read-only again"), "{}", notes[0]);
    }

    #[test]
    fn an_undo_elsewhere_keeps_an_edited_check_out() {
        let (root, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, lease_watch_me()).unwrap();
        let (path, item) = lease_watch_add(&mut ws, "Hinge.sc");
        ws.check_out(&path).unwrap();
        std::fs::write(ws.local_path(&path), b"v2 edited here").unwrap();
        let (status, log, mut watch) = (lease_watch_status(), Log::open(&logs.path().join("agent.log")), LeaseWatch::default());
        lease_watch(&mut ws, &mut watch, &status, &log);
        server.drop_lease(&item);
        lease_watch(&mut ws, &mut watch, &status, &log);
        assert!(ws.state().get(&path).unwrap().checked_out, "this PC checked it out again");
        assert!(server.find(&path).unwrap().unwrap().lease.is_some(), "the server holds the lease again");
        assert_eq!(std::fs::read(ws.local_path(&path)).unwrap(), b"v2 edited here", "the edits are kept");
        let notes = lease_watch_notices(&status, "Check-out ended");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("The file has edits"), "{}", notes[0]);
    }

    #[test]
    fn free_check_out_never_takes_a_lease_held_elsewhere() {
        let (root, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = MemoryServer::new();
        let mut ws = Workspace::open(root.path(), &server, lease_watch_me()).unwrap();
        let (path, item) = lease_watch_add(&mut ws, "Hinge.sc");
        ws.check_out(&path).unwrap();
        std::fs::write(ws.local_path(&path), b"v2 edited here").unwrap();
        // The same account takes the lease on another computer after the watch read it as free.
        server.lease_as(&item, &lease_watch_portal());
        let (status, log) = (lease_watch_status(), Log::open(&logs.path().join("agent.log")));
        free_check_out(&mut ws, &path, &status, &log);
        let holder = server.find(&path).unwrap().unwrap().lease.unwrap().holder;
        assert_eq!(holder, lease_watch_portal(), "the lease stays on the other computer");
        assert!(ws.state().get(&path).unwrap().checked_out, "the record is still checked out here");
        assert_eq!(std::fs::read(ws.local_path(&path)).unwrap(), b"v2 edited here", "the edits are kept");
        let notes = lease_watch_notices(&status, "Check-out lost");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("Hinge.sc") && notes[0].contains("browser-pc"), "{}", notes[0]);
    }

    #[test]
    fn the_watch_stays_off_without_an_audit_route() {
        let (root, logs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = NoAudit(MemoryServer::new());
        let mut ws = Workspace::open(root.path(), &server, lease_watch_me()).unwrap();
        let (_path, item) = lease_watch_add(&mut ws, "Hinge.sc");
        let log_file = logs.path().join("agent.log");
        let (status, log, mut watch) = (lease_watch_status(), Log::open(&log_file), LeaseWatch::default());
        for _ in 0..3 {
            lease_watch(&mut ws, &mut watch, &status, &log);
        }
        server.0.lease_as(&item, &lease_watch_portal());
        lease_watch(&mut ws, &mut watch, &status, &log);
        assert!(with(&status, |s| s.notices.is_empty()), "no notice without the route");
        let lines = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(lines.matches("this PDM server has no audit route; the lease watch is off").count(), 1, "{lines}");
    }
}
