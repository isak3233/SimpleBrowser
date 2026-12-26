//! SimpleBrowser's per-user installer and uninstaller.

pub mod args;
pub mod cmdline;
pub mod install;
pub mod manifest;
pub mod paths;
pub mod payload;
pub mod process;
pub mod register;
pub mod registry;
pub mod selfdelete;
pub mod shortcut;
pub mod transaction;
pub mod ui;
pub mod uninstall;
pub mod win;

pub const APP_NAME: &str = "SimpleBrowser";
pub const APP_EXE: &str = "simplebrowser.exe";
pub const UNINSTALL_EXE: &str = "uninstall.exe";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Given to the browser when an update starts it again: bring the tabs back.
pub const RESTORE_ARG: &str = "--restore-session";

/// Process exit codes (also listed in the README).
pub mod exit {
    pub const OK: i32 = 0;
    pub const FAILED: i32 = 1;
    pub const BAD_ARGUMENTS: i32 = 2;
    pub const APP_RUNNING: i32 = 3;
    pub const BAD_FOLDER: i32 = 4;
    pub const BAD_PAYLOAD: i32 = 5;
    pub const CANCELLED: i32 = 6;
    pub const SETUP_RUNNING: i32 = 7;
}

/// What went wrong: the exit code and a Swedish text for the window.
#[derive(Debug, Clone)]
pub struct Error {
    pub code: i32,
    pub message: String,
}

impl Error {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(exit::FAILED, message)
    }

    /// Wraps a system error with what was being done.
    pub fn io(what: &str, err: impl std::fmt::Display) -> Self {
        Self::failed(format!("{what}: {err}"))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
