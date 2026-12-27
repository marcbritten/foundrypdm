//! The always-running agent as real processes: `serve`, a second `serve`, the `mcp` bridge, a CLI
//! command while the agent holds the local root, renewal on a timer, `agent-status` and `stop`.
//!
//! Everything runs against a development server in a folder, with the agent's data folder in
//! scratch (`PDM_AGENT_DATA_DIR`), and with `PDM_AGENT_APPROVAL=deny` so no prompt can appear.
//! Only the process this test started is ever killed, and only if `stop` failed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Holder, MemoryServer, Server};
use pdm_agent_mcp_lite::client::{LineTransport, McpClient};
use serde_json::json;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Bed {
    data: tempfile::TempDir,
    root: tempfile::TempDir,
    server: tempfile::TempDir,
}

impl Bed {
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pdm-agent"));
        c.env("PDM_AGENT_DATA_DIR", self.data.path()).env("PDM_AGENT_APPROVAL", "deny").env_remove("PDM_AGENT_CONFIG");
        c
    }

    /// A PDM command against the development server.
    fn pdm(&self, args: &[&str]) -> Output {
        let mut c = self.cmd();
        c.arg("--root").arg(self.root.path()).arg("--dev-server").arg(self.server.path()).args(args);
        c.output().unwrap()
    }

    fn agent(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// Wait for `cond`, up to `secs`.
fn wait_for(secs: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// End the agent this test started if it is still there (only after `stop` failed).
fn ensure_gone(child: &mut Child) {
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn log(bed: &Bed) -> String {
    std::fs::read_to_string(bed.data.path().join("agent.log")).unwrap_or_default()
}

#[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
#[test]
fn the_always_running_agent_end_to_end() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    let bracket = ProjectPath::new("Project A/Bracket.sc").unwrap();
    let plate = ProjectPath::new("Project A/Plate.sc").unwrap();
    {
        let s = MemoryServer::open_dir(bed.server.path()).unwrap();
        let who = Holder { user: "engineer".into(), host: "PC2".into() };
        s.add(&bracket, b"v1", &who, &[]).unwrap();
        s.add(&plate, b"plate v1", &who, &[]).unwrap();
    }
    // A check-out made before the agent starts, for it to keep renewing.
    let out = bed.pdm(&["checkout", "Project A/Plate.sc"]);
    assert!(out.status.success(), "{}", text(&out));

    // Not running yet: the bridge still answers, and says so. This one bridge stays open while
    // the agent starts and stops.
    let mut bridge = McpClient::start(Box::new(LineTransport::spawn_command({
        let mut c = bed.cmd();
        c.arg("mcp");
        c
    }).unwrap()), Duration::from_secs(20)).unwrap();
    assert_eq!(bridge.server_name, "pdm-agent");
    assert!(bridge.list_tools().unwrap().iter().any(|t| t.name == "pdm_check_out"));
    let r = bridge.call_tool("pdm_status", json!({})).unwrap();
    assert!(r.is_error && r.text.contains("isn't running") && r.text.contains("pdm-agent serve"), "{}", r.text);
    let status = bed.agent(&["agent-status"]);
    assert!(!status.status.success() && text(&status).contains("isn't running"), "{}", text(&status));

    let mut serve = {
        let mut c = bed.cmd();
        c.arg("--root").arg(bed.root.path()).arg("--dev-server").arg(bed.server.path()).args(["serve", "--renew-secs", "1", "--no-tray"]);
        c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for(20, "the agent to be ready", || text(&bed.agent(&["agent-status"])).contains("state:        ready"));

        // A second start finds the first and leaves.
        let again = bed.pdm(&["serve", "--no-tray"]);
        assert!(again.status.success() && text(&again).contains("already running"), "{}", text(&again));

        // The same bridge reaches it now; reads work; a change is refused here (deny) and
        // nothing changed.
        let c = &mut bridge;
        let found = c.call_tool("pdm_search", json!({"query": "bracket"})).unwrap();
        assert!(!found.is_error, "{}", found.text);
        assert_eq!(found.value()["items"][0]["path"], "Project A/Bracket.sc");
        let refused = c.call_tool("pdm_check_out", json!({"path": "Project A/Bracket.sc"})).unwrap();
        assert!(refused.is_error && refused.text.contains("Denied"), "{}", refused.text);
        let s = MemoryServer::open_dir(bed.server.path()).unwrap();
        assert!(s.find(&bracket).unwrap().unwrap().lease.is_none());

        // The CLI can't open the root while the agent holds it, and says what to do.
        let busy = bed.pdm(&["status"]);
        assert!(!busy.status.success() && text(&busy).contains("pdm-agent stop"), "{}", text(&busy));

        // Renewal on the timer: the start's renewal and at least two more, a second apart.
        wait_for(15, "three renewals in the log", || log(&bed).matches("renewed 1 check-out(s)").count() >= 3);
        let st = text(&bed.agent(&["agent-status"]));
        assert!(st.contains("requests:     ") && st.contains("last renewal: 20"), "{st}");

        let stopped = bed.agent(&["stop"]);
        assert!(stopped.status.success() && text(&stopped).contains("stopped"), "{}", text(&stopped));
        wait_for(15, "the serve process to exit", || serve.try_wait().unwrap().is_some());
        assert!(serve.wait().unwrap().success());

        // The same bridge, after the agent stopped: it says so, and doesn't hang.
        let r = bridge.call_tool("pdm_search", json!({"query": "bracket"})).unwrap();
        assert!(r.is_error && r.text.contains("isn't running"), "{}", r.text);
    }));
    ensure_gone(&mut serve);
    if let Err(e) = result {
        eprintln!("agent log:\n{}", log(&bed));
        std::panic::resume_unwind(e);
    }

    assert!(!bed.data.path().join("pipe.token").exists());
    let l = log(&bed);
    assert!(l.contains("started") && l.contains("stop asked") && l.contains("stopped"), "{l}");
    // The CLI has the root again once the agent is gone.
    let out = bed.pdm(&["status"]);
    assert!(out.status.success() && text(&out).contains("Plate.sc"), "{}", text(&out));
    assert!(!Path::new(&bed.root.path().join("Project A").join("Bracket.sc")).exists(), "the refused check-out fetched nothing");
}

