"""Review and optionally provision a conservative set of development tools.

The default is read-only. Installation requires an explicit local terminal
confirmation of the fixed package-manager plan. Configuration permission
changes require a separate review and retain an original-file backup.
"""
import argparse
import codecs
from functools import lru_cache
import hashlib
from itertools import islice
import json
import os
from pathlib import Path, PureWindowsPath
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
import uuid


COMMON = (
    "git", "cargo", "rustc", "rustfmt", "rust-analyzer", "rustup",
    "node", "npm", "npx", "bun", "python", "python3", "pip", "uv",
    "rg", "cmake", "ninja", "make", "clang", "clang++", "clangd",
    "sqlite3", "tar", "zip", "unzip", "ccache", "sccache",
    "codspeed", "codspeed-runner", "cargo-nextest", "cargo-audit",
    "cargo-bloat", "hyperfine", "shellcheck",
    "cargo-llvm-lines", "cargo-flamegraph", "cargo-deny", "cargo-machete",
    "samply", "clang-format", "clang-tidy", "lld", "llvm-config", "llvm-profdata",
    "llvm-cov", "fd", "jq", "ctest", "meson", "pkg-config", "zstd", "ruff",
    "pytest", "typescript-language-server", "pyright-langserver",
)
NATIVE = {
    "Darwin": ("lldb", "swiftc", "xcodebuild", "xcrun", "xctrace", "sips", "plutil", "codesign",
               "swift", "swift-format", "sourcekit-lsp", "sample", "spindump", "vmmap"),
    "Windows": ("pythonw", "py", "cl", "link", "dumpbin", "msbuild", "cdb", "windbg", "clang-cl"),
    "Linux": ("gdb", "lldb", "perf", "valgrind", "strace", "readelf", "objdump", "xvfb-run"),
}
DEFAULT_ALLOWED = ("bun", "npm", "npx", "node", "git", "python", "pip", "cargo", "make")
CONFIG_LIMIT = 1024 * 1024
MCP_INVENTORY_LIMIT = 128

# Ordered groups: a package is requested once even when several commands
# share it. Profiles are cumulative and intentionally omit heavyweight SDKs,
# global npm/pip installs, and packages from arbitrary project manifests.
PROFILES = ("essential", "build", "performance")
PACKAGES = {
    "brew": (
        (0, ("git",), "git"), (0, ("python3",), "python"),
        (0, ("node", "npm"), "node"), (0, ("rg",), "ripgrep"),
        (1, ("cargo", "rustc"), "rust"), (1, ("cmake",), "cmake"),
        (1, ("ninja",), "ninja"), (1, ("jq",), "jq"),
        (2, ("ccache",), "ccache"), (2, ("sccache",), "sccache"),
        (2, ("hyperfine",), "hyperfine"), (2, ("shellcheck",), "shellcheck"),
        (2, ("uv",), "uv"), (2, ("cargo-nextest",), "cargo-nextest"),
        (2, ("cargo-audit",), "cargo-audit"), (2, ("cargo-bloat",), "cargo-bloat"),
        (2, ("cargo-llvm-lines",), "cargo-llvm-lines"), (2, ("samply",), "samply"),
        (2, ("fd",), "fd"), (2, ("ruff",), "ruff"),
        (2, ("meson",), "meson"), (2, ("cargo-deny",), "cargo-deny"),
        (2, ("cargo-flamegraph",), "cargo-flamegraph"), (2, ("swift-format",), "swift-format"),
    ),
    "apt-get": (
        (0, ("git",), "git"), (0, ("python3",), "python3"),
        (0, ("node",), "nodejs"), (0, ("npm",), "npm"),
        (0, ("rg",), "ripgrep"), (1, ("cargo",), "cargo"),
        (1, ("rustc",), "rustc"), (1, ("cmake",), "cmake"),
        (1, ("ninja",), "ninja-build"), (1, ("make",), "make"),
        (1, ("clang",), "clang"), (1, ("jq",), "jq"),
        (2, ("ccache",), "ccache"), (2, ("sccache",), "sccache"),
        (2, ("hyperfine",), "hyperfine"),
        (2, ("shellcheck",), "shellcheck"),
    ),
    "dnf": (
        (0, ("git",), "git"), (0, ("python3",), "python3"),
        (0, ("node", "npm"), "nodejs"), (0, ("rg",), "ripgrep"),
        (1, ("cargo",), "cargo"), (1, ("rustc",), "rust"),
        (1, ("cmake",), "cmake"), (1, ("ninja",), "ninja-build"),
        (1, ("make",), "make"), (1, ("clang",), "clang"),
        (1, ("jq",), "jq"), (2, ("ccache",), "ccache"), (2, ("sccache",), "sccache"),
        (2, ("hyperfine",), "hyperfine"), (2, ("shellcheck",), "ShellCheck"),
    ),
    "winget": (
        (0, ("git",), "Git.Git"), (0, ("python",), "Python.Python.3.13"),
        (0, ("node", "npm"), "OpenJS.NodeJS.LTS"),
        (0, ("rg",), "BurntSushi.ripgrep.MSVC"),
        (1, ("cargo", "rustc"), "Rustlang.Rustup"),
        (1, ("cmake",), "Kitware.CMake"), (1, ("ninja",), "Ninja-build.Ninja"),
        (1, ("clang",), "LLVM.LLVM"),
        (2, ("sccache",), "Mozilla.sccache"),
        (2, ("hyperfine",), "sharkdp.hyperfine"),
        (2, ("fd",), "sharkdp.fd"), (2, ("jq",), "jqlang.jq"),
        (2, ("ruff",), "astral-sh.ruff"), (2, ("shellcheck",), "koalaman.shellcheck"),
    ),
}


