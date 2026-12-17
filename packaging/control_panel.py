"""Optional, dependency-light Windows/Linux settings panel (Python 3 + Tk).

The panel manages its own authenticated bridge process, builds terminal
commands, and can explicitly register a browser helper. The bridge owns
its tunnel. The panel never stops an independently launched bridge.
"""
import json
import os
import platform
from pathlib import Path
import queue
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import uuid
from time import monotonic
from collections import deque
from managed_bridge import (ManagedBridges, configured_tunnel_fingerprint, port_occupied,
                            poll_interval_ms, listener_status, port_override, ListenerPortSnapshot)
from development_tools import (merge_config, desktop_provision_plan, desktop_failure,
                               install_desktop_reviewed, local_lookup, package_choices,
                               select_package_plan, refresh_windows_path, llvm_path_repair,
                               repair_llvm_path, stream_install_step, reviewed_inventory_rows, mcp_inventory,
                               mcp_editor, MCP_EDITOR_FIELDS, connection_inventory, connection_display_name,
                               local_connection_key, connection_inspection)
from functools import lru_cache
from desktop_style import DesktopStyle, set_scrollbar, update_event_text

# Desktop UI release; independent of the selected bridge and preference schema.
PANEL_VERSION = "1.3.31"
PANEL_BUILD = "180"
PANEL_IDENTITY = f"v{PANEL_VERSION} · build {PANEL_BUILD}"

class InstallOutput:
    """Bounded local worker-to-Tk output; no persistent log or idle worker."""
    def __init__(self):
        self.lock = threading.Lock()
        self.chunks = deque(maxlen=32)
        self.dropped = False
        self.pending_chars = 0

    def append(self, value):
        if not value:
            return
        # Plain text only. Do not interpret terminal control sequences.
        value = re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]", "", value)
        value = value.replace("\r\n", "\n").replace("\r", "\n")
        with self.lock:
            if len(value) > 4096 or len(self.chunks) == self.chunks.maxlen:
                self.dropped = True
            chunk = value[-4096:]
            if len(self.chunks) == self.chunks.maxlen:
                self.pending_chars -= len(self.chunks.popleft())
            self.chunks.append(chunk)
            self.pending_chars += len(chunk)
            # Retain only characters that can survive the next drain.
            while self.pending_chars > 32768:
                self.dropped = True
                excess = self.pending_chars - 32768
                first = self.chunks[0]
                if len(first) <= excess:
                    self.pending_chars -= len(self.chunks.popleft())
                else:
                    self.chunks[0] = first[excess:]
                    self.pending_chars -= excess

    def drain(self):
        with self.lock:
            value = "".join(self.chunks)
            if self.dropped:
                value = "[Earlier pending output omitted]\n" + value
            self.chunks.clear()
            self.dropped = False
            self.pending_chars = 0
        return value

TOOL_PURPOSES = {
    "git": "Version control", "python": "Python development", "python3": "Python development",
    "node": "JavaScript runtime", "npm": "JavaScript packages", "rg": "Fast source search",
    "cargo": "Rust development", "rustc": "Rust compiler", "cmake": "Build configuration",
    "ninja": "Fast incremental builds", "make": "Build automation", "clang": "C/C++ compiler",
    "jq": "JSON processing", "ccache": "C/C++ compiler cache", "sccache": "Shared compiler cache",
    "hyperfine": "Benchmarking", "shellcheck": "Shell script checks", "uv": "Python package management",
    "cargo-nextest": "Parallel Rust tests", "cargo-audit": "Dependency security checks",
    "cargo-bloat": "Binary size analysis", "cargo-llvm-lines": "Compiler code size analysis",
    "samply": "CPU profiling",
}

PRESETS = {
    "lightweight": (4, 2, 4, 512, 32, 1, 30, 16384),
    "balanced": (8, 6, 8, 4096, 128, 2, 60, 32768),
    "heavy": (10, 8, 10, 8192, 256, 3, 90, 65536),
}
FIELDS = (
    ("scanSlots", "Scan workers", 1, 32),
    ("batchJobs", "Batch jobs", 1, 8),
    ("readJobs", "Read jobs", 1, 16),
    ("literalIndexFiles", "Literal cache entries", 0, 8192),
    ("repositoryIndexMib", "Repository index MiB", 16, 1024),
    ("lspIdleMax", "Idle language servers", 0, 4),
    ("lspIdleSeconds", "Language server idle seconds", 0, 300),
    ("maxToolOutputTokens", "Output tokens", 1024, 65536),
)
CATALOG_STARTUP = {"Use configuration": None, "At startup": False, "On first use": True}

# Shared semantic roles, not per-widget color overrides.
PANEL_PALETTES = {
    # Match SwiftUI InterfaceMetrics; secondary colors remain contrast-tested.
    "Light": dict(surface="#FFFFFF", rail="#F4F4F4", fg="#191919",
                  muted="#595959", line="#DEDEDE", accent="#262626",
                  hover="#404040", selected="#E5E5E5", on_accent="#FFFFFF",
                  strong="#777777", inset="#F8F8F8", canvas="#FAFAFA"),
    "Dark": dict(surface="#222222", rail="#161616", fg="#F2F2F2",
                 muted="#B0B0B0", line="#383838", accent="#E0E0E0",
                 hover="#F5F5F5", selected="#333333", on_accent="#181818",
                 strong="#858585", inset="#1D1D1D", canvas="#191919"),
}
INVENTORY_COLORS = {
    "Light": dict(ready="#17652D", missing="#A12525", attention="#805500"),
    "Dark": dict(ready="#84DB99", missing="#FF9292", attention="#F4CB70"),
}


def inventory_status(row):
    if row["availability"] == "Not found":
        return "missing"
    if row["availability"] == "Found on PATH" and row["permission"] == "Allowed":
        return "ready"
    return "attention"


PAGE_INSET, SECTION_GAP, CARD_INSET, SIDEBAR_WIDTH, SIDEBAR_INSET = 24, 16, 16, 224, 12
PAGE_TITLES = {
    "Workspace": ("Engineering workspace", "Local bridge and resource management"),
    "Profiles": ("Bridge connections", "Each connection can back a separate ChatGPT plugin. Click its name to open its workspace."),
    "Integrations": ("Attached tools", "MCP integrations share their parent bridge's ChatGPT plugin and tunnel. They are not separate connections."),
    "Performance": ("Performance", "Tune the next launch without rewriting your server configuration."),
    "Memory": ("Memory & conversation archive", "Inspect local archive health and connect your browser companion."),
    "Storage": ("Storage & maintenance", "Inspect disk capacity and archive usage without deleting files."),
    "Diagnostics": ("Diagnostics", "Validate effective settings and test local recall."),
    "Settings": ("Settings", "Manage appearance and command access."),
}


def format_bytes(value):
    if type(value) is not int or not 0 <= value <= 2**64 - 1:
        return "Not measured"
    if value < 1024:
        return f"{value} B"
    for unit in ("KiB", "MiB", "GiB", "TiB"):
        value /= 1024
        if value < 1024 or unit == "TiB":
            return f"{value:.1f} {unit}"


def make_overrides(profile, values, adaptive=True, telemetry=False, catalog_startup="Use configuration"):
    if profile not in (*PRESETS, "custom"):
        raise ValueError("Invalid profile")
    result = {"workloadProfile": profile, "adaptiveWorkers": bool(adaptive),
              "telemetry": bool(telemetry)}
    if catalog_startup not in CATALOG_STARTUP:
        raise ValueError("Invalid private MCP startup setting")
    if (defer := CATALOG_STARTUP[catalog_startup]) is not None:
        result["deferCatalogStartup"] = defer
    for key, label, low, high in FIELDS:
        n = int(values[key])
        if not low <= n <= high:
            raise ValueError(f"{label} must be {low}..{high}")
        result[key] = n
    return result


def make_args(binary, project, config, overrides=None, mode="serve", port=""):
    args = [str(binary)]
    if mode == "quickstart":
        args += ["quickstart"]
    if project:
        args += ["--work-dir", str(project)]
    if config:
        args += ["--config", str(config)]
    selected = port_override(port)
    if selected is not None:
        args += ["--port", str(selected)]
    if mode != "quickstart":
        if overrides is not None:
            args += ["--performance-overrides", json.dumps(overrides, separators=(",", ":"))]
        args += ["--check-config"] if mode == "validate" else ["--require-authentication"]
    return args


def terminal_command(args, windows=False):
    if windows:
        # PowerShell literals; no interpolated variables or shell evaluation.
        return "& " + " ".join("'" + arg.replace("'", "''") + "'" for arg in args)
    return shlex.join(args)


def parse_report(stdout):
    for line in reversed(stdout.splitlines()):
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict) and value.get("valid") is True:
            # Only expose known, nonsensitive values from the report.
            names = ("version", "platform", "arch", "nativeTools", "port",
                     "tunnelConfigured", "bearerConfigured", "executionMode",
                     "allowedCommands", "readOnlyRootCount", "profile", "scanSlots", "batchJobs",
                     "readJobs", "literalIndexFiles", "repositoryIndexMib",
                     "adaptiveWorkers", "deferCatalogStartup", "maxToolOutputTokens")
            return {k: value[k] for k in names if k in value}
    raise ValueError("Server did not return a valid configuration report")


def parse_memory_report(stdout):
    value = json.loads(stdout)
    if not isinstance(value, dict) or type(value.get("transcripts_enabled")) is not bool:
        raise ValueError("Server did not return a valid memory report")
    names = ("persistent_memory_enabled", "transcripts_enabled", "recall_allowed", "archive_recall_allowed",
             "transcript_records", "conversations", "browser_records", "browser_conversations",
             "browser_message_ids", "browser_edited_ids", "browser_unrecognized_records",
             "host_completeness_verified",
             "archive_quota_bytes", "database_bytes", "reusable_page_bytes", "over_quota")
    result = {key: value[key] for key in names if key in value and
              (value[key] is None or type(value[key]) in (bool, int))}
    working = value.get("working")
    if isinstance(working, dict):
        result["working"] = {
            key: working[key] for key in ("payload_bytes", "quota_bytes", "recoverable_notes", "has_plan", "has_handoff")
            if key in working and (working[key] is None or type(working[key]) in (bool, int))}
    return result


def memory_health_summary(report):
    def flag(key):
        value = report.get(key)
        return "Enabled" if value is True else "Disabled" if value is False else "Unknown"
    messages = report.get("browser_message_ids")
    saved = str(messages) if report.get("recall_allowed") is True and type(messages) is int and messages >= 0 else "Not inspected"
    summary = (f"Project memory: {flag('persistent_memory_enabled')}\n"
            f"Transcript access: {flag('transcripts_enabled')}\n"
            f"Effective recall: {flag('recall_allowed')}\n"
            f"Committed browser message IDs: {saved}\n"
            "Host history completeness: Not verified")
    quota, used, reusable = (report.get(k) for k in
                            ("archive_quota_bytes", "database_bytes", "reusable_page_bytes"))
    def valid_bytes(value):
        return type(value) is int and 0 <= value <= 2**64 - 1
    working = report.get("working")
    if isinstance(working, dict):
        permitted = report.get("persistent_memory_enabled") is True
        count, payload, limit = (working.get(k) for k in
                                 ("recoverable_notes", "payload_bytes", "quota_bytes"))
        summary += "\nWorking notes: " + (str(count) if permitted and valid_bytes(count) else "Not inspected")
        if permitted and valid_bytes(payload):
            summary += "\nWorking payload: " + format_bytes(payload) + " / " + format_bytes(limit)
            if valid_bytes(limit) and limit > 0:
                summary += f" ({100 * payload / limit:.1f}%)"
            if valid_bytes(limit) and payload > limit:
                summary += "\nWorking notes exceed configured quota."
        else:
            summary += "\nWorking payload: Not inspected"
        for label, key in (("Saved plan", "has_plan"), ("Continuation checkpoint", "has_handoff")):
            present = working.get(key) if permitted else None
            summary += "\n" + label + ": " + ("Present" if present is True else "Absent" if present is False else "Not inspected")
    archive_allowed = report.get("archive_recall_allowed", report.get("recall_allowed"))
    if "archive_recall_allowed" in report:
        summary += "\nArchive access: " + flag("archive_recall_allowed")
    summary += "\nArchive quota: " + format_bytes(quota)
    if archive_allowed is not True or not valid_bytes(used):
        return summary + "\nPage usage: Not inspected"
    summary += "\nDatabase pages: " + format_bytes(used)
    if valid_bytes(quota) and quota > 0:
        summary += f" ({100 * used / quota:.1f}% of quota)"
    summary += "\nReusable pages: " + (format_bytes(reusable) if valid_bytes(reusable)
                                      and reusable <= used else "Not measured")
    if report.get("over_quota") is True or (valid_bytes(quota) and used > quota):
        summary += "\nExisting database exceeds configured quota."
    return summary + "\nSQLite main database pages only; not remaining message capacity."


def memory_args(binary, project, config):
    return [str(binary), "context-history", "memory-health", "--work-dir", str(project),
            "--config", str(config)]


def probe_args(binary, project, config, conversation, query, budget):
    if not query.strip() or "\0" in query or len(query.encode("utf-8")) > 1024:
        raise ValueError("Enter a recall query of 1–1024 UTF-8 bytes")
    if budget not in (4096, 8192, 32768):
        raise ValueError("Choose a supported context budget")
    return [str(binary), "context-history", "chat-preview", "--conversation", conversation,
            "--context-bytes", str(budget), "--include-project-memory", "--metadata-only",
            "--work-dir", str(project), "--config", str(config)]


def parse_probe_report(stdout, budget):
    def integer(value, low, high):
        return type(value) is int and low <= value <= high
    value = json.loads(stdout)
    if (not isinstance(value, dict) or value.get("local_only") is not True or
            value.get("project_memory_sent") is not False or
            not integer(value.get("context_bytes"), budget, budget) or
            not integer(value.get("encoded_input_bytes"), 2, budget) or
            type(value.get("project_memory_in_preview")) is not bool or
            not all(integer(value.get(k), 0, 2**53-1) for k in
                    ("omitted_prior_turns", "compacted_prior_turns"))):
        raise ValueError("Invalid local recall metadata")
    counts = value.get("evidence_counts")
    keys = ("task_matches", "history_matches", "transcript_matches", "archive_notes")
    extra = ("semantic_matches", "terminology_matches")
    if (not isinstance(counts, dict) or not all(integer(counts.get(k), 0, 64) for k in keys) or
            not all(integer(counts.get(k, 0), 0, counts["transcript_matches"]) for k in extra) or
            sum(counts.get(k, 0) for k in extra) > counts["transcript_matches"] or
            value.get("evidence_scope") not in ("none", "transcript", "context")):
        raise ValueError("Invalid recall evidence counts")
    result = {k: value[k] for k in ("local_only", "project_memory_sent",
              "project_memory_in_preview", "context_bytes", "encoded_input_bytes",
              "omitted_prior_turns", "compacted_prior_turns", "evidence_scope")}
    result["evidence_counts"] = {k: counts[k] for k in (*keys, *extra) if k in counts}
    # Only bounded, recognized metadata is displayed; prompt and archive text
    # are neither stored in preferences nor included in the report.
    if value.get("stem_status") == "unavailable":
        result["stem_status"] = "unavailable"
    if value.get("semantic_scan_scope") in ("recent_index_window", "recent_and_lexical_candidates"):
        result["semantic_scan_scope"] = value["semantic_scan_scope"]
    if integer(value.get("semantic_older_candidate_chunks"), 0, 1024):
        result["semantic_older_candidate_chunks"] = value["semantic_older_candidate_chunks"]
    return result


def default_workspace(script, windows=None):
    """Prefer an in-place checkout over a portable sibling executable."""
    if windows is None:
        windows = os.name == "nt"
    folder = Path(script).resolve().parent
    name = "codex-free.exe" if windows else "codex-free"
    if folder.name == "packaging" and (folder.parent / "Cargo.toml").is_file():
        return folder.parent / "target" / "release" / name, folder.parent
    return folder / name, None


def capture_registration_args(script, binary, project, config, browser, extension_id, windows=None):
    if windows is None:
        windows = os.name == "nt"
    if browser not in ("chrome", "chromium", "edge") or not re.fullmatch("[a-p]{32}", extension_id):
        raise ValueError("Choose a browser and enter its 32-character unpacked extension ID")
    folder = Path(script).resolve().parent
    checkout = folder.name == "packaging" and (folder.parent / "Cargo.toml").is_file()
    capture = folder / "chatgpt_capture" if checkout else folder / "packaging/chatgpt_capture"
    installer = capture / "install_native_host.py"
    if not installer.is_file() or not (capture / "extension/manifest.json").is_file():
        raise ValueError("Browser companion files are unavailable")
    interpreter = Path(sys.executable)
    if windows and interpreter.name.lower() == "pythonw.exe":
        interpreter = interpreter.with_name("python.exe")
        if not interpreter.is_file():
            raise ValueError("Console Python interpreter is unavailable")
    args = [str(interpreter), str(installer), "--browser", browser, "--extension-id", extension_id,
            "--executable", str(binary), "--project", str(project), "--config", str(config)]
    if windows:
        launcher = (capture / "windows-launcher/target/release/codex-free-capture-launcher.exe"
                    if checkout else folder / "codex-free-capture-launcher.exe")
        if not launcher.is_file():
            raise ValueError("Build the native Windows capture launcher first")
        args += ["--windows-launcher", str(launcher)]
    return args + ["--confirm"]


def operation_directory(args, mode):
    flag = "--project" if mode == "register" else "--work-dir"
    return args[args.index(flag)+1]


def checked_locations(binary, project, config, *, allow_missing_config=False):
    if not binary or not Path(binary).is_file():
        raise ValueError("Select the server executable")
    if not project or not Path(project).is_dir():
        raise ValueError("Select a workspace directory")
    if not config:
        raise ValueError("Select a configuration path")
    if not allow_missing_config and not Path(config).is_file():
        raise ValueError("Create a configuration with Quickstart first")
    return tuple(Path(value).resolve() for value in (binary, project, config))