/// The Explorer helper, as a real process: with no agent it asks, and the answer No starts nothing;
/// with the agent running, an action runs and a failure shows as a box. `PDM_AGENT_SHELL_TEST=1`
/// turns boxes into stdout lines.
#[cfg(windows)] // The Explorer helper and its message boxes are Windows only
#[test]
fn the_explorer_helper_runs_actions_and_offers_to_start_the_agent() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    let helper = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_pdm-agent-shell"))
            .env("PDM_AGENT_DATA_DIR", bed.data.path())
            .env("PDM_AGENT_SHELL_TEST", "1")
            .env_remove("PDM_AGENT_CONFIG")
            .args(args)
            .output()
            .unwrap()
    };
    let stdout_of = |o: &Output| String::from_utf8_lossy(&o.stdout).into_owned();

    // Not running: the CLI says so with exit 4; the helper asks, and No starts nothing.
    let out = bed.agent(&["action", "get", "A/B.sc"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out));
    let answer: serde_json::Value = serde_json::from_str(stdout_of(&out).trim()).unwrap();
    assert_eq!(answer["not_running"], true, "{answer}");
    let asked = helper(&["get", "A/B.sc"]);
    assert_eq!(asked.status.code(), Some(1), "{}", text(&asked));
    assert!(
        stdout_of(&asked).lines().any(|l| l.starts_with("ASK:") && l.contains("Start the PDM agent now?")),
        "{}",
        stdout_of(&asked)
    );
    let still = bed.agent(&["action", "get", "A/B.sc"]);
    assert_eq!(still.status.code(), Some(4), "no agent started: {}", text(&still));

    let mut serve = serve_child(&bed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for(20, "the agent to be ready", || ready(&bed));

        // A new file in the root goes to the dev server through the CLI action.
        let dir = bed.root.path().join("Proj");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("New.txt");
        std::fs::write(&file, b"new part").unwrap();
        let local = file.display().to_string();
        let added = bed.agent(&["action", "add", local.as_str()]);
        assert!(added.status.success(), "{}", text(&added));
        let answer: serde_json::Value = serde_json::from_str(stdout_of(&added).trim()).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        let server = MemoryServer::open_dir(bed.server.path()).unwrap();
        assert!(server.find(&ProjectPath::new("Proj/New.txt").unwrap()).unwrap().is_some());

        // Check-in of a file that is not checked out: a warning box, one line of text.
        let refused = helper(&["checkin", local.as_str()]);
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(
            stdout_of(&refused).lines().any(|l| l.starts_with("BOX warning:") && l.contains("isn't checked out")),
            "{}",
            stdout_of(&refused)
        );

        // Check-out works: no box, no output.
        let done = helper(&["checkout", local.as_str()]);
        assert_eq!(done.status.code(), Some(0), "{}", text(&done));
        assert!(stdout_of(&done).is_empty(), "{}", stdout_of(&done));

        let stopped = bed.agent(&["stop"]);
        assert!(stopped.status.success(), "{}", text(&stopped));
        wait_for(15, "the serve process to exit", || serve.try_wait().unwrap().is_some());
        assert!(serve.wait().unwrap().success());
    }));
    ensure_gone(&mut serve);
    if let Err(e) = result {
        eprintln!("agent log:\n{}", log(&bed));
        std::panic::resume_unwind(e);
    }
}