def local_search_path():
    """Discard implicit current-directory and relative PATH entries."""
    cwd = Path.cwd().resolve()
    directories = []
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        try:
            if entry and Path(entry).is_absolute() and Path(entry).resolve() != cwd:
                directories.append(entry)
        except (OSError, RuntimeError):
            continue
    return os.pathsep.join(dict.fromkeys(directories))


def refresh_windows_path():
    """Discover newly installed commands without restarting this GUI.

    Read saved PATH values; preserve the current process environment and
    append only absolute entries. No registry writes on discovery.
    """
    if os.name != "nt":
        return
    import winreg
    entries = os.environ.get("PATH", "").split(os.pathsep)
    seen = {os.path.normcase(os.path.normpath(p)) for p in entries if p}
    for hive, name in ((winreg.HKEY_LOCAL_MACHINE,
                        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"),
                       (winreg.HKEY_CURRENT_USER, "Environment")):
        try:
            with winreg.OpenKey(hive, name) as key:
                value, kind = winreg.QueryValueEx(key, "Path")
        except OSError:
            continue
        if kind not in (winreg.REG_SZ, winreg.REG_EXPAND_SZ) or not isinstance(value, str):
            continue
        for item in value.split(os.pathsep):
            item = os.path.expandvars(item.strip().strip('"'))
            normalized = os.path.normcase(os.path.normpath(item))
            if item and Path(item).is_absolute() and normalized not in seen:
                entries.append(item)
                seen.add(normalized)
    os.environ["PATH"] = os.pathsep.join(entries)


def llvm_path_repair():
    """Recognize the standard installed LLVM directory, not arbitrary files."""
    if os.name != "nt" or local_lookup()("clang"):
        return None
    base = os.environ.get("ProgramFiles")
    if not base or not Path(base).is_absolute():
        return None
    directory = Path(base) / "LLVM" / "bin"
    if (directory / "clang.exe").is_file() and directory.resolve() == directory:
        return str(directory)
    return None


def repair_llvm_path(expected):
    """Explicit local operator action: append the reviewed LLVM user PATH."""
    if os.name != "nt" or llvm_path_repair() != expected or not expected:
        raise ValueError("LLVM PATH repair changed; review again")
    import winreg
    with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, "Environment", 0,
                           winreg.KEY_QUERY_VALUE | winreg.KEY_SET_VALUE) as key:
        try:
            old, kind = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            old, kind = "", winreg.REG_EXPAND_SZ
        if not isinstance(old, str) or kind not in (winreg.REG_SZ, winreg.REG_EXPAND_SZ):
            raise ValueError("Unsupported user PATH; edit it in Windows settings")
        if any(os.path.normcase(os.path.normpath(os.path.expandvars(p.strip().strip('"')))) ==
               os.path.normcase(os.path.normpath(expected)) for p in old.split(";") if p):
            raise ValueError("LLVM is already in saved PATH; refresh and review again")
        updated = old + (";" if old and not old.endswith(";") else "") + expected
        if len(updated) > 32767:
            raise ValueError("User PATH exceeds Windows environment limit")
        winreg.SetValueEx(key, "Path", 0, kind, updated)
    refresh_windows_path()
    if not local_lookup()("clang"):
        raise ValueError("LLVM PATH saved, but Clang still cannot be resolved")


def local_lookup():
    """Snapshot absolute PATH directories once for one inventory operation."""
    cwd = Path.cwd().resolve()
    search = local_search_path()
    def lookup(name):
        if not search:
            return None
        found = shutil.which(name, path=search)
        try:
            if found and Path(found).is_absolute() and Path(found).resolve().parent != cwd:
                return found
        except (OSError, RuntimeError):
            pass
        return None

    return lookup


