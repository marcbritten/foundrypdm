//! Values and keys under `HKEY_CURRENT_USER`, through `windows-sys` (the Run key for login-start, the
//! Explorer menu). Off Windows every function returns an error.

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn error(what: &str, code: u32) -> String {
        format!("{what}: {}", std::io::Error::from_raw_os_error(code as i32))
    }

    /// Write one value of type `kind` (REG_SZ or REG_DWORD), making its key when it is missing.
    /// An empty `name` writes the key's default value.
    fn write(subkey: &str, name: &str, kind: u32, data: &[u8]) -> Result<(), String> {
        let (k, n) = (wide(subkey), wide(name));
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: NUL-terminated buffers that outlive the calls; the key is closed below.
        unsafe {
            let rc = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                k.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                return Err(error(&format!("opening HKCU\\{subkey}"), rc));
            }
            let rc = RegSetValueExW(key, n.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32);
            RegCloseKey(key);
            if rc != ERROR_SUCCESS {
                return Err(error(&format!("writing {name} in HKCU\\{subkey}"), rc));
            }
        }
        Ok(())
    }

    pub fn set_string(subkey: &str, name: &str, value: &str) -> Result<(), String> {
        let bytes: Vec<u8> = wide(value).iter().flat_map(|u| u.to_le_bytes()).collect();
        write(subkey, name, REG_SZ, &bytes)
    }

    pub fn set_dword(subkey: &str, name: &str, value: u32) -> Result<(), String> {
        write(subkey, name, REG_DWORD, &value.to_le_bytes())
    }

    /// Whether the key is there.
    pub fn key_exists(subkey: &str) -> Result<bool, String> {
        let k = wide(subkey);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: a NUL-terminated buffer that outlives the call; the key is closed when it opens.
        unsafe {
            let rc = RegOpenKeyExW(HKEY_CURRENT_USER, k.as_ptr(), 0, KEY_READ, &mut key);
            match rc {
                ERROR_SUCCESS => {
                    RegCloseKey(key);
                    Ok(true)
                }
                ERROR_FILE_NOT_FOUND => Ok(false),
                rc => Err(error(&format!("opening HKCU\\{subkey}"), rc)),
            }
        }
    }

    /// Remove a key and everything under it; `false` when the key wasn't there.
    /// Callers must check the key first: only `shell_menu::remove` calls it.
    pub fn delete_tree(subkey: &str) -> Result<bool, String> {
        let k = wide(subkey);
        // SAFETY: a NUL-terminated buffer that outlives the call.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
        match rc {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            rc => Err(error(&format!("removing HKCU\\{subkey}"), rc)),
        }
    }

    /// A value's bytes, `None` when the key or the value isn't there.
    fn get_raw(subkey: &str, name: &str, flags: u32) -> Result<Option<Vec<u8>>, String> {
        let (k, n) = (wide(subkey), wide(name));
        let mut len: u32 = 0;
        // SAFETY: a size query (no buffer), then a read into a buffer of that size.
        unsafe {
            let rc = RegGetValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), flags, std::ptr::null_mut(), std::ptr::null_mut(), &mut len);
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if rc != ERROR_SUCCESS {
                return Err(error(&format!("reading {name} in HKCU\\{subkey}"), rc));
            }
            let mut buf = vec![0u8; len as usize];
            let rc = RegGetValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), flags, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len);
            if rc != ERROR_SUCCESS {
                return Err(error(&format!("reading {name} in HKCU\\{subkey}"), rc));
            }
            buf.truncate(len as usize);
            Ok(Some(buf))
        }
    }

    pub fn get_string(subkey: &str, name: &str) -> Result<Option<String>, String> {
        Ok(get_raw(subkey, name, RRF_RT_REG_SZ)?.map(|b| {
            let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|u| *u != 0).collect();
            String::from_utf16_lossy(&units)
        }))
    }

    pub fn get_binary(subkey: &str, name: &str) -> Result<Option<Vec<u8>>, String> {
        get_raw(subkey, name, RRF_RT_REG_BINARY)
    }

    /// Remove one value; `false` when it wasn't there.
    pub fn delete_value(subkey: &str, name: &str) -> Result<bool, String> {
        let (k, n) = (wide(subkey), wide(name));
        // SAFETY: NUL-terminated buffers that outlive the call.
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr()) };
        match rc {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            rc => Err(error(&format!("removing {name} in HKCU\\{subkey}"), rc)),
        }
    }

    /// Tests only: remove an empty key under `HKCU\Software\pdm-agent-tests\`, and nothing else.
    #[cfg(test)]
    pub fn delete_test_key(subkey: &str) -> Result<(), String> {
        let prefix = r"Software\pdm-agent-tests\";
        let rest = subkey.strip_prefix(prefix).unwrap_or_default();
        if rest.is_empty() || rest.contains('\\') {
            return Err(format!("{subkey} isn't a test key"));
        }
        let (k, parent) = (wide(subkey), wide(prefix.trim_end_matches('\\')));
        // SAFETY: NUL-terminated buffers. RegDeleteKeyW deletes only a key with no subkeys, so the
        // shared parent goes only once no other test's key is left in it.
        let rc = unsafe { windows_sys::Win32::System::Registry::RegDeleteKeyW(HKEY_CURRENT_USER, k.as_ptr()) };
        unsafe { windows_sys::Win32::System::Registry::RegDeleteKeyW(HKEY_CURRENT_USER, parent.as_ptr()) };
        if rc == ERROR_SUCCESS { Ok(()) } else { Err(error(&format!("deleting HKCU\\{subkey}"), rc)) }
    }
}

#[cfg(not(windows))]
mod platform {
    const NO: &str = "the registry is for Windows only";
    pub fn set_string(_: &str, _: &str, _: &str) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn set_dword(_: &str, _: &str, _: u32) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn key_exists(_: &str) -> Result<bool, String> {
        Err(NO.into())
    }
    pub fn delete_tree(_: &str) -> Result<bool, String> {
        Err(NO.into())
    }
    pub fn get_string(_: &str, _: &str) -> Result<Option<String>, String> {
        Err(NO.into())
    }
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn get_binary(_: &str, _: &str) -> Result<Option<Vec<u8>>, String> {
        Err(NO.into())
    }
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn delete_value(_: &str, _: &str) -> Result<bool, String> {
        Err(NO.into())
    }
}

pub(crate) use platform::*;
