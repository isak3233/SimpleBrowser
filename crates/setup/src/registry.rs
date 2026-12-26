//! The few registry operations the installer needs. Everything goes through [`Root`], so that
//! tests can point the whole registration at a key of their own.

use std::ffi::c_void;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, REG_DWORD, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_SZ, RegDeleteKeyValueW,
    RegDeleteKeyW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows_core::{HSTRING, PCWSTR};

use crate::{Error, Result};

pub struct Root {
    hive: HKEY,
    /// Empty, or ends with a backslash.
    prefix: String,
}

fn check(status: WIN32_ERROR) -> Result<()> {
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    Err(Error::io(
        "Kunde inte ändra i registret",
        windows_core::Error::from(status.to_hresult()),
    ))
}

impl Root {
    pub fn current_user() -> Self {
        Self::under("")
    }

    pub fn under(prefix: &str) -> Self {
        Self {
            hive: HKEY_CURRENT_USER,
            prefix: prefix.into(),
        }
    }

    pub fn is_real(&self) -> bool {
        self.prefix.is_empty()
    }

    fn path(&self, key: &str) -> HSTRING {
        HSTRING::from(format!("{}{key}", self.prefix))
    }

    fn set(&self, key: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> Result<()> {
        // SAFETY: `data` is valid for its length. Missing keys are created.
        check(unsafe {
            RegSetKeyValueW(
                self.hive,
                &self.path(key),
                &HSTRING::from(name),
                kind.0,
                Some(data.as_ptr() as *const c_void),
                data.len() as u32,
            )
        })
    }

    /// An empty `name` is the key's default value.
    pub fn set_str(&self, key: &str, name: &str, value: &str) -> Result<()> {
        let data: Vec<u8> = value
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        self.set(key, name, REG_SZ, &data)
    }

    pub fn set_u32(&self, key: &str, name: &str, value: u32) -> Result<()> {
        self.set(key, name, REG_DWORD, &value.to_le_bytes())
    }

    pub fn get_str(&self, key: &str, name: &str) -> Option<String> {
        let mut buf = [0u16; 1024];
        let mut bytes = size_of_val(&buf) as u32;
        // SAFETY: `bytes` is the size of `buf`; the result is null terminated.
        let status = unsafe {
            RegGetValueW(
                self.hive,
                &self.path(key),
                &HSTRING::from(name),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut bytes),
            )
        };
        (status == ERROR_SUCCESS).then(|| {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&buf[..len])
        })
    }

    pub fn delete_value(&self, key: &str, name: &str) -> Result<()> {
        // SAFETY: plain strings.
        check(unsafe {
            RegDeleteKeyValueW(self.hive, &self.path(key), &HSTRING::from(name))
        })
    }

    pub fn delete_tree(&self, key: &str) -> Result<()> {
        let path = self.path(key);
        // SAFETY: plain strings. RegDeleteTreeW empties the key, RegDeleteKeyW removes it.
        unsafe {
            check(RegDeleteTreeW(self.hive, PCWSTR(path.as_ptr())))?;
            check(RegDeleteKeyW(self.hive, PCWSTR(path.as_ptr())))
        }
    }
}
