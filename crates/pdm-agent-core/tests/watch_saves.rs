//! The folder watcher on a real folder, with files saved the safe way many programs do: a temp
//! file beside the document, then a rename over it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::watch::{FolderEvent, SaveWatcher, WatchOptions};
use std::path::Path;
use std::time::{Duration, Instant};

fn options() -> WatchOptions {
    WatchOptions { quiet: Duration::from_millis(250), ..WatchOptions::new(&["sc", "pdf"]) }
}

fn safe_save(document: &Path, bytes: &[u8]) {
    let name = document.file_name().unwrap().to_string_lossy();
    let tmp = document.with_file_name(format!(".{name}.save.{}.{}.tmp", std::process::id(), 123_456));
    std::fs::write(&tmp, bytes).unwrap();
    std::fs::rename(&tmp, document).unwrap();
}

fn collect(w: &mut SaveWatcher, wait: Duration) -> Vec<FolderEvent> {
    let end = Instant::now() + wait;
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(w.poll(Duration::from_millis(200)));
    }
    all
}

fn saves(events: &[FolderEvent]) -> Vec<&FolderEvent> {
    events.iter().filter(|e| matches!(e, FolderEvent::Saved { .. })).collect()
}

#[test]
fn a_save_is_reported_once_with_its_hash_for_any_watched_type() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let sub = root.join("Project A");
    std::fs::create_dir(&sub).unwrap();
    let design = sub.join("Bracket.sc");
    let drawing = sub.join("Bracket.pdf");
    let mut w = SaveWatcher::new(&root, options()).unwrap();

    safe_save(&design, b"first");
    std::fs::write(&drawing, b"pdf").unwrap();
    std::fs::write(sub.join("Bracket.sc.bak"), b"backup").unwrap();
    std::fs::write(sub.join("Bracket.step"), b"not watched").unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    let mut got = saves(&events).into_iter().cloned().collect::<Vec<_>>();
    got.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    let (d1, l1) = sha256_file(&design).unwrap();
    let (d2, l2) = sha256_file(&drawing).unwrap();
    let mut want = vec![
        FolderEvent::Saved { path: design.clone(), sha256: d1, len: l1 },
        FolderEvent::Saved { path: drawing.clone(), sha256: d2, len: l2 },
    ];
    want.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    assert_eq!(got, want, "{events:?}");

    // The same bytes again (or an attribute change) is not a new save.
    safe_save(&design, b"first");
    let events = collect(&mut w, Duration::from_secs(2));
    assert!(saves(&events).is_empty(), "{events:?}");

    safe_save(&design, b"second");
    let events = collect(&mut w, Duration::from_secs(3));
    assert_eq!(saves(&events).len(), 1, "{events:?}");
}

#[test]
fn a_primed_file_is_not_reported_and_removal_is() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let design = root.join("Plate.sc");
    let mut w = SaveWatcher::new(&root, options()).unwrap();

    std::fs::write(&design, b"downloaded").unwrap();
    w.prime(design.clone(), sha256_file(&design).unwrap().0);
    let events = collect(&mut w, Duration::from_secs(2));
    assert!(saves(&events).is_empty(), "{events:?}");

    std::fs::remove_file(&design).unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    assert!(events.contains(&FolderEvent::Removed { path: design.clone() }), "{events:?}");
}

#[test]
fn a_sidecar_written_after_its_export_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let options = WatchOptions { sidecar_suffixes: vec![".fusion.json".into()], ..options_for(&["step"]) };
    let export = root.join("Desk.step");
    let sidecar = root.join("Desk.step.fusion.json");
    let mut w = SaveWatcher::new(&root, options).unwrap();

    std::fs::write(&export, b"step").unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    let got = saves(&events);
    assert_eq!(got.len(), 1, "{events:?}");
    assert!(matches!(got[0], FolderEvent::Saved { path, .. } if *path == export), "{events:?}");

    std::fs::write(&sidecar, b"{}").unwrap();
    let events = collect(&mut w, Duration::from_secs(3));
    assert!(events.contains(&FolderEvent::SidecarChanged { export: export.clone() }), "{events:?}");
    let on_json = events.iter().any(|e| match e {
        FolderEvent::Saved { path, .. } | FolderEvent::Removed { path } => path.to_string_lossy().ends_with(".json"),
        _ => false,
    });
    assert!(!on_json, "a sidecar is never a save or a removal: {events:?}");
}

fn options_for(extensions: &[&str]) -> WatchOptions {
    WatchOptions { quiet: Duration::from_millis(250), ..WatchOptions::new(extensions) }
}
