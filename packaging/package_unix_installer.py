"""Native DMG and Debian package, without installing or granting permissions.

Run on the matching native build host after package_release.py. Linux
packages are for compatible Debian/Ubuntu distributions; portable tar
archives remain the fallback on other distributions and minimal WSL.
"""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import tarfile
import tempfile

from package_release import ROOT, portable_payload, verify_macos_bundle

MAX_PAYLOAD = 1024 * 1024 * 1024
PACKAGE = "codex-free-plus"
INSTALL_PATH = Path("opt") / PACKAGE


def architecture():
    return {"amd64": "x86_64", "aarch64": "arm64"}.get(
        platform.machine().lower(), platform.machine().lower())


def desktop_version():
    value = plistlib.loads((ROOT / "macos-app/Info.plist").read_bytes())["CFBundleShortVersionString"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", value):
        raise ValueError("Invalid desktop version")
    return value


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def publish(staged, out):
    value = digest(staged)
    receipt = staged.with_name(staged.name + ".sha256")
    receipt.write_text(f"{value}  {staged.name}\n", encoding="ascii", newline="\n")
    os.replace(staged, out / staged.name)
    os.replace(receipt, out / receipt.name)
    print(f"{staged.name}: SHA-256 {value}")


def stage_linux(archive, destination, arch):
    expected = {name for _, name in portable_payload(ROOT, "linux")}
    # Use the same open file for hashing and extraction. No archive member
    # determines a path outside the exact, compile-time inventory.
    with archive.open("rb") as stream:
        checksum = hashlib.file_digest(stream, "sha256").hexdigest()
        receipt = archive.with_name(archive.name + ".sha256")
        if receipt.read_text(encoding="ascii").strip() != f"{checksum}  {archive.name}":
            raise ValueError("Linux release archive checksum mismatch")
        stream.seek(0)
        # Stage each validated entry while the gzip reader moves forward. Keep
        # the result private until the entire inventory has been checked.
        with tempfile.TemporaryDirectory(prefix=".linux-payload-", dir=destination.parent) as folder:
            staged = Path(folder)
            seen = set()
            total = 0
            with tarfile.open(fileobj=stream, mode="r:gz") as bundle:
                for member in bundle:
                    name = member.name
                    if (name not in expected or name in seen or not member.isfile()
                            or member.size < 0 or (total := total + member.size) > MAX_PAYLOAD):
                        raise ValueError("Unexpected Linux release archive inventory")
                    seen.add(name)
                    path = staged / INSTALL_PATH / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with bundle.extractfile(member) as source, path.open("xb") as target:
                        shutil.copyfileobj(source, target, length=128 * 1024)
                    path.chmod(0o755 if name in {"codex-free", "launch_control_panel.sh"} else 0o644)
            if seen != expected:
                raise ValueError("Incomplete Linux release archive inventory")
            destination.mkdir(exist_ok=False)
            payload = INSTALL_PATH.parent
            try:
                (staged / payload).rename(destination / payload)
            except OSError:
                destination.rmdir()
                raise
    control = destination / "DEBIAN"
    control.mkdir()
    (control / "control").write_text(
        f"Package: {PACKAGE}\nVersion: {desktop_version()}\n"
        f"Architecture: {arch}\nMaintainer: Codex Free Plus contributors\n"
        "Section: devel\nPriority: optional\n"
        "Depends: python3 (>= 3.11), python3-tk\n"
        "Description: Local Codex Free Plus development bridge and settings manager\n"
        " Explicit configuration and authentication are required before serving.\n",
        encoding="utf-8", newline="\n")
    bin_dir = destination / "usr/bin"
    bin_dir.mkdir(parents=True)
    launcher = bin_dir / PACKAGE
    launcher.write_text("#!/bin/sh\nexec /opt/codex-free-plus/launch_control_panel.sh \"$@\"\n",
                        encoding="utf-8", newline="\n")
    launcher.chmod(0o755)
    # Provide the CLI independently of the settings manager.
    cli = bin_dir / "codex-free"
    cli.write_text("#!/bin/sh\nexec /opt/codex-free-plus/codex-free \"$@\"\n",
                   encoding="utf-8", newline="\n")
    cli.chmod(0o755)
    apps = destination / "usr/share/applications"
    apps.mkdir(parents=True)
    (apps / "codex-free-plus.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Codex Free Plus\n"
        "Comment=Local development bridge manager\nExec=/usr/bin/codex-free-plus\n"
        "Terminal=false\nCategories=Development;\nIcon=utilities-terminal\n",
        encoding="utf-8", newline="\n")
    return expected


def build_linux(out, arch):
    deb_arch = {"x86_64": "amd64", "arm64": "arm64"}[arch]
    base = f"{PACKAGE}-linux-{arch}"
    with tempfile.TemporaryDirectory(prefix=".linux-installer-", dir=out) as folder:
        work = Path(folder)
        stage = work / "package"
        expected = stage_linux(out / (base + ".tar.gz"), stage, deb_arch)
        result = work / (base + ".deb")
        subprocess.run(["dpkg-deb", "--root-owner-group", "--build", str(stage), str(result)], check=True)
        # Extract into private scratch and compare every application payload
        # byte. No package installation or maintainer script runs here.
        unpack = work / "unpacked"
        subprocess.run(["dpkg-deb", "--extract", str(result), str(unpack)], check=True)
        for name in expected:
            if digest(stage / INSTALL_PATH / name) != digest(unpack / INSTALL_PATH / name):
                raise ValueError(f"Debian payload mismatch: {name}")
        subprocess.run([str(unpack / INSTALL_PATH / "codex-free"), "--version"], check=True)
        publish(result, out)


def build_mac(out, arch):
    # Bundle was freshly built and verified before portable packaging.
    app = ROOT / "target/plus-dist/Codex Free Plus.app"
    verify_macos_bundle(app)
    with tempfile.TemporaryDirectory(prefix=".mac-installer-", dir=out) as folder:
        work = Path(folder)
        stage = work / "volume"
        stage.mkdir()
        copied = stage / app.name
        subprocess.run(["ditto", str(app), str(copied)], check=True)
        verify_macos_bundle(copied)
        (stage / "Applications").symlink_to("/Applications", target_is_directory=True)
        result = work / f"{PACKAGE}-darwin-{arch}.dmg"
        subprocess.run(["hdiutil", "create", "-srcfolder", str(stage), "-volname",
                        "Codex Free Plus", "-format", "UDZO", str(result)], check=True)
        subprocess.run(["hdiutil", "verify", str(result)], check=True)
        publish(result, out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "target/plus-dist")
    args = parser.parse_args()
    arch = architecture()
    if arch not in {"x86_64", "arm64"}:
        parser.error("Unsupported architecture")
    out = args.out.resolve()
    if platform.system() == "Linux":
        build_linux(out, arch)
    elif platform.system() == "Darwin":
        build_mac(out, arch)
    else:
        parser.error("Use package_windows_installer.py on Windows")


if __name__ == "__main__":
    main()