def bridge_arguments(locations, overrides, mode, port):
    args = make_args(*locations, overrides, mode)
    selected_port = port_override(port)
    return args + (["--port", str(selected_port)] if selected_port is not None else [])


def run_local_check(args, mode, original_query=None):
    try:
        if mode == "start":
            selected_config = args[args.index("--config") + 1]
            config_stamp = ListenerPortSnapshot.fingerprint(selected_config)
        checked = subprocess.run(args, cwd=operation_directory(args, mode),
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, input=original_query,
            encoding="utf-8", errors="replace", timeout=30, check=False,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        if checked.returncode:
            return None
        result = ({"registered": True} if mode == "register" else
                  parse_memory_report(checked.stdout) if mode in ("memory", "storage") else
                  parse_probe_report(checked.stdout, int(args[args.index("--context-bytes")+1])) if mode == "probe" else
                  parse_report(checked.stdout))
        if mode == "start":
            result["portOccupied"] = port_occupied(result.get("port"))
            result["configStamp"] = config_stamp
            result["tunnelFingerprint"] = (configured_tunnel_fingerprint(selected_config)
                                           if result.get("tunnelConfigured") is True else None)
        if mode == "storage":
            result["workspace_free_bytes"] = shutil.disk_usage(operation_directory(args, mode)).free
        return result
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


PREF_LIMIT = 32768
PAGES = tuple(PAGE_TITLES)
LEGACY_PAGES = {"Context & memory": "Memory", "Server events": "Workspace", "Desktop Assistant": "Workspace"}


def default_preferences(script):
    binary, project = default_workspace(script)
    return {"version": 1, "binary": str(binary), "project": str(project or ""),
            "config": os.environ.get("CODEX_FREE_CONFIG") or str(Path.home() / ".codex-free/codex.config.json"),
            "appearance": "Light", "page": "Profiles", "override": False,
            "profile": "balanced", "adaptive": True, "telemetry": False,
            "catalog_startup": "Use configuration",
            "browser": "chrome", "extension_id": "", "development_port": "",
            "server_profiles": {},
            "values": dict(zip((f[0] for f in FIELDS), PRESETS["balanced"]))}


SERVER_PROFILE_FIELDS = ("binary", "project", "config", "development_port")


def validate_server_profiles(profiles):
    if not isinstance(profiles, dict) or len(profiles) > 16:
        raise ValueError("Expected at most 16 saved server profiles")
    result = {}
    for name, value in profiles.items():
        if (not isinstance(name, str) or not name or name != name.strip()
                or len(name.encode("utf-8")) > 64 or not name.isprintable()
                or not isinstance(value, dict) or set(value) != set(SERVER_PROFILE_FIELDS)):
            raise ValueError("Invalid saved server profile")
        for key in SERVER_PROFILE_FIELDS[:-1]:
            path = value[key]
            if (not isinstance(path, str) or len(path.encode("utf-8")) > 4096
                    or not path.isprintable() or not Path(path).is_absolute()):
                raise ValueError("Saved profiles require absolute paths")
        port_override(value["development_port"])
        result[name] = dict(value)
    return result


def validate_preferences(value, defaults):
    if not isinstance(value, dict) or type(value.get("version")) is not int or value["version"] != 1:
        raise ValueError("Unsupported preferences format")
    result = {**defaults, **{k: v for k, v in value.items() if k in defaults}}
    if isinstance(result["page"], str):
        result["page"] = LEGACY_PAGES.get(result["page"], result["page"])
    for key in ("binary", "project", "config", "extension_id"):
        item = result[key]
        if not isinstance(item, str) or len(item) > 4096 or "\0" in item or "\n" in item or "\r" in item:
            raise ValueError("Invalid preference text")
    for key, choices in (("appearance", ("Light", "Dark")), ("page", PAGES),
                         ("profile", (*PRESETS, "custom")), ("browser", ("chrome", "chromium", "edge")),
                         ("catalog_startup", CATALOG_STARTUP)):
        if result[key] not in choices:
            raise ValueError("Invalid preference selection")
    for key in ("override", "adaptive", "telemetry"):
        if type(result[key]) is not bool:
            raise ValueError("Invalid preference toggle")
    port_override(result["development_port"])
    result["server_profiles"] = validate_server_profiles(result["server_profiles"])
    if result["extension_id"] and not re.fullmatch("[a-p]{1,32}", result["extension_id"]):
        raise ValueError("Extension ID uses at most 32 characters (a–p)")
    if not isinstance(result["values"], dict):
        raise ValueError("Invalid performance preferences")
    merged = {**defaults["values"], **result["values"]}
    for key, *_ in FIELDS:
        if type(merged[key]) is not int and not (isinstance(merged[key], str) and re.fullmatch("[0-9]{1,6}", merged[key])):
            raise ValueError("Performance values must be whole numbers")
    checked = make_overrides(result["profile"], merged)
    result["values"] = {key: checked[key] for key, *_ in FIELDS}
    return result


class PreferenceStore:
    """Atomic, bounded local UI preferences; never reads/writes bridge config."""
    def __init__(self, path, defaults):
        self.path = Path(path)
        self.defaults = defaults
        self.raw = None
        self.value = defaults
        self.error = None
        try:
            self.raw = self._read()
            if self.raw is not None:
                self.value = validate_preferences(json.loads(self.raw), defaults)
        except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError) as exc:
            self.error = "Preferences could not be loaded. Preserve or rename the existing preferences file before saving."

    def _read(self):
        try:
            info = self.path.lstat()
            if not stat.S_ISREG(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
                raise ValueError("Refusing nonregular preferences file")
            with self.path.open("rb") as stream:
                raw = stream.read(PREF_LIMIT + 1)
        except FileNotFoundError:
            return None
        if len(raw) > PREF_LIMIT:
            raise ValueError("Preferences exceed size limit")
        return raw

    def save(self, value):
        if self.error:
            raise ValueError(self.error)
        value = validate_preferences(value, self.defaults)
        # Equal in-memory preferences are not necessarily equal on disk.
        # Avoid claiming success after another panel changed or removed them.
        if self._read() != self.raw:
            raise ValueError("Preferences changed elsewhere. Reopen the panel before saving.")
        if value == self.value and self.raw is not None and not ({"desktop_port", "preview_fps", "preview_duration", "preview_transport"} & json.loads(self.raw).keys()) and json.loads(self.raw).get("page") != "Desktop Assistant":
            return False
        raw = (json.dumps(value, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
        if len(raw) > PREF_LIMIT:
            raise ValueError("Preferences exceed size limit")
        self.path.parent.mkdir(parents=True, exist_ok=True)
        fd, name = tempfile.mkstemp(prefix=".panel-", suffix=".tmp", dir=self.path.parent)
        temp = Path(name)
        try:
            with os.fdopen(fd, "wb") as stream:
                stream.write(raw)
                stream.flush()
                os.fsync(stream.fileno())
            if self._read() != self.raw:
                raise ValueError("Preferences changed elsewhere. Reopen the panel before saving.")
            os.replace(temp, self.path)
        finally:
            temp.unlink(missing_ok=True)
        self.raw, self.value = raw, value
        return True


def build_panel(root, preferences_path=None):
    import tkinter as tk
    from tkinter import ttk, filedialog, messagebox, font, simpledialog

    defaults = default_preferences(__file__)
    store = PreferenceStore(preferences_path or Path.home() / ".codex-free/control-panel.json", defaults)
    saved = store.value
    root.title(f"Codex Free Plus — {PANEL_IDENTITY}")
    root.minsize(900, 590)
    root.geometry("1040x740")
    root.columnconfigure(1, weight=1)
    root.rowconfigure(0, weight=1)
    style = ttk.Style(root)
    style.theme_use("clam")
    design = DesktopStyle(root, style)
    family = font.nametofont("TkDefaultFont", root=root).actual("family")
    if os.name == "nt" and family != "Segoe UI" and "Segoe UI" in font.families(root):
        family = "Segoe UI"

    binary = tk.StringVar(value=saved["binary"])
    project = tk.StringVar(value=saved["project"])
    config = tk.StringVar(value=saved["config"])
    appearance = tk.StringVar(value=saved["appearance"])
    page_name = tk.StringVar(value=saved["page"])
    profile = tk.StringVar(value=saved["profile"])
    override = tk.BooleanVar(value=saved["override"])
    adaptive = tk.BooleanVar(value=saved["adaptive"])
    telemetry = tk.BooleanVar(value=saved["telemetry"])
    catalog_startup = tk.StringVar(value=saved["catalog_startup"])
    browser = tk.StringVar(value=saved["browser"])
    extension_id = tk.StringVar(value=saved["extension_id"])
    development_port_setting = tk.StringVar(value=saved["development_port"])
    server_profiles = dict(saved["server_profiles"])
    server_profile_name = tk.StringVar()
    selected_server_profile = None
    switching_profile = False
    workspace_fields = {key: saved[key] for key in SERVER_PROFILE_FIELDS}
    selected_profile_label = tk.StringVar(value="Workspace")
    values = {key: tk.StringVar(value=str(saved["values"][key])) for key, *_ in FIELDS}
    variables = dict(binary=binary, project=project, config=config, appearance=appearance,
                     page=page_name, profile=profile, override=override, adaptive=adaptive,
                     telemetry=telemetry, catalog_startup=catalog_startup, browser=browser, extension_id=extension_id,
                     development_port=development_port_setting)
    status = tk.StringVar(value="Validate the selected bridge before starting.")
    managed = ManagedBridges()
    managed.select(config.get())
    manager = managed.selected
    managed_status = tk.StringVar(value="Managed server stopped")
    operation_busy = False
    launch_batch = None
    launch_epoch = 0
    pending_start = False
    restarting = None
    closing = False
    process_timer = None
    listener_timer = None
    integration_timer = None
    listener_results = queue.Queue(maxsize=1)
    listener_busy = False
    listener_snapshot = ListenerPortSnapshot()
    external_listener = False
    operation_timer = None
    layout_timer = None
    traces = []
    last_event_revision = -1
    last_events = ()
    last_control_state = None
    save_status = tk.StringVar(value=store.error or ("Preferences restored" if store.raw else "Preferences save automatically"))
    sidebar = ttk.Frame(root, style="Sidebar.TFrame", padding=SIDEBAR_INSET, width=SIDEBAR_WIDTH)
    sidebar.grid(row=0, column=0, sticky="nsw")
    sidebar.pack_propagate(False)
    brand = ttk.Label(sidebar, text=" Codex Free Plus", style="Brand.TLabel", compound="left")
    brand.pack(anchor="w", padx=8, pady=(16, 4))
    ttk.Label(sidebar, text=PANEL_IDENTITY, style="SideMuted.TLabel").pack(anchor="w", padx=8, pady=(0, 24))
    ttk.Label(sidebar, text="WORKSPACE TOOLS", style="SideEyebrow.TLabel").pack(anchor="w", pady=(0, 8))
    content = ttk.Frame(root, style="Canvas.TFrame")
    content.grid(row=0, column=1, sticky="nsew")
    content.columnconfigure(0, weight=1)
    content.rowconfigure(1, weight=1)
    server_bar = ttk.Frame(content, style="Canvas.TFrame", padding=(PAGE_INSET, 12))
    server_bar.grid(row=0, column=0, sticky="ew")
    server_bar.columnconfigure(0, weight=1)
    connection_picker = ttk.Combobox(server_bar, state="readonly", width=22,
                                     values=("Default workspace", *(f"Saved: {name}" for name in sorted(server_profiles))))
    connection_picker.current(0)
    connection_picker.grid(row=0, column=0, sticky="w")
    def choose_connection(_event=None):
        # Use the index so a saved profile named Workspace is not confused
        # with the original workspace.
        index = connection_picker.current()
        names = sorted(server_profiles)
        if index == 0:
            change_server_profile("workspace")
        elif 0 < index <= len(names):
            server_profile_name.set(names[index - 1])
            change_server_profile("load")
        refresh_connection_picker()
    def refresh_connection_picker():
        names = sorted(server_profiles)
        choices = ("Default workspace", *(f"Saved: {name}" for name in names))
        if tuple(connection_picker.cget("values")) != choices:
            connection_picker.configure(values=choices)
        index = names.index(selected_server_profile) + 1 if selected_server_profile in names else 0
        if connection_picker.current() != index:
            connection_picker.current(index)
    connection_picker.bind("<<ComboboxSelected>>", choose_connection)
    ttk.Label(server_bar, textvariable=managed_status, style="CanvasMuted.TLabel", wraplength=240).grid(row=1, column=0, sticky="w")
    server_actions = ttk.Frame(server_bar, style="Canvas.TFrame")
    server_actions.grid(row=0, column=1, sticky="e", padx=(10, 0))
    # One shared scroll viewport, not one canvas per page. Persistent chrome
    # stays visible at short window heights and high display scaling.
    viewport = ttk.Frame(content, style="Canvas.TFrame")
    viewport.grid(row=1, column=0, sticky="nsew")
    viewport.columnconfigure(0, weight=1)
    viewport.rowconfigure(0, weight=1)
    page_canvas = tk.Canvas(viewport, borderwidth=0, highlightthickness=0, width=1, height=1)
    page_canvas.grid(row=0, column=0, sticky="nsew")
    page_scroll = ttk.Scrollbar(viewport, orient="vertical", command=page_canvas.yview)
    page_scroll.grid(row=0, column=1, sticky="ns")
    horizontal_scroll = ttk.Scrollbar(viewport, orient="horizontal", command=page_canvas.xview)
    horizontal_scroll.grid(row=1, column=0, sticky="ew")
    horizontal_scroll.grid_remove()
    page_canvas.configure(yscrollcommand=lambda a,b:set_scrollbar(page_scroll,a,b),
                          xscrollcommand=lambda a,b:set_scrollbar(horizontal_scroll,a,b))
    page_host = ttk.Frame(page_canvas, style="Canvas.TFrame")
    # Keep the canvas item at its natural width. Pinning it prevents Tk from
    # resizing the window when a child's requested width grows in place.
    page_window = page_canvas.create_window(0, 0, anchor="nw", window=page_host)
    last_viewport_width = None
    last_view_bounds = None
    def fit_view():
        nonlocal layout_timer, last_viewport_width, last_view_bounds
        layout_timer = None
        available = page_canvas.winfo_width()
        if available <= 1:
            return
        if last_viewport_width != available:
            page_host.columnconfigure(0, minsize=available)
            last_viewport_width = available
        bounds = page_canvas.bbox(page_window)
        if not bounds:
            return
        # Rare high-DPI fallback. Normal window sizes use vertical scroll only.
        if bounds[2] - bounds[0] > available:
            if not horizontal_scroll.winfo_manager():
                horizontal_scroll.grid()
        elif horizontal_scroll.winfo_manager():
            horizontal_scroll.grid_remove()
        if bounds != last_view_bounds:
            page_canvas.configure(scrollregion=bounds)
            last_view_bounds = bounds
    def schedule_fit(_event=None):
        nonlocal layout_timer
        if layout_timer is None:
            layout_timer = root.after_idle(fit_view)
    page_canvas.bind("<Configure>", schedule_fit)
    page_host.bind("<Configure>", schedule_fit)
    def inside_page(widget):
        return str(widget).startswith(str(page_host) + ".")
    def scroll_page(event):
        if event.widget is not page_canvas and not inside_page(event.widget):
            return
        # Native input and log scrolling must not be intercepted.
        if isinstance(event.widget, (tk.Text, ttk.Spinbox, ttk.Combobox, ttk.Entry, ttk.Treeview)):
            return
        direction = -1 if getattr(event, "num", None) == 4 or getattr(event, "delta", 0) > 0 else 1
        page_canvas.yview_scroll(direction * 3, "units")
        return "break"
    for sequence in ("<MouseWheel>", "<Button-4>", "<Button-5>"):
        root.bind(sequence, scroll_page, add="+")
    def reveal_focus(event):
        widget = event.widget
        if not inside_page(widget):
            return
        top = widget.winfo_rooty() - page_host.winfo_rooty()
        start = page_canvas.canvasy(0)
        height = page_canvas.winfo_height()
        total = page_host.winfo_height()
        if total > height:
            if top < start:
                page_canvas.yview_moveto(max(0, top - 8) / total)
            elif top + widget.winfo_height() > start + height:
                page_canvas.yview_moveto(max(0, top + widget.winfo_height() - height + 8) / total)
        left = widget.winfo_rootx() - page_host.winfo_rootx()
        start_x = page_canvas.canvasx(0)
        width = page_canvas.winfo_width()
        total_width = page_host.winfo_width()
        if total_width > width:
            if left < start_x:
                page_canvas.xview_moveto(max(0, left - 8) / total_width)
            elif left + widget.winfo_width() > start_x + width:
                page_canvas.xview_moveto(max(0, left + widget.winfo_width() - width + 8) / total_width)
    root.bind("<FocusIn>", reveal_focus, add="+")
    pages, nav = {}, {}
    for name in PAGES:
        page = ttk.Frame(page_host, style="Canvas.TFrame")
        page.columnconfigure(0, weight=1)
        heading = ttk.Frame(page, style="Canvas.TFrame")
        heading.grid(row=0, column=0, sticky="ew", pady=(0, SECTION_GAP))
        heading.columnconfigure(0, weight=1)
        title, subtitle = PAGE_TITLES[name]
        ttk.Label(heading, text=title, style="Title.TLabel", wraplength=530, justify="left").grid(row=0, column=0, sticky="w")
        ttk.Label(heading, text=subtitle, style="CanvasMuted.TLabel", wraplength=500,
                  justify="left").grid(row=1, column=0, sticky="w", pady=(4, 0))
        pages[name] = page
        page.bind("<Configure>", schedule_fit)

    shown_page = None
    def select_page(name):
        nonlocal shown_page
        if name not in pages:
            return
        if shown_page == name:
            return
        if shown_page is not None:
            if shown_page == "Profiles":
                tunnel_key.set("")
            pages[shown_page].grid_remove()
            nav[shown_page].configure(style="Nav.TButton")
            nav[shown_page].configure(image=design.icon(shown_page,"nav"))
        pages[name].grid(row=0, column=0, sticky="ew", padx=PAGE_INSET, pady=PAGE_INSET)
        nav[name].configure(style="Selected.Nav.TButton")
        nav[name].configure(image=design.icon(name,"selected"))
        shown_page = name
        if page_name.get() != name:
            page_name.set(name)
        page_canvas.yview_moveto(0)
        page_canvas.xview_moveto(0)
        schedule_fit()
        if name == "Workspace":
            refresh_events()
        elif name == "Integrations":
            root.after_idle(lambda: refresh_connections() if shown_page == "Integrations" and not closing and not integration_busy else None)
        elif name == "Profiles":
            root.after_idle(lambda: refresh_connections() if shown_page == "Profiles" and not closing and not integration_busy else None)

    for index, name in enumerate(PAGES, 1):
        nav[name] = ttk.Button(sidebar, text=f"  { {'Profiles': 'Connections', 'Integrations': 'Attached tools'}.get(name, name)}", compound="left", style="Nav.TButton",
                               command=lambda n=name: select_page(n))
        nav[name].pack(fill="x", pady=2)
        root.bind(f"<Alt-Key-{index}>", lambda event, n=name: select_page(n))
    ttk.Frame(sidebar, style="Sidebar.TFrame").pack(fill="both", expand=True)
    ttk.Separator(sidebar).pack(fill="x", padx=8, pady=(0, 12))
    ttk.Label(sidebar, textvariable=managed_status, style="SideMuted.TLabel",
              wraplength=SIDEBAR_WIDTH - 2 * SIDEBAR_INSET).pack(anchor="w", pady=(0, 8))

    def group(parent, row, title, *, title_action=None, title_enabled=True):
        panel = ttk.Frame(parent, style="Card.TFrame", padding=CARD_INSET)
        panel.grid(row=row, column=0, sticky="ew", pady=(0, SECTION_GAP))
        panel.columnconfigure(1, weight=1)
        if title_action is None:
            heading = ttk.Label(panel, text=title, style="Section.TLabel")
        else:
            heading = ttk.Button(panel, text=title, style="ConnectionTitle.TButton",
                                 command=title_action, state="normal" if title_enabled else "disabled")
        heading.grid(row=0, column=0, columnspan=3, sticky="w", pady=(0, 8))
        ttk.Frame(panel, height=4).grid(row=1, column=0, columnspan=3, sticky="ew")
        return panel

    workspace = pages["Workspace"]
    def metric_pair(parent, row, left, right):
        pair = ttk.Frame(parent, style="Canvas.TFrame")
        pair.grid(row=row, column=0, sticky="ew", pady=(0, SECTION_GAP))
        for index, (label, variable) in enumerate((left, right)):
            pair.columnconfigure(index, weight=1, uniform="metric")
            tile = ttk.Frame(pair, style="Card.TFrame", padding=CARD_INSET)
            tile.grid(row=0, column=index, sticky="nsew", padx=(0, CARD_INSET) if index == 0 else 0)
            ttk.Label(tile, text=label, style="Muted.TLabel").pack(anchor="w")
            ttk.Label(tile, textvariable=variable, style="Metric.TLabel", wraplength=260).pack(anchor="w", pady=(6, 0))
    process_metric = tk.StringVar(value="Stopped")
    tools_metric = tk.StringVar(value="Not inspected")
    metric_pair(workspace, 2, ("Managed process", process_metric), ("Tools reported by bridge", tools_metric))
    overview = group(workspace, 3, "Selected workspace")
    ttk.Label(overview, textvariable=project, wraplength=510, justify="left").grid(row=2, column=0, columnspan=3, sticky="w")
    ttk.Button(overview, text="Workspace & profiles", command=lambda: select_page("Profiles")).grid(row=3, column=0, sticky="w", pady=(12, 0))
    ttk.Button(overview, text="Manage attached tools", command=lambda: select_page("Integrations")).grid(row=3, column=1, columnspan=2, sticky="w", pady=(12, 0))
    running_profiles = tk.StringVar()
    running_profiles_label = ttk.Label(overview, textvariable=running_profiles, wraplength=510, justify="left")
    running_profiles_label.grid(row=4, column=0, columnspan=3, sticky="w", pady=(12, 0))
    running_profiles_label.grid_remove()
    integration_selection = group(pages["Integrations"], 2, "Parent connection")
    ttk.Label(integration_selection, textvariable=config, wraplength=510, justify="left").grid(
        row=2, column=0, columnspan=3, sticky="w")
    ttk.Label(integration_selection, textvariable=selected_profile_label).grid(row=3, column=0, sticky="w", pady=(8, 0))
    integration_profile_combo = ttk.Combobox(integration_selection, textvariable=server_profile_name,
                                            values=tuple(sorted(server_profiles)), state="readonly")
    integration_profile_combo.grid(row=4, column=0, columnspan=2, sticky="ew", pady=(6, 0))
    def load_integration_profile():
        if not integration_busy and change_server_profile("load"):
            inspect_integrations()

    integration_load_button = ttk.Button(integration_selection, text="Load & inspect",
                                         command=load_integration_profile)
    integration_load_button.grid(row=4, column=2, sticky="w", padx=(8, 0), pady=(6, 0))
    ttk.Label(integration_selection, text="All tools below belong to this connection. "
              "Switching the parent does not start or stop any server.", style="Muted.TLabel",
              wraplength=510, justify="left").grid(row=5, column=0, columnspan=3, sticky="w", pady=(8, 0))
    manage_profiles_button = ttk.Button(integration_selection, text="Manage connections", command=lambda: select_page("Profiles"))
    manage_profiles_button.grid(row=6, column=0, sticky="w", pady=(8, 0))
    def load_workspace_and_inspect():
        if not integration_busy and change_server_profile("workspace"):
            inspect_integrations()
    integration_workspace_button = ttk.Button(integration_selection, text="Select workspace & inspect",
                                              command=load_workspace_and_inspect)
    integration_workspace_button.grid(row=6, column=1, columnspan=2, sticky="e", pady=(8, 0))
    integration_group = group(pages["Integrations"], 3, "Tools attached to the selected connection")
    integration_overview_status = tk.StringVar(value="Inspect all local bridge connections to discover external MCP servers.")
    # The optional overview lists possible parent bridges, not additional tools.
    overview_group = group(pages["Integrations"], 6, "Other local bridge connections")
    overview_visible = tk.BooleanVar(value=False)
    overview_body = ttk.Frame(overview_group, style="Card.TFrame")
    overview_body.columnconfigure(0, weight=1)
    def toggle_overview():
        if overview_visible.get():
            overview_body.grid(row=3, column=0, columnspan=3, sticky="ew")
            if not integration_busy:
                refresh_connections()
        else:
            overview_body.grid_remove()
        schedule_fit()
    ttk.Checkbutton(overview_group, text="Show possible parent connections", variable=overview_visible,
                    command=toggle_overview).grid(row=2, column=0, columnspan=3, sticky="w")
    ttk.Label(overview_body, textvariable=integration_overview_status, style="Muted.TLabel",
              wraplength=510, justify="left").grid(row=0, column=0, sticky="w")
    integration_overview = ttk.Treeview(overview_body, columns=("connection", "count", "servers"), show="headings", height=4)
    for column, label, width in (("connection", "Connection", 160), ("count", "External", 70), ("servers", "MCP servers", 230)):
        integration_overview.heading(column, text=label)
        integration_overview.column(column, width=width, minwidth=55, stretch=column != "count")
    integration_overview.grid(row=1, column=0, sticky="ew", pady=(6, 0))
    overview_scroll = ttk.Scrollbar(overview_body, orient="vertical", command=integration_overview.yview)
    overview_scroll.grid(row=1, column=1, sticky="ns", pady=(6, 0))
    integration_overview.configure(yscrollcommand=overview_scroll.set)
    integration_overview_signature = None
    def render_integration_overview(rows, labels, workspace_path):
        nonlocal integration_overview_signature
        values = []
        for row in rows:
            name = connection_display_name(row, labels.get(row["path"]) or
                                           ("Codex-Free-Plus" if row["path"] == workspace_path and not row["integrations"] else None))
            summary = ", ".join(row["integrations"]) or "No external MCP servers"
            if row["total"] > len(row["integrations"]):
                summary += f' (+{row["total"] - len(row["integrations"])} more)'
            values.append((name, str(row["total"]) if row["readable"] else "-", summary if row["readable"] else "Configuration unavailable"))
        if values != integration_overview_signature:
            integration_overview.delete(*integration_overview.get_children())
            for value in values:
                integration_overview.insert("", "end", values=value)
            integration_overview_signature = values
        integration_overview_status.set(f'{len(rows)} local configurations; {sum(row["total"] for row in rows)} configured external servers. Not a live connectivity check.')
    integration_overview_button = ttk.Button(overview_body, text="Refresh connection list", command=lambda: refresh_connections())
    integration_overview_button.grid(row=2, column=0, sticky="w", pady=8)
    integration_status = tk.StringVar(value="Inspect the selected configuration on demand.")
    ttk.Label(integration_group, textvariable=integration_status, style="Muted.TLabel",
              wraplength=510, justify="left").grid(row=8, column=0, columnspan=3, sticky="w")
    integration_rows = ttk.Treeview(integration_group, columns=("name", "state", "transport", "mode"),
                                    show="headings", height=7)
    for column, label, width in (("name", "Integration", 146), ("state", "State", 86),
                                 ("transport", "Transport", 86), ("mode", "Exposure", 88)):
        integration_rows.heading(column, text=label)
        integration_rows.column(column, width=width, minwidth=65, stretch=True)
    integration_rows.grid(row=10, column=0, columnspan=3, sticky="ew", pady=(8, 0))
    integration_scroll = ttk.Scrollbar(integration_group, orient="vertical", command=integration_rows.yview)
    integration_scroll.grid(row=10, column=3, sticky="ns", pady=(8, 0))
    integration_rows.configure(yscrollcommand=integration_scroll.set)
    integration_generation = 0
    integration_busy = False

    def invalidate_integrations(*_):
        nonlocal integration_generation
        integration_generation += 1
        integration_rows.delete(*integration_rows.get_children())
        integration_status.set("Configuration changed. Inspect again.")

    def display_integrations(report):
        integration_rows.delete(*integration_rows.get_children())
        if report["issue"] is not None:
            integration_status.set("Could not inspect the selected integration configuration.")
            return
        names = report.get("names", [])
        editor_combo.configure(values=tuple(name for name in names if name is not None))
        for entry in report["rows"]:
            name = names[entry["index"] - 1] if entry["index"] <= len(names) else None
            label = name or entry.get("preset") or f'Entry {entry["index"]}'
            enabled = entry["enabled"]
            state = "Invalid" if entry["issue"] or enabled is None else "Enabled" if enabled else "Disabled"
            integration_rows.insert("", "end", values=(label, state, entry["transport"], entry["exposure"]),
                                    tags=("editable",) if name else ())
        integration_status.set("No explicit MCP entries in this configuration. Select the bridge profile that owns the integration."
                               if report["total"] == 0 else
                               f'Showing {len(report["rows"])} of {report["total"]} configured entries. Live connectivity is not checked.')

    def inspect_integrations():
        nonlocal integration_busy, integration_timer
        if integration_busy:
            return
        selected, generation = config.get(), integration_generation
        integration_busy = True
        integration_button.state(["disabled"])
        refresh_server_controls()
        integration_status.set("Inspecting local configuration...")
        results = queue.Queue(maxsize=1)
        def worker():
            try:
                report = mcp_inventory(selected, local_names=True)
            except (OSError, ValueError, RuntimeError):
                report = {"issue": True}
            results.put(report)
        def poll():
            nonlocal integration_busy, integration_timer
            integration_timer = None
            try:
                report = results.get_nowait()
            except queue.Empty:
                integration_timer = root.after(100, poll)
                return
            integration_busy = False
            integration_button.state(["!disabled"])
            refresh_server_controls()
            if generation != integration_generation:
                return
            display_integrations(report)
        threading.Thread(target=worker, daemon=True).start()
        integration_timer = root.after(100, poll)

    integration_button = ttk.Button(integration_group, text="Refresh attached tools", command=inspect_integrations)
    integration_button.grid(row=9, column=0, sticky="w", pady=(8, 0))
    traces.append((config, config.trace_add("write", invalidate_integrations)))
    roblox_group = group(pages["Integrations"], 4, "Add an attached tool")
    ttk.Label(roblox_group, text="Choose a local executable, a remote HTTP endpoint, or an application-specific preset. "
              "Enter a name for custom servers. Existing ChatGPT plugins are not automatically imported; select their bridge configuration. "
              "For Roblox, enable Studio as MCP server on the native host.",
              wraplength=510, justify="left").grid(row=2, column=0, columnspan=3, sticky="w")
    ttk.Button(roblox_group, text="Connections", command=lambda: select_page("Profiles")).grid(
        row=3, column=0, sticky="w", pady=(8, 0))
    editor_group = group(pages["Integrations"], 5, "Edit an attached tool")
    editor_name = tk.StringVar()
    editor_status = tk.StringVar(value="Enter a new name or list existing entries, then load the form.")
    editor_fields = {key: tk.StringVar() for key in MCP_EDITOR_FIELDS}
    editor_fields["transport"].set("stdio")
    editor_fields["mode"].set("direct")
    editor_fields["disabled"].set("false")
    editor_loaded = None
    ttk.Label(editor_group, text="Integration name").grid(row=2, column=0, sticky="w")
    editor_combo = ttk.Combobox(editor_group, textvariable=editor_name)
    editor_combo.grid(row=2, column=1, columnspan=2, sticky="ew", pady=4)
    editor_controls = [editor_combo]
    editor_buttons = {}
    def editor_request(action, preset=False):
        nonlocal integration_busy, integration_timer, editor_loaded
        if integration_busy or operation_busy or closing:
            return
        selected, name, generation = config.get(), editor_name.get(), integration_generation
        request = {"action": action, "name": name}
        if preset:
            request["preset"] = preset
        if action in ("save", "remove"):
            if not editor_loaded or editor_loaded[:2] != (selected, name):
                editor_status.set("Load this entry before saving or removing it.")
                return
            request["revision"] = editor_loaded[2]
            if action == "save":
                request["fields"] = {key: var.get() for key, var in editor_fields.items()}
            if len(json.dumps(request, ensure_ascii=False).encode("utf-8")) > 1024:
                editor_status.set("Form exceeds the 1 KiB editor request limit; use the configuration file for large entries.")
                return
            if not messagebox.askyesno("Apply MCP change?", "Change this selected configuration? Only trust servers you intend to run. A backup is retained. Restart this bridge and refresh client tools afterward. No server is started now.", parent=root):
                return
        integration_busy = True
        integration_button.state(["disabled"])
        refresh_server_controls()
        for widget in editor_controls:
            widget.state(["disabled"])
        editor_status.set("Reading local configuration…" if action in ("list", "load") else "Saving local configuration…")
        results = queue.Queue(maxsize=1)
        def worker():
            try:
                results.put(mcp_editor(selected, request))
            except (OSError, ValueError, RuntimeError, TypeError, AttributeError):
                results.put(None)
        def poll_editor():
            nonlocal integration_busy, integration_timer, editor_loaded
            integration_timer = None
            try:
                result = results.get_nowait()
            except queue.Empty:
                integration_timer = root.after(50, poll_editor)
                return
            integration_busy = False
            integration_button.state(["!disabled"])
            for widget in editor_controls:
                widget.state(["!disabled"])
            refresh_server_controls()
            if generation != integration_generation or selected != config.get():
                editor_loaded = None
                return
            if result is None:
                editor_loaded = None
                editor_status.set("Operation failed. Check the fields, permissions and selected file, or reload after a change.")
            elif action == "list":
                editor_combo.configure(values=result["names"])
                editor_status.set(f'{len(result["names"])} of {result["total"]} explicit entries. Select a name and load it.')
            elif action == "load":
                for key, value in result["fields"].items():
                    editor_fields[key].set(value)
                editor_loaded = (selected, name, result["revision"])
                editor_status.set(("Existing entry loaded. " if result["exists"] else "New entry ready. ") + ("Additional protected settings will be preserved. " if result["protected"] else "") + "Review fields, then save.")
            else:
                editor_loaded = None
                editor_status.set("No changes. No restart or backup needed." if result.get("unchanged") else
                                  "Saved with backup. Restart the selected bridge and refresh client tools when ready.")
                editor_combo.configure(values=())
                display_integrations(result["inventory"])
        threading.Thread(target=worker, daemon=True).start()
        integration_timer = root.after(50, poll_editor)

    def roblox_preset():
        if platform.system() == "Linux":
            editor_status.set("Roblox Studio runs on the Windows/macOS host. Select its native bridge, not WSL/Linux.")
            return
        editor_name.set("Roblox_Studio")
        editor_request("load", preset=True)

    setup_choice = tk.StringVar(value="Custom local (stdio)")
    setup_picker = ttk.Combobox(roblox_group, textvariable=setup_choice, state="readonly",
                               values=("Custom local (stdio)", "Custom remote (HTTP)", "Roblox Studio",
                                       "GitHub (read-only HTTP)", "Playwright (isolated browser)"))
    setup_picker.grid(row=4, column=0, columnspan=2, sticky="ew", pady=(8, 0))
    def load_setup():
        choice = setup_choice.get()
        if choice == "Roblox Studio":
            roblox_preset()
        elif choice == "GitHub (read-only HTTP)":
            editor_name.set("GitHub")
            editor_request("load", preset="github")
        elif choice == "Playwright (isolated browser)":
            editor_name.set("Playwright")
            editor_request("load", preset="playwright")
        else:
            editor_request("load", preset="http" if choice == "Custom remote (HTTP)" else False)
    ttk.Button(roblox_group, text="Load setup", command=load_setup).grid(
        row=4, column=2, sticky="w", padx=(8, 0), pady=(8, 0))
    ttk.Label(roblox_group, text="GitHub and Playwright are disabled draft templates until explicitly enabled. Set up dependencies and credential references before launching.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=5, column=0, columnspan=3, sticky="w", pady=6)

    def edit_selected_integration(_event=None):
        selection = integration_rows.selection()
        if selection and "editable" in integration_rows.item(selection[0], "tags") and not integration_busy:
            editor_name.set(integration_rows.item(selection[0], "values")[0])
            editor_request("load")

    integration_rows.bind("<Double-1>", edit_selected_integration)
    integration_rows.bind("<Return>", edit_selected_integration)
    ttk.Button(integration_group, text="Edit selected", command=edit_selected_integration).grid(
        row=3, column=1, sticky="w", padx=(8, 0), pady=(8, 0))

    for column, (label, callback) in enumerate((("List entries", lambda: editor_request("list")),
                                                 ("Load / new", lambda: editor_request("load")),
                                                 ("Roblox preset", roblox_preset))):
        widget = ttk.Button(editor_group, text=label, command=callback)
        widget.grid(row=3, column=column, sticky="w", pady=6)
        editor_controls.append(widget)
        editor_buttons[label] = widget
    editor_labels = (("transport", "Transport", ("stdio", "http")), ("command", "Executable", None),
                     ("args", "Arguments (JSON array)", None), ("cwd", "Working directory", None),
                     ("url", "HTTP endpoint", None), ("bearerTokenEnvVar", "Token environment variable", None),
                     ("mode", "Exposure", ("direct", "gateway", "catalog")),
                     ("disabled", "Disabled", ("false", "true")), ("tools", "Allowed tools (JSON array)", None),
                     ("startupTimeoutSec", "Startup timeout (s)", None), ("toolTimeoutSec", "Tool timeout (s)", None))
    for row, (key, label, choices) in enumerate(editor_labels, 4):
        ttk.Label(editor_group, text=label).grid(row=row, column=0, sticky="w", pady=3)
        widget = (ttk.Combobox(editor_group, textvariable=editor_fields[key], values=choices, state="readonly") if choices
                  else ttk.Entry(editor_group, textvariable=editor_fields[key]))
        widget.grid(row=row, column=1, columnspan=2, sticky="ew", pady=3)
        editor_controls.append(widget)
    ttk.Label(editor_group, text="Local details only. Do not enter literal passwords or tokens. Existing environment/header settings are preserved. Leave optional fields blank for defaults. No connection is launched by saving.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=15, column=0, columnspan=3, sticky="w", pady=8)
    for column, (label, action) in enumerate((("Review & save", "save"), ("Remove entry", "remove"))):
        widget = ttk.Button(editor_group, text=label, command=lambda a=action: editor_request(a))
        widget.grid(row=16, column=column, sticky="w", pady=4)
        editor_controls.append(widget)
        editor_buttons[label] = widget
    ttk.Label(editor_group, textvariable=editor_status, wraplength=510, justify="left").grid(row=17, column=0, columnspan=3, sticky="w", pady=6)
    def reset_editor(*_):
        nonlocal editor_loaded
        editor_loaded = None
        editor_name.set("")
        editor_combo.configure(values=())
        for var in editor_fields.values():
            var.set("")
        editor_status.set("Configuration changed. Load an entry from this profile.")
    traces.append((config, config.trace_add("write", reset_editor)))
    settings = pages["Settings"]
    appearance_group = group(settings, 2, "Appearance")
    ttk.Label(appearance_group, text="Theme").grid(row=2, column=0, sticky="w")
    ttk.Combobox(appearance_group, width=17, values=("Light", "Dark"),
                 textvariable=appearance, state="readonly").grid(row=2, column=1, sticky="w", padx=12)
    ttk.Button(appearance_group, text="Manage workspace and profiles", command=lambda: select_page("Profiles")).grid(
        row=3, column=0, columnspan=3, sticky="w", pady=(8, 0))
    locations = group(pages["Profiles"], 3, "Bridge configuration")
    for row, (label, var, directory) in enumerate(
        (("Server binary", binary, False), ("Workspace", project, True), ("Configuration", config, False)), 2
    ):
        ttk.Label(locations, text=label).grid(row=row, column=0, sticky="w", pady=7)
        ttk.Entry(locations, textvariable=var).grid(row=row, column=1, sticky="ew", padx=12)
        def choose(v=var, d=directory):
            selected = filedialog.askdirectory(parent=root) if d else filedialog.askopenfilename(parent=root)
            if selected:
                v.set(selected)
        ttk.Button(locations, text="Browse…", command=choose).grid(row=row, column=2)
    ttk.Label(locations, text="Development port").grid(row=5, column=0, sticky="w", pady=7)
    development_port_entry = ttk.Entry(locations, textvariable=development_port_setting, width=12)
    development_port_entry.grid(row=5, column=1, sticky="w", padx=12)
    ttk.Label(locations, text="Blank uses the profile’s port. Use Copy Start for terminal launches to match these settings.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=7,column=0,columnspan=3,sticky="w",pady=(4,8))
    ttk.Label(locations, text="Saved server profiles").grid(row=8, column=0, sticky="w", pady=7)
    server_profile_combo = ttk.Combobox(locations, textvariable=server_profile_name,
                                       values=tuple(sorted(server_profiles)))
    server_profile_combo.grid(row=8, column=1, columnspan=2, sticky="ew", padx=12)
    profile_actions = ttk.Frame(locations)
    profile_actions.grid(row=9, column=0, columnspan=3, sticky="w")
    profile_buttons = []
    for label, action in (("Save current profile", "save"), ("Load profile", "load"), ("Copy start", "copy"), ("Remove profile", "remove")):
        button = ttk.Button(profile_actions, text=label, command=lambda a=action: change_server_profile(a))
        button.pack(side="left", padx=(0, 8))
        profile_buttons.append(button)
    ttk.Label(locations, text="Load a profile to control its server. Other managed profiles keep running. Each needs a separate configuration, listener and tunnel.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=10,column=0,columnspan=3,sticky="w",pady=(4,8))
    ttk.Label(locations, textvariable=selected_profile_label).grid(row=11, column=0, sticky="w")
    workspace_button = ttk.Button(locations, text="Select workspace", command=lambda: change_server_profile("workspace"))
    workspace_button.grid(row=11, column=1, sticky="w")
    ttk.Label(locations, text="Workspace preferences save automatically. To update a named profile, use Save current profile.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=12, column=0, columnspan=3, sticky="w", pady=(8, 0))
    tunnel_group = group(pages["Profiles"], 4, "Native tunnel setup")
    advanced_visible = tk.BooleanVar(value=False)
    def toggle_connection_settings():
        if advanced_visible.get():
            locations.grid()
            tunnel_group.grid()
        else:
            locations.grid_remove()
            tunnel_group.grid_remove()
            tunnel_key.set("")
        schedule_fit()
    ttk.Checkbutton(pages["Profiles"], text="Show advanced connection settings",
                    variable=advanced_visible, command=toggle_connection_settings).grid(
        row=2, column=0, sticky="w", pady=(0, SECTION_GAP))
    locations.grid_remove()
    tunnel_group.grid_remove()
    tunnel_id, tunnel_key, tunnel_ref = (tk.StringVar() for _ in range(3))
    tunnel_legacy = tk.BooleanVar(value=False)
    tunnel_status = tk.StringVar(value="Load the selected configuration before setup.")
    tunnel_loaded = None
    ttk.Label(tunnel_group, textvariable=selected_profile_label, style="Section.TLabel").grid(row=2, column=0, columnspan=2, sticky="w")
    ttk.Label(tunnel_group, textvariable=config, style="Muted.TLabel", wraplength=510, justify="left").grid(row=3, column=0, columnspan=3, sticky="w")
    ttk.Separator(tunnel_group).grid(row=4, column=0, columnspan=3, sticky="ew", pady=9)
    ttk.Label(tunnel_group, text="1. Tunnel", style="Section.TLabel").grid(row=5, column=0, columnspan=3, sticky="w")
    ttk.Label(tunnel_group, text="Tunnel ID", style="Muted.TLabel").grid(row=7, column=0, columnspan=3, sticky="w", pady=(6, 2))
    ttk.Entry(tunnel_group, textvariable=tunnel_id).grid(row=8, column=0, columnspan=3, sticky="ew")
    ttk.Separator(tunnel_group).grid(row=9, column=0, columnspan=3, sticky="ew", pady=9)
    ttk.Label(tunnel_group, text="2. Runtime authentication", style="Section.TLabel").grid(row=10, column=0, columnspan=3, sticky="w")
    ttk.Label(tunnel_group, text="Use a runtime key with Tunnels Read + Use. Do not paste credentials into ChatGPT.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=11, column=0, columnspan=3, sticky="w")
    for row, (label, var) in ((13, ("New runtime API key (optional)", tunnel_key)), (15, ("Credential reference", tunnel_ref))):
        ttk.Label(tunnel_group, text=label, style="Muted.TLabel").grid(row=row, column=0, columnspan=3, sticky="w", pady=(6, 2))
        ttk.Entry(tunnel_group, textvariable=var, show="*" if var is tunnel_key else "").grid(
            row=row+1, column=0, columnspan=3, sticky="ew")
    ttk.Label(tunnel_group, text="Leave the new key blank to reuse env:NAME / file:absolute-path. Existing keys stay hidden.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=17, column=0, columnspan=3, sticky="w")
    ttk.Checkbutton(tunnel_group, text="Replace legacy HTTP API key authentication with native tunnel",
                    variable=tunnel_legacy).grid(row=18, column=0, columnspan=3, sticky="w", pady=6)
    ttk.Separator(tunnel_group).grid(row=19, column=0, columnspan=3, sticky="ew", pady=9)
    ttk.Label(tunnel_group, text="3. Review and connect", style="Section.TLabel").grid(row=20, column=0, columnspan=3, sticky="w")
    def clear_tunnel(*_):
        nonlocal tunnel_loaded
        tunnel_loaded = None
        tunnel_id.set(""); tunnel_key.set(""); tunnel_ref.set(""); tunnel_legacy.set(False)
        tunnel_status.set("Configuration changed. Load its tunnel settings.")
    traces.append((config, config.trace_add("write", clear_tunnel)))

    def tunnel_request(action):
        nonlocal tunnel_loaded, integration_busy, integration_timer
        if integration_busy or operation_busy or closing:
            return
        selected, generation = config.get(), integration_generation
        request = {"action": action}
        if action == "tunnel-save":
            if not tunnel_loaded or tunnel_loaded[0] != selected:
                tunnel_status.set("Load the selected configuration before saving.")
                return
            request.update(revision=tunnel_loaded[1], tunnelId=tunnel_id.get(), apiKeyRef=tunnel_ref.get(),
                           key=tunnel_key.get(), removeLegacy=tunnel_legacy.get())
            if len(json.dumps(request, ensure_ascii=False).encode("utf-8")) > 1024:
                tunnel_status.set("Setup exceeds the 1 KiB input limit. Use a shorter reference or Terminal quickstart.")
                return
            if not messagebox.askyesno("Save native tunnel configuration?",
                    "Store a new key in a separate private local file or reuse a reference? Existing credential files are not replaced. Changes take effect after restarting this bridge; no server will be started or stopped.", parent=root):
                return
        tunnel_key.set("")
        integration_busy = True
        integration_button.state(["disabled"])
        for widget in tunnel_buttons:
            widget.state(["disabled"])
        refresh_server_controls()
        tunnel_status.set("Working with local tunnel settings...")
        results = queue.Queue(maxsize=1)
        def worker():
            try:
                results.put(mcp_editor(selected, request))
            except (OSError, ValueError, RuntimeError, TypeError, AttributeError, subprocess.SubprocessError):
                results.put(None)
        def poll_tunnel():
            nonlocal tunnel_loaded, integration_busy, integration_timer
            integration_timer = None
            try:
                result = results.get_nowait()
            except queue.Empty:
                integration_timer = root.after(50, poll_tunnel)
                return
            integration_busy = False
            integration_button.state(["!disabled"])
            for widget in tunnel_buttons:
                widget.state(["!disabled"])
            refresh_server_controls()
            if generation != integration_generation or selected != config.get():
                return
            if result is None:
                tunnel_loaded = None
                tunnel_status.set("Setup failed. Check the path, tunnel ID, key/reference and legacy authentication option; reload before retrying.")
            elif action == "tunnel-load":
                fields = result["fields"]
                tunnel_loaded = (selected, result["revision"])
                tunnel_id.set(fields["tunnelId"]); tunnel_ref.set(fields["apiKeyRef"]); tunnel_legacy.set(False)
                tunnel_status.set("Legacy HTTP authentication detected. Explicitly approve conversion." if fields["legacy"] == "true"
                                  else "Settings loaded. Enter a new key or reuse a credential reference.")
            else:
                tunnel_loaded = None
                tunnel_ref.set(""); tunnel_legacy.set(False)
                invalidate_integrations()
                tunnel_status.set("Saved locally. Load to view the credential reference. Restart only this bridge when ready.")
                refresh_connections()
        threading.Thread(target=worker, daemon=True).start()
        integration_timer = root.after(50, poll_tunnel)
    tunnel_buttons = []
    for column, (label, action) in enumerate((("Load tunnel settings", "tunnel-load"), ("Review & save tunnel", "tunnel-save"))):
        button = ttk.Button(tunnel_group, text=label, command=lambda a=action: tunnel_request(a))
        button.grid(row=2 if action == "tunnel-load" else 22, column=2 if action == "tunnel-load" else 0, sticky="e" if action == "tunnel-load" else "w", pady=6)
        tunnel_buttons.append(button)
    ttk.Label(tunnel_group, textvariable=tunnel_status, style="Muted.TLabel", wraplength=510, justify="left").grid(
        row=21, column=0, columnspan=3, sticky="w")
    def open_setup_page(url):
        import webbrowser
        webbrowser.open(url)
    for row, column, label, url in (
            (6, 0, "Create or manage tunnel", "https://platform.openai.com/settings/organization/tunnels"),
            (12, 0, "Create runtime key", "https://platform.openai.com/settings/organization/api-keys"),
            (22, 2, "ChatGPT plugins", "https://chatgpt.com/plugins")):
        ttk.Button(tunnel_group, text=label, command=lambda u=url: open_setup_page(u)).grid(
            row=row, column=column, sticky="w", pady=6)
    ttk.Label(tunnel_group, text="Saving does not restart a bridge. Terminal quickstart is available in Settings.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=23, column=0, columnspan=3, sticky="w")
    connections_group = ttk.Frame(pages["Profiles"], style="Canvas.TFrame")
    connections_group.grid(row=1, column=0, sticky="ew", pady=(0, SECTION_GAP))
    connections_group.columnconfigure(0, weight=1)
    connections_status = tk.StringVar(value="Refresh to discover standard local configurations.")
    ttk.Label(connections_group, textvariable=connections_status, style="Muted.TLabel", wraplength=510,
              justify="left").grid(row=1, column=0, columnspan=3, sticky="w", pady=(0, 10))
    connections_cards = ttk.Frame(connections_group, style="Canvas.TFrame")
    connections_cards.grid(row=2, column=0, columnspan=3, sticky="ew")
    connections_cards.columnconfigure(0, weight=1)
    connection_rows = []
    connection_cache = {}
    rendered_connections = None
    connection_widgets = {}
    def reveal_connection_key(row):
        if not messagebox.askyesno("Reveal runtime API key?", "The key will be visible in a local dialog until you close it. Do not share or capture it.", parent=root):
            return
        try:
            key = local_connection_key(row["path"], row["tunnel"])
        except (OSError, ValueError, RuntimeError, TypeError, AttributeError):
            messagebox.showwarning("Credential unavailable", "The credential is unavailable to this application, has changed, or is not in a private local file. Refresh or use its original credential source.", parent=root)
            return
        dialog = tk.Toplevel(root)
        dialog.title("Runtime API key")
        dialog.transient(root)
        dialog.grab_set()
        ttk.Label(dialog, text="Runtime API key (local only)", padding=12).pack(anchor="w")
        value = tk.StringVar(value=key)
        field = ttk.Entry(dialog, textvariable=value, state="readonly", width=60)
        field.pack(fill="x", padx=12)
        def hide():
            value.set("")
            dialog.destroy()
        ttk.Button(dialog, text="Hide key", command=hide).pack(pady=12)
        dialog.protocol("WM_DELETE_WINDOW", hide)
        dialog.bind("<Escape>", lambda _: hide())
        root.wait_window(dialog)

    def render_connections(rows, labels, workspace_path):
        nonlocal rendered_connections
        signature = (rows, labels, workspace_path)
        if signature == rendered_connections:
            render_integration_overview(rows, labels, workspace_path)
            return
        # Keep unaffected cards (including expanded details) when one connection changes.
        remaining = {row["path"] for row in rows}
        for path in connection_widgets.keys() - remaining:
            connection_widgets.pop(path)[2].destroy()
        for index, row in enumerate(rows):
            name = connection_display_name(row, labels.get(row["path"]) or
                                           ("Codex-Free-Plus" if row["path"] == workspace_path and not row["integrations"] else None))
            registered = row["path"] in labels or row["path"] == workspace_path
            action = "Manage attached tools" if registered else "Import"
            content = (row, name, action)
            previous = connection_widgets.get(row["path"])
            if previous is not None:
                old_content, old_index, card = previous
                if old_content == content:
                    if old_index != index:
                        card.grid_configure(row=index)
                        connection_widgets[row["path"]] = (content, index, card)
                    continue
                card.destroy()
            card = group(connections_cards, index, name, title_action=lambda r=row: use_connection(r),
                         title_enabled=row["readable"])
            ttk.Label(card, text="Bridge connection · " + ("Open workspace" if registered else "Import to manage")
                      if row["readable"] else "Configuration unavailable",
                      style="Muted.TLabel").grid(row=2, column=0, sticky="w")
            ttk.Button(card, text=action, command=lambda r=row: use_connection(r, tools=True),
                       state="normal" if row["readable"] else "disabled").grid(row=2, column=2, sticky="e")
            ttk.Label(card, text="Tunnel ID", style="Muted.TLabel").grid(row=3, column=0, columnspan=3, sticky="w", pady=(10, 2))
            tunnel_entry = ttk.Entry(card, width=40)
            tunnel_entry.insert(0, row["tunnel"] or "Not configured")
            tunnel_entry.state(["readonly"])
            tunnel_entry.grid(row=4, column=0, columnspan=3, sticky="ew")
            ttk.Separator(card).grid(row=5, column=0, columnspan=3, sticky="ew", pady=9)
            ttk.Label(card, text="Runtime API key", style="Muted.TLabel").grid(row=6, column=0, columnspan=3, sticky="w")
            ttk.Label(card, text="••••••••••••••••••••" if row["credential"] else "Not configured").grid(row=7, column=0, columnspan=2, sticky="w")
            if row["credential"]:
                ttk.Button(card, text="Reveal key", command=lambda r=row: reveal_connection_key(r)).grid(row=7, column=2, sticky="e")
            ttk.Separator(card).grid(row=8, column=0, columnspan=3, sticky="ew", pady=9)
            ttk.Label(card, text=f'Attached tools ({row["total"]})', style="Section.TLabel").grid(row=9, column=0, columnspan=3, sticky="w")
            integrations = ", ".join(row["integrations"]) or "No explicit MCP integrations"
            if row["total"] > len(row["integrations"]):
                integrations += f' (+{row["total"] - len(row["integrations"])} more)'
            ttk.Label(card, text=integrations, wraplength=510, justify="left").grid(row=10, column=0, columnspan=3, sticky="w", padx=(16, 0))
            details = ttk.Label(card, text=row["path"], style="Muted.TLabel", wraplength=510, justify="left")
            def toggle(widget=details):
                if widget.winfo_manager():
                    widget.grid_remove()
                else:
                    widget.grid(row=12, column=0, columnspan=3, sticky="w")
            ttk.Button(card, text="Configuration details", command=toggle).grid(row=11, column=0, columnspan=3, sticky="w", pady=(8, 0))
            connection_widgets[row["path"]] = (content, index, card)
        rendered_connections = signature
        render_integration_overview(rows, labels, workspace_path)
        schedule_fit()
    def refresh_connections():
        nonlocal integration_busy, integration_timer, connection_rows
        if integration_busy or operation_busy or closing:
            return
        workspace_path = config.get() if selected_server_profile is None else workspace_fields["config"]
        known = [workspace_path, config.get(), *(p["config"] for p in server_profiles.values())]
        labels = {v["config"]: k for k, v in server_profiles.items()}
        selected, generation = config.get(), integration_generation
        combined = shown_page == "Integrations" and Path(selected).is_absolute()
        integration_busy = True
        integration_button.state(["disabled"])
        integration_overview_button.state(["disabled"])
        connections_refresh.state(["disabled"])
        refresh_server_controls()
        connections_status.set("Inspecting local configuration files...")
        integration_overview_status.set("Inspecting local configuration files...")
        results = queue.Queue(maxsize=1)
        def worker():
            try:
                results.put(connection_inspection(known, selected, cache=connection_cache) if combined else
                            {"connections": connection_inventory(known, cache=connection_cache), "inventory": None})
            except (OSError, ValueError, RuntimeError):
                results.put(None)
        def poll():
            nonlocal integration_busy, integration_timer, connection_rows
            integration_timer = None
            try:
                report = results.get_nowait()
            except queue.Empty:
                integration_timer = root.after(50, poll)
                return
            integration_busy = False
            integration_button.state(["!disabled"])
            integration_overview_button.state(["!disabled"])
            connections_refresh.state(["!disabled"])
            refresh_server_controls()
            if report is None:
                connections_status.set("Local configuration inspection failed.")
                integration_overview_status.set("Local configuration inspection failed. Previously inspected rows may be stale.")
                return
            rows = report["connections"]
            connection_rows = rows
            render_connections(rows, labels, workspace_path)
            connections_status.set(f"{len(rows)} local configurations found. This is not a live tunnel connectivity test.")
            if shown_page == "Integrations":
                if combined and selected == config.get() and generation == integration_generation:
                    display_integrations(report["inventory"])
                else:
                    inspect_integrations()
        threading.Thread(target=worker, daemon=True).start()
        integration_timer = root.after(50, poll)
    def import_connection(path=None):
        nonlocal server_profiles
        if integration_busy or operation_busy or closing or store.error:
            return
        path = path or filedialog.askopenfilename(parent=root, initialdir=str(Path.home() / ".codex-free"),
                                                  title="Choose existing bridge configuration")
        if not path:
            return
        workspace_path = config.get() if selected_server_profile is None else workspace_fields["config"]
        if path == workspace_path or any(item["config"] == path for item in server_profiles.values()):
            connections_status.set("This configuration is already registered.")
            return
        workspace = filedialog.askdirectory(parent=root, title="Choose the workspace this connection may access")
        if not workspace:
            return
        name = simpledialog.askstring("Name connection", "Import a reference only. No server will start.",
                                      initialvalue=connection_display_name(next((r for r in connection_rows if r["path"] == path), {"path": path, "integrations": []})), parent=root)
        if not name:
            return
        try:
            if name in server_profiles or not Path(path).is_file():
                raise ValueError("Duplicate or unavailable")
            checked = validate_server_profiles({**server_profiles, name: {
                "binary": binary.get(), "project": workspace, "config": path, "development_port": ""}})
            validate_preferences({**snapshot(), "server_profiles": checked}, store.defaults)
        except (ValueError, TypeError, OSError):
            connections_status.set("Use a unique name, existing config and absolute paths.")
            return
        server_profiles = checked
        server_profile_combo.configure(values=tuple(sorted(server_profiles)))
        integration_profile_combo.configure(values=tuple(sorted(server_profiles)))
        refresh_connection_picker()
        schedule_save()
        refresh_connections()
    def use_connection(row, *, tools=False):
        if integration_busy or operation_busy or closing or not row["readable"]:
            return
        destination = "Integrations" if tools else "Workspace"
        for name, value in server_profiles.items():
            if value["config"] == row["path"]:
                server_profile_name.set(name)
                if change_server_profile("load"):
                    select_page(destination)
                return
        workspace_path = config.get() if selected_server_profile is None else workspace_fields["config"]
        if row["path"] == workspace_path:
            if change_server_profile("workspace"):
                select_page(destination)
        elif row["readable"]:
            import_connection(row["path"])
    connections_refresh = ttk.Button(connections_group, text="Refresh connections", command=refresh_connections)
    connections_refresh.grid(row=0, column=0, sticky="w", pady=6)
    ttk.Button(connections_group, text="Import configuration", command=import_connection).grid(row=0, column=2, sticky="e", pady=6)
    ttk.Label(connections_group, text="Attached tools share their bridge's tunnel. Other machines and WSL have separate connection lists.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=3, column=0, columnspan=3, sticky="w")
    launch = group(settings, 4, "First-time setup & command access")
    ttk.Label(launch, text="Start Server validates and launches the selected bridge. Close or stop an independently launched server before starting here.",
              style="Muted.TLabel", wraplength=540, justify="left").grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 12))
    launch_buttons = ttk.Frame(launch)
    launch_buttons.grid(row=3, column=0, columnspan=3, sticky="w")

    performance = pages["Performance"]
    tuning = group(performance, 2, "Launch profile")
    ttk.Checkbutton(tuning, text="Use saved performance overrides on next launch", variable=override).grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 8))
    ttk.Label(tuning, text="Workload preset").grid(row=3, column=0, sticky="w")
    combo = ttk.Combobox(tuning, values=(*PRESETS, "custom"), textvariable=profile, state="readonly", width=20)
    combo.grid(row=3, column=1, sticky="w", padx=12)
    applying_preset = False
    def preset(_event=None):
        nonlocal applying_preset
        if profile.get() in PRESETS:
            applying_preset = True
            try:
                changed = False
                for (key, *_), n in zip(FIELDS, PRESETS[profile.get()]):
                    value = str(n)
                    if values[key].get() != value:
                        values[key].set(value)
                        changed = True
            finally:
                applying_preset = False
            if changed:
                schedule_save()
    combo.bind("<<ComboboxSelected>>", preset)
    ttk.Label(tuning, text="Private MCP connections").grid(row=4, column=0, sticky="w", pady=(8, 0))
    ttk.Combobox(tuning, values=tuple(CATALOG_STARTUP), textvariable=catalog_startup,
                 state="readonly", width=20).grid(row=4, column=1, sticky="w", padx=12, pady=(8, 0))

    advanced = group(performance, 3, "Resource limits")
    fields = ttk.Frame(advanced)
    fields.grid(row=2, column=0, columnspan=3, sticky="ew")
    fields.columnconfigure(0, weight=1)
    fields.columnconfigure(1, weight=1)
    for index, (key, label, low, high) in enumerate(FIELDS):
        field = ttk.Frame(fields)
        field.grid(row=index//2, column=index%2, sticky="ew", padx=(0, 12), pady=5)
        field.columnconfigure(0, weight=1)
        ttk.Label(field, text=label).grid(row=0, column=0, sticky="w", padx=(0, 6))
        ttk.Spinbox(field, from_=low, to=high, textvariable=values[key], width=7).grid(row=0, column=1, sticky="e")
    def edited(*_):
        if not applying_preset and profile.get() in PRESETS:
            if any(values[k].get() != str(n) for (k, *_), n in zip(FIELDS, PRESETS[profile.get()])):
                profile.set("custom")
    for variable in values.values():
        traces.append((variable, variable.trace_add("write", edited)))
    toggles = ttk.Frame(advanced)
    toggles.grid(row=3, column=0, columnspan=3, sticky="w", pady=(8, 0))
    ttk.Checkbutton(toggles, text="Adaptive workers", variable=adaptive).pack(side="left", padx=(0, 18))
    ttk.Checkbutton(toggles, text="Local telemetry", variable=telemetry).pack(side="left")

    context = pages["Memory"]
    health = group(context, 2, "Archive health")
    ttk.Label(health, text="Inspect local archive counts without reading message bodies. Captured records do not establish full host-history coverage.",
              style="Muted.TLabel", wraplength=540, justify="left").grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 10))
    memory_summary = tk.StringVar(value="Not inspected — check the selected bridge configuration.")
    ttk.Label(health, textvariable=memory_summary, justify="left", wraplength=540).grid(
        row=3, column=0, columnspan=3, sticky="w", pady=(0, 10))
    companion = group(context, 3, "Browser companion")
    ttk.Label(companion, text="Load the unpacked extension, enter its browser-displayed ID, and register the local helper. Browser permissions remain separate.",
              style="Muted.TLabel", wraplength=540, justify="left").grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 10))
    ttk.Label(companion, text="Browser").grid(row=3, column=0, sticky="w", pady=5)
    ttk.Combobox(companion, textvariable=browser, values=("chrome", "chromium", "edge"),
                 state="readonly", width=18).grid(row=3, column=1, sticky="w", padx=12)
    ttk.Label(companion, text="Extension ID").grid(row=4, column=0, sticky="w", pady=5)
    ttk.Entry(companion, textvariable=extension_id).grid(row=4, column=1, columnspan=2, sticky="ew", padx=(12, 0))
    capture_buttons = ttk.Frame(companion)
    capture_buttons.grid(row=5, column=0, columnspan=3, sticky="w", pady=(12, 0))

    diagnostics = pages["Diagnostics"]
    diagnostics.rowconfigure(3, weight=1)
    probe = group(diagnostics, 2, "Local recall check")
    query = tk.StringVar()
    probe_budget = tk.StringVar(value="8192")
    probe_conversation = "probe-" + str(uuid.uuid4())
    ttk.Label(probe, text="Test whether a relevant memory fits the selected context budget. Query stays local and is not saved.",
              style="Muted.TLabel", wraplength=540, justify="left").grid(row=2, column=0, columnspan=3, sticky="w")
    ttk.Entry(probe, textvariable=query).grid(row=3, column=0, columnspan=2, sticky="ew", pady=(8, 4))
    ttk.Combobox(probe, values=("4096", "8192", "32768"), textvariable=probe_budget,
                 state="readonly", width=8).grid(row=3, column=2, sticky="e", padx=(8, 0))
    report_panel = ttk.Frame(diagnostics)
    report_panel.grid(row=3, column=0, sticky="nsew")
    report_panel.rowconfigure(0, weight=1)
    report_panel.columnconfigure(0, weight=1)
    report = tk.Text(report_panel, height=8, width=45, wrap="word", state="disabled", borderwidth=0,
                     padx=12, pady=12, font=(family, 10))
    report.grid(row=0, column=0, sticky="nsew")
    scrollbar = ttk.Scrollbar(report_panel, orient="vertical", command=report.yview)
    scrollbar.grid(row=0, column=1, sticky="ns")
    report.configure(yscrollcommand=lambda a,b:set_scrollbar(scrollbar,a,b))
    report.configure(state="normal")
    report.insert("1.0", "No report yet. Validate a workspace or check archive health.")
    report.configure(state="disabled")

    event_group = group(workspace, 4, "Session events")
    event_panel = ttk.Frame(event_group)
    event_panel.grid(row=2, column=0, columnspan=3, sticky="nsew")
    event_panel.rowconfigure(0, weight=1)
    event_panel.columnconfigure(0, weight=1)
    event_text = tk.Text(event_panel, height=5, width=45, wrap="word", state="disabled",
                         borderwidth=0, padx=12, pady=12, font=(font.nametofont("TkFixedFont", root=root).actual("family"), 10))
    event_text.grid(row=0, column=0, sticky="nsew")
    event_scroll = ttk.Scrollbar(event_panel, orient="vertical", command=event_text.yview)
    event_scroll.grid(row=0, column=1, sticky="ns")
    event_text.configure(yscrollcommand=lambda a,b:set_scrollbar(event_scroll,a,b))
    ttk.Label(event_group, text="Only curated lifecycle events are shown. Reported tunnel readiness is not proof of remote connectivity.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=3, column=0, columnspan=3, sticky="w", pady=(10, 0))

    storage = pages["Storage"]
    disk_free = tk.StringVar(value="Not measured")
    archive_size = tk.StringVar(value="Not measured")
    metric_pair(storage, 2, ("Workspace volume free", disk_free), ("Archive database", archive_size))
    storage_group = group(storage, 3, "Storage inspection")
    ttk.Label(storage_group, text="Check the selected workspace volume and local archive metadata. No recursive scan, cache deletion or transcript access.",
              style="Muted.TLabel", wraplength=510, justify="left").grid(row=2, column=0, columnspan=3, sticky="w", pady=(0, 10))
    def invalidate_storage(*_):
        if disk_free.get() != "Not measured":
            disk_free.set("Not measured")
        if archive_size.get() != "Not measured":
            archive_size.set("Not measured")
        if memory_summary.get() != "Not inspected — check the selected bridge configuration.":
            memory_summary.set("Not inspected — check the selected bridge configuration.")
    for variable in (binary, project, config):
        traces.append((variable, variable.trace_add("write", invalidate_storage)))

    def refresh_events():
        nonlocal last_event_revision, last_events
        _, revision = manager.state()
        if revision == last_event_revision:
            return
        _, revision, events = manager.snapshot()
        update_event_text(event_text, last_events, events, revision - last_event_revision,
                          initial=last_event_revision < 0)
        last_event_revision, last_events = revision, events

    # Keep the console next to setup and permission review. Other pages
    # regain the viewport space, while this same widget retains its history.
    console = ttk.Frame(settings, style="Card.TFrame", padding=CARD_INSET)
    console.grid(row=5, column=0, sticky="ew", pady=(0, SECTION_GAP))
    console.columnconfigure(0, weight=1)
    ttk.Label(console, text="Installation console", style="Section.TLabel").grid(row=0, column=0, sticky="w")
    console_actions = ttk.Frame(console)
    console_actions.grid(row=0, column=1, columnspan=2, sticky="e")
    install_output = InstallOutput()
    last_install_command = ""
    console_text = tk.Text(console, height=8, width=30, wrap="word", state="disabled",
                           font="TkFixedFont", borderwidth=0, padx=8, pady=4)
    console_text.grid(row=1, column=0, columnspan=2, sticky="ew", pady=(6, 0))
    console_scroll = ttk.Scrollbar(console, orient="vertical", command=console_text.yview)
    console_scroll.grid(row=1, column=2, sticky="ns", pady=(6, 0))
    console_text.configure(yscrollcommand=lambda a,b:set_scrollbar(console_scroll,a,b))

    def flush_install_output():
        value = install_output.drain()
        if not value:
            return
        follow = console_text.yview()[1] >= .999
        console_text.configure(state="normal")
        console_text.insert("end-1c", value)
        cutoff = console_text.index("end-1c - 65536 chars")
        if console_text.compare(cutoff, ">", "1.0"):
            console_text.delete("1.0", cutoff)
        console_text.configure(state="disabled")
        if follow:
            console_text.see("end")

    def copy_console():
        selected_text = console_text.tag_ranges("sel")
        value = console_text.get(*selected_text) if selected_text else console_text.get("1.0", "end-1c")
        root.clipboard_clear()
        root.clipboard_append(value)
        status.set("Installation output copied.")

    def copy_install_command():
        if last_install_command:
            root.clipboard_clear()
            root.clipboard_append(last_install_command)
            status.set("Selected setup command copied. Run in a local terminal; review access again afterward.")

    def clear_console():
        install_output.drain()
        console_text.configure(state="normal")
        console_text.delete("1.0", "end")
        console_text.configure(state="disabled")

    copy_install_button = ttk.Button(console_actions, text="Copy command", command=copy_install_command,
                                     style="Toolbar.TButton")
    copy_install_button.pack(side="left", padx=(0, 4))
    copy_install_button.state(["disabled"])
    ttk.Button(console_actions, text="Copy output", command=copy_console,
               style="Toolbar.TButton").pack(side="left", padx=(0, 4))
    ttk.Button(console_actions, text="Clear", command=clear_console,
               style="Toolbar.TButton").pack(side="left")
    install_output.append("Ready. Reviewed installation output appears here and remains after completion.\n")
    flush_install_output()


    def reveal_console():
        if page_name.get() != "Settings":
            return
        def reveal():
            if console.winfo_ismapped():
                top = console.winfo_rooty() - page_host.winfo_rooty()
                page_canvas.yview_moveto(max(0, top-8)/max(1, page_host.winfo_height()))
        root.after_idle(reveal)

    footer = ttk.Frame(content, padding=(PAGE_INSET, 10))
    footer.grid(row=2, column=0, sticky="ew")
    footer.columnconfigure(0, weight=1)
    ttk.Separator(footer).grid(row=0, column=0, columnspan=2, sticky="ew", pady=(0, 10))
    ttk.Label(footer, textvariable=status, wraplength=460, style="Muted.TLabel").grid(row=1, column=0, sticky="w")
    ttk.Label(footer, textvariable=save_status, wraplength=460, style="Muted.TLabel").grid(row=2, column=0, sticky="w", pady=(3, 0))

    def apply_theme(_event=None):
        palette = PANEL_PALETTES[appearance.get()]
        if design.palette == palette:
            return
        surface, rail, fg, muted, line, accent, selected = (
            palette[k] for k in ("surface", "rail", "fg", "muted", "line", "accent", "selected"))
        on_accent, hover, strong, inset = (palette[k] for k in ("on_accent", "hover", "strong", "inset"))
        canvas = palette["canvas"]
        root.configure(background=canvas)
        page_canvas.configure(background=canvas)
        style.configure(".", background=surface, foreground=fg, bordercolor=line,
                        lightcolor=line, darkcolor=line, font=(family, 10),
                        selectbackground=accent, selectforeground=on_accent,
                        troughcolor=canvas, focuscolor=accent)
        style.map(".", background=[("disabled", surface), ("active", surface)],
                  foreground=[("disabled", muted)], selectbackground=[("!focus", selected), ("focus", accent)],
                  selectforeground=[("!focus", fg), ("focus", on_accent)])
        style.configure("Canvas.TFrame", background=canvas)
        style.configure("Card.TFrame", background=surface, borderwidth=1, relief="solid", bordercolor=line)
        style.configure("Title.TLabel", background=canvas, font=(family, 22, "bold"))
        style.configure("Metric.TLabel", font=(family, 20, "bold"))
        style.configure("CanvasMuted.TLabel", background=canvas, foreground=muted)
        style.configure("Section.TLabel", font=(family, 12, "bold"))
        style.configure("ConnectionTitle.TButton", font=(family, 12, "bold"), anchor="w")
        style.configure("Muted.TLabel", foreground=muted)
        style.configure("Sidebar.TFrame", background=rail)
        style.configure("Brand.TLabel", background=rail, font=(family, 11, "bold"))
        style.configure("SideEyebrow.TLabel", background=rail, foreground=muted, font=(family, 9, "bold"))
        style.configure("SideMuted.TLabel", background=rail, foreground=muted, font=(family, 10))
        style.configure("TButton", padding=(12, 8), background=surface, bordercolor=strong, relief="flat", width=0,
                        lightcolor=surface, darkcolor=surface, focuscolor=accent)
        style.map("TButton", background=[("disabled", canvas), ("pressed", selected), ("active", selected)],
                  lightcolor=[("pressed", selected)], darkcolor=[("pressed", selected)], bordercolor=[("focus", accent)],
                  foreground=[("disabled", muted)])
        style.configure("Accent.TButton", background=accent, foreground=on_accent, bordercolor=accent,
                        lightcolor=accent, darkcolor=accent, focuscolor=on_accent)
        style.map("Accent.TButton", background=[("disabled", line), ("pressed", hover), ("active", hover)],
                  foreground=[("disabled", fg), ("!disabled", on_accent)], bordercolor=[("focus", strong)],
                  lightcolor=[("pressed", hover), ("active", hover)], darkcolor=[("pressed", hover), ("active", hover)])
        style.configure("Nav.TButton", background=rail, anchor="w", padding=(12, 10), bordercolor=rail,
                        lightcolor=rail, darkcolor=rail)
        style.map("Nav.TButton", background=[("pressed", selected), ("active", selected)], bordercolor=[("focus", accent)],
                  lightcolor=[("pressed", selected)], darkcolor=[("pressed", selected)])
        style.configure("Selected.Nav.TButton", background=selected, anchor="w", padding=(12, 10),
                        foreground=accent, font=(family, 10, "bold"), bordercolor=selected,
                        lightcolor=selected, darkcolor=selected)
        style.map("Selected.Nav.TButton", background=[("pressed", selected), ("active", selected)], bordercolor=[("focus", accent)])
        for name in ("TEntry", "TSpinbox", "TCombobox"):
            style.configure(name, fieldbackground=inset, foreground=fg, insertcolor=fg, bordercolor=strong,
                            padding=6, background=surface, arrowcolor=fg,
                            selectbackground=accent, selectforeground=on_accent,
                            lightcolor=inset, darkcolor=inset)
            style.map(name, fieldbackground=[("disabled", canvas), ("readonly", inset)],
                      foreground=[("disabled", muted), ("readonly", fg)],
                      background=[("disabled", canvas), ("pressed", selected), ("active", selected)],
                      lightcolor=[("focus", accent)], darkcolor=[("focus", accent)],
                      bordercolor=[("focus", accent)], arrowcolor=[("disabled", muted), ("!disabled", fg)])
        style.configure("TCheckbutton", indicatorbackground=surface, indicatorforeground=fg, padding=4,
                        focuscolor=accent)
        style.map("TCheckbutton", background=[("active", surface)],
                  indicatorbackground=[("disabled", canvas), ("selected", accent), ("!selected", surface)],
                  indicatorforeground=[("disabled", muted), ("selected", on_accent), ("!selected", fg)])
        style.configure("TScrollbar", background=strong, troughcolor=canvas, arrowcolor=fg,
                        bordercolor=canvas, lightcolor=strong, darkcolor=strong, borderwidth=0,
                        arrowsize=10, gripcount=0)
        style.map("TScrollbar", background=[("disabled", canvas), ("pressed", accent), ("active", accent)],
                  lightcolor=[("disabled", canvas), ("pressed", accent), ("active", accent)],
                  darkcolor=[("disabled", canvas), ("pressed", accent), ("active", accent)])
        style.configure("TSeparator", background=line)
        # Treeview has its own field and heading colors in clam; setting
        # the global foreground alone leaves white rows in dark mode.
        style.configure("CommandInventory.Treeview", background=inset, fieldbackground=inset,
                        foreground=fg, bordercolor=line, lightcolor=line, darkcolor=line,
                        font=(family, 11), rowheight=max(26, round(26 * design.scale)))
        style.map("CommandInventory.Treeview", background=[("selected", selected)],
                  foreground=[("selected", fg)])
        style.configure("CommandInventory.Treeview.Heading", background=surface, foreground=fg,
                        bordercolor=line, lightcolor=line, darkcolor=line, font=(family, 11, "bold"),
                        padding=(6, 8))
        style.map("CommandInventory.Treeview.Heading",
                  background=[("pressed", selected), ("active", selected)],
                  foreground=[("pressed", fg), ("active", fg)])
        root.option_add("*TCombobox*Listbox.background", surface)
        root.option_add("*TCombobox*Listbox.foreground", fg)
        root.option_add("*TCombobox*Listbox.selectBackground", accent)
        root.option_add("*TCombobox*Listbox.selectForeground", on_accent)
        design.apply(palette)
        brand.configure(image=design.icon("Workspace","selected"))
        for name in pages:
            nav[name].configure(image=design.icon(name,"selected" if name==shown_page else "nav"))
        # At high DPI the actual system font may need a wider rail.
        sidebar.configure(width=max(SIDEBAR_WIDTH,brand.winfo_reqwidth()+2*SIDEBAR_INSET+16,
                                   max(item.winfo_reqwidth() for item in nav.values())+2*SIDEBAR_INSET))
        for widget in (report, event_text, console_text):
            widget.configure(background=inset, foreground=fg, insertbackground=fg,
                             highlightthickness=1, highlightbackground=line,
                             selectbackground=accent, selectforeground=on_accent)
    traces.append((appearance, appearance.trace_add("write", lambda *_: apply_theme())))
    apply_theme()
    select_page(saved["page"])

    pending = None
    dirty = False
    save_revision = 0
    save_inflight = False
    save_timer = None
    save_results = queue.Queue(maxsize=1)
    def snapshot():
        selected = {key: var.get() for key, var in variables.items()}
        if selected_server_profile is not None:
            selected.update(workspace_fields)
        return {"version": 1, **selected,
                "server_profiles": dict(server_profiles),
                "values": {key: var.get() for key, var in values.items()}}

    def change_server_profile(action):
        nonlocal server_profiles, external_listener, selected_server_profile, workspace_fields, switching_profile
        name = server_profile_name.get().strip()
        if action == "copy":
            if name not in server_profiles:
                save_status.set("Select an existing server profile.")
                return
            value = server_profiles[name]
            args = make_args(value["binary"], value["project"], value["config"],
                             port=value["development_port"])
            root.clipboard_clear()
            root.clipboard_append(terminal_command(args, windows=os.name == "nt"))
            save_status.set("Start command copied. Uses the saved configuration and port.")
            return
        if operation_busy or closing or store.error:
            save_status.set("Finish the current local operation first.")
            return
        if action in ("load", "workspace"):
            if action == "load" and name not in server_profiles:
                save_status.set("Select an existing server profile.")
                return
            if action == "workspace" and selected_server_profile is None:
                return True
            if selected_server_profile is None:
                workspace_fields = {key: variables[key].get() for key in SERVER_PROFILE_FIELDS}
            target = workspace_fields if action == "workspace" else server_profiles[name]
            selected_server_profile = None if action == "workspace" else name
            selected_profile_label.set(selected_server_profile or "Workspace")
            # The profile's fields form one selection. Avoid transient port
            # checks, control refreshes and autosave timers per field.
            switching_profile = True
            try:
                for key, value in target.items():
                    if variables[key].get() != value:
                        variables[key].set(value)
            finally:
                switching_profile = False
            select_managed_profile(refresh=False)
            server_profile_name.set(selected_server_profile or "")
            if manager.available():
                manager.reset_inactive_summary()
            external_listener = False
            clear_inventory()
            clear_review()
            report.configure(state="normal")
            report.delete("1.0", "end")
            report.insert("1.0", "Profile changed. Run a new local check.")
            report.configure(state="disabled")
            memory_summary.set("Profile changed; inspect the selected configuration.")
            status.set("Running profile selected." if manager.active() else "Profile loaded. Validate before starting.")
            refresh_server_controls()
            return True
        next_profiles = dict(server_profiles)
        existing = next_profiles.get(name)
        if existing and managed.active_for(existing["config"]):
            save_status.set("Stop this profile before replacing or removing its saved settings.")
            return
        if action == "save":
            next_profiles[name] = {key: variables[key].get() for key in SERVER_PROFILE_FIELDS}
            if not Path(config.get()).is_file():
                save_status.set("Select an existing configuration first.")
                return
        elif action == "remove":
            if name not in next_profiles:
                return
            del next_profiles[name]
        try:
            checked = validate_server_profiles(next_profiles)
            candidate = validate_preferences({**snapshot(), "server_profiles": checked}, store.defaults)
            if len((json.dumps(candidate, ensure_ascii=False, indent=2) + "\n").encode("utf-8")) > PREF_LIMIT:
                raise ValueError("Saved profiles exceed preferences size limit")
        except (ValueError, TypeError, UnicodeError):
            save_status.set("Invalid profile: use a name, absolute paths, valid port and available profile capacity.")
            return
        server_profiles = checked
        if action == "remove" and selected_server_profile == name:
            change_server_profile("workspace")
        server_profile_combo.configure(values=tuple(sorted(server_profiles)))
        integration_profile_combo.configure(values=tuple(sorted(server_profiles)))
        server_profile_name.set(name if action == "save" else "")
        schedule_save()
        refresh_server_controls()

    def save_preferences():
        nonlocal pending, dirty
        if save_inflight:
            save_status.set("Saving preferences; latest changes will be saved next.")
            return False
        if pending is not None:
            root.after_cancel(pending)
            pending = None
        try:
            store.save(snapshot())
        except (OSError, ValueError, TypeError, OverflowError) as exc:
            save_status.set("Not saved: " + (str(exc) if isinstance(exc, ValueError) else "Could not write local preferences."))
            return False
        dirty = False
        save_status.set("Preferences saved • applied on next launch")
        return True

    def receive_save():
        nonlocal save_timer, save_inflight, dirty, pending
        save_timer = None
        try:
            revision, error = save_results.get_nowait()
        except queue.Empty:
            save_timer = root.after(40, receive_save)
            return
        save_inflight = False
        if revision != save_revision:
            # A newer edit may already have fired its debounce while this
            # write was in progress. Persist only the newest snapshot next.
            if pending is None:
                pending = root.after(0, autosave)
        elif error:
            save_status.set(error)
        else:
            dirty = False
            save_status.set("Preferences saved • applied on next launch")

    def autosave():
        nonlocal pending, save_inflight, save_timer
        pending = None
        if save_inflight or not dirty:
            return
        try:
            value = snapshot()
        except (ValueError, TypeError, OverflowError):
            save_status.set("Not saved: invalid preferences.")
            return
        revision = save_revision
        save_inflight = True
        save_status.set("Saving preferences…")

        def worker():
            error = None
            try:
                # The store has exactly one writer. No Tk access here.
                store.save(value)
            except (OSError, ValueError, TypeError, OverflowError) as exc:
                error = "Not saved: " + (str(exc) if isinstance(exc, ValueError) else "Could not write local preferences.")
            save_results.put((revision, error))

        try:
            threading.Thread(target=worker, daemon=True).start()
        except RuntimeError:
            save_inflight = False
            save_status.set("Not saved: could not start preferences worker.")
            return
        save_timer = root.after(40, receive_save)

    def schedule_save(*_):
        nonlocal pending, dirty, save_revision
        dirty = True
        save_revision += 1
        if pending is not None:
            root.after_cancel(pending)
        if save_status.get() != "Unsaved preferences…":
            save_status.set("Unsaved preferences…")
        pending = root.after(400, autosave)

    # Tcl variable traces fire even for identical assignments. Filter them
    # before dirtying preferences or scheduling another disk operation.
    def watch_preference(variable):
        previous = variable.get()
        def changed(*_):
            nonlocal previous
            current = variable.get()
            if current == previous:
                return
            previous = current
            if not applying_preset and not switching_profile:
                schedule_save()
        return variable.trace_add("write", changed)

    for variable in (*variables.values(), *values.values()):
        traces.append((variable, watch_preference(variable)))

    def schedule_operation(callback):
        nonlocal operation_timer
        def run():
            nonlocal operation_timer
            operation_timer = None
            callback()
        operation_timer = root.after(100, run)

    def dispose(event):
        # Tk objects and callbacks must be retired on the GUI thread before
        # any later worker can trigger cyclic garbage collection.
        if event.widget is not root:
            return
        # Destroy events can arrive after Tk child widgets are destroyed.
        for timer in (pending, process_timer, operation_timer, layout_timer, save_timer, listener_timer, integration_timer):
            if timer is not None:
                root.after_cancel(timer)
        for variable, token in traces:
            variable.trace_remove("write", token)
        traces.clear()
    root.bind("<Destroy>", dispose, add="+")

    def close():
        nonlocal closing, restarting
        if closing:
            return
        if operation_busy or save_inflight:
            status.set("Finish the current local operation before closing.")
            return
        if dirty and not save_preferences():
            if not messagebox.askyesno("Unsaved preferences", "Some changes could not be saved. Close without saving them?", parent=root):
                return
        if managed.running():
            if not messagebox.askyesno("Stop managed servers?",
                    "Closing stops the servers started by this panel.", parent=root):
                return
            closing = True
            restarting = None
            managed.stop_all()
            refresh_server_controls()
            schedule_process_poll()
        else:
            root.destroy()
    root.protocol("WM_DELETE_WINDOW", close)
    root.bind("<Control-s>", lambda _event: save_preferences())
    ttk.Button(footer, text="Save settings", command=save_preferences, style="Accent.TButton").grid(row=1, column=1, rowspan=2, sticky="e", padx=(14, 0))

    def arguments(mode):
        selected = checked_locations(binary.get(), project.get(), config.get(),
                                     allow_missing_config=mode == "quickstart")
        if mode == "memory":
            return memory_args(*selected)
        if mode == "probe":
            return probe_args(*selected, probe_conversation, query.get(), int(probe_budget.get()))
        if mode == "register":
            return capture_registration_args(__file__, *selected, browser.get(), extension_id.get().strip())
        return bridge_arguments(selected, current_overrides(), mode, development_port_setting.get())

    def current_overrides():
        return (make_overrides(profile.get(), {k:v.get() for k,v in values.items()}, adaptive.get(), telemetry.get(),
                               catalog_startup.get())
                if override.get() else None)

    def refresh_server_controls():
        nonlocal last_control_state
        current, _ = manager.state()
        active = manager.active()
        stopping = manager.stop_deadline is not None
        label = ("External listener · stop in Terminal" if external_listener and not active else
                 "Checking configuration…" if operation_busy and not active else current)
        if managed_status.get() != label:
            managed_status.set(label)
        process_label = "Active" if active else "External listener" if external_listener else "Stopped"
        if process_metric.get() != process_label:
            process_metric.set(process_label)
        count = manager.tool_count
        tool_label = str(count) if count is not None else "Not inspected"
        if tools_metric.get() != tool_label:
            tools_metric.set(tool_label)
        running = managed.running()
        summary = "\n".join(f"{item.label} · {item.port or 'Automatic port'} · {item.bridge.state()[0]}"
                            for item in running)
        if running_profiles.get() != summary:
            running_profiles.set(summary)
            if summary:
                running_profiles_label.grid()
            else:
                running_profiles_label.grid_remove()
            schedule_fit()
        can_cancel = launch_batch is not None and not launch_batch["cancelled"]
        can_stop_all = (pending_start or can_cancel or restarting is not None or
                        any(item.bridge.stop_deadline is None for item in running))
        controls = (active, stopping, operation_busy, closing, external_listener, restarting is not None,
                    bool(server_profiles), can_cancel, can_stop_all, integration_busy)
        if last_control_state != controls:
            last_control_state = controls
            connection_picker.configure(state="disabled" if closing or operation_busy or integration_busy else "readonly")
            for button, disabled in ((start_button, active or external_listener or operation_busy or closing),
                                     (stop_button, not active or stopping),
                                     (restart_button, not active or stopping or operation_busy or closing or restarting is not None),
                                     (start_all_button, not server_profiles or operation_busy or closing or restarting is not None),
                                     (cancel_all_button, not can_cancel),
                                     (stop_all_button, closing or not can_stop_all),
                                     (command_button, operation_busy or closing),
                                     (bulk_install_button, operation_busy or closing)):
                if button.instate(["disabled"]) != disabled:
                    button.state(["disabled" if disabled else "!disabled"])
            development_port_entry.state(["disabled" if active or operation_busy or closing else "!disabled"])
            for index, button in enumerate(profile_buttons):
                button.state(["disabled" if closing or (index != 2 and operation_busy) else "!disabled"])
            integration_load_button.state(["disabled" if closing or operation_busy or integration_busy or not server_profiles else "!disabled"])
            integration_workspace_button.state(["disabled" if closing or operation_busy or integration_busy else "!disabled"])
            workspace_button.state(["disabled" if closing or operation_busy else "!disabled"])
        if shown_page == "Workspace":
            refresh_events()
        refresh_connection_picker()

    def check_listener():
        # One bounded worker at a time. No process enumeration or credential
        # transmission. A listener is not proof of a Codex Free identity.
        nonlocal listener_timer, listener_busy
        listener_timer = None
        if listener_busy:
            return
        if not manager.active() and not closing:
            selected = config.get()
            requested = development_port_setting.get()
            def worker():
                try:
                    occupied = listener_status(selected, override=requested, snapshot=listener_snapshot)[1]
                except (OSError, ValueError):
                    occupied = None
                listener_results.put((selected, requested, occupied))
            listener_busy = True
            threading.Thread(target=worker, daemon=True).start()
            listener_timer = root.after(100, check_listener_result)
        else:
            listener_timer = root.after(2500, check_listener)

    def check_listener_result():
        nonlocal listener_timer, listener_busy, external_listener
        listener_timer = None
        try:
            selected, requested, occupied = listener_results.get_nowait()
        except queue.Empty:
            listener_timer = root.after(100, check_listener_result)
            return
        listener_busy = False
        if selected == config.get() and requested == development_port_setting.get() and not manager.active() and occupied is not None:
            external_listener = occupied
        refresh_server_controls()
        listener_timer = root.after(2500, check_listener)

    def schedule_process_poll():
        nonlocal process_timer
        running = managed.running()
        if process_timer is None and running:
            interval = min(poll_interval_ms(item.bridge.state()[0]) for item in running)
            process_timer = root.after(interval, poll_process)

    def poll_process():
        nonlocal process_timer, restarting, closing
        process_timer = None
        finished = managed.poll()
        refresh_server_controls()
        if closing:
            running = managed.running()
            if not running:
                root.destroy()
                return
            if any(item.bridge.stop_deadline is None and item.bridge.process.poll() is None for item in running):
                closing = False
                status.set("Shutdown incomplete. Select the remaining profile and retry Stop.")
                refresh_server_controls()
        if restarting is not None:
            if restarting in finished:
                target = restarting
                restarting = None
                if target is manager and not operation_busy:
                    start_server()
                else:
                    status.set("Restart cancelled after switching profiles." if target is not manager else
                               "Finish the local check before restarting this profile.")
                refresh_server_controls()
            elif restarting.stop_deadline is None:
                restarting = None
                status.set("Shutdown did not finish. Select the managed profile and retry Stop.")
                refresh_server_controls()
        schedule_process_poll()

    def start_server():
        if not manager.active() and not external_listener and not operation_busy and not closing:
            validate("start")

    def stop_server(restart=False):
        nonlocal restarting, process_timer
        if not manager.active() or closing or (restart and (operation_busy or restarting is not None)):
            return
        if manager.stop():
            if restart:
                restarting = manager
            if process_timer is not None:
                root.after_cancel(process_timer)
                process_timer = None
            refresh_server_controls()
            schedule_process_poll()

    def stop_all_servers():
        nonlocal restarting, process_timer, launch_epoch
        if closing or not (pending_start or launch_batch is not None or
                           restarting is not None or managed.running()):
            return
        launch_epoch += 1
        cancel_launch_batch()
        restarting = None
        managed.stop_all()
        status.set("Shutdown and launch cancellation requested for this panel.")
        if process_timer is not None:
            root.after_cancel(process_timer)
            process_timer = None
        refresh_server_controls()
        schedule_process_poll()

    review_panel = ttk.Frame(launch)
    review_rows = {}
    review_actions = {}
    inventory_panel = ttk.Frame(launch)
    inventory_summary = tk.StringVar(value="")
    ttk.Label(inventory_panel, textvariable=inventory_summary, style="Muted.TLabel",
              wraplength=540, justify="left").pack(anchor="w", pady=(0, 6))
    inventory_body = ttk.Frame(inventory_panel)
    inventory_body.pack(fill="x")
    inventory_table = ttk.Treeview(inventory_body, columns=("command", "path", "permission", "action"),
                                   show="headings", height=14, selectmode="none",
                                   style="CommandInventory.Treeview")
    for key, heading, width in (("command", "Command", 135), ("path", "Availability", 125),
                                ("permission", "Configured access", 125), ("action", "Next action", 170)):
        inventory_table.heading(key, text=heading)
        inventory_table.column(key, width=width, minwidth=85)
    inventory_scroll = ttk.Scrollbar(inventory_body, orient="vertical", command=inventory_table.yview)
    inventory_table.configure(yscrollcommand=inventory_scroll.set)
    inventory_scroll.pack(side="right", fill="y")
    inventory_table.pack(side="left", fill="both", expand=True)

    def apply_inventory_colors(*_):
        for tag, color in INVENTORY_COLORS[appearance.get()].items():
            inventory_table.tag_configure(tag, foreground=color)

    traces.append((appearance, appearance.trace_add("write", apply_inventory_colors)))
    apply_inventory_colors()

    def clear_inventory(*_):
        inventory_panel.grid_remove()
        inventory_table.delete(*inventory_table.get_children())
        inventory_summary.set("")

    traces.append((config, config.trace_add("write", clear_inventory)))

    def show_inventory(result, plan=None):
        clear_inventory()
        for row in reviewed_inventory_rows(result, plan):
            action = ("Repair LLVM PATH" if result.get("llvm_repair") and row["command"] == "clang"
                      and row["availability"] == "Not found" else row["action"])
            inventory_table.insert("", "end", values=(row["command"], row["availability"], row["permission"], action),
                                   tags=(inventory_status(row),))
        inventory_summary.set(f"{len(result['installed_candidates'])} found · "
                              f"{len(result['missing_candidates'])} missing · "
                              f"{len(result['unverified_candidates'])} unverified. Selected file and local PATH only.")
        inventory_panel.grid(row=7, column=0, columnspan=3, sticky="ew", pady=(10, 0))
        schedule_fit()

    def clear_review():
        for child in review_panel.winfo_children():
            child.destroy()
        review_rows.clear()
        review_actions.clear()
        review_panel.grid_remove()

    def show_review(title, description, rows, accept, cancel, action, copy_selected=None):
        # Inline, native checkboxes. No nested modal event loop, separate
        # console, or oversized message box. Build only on demand.
        clear_review()
        select_page("Settings")
        review_panel.grid(row=6, column=0, columnspan=3, sticky="ew", pady=(10, 0))
        review_panel.columnconfigure(0, weight=1)
        ttk.Separator(review_panel).grid(row=0, column=0, sticky="ew", pady=(0, 10))
        ttk.Label(review_panel, text=title, style="Section.TLabel").grid(row=1, column=0, sticky="w")
        ttk.Label(review_panel, text=description, style="Muted.TLabel", wraplength=510,
                  justify="left").grid(row=2, column=0, sticky="w", pady=(5, 8))
        toolbar = ttk.Frame(review_panel)
        toolbar.grid(row=3, column=0, sticky="ew")
        count = tk.StringVar(master=root)
        def update_count():
            total = sum(var.get() for var in review_rows.values())
            count.set(f"{total} of {len(review_rows)} selected")
        def choose_all(value):
            for var in review_rows.values():
                if var.get() != value:
                    var.set(value)
            update_count()
        ttk.Button(toolbar, text="Select all", command=lambda: choose_all(True)).pack(side="left")
        ttk.Button(toolbar, text="Deselect all", command=lambda: choose_all(False)).pack(side="left", padx=6)
        ttk.Label(toolbar, textvariable=count, style="Muted.TLabel").pack(side="right")
        for index, (key, label) in enumerate(rows, 5):
            variable = tk.BooleanVar(master=root, value=True)
            review_rows[key] = variable
            ttk.Checkbutton(review_panel, text=label, variable=variable,
                            command=update_count).grid(row=index, column=0, sticky="w", pady=1)
        def proceed():
            selected_rows = tuple(key for key, var in review_rows.items() if var.get())
            clear_review()
            accept(selected_rows)
        def dismiss():
            clear_review()
            cancel()
        actions = ttk.Frame(review_panel)
        actions.grid(row=4, column=0, sticky="w", pady=(10, 6))
        review_actions["yes"] = ttk.Button(actions, text=action, command=proceed, style="Accent.TButton")
        review_actions["yes"].pack(side="left")
        review_actions["cancel"] = ttk.Button(actions, text="Cancel", command=dismiss)
        review_actions["cancel"].pack(side="left", padx=8)
        if copy_selected is not None:
            review_actions["copy"] = ttk.Button(actions, text="Copy selected setup",
                command=lambda: copy_selected(tuple(key for key, var in review_rows.items() if var.get())))
            review_actions["copy"].pack(side="left")
        if len(rows) > 8:
            bottom = ttk.Frame(review_panel)
            bottom.grid(row=5+len(rows), column=0, sticky="w", pady=(8, 0))
            ttk.Button(bottom, text=action, command=proceed, style="Accent.TButton").pack(side="left")
            ttk.Button(bottom, text="Cancel", command=dismiss).pack(side="left", padx=8)
        update_count()
        schedule_fit()
        # Bring the heading into view, rather than jumping past the list.
        def reveal():
            if review_panel.winfo_ismapped():
                top = review_panel.winfo_rooty() - page_host.winfo_rooty()
                page_canvas.yview_moveto(max(0, top-8)/max(1, page_host.winfo_height()))
        root.after_idle(reveal)

    def review_commands(profile="performance", *, packages_only=False):
        """Local operator action only, with exact reviewed additions and backup."""
        nonlocal operation_busy, last_install_command
        if operation_busy or closing:
            return
        read_only = manager.active() or external_listener
        selected = config.get()
        if not selected or not Path(selected).is_file():
            messagebox.showerror("Command access", "Choose an existing configuration first.", parent=root)
            return
        operation_busy = True
        clear_inventory()
        refresh_server_controls()
        for button in operations:
            button.state(["disabled"])
        status.set("Checking installed developer commands…")
        last_install_command = ""
        copy_install_button.state(["disabled"])
        install_output.append("\n[Reviewing installed developer tools]\n")
        flush_install_output()
        results = queue.Queue(maxsize=1)
        system = platform.system()
        elevated = hasattr(os, "geteuid") and os.geteuid() == 0

        def worker(stage="review", expected=None, candidates=None):
            try:
                if stage == "install":
                    plan, repair = expected
                    if repair:
                        install_output.append("[Repairing reviewed LLVM user PATH]\n")
                        repair_llvm_path(repair)
                    missing = install_desktop_reviewed(plan, elevated=elevated,
                        run=lambda args, **kw: stream_install_step(args, output=install_output.append, **kw)) if plan else []
                    if missing:
                        results.put((None, None, "Installation returned, but these commands are not on PATH: " +
                                     ", ".join(missing) + ". Reopen the manager and review again; no permissions changed."))
                        return
                # Share PATH discovery only within this read-only operation,
                # never across package execution or permission confirmation.
                refresh_windows_path()
                lookup = lru_cache(maxsize=128)(local_lookup())
                apply = stage == "apply"
                result = merge_config(selected, system, apply=apply, which=lookup,
                                      review=not apply, expected=expected if apply else None,
                                      candidates=candidates)
                plan = desktop_provision_plan(system, profile, lookup, elevated) if stage == "review" and (packages_only or not read_only) else None
                if plan is not None:
                    result["llvm_repair"] = llvm_path_repair()
                results.put((result, plan, None))
            except (OSError, ValueError, UnicodeError, RecursionError, subprocess.SubprocessError) as exc:
                message = desktop_failure(stage, exc)
                results.put((None, None, message))

        def finish(message):
            nonlocal operation_busy
            operation_busy = False
            clear_review()
            for button in operations:
                button.state(["!disabled"])
            status.set(message)
            install_output.append("\n" + message + "\n")
            flush_install_output()
            refresh_server_controls()

        def receive(stage="review"):
            flush_install_output()
            try:
                result, plan, error = results.get_nowait()
            except queue.Empty:
                schedule_operation(lambda: receive(stage))
                return
            if error:
                finish(error)
                if stage == "install":
                    reveal_console()
            elif stage == "apply":
                if config.get() == selected:
                    show_inventory(result)
                finish("Command access updated; backup retained. Restart the selected bridge to activate the additions."
                       if result["policy_changed"] else "No command changes needed.")
            elif config.get() != selected:
                finish("Configuration selection changed. Review again.")
            else:
                show_inventory(result, plan)
                if not packages_only and (read_only or manager.active() or external_listener):
                    finish("Review only — use Install all missing tools for package-only installation. Stop the relevant bridge before granting access.")
                    select_page("Settings")
                    return
                if stage == "install":
                    install_output.append("[Fresh PATH verification complete. Review command permissions separately.]\n")
                    flush_install_output()
                    if packages_only:
                        finish("Package installation finished. Command permissions unchanged. Restart a running bridge to refresh PATH.")
                        return
                repair = result.get("llvm_repair")
                groups = package_choices(plan) if plan else []
                rows = [(package, f"{', '.join(names)} — {TOOL_PURPOSES.get(names[0], package)} ({package})")
                        for package, names in groups if not (repair and package == "LLVM.LLVM")]
                if repair:
                    rows.insert(0, ("repair-llvm", f"Clang — repair user PATH ({repair})"))
                if rows:
                    def remember_selection(keys):
                        nonlocal last_install_command
                        packages = [key for key in keys if key != "repair-llvm"]
                        narrowed = select_package_plan(plan, packages) if packages else None
                        last_install_command = tool_setup_command(profile, narrowed["selected"]) if narrowed else ""
                        copy_install_button.state(["!disabled"] if last_install_command else ["disabled"])
                        return narrowed

                    def copy_selection(keys):
                        try:
                            remember_selection(keys)
                            if last_install_command:
                                copy_install_command()
                            else:
                                status.set("Select at least one package. LLVM PATH repair is an in-app action.")
                        except ValueError as exc:
                            status.set(str(exc))

                    def install_selection(keys):
                        if config.get() != selected or (not packages_only and (manager.active() or external_listener)):
                            finish("Configuration or bridge state changed. Review again.")
                            return
                        if not keys:
                            if packages_only:
                                finish("No packages selected; command permissions unchanged.")
                            else:
                                permission_review(result)
                            return
                        try:
                            narrowed = remember_selection(keys)
                        except ValueError as exc:
                            finish(str(exc))
                            return
                        status.set("Installing selected tools / repairing PATH…")
                        install_output.append("[Installing reviewed selection]\n")
                        if last_install_command:
                            install_output.append("If authorization fails, use Copy command above and run it in a local terminal.\n")
                        flush_install_output()
                        reveal_console()
                        threading.Thread(target=worker, args=("install", (narrowed, repair if "repair-llvm" in keys else None)), daemon=True).start()
                        schedule_operation(lambda: receive("install"))
                    status.set("Choose which packages to install.")
                    show_review("1. Install or repair developer tools",
                        "Uncheck anything you do not want. Related commands share a package. "
                        "Watch the console below. Copy selected setup if administrator authentication is required. "
                        "Command access is reviewed separately. "
                        + ("A bridge is active or its port is occupied. Stopping it first is recommended; installation will not stop it or change its configuration."
                           if packages_only and (read_only or manager.active() or external_listener) else ""), rows, install_selection,
                        lambda: finish("Command access unchanged."), "Install selected", copy_selection)
                else:
                    if packages_only:
                        finish((plan or {}).get("blocked") or
                               "No supported missing packages to install. Check Next action for manual setup or PATH repair. Command permissions unchanged.")
                    else:
                        permission_review(result)

        def permission_review(result):
            proposed = result["suggested_additions"]
            if not proposed:
                finish(f"No additions proposed; {len(result['missing_candidates'])} not found, "
                       f"{len(result['unverified_candidates'])} unverified. Use Copy tool setup for manual installation.")
                return
            def apply_selection(names):
                if config.get() != selected or manager.active() or external_listener:
                    finish("Configuration or bridge state changed. Review again.")
                    return
                if not names:
                    finish("Command access unchanged.")
                    return
                chosen = tuple(name for name in proposed if name in names)
                token = (result["review_token"][0], chosen)
                status.set("Applying selected command access…")
                threading.Thread(target=worker, args=("apply", token, chosen), daemon=True).start()
                schedule_operation(lambda: receive("apply"))
            status.set("Choose which installed commands the bridge may run.")
            show_review("2. Grant command access",
                f"{len(result['ready_candidates'])} already allowed; "
                f"{len(result['missing_candidates'])} missing; {len(result['unverified_candidates'])} unverified. "
                "Only checked, verified command names will be added. The original configuration is backed up.",
                [(name, f"{name} — {TOOL_PURPOSES[name]}" if name in TOOL_PURPOSES else name)
                 for name in proposed], apply_selection,
                lambda: finish("Command access unchanged."), "Yes — allow selected")

        threading.Thread(target=worker, daemon=True).start()
        schedule_operation(receive)

    def copy(mode):
        try:
            command = terminal_command(arguments(mode), os.name == "nt")
        except (ValueError, OSError) as exc:
            messagebox.showerror("Check settings", str(exc), parent=root)
            return
        root.clipboard_clear()
        root.clipboard_append(command)
        status.set("Command copied. Paste into PowerShell." if os.name == "nt" else "Command copied. Paste into Terminal.")

    def copy_extension_folder():
        folder = Path(__file__).resolve().parent
        capture = folder / "chatgpt_capture" if default_workspace(__file__)[1] else folder / "packaging/chatgpt_capture"
        root.clipboard_clear()
        root.clipboard_append(str(capture / "extension"))
        status.set("Unpacked extension folder copied.")

    def tool_setup_command(profile, tools=(), review_access=False):
        # Run package-manager prompts in a real local terminal, never as a
        # managed bridge command or a silent GUI background subprocess.
        python = Path(sys.executable)
        if python.name.lower() == "pythonw.exe":
            python = python.with_name("python.exe")
        helper = Path(__file__).resolve().with_name("development_tools.py")
        args = [str(python), "-I", "-B", str(helper), "--provision", profile, "--install"]
        for tool in tools:
            args.extend(("--tool", tool))
        if review_access:
            selected = Path(config.get())
            if manager.active() or external_listener or not selected.is_absolute() or not selected.is_file():
                raise ValueError("Stop the relevant bridge and choose an existing absolute configuration first.")
            args.extend(("--config", str(selected)))
        return terminal_command(args, os.name == "nt")

    def copy_tool_setup(profile, tools=(), review_access=False):
        try:
            command = tool_setup_command(profile, tools, review_access)
        except ValueError as exc:
            status.set(str(exc))
            return
        root.clipboard_clear()
        root.clipboard_append(command)
        status.set("Setup command copied. Run in a local terminal; review command access after installation.")

    def display(result, mode, original_args, original_query, original_launch_epoch):
        nonlocal operation_busy, external_listener, pending_start
        operation_busy = False
        if mode == "start":
            pending_start = False
        for button in operations:
            button.state(["!disabled"])
        try:
            stale = arguments("validate" if mode == "start" else "memory" if mode == "storage" else mode) != original_args or (mode == "probe" and query.get() != original_query)
        except (ValueError, OSError):
            stale = True
        if mode == "start":
            if launch_epoch != original_launch_epoch:
                status.set("Start cancelled by Stop all managed.")
            elif stale:
                status.set("Settings changed during validation. Start again.")
            else:
                try:
                    args = arguments("serve")
                    selected_config = args[args.index("--config") + 1]
                    if not managed.selects(selected_config):
                        raise ValueError("Configuration selection changed. Select the profile again.")
                    name = server_profile_name.get().strip()
                    saved_profile = server_profiles.get(name)
                    if (not saved_profile or
                            managed.config_key(saved_profile["config"]) != managed.config_key(selected_config)):
                        name = Path(selected_config).name
                    if result and result.get("portOccupied"):
                        external_listener = True
                    start_checked_profile(args, result, name)
                    status.set("Managed launch requested. Watch Workspace session events for reported readiness.")
                except ValueError as exc:
                    status.set(str(exc))
                except OSError:
                    status.set("Launch failed. Check the selected executable and configuration.")
            refresh_server_controls()
            return
        refresh_server_controls()
        if mode == "register":
            status.set(("Registration succeeded for the previous selection." if stale else
                        "Helper registered. Capture permissions and settings were not changed.") if result is not None else
                        "Registration failed or was interrupted. Inspect the registration before retrying.")
            return
        report.configure(state="normal")
        report.delete("1.0", "end")
        if mode in ("memory", "storage") and (stale or result is None):
            memory_summary.set("Check unavailable or outdated. Run Check archive health again.")
        if stale:
            status.set("Settings changed during the check. Run it again.")
            report.insert("1.0", "Report discarded because its settings are no longer current.")
        elif result is None:
            status.set("Recall check unavailable. Verify transcript access and select an updated bridge." if mode == "probe" else
                       "Check failed or timed out. Verify paths and configuration.")
            report.insert("1.0", "No valid report was returned.")
        else:
            report.insert("1.0", json.dumps(result, indent=2))
            status.set("Local recall check complete. Matches do not prove accurate or complete recall." if mode == "probe" else
                       "Local archive health retrieved. Host completeness is not verified." if mode == "memory" else
                       "Configuration valid. Use Start Server to launch." if result.get("tunnelConfigured") or result.get("bearerConfigured") else
                       "Configure authentication with Quickstart before starting.")
            if mode in ("memory", "storage"):
                size = result.get("database_bytes")
                archive_size.set(format_bytes(size))
                memory_summary.set(memory_health_summary(result))
            if mode == "storage":
                disk_free.set(format_bytes(result.get("workspace_free_bytes")))
                archive_size.set(format_bytes(result.get("database_bytes")))
                status.set("Storage inspection complete. No files changed.")
            if page_name.get() == "Settings" and mode not in ("memory", "storage"):
                select_page("Diagnostics")
        report.configure(state="disabled")

    def start_checked_profile(args, result, name):
        if result is None:
            raise ValueError("Start blocked: invalid configuration or unavailable bridge.")
        if not (result.get("tunnelConfigured") is True or result.get("bearerConfigured") is True):
            raise ValueError("Start blocked: configure authentication first.")
        if result.get("portOccupied"):
            if any(item.port == result["port"] for item in managed.running()):
                raise ValueError("Start blocked: another managed profile is using the selected port.")
            raise ValueError("Start blocked: selected port already has a listener.")
        selected_config = args[args.index("--config") + 1]
        if ListenerPortSnapshot.fingerprint(selected_config) != result["configStamp"]:
            raise ValueError("Configuration changed during validation. Start again.")
        managed.start(args, operation_directory(args, "serve"), configuration=selected_config,
                      port=result["port"], tunnel=result["tunnelFingerprint"], label=name)
        schedule_process_poll()

    def cancel_launch_batch():
        if launch_batch is None or launch_batch["cancelled"]:
            return
        launch_batch["cancelled"] = True
        launch_batch["pending"].clear()
        status.set("Cancelling queued launches after the current check.")
        refresh_server_controls()

    def start_all_profiles():
        nonlocal launch_batch, operation_busy
        if operation_busy or closing or restarting is not None or not server_profiles:
            return
        try:
            overrides = current_overrides()
        except ValueError as exc:
            status.set(str(exc))
            return
        # Each job owns its configuration paths and port. Validation is
        # serial and leaves the operator's selected settings untouched.
        pending = deque((name, tuple(fields[key] for key in SERVER_PROFILE_FIELDS))
                        for name, fields in sorted(server_profiles.items()))
        launch_batch = run = {"pending": pending, "cancelled": False, "started": 0, "already_running": 0, "failures": []}
        operation_busy = True
        for button in operations:
            button.state(["disabled"])

        def done():
            nonlocal launch_batch, operation_busy
            launch_batch = None
            operation_busy = False
            for button in operations:
                button.state(["!disabled"])
            prefix = "Launch queue cancelled" if run["cancelled"] else "Launch queue complete"
            amount = len(run["failures"])
            status.set(f"{prefix} · {run['started']} requested · {run['already_running']} already running · {amount} failed"
                       + (". See Diagnostics." if amount else "."))
            if amount:
                report.configure(state="normal")
                report.delete("1.0", "end")
                report.insert("1.0", "\n".join(f"{name} · {reason}" for name, reason in run["failures"]))
                report.configure(state="disabled")
            refresh_server_controls()

        def advance():
            while pending:
                name, (executable, workspace, selected_config, port) = pending.popleft()
                if managed.active_for(selected_config):
                    run["already_running"] += 1
                    continue
                status.set(f"Validating profile {name}…")
                result_queue = queue.Queue(maxsize=1)

                def worker():
                    try:
                        locations = checked_locations(executable, workspace, selected_config)
                        check_args = bridge_arguments(locations, overrides, "validate", port)
                        serve_args = bridge_arguments(locations, overrides, "serve", port)
                        result_queue.put((serve_args, run_local_check(check_args, "start"), None))
                    except ValueError as exc:
                        result_queue.put((None, None, str(exc)))
                    except (OSError, RuntimeError):
                        result_queue.put((None, None, "Could not resolve the profile paths."))

                def receive():
                    try:
                        args, result, error = result_queue.get_nowait()
                    except queue.Empty:
                        schedule_operation(receive)
                        return
                    if run["cancelled"]:
                        done()
                        return
                    if error is None:
                        try:
                            start_checked_profile(args, result, name)
                            run["started"] += 1
                        except ValueError as exc:
                            error = str(exc)
                        except OSError:
                            error = "Launch failed. Check the selected executable and configuration."
                    if error is not None:
                        run["failures"].append((name, error))
                    refresh_server_controls()
                    advance()

                try:
                    threading.Thread(target=worker, daemon=True).start()
                except RuntimeError:
                    run["failures"].append((name, "Could not start the validation worker."))
                    continue
                schedule_operation(receive)
                return
            done()

        refresh_server_controls()
        advance()

    def validate(mode="validate"):
        nonlocal operation_busy, pending_start
        if operation_busy:
            return
        try:
            args = arguments("validate" if mode == "start" else "memory" if mode == "storage" else mode)
        except (ValueError, OSError) as exc:
            messagebox.showerror("Check settings", str(exc), parent=root)
            return
        if mode == "register" and not messagebox.askyesno("Register browser helper",
                "Register this extension for the selected workspace? Existing registrations are not overwritten. Capture permissions will not change.", parent=root):
            return
        status.set("Registering browser helper…" if mode == "register" else "Checking local configuration or archive…")
        original_query = query.get() if mode == "probe" else None
        original_launch_epoch = launch_epoch
        for button in operations:
            button.state(["disabled"])
        operation_busy = True
        pending_start = mode == "start"
        refresh_server_controls()
        results = queue.Queue(maxsize=1)
        def worker():
            results.put(run_local_check(args, mode, original_query))
        def poll():
            try:
                result = results.get_nowait()
            except queue.Empty:
                schedule_operation(poll)
                return
            display(result, mode, args, original_query, original_launch_epoch)
        threading.Thread(target=worker, daemon=True).start()
        schedule_operation(poll)
    validate_button = ttk.Button(launch_buttons, text="Validate configuration", command=validate, style="Accent.TButton")
    validate_button.pack(side="left", padx=(0, 8))
    ttk.Button(launch_buttons, text="Copy Quickstart", command=lambda: copy("quickstart")).pack(side="left", padx=(0, 8))
    ttk.Button(launch_buttons, text="Copy Start", command=lambda: copy("serve")).pack(side="left")
    start_button = ttk.Button(server_actions, text="Start", command=start_server, style="Toolbar.Accent.TButton")
    start_button.pack(side="left", padx=(0, 6))
    stop_button = ttk.Button(server_actions, text="Stop", command=stop_server, style="Toolbar.TButton")
    stop_button.pack(side="left", padx=(0, 6))
    restart_button = ttk.Button(server_actions, text="Restart", command=lambda: stop_server(True), style="Toolbar.TButton")
    restart_button.pack(side="left")
    batch_actions = ttk.Frame(locations)
    batch_actions.grid(row=13, column=0, columnspan=3, sticky="w")
    start_all_button = ttk.Button(batch_actions, text="Start all saved profiles", command=start_all_profiles)
    cancel_all_button = ttk.Button(batch_actions, text="Cancel queued launches", command=cancel_launch_batch)
    stop_all_button = ttk.Button(batch_actions, text="Stop all managed", command=stop_all_servers)
    for button in (start_all_button, cancel_all_button, stop_all_button):
        button.pack(side="left", padx=(0, 8))
    setup_actions = ttk.Frame(launch)
    setup_actions.grid(row=4, column=0, columnspan=3, sticky="ew", pady=(8, 0))
    command_button = ttk.Button(setup_actions, text="Review command access", command=review_commands,
                                style="Accent.TButton")
    command_button.pack(side="left", padx=(0, 8))
    bulk_install_button = ttk.Button(launch, text="Install all missing tools…",
                                     command=lambda: review_commands("performance", packages_only=True),
                                     style="Accent.TButton")
    bulk_install_button.grid(row=5, column=0, columnspan=3, sticky="w", pady=(8, 0))
    setup_menu = ttk.Menubutton(setup_actions, text="Copy tool setup")
    setup_choices = tk.Menu(setup_menu, tearoff=False)
    for label, setup_profile in (("Essential utilities", "essential"), ("Build toolchain", "build"),
                                 ("Build + performance tools", "performance")):
        setup_choices.add_command(label=label, command=lambda p=setup_profile: copy_tool_setup(p))
    setup_choices.add_separator()
    setup_choices.add_command(label="Compiler cache only (sccache)",
                              command=lambda: copy_tool_setup("performance", ("sccache",)))
    setup_choices.add_command(label="Search only (ripgrep)",
                              command=lambda: copy_tool_setup("essential", ("rg",)))
    setup_choices.add_command(label="CMake and Ninja only",
                              command=lambda: copy_tool_setup("build", ("cmake", "ninja")))
    setup_choices.add_separator()
    setup_choices.add_command(label="Performance + review selected configuration",
                              command=lambda: copy_tool_setup("performance", review_access=True))
    setup_choices.add_command(label="Install performance tools and review access",
                              command=lambda: review_commands("performance"))
    setup_menu.configure(menu=setup_choices)
    setup_menu.pack(side="left")
    memory_button = ttk.Button(health, text="Check archive health", command=lambda: validate("memory"))
    memory_button.grid(row=4, column=0, sticky="w")
    ttk.Button(health, text="View diagnostics", command=lambda: select_page("Diagnostics")).grid(row=4, column=1, sticky="w", padx=(8, 0))
    ttk.Button(capture_buttons, text="Copy extension folder", command=copy_extension_folder).pack(side="left", padx=(0, 8))
    ttk.Button(capture_buttons, text="Copy registration command", command=lambda: copy("register")).pack(side="left", padx=(0, 8))
    register_button = ttk.Button(companion, text="Register browser", command=lambda: validate("register"), style="Accent.TButton")
    register_button.grid(row=6, column=0, columnspan=3, sticky="w", pady=(10, 0))
    probe_button = ttk.Button(probe, text="Check recall locally", command=lambda: validate("probe"), style="Accent.TButton")
    probe_button.grid(row=4, column=0, columnspan=3, sticky="w", pady=(4, 0))
    storage_button = ttk.Button(storage_group, text="Refresh storage", command=lambda: validate("storage"))
    storage_button.grid(row=3, column=0, columnspan=3, sticky="w")
    operations = (validate_button, memory_button, register_button, probe_button, storage_button)

    def select_managed_profile(*_, refresh=True):
        nonlocal manager, external_listener, last_event_revision, last_events
        if switching_profile:
            return
        if managed.select(config.get()):
            manager = managed.selected
            last_event_revision = -1
            last_events = ()
        external_listener = False
        if refresh:
            refresh_server_controls()

    for variable in (config, development_port_setting):
        traces.append((variable, variable.trace_add("write", select_managed_profile)))
    refresh_server_controls()
    listener_timer = root.after(100, check_listener)
    return {"variables": variables, "values": values, "select_page": select_page,
            "save": save_preferences, "close": close, "arguments": arguments,
            "save_status": save_status, "pages": pages, "managed_bridges": managed,
            "start_button": start_button, "stop_button": stop_button, "restart_button": restart_button,
            "start_all_button": start_all_button, "cancel_all_button": cancel_all_button, "stop_all_button": stop_all_button,
            "status": status, "managed_status": managed_status, "command_button": command_button,
            "running_profiles": running_profiles,
            "connection_picker": connection_picker, "choose_connection": choose_connection,
            "advanced_visible": advanced_visible,
            "toggle_connection_settings": toggle_connection_settings,
            "connection_settings": locations, "tunnel_settings": tunnel_group,
            "bulk_install_button": bulk_install_button,
            "server_profile_name": server_profile_name, "profile_buttons": profile_buttons,
            "workspace_button": workspace_button, "integration_workspace_button": integration_workspace_button,
            "manage_profiles_button": manage_profiles_button,
            "tool_setup_menu": setup_choices,
            "page_canvas": page_canvas, "page_host": page_host, "storage_button": storage_button,
            "horizontal_scroll": horizontal_scroll,
            "process_metric": process_metric, "tools_metric": tools_metric,
            "disk_free": disk_free, "archive_size": archive_size,
            "memory_button": memory_button, "memory_summary": memory_summary,
            "design": design, "nav": nav, "brand": brand, "sidebar": sidebar,
            "page_scroll": page_scroll, "review_rows": review_rows,
            "review_actions": review_actions, "console_text": console_text, "console": console,
            "inventory_table": inventory_table,
            "integration_button": integration_button, "integration_rows": integration_rows,
            "integration_overview": integration_overview, "integration_overview_button": integration_overview_button,
            "editor_name": editor_name, "editor_fields": editor_fields, "editor_buttons": editor_buttons,
            "editor_status": editor_status, "editor_combo": editor_combo,
            "integration_profile_combo": integration_profile_combo, "integration_load_button": integration_load_button,
            "integration_status": integration_status,
            "tunnel_id": tunnel_id, "tunnel_key": tunnel_key, "tunnel_ref": tunnel_ref,
            "tunnel_legacy": tunnel_legacy, "tunnel_buttons": tunnel_buttons, "tunnel_status": tunnel_status,
            "connections_cards": connections_cards, "connections_refresh": connections_refresh,
            "render_connections": render_connections,
            "connections_status": connections_status,
            "setup_card": launch,
            "copy_install_button": copy_install_button, "copy_console": copy_console}


def main():
    # A console launch validates Tk before detaching. The launcher can
    # therefore try another interpreter without a separate probe process.
    try:
        import tkinter as tk
    except ImportError:
        sys.exit("The optional panel requires Python 3 with Tk. On Ubuntu/Debian install python3-tk; on Fedora install python3-tkinter. The server does not require Python.")
    # Resolve a real console interpreter before spawning its GUI sibling.
    if os.name == "nt" and sys.argv[1:] == ["--detach-window"]:
        window_python = Path(sys.executable).with_name("pythonw.exe")
        if window_python.is_file():
            try:
                subprocess.Popen([str(window_python), "-B", str(Path(__file__).resolve())],
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL, close_fds=True)
                return
            except OSError:
                pass
    refresh_windows_path()
    try:
        root = tk.Tk()
    except tk.TclError:
        sys.exit("The panel requires a graphical desktop session (X11, Wayland via XWayland, or WSLg).")
    # Never map an unstyled or partially constructed window. Build one
    # selected page's geometry before the first visible frame.
    root.withdraw()
    build_panel(root)
    root.update_idletasks()
    root.deiconify()
    root.mainloop()


if __name__ == "__main__":
    main()
