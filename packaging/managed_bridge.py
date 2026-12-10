"""Local desktop-owned bridge lifecycle. No shell, credentials or raw logs."""
from collections import deque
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


def poll_interval_ms(status):
    # Transitions get a responsive poll; an already listening bridge does not
    # need four GUI updates per second. No polling is needed when stopped.
    return 250 if status in ("Starting", "Stopping", "Tunnel reconnecting") else 1000


def lifecycle_event(line):
    """Match the same public lifecycle markers as the native Mac manager."""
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
    while True:
        line = stream.readline(LINE_LIMIT + 1)
        if not line:
            break
        complete = line.endswith(b"\n")
        if not dropping and len(line) <= LINE_LIMIT:
            event = lifecycle_event(line)
            if event:
                emit(event)
        dropping = not complete and (dropping or len(line) > LINE_LIMIT)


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


def configured_port(path):
    """Read only the selected config's port; never return its credential data."""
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
        if not isinstance(value, dict):
            return None
        port = value.get("port", 3000)
        return port if type(port) is int and 0 <= port <= 65535 else None
    except (OSError, ValueError, UnicodeError):
        return None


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


def listener_status(path, default=None, override=""):
    port = port_override(override)
    if port is None:
        port = configured_port(path)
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

    def start(self, args, cwd):
        if self.process is not None or (self.reader and self.reader.is_alive()) or (
                self.stop_worker and self.stop_worker.is_alive()):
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


if __name__ == "__main__":
    if os.name != "nt" or len(sys.argv) != 3 or sys.argv[1] != "--signal-owned-console":
        sys.exit(2)
    try:
        handle = int(sys.argv[2])
        sys.exit(0 if 0 < handle < 2**64 and _signal_windows_console(handle) else 1)
    except (ValueError, OSError):
        sys.exit(1)
