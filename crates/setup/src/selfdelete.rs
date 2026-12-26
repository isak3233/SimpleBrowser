//! A running program cannot delete its own file, so a hidden command prompt does it after we
//! have exited, then removes the folder if it is empty.
//!
//! The command line is a constant: the paths travel in environment variables and are read with
//! delayed expansion, which never interprets their content, so `&`, `%`, `^` or `!` in a folder
//! name cannot run anything.

use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use windows::Win32::UI::Shell::FOLDERID_System;

use crate::{Result, UNINSTALL_EXE, win};

const SCRIPT: &str = r#"/d /v:on /s /c "(for /l %i in (1,1,60) do @if exist "!SB_SELF!" ("!SB_PING!" -n 2 127.0.0.1 >nul & del /f /q "!SB_SELF!" >nul 2>&1)) & rd "!SB_DIR!" >nul 2>&1""#;

pub fn schedule(dir: &Path) -> Result<()> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system = win::known_folder(&FOLDERID_System)?;
    Command::new(system.join("cmd.exe"))
        .raw_arg(SCRIPT)
        .env("SB_SELF", dir.join(UNINSTALL_EXE))
        .env("SB_DIR", dir)
        .env("SB_PING", system.join("ping.exe"))
        // Not the install folder, which it is about to remove.
        .current_dir(&system)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
        .map_err(|e: io::Error| crate::Error::io("Kunde inte ta bort avinstallationsprogrammet", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn removes_the_program_and_folder_even_with_awkward_names() {
        let t = win::test_dir("selfdelete");
        let dir = t.path.join("a & b %TEMP% ^ !x! (å) ; =");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(UNINSTALL_EXE), "x").unwrap();
        schedule(&dir).unwrap();
        let start = Instant::now();
        while dir.exists() && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!dir.exists());
        assert!(t.path.exists());
    }
}
