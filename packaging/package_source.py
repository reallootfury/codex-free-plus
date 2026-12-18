"""Create and verify a Windows-compatible source ZIP from the current checkout."""

import argparse
import hashlib
import os
from pathlib import Path, PurePosixPath
import re
import stat
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
ARCHIVE_ROOT = "codex-free-plus"
ARCHIVE_NAME = ARCHIVE_ROOT + "-source.zip"
CAPTURE_ROOT = ARCHIVE_ROOT + "-capture"
CAPTURE_DOCS = {
    "packaging/chatgpt_capture/README.md",
    "packaging/chatgpt_capture/CHANGELOG.md",
    "packaging/chatgpt_capture/REFERENCE.md",
}
CAPTURE_REQUIRED = CAPTURE_DOCS | {
    "LICENSE",
    "packaging/chatgpt_capture/install_native_host.py",
    "packaging/chatgpt_capture/native_host.py",
    "packaging/chatgpt_capture/windows-launcher/Cargo.toml",
    "packaging/chatgpt_capture/windows-launcher/Cargo.lock",
    "packaging/chatgpt_capture/windows-launcher/src/main.rs",
} | {f"packaging/chatgpt_capture/extension/{name}" for name in (
    "manifest.json", "collector.js", "history-sweep.js", "protocol.js",
    "service-worker.js", "popup.js", "popup.html", "popup.css",
    "options.js", "options.html", "options.css", "capture.css",
)}
ROOT_FILES = {
    ".gitignore", "CHANGELOG.md", "Cargo.lock", "Cargo.toml", "LICENSE",
    "README.md", "build.rs", "codspeed.yml",
}
# Deliberate, licensed project skills only. Never ship arbitrary personal
# skills, generated agents, executable hooks or files merely because they
# live under a skill directory.
UI_SKILL_FILES = {
    ".interface-design/system.md",
    ".agents/skills/interface-design/LICENSE",
    ".agents/skills/interface-design/SKILL.md",
    ".agents/skills/frontend-ui-standards/SKILL.md",
    ".agents/skills/frontend-ui-standards/LICENSE",
    ".agents/skills/frontend-ui-standards/agents/openai.yaml",
    ".agents/skills/frontend-ui/SKILL.md",
    ".agents/skills/frontend-ui/LICENSE",
    ".agents/skills/frontend-ui/references/accessibility.md",
    ".agents/skills/frontend-ui/references/browser-verification.md",
    ".agents/skills/frontend-ui/references/design-tokens.md",
    ".agents/skills/frontend-ui/references/layout-and-responsive.md",
    ".agents/skills/swiftui-pro/LICENSE",
    ".agents/skills/swiftui-pro/SKILL.md",
    ".agents/skills/swiftui-pro/references/accessibility.md",
    ".agents/skills/swiftui-pro/references/api.md",
    ".agents/skills/swiftui-pro/references/data.md",
    ".agents/skills/swiftui-pro/references/design.md",
    ".agents/skills/swiftui-pro/references/hygiene.md",
    ".agents/skills/swiftui-pro/references/localization.md",
    ".agents/skills/swiftui-pro/references/navigation.md",
    ".agents/skills/swiftui-pro/references/performance-plus.md",
    ".agents/skills/swiftui-pro/references/performance.md",
    ".agents/skills/swiftui-pro/references/resizability.md",
    ".agents/skills/swiftui-pro/references/swift.md",
    ".agents/skills/swiftui-pro/references/views.md",
    ".agents/skills/ui-ux-design/LICENSE",
    ".agents/skills/ui-ux-design/SKILL.md",
    ".agents/skills/ui-ux-design/REFERENCES.md",
}
REQUIRED = ROOT_FILES - {"codspeed.yml"} | {
    "docs/REFERENCE.md",
    "src/main.rs", "src/lib.rs", "src/tools/dispatch_read.c",
    "src/review_prism.js", "src/review_prism.LICENSE",
    "macos-app/build.sh", "macos-app/CodexFreeApp.swift",
    "packaging/INSTALL.md", "packaging/package_release.py", "packaging/package_source.py",
    "packaging/retire_macos_preview.py",
    "packaging/control_panel.py", "packaging/desktop_style.py", "packaging/managed_bridge.py", "packaging/development_tools.py",
    "packaging/launch_control_panel.pyw",
    "packaging/windows_installer.iss", "packaging/package_windows_installer.py",
    "packaging/package_unix_installer.py",
    "packaging/verify_installed_release.py",
    "packaging/bench_measure.py", "packaging/bench_mcp_catalog.py", "packaging/test_bench_measure.py",
    "packaging/bench_workspace_sync.py",
    "packaging/eval_engineering_recall.py", "packaging/fixtures/engineering_recall.txt",
    "packaging/synthetic_vision.py",
    "packaging/chatgpt_capture/native_host.py", "packaging/chatgpt_capture/extension/manifest.json",
    "tools/arch-check/Cargo.toml", "tools/arch-check/Cargo.lock",
    "packaging/chatgpt_capture/windows-launcher/Cargo.toml",
    "packaging/chatgpt_capture/windows-launcher/Cargo.lock",
    "packaging/chatgpt_capture/windows-launcher/src/main.rs",
}
PUBLIC_DOCS = {
    "docs/ARCHITECTURE.md", "docs/CONTEXT_AND_MEMORY.md",
    "docs/LARGE_PROJECTS.md", "docs/REFERENCE.md",
}
WINDOWS_RESERVED = re.compile(r"CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³]", re.I)
WINDOWS_FORBIDDEN = re.compile(r'[<>:"\\|?*\x00-\x1f]')
RETIRED_DESKTOP_NAMES = {"desktop-assist", "desktop-assistant", "codex-free-desktop-assist",
                         "codex-free-wgc-preview", "wgc-preview"}
