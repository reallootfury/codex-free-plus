#!/usr/bin/env python3
"""Register one unpacked browser extension for the current user's local bridge."""

import argparse
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import stat
import sys
import tempfile

from native_host import CaptureError, EXTENSION_ID, HOST_NAME, local_paths


BROWSER_DIRS = {
    "Darwin": {
        "chrome": "Library/Application Support/Google/Chrome",
        "chromium": "Library/Application Support/Chromium",
        "edge": "Library/Application Support/Microsoft Edge",
    },
    "Linux": {
        "chrome": ".config/google-chrome",
        "chromium": ".config/chromium",
        "edge": ".config/microsoft-edge",
    },
}

WINDOWS_KEYS = {
    "chrome": r"Software\Google\Chrome\NativeMessagingHosts",
    "chromium": r"Software\Chromium\NativeMessagingHosts",
    "edge": r"Software\Microsoft\Edge\NativeMessagingHosts",
}


def windows_launch_config(executable, project, config, extension_id):
    fields = [str(Path(sys.executable).resolve()), str(executable), str(project),
              str(config), extension_id]
    data = "\0".join(fields).encode("utf-8")
    if len(data) > 65536 or any("\0" in field for field in fields):
        raise CaptureError("The Windows capture launcher configuration is too large or invalid.")
    return data


def install_windows(args, home):
    import winreg

    if args.refresh_helper or args.repoint_from is not None:
        raise CaptureError("Windows refresh/repoint is not yet supported; use a new registration after removing the old one.")
    launcher_source = getattr(args, "windows_launcher", None)
    if not launcher_source:
        raise CaptureError("Provide --windows-launcher with the built native capture launcher executable.")
    source = Path(launcher_source)
    if not source.is_absolute() or source.suffix.lower() != ".exe" or not source.is_file():
        raise CaptureError("Choose the absolute path to the built Windows capture launcher.")
    executable, project, config = local_paths(args.executable, args.project, args.config)
    data = windows_launch_config(executable, project, config, args.extension_id)
    install_dir = home / "AppData/Local/Codex Free Plus/chatgpt-capture" / args.browser
    launcher = install_dir / "capture-launcher.exe"
    manifest = install_dir / (HOST_NAME + ".json")
    key = WINDOWS_KEYS[args.browser] + "\\" + HOST_NAME
    for view in (winreg.KEY_WOW64_32KEY, winreg.KEY_WOW64_64KEY):
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key, 0, winreg.KEY_READ | view):
                raise CaptureError("A Windows capture registration already exists.")
        except FileNotFoundError:
            pass
    if install_dir.exists() or install_dir.is_symlink():
        raise CaptureError("A Windows capture installation already exists.")
    definition = {
        "name": HOST_NAME,
        "description": "Archive explicitly selected visible ChatGPT text to a local project",
        "path": str(launcher),
        "type": "stdio",
        "allowed_origins": [f"chrome-extension://{args.extension_id}/"],
    }
    install_dir.parent.mkdir(parents=True, exist_ok=True)
    install_dir.mkdir()  # exclusive: concurrent installers cannot overwrite it
    try:
        shutil.copyfile(source, launcher)
        shutil.copyfile(Path(__file__).with_name("native_host.py"), install_dir / "native_host.py")
        (install_dir / "launch.args").write_bytes(data)
        manifest.write_text(json.dumps(definition), encoding="utf-8")
        # Chrome and Edge consult the current-user 32-bit registry view first.
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, key, 0,
                                winreg.KEY_SET_VALUE | winreg.KEY_WOW64_32KEY) as registration:
            winreg.SetValueEx(registration, "", 0, winreg.REG_SZ, str(manifest))
    except OSError:
        shutil.rmtree(install_dir, ignore_errors=True)
        raise
    return manifest


