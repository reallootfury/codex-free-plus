"""Exercise a byte-exact relay through two real helper CLIs."""

import argparse
import hashlib
import json
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile


HERE = Path(__file__).resolve().parent
CHUNK_SIZE = 8192
FRAMES = 16


def run(helper, batched, reply_bytes, retry, compressible, batch_limit):
    rng = random.Random(42)
    if compressible:
        line = b"Synthetic generated project data.\n"
        size = 512 * 1024
        body = (line * (size // len(line) + 1))[:size]
    else:
        body = b"".join(rng.randbytes(CHUNK_SIZE) if index % 2 == 0 else b"x" * CHUNK_SIZE
                        for index in range(FRAMES))
    name = "target/workspace-sync/artifacts/generated fixture.bin"
    descriptor = {"path": name, "size": len(body), "sha256": hashlib.sha256(body).hexdigest()}
    actions = 0

    def call(root, action, payload):
        nonlocal actions
        reply = subprocess.run(
            [sys.executable, "-B", str(root / "packaging/workspace_sync.py"), action, "-"],
            input=json.dumps(payload, separators=(",", ":")).encode(),
            cwd=root, capture_output=True, check=True, timeout=10,
        )
        actions += 1
        return json.loads(reply.stdout)

    with tempfile.TemporaryDirectory(prefix="cfplus-workspace-bench-") as temp:
        source, dest = (Path(temp) / side for side in ("source", "destination"))
        for root in (source, dest):
            package = root / "packaging"
            package.mkdir(parents=True)
            shutil.copyfile(helper, package / "workspace_sync.py")
            shutil.copyfile(helper.with_name("package_source.py"), package / "package_source.py")
        generated = source / name
        generated.parent.mkdir(parents=True)
        generated.write_bytes(body)
        assert call(source, "prepare", descriptor) == "ready"
        for status in (("created", "unchanged") if retry else ("created",)):
            offset = call(dest, "progress", descriptor)
            while offset < len(body):
                request = {**descriptor, "offset": offset}
                if batched:
                    if reply_bytes is not None:
                        request["maxReplyBytes"] = reply_bytes
                    if batch_limit is not None:
                        request["limit"] = batch_limit
                    frames = call(source, "chunks", request)
                    if reply_bytes is not None:
                        assert len(json.dumps(frames, separators=(",", ":"))) <= reply_bytes
                    offset = call(dest, "append-batch", {**descriptor, "frames": frames})
                else:
                    frame = call(source, "chunk", request)
                    offset = call(dest, "append", {**descriptor, "frame": frame})
            assert call(dest, "finish", descriptor) == status
            assert (dest / name).read_bytes() == body
        assert call(source, "release", descriptor) == "released"
    print(json.dumps({"bytes": len(body), "sha256": descriptor["sha256"], "cli_calls": actions}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--helper", type=Path, default=HERE / "workspace_sync.py")
    parser.add_argument("--single", action="store_true", help="Use the compatible single-frame actions")
    parser.add_argument("--reply-bytes", type=int, help="Cap the batched source JSON reply")
    parser.add_argument("--retry", action="store_true", help="Resume after a lost completion reply")
    parser.add_argument("--compressible", action="store_true", help="Relay a compressible 512 KiB fixture")
    parser.add_argument("--batch-limit", type=int, help="Request a frame limit per batch")
    args = parser.parse_args()
    if args.single and (args.reply_bytes is not None or args.batch_limit is not None):
        parser.error("--reply-bytes and --batch-limit require batched frames")
    run(args.helper.resolve(strict=True), not args.single, args.reply_bytes, args.retry,
        args.compressible, args.batch_limit)
