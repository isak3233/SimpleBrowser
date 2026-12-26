#!/usr/bin/env python3
"""
Reusable ad-blocking measurement & probe harness for SimpleBrowser vs Brave.

Rules enforced:
- Secondary monitor only: x=2560, y=139, size=1500x980
- Muted audio, SIMPLEBROWSER_NO_ACTIVATE=1, SW_SHOWNOACTIVATE for Brave
- Zero global keyboard/mouse input (CDP only)
- New temporary profile/data dir per run, always deleted afterwards
- Kills only PIDs spawned by this script (verified via creation time)
- Never runs two measured browsers concurrently
"""

from __future__ import annotations

import argparse
import base64
import ctypes
from ctypes import wintypes
import hashlib
import http.client
import json
import os
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Any


REPO_ROOT = Path(__file__).resolve().parent.parent
SIMPLEBROWSER_EXE = REPO_ROOT / "target" / "release" / "simplebrowser.exe"
BRAVE_CANDIDATES = [
    Path(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"),
    Path(os.environ.get("LOCALAPPDATA", "")) / r"BraveSoftware\Brave-Browser\Application\brave.exe",
]

WINDOW_POS = (2560, 139)
WINDOW_SIZE = (1500, 980)

SITES = [
    ("expressen", "https://www.expressen.se", True),
    ("aftonbladet", "https://www.aftonbladet.se", True),
    ("youtube", "https://www.youtube.com", True),
    ("wikipedia", "https://sv.wikipedia.org/wiki/Rust", False),
]


# ---------------------------------------------------------------------------
# Win32 Process Tree & Memory Sampling (exact same counters as memory.rs)
# ---------------------------------------------------------------------------

TH32CS_SNAPPROCESS = 0x00000002
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010
PROCESS_TERMINATE = 0x0001
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
SW_SHOWNOACTIVATE = 4
STARTF_USESHOWWINDOW = 0x00000001


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


class PROCESS_MEMORY_COUNTERS_EX2(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
        ("PrivateWorkingSetSize", ctypes.c_size_t),
        ("SharedCommitUsage", ctypes.c_ulonglong),
    ]


class FILETIME(ctypes.Structure):
    _fields_ = [
        ("dwLowDateTime", wintypes.DWORD),
        ("dwHighDateTime", wintypes.DWORD),
    ]


kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
psapi = ctypes.WinDLL("psapi", use_last_error=True)

kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32FirstW.restype = wintypes.BOOL
kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32NextW.restype = wintypes.BOOL
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL
kernel32.GetProcessTimes.argtypes = [
    wintypes.HANDLE,
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
]
kernel32.GetProcessTimes.restype = wintypes.BOOL
kernel32.TerminateProcess.argtypes = [wintypes.HANDLE, wintypes.UINT]
kernel32.TerminateProcess.restype = wintypes.BOOL
psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.c_void_p, wintypes.DWORD]
psapi.GetProcessMemoryInfo.restype = wintypes.BOOL


def get_process_creation_time(pid: int) -> int | None:
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        return None
    try:
        c, e, k, u = FILETIME(), FILETIME(), FILETIME(), FILETIME()
        if not kernel32.GetProcessTimes(h, ctypes.byref(c), ctypes.byref(e), ctypes.byref(k), ctypes.byref(u)):
            return None
        return (c.dwHighDateTime << 32) | c.dwLowDateTime
    finally:
        kernel32.CloseHandle(h)


def get_process_mem(pid: int) -> tuple[int, int] | None:
    """Returns (private_working_set_bytes, private_usage_commit_bytes)."""
    h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
    if not h:
        h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        return None
    try:
        mc = PROCESS_MEMORY_COUNTERS_EX2()
        mc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX2)
        if not psapi.GetProcessMemoryInfo(h, ctypes.byref(mc), mc.cb):
            return None
        return (int(mc.PrivateWorkingSetSize), int(mc.PrivateUsage))
    finally:
        kernel32.CloseHandle(h)


def collect_process_tree(root_pid: int) -> list[tuple[int, str]]:
    """Returns [(pid, exe_name), ...] including root_pid and all verified descendants."""
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE:
        return []
    children_by_parent: dict[int, list[tuple[int, str]]] = {}
    exe_by_pid: dict[int, str] = {}
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        if kernel32.Process32FirstW(snap, ctypes.byref(entry)):
            while True:
                pid = int(entry.th32ProcessID)
                ppid = int(entry.th32ParentProcessID)
                exe = str(entry.szExeFile)
                exe_by_pid[pid] = exe
                children_by_parent.setdefault(ppid, []).append((pid, exe))
                if not kernel32.Process32NextW(snap, ctypes.byref(entry)):
                    break
    finally:
        kernel32.CloseHandle(snap)

    if root_pid not in exe_by_pid:
        return []

    root_start = get_process_creation_time(root_pid)
    visited = {root_pid}
    result: list[tuple[int, str]] = [(root_pid, exe_by_pid[root_pid])]
    queue: list[tuple[int, int | None]] = [(root_pid, root_start)]

    while queue:
        pid, parent_start = queue.pop(0)
        for child_pid, child_exe in children_by_parent.get(pid, []):
            if child_pid in visited:
                continue
            child_start = get_process_creation_time(child_pid)
            if parent_start is not None and child_start is not None and child_start < parent_start:
                continue
            visited.add(child_pid)
            result.append((child_pid, child_exe))
            queue.append((child_pid, child_start if child_start is not None else parent_start))
    return result


