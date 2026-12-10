//! The COM layer of the menu handler (Windows only). It reads the registry and the shell items,
//! then asks `plan` what to answer. It writes one log line for each decision when the menu key
//! names a log file.

use crate::plan::{self, Answer, Contract};
use pdm_agent_menu_rule::cache::StateCache;
use pdm_agent_menu_rule::{Item, contract};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::iter::once;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_NOTIMPL, E_POINTER, E_UNEXPECTED,
    HMODULE, S_FALSE,
};
use windows::Win32::System::Com::Urlmon::E_PENDING;
use windows::Win32::System::Com::{CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_DWORD, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::Win32::System::Threading::{CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW};
use windows::Win32::UI::Shell::{
    ECF_DEFAULT, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand, IExplorerCommand, IExplorerCommand_Impl,
    IInitializeCommand, IInitializeCommand_Impl, IShellItem, IShellItemArray, SHStrDupW, SIGDN_FILESYSPATH,
};
use windows_core::{BOOL, GUID, HRESULT, Interface, PCWSTR, PWSTR, Ref, Result as WinResult};

/// The class id of this handler.
const CLSID_MENU: GUID = GUID::from_u128(contract::CLSID);
/// A log file larger than this is emptied before the next line.
const LOG_LIMIT: u64 = 1024 * 1024;

/// The state cache for the whole DLL. Explorer makes two handler instances for each menu opening.
static CACHE: StateCache = StateCache::new();

/// Anchor function: its address locates this DLL.
fn anchor() {}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(once(0)).collect()
}

fn item_key(menu_key: &str, verb: &str) -> String {
    format!(r"{menu_key}\shell\{verb}")
}

/// Reads a REG_SZ value of the HKCU key `subkey`. An empty `name` reads the default value.
/// Any error gives None.
fn read_string(subkey: &str, name: &str) -> Option<String> {
    let sub = wide(subkey);
    let value = wide(name);
    let mut bytes: u32 = 0;
    // SAFETY: both strings are NUL-terminated and live across the call. The size query passes no buffer.
    let first = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes as *mut u32),
        )
    };
    if first.is_err() {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize) / 2 + 1];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: buf holds size bytes, and RegGetValueW writes at most size bytes into it.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut size as *mut u32),
        )
    };
    if status.is_err() {
        return None;
    }
    let used = buf.get(..(size as usize) / 2)?;
    let end = used.iter().position(|&c| c == 0).unwrap_or(used.len());
    Some(String::from_utf16_lossy(used.get(..end)?))
}

/// Reads a REG_DWORD value of the HKCU key `subkey`. Any error gives None.
fn read_dword(subkey: &str, name: &str) -> Option<u32> {
    let sub = wide(subkey);
    let value = wide(name);
    let mut data: u32 = 0;
    let mut size: u32 = 4;
    // SAFETY: both strings are NUL-terminated; data and size are valid for the call.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_DWORD,
            None,
            Some((&mut data as *mut u32).cast::<c_void>()),
            Some(&mut size as *mut u32),
        )
    };
    if status.is_err() { None } else { Some(data) }
}

/// The values that the agent wrote on the menu key.
fn read_contract(menu_key: &str) -> Contract {
    Contract {
        version: read_dword(menu_key, contract::VALUE_CONTRACT),
        root: read_string(menu_key, contract::VALUE_ROOT),
        design_types: read_string(menu_key, contract::VALUE_DESIGN_TYPES),
        job_types: read_string(menu_key, contract::VALUE_JOB_TYPES),
    }
}

/// Returns the full path of the module at `h`, or of the EXE when `h` is None.
fn module_path(h: Option<HMODULE>) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: buf is a live, writable buffer and its length is passed as its size.
    let n = unsafe { GetModuleFileNameW(h, &mut buf) } as usize;
    buf.get(..n).map(String::from_utf16_lossy)
}

