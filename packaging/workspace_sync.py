"""Bounded, explicit file exchange over existing authenticated MCP commands.

No network listener, credentials, archive replication, or automatic deletion.
Run one writer per destination and quiesce other editors before replacement.
"""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys
import tempfile
import zlib

from package_source import is_source, windows_paths, PRIVATE_BYTES, HOME_PATH

ROOT = Path(__file__).resolve().parents[1]
CHUNK = 8192
MAX_BYTES = 64 * 1024 * 1024
MAX_SOURCE = 4 * 1024 * 1024
ARTIFACTS = "target/workspace-sync/artifacts/"
STAGING = "target/workspace-sync/staging/"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def valid_hash(value):
    if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{64}", value):
        raise ValueError("Expected SHA-256")
    return value


def scoped(root, name, internal=False):
    p = PurePosixPath(name)
    if (not name or p.is_absolute() or p.as_posix() != name or
            any(x in ("..", ".") for x in p.parts)):
        raise ValueError("Expected canonical workspace-relative path")
    windows_paths([name])
    if not (is_source(name) or name.startswith(ARTIFACTS) or
            (internal and name.startswith(STAGING))):
        raise ValueError("Path is outside the exchange allowlist")
    current = root.resolve(strict=True)
    for i, part in enumerate(p.parts):
        current = current / part
        try:
            info = current.lstat()
        except FileNotFoundError:
            continue
        if (stat.S_ISLNK(info.st_mode) or
                getattr(info, "st_file_attributes", 0) & 0x400 or
                not (stat.S_ISREG(info.st_mode) if i == len(p.parts)-1
                     else stat.S_ISDIR(info.st_mode))):
            raise ValueError("Exchange requires regular files and real directories")
    return current


def check_source(name, data):
    if is_source(name) and (b"\0" in data or PRIVATE_BYTES.search(data) or
            (len(HOME_PATH) > 1 and any(HOME_PATH + s in data for s in (b"/", b"\\")))):
        raise ValueError("Source contains binary or likely private content")


def file_info(root, name):
    path = scoped(root, name)
    try:
        with path.open("rb") as stream:
            if is_source(name):
                data = stream.read(MAX_SOURCE+1)
                if len(data) > MAX_SOURCE:
                    raise ValueError("Source exceeds transfer limit")
                check_source(name, data)
                return {"path": name, "bytes": len(data), "sha256": digest(data)}
            h = hashlib.sha256()
            size = 0
            while block := stream.read(65536):
                size += len(block)
                if size > MAX_BYTES:
                    raise ValueError("Artifact exceeds transfer limit")
                h.update(block)
            return {"path": name, "bytes": size, "sha256": h.hexdigest()}
    except FileNotFoundError:
        return {"path": name, "bytes": None, "sha256": None}


def manifest(root, names):
    if not 1 <= len(names) <= 64 or len(set(names)) != len(names):
        raise ValueError("Select 1..64 distinct paths")
    windows_paths(names)
    return [file_info(root, name) for name in names]


def stage_path(root, name, sha, suffix=".part"):
    scoped(root, name)
    return scoped(root, STAGING + digest((name + ":" + valid_hash(sha)).encode()) + suffix, True)


def validate_size(name, size):
    if type(size) is not int or not 0 <= size <= (MAX_SOURCE if is_source(name) else MAX_BYTES):
        raise ValueError("Invalid transfer size")


def prepare(root, name, sha, size):
    """Freeze only a selected changed file; never stream live mutable source."""
    validate_size(name, size)
    source = scoped(root, name)
    snapshot = stage_path(root, name, sha, ".send")
    snapshot.parent.mkdir(parents=True, exist_ok=True)
    snapshot = stage_path(root, name, sha, ".send")
    if snapshot.exists():
        with snapshot.open("rb") as stream:
            if snapshot.stat().st_size == size and hashlib.file_digest(stream, "sha256").hexdigest() == sha:
                if is_source(name):
                    check_source(name, snapshot.read_bytes())
                return "ready"
        raise ValueError("Invalid existing source snapshot")
    with tempfile.NamedTemporaryFile(dir=snapshot.parent, delete=False) as stream:
        temp = Path(stream.name)
        try:
            h = hashlib.sha256()
            n = 0
            with source.open("rb") as src:
                while block := src.read(65536):
                    n += len(block)
                    if n > size:
                        raise ValueError("Source changed; replan")
                    h.update(block)
                    stream.write(block)
            if n != size or h.hexdigest() != sha:
                raise ValueError("Source changed; replan")
            stream.flush()
            os.fsync(stream.fileno())
            stream.close()
            if is_source(name):
                check_source(name, temp.read_bytes())
            os.link(temp, snapshot)
        finally:
            stream.close()
            temp.unlink(missing_ok=True)
    return "ready"


def release(root, name, sha):
    stage_path(root, name, sha, ".send").unlink(missing_ok=True)
    return "released"


