"""Review and optionally provision a conservative set of development tools.

The default is read-only. Installation requires an explicit local terminal
confirmation of the fixed package-manager plan. Configuration permission
changes require a separate review and retain an original-file backup.
"""
import argparse
import codecs
from copy import deepcopy
from functools import lru_cache
import hashlib
from itertools import islice
import json
import os
from pathlib import Path, PureWindowsPath
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import uuid
from urllib.parse import urlsplit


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
PROFILES = ("essential", "build", "performance", "roblox", "web", "all")
ROBLOX_COMMANDS = ("git", "python3", "node", "npm", "rg", "rojo", "wally", "lune",
                   "selene", "stylua", "luau", "luau-analyze", "darklua", "blender",
                   "rokit", "luau-lsp", "ffmpeg", "ffprobe", "magick", "git-lfs",
                   "assimp", "gltf-transform", "basisu", "sox", "soxi", "opusenc",
                   "opusdec", "fonttools", "pyftsubset", "optipng", "jpegoptim",
                   "gifsicle", "potrace", "resvg", "fswatch", "watchexec",
                   "pngquant", "oxipng", "vips", "cwebp", "dwebp")
WEB_COMMANDS = ("git", "python3", "node", "npm", "npx", "bun", "rg", "jq", "uv",
                "ruff", "pytest", "typescript-language-server", "pyright-langserver")
SPECIALIZED = {"roblox": ROBLOX_COMMANDS, "web": WEB_COMMANDS}


def command_catalog(system):
    return tuple(dict.fromkeys(COMMON + NATIVE[system] + ROBLOX_COMMANDS + WEB_COMMANDS))


def profile_candidates(system, profile):
    if profile == "all":
        return command_catalog(system)
    return SPECIALIZED.get(profile, COMMON + NATIVE[system])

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
        (3, ("rojo",), "rojo"), (3, ("wally",), "wally"),
        (3, ("lune",), "lune"), (3, ("selene",), "selene"),
        (3, ("stylua",), "stylua"), (3, ("luau", "luau-analyze"), "luau"),
        (3, ("darklua",), "darklua"),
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
    catalog = set(profile_candidates(system, profile))
    level_limit = 3 if profile in ("roblox", "all") else 2 if profile == "web" else PROFILES.index(profile)
    requested = [(tuple(name for name in commands if name in catalog), package)
                 for level, commands, package in groups
                 if level <= level_limit and catalog.intersection(commands)]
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
    inventory = report(system, [], which, candidates=selection if selection is not None else profile_candidates(system, profile))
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
    catalog = command_catalog(system)
    if candidates is None:
        candidates = COMMON + NATIVE[system]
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


def command_review(path, system, profile, which=None, *, selected=None, copy_from=None):
    # One short-lived snapshot. Never reuse discovery across installs or
    # approval boundaries; no credentials or configuration hashes returned.
    lookup = lru_cache(maxsize=128)(which if which is not None else local_lookup())
    candidates = profile_candidates(system, profile)
    if copy_from is not None:
        candidates = tuple(dict.fromkeys((*candidates, *copied_command_candidates(copy_from, system))))
    result = merge_config(path, system, which=lookup, candidates=candidates)
    full = provision_plan(system, profile, lookup)
    plan = full if selected is None else provision_plan(system, profile, lookup, selected=selected)
    return {"rows": reviewed_inventory_rows(result, full), "plan": plan}


def copied_command_candidates(path, system):
    """Only known command names, never credentials or other profile settings."""
    path = Path(os.path.abspath(path))
    if path.resolve(strict=True) != path:
        raise ValueError("Configuration path must not traverse links")
    raw, info = config_read(path)
    if os.name != "nt" and info.st_uid != os.getuid():
        raise ValueError("Configuration must belong to the local operator")
    config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant)
    if not isinstance(config, dict):
        raise ValueError("Expected a configuration object")
    allowed = config.get("allowedCommands", list(DEFAULT_ALLOWED))
    # Reuse the bounded allowlist validation without probing PATH.
    report(system, allowed, which=lambda _: None, candidates=())
    return tuple(name for name in command_catalog(system) if name in set(allowed))


