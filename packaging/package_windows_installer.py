"""Build a per-user Windows setup EXE from the verified native ZIP.

No compiler download, package installation or host configuration changes.
The release CI runner provides Inno Setup; portable ZIP remains available.
"""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import stat
import subprocess
import tempfile
import zipfile

from package_release import ROOT, portable_payload

ARCHIVE = "codex-free-plus-windows-x86_64.zip"
SETUP = "codex-free-plus-windows-x86_64-setup.exe"
MAX_PAYLOAD = 1024 * 1024 * 1024


def stage_payload(archive, destination):
    expected = {name for _, name in portable_payload(ROOT, "windows")}
    receipt = archive.with_name(archive.name + ".sha256")
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if receipt.read_text(encoding="ascii").strip() != f"{digest}  {ARCHIVE}":
            raise ValueError("Windows release ZIP checksum mismatch")
        stream.seek(0)
        with zipfile.ZipFile(stream) as bundle:
            entries = bundle.infolist()
            if (len(entries) != len(expected) or {item.filename for item in entries} != expected
                    or any(item.is_dir() or stat.S_ISLNK(item.external_attr >> 16) for item in entries)
                    or sum(item.file_size for item in entries) > MAX_PAYLOAD):
                raise ValueError("Unexpected Windows release ZIP inventory")
            destination.mkdir(exist_ok=False)
            for item in entries:
                path = destination / item.filename
                path.parent.mkdir(parents=True, exist_ok=True)
                with bundle.open(item) as source, path.open("xb") as target:
                    shutil.copyfileobj(source, target, length=128 * 1024)
    return expected


def compiler_path():
    # Prefer the standard trusted installation rather than a checkout PATH entry.
    base = os.environ.get("ProgramFiles(x86)")
    return Path(base) / "Inno Setup 6" / "ISCC.exe" if base else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "target/plus-dist")
    parser.add_argument("--compiler", type=Path)
    args = parser.parse_args()
    if platform.system() != "Windows":
        parser.error("Build the setup EXE on Windows")
    compiler = args.compiler or compiler_path()
    if compiler is None or not compiler.is_absolute() or not compiler.is_file():
        parser.error("Inno Setup 6 compiler is required; use --compiler with its absolute path")
    out = args.out.resolve()
    version = plistlib.loads((ROOT / "macos-app/Info.plist").read_bytes())["CFBundleShortVersionString"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        parser.error("Unexpected desktop version")
    with tempfile.TemporaryDirectory(prefix="cfp-setup-") as directory:
        work = Path(directory)
        payload = work / "payload"
        stage_payload(out / ARCHIVE, payload)
        # Compile into scratch first; never replace a valid existing setup on failure.
        subprocess.run([str(compiler), f"/DPayloadDir={payload}", f"/DAppRelease={version}",
                        f"/O{work}", str(ROOT / "packaging/windows_installer.iss")],
                       check=True)
        setup = work / SETUP
        if not setup.is_file():
            raise ValueError("Compiler did not produce the expected setup EXE")
        with setup.open("rb") as stream:
            if stream.read(2) != b"MZ":
                raise ValueError("Setup is not a Windows executable")
            stream.seek(0)
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        # Same-volume scratch for final replacement, including custom output drives.
        with tempfile.TemporaryDirectory(prefix=".cfp-setup-", dir=out) as staging:
            staged = Path(staging) / SETUP
            shutil.copyfile(setup, staged)
            receipt = staged.with_name(SETUP + ".sha256")
            receipt.write_text(f"{digest}  {SETUP}\n", encoding="ascii", newline="\n")
            os.replace(staged, out / SETUP)
            os.replace(receipt, out / receipt.name)
    print(f"{SETUP}: SHA-256 {digest}")


if __name__ == "__main__":
    main()
