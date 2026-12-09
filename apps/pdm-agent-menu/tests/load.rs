#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Loads the built pdm_menu.dll the way Explorer does, and checks that a loaded copy is locked.

use std::ffi::c_void;
use std::iter::once;
use std::path::PathBuf;

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, FreeLibrary, HMODULE, S_FALSE, S_OK};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, IClassFactory};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Shell::IExplorerCommand;
use windows_core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, s};

type GetClassObjectFn = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadFn = unsafe extern "system" fn() -> HRESULT;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(once(0)).collect()
}

/// The newest pdm_menu.dll beside the test, in the profile folder, or in a cargo build folder
/// (build/pdm-agent-menu/<hash>/out, the layout of cargo 1.100).
fn built_dll() -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable path");
    let deps = exe.parent().expect("the deps folder");
    let profile = deps.parent().expect("the profile folder");
    let mut candidates = vec![profile.join("pdm_menu.dll"), deps.join("pdm_menu.dll")];
    for ancestor in exe.ancestors() {
        if let Ok(entries) = std::fs::read_dir(ancestor.join("build").join("pdm-agent-menu")) {
            for entry in entries.flatten() {
                candidates.push(entry.path().join("out").join("pdm_menu.dll"));
            }
        }
    }
    let newest = candidates
        .into_iter()
        .filter_map(|p| p.metadata().and_then(|m| m.modified()).ok().map(|t| (t, p)))
        .max_by_key(|(t, _)| *t);
    match newest {
        Some((_, path)) => path,
        None => panic!("pdm_menu.dll not found; build it first with cargo build -p pdm-agent-menu"),
    }
}

#[test]
fn the_dll_exports_its_class_and_refuses_others() {
    // SAFETY: the first COM call on this test thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().unwrap();
    let dll = wide(&built_dll().to_string_lossy());
    // SAFETY: dll is a NUL-terminated wide string that lives across the call.
    let module = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) }.expect("LoadLibraryW");

    // SAFETY: the export names are fixed; each pointer is transmuted to its documented signature.
    let get_class: GetClassObjectFn = unsafe {
        let p = GetProcAddress(module, s!("DllGetClassObject")).expect("DllGetClassObject is exported");
        std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClassObjectFn>(p)
    };
    // SAFETY: as above, for DllCanUnloadNow.
    let can_unload: CanUnloadFn = unsafe {
        let p = GetProcAddress(module, s!("DllCanUnloadNow")).expect("DllCanUnloadNow is exported");
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnloadFn>(p)
    };

    // SAFETY: no pointers are passed to DllCanUnloadNow.
    assert_eq!(unsafe { can_unload() }, S_FALSE);

    let clsid = GUID::from_u128(pdm_agent_menu_rule::contract::CLSID);
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: raw is a valid out-pointer for the call.
    let hr = unsafe { get_class(&clsid, &IClassFactory::IID, &mut raw) };
    assert_eq!(hr, S_OK, "DllGetClassObject for the menu class");
    // SAFETY: on S_OK the DLL returned an owned IClassFactory reference.
    let factory: IClassFactory = unsafe { IClassFactory::from_raw(raw) };
    // SAFETY: no outer object is passed; the DLL creates the instance.
    let cmd: IExplorerCommand = unsafe { factory.CreateInstance::<Option<&IUnknown>, IExplorerCommand>(None) }
        .expect("CreateInstance gives an IExplorerCommand");
    drop(cmd);
    drop(factory);

    let other = GUID::from_u128(0x00000000_0000_0000_0000_000000000001);
    let mut other_raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: other_raw is a valid out-pointer for the call.
    let hr_other = unsafe { get_class(&other, &IClassFactory::IID, &mut other_raw) };
    assert_eq!(hr_other, CLASS_E_CLASSNOTAVAILABLE);

    // SAFETY: the apartment opened above is closed once.
    unsafe { CoUninitialize() };
}

#[test]
fn a_loaded_copy_of_the_dll_is_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("pdm-menu-test.dll");
    std::fs::copy(built_dll(), &copy).unwrap();

    let text = wide(&copy.to_string_lossy());
    // SAFETY: text is a NUL-terminated wide string that lives across the call.
    let module: HMODULE = unsafe { LoadLibraryW(PCWSTR(text.as_ptr())) }.expect("LoadLibraryW of the copy");

    let first = std::fs::remove_file(&copy);
    let still_there = copy.exists();
    // SAFETY: module came from LoadLibraryW above and is freed once.
    unsafe { FreeLibrary(module) }.unwrap();
    let second = std::fs::remove_file(&copy);

    println!("remove while loaded: {first:?}");
    println!("file exists after the first remove: {still_there}");
    println!("remove after FreeLibrary: {second:?}");

    assert!(first.is_err(), "a loaded DLL must not be deleted");
    assert!(still_there, "the file must still exist after the refused delete");
    assert!(second.is_ok(), "the file must be deletable after FreeLibrary");
}