fn exe_file_name() -> String {
    module_path(None)
        .and_then(|p| p.rsplit('\\').next().map(str::to_owned))
        .unwrap_or_else(|| "<unknown>".to_owned())
}

fn this_dll_path() -> String {
    let mut h = HMODULE(null_mut());
    let f: fn() = anchor;
    let addr = PCWSTR(f as *const () as *const u16);
    // SAFETY: the address is inside this DLL, and the flags keep the refcount unchanged.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr,
            &mut h,
        )
    };
    match found {
        Ok(()) => module_path(Some(h)).unwrap_or_else(|| "<unknown>".to_owned()),
        Err(_) => "<unknown>".to_owned(),
    }
}

fn utc_stamp() -> String {
    // SAFETY: GetSystemTime has no preconditions.
    let t = unsafe { GetSystemTime() };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Appends one line to the log named by the menu key. Ignores every error and never panics.
fn log(menu_key: &str, line: &str) {
    let _ = catch_unwind(AssertUnwindSafe(|| log_inner(menu_key, line)));
}

fn log_inner(menu_key: &str, line: &str) -> Option<()> {
    let path = PathBuf::from(read_string(menu_key, contract::VALUE_LOG).filter(|p| !p.is_empty())?);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        std::fs::File::create(&path).ok()?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path).ok()?;
    let text = format!(
        "{} pid={} proc={} dll={} {}\r\n",
        utc_stamp(),
        std::process::id(),
        exe_file_name(),
        this_dll_path(),
        line
    );
    file.write_all(text.as_bytes()).ok()
}

/// Runs a trait method body. A panic becomes E_UNEXPECTED and a log line in the menu key.
fn guarded<T>(method: &str, body: impl FnOnce() -> WinResult<T>) -> WinResult<T> {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(result) => result,
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| log(contract::MENU_KEY_PATH, &format!("panic in {method}"))));
            Err(E_UNEXPECTED.into())
        }
    }
}

/// The file system path of each item, in order. None: an item with no file system path.
/// A null array gives an empty list.
fn item_paths(items: Option<&IShellItemArray>) -> Vec<Option<PathBuf>> {
    let Some(items) = items else {
        return Vec::new();
    };
    // SAFETY: items is a valid COM interface pointer for the duration of this call.
    let count = unsafe { items.GetCount() }.unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..count {
        // SAFETY: i is below the count reported by the array.
        let path = unsafe { items.GetItemAt(i) }.ok().and_then(|item| display_path(&item));
        out.push(path);
    }
    out
}

fn display_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: item is a valid IShellItem. The returned string is freed below.
    let p = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
    // SAFETY: p is a NUL-terminated string from GetDisplayName.
    let text = unsafe { p.to_string() }.ok();
    // SAFETY: p came from GetDisplayName, so CoTaskMemFree owns it.
    unsafe { CoTaskMemFree(Some(p.0 as *const c_void)) };
    text.map(PathBuf::from)
}

/// The first path for the log, or "-".
fn first_path(paths: &[Option<PathBuf>]) -> String {
    paths
        .first()
        .and_then(|p| p.as_ref())
        .map_or_else(|| "-".to_owned(), |p| p.to_string_lossy().into_owned())
}

/// Starts one process with this command line and does not wait for it. True when it started.
fn start_process(line: &str) -> bool {
    let mut command = wide(line);
    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: command is a mutable, NUL-terminated copy that lives across the call. startup and info
    // are valid for the call. No application name, directory or environment is given.
    let created = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    };
    if created.is_err() {
        return false;
    }
    // SAFETY: the handles were returned by CreateProcessW and are closed once here.
    unsafe {
        let _ = CloseHandle(info.hProcess);
        let _ = CloseHandle(info.hThread);
    }
    true
}