fn serve_child(bed: &Bed) -> Child {
    let mut c = bed.cmd();
    c.arg("--root").arg(bed.root.path()).arg("--dev-server").arg(bed.server.path()).args(["serve", "--no-tray"]);
    c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
}

fn ready(bed: &Bed) -> bool {
    text(&bed.agent(&["agent-status"])).contains("state:        ready")
}

/// Every shutdown and sign-in ends the agent without `stop`: killed, it starts again cleanly
/// (the pipe name, its token file and the local root's lock are taken again).
#[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
#[test]
fn a_killed_agent_starts_again() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    let mut first = serve_child(&bed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for(20, "the first agent to be ready", || ready(&bed));
        first.kill().unwrap();
        first.wait().unwrap();
        assert!(bed.data.path().join("pipe.token").exists(), "a killed agent leaves its token file");
        let mut second = serve_child(&bed);
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_for(20, "the second agent to be ready", || ready(&bed));
            let stopped = bed.agent(&["stop"]);
            assert!(stopped.status.success(), "{}", text(&stopped));
            wait_for(15, "the second agent to exit", || second.try_wait().unwrap().is_some());
        }));
        ensure_gone(&mut second);
        if let Err(e) = again {
            std::panic::resume_unwind(e);
        }
    }));
    ensure_gone(&mut first);
    if let Err(e) = result {
        eprintln!("agent log:\n{}", log(&bed));
        std::panic::resume_unwind(e);
    }
}

/// The sign-in launcher starts `serve` with what it was given and ends at once; the agent runs on.
/// A launcher with no agent beside it, and a `serve` that can't start, say why in the log.
#[cfg(windows)] // The login launcher (pdm-agent-login.exe) is Windows only
#[test]
fn the_login_launcher_starts_the_agent_and_failures_reach_the_log() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    let mut launcher = Command::new(env!("CARGO_BIN_EXE_pdm-agent-login"));
    launcher
        .env("PDM_AGENT_DATA_DIR", bed.data.path())
        .env("PDM_AGENT_APPROVAL", "deny")
        .env_remove("PDM_AGENT_CONFIG")
        .arg("--root")
        .arg(bed.root.path())
        .arg("--dev-server")
        .arg(bed.server.path())
        .arg("--no-tray");
    // Captured on purpose: the agent the launcher starts must not hold the caller's pipes, or
    // this waits for as long as the agent runs. Given up after 20 s, and the agent ended below.
    let started = Instant::now();
    let (done, waited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(launcher.output());
    });
    let out = waited.recv_timeout(Duration::from_secs(20));
    let pid = std::cell::Cell::new(None::<u32>);
    let agent_pid = |bed: &Bed| {
        let s = text(&bed.agent(&["agent-status"]));
        s.lines().find_map(|l| l.strip_prefix("process:")).and_then(|r| r.split_whitespace().next()).and_then(|p| p.parse::<u32>().ok())
    };
    let Ok(Ok(out)) = out else {
        if let Some(p) = agent_pid(&bed) {
            let _ = Command::new("taskkill").args(["/PID", &p.to_string(), "/F"]).output();
        }
        panic!("the launcher's output never closed: the agent it started holds the caller's pipes");
    };
    assert!(out.status.success() && started.elapsed() < Duration::from_secs(10), "the launcher ends at once");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for(20, "the agent the launcher started to be ready", || {
            pid.set(agent_pid(&bed));
            ready(&bed)
        });
        let stopped = bed.agent(&["stop"]);
        assert!(stopped.status.success() && text(&stopped).contains("stopped"), "{}", text(&stopped));
    }));
    if result.is_err() {
        // Only the agent this test's launcher started, by the process id it gave.
        if let Some(p) = pid.get() {
            let _ = Command::new("taskkill").args(["/PID", &p.to_string(), "/F"]).output();
        }
        eprintln!("agent log:\n{}", log(&bed));
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }

    // A launcher alone in a folder: no agent to start, and the log says so.
    let alone = tempfile::tempdir().unwrap();
    let copy = alone.path().join("pdm-agent-login.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_pdm-agent-login"), &copy).unwrap();
    let out = Command::new(&copy).env("PDM_AGENT_DATA_DIR", bed.data.path()).output().unwrap();
    assert!(!out.status.success());
    let l = log(&bed);
    assert!(l.contains("pdm-agent-login:") && l.contains("isn't there, so the PDM agent can't start"), "{l}");

    // A serve with no local root fails, and says why in the log (nobody sees its console then).
    let out = bed.cmd().args(["serve", "--no-tray"]).output().unwrap();
    assert!(!out.status.success());
    assert!(log(&bed).contains("the agent couldn't start: no local root"), "{}", log(&bed));
}