def provision_plan(system, profile, which=None, elevated=False, *, selected=None):
    if system not in NATIVE or profile not in PROFILES:
        raise ValueError("Unsupported platform or tool profile")
    if which is None:
        which = local_lookup()
    names = {"Darwin": ("brew",), "Windows": ("winget",),
             "Linux": ("apt-get", "dnf", "brew")}[system]
    available = [(name, str(path)) for name in names if (path := which(name))]
    # Linux distributions with multiple native managers need an operator choice.
    native = [pair for pair in available if pair[0] != "brew"]
    if len(native) > 1:
        available = []
    elif native:
        available = native
    manager, path = available[0] if available else (None, None)
    groups = PACKAGES.get(manager, ())
    catalog = set(COMMON + NATIVE[system])
    requested = [(tuple(name for name in commands if name in catalog), package)
                 for level, commands, package in groups
                 if level <= PROFILES.index(profile) and catalog.intersection(commands)]
    selection = None
    if selected is not None:
        if (not isinstance(selected, (list, tuple)) or not selected or len(selected) > len(COMMON) or
                any(not isinstance(name, str) for name in selected)):
            raise ValueError("Expected a bounded list of tool names")
        wanted = set(selected)
        mapped = {name for commands, _ in requested for name in commands}
        if wanted - mapped:
            raise ValueError("Tools not mapped in selected manager/profile: " + ", ".join(sorted(wanted - mapped)))
        requested = [(tuple(name for name in commands if name in wanted), package)
                     for commands, package in requested if wanted.intersection(commands)]
        selection = list(dict.fromkeys(name for commands, _ in requested for name in commands))
    inventory = report(system, [], which, candidates=selection)
    found = set(inventory["installed_candidates"])
    packages = list(dict.fromkeys(package for commands, package in requested
                                  if any(name not in found for name in commands)))
    prefix = [path] if path else []
    blocked = None
    if manager in ("apt-get", "dnf") and packages and not elevated:
        sudo = which("sudo")
        if not sudo:
            blocked = "Native Linux installation requires a local administrator (sudo not found)."
        else:
            prefix = [str(sudo), path]
    if not manager:
        blocked = "No supported unambiguous package manager found. Install Homebrew, WinGet, APT or DNF locally; other distributions require manual setup."
    if path and system == "Windows" and PureWindowsPath(path).suffix.lower() != ".exe":
        blocked = "WinGet must resolve to an executable, not a script."
    if blocked or not packages:
        steps = []
    elif manager == "brew":
        steps = [prefix + ["install", *packages]]
    elif manager == "apt-get":
        steps = [prefix + ["--no-install-recommends", "--no-remove", "install", *packages]]
    elif manager == "dnf":
        steps = [prefix + ["--setopt=install_weak_deps=False", "install", *packages]]
    else:
        steps = [prefix + ["install", "--id", package, "--exact", "--source", "winget", "--no-upgrade"]
                 for package in packages]
    return {"platform": system, "profile": profile, "manager": manager, "packages": packages,
            "selected": selection,
            "steps": steps, "blocked": blocked,
            "requested_commands": list(dict.fromkeys(name for commands, _ in requested for name in commands)),
            "remaining_unmapped": [name for name in inventory["missing_candidates"] + inventory["unverified_candidates"]
                                   if not any(name in commands for commands, _ in requested)]}


def provision_summary(plan):
    return "\n".join((
        f"{plan['platform']} / {plan['profile']} / {plan['manager'] or 'unsupported'}",
        "Requested commands: " + (", ".join(plan["requested_commands"]) or "None"),
        "Packages: " + (", ".join(plan["packages"]) or "None"),
        "Exact argument vectors: " + json.dumps(plan["steps"], ensure_ascii=False),
        "Outside selected catalog/profile: " + (", ".join(plan["remaining_unmapped"]) or "None"),
        plan["blocked"] or "Package manager may install or update dependencies and ask for credentials or agreements.",
        "No automatic system upgrade, package-manager bootstrap, or permission change.",
    ))


def package_choices(plan):
    """One checkbox per reviewed package; related executables stay grouped."""
    if plan.get("blocked"):
        return []
    names = set(plan["requested_commands"])
    packages = set(plan["packages"])
    return [(package, tuple(name for name in commands if name in names))
            for _, commands, package in PACKAGES.get(plan["manager"], ())
            if package in packages and names.intersection(commands)]


def select_package_plan(plan, selected):
    """Narrow an already displayed plan without another discovery pass."""
    groups = package_choices(plan)
    wanted = set(selected)
    if not wanted or wanted.difference(package for package, _ in groups):
        raise ValueError("Select only reviewed packages")
    packages = [package for package in plan["packages"] if package in wanted]
    commands = list(dict.fromkeys(name for package, names in groups
                                  if package in wanted for name in names))
    if plan["manager"] == "winget":
        steps = [step for step in plan["steps"] if step[step.index("--id")+1] in wanted]
    else:
        step = plan["steps"][0]
        steps = [step[:-len(plan["packages"])] + packages]
    return {**plan, "packages": packages, "steps": steps, "selected": commands,
            "requested_commands": commands, "remaining_unmapped": []}