def permission_editor(path, system, request, which=None):
    """Local manager's two-stage, selection-bound permission review.

    The manager must obtain a local operator confirmation before apply.
    This is not a bridge tool, and does not start or stop any process.
    """
    if not isinstance(request, dict):
        raise ValueError("Expected a permission review object")
    action = request.get("action")
    keys = {"action", "commands"} | ({"revision"} if action == "apply" else set())
    if action not in ("review", "apply") or set(request) != keys:
        raise ValueError("Invalid permission review request")
    commands = request.get("commands")
    if (not isinstance(commands, list) or not 1 <= len(commands) <= 64
            or any(not isinstance(name, str) for name in commands)
            or len(set(commands)) != len(commands)
            or not set(commands).issubset(command_catalog(system))):
        raise ValueError("Select recognized command names")
    candidates = tuple(name for name in command_catalog(system) if name in commands)
    if action == "review":
        result = merge_config(path, system, which=which, review=True, candidates=candidates)
        if set(result["suggested_additions"]) != set(candidates):
            raise ValueError("Command availability or access changed; review again")
        return {"revision": result["review_token"][0], "commands": list(candidates)}
    revision = request.get("revision")
    if not isinstance(revision, str) or not re.fullmatch(r"[0-9a-f]{64}", revision):
        raise ValueError("Invalid review revision")
    result = merge_config(path, system, apply=True, which=which, candidates=candidates,
                          expected=(revision, candidates))
    return {"saved": result["policy_changed"], "commands": result["suggested_additions"]}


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


def mcp_inventory(path, *, local_names=False):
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
    return mcp_inventory_from_config(config, local_names=local_names)


def mcp_inventory_from_config(config, *, local_names=False):
    result = {"rows": [], "total": 0, "truncated": False, "issue": None}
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
    if local_names:
        # Names are private local UI data, not ordinary diagnostic output.
        # Preserve row alignment even for malformed or oversized names.
        result["names"] = [name if len(name.encode("utf-8", errors="replace")) <= 128
                           and name and not any(ord(c) < 32 or 0xD800 <= ord(c) <= 0xDFFF for c in name)
                           else None for name in islice(servers, MCP_INVENTORY_LIMIT)]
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


MCP_EDITOR_FIELDS = ("transport", "command", "args", "cwd", "url", "bearerTokenEnvVar",
                     "mode", "disabled", "tools", "startupTimeoutSec", "toolTimeoutSec")


def mcp_editor_fields(spec, exists):
    fields = {key: "" for key in MCP_EDITOR_FIELDS}
    fields.update(transport=mcp_transport(spec)[0] if exists else "stdio",
                  mode=spec.get("mode") or "direct",
                  disabled="true" if spec.get("disabled") else "false")
    for key in ("command", "cwd", "url", "bearerTokenEnvVar"):
        if isinstance(spec.get(key), str):
            fields[key] = spec[key]
    for key in ("args", "tools", "startupTimeoutSec", "toolTimeoutSec"):
        if key in spec and spec[key] is not None:
            fields[key] = json.dumps(spec[key], ensure_ascii=False, separators=(",", ":"))
    return fields