/// `pdm-agent import --dry-run` with no agent running: it plans each file against the development
/// server, writes the report, exits with 0 when nothing is refused, and changes nothing.
#[test]
fn the_import_dry_run_plans_a_folder_without_the_agent() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    {
        let s = MemoryServer::open_dir(bed.server.path()).unwrap();
        let who = Holder { user: "engineer".into(), host: "PC2".into() };
        s.add(&ProjectPath::new("Project A/Plate.sc").unwrap(), b"plate v1", &who, &[]).unwrap();
    }
    std::fs::create_dir_all(bed.root.path().join("Project A")).unwrap();
    std::fs::write(bed.root.path().join("Project A").join("Plate.sc"), b"plate v1").unwrap();
    std::fs::write(bed.root.path().join("Project A").join("New.sc"), b"new part").unwrap();
    std::fs::write(bed.root.path().join("Project A").join("Old.bak"), b"old").unwrap();
    let report = bed.data.path().join("import.tsv");

    let out = bed.pdm(&["import", "Project A", "--dry-run", "--report", report.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let shown = text(&out);
    assert!(shown.contains("3 paths: 1 to add, 2 to skip, 0 refused."), "{shown}");
    assert!(shown.contains(&format!("Report: {}", report.display())), "{shown}");

    let rows = std::fs::read_to_string(&report).unwrap();
    let mut lines = rows.lines();
    assert_eq!(lines.next().unwrap(), "path\tresult\treason\titem\tpart_number\tversion\treferences\tunresolved\tseconds");
    let body: Vec<&str> = lines.collect();
    assert_eq!(body.len(), 3, "{rows}");
    assert!(body.iter().any(|l| l.starts_with("Project A/New.sc\tadd\t")), "{rows}");
    assert!(body.iter().any(|l| l.starts_with("Project A/Plate.sc\tskip\tin the PDM as version 1\t")), "{rows}");
    assert!(body.iter().any(|l| l.starts_with("Project A/Old.bak\tskip\ton the skip list (*.bak)")), "{rows}");

    // Nothing changed: the server has no item for the new file, and no record was kept here.
    let s = MemoryServer::open_dir(bed.server.path()).unwrap();
    assert!(s.find(&ProjectPath::new("Project A/New.sc").unwrap()).unwrap().is_none());
    assert!(!bed.root.path().join(".pdm-agent").join("state.json").exists());
}

/// The import of a folder with no agent running, twice: the first run adds the new file and
/// records the one that the PDM has with the same bytes; the second run skips every file.
#[test]
fn the_import_adds_a_folder_then_skips_it_with_the_agent_stopped() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    {
        let s = MemoryServer::open_dir(bed.server.path()).unwrap();
        let who = Holder { user: "engineer".into(), host: "PC2".into() };
        s.add(&ProjectPath::new("Project A/Plate.sc").unwrap(), b"plate v1", &who, &[]).unwrap();
    }
    std::fs::create_dir_all(bed.root.path().join("Project A")).unwrap();
    std::fs::write(bed.root.path().join("Project A").join("Plate.sc"), b"plate v1").unwrap();
    std::fs::write(bed.root.path().join("Project A").join("New.sc"), b"new part").unwrap();
    std::fs::write(bed.root.path().join("Project A").join("Old.bak"), b"old").unwrap();
    let first = bed.data.path().join("first.tsv");
    let second = bed.data.path().join("second.tsv");

    let out = bed.pdm(&["import", "Project A", "--report", first.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("3 paths: 1 added, 2 skipped, 0 refused, 0 failed."), "{}", text(&out));
    let rows = std::fs::read_to_string(&first).unwrap();
    assert!(rows.lines().any(|l| l.starts_with("Project A/New.sc\tadded\t")), "{rows}");
    assert!(rows.lines().any(|l| l.starts_with("Project A/Plate.sc\tskipped\tin the PDM with the same bytes. This computer records it now as version 1\t")), "{rows}");
    assert!(rows.lines().any(|l| l.starts_with("Project A/Old.bak\tskipped\ton the skip list (*.bak)")), "{rows}");
    let s = MemoryServer::open_dir(bed.server.path()).unwrap();
    assert!(s.find(&ProjectPath::new("Project A/New.sc").unwrap()).unwrap().is_some());

    let out = bed.pdm(&["import", "Project A", "--report", second.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(text(&out).contains("3 paths: 0 added, 3 skipped, 0 refused, 0 failed."), "{}", text(&out));
    let rows = std::fs::read_to_string(&second).unwrap();
    assert!(rows.lines().skip(1).all(|l| l.split('\t').nth(1) == Some("skipped")), "{rows}");
}

/// The import through a running agent: its steps go over the pipe, and the agent answers another
/// request (a search through the MCP bridge) while it is up. The check-out through the CLI cannot
/// run while the agent holds the root, and an MCP check-out is denied under `deny`, so this test
/// uses a search.
#[cfg(any(windows, unix))] // The agent's pipe on Windows, its socket on Unix
#[test]
fn the_import_runs_through_the_always_running_agent() {
    let bed = Bed { data: tempfile::tempdir().unwrap(), root: tempfile::tempdir().unwrap(), server: tempfile::tempdir().unwrap() };
    {
        let s = MemoryServer::open_dir(bed.server.path()).unwrap();
        let who = Holder { user: "engineer".into(), host: "PC2".into() };
        s.add(&ProjectPath::new("Project A/Plate.sc").unwrap(), b"plate v1", &who, &[]).unwrap();
    }
    std::fs::create_dir_all(bed.root.path().join("Project B")).unwrap();
    std::fs::write(bed.root.path().join("Project B").join("B1.sc"), b"one").unwrap();
    std::fs::write(bed.root.path().join("Project B").join("B2.sc"), b"two").unwrap();
    let first = bed.data.path().join("pipe-first.tsv");
    let second = bed.data.path().join("pipe-second.tsv");

    let mut serve = serve_child(&bed);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for(20, "the agent to be ready", || ready(&bed));
        let mut bridge = McpClient::start(
            Box::new(LineTransport::spawn_command({
                let mut c = bed.cmd();
                c.arg("mcp");
                c
            })
            .unwrap()),
            Duration::from_secs(20),
        )
        .unwrap();

        let out = bed.pdm(&["import", "Project B", "--report", first.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert!(text(&out).contains("2 paths: 2 added, 0 skipped, 0 refused, 0 failed."), "{}", text(&out));
        let rows = std::fs::read_to_string(&first).unwrap();
        assert!(rows.lines().any(|l| l.starts_with("Project B/B1.sc\tadded\t")), "{rows}");
        assert!(rows.lines().any(|l| l.starts_with("Project B/B2.sc\tadded\t")), "{rows}");

        // The agent does its other work after the import: a search through the bridge.
        let found = bridge.call_tool("pdm_search", json!({"query": "plate"})).unwrap();
        assert!(!found.is_error, "{}", found.text);

        let again = bed.pdm(&["import", "Project B", "--report", second.to_str().unwrap()]);
        assert_eq!(again.status.code(), Some(0), "{}", text(&again));
        assert!(text(&again).contains("2 paths: 0 added, 2 skipped, 0 refused, 0 failed."), "{}", text(&again));

        let stopped = bed.agent(&["stop"]);
        assert!(stopped.status.success(), "{}", text(&stopped));
        wait_for(15, "the serve process to exit", || serve.try_wait().unwrap().is_some());
    }));
    ensure_gone(&mut serve);
    if let Err(e) = result {
        eprintln!("agent log:\n{}", log(&bed));
        std::panic::resume_unwind(e);
    }
    let s = MemoryServer::open_dir(bed.server.path()).unwrap();
    assert!(s.find(&ProjectPath::new("Project B/B2.sc").unwrap()).unwrap().is_some());
}
