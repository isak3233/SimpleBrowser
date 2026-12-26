#![windows_subsystem = "windows"]

//! Entry point for `SimpleBrowser-Setup.exe` and the installed `uninstall.exe`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows_core::w;

use sb_setup::manifest::Manifest;
use sb_setup::paths::Folders;
use sb_setup::payload::Payload;
use sb_setup::registry::Root;
use sb_setup::ui::{self, Mode};
use sb_setup::{Error, UNINSTALL_EXE, args, exit, install, selfdelete, uninstall};

struct SingleInstance(HANDLE);

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn acquire_lock() -> Result<SingleInstance, Error> {
    let handle = unsafe { CreateMutexW(None, false, w!(r"Local\SimpleBrowser-Setup-Lock")) }
        .map_err(|e| Error::io("Kunde inte kontrollera pågående installation", e))?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let _ = unsafe { CloseHandle(handle) };
        return Err(Error::new(
            exit::SETUP_RUNNING,
            "Ett annat installations- eller avinstallationsprogram för SimpleBrowser körs redan.",
        ));
    }
    Ok(SingleInstance(handle))
}

fn main() {
    let code = run();
    process::exit(code);
}

fn run() -> i32 {
    let opts = match args::parse(env::args_os().skip(1)) {
        Ok(o) => o,
        Err(msg) => {
            let err = Error::new(exit::BAD_ARGUMENTS, msg);
            let silent = |a: std::ffi::OsString| {
                a.eq_ignore_ascii_case("/S") || a.eq_ignore_ascii_case("/update")
            };
            if env::args_os().any(silent) {
                return err.code;
            }
            return ui::run(Mode::Fatal(err)).exit_code;
        }
    };

    let _lock = match acquire_lock() {
        Ok(l) => l,
        Err(err) => {
            if opts.update {
                report_update(err.code);
            }
            if opts.silent {
                return err.code;
            }
            return ui::run(Mode::Fatal(err)).exit_code;
        }
    };

    let own_exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            let err = Error::io("Kunde inte hitta programmets sökväg", e);
            return if opts.silent {
                err.code
            } else {
                ui::run(Mode::Fatal(err)).exit_code
            };
        }
    };

    let is_uninstall = opts.uninstall
        || own_exe
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(UNINSTALL_EXE));

    if opts.update {
        return if is_uninstall {
            exit::BAD_ARGUMENTS
        } else {
            run_update(&opts, &own_exe)
        };
    }
    if opts.silent {
        return run_silent(&opts, &own_exe, is_uninstall);
    }

    let mode = match prepare_gui(&opts, &own_exe, is_uninstall) {
        Ok(m) => m,
        Err(err) => Mode::Fatal(err),
    };
    ui::run(mode).exit_code
}

fn run_silent(opts: &args::Options, own_exe: &std::path::Path, is_uninstall: bool) -> i32 {
    let root = Root::current_user();
    let folders = match Folders::current() {
        Ok(f) => f,
        Err(err) => return err.code,
    };

    if is_uninstall {
        let dir = match uninstall::choose_dir(opts.dir.as_deref(), own_exe, &root) {
            Ok(d) => d,
            Err(err) => return err.code,
        };
        let plan = uninstall::Plan {
            dir: dir.clone(),
            no_register: opts.no_register,
            delete_data: opts.delete_data.then(|| folders.user_data.clone()),
        };
        if let Err(err) = uninstall::uninstall(&plan, own_exe, &root, &folders) {
            return err.code;
        }
        if uninstall::runs_from(own_exe, &dir) {
            let _ = selfdelete::schedule(&dir);
        }
        return exit::OK;
    }

    let payload = match Payload::open(own_exe) {
        Ok(Some(p)) => p,
        Ok(None) => return exit::BAD_PAYLOAD,
        Err(err) => return err.code,
    };
    let dir = match install::choose_dir(opts.dir.as_deref(), &folders, &root) {
        Ok(d) => d,
        Err(err) => return err.code,
    };
    let plan = install::Plan {
        dir,
        register: !opts.no_register,
        desktop: false,
    };
    match install::install(&plan, &payload, &root, &mut |_| {}) {
        Ok(()) => exit::OK,
        Err(err) => err.code,
    }
}