/// One menu item of the PDM submenu, for one menu key.
#[windows_core::implement(IExplorerCommand, IInitializeCommand)]
pub(crate) struct Handler {
    /// The menu key under HKCU: contract::MENU_KEY_PATH in Explorer, a test key in tests.
    menu_key: String,
    /// The verb key name from Initialize, for example "01-add".
    verb: OnceLock<String>,
}

/// A handler for the menu key `menu_key`, before Initialize.
pub(crate) fn new_handler(menu_key: &str) -> IExplorerCommand {
    Handler { menu_key: menu_key.to_owned(), verb: OnceLock::new() }.into()
}

impl IExplorerCommand_Impl for Handler_Impl {
    fn GetTitle(&self, _psiitemarray: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        guarded("GetTitle", || {
            let verb = match self.verb.get() {
                Some(v) => v.clone(),
                None => return Err(E_FAIL.into()),
            };
            let label = read_string(&item_key(&self.menu_key, &verb), contract::VALUE_LABEL)
                .or_else(|| Item::from_key(&verb).map(|i| i.label().to_owned()));
            let Some(label) = label else {
                return Err(E_FAIL.into());
            };
            let text = wide(&label);
            // SAFETY: text is NUL-terminated and lives across the call. SHStrDupW copies it.
            unsafe { SHStrDupW(PCWSTR(text.as_ptr())) }
        })
    }

    fn GetIcon(&self, _psiitemarray: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        guarded("GetIcon", || Err(E_NOTIMPL.into()))
    }

    fn GetToolTip(&self, _psiitemarray: Ref<IShellItemArray>) -> WinResult<PWSTR> {
        guarded("GetToolTip", || Err(E_NOTIMPL.into()))
    }

    fn GetCanonicalName(&self) -> WinResult<GUID> {
        guarded("GetCanonicalName", || match self.verb.get().and_then(|v| Item::from_key(v)) {
            Some(item) => Ok(GUID::from_u128(contract::canonical_name(item))),
            None => Err(E_NOTIMPL.into()),
        })
    }

    fn GetState(&self, psiitemarray: Ref<IShellItemArray>, foktobeslow: BOOL) -> WinResult<u32> {
        guarded("GetState", || {
            let paths = item_paths(psiitemarray.as_ref());
            let verb = self.verb.get().cloned();
            let (answer, why) = plan::answer(
                verb.as_deref(),
                &read_contract(&self.menu_key),
                &paths,
                &CACHE,
                foktobeslow.as_bool(),
            );
            let slow = if foktobeslow.as_bool() { 1 } else { 0 };
            let shown = match answer {
                Answer::Show => "show",
                Answer::Hide => "hide",
                Answer::Pending => "pending",
            };
            log(
                &self.menu_key,
                &format!(
                    "GetState verb={} count={} slow={slow} answer={shown} why={why} first={}",
                    verb.as_deref().unwrap_or("-"),
                    paths.len(),
                    first_path(&paths)
                ),
            );
            match answer {
                Answer::Show => Ok(ECS_ENABLED.0 as u32),
                Answer::Hide => Ok(ECS_HIDDEN.0 as u32),
                Answer::Pending => Err(E_PENDING.into()),
            }
        })
    }

    fn Invoke(&self, psiitemarray: Ref<IShellItemArray>, _pbc: Ref<IBindCtx>) -> WinResult<()> {
        guarded("Invoke", || {
            let paths = item_paths(psiitemarray.as_ref());
            let count = paths.len();
            let Some(verb) = self.verb.get().cloned() else {
                log(&self.menu_key, &format!("Invoke verb=- count={count} no-verb"));
                return Err(E_FAIL.into());
            };
            let command_key = format!(r"{}\command", item_key(&self.menu_key, &verb));
            let Some(template) = read_string(&command_key, "") else {
                log(&self.menu_key, &format!("Invoke verb={verb} no-command"));
                return Err(E_FAIL.into());
            };
            let mut started = 0usize;
            let mut failed = 0usize;
            for path in &paths {
                let line = path.as_ref().and_then(|p| plan::command_line(&template, &p.to_string_lossy()));
                match line {
                    Some(line) if start_process(&line) => started += 1,
                    _ => failed += 1,
                }
            }
            log(
                &self.menu_key,
                &format!(
                    "Invoke verb={verb} count={count} started={started} failed={failed} first={}",
                    first_path(&paths)
                ),
            );
            Ok(())
        })
    }

