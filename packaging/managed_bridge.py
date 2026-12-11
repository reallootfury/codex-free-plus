"""Local desktop-owned bridge lifecycle. No shell, credentials or raw logs."""
from __future__ import annotations

from collections import deque
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import threading
import time


LINE_LIMIT = 4096
EVENT_LIMIT = 64
STOP_TIMEOUT = 20
MAX_MANAGED_BRIDGES = 16
LIFECYCLE_PREFIXES = (b"Codex Free MCP Bridge (Rust) running on http://",
                      b"OpenAI Secure MCP Tunnel:", b"Tools loaded (")


def poll_interval_ms(status):
    # Transitions get a responsive poll; an already listening bridge does not
    # need four GUI updates per second. No polling is needed when stopped.
    return 250 if status in ("Starting", "Stopping", "Tunnel reconnecting") else 1000


def lifecycle_event(line):
    """Match the same public lifecycle markers as the native Mac manager."""
    # Most output is ordinary tracing text. Reject it before allocating a
    # stripped line or invoking the regex engine for a possible tool count.
    if not line.startswith(LIFECYCLE_PREFIXES):
        return None
    return _parse_lifecycle_event(line)


def _parse_lifecycle_event(line):
    line = line.rstrip(b"\r\n")
    if line.startswith(b"Codex Free MCP Bridge (Rust) running on http://"):
        return "Local server listening"
    if line == b"OpenAI Secure MCP Tunnel: ready" or line.startswith(b"OpenAI Secure MCP Tunnel: restarted;"):
        return "Tunnel ready (reported)"
    if line.startswith(b"OpenAI Secure MCP Tunnel: restart attempt "):
        return "Tunnel reconnecting"
    match = re.match(rb"Tools loaded \(([0-9]{1,9})\):", line)
    if match:
        return f"{int(match[1])} tools loaded"
    return None


def read_events(stream, emit):
    dropping = False
    readline = stream.readline
    while True:
        line = readline(LINE_LIMIT + 1)
        if not line:
            break
        if not dropping and len(line) <= LINE_LIMIT:
            # Ordinary tracing lines never enter the marker parser. Only
            # overlong lines need newline checks to track dropped fragments.
            if line.startswith(LIFECYCLE_PREFIXES):
                event = _parse_lifecycle_event(line)
                if event:
                    emit(event)
            continue
        dropping = not line.endswith(b"\n")


def port_occupied(port):
    if type(port) is not int or not 0 <= port <= 65535:
        raise ValueError("Configuration did not report a valid port")
    if not port:
        return False
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=.25):
            return True
    except OSError:
        # The server's bind remains authoritative, including races.
        return False


def _read_local_config(path):
    if not path:
        return None
    try:
        selected = Path(path)
        if not stat.S_ISREG(selected.stat().st_mode):
            return None
        with selected.open("rb") as stream:
            raw = stream.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024:
            return None
        value = json.loads(raw)
        return value if isinstance(value, dict) else None
    except (OSError, ValueError, UnicodeError):
        return None


def configured_port(path):
    """Read only the selected config's port; never return its credential data."""
    value = _read_local_config(path)
    port = value.get("port", 3000) if value is not None else None
    return port if type(port) is int and 0 <= port <= 65535 else None


def configured_tunnel_fingerprint(path):
    """Digest a selected config's tunnel ID for in-memory collision checks."""
    value = _read_local_config(path)
    tunnel = value.get("openaiTunnel") if value is not None else None
    identifier = tunnel.get("tunnelId") if isinstance(tunnel, dict) else None
    if isinstance(identifier, str) and re.fullmatch(r"tunnel_[a-z0-9]{32}", identifier):
        return hashlib.sha256(identifier.encode("ascii")).digest()
    return b""


def port_override(value):
    """Blank preserves the profile's port; explicit ports are unprivileged."""
    if value == "":
        return None
    if not isinstance(value, str) or not value.isascii() or not value.isdecimal() or len(value) > 5:
        raise ValueError("Port must be blank or a whole number from 1024 to 65535")
    port = int(value)
    if not 1024 <= port <= 65535:
        raise ValueError("Port must be blank or a whole number from 1024 to 65535")
    return port


class ListenerPortSnapshot:
    """One-entry advisory cache for the idle GUI worker, not launch validation."""
    def __init__(self):
        self.key = None
        self.port = None

    @staticmethod
    def fingerprint(path):
        info = Path(path).stat()
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("Not a configuration file")
        return (os.fspath(path), info.st_dev, info.st_ino, info.st_size,
                info.st_mtime_ns, info.st_ctime_ns)

    def read(self, path):
        try:
            key = self.fingerprint(path)
            if key == self.key:
                return self.port
            self.key = self.port = None
            port = configured_port(path)
            if port is not None and self.fingerprint(path) == key:
                self.key, self.port = key, port
                return port
        except (OSError, ValueError):
            self.key = self.port = None
        return None


def listener_status(path, default=None, override="", *, snapshot=None):
    port = port_override(override)
    if port is None:
        port = configured_port(path) if snapshot is None else snapshot.read(path)
    if port is None and default is not None and not Path(path).exists():
        port = default
    return port, bool(port and port_occupied(port))