/// Tells the browser that started the update how it went. It creates the file beforehand, so
/// nothing is written when `/update` is run by hand.
fn report_update(code: i32) {
    let Ok(own_exe) = env::current_exe() else {
        return;
    };
    let result = own_exe.with_extension("result");
    if result.is_file() {
        let _ = fs::write(result, code.to_string());
    }
}

/// `/update`: waits for the browser to close, upgrades it and optionally starts it again.
fn run_update(opts: &args::Options, own_exe: &Path) -> i32 {
    let (code, dir) = match update(opts, own_exe) {
        Ok(dir) => (exit::OK, Some(dir)),
        Err(code) => (code, opts.dir.clone()),
    };
    // Before the browser starts: it reads this at once.
    report_update(code);
    // After a failure the old version is still there, and the user expects it back.
    let restart =
        dir.filter(|d| opts.relaunch && code != exit::APP_RUNNING && Manifest::read(d).is_some());
    if let Some(dir) = restart
        && process::Command::new(dir.join(sb_setup::APP_EXE))
            .arg(sb_setup::RESTORE_ARG)
            .current_dir(&dir)
            .spawn()
            .is_err()
        && code == exit::OK
    {
        return exit::FAILED;
    }
    code
}

/// Returns the folder that was upgraded.
fn update(opts: &args::Options, own_exe: &Path) -> Result<PathBuf, i32> {
    let root = Root::current_user();
    let folders = Folders::current().map_err(|e| e.code)?;
    let payload = Payload::open(own_exe)
        .map_err(|e| e.code)?
        .ok_or(exit::BAD_PAYLOAD)?;
    let dir = install::choose_dir(opts.dir.as_deref(), &folders, &root).map_err(|e| e.code)?;
    // Only an existing installation is updated, and its shortcuts stay as they were.
    let previous = Manifest::read(&dir).ok_or(exit::BAD_FOLDER)?;
    if !sb_setup::process::wait_for_exit(&dir, Duration::from_secs(60)) {
        return Err(exit::APP_RUNNING);
    }
    let plan = install::Plan {
        dir,
        register: !opts.no_register && previous.registered,
        desktop: previous.desktop,
    };
    install::install(&plan, &payload, &root, &mut |_| {}).map_err(|e| e.code)?;
    Ok(plan.dir)
}

fn prepare_gui(
    opts: &args::Options,
    own_exe: &std::path::Path,
    is_uninstall: bool,
) -> sb_setup::Result<Mode> {
    let root = Root::current_user();
    let folders = Folders::current()?;

    if is_uninstall {
        let dir = uninstall::choose_dir(opts.dir.as_deref(), own_exe, &root)?;
        return Ok(Mode::Uninstall {
            dir,
            no_register: opts.no_register,
            own_exe: own_exe.to_path_buf(),
            user_data: folders.user_data,
        });
    }

    // Verify payload header up-front so a damaged file reports immediately.
    if Payload::open(own_exe)?.is_none() {
        return Err(Error::new(
            exit::BAD_PAYLOAD,
            "Installationsfilen saknar programfiler. Bygg med scripts\\build-setup.cmd.",
        ));
    }

    let dir = install::choose_dir(opts.dir.as_deref(), &folders, &root)?;
    let existing = ui::is_upgrade(&dir);
    let upgrade = existing.is_some();
    let desktop_default = existing.is_some_and(|m| m.desktop);

    Ok(Mode::Install {
        dir,
        register: !opts.no_register,
        upgrade,
        desktop_default,
        payload_path: own_exe.to_path_buf(),
    })
}
