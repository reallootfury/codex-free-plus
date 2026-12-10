"""Retire the known, GUI-only development bundle; never touch installed apps."""
import plistlib
from pathlib import Path
import stat
import subprocess
import sys

FILES = {"Contents/Info.plist", "Contents/MacOS/CodexFree",
         "Contents/Resources/AppIcon.icns", "Contents/_CodeSignature/CodeResources"}
DIRS = {"Contents", "Contents/MacOS", "Contents/Resources", "Contents/_CodeSignature"}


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
        print("Retired development preview:", retire(Path(__file__).resolve().parents[1]), "logical bytes")
    except (OSError, ValueError, plistlib.InvalidFileException) as exc:
        sys.exit(str(exc))
