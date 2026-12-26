//! Small helpers around Win32.

use std::ffi::c_void;
use std::path::PathBuf;

use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows_core::GUID;

use crate::{Error, Result};

pub fn known_folder(id: &GUID) -> Result<PathBuf> {
    // SAFETY: the returned string is owned by us and freed after copying.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)
            .map_err(|e| Error::io("Kunde inte hitta en systemmapp", e))?;
        let text = p.to_string();
        CoTaskMemFree(Some(p.0 as *const c_void));
        text.map(PathBuf::from)
            .map_err(|e| Error::io("Kunde inte läsa en systemmapp", e))
    }
}

/// 128 random bits as hex, for file names nobody can prepare in advance.
pub fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: fills the given buffer.
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| Error::io("Kunde inte skapa ett slumptal", e))?;
    Ok(crate::payload::hex(&bytes))
}

#[cfg(test)]
pub(crate) struct TestDir {
    pub path: PathBuf,
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> TestDir {
    let path = std::env::temp_dir().join(format!("sb-setup-test-{name}-{}", random_hex().unwrap()));
    std::fs::create_dir(&path).unwrap();
    TestDir {
        path: crate::paths::resolve(&path),
    }
}