def mcp_editor(path, request):
    """Local GUI-only editor. Never launch commands or contact endpoints.

    The ordinary inventory remains redacted. Details returned here belong
    only in local form controls, never logs, diagnostics or shared memory.
    Unedited fields (including existing secrets) are preserved.
    """
    if request.get("action") in ("tunnel-load", "tunnel-save"):
        return tunnel_editor(path, request)
    path = Path(os.path.abspath(path))
    if path.resolve(strict=True) != path:
        raise ValueError("Select a regular configuration file, not a link")
    raw, info = config_read(path)
    if os.name != "nt" and info.st_uid != os.getuid():
        raise ValueError("Configuration must belong to the local operator")
    config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant)
    if not isinstance(config, dict):
        raise ValueError("Expected a configuration object")
    servers = config.get("mcpServers", {})
    if not isinstance(servers, dict):
        raise ValueError("Invalid MCP configuration map")
    action = request.get("action")
    if action == "inspect":
        return mcp_inventory_from_config(config, local_names=True)
    if action == "list":
        report = mcp_inventory_from_config(config, local_names=True)
        return {"names": [name for name in report.get("names", []) if name is not None], "total": len(servers)}
    revision = hashlib.sha256(raw).hexdigest()
    name = request.get("name", "")
    if not isinstance(name, str) or not name or len(name) > 128 or any(ord(c) < 32 for c in name):
        raise ValueError("Enter a valid integration name")
    exists = name in servers
    if not exists and not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", name):
        raise ValueError("Use letters, digits, underscores or hyphens for new names")
    old = servers.get(name, {})
    if not isinstance(old, dict):
        raise ValueError("Existing entry needs manual repair")
    if action == "load":
        fields = mcp_editor_fields(old, exists)
        if not exists and request.get("preset") == "http":
            fields["transport"] = "http"
        if not exists and request.get("preset") == "github":
            fields.update(transport="http", url="https://api.githubcopilot.com/mcp/readonly",
                          bearerTokenEnvVar="GITHUB_PERSONAL_ACCESS_TOKEN", mode="catalog", disabled="true")
        if not exists and request.get("preset") == "playwright":
            arguments = ["@playwright/mcp@latest", "--isolated"]
            if platform.system() == "Windows":
                fields.update(command="cmd.exe", args=json.dumps(["/c", "npx", *arguments]))
            else:
                fields.update(command="npx", args=json.dumps(arguments))
            fields.update(mode="catalog", disabled="true")
        if not exists and name == "Roblox_Studio" and request.get("preset") is True:
            system = platform.system()
            if system == "Darwin":
                candidates = [Path("/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP"),
                              Path.home() / "Applications/RobloxStudio.app/Contents/MacOS/StudioMCP"]
                fields["command"] = next((p for p in candidates if p.is_file()), candidates[0]).as_posix()
            elif system == "Windows":
                fields["command"] = "cmd.exe"
                fields["args"] = json.dumps(["/c", r"%LOCALAPPDATA%\Roblox\mcp.bat"])
            else:
                raise ValueError("Roblox Studio preset requires a macOS or Windows host")
        return {"fields": fields, "revision": revision, "exists": exists,
                "protected": any(key in old for key in ("env", "httpHeaders", "envHttpHeaders", "disabledTools"))}
    if action not in ("save", "remove") or request.get("revision") != revision:
        raise ValueError("Configuration changed; load the entry again before saving")
    if action == "remove":
        if not exists:
            raise ValueError("Entry no longer exists")
        del servers[name]
    else:
        fields = request.get("fields")
        if not isinstance(fields, dict) or set(fields) != set(MCP_EDITOR_FIELDS) or any(not isinstance(v, str) for v in fields.values()):
            raise ValueError("Invalid editor fields")
        transport = fields["transport"]
        if transport not in ("stdio", "http") or (exists and transport != mcp_transport(old)[0]):
            raise ValueError("Use a new entry to change transport")
        if fields["mode"] not in ("direct", "gateway", "catalog") or fields["disabled"] not in ("true", "false"):
            raise ValueError("Invalid exposure or enabled setting")
        spec = dict(old)
        for key in MCP_EDITOR_FIELDS:
            spec.pop(key, None)
        spec.update(type=transport, mode=fields["mode"], disabled=fields["disabled"] == "true")
        if transport == "stdio":
            if not fields["command"].strip() or fields["url"] or fields["bearerTokenEnvVar"]:
                raise ValueError("Stdio requires a command and no HTTP fields")
            spec["command"] = fields["command"].strip()
            if fields["cwd"]:
                spec["cwd"] = fields["cwd"]
        else:
            url = urlsplit(fields["url"])
            if url.scheme not in ("https", "http") or not url.hostname or url.username or url.password or url.fragment or fields["command"] or fields["args"] or fields["cwd"]:
                raise ValueError("HTTP requires a valid endpoint and no stdio fields")
            if url.scheme == "http" and url.hostname not in ("localhost", "127.0.0.1", "::1"):
                raise ValueError("Use HTTPS for remote endpoints")
            spec["url"] = fields["url"]
            if fields["bearerTokenEnvVar"]:
                if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", fields["bearerTokenEnvVar"]):
                    raise ValueError("Enter an environment variable name, not a token")
                if any(k.lower() == "authorization" for key in ("httpHeaders", "envHttpHeaders") for k in spec.get(key, {})):
                    raise ValueError("Existing Authorization header conflicts with bearer token")
                spec["bearerTokenEnvVar"] = fields["bearerTokenEnvVar"]
        for key in ("args", "tools"):
            if fields[key]:
                value = json.loads(fields[key])
                if not string_list(value):
                    raise ValueError("Arguments and tool filters must be JSON string arrays")
                spec[key] = value
        for key in ("startupTimeoutSec", "toolTimeoutSec"):
            if fields[key]:
                value = json.loads(fields[key])
                if mcp_timeout_status(value) != "configured":
                    raise ValueError("Enter a nonnegative timeout in seconds")
                spec[key] = value
        if exists:
            # Keep absent or inferred settings absent unless the operator
            # actually changed that field. In particular, making an implicit
            # exposure mode explicit can change imported overlay behavior.
            original_fields = mcp_editor_fields(old, True)
            for field in MCP_EDITOR_FIELDS:
                if fields[field] == original_fields[field]:
                    key = "type" if field == "transport" else field
                    if key in old:
                        spec[key] = old[key]
                    else:
                        spec.pop(key, None)
        if mcp_inventory_row(1, spec)["issue"]:
            raise ValueError("Integration settings are inconsistent")
        if exists and spec == old:
            return {"saved": True, "unchanged": True, "restart_required": False,
                    "inventory": mcp_inventory_from_config(config, local_names=True)}
        if not exists and len(servers) >= MCP_INVENTORY_LIMIT:
            raise ValueError("Integration limit reached")
        servers[name] = spec
    config["mcpServers"] = servers
    inventory = mcp_inventory_from_config(config, local_names=True)
    write_local_config(path, config, raw, info, "mcp-editor")
    return {"saved": True, "restart_required": True, "inventory": inventory}


