"""Select an existing install target or retire the known GUI-only preview."""
import plistlib
from pathlib import Path
import stat
import subprocess
import sys

FILES = {"Contents/Info.plist", "Contents/MacOS/CodexFree",
         "Contents/Resources/AppIcon.icns", "Contents/_CodeSignature/CodeResources"}
DIRS = {"Contents", "Contents/MacOS", "Contents/Resources", "Contents/_CodeSignature"}


def install_target(user_apps, system_apps):
    """Reuse a single recognized installation; never silently create a duplicate."""
    candidates = [Path(folder) / "Codex Free Plus.app" for folder in (user_apps, system_apps)]
    existing = [p for p in candidates if p.exists() or p.is_symlink()]
    if len(existing) > 1:
        raise ValueError("Multiple Codex Free Plus installations; keep one in Applications before updating:\n"
                         + "\n".join(map(str, existing)))
    if not existing:
        return candidates[0]
    app = existing[0]
    if app.is_symlink() or not app.is_dir():
        raise ValueError(f"Refusing linked or non-directory installation: {app}")
    info_path = app / "Contents/Info.plist"
    if (app / "Contents").is_symlink() or info_path.is_symlink() or not info_path.is_file():
        raise ValueError(f"Unrecognized bundle identity: {app}")
    with info_path.open("rb") as stream:
        info = plistlib.load(stream)
    if (info.get("CFBundleIdentifier"), info.get("CFBundleExecutable")) != ("local.codexfree.plus", "CodexFree"):
        raise ValueError(f"Unrecognized bundle identity: {app}")
    for path in (app / "Contents/MacOS", app / "Contents/Resources",
                 app / "Contents/_CodeSignature"):
        if path.is_symlink() or (path.exists() and not path.is_dir()):
            raise ValueError(f"Refusing linked or non-directory bundle component: {path}")
        if path.exists() and any(entry.is_symlink() for entry in path.rglob("*")):
            raise ValueError(f"Refusing linked bundle contents: {path}")
    return app


def manager_running():
    result = subprocess.run(["pgrep", "-x", "CodexFree"], stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, check=False)
    if result.returncode not in (0, 1):
        raise ValueError("Could not inspect running desktop managers")
    return result.returncode == 0


def retire(root, running=manager_running):
    root = Path(root).resolve()
    app = root / "target/macos-manager/Codex Free Plus.app"
    for path in (app.parent.parent, app.parent, app):
        if path.is_symlink() or (path.exists() and not path.is_dir()):
            raise ValueError("Unexpected preview directory")
    if not app.exists():
        return 0
    if app.resolve() != app:
        raise ValueError("Preview resolves outside its expected path")
    entries = {p.relative_to(app).as_posix(): p for p in app.rglob("*")}
    if set(entries) != FILES | DIRS:
        raise ValueError("Preview has unexpected contents; refusing to remove it")
    for name, path in entries.items():
        mode = path.lstat().st_mode
        if not (stat.S_ISREG(mode) if name in FILES else stat.S_ISDIR(mode)):
            raise ValueError("Preview contains nonregular entries")
    with entries["Contents/Info.plist"].open("rb") as stream:
        info = plistlib.load(stream)
    if (info.get("CFBundleIdentifier"), info.get("CFBundleExecutable")) != ("local.codexfree.plus", "CodexFree"):
        raise ValueError("Preview bundle identity is not recognized")
    if running():
        raise ValueError("Quit Codex Free Plus before retiring the preview")
    size = sum(entries[name].stat().st_size for name in FILES)
    for name in FILES:
        entries[name].unlink()
    for name in sorted(DIRS, key=lambda n: n.count("/"), reverse=True):
        entries[name].rmdir()
    app.rmdir()
    return size


if __name__ == "__main__":
    if sys.platform != "darwin":
        sys.exit("This operation is macOS-only")
    try:
        if sys.argv[1:] == ["--install-target"]:
            print(install_target(Path.home() / "Applications", Path("/Applications")))
        elif not sys.argv[1:]:
            print("Retired development preview:", retire(Path(__file__).resolve().parents[1]), "logical bytes")
        else:
            sys.exit("Usage: retire_macos_preview.py [--install-target]")
    except (OSError, ValueError, plistlib.InvalidFileException) as exc:
        sys.exit(str(exc))