def chunk(root, name, offset, size, sha):
    validate_size(name, size)
    if not 0 <= offset < size:
        raise ValueError("Invalid chunk offset")
    with stage_path(root, name, sha, ".send").open("rb") as stream:
        if os.fstat(stream.fileno()).st_size != size:
            raise ValueError("Source size changed; replan")
        stream.seek(offset)
        data = stream.read(min(CHUNK, size-offset))
    if len(data) != min(CHUNK, size-offset):
        raise ValueError("Short source read")
    compressed = zlib.compress(data, 3)
    packed = len(compressed) < len(data)
    return {"offset": offset, "bytes": len(data), "sha256": digest(data),
            "codec": "zlib" if packed else "raw",
            "data": base64.b64encode(compressed if packed else data).decode("ascii")}


def progress(root, name, sha, size):
    validate_size(name, size)
    part = stage_path(root, name, sha)
    n = part.stat().st_size if part.exists() else 0
    if n > size:
        raise ValueError("Staged transfer exceeds declared size")
    return n


def append(root, name, sha, size, frame):
    validate_size(name, size)
    offset, count = frame["offset"], frame["bytes"]
    if (type(offset) is not int or type(count) is not int or
            not 0 <= offset < size or count != min(CHUNK, size-offset) or
            len(frame["data"]) > 4*((CHUNK+2)//3)):
        raise ValueError("Invalid frame bounds")
    raw = base64.b64decode(frame["data"], validate=True)
    if frame["codec"] == "zlib":
        decoder = zlib.decompressobj()
        raw = decoder.decompress(raw, count+1)
        if not decoder.eof or decoder.unused_data or decoder.unconsumed_tail:
            raise ValueError("Invalid compressed frame")
    elif frame["codec"] != "raw":
        raise ValueError("Unknown frame codec")
    if len(raw) != count or digest(raw) != valid_hash(frame["sha256"]):
        raise ValueError("Chunk integrity failure")
    part = stage_path(root, name, sha)
    part.parent.mkdir(parents=True, exist_ok=True)
    part = stage_path(root, name, sha)
    n = progress(root, name, sha, size)
    if offset > n:
        raise ValueError("Missing earlier chunk")
    with part.open("r+b" if part.exists() else "x+b") as stream:
        stream.seek(offset)
        overlap = min(count, n-offset)
        if stream.read(overlap) != raw[:overlap]:
            raise ValueError("Conflicting staged bytes")
        if overlap < count:
            stream.write(raw[overlap:])
            stream.flush()
            os.fsync(stream.fileno())
    return max(n, offset+count)


def finish(root, name, sha, size, expected=None):
    validate_size(name, size)
    valid_hash(sha)
    current = file_info(root, name)
    if current["sha256"] == sha and current["bytes"] == size:
        return "unchanged"
    if current["sha256"] != expected:
        raise ValueError("Destination conflict; no file replaced")
    if expected is not None:
        valid_hash(expected)
    part = stage_path(root, name, sha)
    if size == 0 and not part.exists():
        part.parent.mkdir(parents=True, exist_ok=True)
        with stage_path(root, name, sha).open("xb"):
            pass
    if progress(root, name, sha, size) != size:
        raise ValueError("Incomplete transfer")
    with part.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != sha:
            raise ValueError("Whole-file integrity failure")
    if is_source(name):
        check_source(name, part.read_bytes())
    dest = scoped(root, name)
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest = scoped(root, name)
    if file_info(root, name)["sha256"] != expected:
        raise ValueError("Destination changed during verification")
    if expected is None:
        os.link(part, dest)  # atomic no-overwrite publication
        part.unlink()
    else:
        part.chmod(stat.S_IMODE(dest.stat().st_mode))
        os.replace(part, dest)  # requires quiescent destination editors
    return "created" if expected is None else "updated"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("manifest", "prepare", "chunk", "progress", "append", "finish", "release"))
    parser.add_argument("payload", help="One explicit JSON object")
    args = parser.parse_args()
    try:
        p = json.loads(args.payload)
        if args.action == "manifest":
            result = manifest(ROOT, p["paths"])
        elif args.action == "prepare":
            result = prepare(ROOT, p["path"], p["sha256"], p["size"])
        elif args.action == "chunk":
            result = chunk(ROOT, p["path"], p["offset"], p["size"], p["sha256"])
        elif args.action == "release":
            result = release(ROOT, p["path"], p["sha256"])
        elif args.action == "progress":
            result = progress(ROOT, p["path"], p["sha256"], p["size"])
        elif args.action == "append":
            result = append(ROOT, p["path"], p["sha256"], p["size"], p["frame"])
        else:
            result = finish(ROOT, p["path"], p["sha256"], p["size"], p.get("expected"))
        print(json.dumps(result, separators=(",", ":")))
    except (ValueError, OSError, KeyError, TypeError, zlib.error) as exc:
        print(f"Workspace exchange rejected: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
