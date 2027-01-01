//! The PDM's design stamp in a SolidCraft design (`.sc`): see `pdm_agent_core::stamp`.
//!
//! Checked against SolidCraft's source (0.47.0, commit `27e60854b`) and the installed 0.48.1:
//! - **Where:** a `.sc` is a ZIP holding `document.json` (Deflate) and `container.json`; a `.sc` may
//!   also be plain JSON. The design's own metadata is the top-level `metadata` object; a tool's
//!   key is reverse-DNS and holds an object, here `{"design": "<id>"}`. Components and links carry
//!   their own designs' metadata (`components[].metadata`, `links[].inherited_metadata`), which is
//!   never read as this design's [code: solidcraft crates/doc/src/metadata.rs:122-166, 338-352;
//!   cmd/metadata.rs:23-129; component_link.rs:875-904].
//! - **Reading** is done here, from the bytes: the ZIP's central directory, then `document.json`
//!   inflated (at most [`MAX_DOCUMENT`] bytes) and parsed. No SolidCraft needed.
//! - **Writing** runs `solidcraft-cli run` with `document.metadata.set` [run: 0.48.1, 2026-11-24]:
//!   - first a check run, with an empty script and no save, which reads what SolidCraft rebuilt
//!     differently ([`crate::rebuilt`]). The check also reads SolidCraft's stderr lines when the report
//!     has no list (a design with no saved model). A save keeps the rebuilt bodies (measured with
//!     0.77.0), so a design that SolidCraft rebuilt is not written. This costs one more load of the design.
//!   - then the write, `--save` in place, with its report. If the report lists a change, the design
//!     goes back from the CLI's `.bak`.
//!   - only `metadata` changes in `document.json`; features that fail stay as they were
//!     (`--allow-errors` writes anyway; without it a design with a failing feature isn't written);
//!   - in place, because a save under another name renames the design inside;
//!   - the CLI keeps the old file as `<file>.bak`, replacing any `.bak` already there, so a `.bak`
//!     of the user's is moved aside first and put back after, and the CLI's own is removed;
//!   - the CLI writes even while SolidCraft has the file open: the agent refuses before that
//!     (lock file), never here;
//!   - within [`WRITE_LIMIT`], the design being re-evaluated.

use crate::rebuilt::{self, Rebuilt};
use pdm_agent_core::stamp::{DesignStamp, StampRead};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The largest `document.json` read (inflated).
pub const MAX_DOCUMENT: usize = 256 * 1024 * 1024;
/// How long a stamp write may take.
pub const WRITE_LIMIT: Duration = Duration::from_secs(300);

pub struct SolidCraftStamp {
    cli: PathBuf,
    extensions: Vec<String>,
}

impl SolidCraftStamp {
    pub fn new(cli: PathBuf, extensions: Vec<String>) -> SolidCraftStamp {
        SolidCraftStamp { cli, extensions }
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 2).map(|s| usize::from(u16::from_le_bytes([s[0], s[1]])))
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
}

/// The fields of one central directory entry that a reader needs.
#[derive(Clone, Copy)]
struct CentralEntry {
    method: usize,
    csize: usize,
    usize_: usize,
    local: usize,
}

/// Walks a ZIP's central directory, and gives `pick` each entry's name and fields until `pick`
/// answers `Some`, which the walk returns. Stored and Deflate entries only; no ZIP64.
fn walk_central<T>(zip: &[u8], mut pick: impl FnMut(&[u8], CentralEntry) -> Option<T>) -> Result<Option<T>, String> {
    const EOCD: usize = 0x0605_4b50;
    const CENTRAL: usize = 0x0201_4b50;
    let bad = |what: &str| format!("not a readable ZIP: {what}");
    // The end record sits in the last 22 bytes plus at most a 65535-byte comment.
    let earliest = zip.len().saturating_sub(22 + 65_535);
    let eocd = (earliest..zip.len().saturating_sub(21)).rev().find(|&i| u32_at(zip, i) == Some(EOCD)).ok_or_else(|| bad("no end record"))?;
    let count = u16_at(zip, eocd + 10).ok_or_else(|| bad("end record"))?;
    let mut at = u32_at(zip, eocd + 16).ok_or_else(|| bad("end record"))?;
    for _ in 0..count {
        if u32_at(zip, at) != Some(CENTRAL) {
            return Err(bad("central directory"));
        }
        let field = |off: usize, wide: bool| if wide { u32_at(zip, at + off) } else { u16_at(zip, at + off) };
        let (method, csize, usize_, nlen, xlen, clen, local) = (
            field(10, false),
            field(20, true),
            field(24, true),
            field(28, false),
            field(30, false),
            field(32, false),
            field(42, true),
        );
        let (Some(method), Some(csize), Some(usize_), Some(nlen), Some(xlen), Some(clen), Some(local)) =
            (method, csize, usize_, nlen, xlen, clen, local)
        else {
            return Err(bad("central directory entry"));
        };
        let entry_name = zip.get(at + 46..at + 46 + nlen).ok_or_else(|| bad("entry name"))?;
        if let Some(found) = pick(entry_name, CentralEntry { method, csize, usize_, local }) {
            return Ok(Some(found));
        }
        at += 46 + nlen + xlen + clen;
    }
    Ok(None)
}

