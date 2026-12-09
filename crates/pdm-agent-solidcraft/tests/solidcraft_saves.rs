//! The core folder watcher with SolidCraft's lock convention: saves written the way SolidCraft
//! writes them, and its lock files as open and closed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::lock::LockState;
use pdm_agent_core::watch::{FolderEvent, SaveWatcher, WatchOptions};
use pdm_agent_solidcraft::lockfile::{SolidCraftLocks, lock_path};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn options() -> WatchOptions {
    let mut o = WatchOptions::new(&["sc", "solidcraft"]);
    o.quiet = Duration::from_millis(250);
    o.locks.push(Arc::new(SolidCraftLocks));
    o
}

fn collect(w: &mut SaveWatcher, wait: Duration) -> Vec<FolderEvent> {
    let end = Instant::now() + wait;
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(w.poll(Duration::from_millis(200)));
    }
    all
}

fn lock_state(events: &[FolderEvent], design: &Path) -> Option<LockState> {
    events.iter().find_map(|e| match e {
        FolderEvent::LockChanged { document, state } if document == design => Some(state.clone()),
        _ => None,
    })
}

#[test]
fn lock_files_report_open_unreadable_and_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let design = root.join("Hinge.sc");
    std::fs::write(&design, b"x").unwrap();
    let mut w = SaveWatcher::new(&root, options()).unwrap();

    let lock = r#"{"host":"SHOP-PC1","user":"designer","app":"0.45.0","pid":7,"opened":100,"refreshed":160}"#;
    std::fs::write(lock_path(&design), lock).unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    match lock_state(&events, &design) {
        Some(LockState::Held(info)) => assert_eq!((info.user.as_str(), info.app.as_str()), ("designer", "SolidCraft 0.45.0")),
        other => panic!("expected a held lock, got {other:?} in {events:?}"),
    }

    // A lock in a format we don't know still counts as open, never as closed.
    std::fs::write(lock_path(&design), r#"{"format":2,"holder":"someone"}"#).unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    let state = lock_state(&events, &design);
    assert!(matches!(state, Some(LockState::Unreadable(_))), "{events:?}");
    assert!(state.is_some_and(|s| s.is_open(160)));

    std::fs::remove_file(lock_path(&design)).unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    assert_eq!(lock_state(&events, &design), Some(LockState::Absent), "{events:?}");
    // The design itself wasn't saved, so nothing else is reported.
    assert!(!events.iter().any(|e| matches!(e, FolderEvent::Saved { .. })), "{events:?}");
}