def _signal_windows_console(handle):
    """Run in an isolated helper, never in the Tk process's console.

    The caller retains its Popen handle and created a dedicated console.
    CTRL_C is broadcast only inside that console, not the caller's terminal.
    """
    import ctypes
    from ctypes import wintypes
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.GetProcessId.argtypes = [wintypes.HANDLE]
    kernel.GetProcessId.restype = wintypes.DWORD
    kernel.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    kernel.WaitForSingleObject.restype = wintypes.DWORD
    pid = kernel.GetProcessId(handle)
    if not pid or kernel.WaitForSingleObject(handle, 0) != 258:
        return False
    kernel.FreeConsole.argtypes = []
    kernel.FreeConsole.restype = wintypes.BOOL
    kernel.AttachConsole.argtypes = [wintypes.DWORD]
    kernel.AttachConsole.restype = wintypes.BOOL
    kernel.SetConsoleCtrlHandler.argtypes = [ctypes.c_void_p, wintypes.BOOL]
    kernel.SetConsoleCtrlHandler.restype = wintypes.BOOL
    kernel.GetConsoleProcessList.argtypes = [ctypes.POINTER(wintypes.DWORD), wintypes.DWORD]
    kernel.GetConsoleProcessList.restype = wintypes.DWORD
    kernel.GenerateConsoleCtrlEvent.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel.GenerateConsoleCtrlEvent.restype = wintypes.BOOL
    kernel.FreeConsole()
    if not kernel.AttachConsole(pid):
        return False
    try:
        members = (wintypes.DWORD * 256)()
        count = kernel.GetConsoleProcessList(members, len(members))
        if not 0 < count <= len(members) or pid not in members[:count]:
            return False
        if not kernel.SetConsoleCtrlHandler(None, True) or kernel.WaitForSingleObject(handle, 0) != 258:
            return False
        return bool(kernel.GenerateConsoleCtrlEvent(0, 0))
    finally:
        kernel.FreeConsole()


def _request_windows_shutdown(child):
    # Pass a live process handle, rather than a potentially recycled PID.
    import ctypes
    from ctypes import wintypes
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel.CloseHandle.restype = wintypes.BOOL
    handle = kernel.OpenProcess(0x100000 | 0x1000, True, child.pid)
    if not handle:
        raise OSError("Cannot acquire managed process handle")
    try:
        startup = subprocess.STARTUPINFO()
        startup.lpAttributeList = {"handle_list": [handle]}
        result = subprocess.run([sys.executable, str(Path(__file__).resolve()),
            "--signal-owned-console", str(handle)], stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            startupinfo=startup, close_fds=True,
            creationflags=subprocess.CREATE_NO_WINDOW, timeout=5, check=False)
        if result.returncode and child.poll() is None:
            raise OSError("Console signal failed")
    finally:
        kernel.CloseHandle(handle)


class ManagedBridge:
    """Only manages the child launched by this object, not arbitrary PIDs."""
    def __init__(self):
        self.process = None
        self.reader = None
        self.stop_worker = None
        self.stop_deadline = None
        self.exit_observed_at = None
        self.events = deque(maxlen=EVENT_LIMIT)
        self.lock = threading.Lock()
        self.revision = 0
        self.status = "Stopped"
        self.tool_count = None

    def emit(self, event):
        with self.lock:
            self.events.append(event)
            self.revision += 1
            if self.process is not None and self.exit_observed_at is None and event.endswith(" tools loaded"):
                count = event.removesuffix(" tools loaded")
                if count.isascii() and count.isdecimal() and len(count) <= 9:
                    self.tool_count = int(count)
            if self.process is not None and self.exit_observed_at is None and self.stop_deadline is None and event in (
                    "Local server listening", "Tunnel ready (reported)", "Tunnel reconnecting"):
                self.status = event

    def snapshot(self):
        with self.lock:
            return self.status, self.revision, tuple(self.events)

    def state(self):
        with self.lock:
            return self.status, self.revision

    def active(self):
        return self.process is not None

    def available(self):
        return not (self.active() or (self.reader and self.reader.is_alive()) or
                    (self.stop_worker and self.stop_worker.is_alive()))

    def reset_inactive_summary(self):
        if not self.available():
            return False
        with self.lock:
            self.status = "Stopped"
            self.tool_count = None
            self.events.clear()
            self.revision += 1
        return True

    def start(self, args, cwd):
        if not self.available():
            raise ValueError("Previous managed session is still finishing")
        if "--require-authentication" not in args:
            raise ValueError("Authentication is required for managed launch")
        options = {}
        if os.name == "nt":
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = subprocess.SW_HIDE
            options.update(startupinfo=startup, creationflags=subprocess.CREATE_NEW_CONSOLE)
        else:
            options["start_new_session"] = True
        child = subprocess.Popen(args, cwd=cwd, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **options)
        self.process = child
        self.exit_observed_at = None
        with self.lock:
            self.status = "Starting"
            self.tool_count = None
            self.events.append("Started managed server process")
            self.revision += 1
        def drain():
            with child.stdout:
                try:
                    read_events(child.stdout, self.emit)
                except OSError:
                    self.emit("Session event stream closed")
        self.reader = threading.Thread(target=drain, daemon=True)
        self.reader.start()

    def stop(self):
        child = self.process
        if child is None or child.poll() is not None or self.stop_deadline is not None:
            return False
        if self.stop_worker and self.stop_worker.is_alive():
            return False
        with self.lock:
            self.stop_deadline = time.monotonic() + STOP_TIMEOUT
            self.status = "Stopping"
            self.events.append("Requested managed server shutdown")
            self.revision += 1
        def signal_child():
            try:
                if child.poll() is not None:
                    return
                if os.name == "nt":
                    _request_windows_shutdown(child)
                else:
                    child.terminate()
            except (OSError, subprocess.TimeoutExpired):
                self.emit("Shutdown signal could not be delivered; retry Stop")
                with self.lock:
                    self.stop_deadline = None
                    self.status = "Stop failed; process may still be active"
        self.stop_worker = threading.Thread(target=signal_child, daemon=True)
        self.stop_worker.start()
        return True

    def poll(self):
        child = self.process
        if child is None:
            return None
        code = child.poll()
        if code is not None:
            # Don't publish a new launch until the old pipe reader and signal
            # worker have retired. Never kill a separately launched bridge.
            if self.stop_worker and self.stop_worker.is_alive():
                return None
            reader_alive = self.reader and self.reader.is_alive()
            if reader_alive:
                if self.exit_observed_at is None:
                    self.exit_observed_at = time.monotonic()
                if time.monotonic() - self.exit_observed_at < 2:
                    return None
            self.process = None
            with self.lock:
                self.stop_deadline = None
                self.status = "Stopped" if code == 0 else f"Exited (status {code})"
                if reader_alive:
                    self.status = "Exited; previous event stream still open"
                self.events.append(f"Server exited with status {code}")
                self.revision += 1
            return code
        with self.lock:
            if self.stop_deadline is not None and time.monotonic() >= self.stop_deadline:
                self.stop_deadline = None
                self.status = "Stop timed out; process still active"
                self.events.append("Shutdown timed out; no forced termination")
                self.revision += 1
        return None


