//! The copy of the menu DLL that Explorer loads, and the check that it loads.

use std::path::{Path, PathBuf};

/// The DLL that the build puts beside pdm-agent.exe.
pub const DLL_NAME: &str = "pdm_menu.dll";
/// The folder under the agent's data folder for the copies and the DLL's log.
pub const MENU_DIR: &str = "menu";
/// The DLL's log file in MENU_DIR.
pub const LOG_NAME: &str = "menu.log";

/// The start of each copy's file name.
const COPY_PREFIX: &str = "pdm-menu-";
/// The end of each copy's file name.
const COPY_SUFFIX: &str = ".dll";
/// The part of a temporary copy's name before its process id.
const TEMP_MARK: &str = ".dll.tmp-";

/// `<exe folder>\pdm_menu.dll`. Err when this program's folder is not known.
pub fn source() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    exe.parent().map(|d| d.join(DLL_NAME)).ok_or_else(|| format!("{} has no folder", exe.display()))
}

/// Copy `source` to `<data_dir>\menu\pdm-menu-<first 16 hex digits of its SHA-256>.dll` and return that path.
pub fn place(source: &Path, data_dir: &Path) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(format!("{} isn't there", source.display()));
    }
    let (digest, _) = pdm_agent_core::hash::sha256_file(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let short = digest.get(..16).ok_or_else(|| format!("{} has a short SHA-256", source.display()))?;
    let dir = data_dir.join(MENU_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let target = dir.join(format!("{COPY_PREFIX}{short}{COPY_SUFFIX}"));
    if target.exists() {
        let (have, _) = pdm_agent_core::hash::sha256_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        // Explorer may hold this copy open, so an equal copy is kept as it is.
        if have == digest {
            return Ok(target);
        }
        std::fs::remove_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    let temp = dir.join(format!("{COPY_PREFIX}{short}{TEMP_MARK}{}", std::process::id()));
    if let Err(e) = std::fs::copy(source, &temp) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{}: {e}", temp.display()));
    }
    if let Err(e) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{}: {e}", target.display()));
    }
    Ok(target)
}

/// Load the copy in this process, the way Explorer loads it, ask it for its class, then free it.
#[cfg(windows)]
pub fn verify(dll: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW};

    let wide: Vec<u16> = dll.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated and lives across the call. No file handle is passed.
    let module: HMODULE = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module.is_null() {
        return Err(format!("{} didn't load: {}", dll.display(), std::io::Error::last_os_error()));
    }
    let result = call_class_object(module, dll);
    // SAFETY: module came from LoadLibraryExW above and is freed once, after the object is released.
    unsafe { FreeLibrary(module) };
    result
}

/// Off Windows there is no menu DLL to check.
#[cfg(not(windows))]
pub fn verify(_dll: &Path) -> Result<(), String> {
    Err("the state menu is for Windows only".into())
}

/// The signature of `DllGetClassObject`.
#[cfg(windows)]
type GetClassObjectFn = unsafe extern "system" fn(
    *const windows_sys::core::GUID,
    *const windows_sys::core::GUID,
    *mut *mut std::ffi::c_void,
) -> i32;

/// Ask a loaded DLL for the menu class, then release the object it gives back.
#[cfg(windows)]
fn call_class_object(module: windows_sys::Win32::Foundation::HMODULE, dll: &Path) -> Result<(), String> {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use windows::core::{IUnknown, Interface};
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    use windows_sys::core::GUID;

    // SAFETY: the name is NUL-terminated and lives across the call.
    let proc = unsafe { GetProcAddress(module, c"DllGetClassObject".as_ptr().cast()) };
    let Some(proc) = proc else {
        return Err(format!("{} has no DllGetClassObject", dll.display()));
    };
    // SAFETY: DllGetClassObject has this signature in COM, and the export was found above.
    let get_class = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObjectFn>(proc) };
    let clsid = GUID::from_u128(pdm_agent_menu_rule::contract::CLSID);
    let iunknown = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
    let called = catch_unwind(AssertUnwindSafe(|| {
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: the out pointer is valid for the call, and the GUIDs live across it.
        let hr = unsafe { get_class(&clsid, &iunknown, &mut raw) };
        (hr, raw)
    }));
    let (hr, raw) = called.map_err(|_| format!("{} panicked in DllGetClassObject", dll.display()))?;
    if hr != 0 || raw.is_null() {
        return Err(format!("{} refused the menu class: {hr:#010X}", dll.display()));
    }
    let released = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: on S_OK the DLL gave one owned reference. Dropping the IUnknown releases it.
        drop(unsafe { IUnknown::from_raw(raw) });
    }));
    released.map_err(|_| format!("{} panicked when the menu object was released", dll.display()))
}