def write_local_config(path, config, raw, info, label):
    """Bounded local replacement, preserving ACLs and detecting stale edits."""
    encoded = (json.dumps(config, ensure_ascii=False, indent=2, allow_nan=False) + "\n").encode("utf-8")
    if len(encoded) > CONFIG_LIMIT:
        raise ValueError("Configuration exceeds the size limit")
    backup = path.with_name(path.name + ".pre-" + label + "." + uuid.uuid4().hex + ".bak")
    fd, temp_name = tempfile.mkstemp(prefix="." + label + "-", suffix=".tmp", dir=path.parent)
    temp = Path(temp_name)
    replacing = False
    try:
        with os.fdopen(fd, "wb") as stream:
            if os.name != "nt":
                os.fchmod(stream.fileno(), stat.S_IMODE(info.st_mode) if info else 0o600)
            stream.write(encoded)
            stream.flush()
            os.fsync(stream.fileno())
        if info is None:
            # Atomic create without replacing a file created concurrently.
            os.link(temp, path)
            return
        current, current_info = config_read(path)
        if current != raw or (current_info.st_dev, current_info.st_ino) != (info.st_dev, info.st_ino):
            raise ValueError("Configuration changed during save")
        replacing = True
        if os.name == "nt":
            replace_windows(path, temp, backup)
        else:
            os.link(path, backup)
            os.replace(temp, path)
        replacing = False
    finally:
        if not (os.name == "nt" and replacing):
            temp.unlink(missing_ok=True)