@dataclass(frozen=True)
class ManagedBridgeSession:
    bridge: ManagedBridge
    label: str
    port: int
    tunnel: bytes | None


class ManagedBridges:
    """Own concurrent children and select one for the panel's controls."""
    def __init__(self):
        self._sessions = {}
        self._selected_key = None
        self.selected = ManagedBridge()

    @staticmethod
    def config_key(path):
        if not path:
            return None
        try:
            return os.path.normcase(str(Path(path).resolve()))
        except (OSError, RuntimeError, ValueError):
            return None

    def select(self, path):
        key = self.config_key(path)
        if key == self._selected_key:
            return False
        self._selected_key = key
        session = self._sessions.get(key)
        self.selected = session.bridge if session else ManagedBridge()
        return True

    def active_for(self, path):
        session = self._sessions.get(self.config_key(path))
        return bool(session and session.bridge.active())

    def selects(self, path):
        return self._selected_key is not None and self.config_key(path) == self._selected_key

    def running(self):
        return tuple(session for session in self._sessions.values() if session.bridge.active())

    def start(self, args, cwd, *, configuration, port, tunnel, label):
        key = self.config_key(configuration)
        if key is None:
            raise ValueError("Select a valid configuration path.")
        if type(port) is not int or not 0 <= port <= 65535:
            raise ValueError("Configuration did not report a valid port.")
        self._prune_finished()
        if key in self._sessions:
            raise ValueError("The managed session is active or still finishing.")
        bridge = self.selected if key == self._selected_key else ManagedBridge()
        if len(self._sessions) >= MAX_MANAGED_BRIDGES:
            raise ValueError("Stop a managed session before starting another.")
        for session in self._sessions.values():
            if port and session.port == port:
                raise ValueError("Another managed profile is using the selected port.")
            if tunnel is not None and session.tunnel is not None:
                if not tunnel or not session.tunnel:
                    raise ValueError("Could not verify that the selected tunnel differs from a running profile.")
                if tunnel == session.tunnel:
                    raise ValueError("Another managed profile is using the selected tunnel.")
        bridge.start(args, cwd)
        self._sessions[key] = ManagedBridgeSession(bridge, label, port, tunnel)

    def _prune_finished(self):
        for key, session in tuple(self._sessions.items()):
            if session.bridge.available():
                del self._sessions[key]

    def poll(self):
        exited = {}
        for session in self._sessions.values():
            code = session.bridge.poll()
            if code is not None:
                exited[session.bridge] = code
        self._prune_finished()
        return exited

    def stop_all(self):
        for session in self.running():
            session.bridge.stop()


if __name__ == "__main__":
    if os.name != "nt" or len(sys.argv) != 3 or sys.argv[1] != "--signal-owned-console":
        sys.exit(2)
    try:
        handle = int(sys.argv[2])
        sys.exit(0 if 0 < handle < 2**64 and _signal_windows_console(handle) else 1)
    except (ValueError, OSError):
        sys.exit(1)