def sample_tree_memory(root_pid: int) -> dict[str, Any]:
    tree = collect_process_tree(root_pid)
    total_pws = 0
    total_commit = 0
    app_pws = 0
    app_commit = 0
    wv2_procs = 0
    brave_procs = 0
    for pid, exe in tree:
        low = exe.lower()
        if low == "msedgewebview2.exe":
            wv2_procs += 1
        elif low == "brave.exe":
            brave_procs += 1
        mem = get_process_mem(pid)
        if mem is not None:
            pws, commit = mem
            total_pws += pws
            total_commit += commit
            if pid == root_pid:
                app_pws = pws
                app_commit = commit
    return {
        "total_procs": len(tree),
        "webview2_procs": wv2_procs,
        "brave_procs": brave_procs,
        "app_pws_mb": round(app_pws / 1_048_576, 2),
        "app_commit_mb": round(app_commit / 1_048_576, 2),
        "total_pws_mb": round(total_pws / 1_048_576, 2),
        "total_commit_mb": round(total_commit / 1_048_576, 2),
        "pids": [p for p, _ in tree],
    }


def kill_process_tree(root_pid: int, proc: subprocess.Popen | None = None) -> None:
    tree = collect_process_tree(root_pid)
    for pid, _ in reversed(tree):
        h = kernel32.OpenProcess(PROCESS_TERMINATE, False, pid)
        if h:
            try:
                kernel32.TerminateProcess(h, 1)
            finally:
                kernel32.CloseHandle(h)
    if proc is not None:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass


# ---------------------------------------------------------------------------
# Minimal RFC 6455 WebSocket + CDP Client (stdlib only)
# ---------------------------------------------------------------------------

class SimpleWebSocket:
    def __init__(self, ws_url: str, timeout: float = 15.0) -> None:
        assert ws_url.startswith("ws://"), f"Unsupported ws url: {ws_url}"
        rest = ws_url[5:]
        host_port, _, path = rest.partition("/")
        path = "/" + path
        host, _, port_str = host_port.partition(":")
        port = int(port_str or "80")

        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.buf = bytearray()

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host_port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode("ascii")
        self.sock.sendall(req)

        header = b""
        while b"\r\n\r\n" not in header:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("WebSocket handshake closed early")
            header += chunk
        head, _, leftover = header.partition(b"\r\n\r\n")
        if b" 101 " not in head.split(b"\r\n", 1)[0]:
            raise ConnectionError(f"WebSocket upgrade failed: {head!r}")
        self.buf.extend(leftover)

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass

    def _recv_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("WebSocket EOF")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def send_text(self, text: str) -> None:
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        header = bytearray([0x81])
        length = len(payload)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def _send_pong(self, payload: bytes) -> None:
        mask = os.urandom(4)
        header = bytearray([0x8A, 0x80 | len(payload)])
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv_text(self, timeout: float | None = None) -> str | None:
        old_to = self.sock.gettimeout()
        if timeout is not None:
            self.sock.settimeout(timeout)
        try:
            fragments: list[bytes] = []
            while True:
                b1, b2 = self._recv_exact(2)
                fin = (b1 & 0x80) != 0
                opcode = b1 & 0x0F
                masked = (b2 & 0x80) != 0
                length = b2 & 0x7F
                if length == 126:
                    length = struct.unpack("!H", self._recv_exact(2))[0]
                elif length == 127:
                    length = struct.unpack("!Q", self._recv_exact(8))[0]
                mask = self._recv_exact(4) if masked else b""
                data = self._recv_exact(length) if length else b""
                if masked:
                    data = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
                if opcode == 0x8:
                    raise ConnectionError("WebSocket closed by remote")
                if opcode == 0x9:
                    self._send_pong(data)
                    continue
                if opcode == 0xA:
                    continue
                fragments.append(data)
                if fin:
                    return b"".join(fragments).decode("utf-8", errors="replace")
        except socket.timeout:
            return None
        finally:
            self.sock.settimeout(old_to)