def install_reviewed(plan, *, which=None, elevated=False, run=subprocess.run):
    # Called only by the interactive local CLI after approval. Recheck the
    # fixed plan and manager paths; never execute caller-supplied argv.
    current = provision_plan(plan["platform"], plan["profile"], which, elevated, selected=plan["selected"])
    if current != plan:
        raise ValueError("Installation plan changed; review again")
    if current["blocked"]:
        raise ValueError(current["blocked"])
    return execute_reviewed_steps(current, which, run)


def execute_reviewed_steps(current, which, run):
    env = os.environ.copy()
    env["PATH"] = local_search_path()
    if current["platform"] == "Windows":
        env["NoDefaultCurrentDirectoryInExePath"] = "1"
    if current["manager"] == "brew":
        env["HOMEBREW_NO_AUTO_UPDATE"] = "1"
        env["HOMEBREW_NO_INSTALL_UPGRADE"] = "1"
        env["HOMEBREW_NO_INSTALL_CLEANUP"] = "1"
    for args in current["steps"]:
        # Keep package-manager output/prompts in the operator's terminal.
        # Stop on failure; do not retry uncertain or partially applied installs.
        try:
            run(args, shell=False, cwd=str(Path.home()), env=env, check=True)
        except subprocess.CalledProcessError as exc:
            if current["manager"] == "winget" and "--no-upgrade" in args:
                # These documented WinGet outcomes do not authorize an
                # upgrade. Continue other reviewed packages, but never mark
                # this command ready until the final independent PATH scan.
                if exc.returncode & 0xffffffff in (0x8A15002B, 0x8A150061):
                    continue
            raise
    if which is None and current["platform"] == "Windows":
        refresh_windows_path()
    found = set(report(current["platform"], [], which, candidates=current["requested_commands"])["installed_candidates"])
    return [name for name in current["requested_commands"] if name not in found]


def desktop_provision_plan(system, profile, which=None, elevated=False, *, selected=None, wsl=None):
    """Plan a local GUI-confirmed install; no execution or policy change."""
    if which is None:
        which = local_lookup()
    # The GUI cannot answer a terminal sudo password prompt. Prefer the
    # desktop's own authorization dialog, then cached sudo authorization.
    plan = provision_plan(system, profile, which, elevated=True, selected=selected)
    if plan["blocked"] or not plan["steps"]:
        return plan
    manager = plan["manager"]
    if manager == "winget":
        for step in plan["steps"]:
            step.extend(("--silent", "--disable-interactivity"))
    if system == "Linux" and manager in ("apt-get", "dnf"):
        step = plan["steps"][0]
        if not elevated:
            # Never elevate a package manager or authorization executable
            # discovered in a project or user-writable PATH directory.
            if step[0] != "/usr/bin/" + manager:
                plan["blocked"] = "Desktop elevation requires the system package manager in /usr/bin."
            elif (not (wsl if wsl is not None else "microsoft" in platform.release().casefold())
                  and which("pkexec") == "/usr/bin/pkexec"):
                step[:0] = ["/usr/bin/pkexec"]
            elif which("sudo") == "/usr/bin/sudo":
                step[:0] = ["/usr/bin/sudo", "-n"]
            else:
                plan["blocked"] = "Desktop authorization unavailable; use Copy tool setup in a local terminal."
        if plan["blocked"]:
            plan["steps"] = []
        else:
            step.insert(step.index("install"), "--assume-yes" if manager == "apt-get" else "--assumeyes")
    return plan


def install_desktop_reviewed(plan, *, which=None, elevated=False, run=subprocess.run):
    """Only called from a local desktop confirmation, never an MCP endpoint."""
    current = desktop_provision_plan(plan["platform"], plan["profile"], which, elevated,
                                     selected=plan.get("selected"))
    if current != plan:
        raise ValueError("Installation plan changed; review again")
    if current["blocked"]:
        raise ValueError(current["blocked"])
    def execute(args, **kwargs):
        if current["platform"] == "Windows" and os.name == "nt":
            # Silent desktop steps fail rather than accepting agreements.
            # Native UAC prompts remain controlled by Windows.
            kwargs["creationflags"] = subprocess.CREATE_NO_WINDOW
        kwargs.update(stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                      stderr=subprocess.DEVNULL)
        run(args, **kwargs)
    return execute_reviewed_steps(current, which, execute)


def stream_install_step(args, *, output, **kwargs):
    """Local installer output only; no shell, no password input, no disk log."""
    check = kwargs.pop("check", False)
    kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    output("\n> " + " ".join(args) + "\n")
    decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
    with subprocess.Popen(args, **kwargs) as process:
        while True:
            chunk = process.stdout.read1(4096)
            if not chunk:
                break
            output(decoder.decode(chunk))
        output(decoder.decode(b"", final=True))
        code = process.wait()
    output(f"\n[Process exited with code {code}]\n")
    if check and code:
        raise subprocess.CalledProcessError(code, args)