# Reject likely live credentials even inside an otherwise admissible source file.
# Test literals use non-secret placeholders. Never include matched text in errors.
PRIVATE_BYTES = re.compile(
    rb'-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----'
    rb'|\b(?:ghp_|gho_|ghu_|ghs_|ghr_)[A-Za-z0-9]{30,}'
    rb'|\bgithub_pat_[A-Za-z0-9_]{30,}'
    rb'|\bsk-(?:proj-|svcacct-|admin-)[A-Za-z0-9_-]{30,}'
    rb'|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b'
)
HOME_PATH = os.fsencode(Path.home()).rstrip(b"/\\")


def is_source(name):
    if name in ROOT_FILES or name in UI_SKILL_FILES:
        return True
    path = PurePosixPath(name)
    parts = path.parts
    if len(parts) < 2 or any(part.startswith(".") for part in parts[1:]):
        return False
    if any(PurePosixPath(part).stem.casefold().replace("_", "-") in RETIRED_DESKTOP_NAMES
           for part in parts[1:]):
        return False
    root, suffix = parts[0], path.suffix
    if root == "src":
        return suffix in {".rs", ".c", ".h"} or name in {"src/review_prism.js", "src/review_prism.LICENSE"}
    if root in {"tests", "examples"}:
        return suffix == ".rs" or (root == "examples" and len(parts) == 2 and suffix == ".py")
    if root == "docs":
        return name in PUBLIC_DOCS
    if root == "macos-app":
        return len(parts) == 2 and suffix in {".swift", ".sh", ".plist"}
    if root == ".github":
        return len(parts) == 3 and parts[1] == "workflows" and suffix in {".yml", ".yaml"}
    if root == "tools":
        return name in {"tools/arch-check/Cargo.toml", "tools/arch-check/Cargo.lock"}
    if root != "packaging":
        return False
    if name == "packaging/fixtures/engineering_recall.txt":
        return True
    if len(parts) == 2:
        return suffix in {".py", ".mjs", ".sh", ".ps1", ".cmd"} or name in {"packaging/INSTALL.md", "packaging/launch_control_panel.pyw", "packaging/windows_installer.iss"}
    if parts[1] != "chatgpt_capture":
        return False
    if parts[2] == "windows-launcher":
        return name in CAPTURE_REQUIRED
    if len(parts) == 3:
        return suffix in {".py", ".mjs"} or name in CAPTURE_DOCS
    return len(parts) == 4 and parts[2] == "extension" and (
        suffix in {".js", ".html", ".css"} or parts[3] == "manifest.json"
    )


def windows_paths(names):
    """Reject names and case collisions that Windows extraction can't represent."""
    spellings = {}
    for name in names:
        parent = ()
        for part in PurePosixPath(name).parts:
            if (part.endswith((".", " ")) or WINDOWS_FORBIDDEN.search(part)
                    or WINDOWS_RESERVED.fullmatch(part.split(".", 1)[0].rstrip(" "))):
                raise ValueError(f"Windows-incompatible source path: {name}")
            key = (*parent, part.casefold())
            if spellings.setdefault(key, part) != part:
                raise ValueError(f"Case-insensitive source path collision: {name}")
            parent = key


