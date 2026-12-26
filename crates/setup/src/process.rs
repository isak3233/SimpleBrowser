//! Finds a SimpleBrowser running from the install folder and asks it to close. It is never
//! terminated: it may hold downloads or unsaved form text and asks the user itself.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    WM_CLOSE,
};
use windows_core::{BOOL, PWSTR};

use crate::paths::{is_within, resolve};

pub struct Running {
    pid: u32,
    handle: HANDLE,
}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by us.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

impl Running {
    fn exited(&self, wait: Duration) -> bool {
        // SAFETY: valid process handle.
        unsafe { WaitForSingleObject(self.handle, wait.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

fn image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buf = [0u16; 2048];
    let mut len = buf.len() as u32;
    // SAFETY: `len` is the size of the buffer.
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]).into())
}

/// Processes, other than this one, whose program file is inside `dir`.
pub fn running_from(dir: &Path) -> Vec<Running> {
    let dir = resolve(dir);
    let own = std::process::id();
    let mut found = Vec::new();
    // SAFETY: the snapshot handle is closed below; the entry has its size set.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return found;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let pid = entry.th32ProcessID;
            if pid != own
                && let Ok(handle) = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            {
                let process = Running { pid, handle };
                if image_path(handle).is_some_and(|p| is_within(&resolve(&p), &dir))
                    && !process.exited(Duration::ZERO)
                {
                    found.push(process);
                }
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

pub fn wait_for_exit(dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let processes = running_from(dir);
        if processes.is_empty() {
            return true;
        }
        if !processes
            .iter()
            .all(|p| p.exited(deadline.saturating_duration_since(Instant::now())))
            || Instant::now() >= deadline
        {
            return false;
        }
    }
}

unsafe extern "system" fn close_window(window: HWND, pids: LPARAM) -> BOOL {
    // SAFETY: `pids` is the slice reference passed to EnumWindows, alive during the call.
    unsafe {
        let pids = &*(pids.0 as *const Vec<u32>);
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let owned = GetWindow(window, GW_OWNER).is_ok_and(|o| !o.is_invalid());
        if pids.contains(&pid) && IsWindowVisible(window).as_bool() && !owned {
            let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    true.into()
}

/// Sends the normal close request to the programs' windows and waits. True if all exited.
pub fn close(processes: &[Running], timeout: Duration) -> bool {
    let pids: Vec<u32> = processes.iter().map(|p| p.pid).collect();
    // SAFETY: the callback only reads `pids` during this call.
    let _ = unsafe { EnumWindows(Some(close_window), LPARAM(&raw const pids as isize)) };
    let deadline = Instant::now() + timeout;
    processes
        .iter()
        .all(|p| p.exited(deadline.saturating_duration_since(Instant::now())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn waits_without_closing_process_and_respects_deadline() {
        let dir = crate::win::test_dir("wait");
        let exe = dir.path.join("simplebrowser.exe");
        std::fs::copy(
            std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap()
                .join("System32/ping.exe"),
            &exe,
        )
        .unwrap();
        let mut child = Command::new(exe)
            .args(["-n", "2", "127.0.0.1"])
            .creation_flags(0x08000000)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(!wait_for_exit(&dir.path, Duration::from_millis(20)));
        assert!(child.try_wait().unwrap().is_none());
        assert!(wait_for_exit(&dir.path, Duration::from_secs(8)));
        assert!(child.wait().unwrap().success());
    }
}