def desktop_failure(stage, exc):
    """Keep actionable package/phase diagnostics local."""
    if isinstance(exc, subprocess.CalledProcessError):
        args = exc.cmd if isinstance(exc.cmd, (list, tuple)) else []
        code = exc.returncode
        if "--id" in args and args.index("--id") + 1 < len(args):
            package = args[args.index("--id") + 1]
            return (f"WinGet stopped at {package} (0x{code & 0xffffffff:08X}). "
                    "See Installation console. If interaction is required, use Copy install command in a terminal. "
                    "Earlier packages may have installed; no command permissions changed.")
        if args and args[0] in ("/usr/bin/sudo", "/usr/bin/pkexec", "/usr/bin/x-terminal-emulator"):
            return (f"Linux package installation or authorization failed (exit {code}). "
                    "See Installation console. In WSL or Linux, if sudo needs a password, copy the install command into a local terminal. "
                    "No command permissions changed.")
        return f"Package installation failed (exit {code}). No command permissions changed."
    if isinstance(exc, json.JSONDecodeError):
        return f"Configuration JSON is invalid at line {exc.lineno}, column {exc.colno}."
    if isinstance(exc, (ValueError, OSError)):
        return f"{stage.capitalize()} failed: {str(exc)[:500]}"
    return f"{stage.capitalize()} failed ({type(exc).__name__}). Review paths and permissions."


def report(system, allowed, which=None, *, candidates=None):
    if system not in NATIVE:
        raise ValueError("Unsupported operating system")
    if which is None:
        which = local_lookup()
    if (not isinstance(allowed, list) or len(allowed) > 4096 or
            any(not isinstance(item, str) or not item or len(item) > 256
                for item in allowed)):
        raise ValueError("Expected a bounded JSON array of command names")
    catalog = COMMON + NATIVE[system]
    if candidates is None:
        candidates = catalog
    else:
        wanted = set(candidates)
        if wanted.difference(catalog):
            raise ValueError("Unknown command in inventory scope")
        candidates = tuple(name for name in catalog if name in wanted)
    present, absent, unverified = [], [], []
    for name in candidates:
        location = which(name)
        if not location:
            absent.append(name)
        elif (system == "Windows" and isinstance(location, (str, os.PathLike))
              and "windowsapps" in (part.casefold() for part in PureWindowsPath(location).parts)):
            # Store aliases can point at an absent runtime (or a real app).
            # A path lookup is not proof of executable readiness. Do not
            # propose expanding permissions for an unverified alias.
            unverified.append(name)
        else:
            present.append(name)
    current = set(allowed)
    add = [name for name in present if name not in current]
    return {
        "platform": system,
        "installed_candidates": present,
        "missing_candidates": absent,
        "unverified_candidates": unverified,
        "ready_candidates": [name for name in present if name in current],
        "allowed_not_found": [name for name in absent if name in current],
        "suggested_additions": add,
        "merged_allowed_commands": list(dict.fromkeys([*allowed, *add])),
        "policy_changed": False,
    }


def inventory_rows(result):
    """Bounded catalog-only view; never return arbitrary configured names."""
    allowed = set(result["merged_allowed_commands"])
    if not result["policy_changed"]:
        allowed.difference_update(result["suggested_additions"])
    return [
        {"command": name, "availability": availability,
         "permission": "Allowed" if name in allowed else "Not granted"}
        for names, availability in ((result["missing_candidates"], "Not found"),
                                    (result["unverified_candidates"], "Unverified alias"),
                                    (result["installed_candidates"], "Found on PATH"))
        for name in sorted(names)
    ]


def review_summary(result):
    """Readable inventory, independent of whether there are merge candidates."""
    def group(title, names):
        return f"{title} ({len(names)}):\n" + (", ".join(names) if names else "None")

    applied = result["policy_changed"]
    return "\n\n".join((
        f"{result['platform']} · selected configuration and local PATH",
        group("Found on PATH and previously allowed" if applied else "Found on PATH and allowed", result["ready_candidates"]),
        group("Added to selected configuration" if applied else "Found on PATH, permission not configured", result["suggested_additions"]),
        group("Not found on this PATH", result["missing_candidates"]),
        group("Already allowed but not found", result["allowed_not_found"]),
        group("Unverified WindowsApps aliases", result["unverified_candidates"]),
        ("Configuration updated; restart the relevant bridge." if applied else
         "Review proposed permissions before applying." if result["suggested_additions"] else
         "No new permissions proposed."),
        "Discovery does not run or install software. PATH may differ from a terminal or running bridge. "
        "The selected file is not proof of the running bridge's effective policy.",
    ))