/// The names of the entries in a ZIP, in the order its central directory keeps them.
pub fn zip_names(zip: &[u8]) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    walk_central::<()>(zip, |name, _| {
        names.push(String::from_utf8_lossy(name).into_owned());
        None
    })?;
    Ok(names)
}

/// One file of a ZIP, by name, through the central directory. Stored and Deflate entries only;
/// no ZIP64.
pub fn zip_entry(zip: &[u8], name: &str, max: usize) -> Result<Vec<u8>, String> {
    const LOCAL: usize = 0x0403_4b50;
    let bad = |what: &str| format!("not a readable ZIP: {what}");
    let found = walk_central(zip, |entry_name, e| (entry_name == name.as_bytes()).then_some(e))?;
    let Some(CentralEntry { method, csize, usize_, local }) = found else {
        return Err(format!("no {name} in it"));
    };
    if csize == 0xFFFF_FFFF || usize_ == 0xFFFF_FFFF || local == 0xFFFF_FFFF {
        return Err(bad("ZIP64 isn't read"));
    }
    if usize_ > max {
        return Err(format!("{name} is {usize_} bytes, over the {max} read"));
    }
    if u32_at(zip, local) != Some(LOCAL) {
        return Err(bad("local header"));
    }
    let (ln, lx) = (u16_at(zip, local + 26), u16_at(zip, local + 28));
    let (Some(ln), Some(lx)) = (ln, lx) else { return Err(bad("local header")) };
    let start = local + 30 + ln + lx;
    let data = zip.get(start..start + csize).ok_or_else(|| bad("entry data"))?;
    let out = match method {
        0 => data.to_vec(),
        8 => miniz_oxide::inflate::decompress_to_vec_with_limit(data, max).map_err(|e| format!("{name} doesn't inflate: {e:?}"))?,
        m => return Err(format!("{name} is compressed with method {m}, which isn't read")),
    };
    if out.len() != usize_ {
        return Err(format!("{name} inflated to {} bytes, not {usize_}", out.len()));
    }
    Ok(out)
}

/// The design's `document.json`: from the ZIP container, or the file itself when it is plain JSON.
pub fn document_json(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.starts_with(b"PK\x03\x04") {
        return zip_entry(bytes, "document.json", MAX_DOCUMENT);
    }
    match bytes.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => Ok(bytes.to_vec()),
        _ => Err("not a SolidCraft design (neither a container nor JSON)".into()),
    }
}

/// The stamp under `key` in a design's own metadata.
pub fn read_stamp(bytes: &[u8], key: &str) -> StampRead {
    let doc = match document_json(bytes) {
        Ok(d) => d,
        Err(e) => return StampRead::Unreadable(e),
    };
    let v: Value = match serde_json::from_slice(&doc) {
        Ok(v) => v,
        Err(e) => return StampRead::Unreadable(format!("document.json doesn't parse: {e}")),
    };
    match v.get("metadata").and_then(|m| m.get(key)) {
        None | Some(Value::Null) => StampRead::NotStamped,
        Some(entry) => match entry.get("design").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => StampRead::Stamped(id.to_string()),
            _ => StampRead::Unreadable(format!("its {key} entry has no design id")),
        },
    }
}