    fn GetFlags(&self) -> WinResult<u32> {
        guarded("GetFlags", || {
            let flags = match self.verb.get() {
                Some(verb) => read_dword(&item_key(&self.menu_key, verb), contract::VALUE_FLAGS),
                None => None,
            };
            Ok(flags.unwrap_or(ECF_DEFAULT.0 as u32))
        })
    }

    fn EnumSubCommands(&self) -> WinResult<IEnumExplorerCommand> {
        guarded("EnumSubCommands", || Err(E_NOTIMPL.into()))
    }
}

impl IInitializeCommand_Impl for Handler_Impl {
    fn Initialize(&self, pszcommandname: &PCWSTR, _ppb: Ref<IPropertyBag>) -> WinResult<()> {
        guarded("Initialize", || {
            if pszcommandname.0.is_null() {
                return Ok(());
            }
            // SAFETY: the caller passes a NUL-terminated wide string when it is not null.
            if let Ok(name) = unsafe { pszcommandname.to_string() } {
                let _ = self.verb.set(name);
            }
            Ok(())
        })
    }
}

#[windows_core::implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<windows_core::IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> WinResult<()> {
        guarded("CreateInstance", || {
            if ppvobject.is_null() || riid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: ppvobject was checked for null above.
            unsafe { *ppvobject = null_mut() };
            if !punkouter.is_null() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let unk: IExplorerCommand = new_handler(contract::MENU_KEY_PATH);
            // SAFETY: riid and ppvobject were checked for null above.
            let hr = unsafe { Interface::query(&unk, riid, ppvobject) };
            hr.ok()
        })
    }

    fn LockServer(&self, _flock: BOOL) -> WinResult<()> {
        guarded("LockServer", || Ok(()))
    }
}

/// Returns the class object for the menu class id.
///
/// # Safety
/// The caller passes pointers that are either null or valid for the access each one needs.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if ppv.is_null() || riid.is_null() {
            return E_POINTER;
        }
        // SAFETY: ppv was checked for null above.
        unsafe { *ppv = null_mut() };
        // SAFETY: rclsid is read only when it is not null.
        if rclsid.is_null() || unsafe { *rclsid } != CLSID_MENU {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let f: IClassFactory = Factory.into();
        // SAFETY: riid and ppv were checked for null above.
        unsafe { Interface::query(&f, riid, ppv) }
    }));
    match outcome {
        Ok(hr) => hr,
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| log(contract::MENU_KEY_PATH, "panic in DllGetClassObject")));
            E_UNEXPECTED
        }
    }
}

