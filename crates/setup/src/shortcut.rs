//! Start menu and desktop shortcuts.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
    STGM_READ,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, SLGP_RAWPATH, ShellLink,
};
use windows_core::{HSTRING, Interface};

use crate::{APP_EXE, Error, Result, win};

const NAME: &str = "SimpleBrowser.lnk";

pub fn start_menu() -> Result<PathBuf> {
    Ok(win::known_folder(&FOLDERID_Programs)?.join(NAME))
}

pub fn desktop() -> Result<PathBuf> {
    Ok(win::known_folder(&FOLDERID_Desktop)?.join(NAME))
}

fn link() -> windows_core::Result<IShellLinkW> {
    // SAFETY: COM is initialised for this thread; a second call is harmless.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
    }
}

pub fn create(path: &Path, dir: &Path) -> Result<()> {
    let exe = HSTRING::from(dir.join(APP_EXE).as_path());
    let run = || -> windows_core::Result<()> {
        let link = link()?;
        // SAFETY: plain strings.
        unsafe {
            link.SetPath(&exe)?;
            link.SetWorkingDirectory(&HSTRING::from(dir))?;
            link.SetIconLocation(&exe, 0)?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(path), true)
        }
    };
    run().map_err(|e| Error::io("Kunde inte skapa genvägen", e))
}

fn target(path: &Path) -> Option<PathBuf> {
    let link = link().ok()?;
    let mut buf = [0u16; 1024];
    // SAFETY: the buffer is large enough and null terminated by the call.
    unsafe {
        link.cast::<IPersistFile>()
            .ok()?
            .Load(&HSTRING::from(path), STGM_READ)
            .ok()?;
        link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0)?;
    Some(String::from_utf16_lossy(&buf[..len]).into())
}

/// Deletes the shortcut only if it starts the program in `dir`.
pub fn remove(path: &Path, dir: &Path) {
    if target(path).is_some_and(|t| crate::paths::same(&t, &dir.join(APP_EXE))) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::test_dir;

    #[test]
    fn removes_only_shortcuts_to_this_installation() {
        let t = test_dir("shortcut");
        let lnk = t.path.join(NAME);
        std::fs::write(t.path.join(APP_EXE), "x").unwrap();
        create(&lnk, &t.path).unwrap();
        assert_eq!(target(&lnk), Some(t.path.join(APP_EXE)));
        remove(&lnk, Path::new(r"C:\Elsewhere"));
        assert!(lnk.exists());
        remove(&lnk, &t.path);
        assert!(!lnk.exists());
    }
}