def restrict_windows_key(path):
    """Restrict an EMPTY new file before writing any secret."""
    system = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"
    options = dict(check=True, capture_output=True, timeout=15,
                   creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    result = subprocess.run([str(system / "whoami.exe"), "/user", "/fo", "csv", "/nh"], **options)
    matches = re.findall(rb"S-1-[0-9]+(?:-[0-9]+)+", result.stdout)
    if len(matches) != 1:
        raise ValueError("Could not identify the local Windows account")
    sid = matches[0].decode("ascii")
    subprocess.run([str(system / "icacls.exe"), str(path), "/inheritance:r",
                    "/grant:r", "*" + sid + ":(F)"], **options)


def create_tunnel_key(key):
    """Create a new credential, never rotate an existing profile's key."""
    if not isinstance(key, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,512}", key):
        raise ValueError("Invalid runtime key")
    directory = Path.home().resolve() / ".codex-free/openai-tunnel/credentials"
    if directory.resolve() != directory:
        raise ValueError("Credential directory must not traverse links")
    directory.mkdir(parents=True, exist_ok=True)
    if directory.resolve(strict=True) != directory:
        raise ValueError("Credential directory must not traverse links")
    if os.name != "nt" and directory.stat().st_uid != os.getuid():
        raise ValueError("Credential directory must belong to the operator")
    fd, filename = tempfile.mkstemp(prefix="gui-", suffix=".key", dir=directory)
    path = Path(filename)
    try:
        if os.name == "nt":
            os.close(fd)
            fd = None
            restrict_windows_key(path)
            fd = os.open(path, os.O_WRONLY | os.O_BINARY)
        else:
            os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as stream:
            fd = None
            stream.write(key.encode("ascii") + b"\n")
            stream.flush()
            os.fsync(stream.fileno())
        return path
    except BaseException:
        if fd is not None:
            os.close(fd)
        path.unlink(missing_ok=True)
        raise


def tunnel_editor(path, request):
    """Local form only: API key input is never returned, logged or stored in config."""
    path = Path(os.path.abspath(path))
    if path.resolve() != path:
        raise ValueError("Configuration must not traverse links")
    try:
        raw, info = config_read(path)
    except FileNotFoundError:
        raw, info = b"", None
    if info is not None and os.name != "nt" and info.st_uid != os.getuid():
        raise ValueError("Configuration must belong to the operator")
    config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant) if info else {}
    if not isinstance(config, dict):
        raise ValueError("Expected a configuration object")
    tunnel = config.get("openaiTunnel", {})
    if not isinstance(tunnel, dict):
        raise ValueError("Invalid existing tunnel settings")
    revision = hashlib.sha256(raw).hexdigest() if info else "missing"
    if request["action"] == "tunnel-load":
        identifier = tunnel.get("tunnelId", "")
        ref = tunnel.get("apiKeyRef", "env:CONTROL_PLANE_API_KEY" if identifier else "")
        return {"revision": revision, "fields": {
            "tunnelId": identifier if isinstance(identifier, str) and re.fullmatch(r"tunnel_[a-z0-9]{32}", identifier) else "",
            "apiKeyRef": ref if isinstance(ref, str) and ref.startswith(("file:", "env:")) else "",
            "legacy": "true" if config.get("apiKey") is not None else "false"}}
    if request.get("revision") != revision:
        raise ValueError("Configuration changed; reload before saving")
    identifier, ref, key = (request.get(k, "") for k in ("tunnelId", "apiKeyRef", "key"))
    if not isinstance(identifier, str) or not re.fullmatch(r"tunnel_[a-z0-9]{32}", identifier):
        raise ValueError("Invalid tunnel identifier")
    if config.get("apiKey") is not None and request.get("removeLegacy") is not True:
        raise ValueError("Legacy HTTP API key conflicts with native tunnel; explicitly approve conversion")
    if not isinstance(ref, str) or not isinstance(key, str):
        raise ValueError("Invalid credential input")
    if not key and not (re.fullmatch(r"env:[A-Za-z_][A-Za-z0-9_]*", ref) or
                        (ref.startswith("file:") and Path(ref[5:]).is_absolute())):
        raise ValueError("Enter a runtime key or a valid env:NAME / file:absolute-path reference")
    if info is None:
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.parent.resolve(strict=True) != path.parent:
            raise ValueError("Configuration directory must not traverse links")
    credential = None
    try:
        if key:
            credential = create_tunnel_key(key)
            ref = "file:" + str(credential)
        tunnel.update(tunnelId=identifier, apiKeyRef=ref)
        config["openaiTunnel"] = tunnel
        config.pop("apiKey", None)
        write_local_config(path, config, raw, info, "tunnel-setup")
    except BaseException:
        # A replacement error may be ambiguous (especially on Windows).
        # Keep a private, uniquely named credential rather than deleting a
        # key that the newly committed config might already reference.
        raise
    return {"saved": True, "restart_required": True}


