use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::size_of;
use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ,
};

#[derive(Debug, Clone, Copy, Default)]
struct ProcessMem {
    private_bytes: u64,
    private_working_set: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RamSnapshot {
    pub app_private_bytes: u64,
    pub app_working_set: u64,
    pub descendant_private_bytes: u64,
    pub descendant_working_set: u64,
    pub descendant_procs: usize,
    pub webview2_procs: usize,
    pub total_private_bytes: u64,
    pub total_working_set: u64,
}

impl RamSnapshot {
    /// Short RAM badge (`ram-text`), e.g. `"172 MB"`.
    pub fn format_short_badge(&self) -> String {
        format!("{} MB", bytes_to_mb(self.total_working_set))
    }

    /// Full RAM details (`ram-details`): app / WebView2 (n proc) / total.
    pub fn format_details(&self) -> String {
        let app_mb = bytes_to_mb(self.app_working_set);
        let wv_mb = bytes_to_mb(self.descendant_working_set);
        let total_mb = bytes_to_mb(self.total_working_set);
        format!(
            "App: {app_mb} MB | WebView2 ({} proc): {wv_mb} MB | Totalt: {total_mb} MB",
            self.webview2_procs
        )
    }

    /// Detailed log line including both Private Working Set and Private Bytes (commit).
    pub fn format_log_line(&self, elapsed_secs: u64) -> String {
        format!(
            "t={elapsed_secs}s | PWS: App {} MB, WebView2 ({} proc) {} MB, Total {} MB | Commit: App {} MB, WebView2 ({} proc) {} MB, Total {} MB",
            bytes_to_mb(self.app_working_set),
            self.webview2_procs,
            bytes_to_mb(self.descendant_working_set),
            bytes_to_mb(self.total_working_set),
            bytes_to_mb(self.app_private_bytes),
            self.webview2_procs,
            bytes_to_mb(self.descendant_private_bytes),
            bytes_to_mb(self.total_private_bytes),
        )
    }
}

pub fn bytes_to_mb(bytes: u64) -> u64 {
    (bytes.saturating_add(524_288)) / 1_048_576
}

pub fn sample() -> RamSnapshot {
    let own_pid = std::process::id();
    let app = unsafe { process_mem_for_handle(GetCurrentProcess()) }.unwrap_or_default();

    let descendants = collect_descendant_procs(own_pid);
    let mut descendant_private_bytes = 0u64;
    let mut descendant_working_set = 0u64;
    let mut webview2_procs = 0usize;

    for &(pid, is_webview2) in &descendants {
        if is_webview2 {
            webview2_procs += 1;
        }
        if let Some(mem) = process_mem_for_pid(pid) {
            descendant_private_bytes = descendant_private_bytes.saturating_add(mem.private_bytes);
            descendant_working_set = descendant_working_set.saturating_add(mem.private_working_set);
        }
    }

    RamSnapshot {
        app_private_bytes: app.private_bytes,
        app_working_set: app.private_working_set,
        descendant_private_bytes,
        descendant_working_set,
        descendant_procs: descendants.len(),
        webview2_procs,
        total_private_bytes: app.private_bytes.saturating_add(descendant_private_bytes),
        total_working_set: app.private_working_set.saturating_add(descendant_working_set),
    }
}

fn collect_descendant_procs(root_pid: u32) -> Vec<(u32, bool)> {
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };

    let mut children_by_parent: HashMap<u32, Vec<(u32, bool)>> = HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    unsafe {
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let exe_name = utf16_null_terminated(&entry.szExeFile);
                let is_wv2 = exe_name.eq_ignore_ascii_case("msedgewebview2.exe");
                children_by_parent
                    .entry(entry.th32ParentProcessID)
                    .or_default()
                    .push((entry.th32ProcessID, is_wv2));

                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }

    let mut visited = HashSet::new();
    visited.insert(root_pid);

    let root_start = unsafe { process_creation_time_for_handle(GetCurrentProcess()) };

    let mut queue = VecDeque::new();
    queue.push_back((root_pid, root_start));

    let mut descendants = Vec::new();
    while let Some((pid, parent_start)) = queue.pop_front() {
        if let Some(children) = children_by_parent.get(&pid) {
            for &(child, is_wv2) in children {
                if visited.contains(&child) {
                    continue;
                }
                let child_start = process_creation_time_for_pid(child);
                // Guard against Windows PID reuse: a genuine child cannot predate its parent.
                if let (Some(p_start), Some(c_start)) = (parent_start, child_start)
                    && c_start < p_start
                {
                    continue;
                }
                visited.insert(child);
                descendants.push((child, is_wv2));
                queue.push_back((child, child_start.or(parent_start)));
            }
        }
    }

    descendants
}

fn utf16_null_terminated(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn process_creation_time_for_pid(pid: u32) -> Option<u64> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let start = unsafe { process_creation_time_for_handle(handle) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    start
}

unsafe fn process_creation_time_for_handle(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn process_mem_for_pid(pid: u32) -> Option<ProcessMem> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            false,
            pid,
        )
        .or_else(|_| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid))
    }
    .ok()?;

    let mem = unsafe { process_mem_for_handle(handle) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    mem
}

unsafe fn process_mem_for_handle(handle: HANDLE) -> Option<ProcessMem> {
    let mut counters_ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };

    let ptr_ex2 =
        (&mut counters_ex2 as *mut PROCESS_MEMORY_COUNTERS_EX2).cast::<PROCESS_MEMORY_COUNTERS>();
    if unsafe { GetProcessMemoryInfo(handle, ptr_ex2, counters_ex2.cb) }.is_ok() {
        return Some(ProcessMem {
            private_bytes: counters_ex2.PrivateUsage as u64,
            private_working_set: counters_ex2.PrivateWorkingSetSize as u64,
        });
    }

    let mut counters_ex = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let ptr_ex =
        (&mut counters_ex as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>();
    unsafe { GetProcessMemoryInfo(handle, ptr_ex, counters_ex.cb) }.ok()?;
    Some(ProcessMem {
        private_bytes: counters_ex.PrivateUsage as u64,
        private_working_set: 0,
    })
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(override_dir) = env::var("SIMPLEBROWSER_DATA_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("SimpleBrowser")
}

pub fn ram_log_enabled() -> bool {
    env::var("SIMPLEBROWSER_RAM_LOG")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

pub fn ram_log_path() -> PathBuf {
    app_data_dir().join("ram.log")
}

pub fn reset_ram_log() {
    if !ram_log_enabled() {
        return;
    }
    let path = ram_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, "");
}

pub fn log_ram_line(line: &str) {
    if !ram_log_enabled() {
        return;
    }
    println!("{line}");

    let path = ram_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{line}");
    }
}
