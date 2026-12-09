//! Lock files on a real folder: a program rewriting its lock is no news, a lock left behind by a
//! program that is gone is reported once when it goes stale, and locks already there are found
//! at start-up.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::lock::{LockConvention, LockInfo, LockState, now_secs};
use pdm_agent_core::watch::{FolderEvent, SaveWatcher, WatchOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A test convention: `<name>.lck` beside the document holds `user opened refreshed`; stale after
/// 2 s.
struct Lck;

impl LockConvention for Lck {
    fn lock_for(&self, d: &Path) -> PathBuf {
        d.with_file_name(format!("{}.lck", d.file_name().unwrap().to_string_lossy()))
    }
    fn document_for(&self, l: &Path) -> Option<PathBuf> {
        let name = l.file_name()?.to_str()?.strip_suffix(".lck")?;
        Some(l.with_file_name(name))
    }
    fn read(&self, l: &Path) -> LockState {
        match std::fs::read_to_string(l) {
            Err(_) => LockState::Absent,
            Ok(t) => {
                let parts: Vec<&str> = t.split_whitespace().collect();
                match parts.as_slice() {
                    [user, opened, refreshed] => LockState::Held(LockInfo {
                        user: user.to_string(),
                        host: "PC1".into(),
                        app: "test".into(),
                        opened: opened.parse().unwrap(),
                        refreshed: refreshed.parse().unwrap(),
                        stale_after: 2,
                        pid: None,
                    }),
                    _ => LockState::Unreadable(t),
                }
            }
        }
    }
}

fn options() -> WatchOptions {
    let mut o = WatchOptions::new(&["sc"]);
    o.quiet = Duration::from_millis(200);
    o.stale_check = Duration::from_millis(200);
    o.locks.push(Arc::new(Lck));
    o
}

fn collect(w: &mut SaveWatcher, wait: Duration) -> Vec<FolderEvent> {
    let end = Instant::now() + wait;
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(w.poll(Duration::from_millis(100)));
    }
    all
}

fn lock_events(events: &[FolderEvent]) -> Vec<LockState> {
    events
        .iter()
        .filter_map(|e| match e {
            FolderEvent::LockChanged { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn refreshes_are_quiet_and_a_stale_lock_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let design = root.join("Hinge.sc");
    std::fs::write(&design, b"x").unwrap();
    let mut w = SaveWatcher::new(&root, options()).unwrap();

    let opened = now_secs();
    std::fs::write(Lck.lock_for(&design), format!("designer {opened} {opened}")).unwrap();
    let first = lock_events(&collect(&mut w, Duration::from_millis(800)));
    assert!(matches!(first.as_slice(), [LockState::Held(i)] if i.user == "designer"), "{first:?}");

    // The program rewrites its lock: no news.
    std::fs::write(Lck.lock_for(&design), format!("designer {opened} {}", now_secs())).unwrap();
    let refresh = lock_events(&collect(&mut w, Duration::from_millis(800)));
    assert!(refresh.is_empty(), "a refresh is not a change: {refresh:?}");

    // The program is gone; the lock stays and goes stale: reported once, as stale.
    let later = lock_events(&collect(&mut w, Duration::from_secs(5)));
    let now = now_secs();
    assert_eq!(later.len(), 1, "{later:?}");
    assert!(matches!(&later[0], LockState::Held(i) if i.is_stale(now)), "{later:?}");
    assert!(!later[0].is_open(now));
}

#[test]
fn locks_already_there_are_found_at_start_up() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("Project A")).unwrap();
    std::fs::create_dir_all(root.join(".pdm-agent")).unwrap();
    let design = root.join("Project A").join("Plate.sc");
    let t = now_secs();
    std::fs::write(Lck.lock_for(&design), format!("engineer {t} {t}")).unwrap();
    // A lock-like file in a hidden folder is not looked at.
    std::fs::write(root.join(".pdm-agent").join("x.sc.lck"), format!("nobody {t} {t}")).unwrap();

    let mut w = SaveWatcher::new(&root, options()).unwrap();
    let found = w.scan_locks(&root);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(matches!(&found[0], FolderEvent::LockChanged { document, state: LockState::Held(i) } if document == &design && i.user == "engineer"));
    // Reported once: the same lock seen again is no news.
    assert!(w.scan_locks(&root).is_empty());
}