def connection_inventory(paths, *, discover=True, cache=None):
    """One bounded read per local config; never return API keys or references."""
    return _connection_inspection(paths, discover=discover, cache=cache)["connections"]


def connection_inspection(paths, selected, *, discover=True, cache=None):
    """Reuse the selected configuration read for its local MCP detail report."""
    if not isinstance(selected, str) or not Path(selected).is_absolute():
        raise ValueError("Select an absolute configuration path")
    return _connection_inspection(paths, discover=discover, selected=os.path.abspath(selected), cache=cache)


def _connection_file_key(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_uid,
            getattr(info, "st_file_attributes", 0), info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _connection_inspection(paths, *, discover, selected=None, cache):
    if not isinstance(paths, (list, tuple)) or len(paths) > 18:
        raise ValueError("Too many connection paths")
    known = dict.fromkeys(os.path.abspath(p) for p in paths if isinstance(p, str) and Path(p).is_absolute())
    if selected is not None and selected not in known:
        raise ValueError("Selected path must be an explicit connection")
    inventory = None
    if selected is not None:
        inventory = {"rows": [], "total": 0, "truncated": False,
                     "issue": "The selected configuration could not be read."}
    candidates = dict.fromkeys(known)
    if discover:
        directory = Path.home().resolve() / ".codex-free"
        if directory.resolve() == directory:
            # The native macOS manager uses this standard nested configuration.
            # Do not recursively scan arbitrary settings or credential directories.
            candidates.setdefault(str(directory / "plus-local" / "mac-settings.json"), None)
            try:
                with os.scandir(directory) as entries:
                    found = sorted((e.path for e in islice(entries, 128)
                                    if e.name.lower().endswith(".json") and "config" in e.name.lower()
                                    and e.is_file(follow_symlinks=False)))[:32]
                candidates.update(dict.fromkeys(found))
            except OSError:
                pass
    rows = []
    # The desktop worker owns this cache. Retain summaries for the current
    # candidates and detailed MCP rows for at most the selected connection.
    next_cache = {}
    for filename in candidates:
        path = Path(filename)
        include_details = filename == selected
        raw = None
        row = {"path": filename, "tunnel": "", "credential": False,
               "integrations": [], "total": 0, "readable": False}
        try:
            if path.resolve(strict=True) != path:
                raise ValueError("Linked config")
            if cache is not None:
                saved = cache.get(filename)
                # Windows ctime can be creation time. Read through the same
                # checks and compare content before reusing a parsed summary.
                if os.name == "nt":
                    raw, info = config_read(path)
                    current_key = hashlib.sha256(raw).digest()
                else:
                    current_key = _connection_file_key(path.lstat()) if saved is not None else None
                if saved is not None:
                    key, summary, details = saved
                    if current_key == key and (details is not None or not include_details):
                        if filename in known or summary["tunnel"] or summary["total"]:
                            rows.append(deepcopy(summary))
                        if include_details:
                            inventory = deepcopy(details)
                        next_cache[filename] = (key, summary, details if include_details else None)
                        continue
            if raw is None:
                raw, info = config_read(path)
            if os.name != "nt" and info.st_uid != os.getuid():
                raise ValueError("Config belongs to another user")
            config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant)
            if not isinstance(config, dict):
                raise ValueError("Invalid config")
            row["readable"] = True
            if include_details:
                inventory = mcp_inventory_from_config(config, local_names=True)
            tunnel = config.get("openaiTunnel")
            if isinstance(tunnel, dict):
                identifier = tunnel.get("tunnelId")
                if isinstance(identifier, str) and re.fullmatch(r"tunnel_[a-z0-9]{32}", identifier):
                    row["tunnel"] = identifier
                    ref = tunnel.get("apiKeyRef", "env:CONTROL_PLANE_API_KEY")
                    row["credential"] = isinstance(ref, str) and ref.startswith(("file:", "env:"))
            servers = config.get("mcpServers")
            if isinstance(servers, dict):
                row["total"] = len(servers)
                row["integrations"] = [name for name in islice(servers, 8)
                                       if name.isprintable() and len(name.encode("utf-8", errors="replace")) <= 128
                                       and not any(0xD800 <= ord(c) <= 0xDFFF for c in name)]
            if cache is not None:
                key = current_key if os.name == "nt" else _connection_file_key(info)
                next_cache[filename] = (key, deepcopy(row),
                                        deepcopy(inventory) if include_details else None)
        except (OSError, ValueError, RuntimeError, TypeError, RecursionError):
            pass
        if filename in known or row["tunnel"] or row["total"]:
            rows.append(row)
    if cache is not None:
        cache.clear()
        cache.update(next_cache)
    return {"connections": rows, "inventory": inventory}