def reviewed_inventory_rows(result, plan=None):
    """Explain readiness and supported installation separately from permission."""
    packages = {name: package for package, names in package_choices(plan)
                for name in names} if plan else {}
    rows = inventory_rows(result)
    for row in rows:
        package = packages.get(row["command"]) if row["availability"] != "Found on PATH" else None
        row["package"] = package
        if row["availability"] == "Found on PATH":
            action = "Ready" if row["permission"] == "Allowed" else "Grant access"
        elif package:
            action = "Install " + package
        elif plan is None:
            action = "Review installation"
        elif plan["blocked"]:
            action = "Installer unavailable"
        else:
            action = "Manual setup / PATH"
        row["action"] = action
    return rows


def command_review(path, system, profile, which=None, *, selected=None):
    # One short-lived snapshot. Never reuse discovery across installs or
    # approval boundaries; no credentials or configuration hashes returned.
    lookup = lru_cache(maxsize=128)(which if which is not None else local_lookup())
    result = merge_config(path, system, which=lookup)
    full = provision_plan(system, profile, lookup)
    plan = full if selected is None else provision_plan(system, profile, lookup, selected=selected)
    return {"rows": reviewed_inventory_rows(result, full), "plan": plan}


def config_read(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
        raise ValueError("Configuration must be a regular, nonlinked file")
    with path.open("rb") as stream:
        raw = stream.read(CONFIG_LIMIT + 1)
    if len(raw) > CONFIG_LIMIT:
        raise ValueError("Configuration exceeds the size limit")
    return raw, info


def unique_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError("Duplicate configuration key")
        obj[key] = value
    return obj


def reject_constant(_):
    raise ValueError("Nonfinite configuration number")


def string_list(value):
    return isinstance(value, list) and all(isinstance(entry, str) for entry in value)


def mcp_transport(spec):
    command, url, kind = (spec.get(key) for key in ("command", "url", "type"))
    if any(value is not None and not isinstance(value, str) for value in (command, url, kind)):
        return "unknown", "The transport settings are invalid."
    if kind is not None:
        kind = kind.lower()
    if command and command.strip() and url is None and kind in (None, "stdio"):
        transport = "stdio"
        if (spec.get("bearerTokenEnvVar") is not None or spec.get("httpHeaders") or spec.get("envHttpHeaders")):
            return transport, "The stdio transport has HTTP settings."
    elif url and url.strip() and command is None and kind in (None, "http", "streamable-http", "streamable_http"):
        transport = "http"
        if spec.get("args") or spec.get("env") or spec.get("cwd") is not None:
            return transport, "The HTTP transport has stdio settings."
    else:
        return "unknown", "The transport settings are missing or inconsistent."

    for key in ("cwd", "bearerTokenEnvVar"):
        value = spec.get(key)
        if value is not None and not isinstance(value, str):
            return transport, "The transport settings are invalid."
    args = spec.get("args")
    if args is not None and not string_list(args):
        return transport, "The transport settings are invalid."
    for key in ("env", "httpHeaders", "envHttpHeaders"):
        value = spec.get(key)
        if value is not None and (not isinstance(value, dict) or any(not isinstance(entry, str) for entry in value.values())):
            return transport, "The transport settings are invalid."
    return transport, None


def mcp_timeout_status(value):
    if value is None:
        return "default"
    if type(value) in (int, float) and 0 <= value < 2 ** 64 and float(value) < 2 ** 64:
        return "configured"
    return "invalid"


def mcp_inventory_row(index, spec):
    valid_object = isinstance(spec, dict)
    spec = spec if valid_object else {}
    transport, transport_issue = mcp_transport(spec)
    disabled = spec.get("disabled")
    enabled = None
    if valid_object and (disabled is None or isinstance(disabled, bool)):
        enabled = not disabled
    exposure = spec.get("mode")
    if valid_object and exposure is None:
        exposure = "direct"
    if exposure not in ("direct", "gateway", "catalog"):
        exposure = "unknown"
    allowed, excluded = spec.get("tools"), spec.get("disabledTools")
    allow_count = len(allowed) if string_list(allowed) else None
    exclude_count = 0 if excluded is None else len(excluded) if string_list(excluded) else None
    startup_timeout = mcp_timeout_status(spec.get("startupTimeoutSec"))
    tool_timeout = mcp_timeout_status(spec.get("toolTimeoutSec"))
    issue = transport_issue
    if not valid_object:
        issue = "The integration settings must be an object."
    elif enabled is None:
        issue = "The enabled setting is invalid."
    elif issue is None:
        if exposure == "unknown":
            issue = "The exposure mode is invalid."
        elif (allowed is not None and allow_count is None) or exclude_count is None:
            issue = "The tool filters are invalid."
        elif "invalid" in (startup_timeout, tool_timeout):
            issue = "A timeout setting is invalid."
    return {"index": index, "enabled": enabled, "transport": transport, "exposure": exposure,
            "allow_count": allow_count, "exclude_count": exclude_count, "startup_timeout": startup_timeout,
            "tool_timeout": tool_timeout, "issue": issue}


def mcp_inventory(path):
    """Summarize explicit MCP settings without emitting connection details or probing servers."""
    result = {"rows": [], "total": 0, "truncated": False, "issue": None}
    try:
        path = Path(os.path.abspath(path))
        if path.resolve(strict=True) != path:
            raise ValueError("Configuration path must not traverse links")
        raw, info = config_read(path)
        if os.name != "nt" and info.st_uid != os.getuid():
            raise ValueError("Configuration must belong to the local operator")
        config = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object, parse_constant=reject_constant)
        if not isinstance(config, dict):
            raise ValueError("Expected a configuration object")
    except (OSError, RuntimeError, ValueError):
        result["issue"] = "The selected configuration could not be read."
        return result
    servers = config.get("mcpServers")
    if servers is None:
        return result
    if not isinstance(servers, dict):
        result["issue"] = "MCP integrations must be configured as an object."
        return result
    # Server labels are arbitrary configuration text and can contain credentials.
    for index, (name, spec) in enumerate(islice(servers.items(), MCP_INVENTORY_LIMIT), start=1):
        row = mcp_inventory_row(index, spec)
        # Only disclose a fixed, known preset label; arbitrary keys may be secrets.
        if name == "Roblox_Studio":
            row["preset"] = "Roblox Studio"
        result["rows"].append(row)
    result["total"] = len(servers)
    result["truncated"] = len(servers) > MCP_INVENTORY_LIMIT
    return result


