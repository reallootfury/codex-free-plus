#!/usr/bin/env python3
"""Compare local repeated transcript imports across two macOS release ZIPs."""
import argparse
import json
import os
from pathlib import Path
import sqlite3
from statistics import median
import subprocess
import tempfile
from time import perf_counter
from zipfile import ZipFile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cfplus-replay-") as tmp:
        tmp = Path(tmp)
        fixture = tmp / "synthetic.jsonl"
        records = [{
            "message_id": f"m{i}", "role": "assistant",
            "text": ("Synthetic renderer diagnostic ÉTÉ exact source log 🚀 " * 1800) + str(i),
        } for i in range(32)]
        with fixture.open("w", encoding="utf-8") as f:
            for record in records:
                f.write(json.dumps(record, ensure_ascii=False) + "\n")
        bins, projects = [], []
        for label, release in [("baseline", args.baseline), ("candidate", args.candidate)]:
            project = tmp / label
            project.mkdir()
            projects.append(project)
            with ZipFile(release) as z:
                supplied = "Codex Free Plus.app/Contents/Resources/codex-free"
                assert 0 < z.getinfo(supplied).file_size <= 64 * 1024 * 1024
                binary = project / "codex-free"
                binary.write_bytes(z.read(supplied))
                binary.chmod(0o700)
            subprocess.run(["codesign", "--verify", "--strict", str(binary)],
                           check=True, capture_output=True)
            bins.append(binary)
            (project / "config.json").write_text(json.dumps({
                "memory": {"dir": str(project / "state"), "transcriptsEnabled": True},
            }), encoding="utf-8")

        def invoke(i, first=False):
            project = projects[i]
            env = {"PATH": os.environ["PATH"], "HOME": str(project), "TMPDIR": str(project)}
            command = [str(bins[i]), "context-history", "import", "--work-dir", str(project),
                       "--config", str(project / "config.json"), "--file", str(fixture),
                       "--conversation", "replay", "--confirm"]
            start = perf_counter()
            result = subprocess.run(command, env=env, cwd=project, capture_output=True, timeout=30)
            elapsed = (perf_counter() - start) * 1000
            assert result.returncode == 0, result.stderr
            receipt = json.loads(result.stdout)
            assert receipt["inserted"] == (32 if first else 0)
            assert receipt["unchanged"] == (0 if first else 32)
            return elapsed

        for i in range(2):
            invoke(i, first=True)
        measurements = [[], []]
        for repetition in range(16):
            for i in (0, 1) if repetition % 2 == 0 else (1, 0):
                measurements[i].append(invoke(i))
        expected = {m["message_id"]: (m["role"], m["text"]) for m in records}
        for project in projects:
            database, = (project / "state").glob("*/notes.sqlite3")
            with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
                found = {i: (r, t) for i, r, t in db.execute(
                    "SELECT message_id,role,body FROM transcript_messages WHERE conversation='replay'")}
            assert found == expected
        medians = [median(s) for s in measurements]
        for i, label in enumerate(("baseline", "candidate")):
            print(f"{label}: median {medians[i]:.2f} ms; "
                  f"range {min(measurements[i]):.2f}–{max(measurements[i]):.2f} ms")
        print(f"{fixture.stat().st_size:,} bytes, 16 paired replays per version; "
              f"{medians[0] / medians[1]:.2f}x median ratio including process launch")


if __name__ == "__main__":
    main()