def connection_display_name(row, registered_name=None):
    if registered_name:
        return registered_name
    if row["integrations"]:
        return row["integrations"][0].replace("_", " ")
    stem = Path(row["path"]).stem
    if stem.lower() in ("codex", "codex.config", "config", "mac-settings"):
        return "Codex-Free-Plus"
    return re.sub(r"[._-]config$", "", stem, flags=re.I) or stem


def local_connection_key(path, expected_tunnel):
    """For explicit local desktop reveal only. Never call from the inventory or CLI."""
    path = Path(os.path.abspath(path))
    if path.resolve(strict=True) != path:
        raise ValueError("Linked configuration")
    raw, info = config_read(path)
    if os.name != "nt" and info.st_uid != os.getuid():
        raise ValueError("Configuration belongs to another user")
    config = json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant)
    tunnel = config.get("openaiTunnel", {})
    if not expected_tunnel or tunnel.get("tunnelId") != expected_tunnel:
        raise ValueError("Connection changed; refresh first")
    ref = tunnel.get("apiKeyRef", "env:CONTROL_PLANE_API_KEY")
    if isinstance(ref, str) and re.fullmatch(r"env:[A-Za-z_][A-Za-z0-9_]*", ref):
        key = os.environ.get(ref[4:], "")
    elif isinstance(ref, str) and ref.startswith("file:"):
        credential = Path(ref[5:])
        if not credential.is_absolute() or credential.resolve(strict=True) != credential:
            raise ValueError("Credential must be an absolute nonlinked file")
        original = credential.lstat()
        if not stat.S_ISREG(original.st_mode) or getattr(original, "st_file_attributes", 0) & 0x400:
            raise ValueError("Invalid credential file")
        flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
        with os.fdopen(os.open(credential, flags), "rb") as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > 65536 or (info.st_dev, info.st_ino) != (original.st_dev, original.st_ino):
                raise ValueError("Invalid credential file")
            if os.name != "nt" and (info.st_uid != os.getuid() or info.st_mode & 0o077):
                raise ValueError("Credential must be private")
            raw_key = stream.read(65537)
            if len(raw_key) > 65536:
                raise ValueError("Credential exceeds size limit")
            key = raw_key.decode("utf-8").strip()
    else:
        raise ValueError("Unsupported credential reference")
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,65536}", key):
        raise ValueError("Credential unavailable or invalid")
    return key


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
    parser.add_argument("--mcp-editor", action="store_true", help="Local GUI editor request on stdin (requires --config)")
    parser.add_argument("--permission-editor", action="store_true", help="Local manager's reviewed permission request on stdin (requires --config)")
    parser.add_argument("--copy-permissions-from", help="Include recognized command names from another config in a read-only profile review")
    parser.add_argument("--connection-inventory", nargs="+", help="Inspect explicitly selected and standard local connection configs")
    parser.add_argument("--inspect-selected", help="Include local MCP details for one explicit connection in the inventory")
    parser.add_argument("--review-profile", choices=PROFILES, help="Review inventory and install plan together (read-only, requires --config)")
    parser.add_argument("--provision", choices=PROFILES, help="Preview missing packages for an optional development profile")
    parser.add_argument("--tool", action="append", help="Limit provisioning to a mapped command; repeat for multiple tools")
    parser.add_argument("--install", action="store_true", help="Install the reviewed provisioning plan from a local interactive terminal")
    args = parser.parse_args()
    if args.copy_permissions_from and not args.review_profile:
        parser.error("--copy-permissions-from requires --review-profile")
    if args.permission_editor:
        if not args.config or any((args.apply, args.summary, args.inventory, args.mcp_inventory,
                args.mcp_editor, args.connection_inventory, args.inspect_selected, args.review_profile,
                args.provision, args.tool, args.install, args.copy_permissions_from)):
            parser.error("--permission-editor is a separate local manager operation")
        try:
            raw = sys.stdin.buffer.read(1025)
            if len(raw) > 1024:
                raise ValueError("Permission request too large")
            result = permission_editor(args.config, platform.system(),
                json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant))
        except (OSError, ValueError, RuntimeError, TypeError, AttributeError):
            result = {"error": "Permission review failed. Check the selected file, installed commands and configuration revision."}
        print(json.dumps(result, separators=(",", ":")))
        return
    if args.connection_inventory is not None:
        if any((args.config, args.allowed_stdin, args.apply, args.summary, args.inventory, args.mcp_inventory,
                args.mcp_editor, args.review_profile, args.provision, args.tool, args.install)):
            parser.error("--connection-inventory is a separate local read-only operation")
        if args.inspect_selected is not None:
            try:
                result = connection_inspection(args.connection_inventory, args.inspect_selected)
            except ValueError as error:
                parser.error(str(error))
            encoded = json.dumps(result, ensure_ascii=False, separators=(",", ":"))
            # The native manager retains at most 64 KiB from a helper. Keep the
            # connection overview usable and allow separate detailed inspection.
            if len(encoded.encode("utf-8")) >= 65_536:
                result["inventory"] = None
                encoded = json.dumps(result, ensure_ascii=False, separators=(",", ":"))
            print(encoded)
        else:
            print(json.dumps(connection_inventory(args.connection_inventory), ensure_ascii=False, separators=(",", ":")))
        return
    if args.inspect_selected is not None:
        parser.error("--inspect-selected requires --connection-inventory")
    if args.mcp_editor:
        if not args.config or any((args.apply, args.summary, args.inventory, args.mcp_inventory, args.review_profile, args.provision, args.tool, args.install)):
            parser.error("--mcp-editor is a separate local operation")
        try:
            raw = sys.stdin.buffer.read(1025)
            if len(raw) > 1024:
                raise ValueError("Editor request too large")
            result = mcp_editor(args.config, json.loads(raw, object_pairs_hook=unique_object, parse_constant=reject_constant))
        except (OSError, ValueError, RuntimeError, TypeError, AttributeError, subprocess.SubprocessError):
            result = {"error": "Editor operation failed. Check fields, configuration permissions or reload after an external change."}
        print(json.dumps(result, ensure_ascii=False, separators=(",", ":")))
        return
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
                                            selected=args.tool, copy_from=args.copy_permissions_from), separators=(",", ":")))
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
