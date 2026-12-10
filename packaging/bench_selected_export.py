#!/usr/bin/env python3
"""Compare selective transcript import locally, using synthetic exports."""
import argparse
import json
import os
from pathlib import Path
import sqlite3
from statistics import median
import subprocess
import tempfile
from time import perf_counter


def fixture(path, count, chunks):
    irrelevant = [{"chunk": ("export fixture é \" \\ 🚀 " * 100) + str(i)}
                  for i in range(chunks)]
    chosen = {"id": "selected", "current_node": "m", "mapping": {
        "m": {"parent": None, "message": {"author": {"role": "assistant"},
              "content": {"content_type": "text", "parts": ["exact marker é 🚀"]}}}}}
    with path.open("w", encoding="utf-8") as output:
        output.write("[")
        for i in range(count):
            json.dump({"id": f"other-{i}", "mapping": irrelevant}, output, ensure_ascii=False)
            output.write(",")
        json.dump(chosen, output, ensure_ascii=False)
        output.write("]")


def sandbox(root):
    root.mkdir()
    (root / "config.json").write_text(json.dumps({
        "memory": {"dir": str(root / "state"), "transcriptsEnabled": True}
    }), encoding="utf-8")
    return root


def import_one(binary, root, source, stream=False, fail=False):
    args = [str(binary), "context-history", "import-export", "--work-dir", str(root),
            "--config", str(root / "config.json"), "--conversation", "selected",
            "--file", str(source), "--confirm"]
    if stream:
        args.append("--stream-large")
    env = {k: v for k, v in os.environ.items() if k in ("PATH", "SystemRoot", "WINDIR")}
    env.update({k: str(root) for k in ("HOME", "USERPROFILE", "CODEX_HOME", "TMPDIR")})
    start = perf_counter()
    result = subprocess.run(args, env=env, cwd=root, capture_output=True, timeout=30)
    elapsed = perf_counter() - start
    if fail:
        assert result.returncode != 0 and b"64 MiB" in result.stderr, result.stderr
    else:
        assert result.returncode == 0, result.stderr
        receipt = json.loads(result.stdout)
        assert receipt["source_records"] == 1
        assert receipt["inserted"] + receipt["unchanged"] == 1
        assert receipt["coverage"] == "selected_active_branch_visible_text_only"
    return elapsed * 1000


def verify(root):
    database, = (root / "state").glob("*/notes.sqlite3")
    uri = database.resolve().as_uri() + "?mode=ro"
    with sqlite3.connect(uri, uri=True) as db:
        rows = db.execute("SELECT conversation,message_id,role,body FROM transcript_messages").fetchall()
    assert rows == [("selected", "m:0", "assistant", "exact marker é 🚀")], rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    binaries = [args.baseline.resolve(strict=True), args.candidate.resolve(strict=True)]
    with tempfile.TemporaryDirectory(prefix="cfplus-selective-export-") as tmp:
        tmp = Path(tmp)
        small = tmp / "small.json"
        fixture(small, 96, 96)
        roots = [sandbox(tmp / name) for name in ("baseline", "candidate")]
        for binary, root in zip(binaries, roots):
            import_one(binary, root, small)
        samples = [[], []]
        for repetition in range(12):
            for i in (range(2) if repetition % 2 == 0 else reversed(range(2))):
                samples[i].append(import_one(binaries[i], roots[i], small))
        for root in roots:
            verify(root)
        results = [median(v) for v in samples]
        print(f"{small.stat().st_size:,} bytes; 12 warm CLI imports each; "
              f"baseline {results[0]:.2f} ms, candidate {results[1]:.2f} ms, "
              f"{results[0]/results[1]:.2f}x (median)")
        large = tmp / "large.json"
        fixture(large, 310, 96)
        assert large.stat().st_size > 64 * 1024 * 1024
        large_root = sandbox(tmp / "large")
        import_one(binaries[0], large_root, large, fail=True)
        elapsed = import_one(binaries[1], large_root, large, stream=True)
        verify(large_root)
        print(f"{large.stat().st_size:,} bytes: baseline rejected, "
              f"candidate streamed selected chat in {elapsed:.2f} ms; exact text verified")


if __name__ == "__main__":
    main()