/// The last three lines of `text`, joined with " | ".
fn tail3(text: &str) -> String {
    text.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// Run `cmd` for at most `limit`, its output kept apart; `(exit code, end of stderr, timed out)`.
pub(crate) fn run_limited(cmd: Command, limit: Duration) -> std::io::Result<(Option<i32>, String, bool)> {
    run_limited_text(cmd, limit).map(|(code, text, timed_out)| (code, tail3(&text), timed_out))
}

/// Run `cmd` for at most `limit`, its output kept apart; `(exit code, whole stderr, timed out)`.
pub(crate) fn run_limited_text(mut cmd: Command, limit: Duration) -> std::io::Result<(Option<i32>, String, bool)> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn()?;
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut text);
        }
        text
    });
    let until = Instant::now() + limit;
    let (code, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code(), false);
        }
        if Instant::now() >= until {
            // Only the child this started.
            let _ = child.kill();
            let _ = child.wait();
            break (None, true);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = reader.join().unwrap_or_default();
    Ok((code, text, timed_out))
}

impl DesignStamp for SolidCraftStamp {
    fn extensions(&self) -> Vec<String> {
        self.extensions.clone()
    }

    fn read(&self, bytes: &[u8], key: &str) -> StampRead {
        read_stamp(bytes, key)
    }

    fn write(&self, file: &Path, key: &str, id: &str) -> Result<(), String> {
        run_metadata_set(&self.cli, file, serde_json::json!({"key": key, "value": {"design": id}}), "its design id")
    }
}

/// The outcome of a `solidcraft-cli` run: an error text for a spawn failure, a time out, or an exit
/// code other than 0.
fn cli_outcome(cli: &Path, ran: std::io::Result<(Option<i32>, String, bool)>) -> Result<(), String> {
    match ran {
        Err(e) => Err(format!("couldn't run {}: {e}", cli.display())),
        Ok((_, _, true)) => Err(format!("{} was stopped after {} s", cli.display(), WRITE_LIMIT.as_secs())),
        Ok((Some(0), _, false)) => Ok(()),
        Ok((code, tail, false)) => Err(format!("{} failed (exit {code:?}): {tail}", cli.display())),
    }
}

/// The texts of the `rebuilt_differently` list in the report at `report`. An error when the report
/// does not read as JSON.
fn listed_in(cli: &Path, report: &Path) -> Result<Vec<String>, String> {
    let value = std::fs::read(report).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    value.map(|v| rebuilt::listed(&v)).ok_or_else(|| format!("{} wrote no report of the design", cli.display()))
}

/// The error for a design that SolidCraft rebuilt differently. `file` must hold the design as it was.
fn stopped(file: &Path, list: Vec<String>, what: &str) -> String {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| file.display().to_string());
    let sketches = rebuilt::sketch_names(&std::fs::read(file).unwrap_or_default());
    Rebuilt::sort(list, &sketches).note(&name, &format!("So the agent did not write {what} into it, and left the design as it was."), rebuilt::WHAT_TO_DO)
}