class CdpClient:
    def __init__(self, ws_url: str) -> None:
        self.ws = SimpleWebSocket(ws_url, timeout=15.0)
        self.next_id = 1
        self.events: list[dict[str, Any]] = []

    def close(self) -> None:
        self.ws.close()

    def send(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        session_id: str | None = None,
        timeout: float = 15.0,
    ) -> dict[str, Any]:
        cid = self.next_id
        self.next_id += 1
        msg: dict[str, Any] = {"id": cid, "method": method}
        if params:
            msg["params"] = params
        if session_id:
            msg["sessionId"] = session_id
        self.ws.send_text(json.dumps(msg))
        deadline = time.monotonic() + timeout
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError(f"CDP timeout waiting for {method}")
            raw = self.ws.recv_text(timeout=min(rem, 0.5))
            if raw is None:
                continue
            obj = json.loads(raw)
            if obj.get("id") == cid:
                if "error" in obj:
                    raise RuntimeError(f"CDP error for {method}: {obj['error']}")
                return obj.get("result", {})
            self.events.append(obj)

    def poll_events(self, duration: float) -> list[dict[str, Any]]:
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            rem = deadline - time.monotonic()
            try:
                raw = self.ws.recv_text(timeout=min(rem, 0.2))
            except ConnectionError:
                break
            if raw is None:
                continue
            self.events.append(json.loads(raw))
        out = self.events
        self.events = []
        return out

    def drain_events(self) -> list[dict[str, Any]]:
        out = self.events
        self.events = []
        while True:
            try:
                raw = self.ws.recv_text(timeout=0.01)
            except ConnectionError:
                break
            if raw is None:
                break
            out.append(json.loads(raw))
        return out


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def cdp_http_json(port: int, path: str, timeout: float = 2.0) -> Any:
    url = f"http://127.0.0.1:{port}{path}"
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def wait_for_cdp_page_target(port: int, timeout: float = 25.0) -> tuple[dict[str, Any], str]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            ver = cdp_http_json(port, "/json/version", timeout=1.5)
            targets = cdp_http_json(port, "/json/list", timeout=1.5)
            pages = [t for t in targets if t.get("type") == "page" and t.get("webSocketDebuggerUrl")]
            if pages and ver.get("webSocketDebuggerUrl"):
                return pages[0], ver["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.15)
    raise TimeoutError(f"CDP page target not ready on port {port} within {timeout}s")


# ---------------------------------------------------------------------------
# Browser Launchers
# ---------------------------------------------------------------------------

def find_brave_exe() -> Path:
    for p in BRAVE_CANDIDATES:
        if p.is_file():
            return p
    raise FileNotFoundError("Brave executable not found")


def launch_simplebrowser(
    mode: str,
    data_dir: Path,
    cdp_port: int,
    script: str,
    extra_env: dict[str, str] | None = None,
) -> subprocess.Popen:
    env = os.environ.copy()
    env["SIMPLEBROWSER_ADBLOCK"] = "off" if mode == "off" else "on"
    env["SIMPLEBROWSER_DATA_DIR"] = str(data_dir)
    env["SIMPLEBROWSER_WINDOW_POS"] = f"{WINDOW_POS[0]},{WINDOW_POS[1]}"
    env["SIMPLEBROWSER_WINDOW_SIZE"] = f"{WINDOW_SIZE[0]},{WINDOW_SIZE[1]}"
    env["SIMPLEBROWSER_MUTE"] = "1"
    env["SIMPLEBROWSER_NO_ACTIVATE"] = "1"
    env["SIMPLEBROWSER_RAM_LOG"] = "1"
    env["SIMPLEBROWSER_SCRIPT"] = script
    env["SIMPLEBROWSER_SCRIPT_LOG"] = str(data_dir / "script_dump.jsonl")
    # Preserve --mute-audio alongside --remote-debugging-port when overriding WV2 args
    env["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = (
        f"--disable-features=msWebOOUI,msPdfOOUI --mute-audio --remote-debugging-port={cdp_port}"
    )
    if extra_env:
        env.update(extra_env)
    return subprocess.Popen(
        [str(SIMPLEBROWSER_EXE)],
        cwd=str(REPO_ROOT),
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def launch_brave(data_dir: Path, cdp_port: int) -> subprocess.Popen:
    brave = find_brave_exe()
    si = subprocess.STARTUPINFO()
    si.dwFlags |= STARTF_USESHOWWINDOW
    si.wShowWindow = SW_SHOWNOACTIVATE
    cmd = [
        str(brave),
        f"--user-data-dir={data_dir}",
        f"--window-position={WINDOW_POS[0]},{WINDOW_POS[1]}",
        f"--window-size={WINDOW_SIZE[0]},{WINDOW_SIZE[1]}",
        "--mute-audio",
        "--no-first-run",
        "--no-default-browser-check",
        f"--remote-debugging-port={cdp_port}",
        "about:blank",
    ]
    return subprocess.Popen(
        cmd,
        cwd=str(REPO_ROOT),
        startupinfo=si,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


# ---------------------------------------------------------------------------
# Consent Clicking & Scrolling via CDP (no global input)
# ---------------------------------------------------------------------------

CONSENT_CLICK_JS = r"""
(() => {
  const exactLabels = [
    'godkänn och fortsätt', 'godkänn alla', 'godkänn', 'acceptera alla', 'acceptera',
    'jag godkänner', 'tillåt alla', 'ok, jag förstår', 'accept all', 'i agree',
    'accept & continue', 'agree & close', 'accept cookies', 'allow all'
  ];
  const containsLabels = [
    'godkänn alla', 'godkänn och', 'acceptera alla', 'acceptera och',
    'accept all', 'allow all', 'jag godkänner'
  ];

  function collectRoots(root, out) {
    out.push(root);
    const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
    for (const el of all) {
      if (el.shadowRoot) collectRoots(el.shadowRoot, out);
    }
  }

  function isVisible(el) {
    const r = el.getBoundingClientRect();
    if (r.width < 10 || r.height < 10) return false;
    const st = window.getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none' && parseFloat(st.opacity) > 0.05;
  }

  const roots = [];
  collectRoots(document, roots);

  // Known CMP selectors first (Sourcepoint, Didomi, OneTrust, YouTube/Google consent)
  const prioritySelectors = [
    'button.sp_choice_type_11',
    'button[title*="Godkänn"]',
    'button[title*="Acceptera"]',
    'button[title*="Accept"]',
    '#didomi-notice-agree-button',
    '#onetrust-accept-btn-handler',
    'button[aria-label*="Godkänn alla"]',
    'button[aria-label*="Accept all"]',
    'button[aria-label*="Acceptera alla"]',
    'form[action*="consent"] button[type="submit"]',
  ];

  for (const root of roots) {
    for (const sel of prioritySelectors) {
      const btn = root.querySelector ? root.querySelector(sel) : null;
      if (btn && isVisible(btn)) {
        const txt = (btn.innerText || btn.textContent || btn.getAttribute('aria-label') || '').trim();
        btn.click();
        return { clicked: true, via: sel, text: txt.slice(0, 80), url: location.href };
      }
    }
  }

  // Generic button/link text search
  for (const root of roots) {
    const els = root.querySelectorAll ? root.querySelectorAll('button, [role="button"], input[type="submit"], a') : [];
    for (const el of els) {
      if (!isVisible(el)) continue;
      const raw = (el.innerText || el.textContent || el.value || el.getAttribute('aria-label') || '').trim();
      const norm = raw.replace(/\s+/g, ' ').toLowerCase();
      if (!norm || norm.length > 60) continue;
      if (exactLabels.includes(norm) || containsLabels.some(lbl => norm.includes(lbl))) {
        el.click();
        return { clicked: true, via: 'text', text: raw.slice(0, 80), url: location.href };
      }
    }
  }
  return { clicked: false, url: location.href };
})()
"""


def try_click_consent_all_frames(cdp: CdpClient, attached_sessions: list[str]) -> dict[str, Any]:
    """Attempts to click cookie consent in main frame, all child frames, and OOPIF sessions."""
    sessions_to_check: list[str | None] = [None] + list(attached_sessions)

    for sid in sessions_to_check:
        try:
            tree = cdp.send("Page.getFrameTree", session_id=sid, timeout=4.0)
        except Exception:
            # Try direct Runtime.evaluate on session
            try:
                res = cdp.send(
                    "Runtime.evaluate",
                    {"expression": CONSENT_CLICK_JS, "returnByValue": True},
                    session_id=sid,
                    timeout=4.0,
                )
                val = res.get("result", {}).get("value")
                if isinstance(val, dict) and val.get("clicked"):
                    return val
            except Exception:
                pass
            continue

        frame_ids: list[str] = []

        def walk(node: dict[str, Any]) -> None:
            fr = node.get("frame", {})
            fid = fr.get("id")
            if fid:
                frame_ids.append(fid)
            for ch in node.get("childFrames", []):
                walk(ch)

        walk(tree.get("frameTree", {}))
        # Check child frames first (Sourcepoint / Didomi CMPs live in iframes!), then main frame
        ordered = list(reversed(frame_ids))
        for fid in ordered:
            try:
                world = cdp.send(
                    "Page.createIsolatedWorld",
                    {"frameId": fid, "worldName": "sb_consent", "grantUniveralAccess": True},
                    session_id=sid,
                    timeout=4.0,
                )
                ctx_id = world.get("executionContextId")
                res = cdp.send(
                    "Runtime.evaluate",
                    {
                        "expression": CONSENT_CLICK_JS,
                        "contextId": ctx_id,
                        "returnByValue": True,
                    },
                    session_id=sid,
                    timeout=4.0,
                )
                val = res.get("result", {}).get("value")
                if isinstance(val, dict) and val.get("clicked"):
                    return val
            except Exception:
                continue
    return {"clicked": False}


# ---------------------------------------------------------------------------
# Network + Timing Collector across main target + OOPIF child sessions
# ---------------------------------------------------------------------------

class PageMetricsTracker:
    def __init__(self) -> None:
        self.reset()

    def reset(self) -> None:
        self.nav_start = time.monotonic()
        self.dcl_ms: float | None = None
        self.load_ms: float | None = None
        self.requests_started: set[tuple[str, str]] = set()
        self.requests_finished: set[tuple[str, str]] = set()
        self.requests_failed: dict[tuple[str, str], str] = {}
        self.requests_blocked_403: int = 0
        self.bytes_transferred: int = 0
        self.attached_sessions: list[str] = []

    def ingest(self, events: list[dict[str, Any]], cdp: CdpClient) -> None:
        for ev in events:
            method = ev.get("method")
            params = ev.get("params", {})
            sid = ev.get("sessionId") or ""

            if method == "Target.attachedToTarget":
                child_sid = params.get("sessionId")
                target_info = params.get("targetInfo", {})
                ttype = target_info.get("type", "")
                if child_sid and ttype in ("iframe", "page", "worker", "service_worker"):
                    self.attached_sessions.append(child_sid)
                    try:
                        cdp.send("Network.enable", session_id=child_sid, timeout=2.0)
                        if ttype in ("iframe", "page"):
                            cdp.send("Page.enable", session_id=child_sid, timeout=2.0)
                        cdp.send("Runtime.runIfWaitingForDebugger", session_id=child_sid, timeout=2.0)
                    except Exception:
                        pass
                continue

            if not sid:
                if method == "Page.domContentLoadedEventFired" and self.dcl_ms is None:
                    self.dcl_ms = (time.monotonic() - self.nav_start) * 1000.0
                elif method == "Page.loadEventFired" and self.load_ms is None:
                    self.load_ms = (time.monotonic() - self.nav_start) * 1000.0

            if method == "Network.requestWillBeSent":
                req_id = params.get("requestId", "")
                url = params.get("request", {}).get("url", "")
                if url.startswith(("http://", "https://", "ws://", "wss://")):
                    self.requests_started.add((sid, req_id))
            elif method == "Network.responseReceived":
                resp = params.get("response", {})
                status = resp.get("status", 0)
                status_text = resp.get("statusText", "")
                if status == 403 and status_text == "Blocked":
                    self.requests_blocked_403 += 1
            elif method == "Network.loadingFinished":
                req_id = params.get("requestId", "")
                key = (sid, req_id)
                if key in self.requests_started:
                    self.requests_finished.add(key)
                    enc = int(params.get("encodedDataLength", 0) or 0)
                    if enc > 0:
                        self.bytes_transferred += enc
            elif method == "Network.loadingFailed":
                req_id = params.get("requestId", "")
                key = (sid, req_id)
                if key in self.requests_started:
                    br = str(params.get("blockedReason") or "")
                    et = str(params.get("errorText") or "")
                    self.requests_failed[key] = f"{et} ({br})" if br else et

    def snapshot(self) -> dict[str, Any]:
        blocked_by_client = sum(
            1 for v in self.requests_failed.values()
            if "err_blocked_by_client" in v.lower()
        )
        return {
            "dcl_ms": round(self.dcl_ms, 1) if self.dcl_ms is not None else None,
            "load_ms": round(self.load_ms, 1) if self.load_ms is not None else None,
            "requests_total": len(self.requests_started),
            "requests_finished": len(self.requests_finished),
            "requests_failed": len(self.requests_failed),
            "requests_blocked_client": blocked_by_client,
            "requests_blocked_403": self.requests_blocked_403,
            "bytes_transferred": self.bytes_transferred,
            "kb_transferred": round(self.bytes_transferred / 1024.0, 1),
        }


# ---------------------------------------------------------------------------
# Single (case, site) measurement run
# ---------------------------------------------------------------------------

def warm_adblock_cache_dir() -> Path:
    """Downloads filter lists & compiles engine.cache once into a temp directory so benchmark runs
    measure steady-state cached engine startup (~4 ms) on fresh WebView2 profiles."""
    warm_dir = Path(tempfile.mkdtemp(prefix="sb_adblock_warm_"))
    port = find_free_port()
    proc = launch_simplebrowser("engine", warm_dir, port, "wait 15;dump ready;quit")
    try:
        cache_path = warm_dir / "adblock" / "engine.cache"
        dl = time.monotonic() + 45.0
        while time.monotonic() < dl:
            if cache_path.is_file() and cache_path.stat().st_size > 100_000:
                break
            if proc.poll() is not None:
                break
            time.sleep(0.3)
        if proc.poll() is None:
            kill_process_tree(proc.pid, proc)
    except Exception:
        if proc.poll() is None:
            kill_process_tree(proc.pid, proc)
        raise
    return warm_dir


def measure_one_run(
    case: str,
    site_key: str,
    url: str,
    expect_consent: bool,
    screenshot_path: Path | None = None,
    seed_adblock_dir: Path | None = None,
) -> dict[str, Any]:
    data_dir = Path(tempfile.mkdtemp(prefix=f"sb_adblock_{case}_{site_key}_"))
    port = find_free_port()
    proc: subprocess.Popen | None = None
    cdp: CdpClient | None = None

    try:
        if case == "engine" and seed_adblock_dir is not None and seed_adblock_dir.is_dir():
            shutil.copytree(seed_adblock_dir, data_dir / "adblock", dirs_exist_ok=True)

        t_launch = time.monotonic()
        if case == "brave":
            proc = launch_brave(data_dir, port)
        else:
            # For engine, give the background thread ~0.5s to verify the seeded engine.cache before opening about:blank
            script = "wait 0.5;open about:blank;dump ready;wait 3600" if case == "engine" else "open about:blank;dump ready;wait 3600"
            proc = launch_simplebrowser(case, data_dir, port, script)

        if case != "brave":
            dump_file = data_dir / "script_dump.jsonl"
            dl_ready = time.monotonic() + 30.0
            while time.monotonic() < dl_ready:
                if dump_file.is_file() and '"ready"' in dump_file.read_text(encoding="utf-8", errors="ignore"):
                    break
                time.sleep(0.1)

        page_target, _browser_ws = wait_for_cdp_page_target(port, timeout=30.0)
        startup_ms = round((time.monotonic() - t_launch) * 1000.0, 1)
        # Small pause on Brave first launch so default Shields component finishes initializing
        if case == "brave":
            time.sleep(2.0)
        cdp = CdpClient(page_target["webSocketDebuggerUrl"])
        cdp.send("Page.enable")
        cdp.send("Network.enable")
        cdp.send("Runtime.enable")
        try:
            cdp.send(
                "Target.setAutoAttach",
                {"autoAttach": True, "waitForDebuggerOnStart": False, "flatten": True},
            )
        except Exception:
            pass
        cdp.drain_events()

        tracker = PageMetricsTracker()
        tracker.reset()
        cdp.send("Page.navigate", {"url": url})

        # Wait for load event (up to 25s) + 3s settle for banners/scripts
        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            tracker.ingest(cdp.poll_events(0.25), cdp)
            if tracker.load_ms is not None:
                break
        # Settle 3s
        t_settle = time.monotonic() + 3.0
        while time.monotonic() < t_settle:
            tracker.ingest(cdp.poll_events(0.25), cdp)

        # Read PerformanceNavigationTiming as fallback/verification for DCL & load
        perf_timing = {}
        try:
            r = cdp.send(
                "Runtime.evaluate",
                {
                    "expression": (
                        "(() => { const n = performance.getEntriesByType('navigation')[0]; "
                        "if (!n) return {}; "
                        "return { dcl: n.domContentLoadedEventEnd, load: n.loadEventEnd, "
                        "url: location.href, title: document.title }; })()"
                    ),
                    "returnByValue": True,
                },
                timeout=5.0,
            )
            perf_timing = r.get("result", {}).get("value") or {}
        except Exception:
            pass

        before_net = tracker.snapshot()
        if perf_timing.get("dcl") and float(perf_timing["dcl"]) > 0:
            before_net["dcl_ms"] = round(float(perf_timing["dcl"]), 1)
        if perf_timing.get("load") and float(perf_timing["load"]) > 0:
            before_net["load_ms"] = round(float(perf_timing["load"]), 1)
        before_mem = sample_tree_memory(proc.pid)

        # Consent dialog handling
        consent_info: dict[str, Any] = {"clicked": False}
        if expect_consent:
            for _attempt in range(3):
                consent_info = try_click_consent_all_frames(cdp, tracker.attached_sessions)
                if consent_info.get("clicked"):
                    break
                tracker.ingest(cdp.poll_events(1.0), cdp)
            if consent_info.get("clicked"):
                # Wait up to 4s for post-consent ads/reload to start & settle
                t_after_click = time.monotonic() + 4.0
                while time.monotonic() < t_after_click:
                    tracker.ingest(cdp.poll_events(0.25), cdp)

        # Scroll down 3 screens via CDP (no global input!)
        for _ in range(3):
            try:
                cdp.send(
                    "Runtime.evaluate",
                    {"expression": "window.scrollBy(0, window.innerHeight);"},
                    timeout=4.0,
                )
            except Exception:
                pass
            t_s = time.monotonic() + 1.0
            while time.monotonic() < t_s:
                tracker.ingest(cdp.poll_events(0.25), cdp)

        # Wait 15s while sampling RAM every 1s
        pws_samples: list[float] = []
        commit_samples: list[float] = []
        proc_samples: list[int] = []
        for _ in range(15):
            t_tick = time.monotonic() + 1.0
            while time.monotonic() < t_tick:
                tracker.ingest(cdp.poll_events(0.2), cdp)
            m = sample_tree_memory(proc.pid)
            pws_samples.append(m["total_pws_mb"])
            commit_samples.append(m["total_commit_mb"])
            proc_samples.append(m["webview2_procs"] if case != "brave" else m["brave_procs"])

        after_net = tracker.snapshot()
        after_mem = sample_tree_memory(proc.pid)
        after_mem["pws_mean_last5_mb"] = round(statistics.mean(pws_samples[-5:]), 2)
        after_mem["commit_mean_last5_mb"] = round(statistics.mean(commit_samples[-5:]), 2)
        after_mem["procs_last"] = proc_samples[-1]

        # Optional screenshot (scroll back to top + 300px or top so hero + top ad slots show cleanly)
        if screenshot_path is not None:
            try:
                cdp.send("Runtime.evaluate", {"expression": "window.scrollTo(0, 0);"}, timeout=4.0)
                tracker.ingest(cdp.poll_events(1.0), cdp)
                shot = cdp.send("Page.captureScreenshot", {"format": "png"}, timeout=10.0)
                screenshot_path.parent.mkdir(parents=True, exist_ok=True)
                screenshot_path.write_bytes(base64.b64decode(shot["data"]))
            except Exception as e:
                print(f"  [warn] screenshot failed for {case}/{site_key}: {e}", flush=True)

        return {
            "case": case,
            "site": site_key,
            "url": url,
            "startup_ms": startup_ms,
            "page_title": perf_timing.get("title", ""),
            "final_url": perf_timing.get("url", ""),
            "consent": consent_info,
            "before": {"net": before_net, "mem": before_mem},
            "after": {"net": after_net, "mem": after_mem},
        }
    finally:
        if cdp is not None:
            cdp.close()
        if proc is not None:
            kill_process_tree(proc.pid, proc)
        time.sleep(0.5)
        shutil.rmtree(data_dir, ignore_errors=True)


# ---------------------------------------------------------------------------
# Probe: engine lifecycle diagnostics
# ---------------------------------------------------------------------------

def probe_engine() -> dict[str, Any]:
    """Tests engine first-start build, cached load, RAM delta, and drop on last web tab close."""
    data_dir = Path(tempfile.mkdtemp(prefix="sb_engine_probe_"))
    out: dict[str, Any] = {}

    try:
        for run_label, script in (
            (
                "first_start_build",
                "dump before_web;wait 12;open https://sv.wikipedia.org/wiki/Rust;wait 6;dump with_web;close_active;wait 4;dump after_close;quit",
            ),
            (
                "load_from_cache",
                "dump before_web;wait 1;open https://sv.wikipedia.org/wiki/Rust;wait 6;dump with_web;close_active;wait 4;dump after_close;quit",
            ),
        ):
            dump_file = data_dir / "script_dump.jsonl"
            dump_file.unlink(missing_ok=True)
            port = find_free_port()
            proc = launch_simplebrowser("engine", data_dir, port, script)
            try:
                proc.wait(timeout=60)
            finally:
                if proc.poll() is None:
                    kill_process_tree(proc.pid, proc)
            ram_log = data_dir / "ram.log"
            out[run_label] = {
                "dumps": [
                    json.loads(line)
                    for line in dump_file.read_text(encoding="utf-8").splitlines()
                    if line.strip()
                ]
                if dump_file.is_file()
                else [],
                "adblock_log_lines": [
                    line
                    for line in ram_log.read_text(encoding="utf-8").splitlines()
                    if "[adblock" in line or "[web]" in line
                ]
                if ram_log.is_file()
                else [],
            }
            time.sleep(0.5)
    finally:
        shutil.rmtree(data_dir, ignore_errors=True)

    return out


# ---------------------------------------------------------------------------
# Full Benchmark Orchestrator (alternating order, 2 runs + 3rd if >15% diff)
# ---------------------------------------------------------------------------

def pct_diff(a: float, b: float) -> float:
    avg = (a + b) / 2.0
    if avg <= 0:
        return 0.0
    return abs(a - b) / avg * 100.0


def run_benchmark(
    cases: list[str],
    sites_filter: list[str] | None,
    out_path: Path,
    shot_dir: Path,
    shot_suffix: str = "",
    no_third_run: bool = False,
) -> None:
    selected_sites = [s for s in SITES if not sites_filter or s[0] in sites_filter]
    all_runs: list[dict[str, Any]] = []

    warm_dir: Path | None = None
    seed_adblock_dir: Path | None = None
    if "engine" in cases:
        print("[Warmup] Fetching filter lists & building engine.cache once...", flush=True)
        warm_dir = warm_adblock_cache_dir()
        seed_adblock_dir = warm_dir / "adblock"

    try:
        # Alternate case order between run 1 and run 2 so time of day / ad load doesn't favour one
        run_orders = [
            list(cases),
            list(reversed(cases)),
        ]

        for run_idx, order in enumerate(run_orders, start=1):
            for case in order:
                for site_key, url, expect_consent in selected_sites:
                    shot_path = None
                    if run_idx == 1 and site_key in ("expressen", "aftonbladet"):
                        shot_path = shot_dir / f"{site_key}-{case}{shot_suffix}.png"
                    print(f"[Run {run_idx}] case={case} site={site_key} ...", flush=True)
                    res = measure_one_run(
                        case,
                        site_key,
                        url,
                        expect_consent,
                        screenshot_path=shot_path,
                        seed_adblock_dir=seed_adblock_dir,
                    )
                    res["run"] = run_idx
                    all_runs.append(res)
                    b_net = res["before"]["net"]
                    a_net = res["after"]["net"]
                    a_mem = res["after"]["mem"]
                    print(
                        f"  -> DCL={b_net['dcl_ms']}ms load={b_net['load_ms']}ms "
                        f"consent={res['consent'].get('clicked')} "
                        f"req={b_net['requests_total']}->{a_net['requests_total']} "
                        f"KB={b_net['kb_transferred']}->{a_net['kb_transferred']} "
                        f"PWS={a_mem['pws_mean_last5_mb']}MB Commit={a_mem['commit_mean_last5_mb']}MB "
                        f"procs={a_mem['procs_last']}",
                        flush=True,
                    )
                    out_path.parent.mkdir(parents=True, exist_ok=True)
                    out_path.write_text(json.dumps({"runs": all_runs}, indent=2), encoding="utf-8")

        if not no_third_run:
            for case in cases:
                for site_key, url, expect_consent in selected_sites:
                    pair = [r for r in all_runs if r["case"] == case and r["site"] == site_key]
                    if len(pair) != 2:
                        continue
                    r1, r2 = pair[0], pair[1]
                    diffs = {
                        "pws": pct_diff(r1["after"]["mem"]["pws_mean_last5_mb"], r2["after"]["mem"]["pws_mean_last5_mb"]),
                        "commit": pct_diff(r1["after"]["mem"]["commit_mean_last5_mb"], r2["after"]["mem"]["commit_mean_last5_mb"]),
                        "requests": pct_diff(r1["after"]["net"]["requests_total"], r2["after"]["net"]["requests_total"]),
                        "kb": pct_diff(r1["after"]["net"]["kb_transferred"], r2["after"]["net"]["kb_transferred"]),
                    }
                    max_diff = max(diffs.values())
                    if max_diff > 15.0:
                        print(
                            f"[Run 3 - variance {max_diff:.1f}% ({diffs})] case={case} site={site_key} ...",
                            flush=True,
                        )
                        res = measure_one_run(
                            case,
                            site_key,
                            url,
                            expect_consent,
                            screenshot_path=None,
                            seed_adblock_dir=seed_adblock_dir,
                        )
                        res["run"] = 3
                        all_runs.append(res)
                        a_net = res["after"]["net"]
                        a_mem = res["after"]["mem"]
                        print(
                            f"  -> req={a_net['requests_total']} KB={a_net['kb_transferred']} "
                            f"PWS={a_mem['pws_mean_last5_mb']}MB Commit={a_mem['commit_mean_last5_mb']}MB",
                            flush=True,
                        )
                        out_path.write_text(json.dumps({"runs": all_runs}, indent=2), encoding="utf-8")

        print(f"Benchmark complete! Saved {len(all_runs)} runs to {out_path}", flush=True)
    finally:
        if warm_dir is not None:
            shutil.rmtree(warm_dir, ignore_errors=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="SimpleBrowser ad-blocking measurement tool")
    parser.add_argument(
        "--mode",
        choices=["probe-engine", "benchmark"],
        default="benchmark",
    )
    parser.add_argument(
        "--cases",
        default="off,engine,brave",
        help="Comma-separated list of cases (off,engine,brave)",
    )
    parser.add_argument(
        "--sites",
        default="",
        help="Optional comma-separated site keys (expressen,aftonbladet,youtube,wikipedia)",
    )
    parser.add_argument(
        "--out",
        default=str(REPO_ROOT / "third_party" / "adblock" / "benchmark_results.json"),
    )
    parser.add_argument(
        "--screenshots",
        default=str(REPO_ROOT / "docs" / "adblock"),
    )
    parser.add_argument(
        "--shot-suffix",
        default="",
        help="Optional suffix before .png for saved screenshots (e.g. -final)",
    )
    parser.add_argument(
        "--no-third-run",
        action="store_true",
        help="Run strictly 2 runs per (case, site) without an automatic 3rd variance run",
    )
    args = parser.parse_args()

    valid_cases = {"off", "engine", "brave"}
    if args.mode == "probe-engine":
        res = probe_engine()
        out_p = Path(args.out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(res, indent=2), encoding="utf-8")
        print(json.dumps(res, indent=2))
    else:
        cases = [c.strip() for c in args.cases.split(",") if c.strip()]
        invalid = [c for c in cases if c not in valid_cases]
        if invalid:
            raise SystemExit(f"Unsupported case(s): {invalid}. Allowed: off, engine, brave")
        sites_filter = [s.strip() for s in args.sites.split(",") if s.strip()] or None
        run_benchmark(
            cases,
            sites_filter,
            Path(args.out),
            Path(args.screenshots),
            shot_suffix=args.shot_suffix,
            no_third_run=args.no_third_run,
        )


if __name__ == "__main__":
    main()