/// Always answers S_FALSE, so the DLL stays loaded. The state cache lives in the DLL.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    match catch_unwind(|| S_FALSE) {
        Ok(hr) => hr,
        Err(_) => E_UNEXPECTED,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use pdm_agent_core::paths::ProjectPath;
    use pdm_agent_core::store::{LocalFile, STATE_FORMAT, State};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Registry::{
        HKEY, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{SHCreateShellItemArrayFromIDLists, SHParseDisplayName};

    /// Creates (or opens) a key under HKCU and returns its handle. The caller closes it.
    fn create_key(subkey: &str) -> HKEY {
        let sub = wide(subkey);
        let mut key = HKEY(null_mut());
        // SAFETY: sub is NUL-terminated and key receives the handle.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(sub.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
        };
        assert!(status.is_ok(), "RegCreateKeyExW {subkey}: {status:?}");
        key
    }

    fn close(key: HKEY) {
        // SAFETY: key came from create_key and is closed once.
        let _ = unsafe { RegCloseKey(key) };
    }

    fn set_string(key: HKEY, name: &str, value: &str) {
        let name_w = wide(name);
        let bytes: Vec<u8> = wide(value).iter().flat_map(|u| u.to_le_bytes()).collect();
        // SAFETY: name_w is NUL-terminated and bytes holds the UTF-16 data with its NUL.
        let status = unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_SZ, Some(bytes.as_slice())) };
        assert!(status.is_ok(), "RegSetValueExW {name}: {status:?}");
    }

    fn set_dword(key: HKEY, name: &str, value: u32) {
        let name_w = wide(name);
        let bytes = value.to_le_bytes();
        // SAFETY: name_w is NUL-terminated and bytes holds the 4 data bytes.
        let status =
            unsafe { RegSetValueExW(key, PCWSTR(name_w.as_ptr()), None, REG_DWORD, Some(bytes.as_slice())) };
        assert!(status.is_ok(), "RegSetValueExW {name}: {status:?}");
    }

    /// An IShellItemArray of the file system paths, built from PIDLs as the harness does.
    fn array_of(paths: &[PathBuf]) -> IShellItemArray {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        for path in paths {
            let text = wide(&path.to_string_lossy());
            let mut pidl = null_mut();
            // SAFETY: text is NUL-terminated; pidl receives an allocated PIDL.
            unsafe { SHParseDisplayName(PCWSTR(text.as_ptr()), None::<&IBindCtx>, &mut pidl, 0, None) }.unwrap();
            pidls.push(pidl);
        }
        let consts: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const ITEMIDLIST).collect();
        // SAFETY: each entry is a PIDL from SHParseDisplayName.
        let array = unsafe { SHCreateShellItemArrayFromIDLists(&consts) }.unwrap();
        for p in pidls {
            // SAFETY: each PIDL was allocated by SHParseDisplayName and is freed once here.
            unsafe { CoTaskMemFree(Some(p as *const c_void)) };
        }
        array
    }

    #[test]
    fn the_handler_reads_its_key_and_starts_one_process_for_each_file() {
        // SAFETY: the first COM call on this test thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut state = State { format: STATE_FORMAT, files: Default::default(), account: None };
        state.put(LocalFile {
            path: ProjectPath::new("Folder/Bracket.sc").unwrap(),
            item: "it-bracket".into(),
            version: "v-1".into(),
            number: 1,
            sha256: "0".repeat(64),
            checked_out: false,
            design: Default::default(),
            properties: Default::default(),
        });
        state.save(root).unwrap();
        for rel in ["Folder/Bracket.sc", "Folder/New.sc", "With Space/a b.sc", "With Space/c.sc"] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
        }
        let out = root.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let log_path = root.join("menu.log");

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = format!(r"Software\pdm-agent-tests\menu-{}-{nanos}", std::process::id());
        let menu_key = format!(r"{base}\PdmAgent");
        let root_text = root.to_string_lossy().into_owned();
        let out_text = out.to_string_lossy().into_owned();
        let log_text_path = log_path.to_string_lossy().into_owned();
        let sysroot = std::env::var("SystemRoot").unwrap();
        let command = format!(r#""{sysroot}\System32\cmd.exe" /d /c copy /y "%1" "{out_text}""#);

        let menu = create_key(&menu_key);
        set_dword(menu, contract::VALUE_CONTRACT, 1);
        set_string(menu, contract::VALUE_ROOT, &root_text);
        set_string(menu, contract::VALUE_DESIGN_TYPES, "sc");
        set_string(menu, contract::VALUE_JOB_TYPES, "camproj");
        set_string(menu, contract::VALUE_LOG, &log_text_path);
        let add = create_key(&format!(r"{menu_key}\shell\01-add"));
        set_string(add, contract::VALUE_LABEL, "Add (test)");
        let add_command = create_key(&format!(r"{menu_key}\shell\01-add\command"));
        set_string(add_command, "", &command);
        let cam_push = create_key(&format!(r"{menu_key}\shell\07-cam-push"));
        set_dword(cam_push, contract::VALUE_FLAGS, 0x20);
        for key in [menu, add, add_command, cam_push] {
            close(key);
        }

        let cmd = new_handler(&menu_key);
        let init: IInitializeCommand = cmd.cast::<IInitializeCommand>().unwrap();
        // SAFETY: the literal is a valid wide string; the bag is null.
        unsafe { init.Initialize(windows_core::w!("01-add"), None::<&IPropertyBag>) }.unwrap();

        let bracket = array_of(&[root.join("Folder").join("Bracket.sc")]);
        let new_file = array_of(&[root.join("Folder").join("New.sc")]);
        // SAFETY: each array is a valid COM object built above.
        let title = unsafe { cmd.GetTitle(&bracket) }.unwrap();
        // SAFETY: title is a NUL-terminated string returned by the handler.
        let title_text = unsafe { title.to_string() }.unwrap();
        // SAFETY: title was allocated by the handler and is freed once here.
        unsafe { CoTaskMemFree(Some(title.0 as *const c_void)) };
        assert_eq!(title_text, "Add (test)");
        // SAFETY: as above.
        assert_eq!(unsafe { cmd.GetState(&bracket, true) }.unwrap(), 2, "Bracket.sc is checked in: Add hides");
        // SAFETY: as above.
        assert_eq!(unsafe { cmd.GetState(&new_file, true) }.unwrap(), 0, "New.sc is not in the state: Add shows");
        // SAFETY: as above.
        assert_eq!(
            unsafe { cmd.GetCanonicalName() }.unwrap(),
            GUID::from_u128(contract::canonical_name(Item::Add))
        );

        let cam = new_handler(&menu_key);
        let cam_init: IInitializeCommand = cam.cast::<IInitializeCommand>().unwrap();
        // SAFETY: the literal is a valid wide string; the bag is null.
        unsafe { cam_init.Initialize(windows_core::w!("07-cam-push"), None::<&IPropertyBag>) }.unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { cam.GetFlags() }.unwrap(), 0x20);

        let pair = array_of(&[root.join("With Space").join("a b.sc"), root.join("With Space").join("c.sc")]);
        // SAFETY: the array is valid and no bind context is passed.
        unsafe { cmd.Invoke(&pair, None::<&IBindCtx>) }.unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !(out.join("a b.sc").exists() && out.join("c.sc").exists()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(out.join("a b.sc").exists(), "a b.sc was not copied");
        assert!(out.join("c.sc").exists(), "c.sc was not copied");

        let log_text = std::fs::read_to_string(&log_path).unwrap();
        assert!(log_text.contains("GetState verb=01-add"), "{log_text}");
        assert!(log_text.contains("Invoke verb=01-add count=2 started=2 failed=0"), "{log_text}");

        drop(init);
        drop(cam_init);
        drop(cmd);
        drop(cam);
        drop(bracket);
        drop(new_file);
        drop(pair);

        assert!(base.starts_with(r"Software\pdm-agent-tests\"));
        let base_w = wide(&base);
        // SAFETY: base starts with the test prefix, so only the test key tree is deleted.
        let deleted = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(base_w.as_ptr())) };
        assert!(deleted.is_ok(), "RegDeleteTreeW: {deleted:?}");
        let mut probe = HKEY(null_mut());
        // SAFETY: base_w is NUL-terminated; probe receives a handle only when the key exists.
        let opened = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(base_w.as_ptr()), None, KEY_READ, &mut probe) };
        assert!(opened.is_err(), "the test key is still there");
        // SAFETY: the first COM call's apartment is closed once, after every COM object is dropped.
        unsafe { CoUninitialize() };
    }
}