def checkout_names(root):
    names = subprocess.run(
        ["git", "-C", os.fspath(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        check=True, capture_output=True,
    ).stdout.split(b"\0")
    selected = []
    for item in sorted(set(names) - {b""}):
        # The ZIP member name and its bytes must have a portable spelling.
        name = item.decode("utf-8")
        if not is_source(name):
            continue
        source = root / name
        try:
            info = source.lstat()
        except FileNotFoundError:  # tracked deletion in the current working tree
            continue
        if not stat.S_ISREG(info.st_mode) or source.resolve(strict=True) != source:
            raise ValueError(f"Source path must be a regular file with no symlink parents: {name}")
        selected.append(name)
    if missing := REQUIRED.difference(selected):
        raise ValueError("Missing required source: " + ", ".join(sorted(missing)))
    windows_paths(selected)
    return selected


def read_source(root, name):
    data = (root / name).read_bytes()
    check_source_bytes(name, data)
    return data


def check_source_bytes(name, data):
    local_path = len(HOME_PATH) > 1 and (HOME_PATH + b"/" in data or HOME_PATH + b"\\" in data)
    if b"\0" in data or PRIVATE_BYTES.search(data) or local_path:
        raise ValueError(f"Binary data or likely private content in public source: {name}")


def audit_public_checkout(root, visit=None):
    """Check a clean tracked snapshot, not just the filtered distribution ZIP."""
    def git(*args):
        return subprocess.run(["git", "--no-replace-objects", "-C", os.fspath(root), *args],
                              check=True, capture_output=True).stdout

    if git("status", "--porcelain=v1", "--untracked-files=no"):
        raise ValueError("Public source audit requires a clean tracked checkout")
    revision = git("rev-parse", "HEAD").strip().decode("ascii")
    entries = {}
    for item in git("ls-tree", "-r", "-z", revision).split(b"\0"):
        if not item:
            continue
        metadata, raw_name = item.split(b"\t", 1)
        mode, kind, oid = metadata.split()
        name = raw_name.decode("utf-8")
        if mode not in (b"100644", b"100755") or kind != b"blob":
            raise ValueError(f"Public source must be a regular Git blob: {name}")
        entries[name] = (oid, int(mode, 8) & 0o777)
    names = sorted(entries)
    if excluded := [name for name in names if not is_source(name)]:
        raise ValueError("Tracked files not in public source inventory: " + ", ".join(excluded))
    if missing := REQUIRED.difference(names):
        raise ValueError("Missing tracked public source: " + ", ".join(sorted(missing)))
    windows_paths(names)
    # Inspect the committed objects themselves. Checkout filters and index
    # flags can otherwise conceal bytes that a Git push actually transfers.
    # One batch process and one blob in memory at a time avoid per-file
    # process launches and a whole-repository allocation.
    # Local replace refs are not transferred by an ordinary push. Inspect
    # original objects even when the local view has been rewritten.
    with subprocess.Popen(["git", "--no-replace-objects", "-C", os.fspath(root), "cat-file", "--batch"],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            for name in names:
                oid, mode = entries[name]
                proc.stdin.write(oid + b"\n")
                proc.stdin.flush()
                header = proc.stdout.readline().split()
                if len(header) != 3 or header[:2] != [oid, b"blob"]:
                    raise ValueError(f"Cannot read committed source blob: {name}")
                size = int(header[2])
                if size < 0 or size > 16 * 1024 * 1024:
                    raise ValueError(f"Public source blob exceeds 16 MiB: {name}")
                data = proc.stdout.read(size)
                if len(data) != size or proc.stdout.read(1) != b"\n":
                    raise ValueError(f"Incomplete committed source blob: {name}")
                check_source_bytes(name, data)
                if visit is not None:
                    visit(name, data, mode)
            proc.stdin.close()
            if proc.wait() != 0:
                raise ValueError("Git blob audit failed")
        finally:
            if proc.poll() is None:
                proc.kill()
    if (git("rev-parse", "HEAD").strip().decode("ascii") != revision
            or git("status", "--porcelain=v1", "--untracked-files=no")):
        raise ValueError("Tracked checkout changed during public source audit")
    return len(names)


def capture_names(root):
    # The companion has a closed, reviewed inventory. Unlike the full
    # developer source package, it needs neither Git nor unrelated sources.
    # Retain the regular-file/canonical-path checks on every selected asset.
    names = sorted(CAPTURE_REQUIRED)
    missing = []
    for name in names:
        source = root / name
        try:
            info = source.lstat()
        except FileNotFoundError:
            missing.append(name)
            continue
        if not stat.S_ISREG(info.st_mode) or source.resolve(strict=True) != source:
            raise ValueError(f"Source path must be a regular file with no symlink parents: {name}")
    if missing:
        raise ValueError("Missing companion source: " + ", ".join(sorted(missing)))
    windows_paths(names)
    return names


def package_source(root, out):
    return package_selection(root, out, checkout_names, ARCHIVE_ROOT, ARCHIVE_NAME)


def package_capture(root, out):
    return package_selection(root, out, capture_names, CAPTURE_ROOT, CAPTURE_ROOT + ".zip")


def package_committed(root, out, *, capture=False):
    """Build a release from the original audited Git blobs, never checkout bytes."""
    archive_root = CAPTURE_ROOT if capture else ARCHIVE_ROOT
    archive_name = archive_root + (".zip" if capture else "-source.zip")
    out.mkdir(parents=True, exist_ok=True)
    destination = out / archive_name
    with tempfile.TemporaryDirectory(prefix=".package-source-", dir=out) as tmp:
        staged = Path(tmp) / archive_name
        expected = {}
        with zipfile.ZipFile(staged, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as bundle:
            def visit(name, data, mode):
                if capture and name not in CAPTURE_REQUIRED:
                    return
                member = f"{archive_root}/{name}"
                expected[member] = write_member(bundle, member, data, mode)
            audit_public_checkout(root, visit)
        if capture and set(expected) != {f"{archive_root}/{name}" for name in CAPTURE_REQUIRED}:
            raise ValueError("Missing committed companion source")
        verify_archive(staged, expected)
        digest = publish_archive(staged, destination)
    return destination, digest, len(expected)


def write_member(bundle, member, data, mode):
    info = zipfile.ZipInfo(member)
    info.external_attr = (stat.S_IFREG | mode) << 16
    info.create_system = 3
    bundle.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=6)
    return hashlib.sha256(data).digest()


def verify_archive(staged, expected):
    with zipfile.ZipFile(staged) as bundle:
        if bundle.namelist() != list(expected):
            raise ValueError("Source archive file inventory does not match the selected checkout")
        for member, digest in expected.items():
            if hashlib.sha256(bundle.read(member)).digest() != digest:
                raise ValueError(f"Source archive content verification failed: {member}")


def publish_archive(staged, destination):
    with staged.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    check = staged.with_name(staged.name + ".sha256")
    check.write_text(f"{digest}  {destination.name}\n", encoding="ascii", newline="\n")
    staged.replace(destination)
    check.replace(destination.with_name(check.name))
    return digest


def package_selection(root, out, select, archive_root, archive_name):
    names = select(root)
    out.mkdir(parents=True, exist_ok=True)
    destination = out / archive_name
    # Verify the complete new file before replacing a prior ZIP.
    with tempfile.TemporaryDirectory(prefix=".package-source-", dir=out) as tmp:
        staged = Path(tmp) / archive_name
        expected = {}
        with zipfile.ZipFile(staged, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as bundle:
            for name in names:
                member = f"{archive_root}/{name}"
                data = read_source(root, name)
                mode = 0o755 if (root / name).stat().st_mode & 0o111 else 0o644
                expected[member] = write_member(bundle, member, data, mode)
        verify_archive(staged, expected)
        # Detect edits made while the ZIP was being assembled.
        if select(root) != names or any(
            hashlib.sha256(read_source(root, name)).digest() != expected[f"{archive_root}/{name}"]
            for name in names
        ):
            raise ValueError("Source checkout changed during packaging; retry from a stable tree")
        digest = publish_archive(staged, destination)
    return destination, digest, len(names)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "target" / "plus-dist")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--capture", action="store_true", help="Package just the browser companion and its local helper")
    mode.add_argument("--audit-public", action="store_true", help="Audit all tracked files in a clean checkout before publication (not Git history)")
    parser.add_argument("--committed", action="store_true", help="Build from audited original HEAD blobs rather than working-tree files")
    args = parser.parse_args()
    if args.audit_public and args.committed:
        parser.error("--audit-public and --committed are mutually exclusive")
    try:
        if args.audit_public:
            print(f"Public checkout audit passed: {audit_public_checkout(ROOT)} tracked files")
            return
        if args.committed:
            destination, digest, files = package_committed(ROOT, args.out.resolve(), capture=args.capture)
        else:
            package = package_capture if args.capture else package_source
            destination, digest, files = package(ROOT, args.out.resolve())
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"Source packaging failed: {exc}\n")
    print(f"{destination}: {files} files, {destination.stat().st_size:,} bytes")
    print(f"SHA-256: {digest}")


if __name__ == "__main__":
    main()