/// Run `solidcraft-cli run` with one `document.metadata.set` call whose params are `params`, on
/// `file` in place, as the module documentation says: a check run first, the `.bak` rule, the time
/// limit, and the error texts. `what` names what is written, for the note.
///
/// The check run saves nothing. Its report names what SolidCraft rebuilt differently, and when the
/// report has no list, its stderr lines do (a design with no saved model). If it names anything,
/// nothing is written. The write's own report is checked too, and a design that it
/// changed goes back from the CLI's `.bak`.
pub(crate) fn run_metadata_set(cli: &Path, file: &Path, params: Value, what: &str) -> Result<(), String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let work = std::env::temp_dir().join(format!("pdm-agent-metadata-{}-{nanos}", std::process::id()));
    std::fs::create_dir(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let result = set_in(&work, cli, file, params, what, nanos);
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// The steps of [`run_metadata_set`], with their files in `work`.
fn set_in(work: &Path, cli: &Path, file: &Path, params: Value, what: &str, nanos: u128) -> Result<(), String> {
    let put = |path: &Path, body: Value| std::fs::write(path, body.to_string()).map_err(|e| format!("{}: {e}", path.display()));
    let empty = work.join("empty.json");
    let script = work.join("set.json");
    let check = work.join("check.json");
    let written = work.join("write.json");
    put(&empty, serde_json::json!({"commands": []}))?;
    put(&script, serde_json::json!({"commands": [{"command": "document.metadata.set", "params": params}]}))?;

    let mut check_cmd = Command::new(cli);
    check_cmd.arg("run").arg(&empty).arg("--in").arg(file).arg("--results").arg("--timings").arg("--json-out").arg(&check).arg("--quiet").arg("--allow-errors");
    let checked = run_limited_text(check_cmd, WRITE_LIMIT);
    let stderr_text = checked.as_ref().map(|(_, text, _)| text.clone()).unwrap_or_default();
    cli_outcome(cli, checked.map(|(code, text, timed_out)| (code, tail3(&text), timed_out)))?;
    let mut list = listed_in(cli, &check)?;
    if list.is_empty() {
        // A design with no saved model has no list in the report. Its warnings are on stderr only.
        list = rebuilt::warned(&stderr_text);
    }
    if !list.is_empty() {
        return Err(stopped(file, list, what));
    }

    // The CLI writes `<file>.bak` over whatever is there: a user's own goes aside first.
    let bak = PathBuf::from(format!("{}.bak", file.display()));
    let kept = if bak.exists() {
        let aside = PathBuf::from(format!("{}.pdm-keep-{nanos}", bak.display()));
        std::fs::rename(&bak, &aside).map_err(|e| format!("couldn't move {} aside: {e}", bak.display()))?;
        Some(aside)
    } else {
        None
    };
    let mut cmd = Command::new(cli);
    cmd.arg("run").arg(&script).arg("--in").arg(file).arg("--save").arg(file).arg("--results").arg("--timings").arg("--json-out").arg(&written).arg("--quiet").arg("--allow-errors");
    let ran = run_limited(cmd, WRITE_LIMIT);
    // After a save the CLI's `.bak` holds the design as it was. The save is undone when its report
    // is unreadable or names a change.
    let report = match &ran {
        Ok((Some(0), _, false)) => Some(listed_in(cli, &written)),
        _ => None,
    };
    let undo = matches!(&report, Some(Err(_))) || matches!(&report, Some(Ok(list)) if !list.is_empty());
    if undo && let Err(e) = std::fs::rename(&bak, file) {
        // The CLI's `.bak` is then the only copy of the design as it was, so the user's own stays aside.
        let aside = kept.map(|a| format!(" The user's own {} is at {}.", bak.display(), a.display())).unwrap_or_default();
        return Err(format!("couldn't put {} back from {}: {e}.{aside}", file.display(), bak.display()));
    }
    // The CLI's backup of the unstamped design goes. The user's comes back.
    let _ = std::fs::remove_file(&bak);
    if let Some(aside) = kept
        && let Err(e) = std::fs::rename(&aside, &bak)
    {
        return Err(format!("couldn't put {} back from {}: {e}", bak.display(), aside.display()));
    }
    match report {
        Some(Err(e)) => Err(e),
        Some(Ok(list)) if !list.is_empty() => Err(stopped(file, list, what)),
        _ => cli_outcome(cli, ran),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A ZIP with these entries, Deflate or stored, as SolidCraft writes them.
    pub(crate) fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for (name, data, deflate) in entries {
            let packed = if *deflate { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            let le16 = |v: u16| v.to_le_bytes();
            let le32 = |v: u32| v.to_le_bytes();
            out.extend(le32(0x0403_4b50));
            out.extend(le16(20));
            out.extend(le16(0));
            out.extend(le16(method));
            out.extend([0; 8]);
            out.extend(le32(packed.len() as u32));
            out.extend(le32(data.len() as u32));
            out.extend(le16(name.len() as u16));
            out.extend(le16(0));
            out.extend(name.as_bytes());
            out.extend(&packed);
            central.extend(le32(0x0201_4b50));
            central.extend(le16(20));
            central.extend(le16(20));
            central.extend(le16(0));
            central.extend(le16(method));
            central.extend([0; 8]);
            central.extend(le32(packed.len() as u32));
            central.extend(le32(data.len() as u32));
            central.extend(le16(name.len() as u16));
            central.extend([0; 12]);
            central.extend(le32(offset));
            central.extend(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend(&central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0; 4]);
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend([0; 2]);
        out
    }

    const KEY: &str = "com.example.pdm-test";

    #[test]
    fn the_stamp_is_read_from_the_designs_own_metadata_only() {
        let doc = serde_json::json!({
            "features": [],
            "format": "solidcraft/65",
            "metadata": { KEY: { "design": "abc" }, "com.other.tool": { "x": 1 } },
            "components": [ { "metadata": { KEY: { "design": "child" } } } ],
        });
        let sc = zip(&[("document.json", doc.to_string().as_bytes(), true), ("container.json", br#"{"format":"solidcraft-container/1"}"#, false)]);
        assert_eq!(read_stamp(&sc, KEY), StampRead::Stamped("abc".into()));
        assert_eq!(read_stamp(&sc, "com.example.other"), StampRead::NotStamped);
        // Only a component carries the key: the design itself isn't stamped.
        let child_only = serde_json::json!({ "features": [], "components": [ { "metadata": { KEY: { "design": "child" } } } ] });
        let sc = zip(&[("container.json", b"{}", false), ("document.json", child_only.to_string().as_bytes(), true)]);
        assert_eq!(read_stamp(&sc, KEY), StampRead::NotStamped);
        // A plain JSON .sc.
        assert_eq!(read_stamp(doc.to_string().as_bytes(), KEY), StampRead::Stamped("abc".into()));
    }

    #[test]
    fn what_doesnt_read_is_said_never_taken_as_no_stamp() {
        let unreadable = |b: &[u8]| matches!(read_stamp(b, KEY), StampRead::Unreadable(_));
        assert!(unreadable(b"\x00\x01binary"));
        assert!(unreadable(b"PK\x03\x04 truncated"));
        assert!(unreadable(&zip(&[("container.json", b"{}", false)])), "no document.json");
        assert!(unreadable(&zip(&[("document.json", b"{ not json", true)])));
        let no_id = serde_json::json!({ "metadata": { KEY: { "other": 1 } } });
        assert!(unreadable(&zip(&[("document.json", no_id.to_string().as_bytes(), true)])));
        let mut cut = zip(&[("document.json", br#"{"metadata":{}}"#, true)]);
        let n = cut.len();
        cut.truncate(n - 30);
        assert!(unreadable(&cut));
    }

    /// The sample design that `PDM_TEST_SC_STAMP_DESIGN` names (SolidCraft 0.48.1's container),
    /// when it names a file: it reads, and has no stamp.
    #[test]
    fn a_real_design_reads() {
        let Some(sample) = std::env::var_os("PDM_TEST_SC_STAMP_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_STAMP_DESIGN to a small SolidCraft design with no PDM stamp");
            return;
        };
        let Ok(bytes) = std::fs::read(&sample) else {
            eprintln!("skipped: no sample design at {}", sample.display());
            return;
        };
        let doc = document_json(&bytes).unwrap();
        assert!(String::from_utf8_lossy(&doc).contains("\"features\""));
        assert_eq!(read_stamp(&bytes, KEY), StampRead::NotStamped);
    }

    /// The installed SolidCraft writes a stamp into a copy of the sample, in place: it reads back,
    /// nothing else in the design changes, and a `.bak` of the user's is kept. The stamped copy is
    /// compared with a plain save of the sample by the same CLI, because a newer CLI saves the
    /// design in its own format. Only with `PDM_LIVE_SOLIDCRAFT=1`, and with `PDM_TEST_SC_STAMP_DESIGN`
    /// naming a small SolidCraft design with no PDM stamp.
    #[test]
    fn live_a_stamp_is_written_in_place_keeping_the_users_backup() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(sample) = std::env::var_os("PDM_TEST_SC_STAMP_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_STAMP_DESIGN to a small SolidCraft design with no PDM stamp");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bracket.sc");
        std::fs::copy(&sample, &file).unwrap();
        std::fs::write(dir.path().join("bracket.sc.bak"), b"the user's own backup").unwrap();
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let stamp = SolidCraftStamp::new(cli.clone(), vec!["sc".into()]);
        stamp.write(&file, KEY, "0123456789abcdef0123456789abcdef").unwrap();
        let after = std::fs::read(&file).unwrap();
        assert_eq!(stamp.read(&after, KEY), StampRead::Stamped("0123456789abcdef0123456789abcdef".into()));
        assert_eq!(std::fs::read(dir.path().join("bracket.sc.bak")).unwrap(), b"the user's own backup");
        let plain_dir = tempfile::tempdir().unwrap();
        let plain = plain_dir.path().join("bracket.sc");
        std::fs::copy(&sample, &plain).unwrap();
        let empty = plain_dir.path().join("empty.json");
        std::fs::write(&empty, b"{\"commands\": []}").unwrap();
        let status = std::process::Command::new(&cli)
            .arg("run")
            .arg(&empty)
            .arg("--in")
            .arg(&plain)
            .arg("--save")
            .arg(&plain)
            .arg("--quiet")
            .arg("--allow-errors")
            .status()
            .unwrap();
        assert!(status.success(), "a plain save by {}: {status}", cli.display());
        let plain_bytes = std::fs::read(&plain).unwrap();
        assert_eq!(stamp.read(&plain_bytes, KEY), StampRead::NotStamped);
        let mut before: Value = serde_json::from_slice(&document_json(&plain_bytes).unwrap()).unwrap();
        let mut now: Value = serde_json::from_slice(&document_json(&after).unwrap()).unwrap();
        before.as_object_mut().unwrap().remove("metadata");
        now.as_object_mut().unwrap().remove("metadata");
        assert_eq!(before, now, "only the metadata changed, against a plain save by the same solidcraft-cli");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "no leftovers: {names:?}");
    }

    /// A design that the installed SolidCraft rebuilds differently (`PDM_TEST_SC_REBUILT_DESIGN`) is
    /// not written: neither the stamp nor a property. The design stays as it was, and the user's
    /// `.bak` is kept. Only with `PDM_LIVE_SOLIDCRAFT=1`.
    #[test]
    fn live_a_design_that_solidcraft_rebuilt_differently_is_left_as_it_was() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(sample) = std::env::var_os("PDM_TEST_SC_REBUILT_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_REBUILT_DESIGN to a design that the installed solidcraft-cli rebuilds differently");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rebuilt.sc");
        std::fs::copy(&sample, &file).unwrap();
        std::fs::write(dir.path().join("rebuilt.sc.bak"), b"the user's own backup").unwrap();
        let before = std::fs::read(&file).unwrap();

        let stamp = SolidCraftStamp::new(cli.clone(), vec!["sc".into()]);
        let err = stamp.write(&file, KEY, "0123456789abcdef0123456789abcdef").unwrap_err();
        assert!(err.contains("rebuilt"), "{err}");
        assert!(err.contains("did not write its design id"), "{err}");
        assert!(err.contains("SolidCraft said:"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "the design is as it was");
        assert_eq!(std::fs::read(dir.path().join("rebuilt.sc.bak")).unwrap(), b"the user's own backup");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "no leftovers: {names:?}");

        use crate::props::SolidCraftProperties;
        use pdm_agent_core::props::DesignProperties;
        let props = SolidCraftProperties::new(cli, vec!["sc".into()]);
        let values: BTreeMap<String, String> = [("material".to_string(), "Oak".to_string())].into_iter().collect();
        let err = props.write(&file, &values, None).unwrap_err();
        assert!(err.contains("rebuilt"), "{err}");
        assert!(err.contains("did not write the design properties"), "{err}");
        assert!(err.contains("SolidCraft said:"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "the design is as it was");
        assert_eq!(std::fs::read(dir.path().join("rebuilt.sc.bak")).unwrap(), b"the user's own backup");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "no leftovers: {names:?}");
    }

    /// A design with a sketch and no body (`PDM_TEST_SC_REBUILT_SKETCH_DESIGN`) that the installed
    /// SolidCraft rebuilds differently. Its report has no list, so the warning on stderr alone must
    /// stop the stamp write. The design stays as it was, and the user's `.bak` is kept. Only with
    /// `PDM_LIVE_SOLIDCRAFT=1`.
    #[test]
    fn live_a_sketch_that_solidcraft_moved_in_a_design_with_no_body_is_left_as_it_was() {
        if std::env::var("PDM_LIVE_SOLIDCRAFT").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_LIVE_SOLIDCRAFT=1 to run the installed solidcraft-cli");
            return;
        }
        let Some(sample) = std::env::var_os("PDM_TEST_SC_REBUILT_SKETCH_DESIGN").map(PathBuf::from).filter(|p| p.is_file()) else {
            eprintln!("skipped: set PDM_TEST_SC_REBUILT_SKETCH_DESIGN to a design with a sketch and no body that the installed solidcraft-cli rebuilds differently");
            return;
        };
        let cli = std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sketch.sc");
        std::fs::copy(&sample, &file).unwrap();
        std::fs::write(dir.path().join("sketch.sc.bak"), b"the user's own backup").unwrap();
        let before = std::fs::read(&file).unwrap();

        let stamp = SolidCraftStamp::new(cli, vec!["sc".into()]);
        let err = stamp.write(&file, KEY, "0123456789abcdef0123456789abcdef").unwrap_err();
        assert!(err.contains("rebuilt"), "{err}");
        assert!(err.contains("did not write its design id"), "{err}");
        assert!(err.contains("SolidCraft said:"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "the design is as it was");
        assert_eq!(std::fs::read(dir.path().join("sketch.sc.bak")).unwrap(), b"the user's own backup");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 2, "no leftovers: {names:?}");
    }
}