/// Delete the files `pdm-menu-*.dll` in `<data_dir>\menu`, except `keep`. Returns (deleted, not deleted).
pub fn prune(data_dir: &Path, keep: Option<&Path>) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(data_dir.join(MENU_DIR)) else {
        return (0, 0);
    };
    let (mut deleted, mut not_deleted) = (0, 0);
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_copy = name.starts_with(COPY_PREFIX) && (name.ends_with(COPY_SUFFIX) || name.contains(TEMP_MARK));
        if !is_copy || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if keep.is_some_and(|k| pdm_agent_core::paths::same_file(&path, k)) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(_) => not_deleted += 1,
        }
    }
    (deleted, not_deleted)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// `pdm-menu-<16 hex digits>.dll`
    fn is_copy_name(p: &Path) -> bool {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let hex = name.strip_prefix("pdm-menu-").and_then(|r| r.strip_suffix(".dll")).unwrap_or("");
        hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    }

    #[test]
    fn place_copies_the_file_and_names_it_by_its_hash() {
        let src_dir = temp();
        let data = temp();
        let src = write(src_dir.path(), "pdm_menu.dll", b"first build");
        let copy = place(&src, data.path()).unwrap();
        assert_eq!(copy.parent().unwrap(), data.path().join(MENU_DIR));
        assert!(is_copy_name(&copy), "{}", copy.display());
        assert_eq!(std::fs::read(&copy).unwrap(), b"first build");
        assert_eq!(place(&src, data.path()).unwrap(), copy);
        let other = write(src_dir.path(), "other.dll", b"second build");
        let other_copy = place(&other, data.path()).unwrap();
        assert_ne!(other_copy, copy);
        assert_eq!(std::fs::read(&other_copy).unwrap(), b"second build");
    }

    #[test]
    fn place_replaces_a_copy_that_has_other_bytes() {
        let src_dir = temp();
        let data = temp();
        let src = write(src_dir.path(), "pdm_menu.dll", b"first build");
        let copy = place(&src, data.path()).unwrap();
        std::fs::write(&copy, b"damaged").unwrap();
        assert_eq!(place(&src, data.path()).unwrap(), copy);
        assert_eq!(std::fs::read(&copy).unwrap(), b"first build");
    }

    #[test]
    fn place_refuses_a_missing_source() {
        let data = temp();
        let err = place(&data.path().join("missing.dll"), data.path()).unwrap_err();
        assert!(err.contains("isn't there"), "{err}");
    }

    #[test]
    fn prune_deletes_only_the_old_copies() {
        let data = temp();
        let dir = data.path().join(MENU_DIR);
        assert_eq!(prune(data.path(), None), (0, 0));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["pdm-menu-aaaa.dll", "pdm-menu-bbbb.dll", "pdm-menu-cccc.dll.tmp-1", "menu.log", "other.dll"] {
            write(&dir, name, b"x");
        }
        let keep = dir.join("pdm-menu-aaaa.dll");
        assert_eq!(prune(data.path(), Some(&keep)), (2, 0));
        assert!(keep.exists());
        assert!(dir.join("menu.log").exists());
        assert!(dir.join("other.dll").exists());
        assert_eq!(prune(data.path(), None), (1, 0));
        assert!(!keep.exists());
        assert!(dir.join("menu.log").exists());
        assert!(dir.join("other.dll").exists());
    }

    #[cfg(windows)]
    #[test]
    fn verify_refuses_what_is_not_the_menu_dll() {
        let dir = temp();
        assert!(verify(&dir.path().join("missing.dll")).is_err());
        let text = write(dir.path(), "x.dll", b"not a dll");
        assert!(verify(&text).is_err());
        let system_root = std::env::var_os("SystemRoot").unwrap();
        let kernel = PathBuf::from(system_root).join(r"System32\kernel32.dll");
        let err = verify(&kernel).unwrap_err();
        assert!(err.contains("DllGetClassObject"), "{err}");
    }

    /// The built pdm_menu.dll, with the same rule as `built_dll()` in apps/pdm-agent-menu/tests/load.rs.
    #[cfg(windows)]
    fn built_dll() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let deps = exe.parent().unwrap();
        let profile = deps.parent().unwrap();
        let mut candidates = vec![profile.join(DLL_NAME), deps.join(DLL_NAME)];
        for ancestor in exe.ancestors() {
            if let Ok(entries) = std::fs::read_dir(ancestor.join("build").join("pdm-agent-menu")) {
                for entry in entries.flatten() {
                    candidates.push(entry.path().join("out").join(DLL_NAME));
                }
            }
        }
        let newest = candidates
            .into_iter()
            .filter_map(|p| p.metadata().and_then(|m| m.modified()).ok().map(|t| (t, p)))
            .max_by_key(|(t, _)| *t);
        match newest {
            Some((_, path)) => path,
            None => panic!("pdm_menu.dll isn't built"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_built_dll_passes_the_check_and_its_copy_can_be_deleted() {
        let data = temp();
        let copy = place(&built_dll(), data.path()).unwrap();
        verify(&copy).unwrap();
        assert_eq!(prune(data.path(), None), (1, 0));
    }
}
