#!/usr/bin/env python3
"""Synthetic native archive status workload, benchmark through CodSpeed only."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
from chatgpt_capture.native_host import capture_status, capture_status_batch, import_messages


def workload(binary, batch):
    with tempfile.TemporaryDirectory(prefix="cf-reconciliation-") as temp:
        root = Path(temp).resolve()
        config = root / "config.json"
        config.write_text(json.dumps({"memory": {"dir": str(root / "archive"), "transcriptsEnabled": True}}))
        # Native helper subprocesses see a disposable home; never access
        # personal account data or the production archive in this fixture.
        for key in ("HOME", "USERPROFILE", "CODEX_HOME"):
            os.environ[key] = str(root)
        ids = [f"00000000-0000-4000-a000-{i:012d}" for i in range(32)]
        body = "synthetic reconciliation fixture"
        digest = hashlib.sha256(json.dumps(["user", body], separators=(",", ":")).encode()).hexdigest()
        row = {"message_id": ids[0] + "-" + digest, "role": "user", "text": body}
        for conversation in ids[:4]:
            import_messages(binary, root, config, conversation, [row])
        if batch:
            result = capture_status_batch(binary, root, config, {"type": "status-batch", "conversations": ids})["rows"]
        else:
            result = [{"conversation": conversation, **{k: v for k, v in capture_status(binary, root, config, conversation).items() if k != "ok"}} for conversation in ids]
        expected = [{"conversation": conversation, "savedMessages": int(i < 4), "retired": False} for i, conversation in enumerate(ids)]
        assert result == expected
        print("Verified 32 conversation counts; four committed, 28 empty")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--batch", action="store_true")
    args = parser.parse_args()
    workload(args.binary.resolve(strict=True), args.batch)
