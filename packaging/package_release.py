"""Build a portable, native-host release from explicitly selected artifacts.

No checkout, personal configuration, credentials, or compiler caches included.
Run after cargo build --release --locked (and macOS bundle build when applicable).
"""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import stat
import subprocess
import tarfile
import zipfile
from package_source import CAPTURE_REQUIRED

ROOT = Path(__file__).resolve().parents[1]

def portable_payload(root, system):
    """Exact source/destination inventory shared by archive and installer."""
    binary = root / "target" / "release" / ("codex-free.exe" if system == "windows" else "codex-free")
    portable = [
        (binary, binary.name),
        (root / "LICENSE", "LICENSE"),
        (root / "src/review_prism.LICENSE", "Prism.LICENSE"),
        (root / "packaging/INSTALL.md", "INSTALL.md"),
        *((root / "packaging" / name, name) for name in (
            "control_panel.py", "desktop_style.py", "managed_bridge.py", "development_tools.py",
            "launch_control_panel.cmd" if system == "windows" else "launch_control_panel.sh")),
        *((root / name, name) for name in sorted(CAPTURE_REQUIRED - {"LICENSE"})),
    ]
    if system == "windows":
        portable.extend((
            (root / "packaging/launch_control_panel.pyw", "launch_control_panel.pyw"),
            (root / "packaging/chatgpt_capture/windows-launcher/target/release/codex-free-capture-launcher.exe",
             "codex-free-capture-launcher.exe"),
        ))
    return portable

def check_release_inputs(root, files):
    """Fail before writing a release if a named input is not checkout-owned."""
    root = root.absolute()
    canonical = root.resolve()
    for source, name in files:
        relative = source.absolute().relative_to(root)
        cursor = root
        for part in relative.parts:
            cursor = cursor / part
            if cursor.is_symlink():
                raise ValueError(f"Refusing linked release input: {name}")
        if not source.is_file() or not source.resolve().is_relative_to(canonical):
            raise ValueError(f"Missing or nonregular release input: {name}")


def verify_macos_bundle(app):
    expected_files = {
        "Contents/Info.plist",
        "Contents/MacOS/CodexFree",
        "Contents/Resources/AppIcon.icns",
        "Contents/Resources/LICENSE",
        "Contents/Resources/codex-free",
        "Contents/Resources/codex-free-nl-embed",
        "Contents/Resources/development_tools.py",
        "Contents/_CodeSignature/CodeResources",
    }
    expected_directories = {
        "Contents",
        "Contents/MacOS",
        "Contents/Resources",
        "Contents/_CodeSignature",
    }
    if app.is_symlink() or not app.is_dir():
        raise ValueError("Run bash macos-app/build.sh --bundle-server first")
    actual_files = set()
    for path in app.rglob("*"):
        name = path.relative_to(app).as_posix()
        if path.is_symlink() or not (
            (path.is_file() and name in expected_files)
            or (path.is_dir() and name in expected_directories)
        ):
            raise ValueError(f"Unexpected macOS bundle entry: {name}")
        if path.is_file():
            actual_files.add(name)
    if actual_files != expected_files:
        raise ValueError("Incomplete macOS bundle; rebuild it with --bundle-server")
    subprocess.run(["codesign", "--verify", "--strict", str(app)], check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=ROOT / "target" / "plus-dist")
    args = parser.parse_args()
    system = platform.system().lower()
    arch = {"amd64": "x86_64", "aarch64": "arm64"}.get(platform.machine().lower(), platform.machine().lower())
    if system not in ("darwin", "linux", "windows") or arch not in ("x86_64", "arm64"):
        parser.error("Unsupported native host")
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    name = f"codex-free-plus-{system}-{arch}"
    binary = ROOT / "target" / "release" / ("codex-free.exe" if system == "windows" else "codex-free")
    if not binary.is_file():
        parser.error("Build the native release binary first")
    app = ROOT / "target" / "plus-dist" / "Codex Free Plus.app"
    common = [
        (ROOT / "LICENSE", "LICENSE"),
        (ROOT / "src" / "review_prism.LICENSE", "Prism.LICENSE"),
        (ROOT / "packaging" / "INSTALL.md", "INSTALL.md"),
    ]
    portable = portable_payload(ROOT, system)
    panel_launcher = "launch_control_panel.cmd" if system == "windows" else "launch_control_panel.sh"
    if system == "windows":
        launcher = ROOT / "packaging/chatgpt_capture/windows-launcher/target/release/codex-free-capture-launcher.exe"
        if not launcher.is_file():
            parser.error("Build the Windows capture launcher before packaging")
    try:
        check_release_inputs(ROOT, common if system == "darwin" else portable)
    except (ValueError, OSError) as exc:
        parser.error(str(exc))
    if system == "darwin":
        try:
            verify_macos_bundle(app)
        except (ValueError, subprocess.CalledProcessError) as exc:
            parser.error(str(exc))
        # ditto preserves macOS bundle executable modes and signing metadata.
        archive = out / (name + ".zip")
        if archive.exists():
            archive.unlink()
        subprocess.run(["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", str(app), str(archive)], check=True)
        with zipfile.ZipFile(archive, "a", compression=zipfile.ZIP_DEFLATED) as bundle:
            for source, dest in common:
                bundle.write(source, dest)
        with zipfile.ZipFile(archive) as bundle:
            assert bundle.testzip() is None
            assert "Codex Free Plus.app/Contents/Resources/codex-free" in bundle.namelist()
    elif system == "windows":
        archive = out / (name + ".zip")
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as bundle:
            for source, dest in portable:
                bundle.write(source, dest)
        with zipfile.ZipFile(archive) as bundle:
            assert bundle.testzip() is None
            assert set(bundle.namelist()) == {dest for _, dest in portable}
    else:
        archive = out / (name + ".tar.gz")
        with tarfile.open(archive, "w:gz", compresslevel=6) as bundle:
            for source, dest in portable:
                info = bundle.gettarinfo(str(source), arcname=dest)
                if not info.isfile():
                    raise ValueError("Refusing to package a nonregular input")
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                info.mode = 0o755 if source == binary or dest == panel_launcher else 0o644
                with source.open("rb") as stream:
                    bundle.addfile(info, stream)
        with tarfile.open(archive) as bundle:
            assert set(bundle.getnames()) == {dest for _, dest in portable}
            assert bundle.getmember(binary.name).mode & stat.S_IXUSR
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    checksum = archive.with_name(archive.name + ".sha256")
    checksum.write_text(f"{digest}  {archive.name}\n", encoding="ascii", newline="\n")
    print(f"{archive.name}: {archive.stat().st_size:,} bytes")
    print(f"SHA-256: {digest}")


if __name__ == "__main__":
    main()
