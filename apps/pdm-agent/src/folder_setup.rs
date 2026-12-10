//! The user's PDM folder, made easy to find by the agent itself [decided 2026-11-27: the agent sets
//! the folder up at the first sign-in]: the folder, a PDM shortcut in
//! Documents and a Quick Access pin, by the same script a PC can run by hand
//! (`install/Setup-PdmFolder.ps1`, built in here).
//!
//! - **When:** at `sign-in`, and when the agent starts with its tray icon (a person at the PC).
//!   Never with `--no-tray`, so tests and services never touch anyone's Documents.
//! - **Once per root:** a marker in the agent's data folder records the root it set up. A user who
//!   deletes the shortcut or unpins the folder isn't overruled at the next start. The folder
//!   itself is made every time.
//! - **Never fatal:** a failure is said (on the console, or in the agent's log) and the agent goes on.

use std::path::Path;

/// The setup script, the one in `install/`. Only Windows runs it.
#[cfg(windows)]
const SCRIPT: &str = include_str!("../install/Setup-PdmFolder.ps1");
/// The root last set up, in the agent's data folder.
const MARKER: &str = "pdm-folder-setup.txt";

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Set up before, for this root: only the folder was checked.
    AlreadyDone,
    /// Set up now: what the script did.
    Done(String),
    Failed(String),
}

/// Set up `root` for the signed-in user once: the folder, the Documents shortcut, the pin.
pub fn ensure(root: &Path, data_dir: &Path) -> Outcome {
    ensure_with(root, data_dir, None, true)
}

/// [`ensure`], with the shortcut's folder and the pin chosen (tests use a temporary folder and no pin).
pub fn ensure_with(root: &Path, data_dir: &Path, documents: Option<&Path>, pin: bool) -> Outcome {
    if let Err(e) = std::fs::create_dir_all(root) {
        return Outcome::Failed(format!("can't make {}: {e}", root.display()));
    }
    let marker = data_dir.join(MARKER);
    let key = root.display().to_string();
    if std::fs::read_to_string(&marker).is_ok_and(|done| done.trim() == key) {
        return Outcome::AlreadyDone;
    }
    let done = match run_script(root, data_dir, documents, pin) {
        Ok(text) => text,
        Err(e) => return Outcome::Failed(e),
    };
    if let Err(e) = std::fs::create_dir_all(data_dir).and_then(|_| std::fs::write(&marker, &key)) {
        return Outcome::Failed(format!("set up, but couldn't note it in {}: {e}", marker.display()));
    }
    Outcome::Done(done)
}

#[cfg(windows)]
fn run_script(root: &Path, data_dir: &Path, documents: Option<&Path>, pin: bool) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    /// No console window flashes when the agent starts at sign-in.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::fs::create_dir_all(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))?;
    let script = data_dir.join("Setup-PdmFolder.ps1");
    std::fs::write(&script, SCRIPT).map_err(|e| format!("{}: {e}", script.display()))?;
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).arg("-Root").arg(root);
    if let Some(d) = documents {
        cmd.arg("-Documents").arg(d);
    }
    if !pin {
        cmd.arg("-NoPin");
    }
    let out = cmd.creation_flags(CREATE_NO_WINDOW).output().map_err(|e| format!("couldn't run PowerShell: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ");
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    if out.status.success() {
        Ok(if stderr.is_empty() { stdout } else { format!("{stdout}; {stderr}") })
    } else {
        Err(format!("the PDM folder setup failed ({}): {}", out.status, if stderr.is_empty() { stdout } else { stderr }))
    }
}

/// Elsewhere there is no Documents shortcut or Quick Access: the folder is enough.
#[cfg(not(windows))]
fn run_script(root: &Path, _data_dir: &Path, _documents: Option<&Path>, _pin: bool) -> Result<String, String> {
    Ok(format!("made {}", root.display()))
}

#[cfg(all(test, windows))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_and_the_shortcut_are_made_once() {
        let t = tempfile::tempdir().unwrap();
        let (root, data, docs) = (t.path().join("PDM"), t.path().join("data"), t.path().join("Docs"));
        std::fs::create_dir_all(&docs).unwrap();
        match ensure_with(&root, &data, Some(&docs), false) {
            Outcome::Done(text) => assert!(text.contains("PDM.lnk"), "{text}"),
            other => panic!("{other:?}"),
        }
        assert!(root.is_dir() && docs.join("PDM.lnk").is_file());
        // Removed by the user: not made again, but the folder is.
        std::fs::remove_file(docs.join("PDM.lnk")).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert_eq!(ensure_with(&root, &data, Some(&docs), false), Outcome::AlreadyDone);
        assert!(root.is_dir() && !docs.join("PDM.lnk").exists());
        // Another root is set up again.
        let other = t.path().join("PDM2");
        assert!(matches!(ensure_with(&other, &data, Some(&docs), false), Outcome::Done(_)));
    }

    #[test]
    fn a_failure_is_said_and_not_noted_as_done() {
        let t = tempfile::tempdir().unwrap();
        let (root, data) = (t.path().join("PDM"), t.path().join("data"));
        // No Documents folder there: the script stops and says so.
        let e = ensure_with(&root, &data, Some(&t.path().join("no such folder")), false);
        assert!(matches!(&e, Outcome::Failed(why) if why.contains("no Documents folder")), "{e:?}");
        assert!(!data.join(MARKER).exists());
    }
}