def verify_registration(manifest, install_dir, launcher, host, definition, expected_launch):
    for path, kind, mode in [(manifest, stat.S_ISREG, 0o600), (install_dir, stat.S_ISDIR, 0o700),
                             (launcher, stat.S_ISREG, 0o700), (host, stat.S_ISREG, 0o600)]:
        try:
            info = path.lstat()
        except FileNotFoundError:
            raise CaptureError("Install the capture helper before updating it.") from None
        if not kind(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != mode:
            raise CaptureError("Existing capture registration must use private, user-owned files.")
    try:
        registered = json.loads(manifest.read_text(encoding="utf-8"))
    except ValueError:
        raise CaptureError("Existing capture manifest is invalid.") from None
    if (not isinstance(registered, dict)
            or any(registered.get(key) != definition[key] for key in ("name", "path", "type", "allowed_origins"))
            or launcher.read_text(encoding="utf-8") != expected_launch):
        raise CaptureError("Existing capture registration does not match these settings and Python interpreter.")

def replace_private_file(path, data, mode):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stream:
        staged = Path(stream.name)
    try:
        staged.write_bytes(data)
        staged.chmod(mode)
        staged.replace(path)
    finally:
        staged.unlink(missing_ok=True)


def install(args, home, system):
    if not EXTENSION_ID.fullmatch(args.extension_id):
        raise CaptureError("Expected the 32-character extension ID shown by the browser.")
    if system == "Windows":
        return install_windows(args, home)
    if system not in BROWSER_DIRS:
        raise CaptureError("Registration supports Chrome, Chromium, and Edge on macOS, Linux, and Windows.")
    executable, project, config = local_paths(args.executable, args.project, args.config)
    manifest_dir = home / BROWSER_DIRS[system][args.browser] / "NativeMessagingHosts"
    manifest = manifest_dir / (HOST_NAME + ".json")
    install_dir = home / ".local/share/codex-free-plus/chatgpt-capture" / args.browser
    launcher = install_dir / "launch"
    host = install_dir / "native_host.py"
    def launch_text(path):
        fixed = [sys.executable, "-I", str(host), "--executable", str(path),
                 "--project", str(project), "--config", str(config),
                 "--extension-id", args.extension_id, "--"]
        return '#!/bin/sh\nexec ' + shlex.join(fixed) + ' "$@"\n'

    new_launch = launch_text(executable)
    definition = {
        "name": HOST_NAME,
        "description": "Archive explicitly selected visible ChatGPT text to a local project",
        "path": str(launcher),
        "type": "stdio",
        "allowed_origins": [f"chrome-extension://{args.extension_id}/"],
    }
    if args.refresh_helper or args.repoint_from is not None:
        import fcntl

        old_executable = executable
        if args.repoint_from is not None:
            old_executable = Path(args.repoint_from)
            if not old_executable.is_absolute():
                raise CaptureError("Use the absolute executable path in the existing registration.")
        try:
            directory = os.open(install_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        except FileNotFoundError:
            raise CaptureError("Install the capture helper before updating it.") from None
        try:
            # Serialize updates to the existing registration, without creating
            # a lock file or locking the browser out of its current launcher.
            fcntl.flock(directory, fcntl.LOCK_EX)
            verify_registration(manifest, install_dir, launcher, host, definition, launch_text(old_executable))
            if args.refresh_helper:
                source = Path(__file__).with_name("native_host.py")
                replace_private_file(host, source.read_bytes(), 0o600)
            else:
                replace_private_file(launcher, new_launch.encode("utf-8"), 0o700)
        finally:
            os.close(directory)
        return manifest
    if manifest.exists() or manifest.is_symlink() or install_dir.exists() or install_dir.is_symlink():
        raise CaptureError("A registration already exists. Use --refresh-helper or --repoint-from to update it.")

    install_dir.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    install_dir.mkdir(mode=0o700)
    temp_manifest = None
    try:
        shutil.copyfile(Path(__file__).with_name("native_host.py"), host)
        host.chmod(0o600)
        launcher.write_text(new_launch, encoding="utf-8")
        launcher.chmod(0o700)
        manifest_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=manifest_dir, delete=False) as stream:
            temp_manifest = Path(stream.name)
            json.dump(definition, stream)
        # Make the full manifest visible without replacing a concurrent registration.
        os.link(temp_manifest, manifest)
    except OSError:
        shutil.rmtree(install_dir, ignore_errors=True)
        raise
    finally:
        if temp_manifest is not None:
            temp_manifest.unlink(missing_ok=True)
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, choices=("chrome", "chromium", "edge"))
    parser.add_argument("--extension-id", required=True)
    parser.add_argument("--executable", required=True)
    parser.add_argument("--project", required=True)
    parser.add_argument("--config", required=True)
    parser.add_argument("--windows-launcher", help="Absolute path to the built native Windows capture launcher")
    action_group = parser.add_mutually_exclusive_group()
    action_group.add_argument("--refresh-helper", action="store_true",
                              help="Replace only the helper script of a matching existing registration")
    action_group.add_argument("--repoint-from", metavar="PREVIOUS_EXECUTABLE",
                              help="Update a matching registration to launch the new --executable")
    parser.add_argument("--confirm", required=True, action="store_true")
    args = parser.parse_args()
    try:
        manifest = install(args, Path.home(), platform.system())
    except CaptureError as error:
        parser.error(str(error))
    except OSError:
        parser.error("Could not write a user-level Native Messaging registration.")
    action = "Refreshed" if args.refresh_helper else "Updated" if args.repoint_from else "Registered"
    print(f"{action} {HOST_NAME}. Manifest located at {manifest}")


if __name__ == "__main__":
    main()