def replace_windows(path, replacement, backup):
    # ReplaceFileW preserves the original file's ACL. Never ignore ACL errors.
    import ctypes
    from ctypes import wintypes
    replace = ctypes.WinDLL("kernel32", use_last_error=True).ReplaceFileW
    replace.argtypes = [wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.LPCWSTR,
                        wintypes.DWORD, wintypes.LPVOID, wintypes.LPVOID]
    replace.restype = wintypes.BOOL
    if not replace(str(path), str(replacement), str(backup), 0, None, None):
        raise OSError("Windows replacement failed; inspect the original and backup before retrying")


def merge_config(path, system, apply=False, which=None, *, review=False, expected=None, candidates=None):
    # Intended for the local operator, not a bridge permission-escalation API.
    path = Path(os.path.abspath(path))
    if path.resolve(strict=True) != path:
        raise ValueError("Configuration path must not traverse links")
    raw, info = config_read(path)
    if os.name != "nt" and info.st_uid != os.getuid():
        raise ValueError("Configuration must belong to the local operator")
    config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant)
    if not isinstance(config, dict):
        raise ValueError("Expected a configuration object")
    result = report(system, config.get("allowedCommands", list(DEFAULT_ALLOWED)), which, candidates=candidates)
    # Review tokens stay local to the desktop panel. The CLI's ordinary
    # readiness report never includes a hash of a credential-bearing file.
    revision = hashlib.sha256(raw).hexdigest()
    approval = (revision, tuple(result["suggested_additions"]))
    if expected is not None and expected != approval:
        raise ValueError("Configuration or available commands changed; review again")
    if review:
        result["review_token"] = approval
    if not apply or not result["suggested_additions"]:
        return result
    config["allowedCommands"] = result["merged_allowed_commands"]
    encoded = (json.dumps(config, ensure_ascii=False, indent=2, allow_nan=False) + "\n").encode("utf-8")
    if len(encoded) > CONFIG_LIMIT:
        raise ValueError("Merged configuration exceeds size limit")
    backup = path.with_name(path.name + ".pre-development-tools.bak")
    if backup.exists() or backup.is_symlink():
        # Keep the first historical original and each later revision. Never
        # overwrite the prior backup (including a symlink at its location).
        backup = path.with_name(path.name + ".pre-development-tools." + uuid.uuid4().hex + ".bak")
        if backup.exists() or backup.is_symlink():
            raise ValueError("Backup destination already exists; review again")
    fd, temp_name = tempfile.mkstemp(prefix=".development-tools-", suffix=".tmp", dir=path.parent)
    temp = Path(temp_name)
    replacing = False
    try:
        with os.fdopen(fd, "wb") as stream:
            if os.name != "nt":
                os.fchmod(stream.fileno(), stat.S_IMODE(info.st_mode))
            stream.write(encoded)
            stream.flush()
            os.fsync(stream.fileno())
        current, current_info = config_read(path)
        if current != raw or (current_info.st_dev, current_info.st_ino) != (info.st_dev, info.st_ino):
            raise ValueError("Configuration changed during the merge")
        replacing = True
        if os.name == "nt":
            replace_windows(path, temp, backup)
        else:
            # A hard link is an exclusive, exact backup of the old file.
            os.link(path, backup)
            os.replace(temp, path)
        result["policy_changed"] = True
        result["backup_created"] = True
        result["backup_name"] = backup.name
        result["restart_required"] = True
        return result
    finally:
        # On a Windows replacement error, retain possible recovery artifacts.
        if not (os.name == "nt" and replacing and not result["policy_changed"]):
            temp.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--allowed-stdin", action="store_true",
                        help="Read an existing allowedCommands array from stdin")
    source.add_argument("--config", help="Explicit existing configuration path")
    parser.add_argument("--apply", action="store_true", help="Apply installed command additions to --config as the local operator")
    parser.add_argument("--summary", action="store_true", help="Print the human-readable readiness inventory (read-only)")
    parser.add_argument("--inventory", action="store_true", help="Print catalog-only GUI rows (read-only, requires --config)")
    parser.add_argument("--mcp-inventory", action="store_true", help="Print explicit MCP settings metadata (read-only, requires --config)")
    parser.add_argument("--review-profile", choices=PROFILES, help="Review inventory and install plan together (read-only, requires --config)")
    parser.add_argument("--provision", choices=PROFILES, help="Preview missing packages for an optional development profile")
    parser.add_argument("--tool", action="append", help="Limit provisioning to a mapped command; repeat for multiple tools")
    parser.add_argument("--install", action="store_true", help="Install the reviewed provisioning plan from a local interactive terminal")
    args = parser.parse_args()
    if args.mcp_inventory:
        if not args.config or any((args.apply, args.summary, args.inventory, args.review_profile,
                                   args.provision, args.tool, args.install)):
            parser.error("--mcp-inventory requires --config and is read-only")
        print(json.dumps(mcp_inventory(args.config), separators=(",", ":")))
        return
    if args.review_profile and (not args.config or args.inventory or args.apply or args.summary or args.provision or args.install):
        parser.error("--review-profile requires --config and is read-only")
    if args.inventory and (not args.config or args.apply or args.summary or args.provision or args.install):
        parser.error("--inventory requires --config and is read-only")
    if args.apply and not args.config:
        parser.error("--apply requires --config")
    if args.apply and args.summary:
        parser.error("--summary is read-only")
    if args.install and not args.provision:
        parser.error("--install requires --provision")
    if args.tool and not (args.provision or args.review_profile):
        parser.error("--tool requires --provision or --review-profile")
    if args.provision and (args.apply or args.allowed_stdin or (args.config and not args.install)):
        parser.error("Provisioning is separate from --apply/--allowed-stdin; --config requires --install")
    if args.install and args.summary:
        parser.error("--summary is read-only")
    try:
        if args.review_profile:
            print(json.dumps(command_review(args.config, platform.system(), args.review_profile,
                                            selected=args.tool), separators=(",", ":")))
            return
        if args.provision:
            system = platform.system()
            elevated = hasattr(os, "geteuid") and os.geteuid() == 0
            plan = provision_plan(system, args.provision, elevated=elevated, selected=args.tool)
            if not args.install:
                print(provision_summary(plan) if args.summary else json.dumps(plan, indent=2))
                return
            if not sys.stdin.isatty() or not sys.stdout.isatty():
                raise ValueError("Installation requires a local interactive terminal")
            print(provision_summary(plan), flush=True)
            if plan["blocked"]:
                raise ValueError(plan["blocked"])
            if plan["steps"] and input("Type INSTALL to approve the displayed package list: ") != "INSTALL":
                print("Installation canceled; no changes made.")
                return
            missing = install_reviewed(plan, elevated=elevated)
            if missing:
                print("Still not found on this PATH: " + ", ".join(missing))
                print("Open a fresh terminal, review PATH and package-manager output, then retry the review. No permissions changed.")
                return 1
            print("Selected catalog commands found on PATH. This is not a version or execution test.")
            if args.config:
                result = merge_config(args.config, system, review=True, candidates=plan["requested_commands"])
                print(review_summary(result), flush=True)
                if result["suggested_additions"] and input("Type ALLOW to add these command names to the selected configuration: ") == "ALLOW":
                    applied = merge_config(args.config, system, apply=True, expected=result["review_token"],
                                           candidates=plan["requested_commands"])
                    print(review_summary(applied))
                else:
                    print("Configuration unchanged.")
            return
        if args.config:
            result = merge_config(args.config, platform.system(), args.apply)
            print(json.dumps(inventory_rows(result), separators=(",", ":")) if args.inventory else
                  review_summary(result) if args.summary else json.dumps(result, indent=2))
            return
        if args.allowed_stdin:
            raw = sys.stdin.buffer.read(128 * 1024 + 1)
            if len(raw) > 128 * 1024:
                raise ValueError("Allowed command list too large")
            allowed = json.loads(raw)
        else:
            allowed = []
        result = report(platform.system(), allowed)
        print(review_summary(result) if args.summary else json.dumps(result, indent=2))
    except (ValueError, UnicodeError, OSError, RecursionError, subprocess.CalledProcessError, EOFError) as exc:
        parser.exit(2, f"Command readiness check failed: {exc}\n")


if __name__ == "__main__":
    sys.exit(main())
