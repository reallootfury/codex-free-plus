#!/usr/bin/env python3
"""Fresh synthetic owned-context retrieval evaluation, not a timing benchmark.

No live archive, API provider, secrets or network inference. Do not tune
thresholds against these cases and then describe them as an unseen holdout.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


CASES = [
    ("journal", "The database commit vanished after a restart because the directory entry had not been synchronized to stable storage.",
     "Why did the saved change disappear when the machine rebooted?"),
    ("font", "Glyphs were blurred because a raster cache generated at a lower display density was reused on the high resolution monitor.",
     "What made the lettering fuzzy on the sharper screen?"),
    ("priority", "A low priority worker held the mutex required by an urgent task, while medium priority work kept preempting the lock owner.",
     "Why was the time critical job stuck behind less important work?"),
    ("geometry", "The export used centimeters but the importer interpreted the coordinates as meters, enlarging the mesh one hundredfold.",
     "What caused the model to be enormously oversized when loaded?"),
    ("packet", "Retransmissions increased because a misconfigured tunnel fragmented datagrams at the path MTU boundary.",
     "What caused repeated delivery attempts over the virtual network link?"),
    ("cache", "The application incorrectly reused a compiled shader after the preprocessor definitions changed.",
     "Why did an old graphics program survive a new build configuration?"),
    ("sensor", "The accelerometer output saturated during impact because its configured measurement range was too narrow.",
     "Why did the motion readings flatten at the moment of collision?"),
    ("release", "Release RX-7269 was held because the Windows signing certificate had expired.",
     "Find RX-7269 and explain why the release was held."),
]
NEGATIVES = ["What was the exact value of the path MTU?", "What was the certificate renewal date?",
             "Which artist painted the ceiling of the Sistine Chapel?", "Find RX-7268"]

# Independent synthetic cases for pass 111. The retrieval thresholds and
# candidate policy were not adjusted against these examples.
CASES_V2 = [
    ("linker", "The binary failed to link because the implementation of a templated function was absent from the translation unit that instantiated it.",
     "Why could the compiler not find the generic routine's definition when combining objects?"),
    ("memory", "Resident memory spiked when the diagnostic collector retained every decoded event instead of streaming each batch.",
     "What made the process consume so much RAM while recording traces?"),
    ("clock", "The timing harness used the civil clock, which jumped backward after network time synchronization; it needed a monotonic clock.",
     "Why did the elapsed duration become negative after the machine corrected its time?"),
    ("io", "Opening each source file separately triggered repeated metadata lookups, so the tool grouped adjacent inspections under one admission permit.",
     "What was the cause of repeated filesystem overhead during batches of reads?"),
    ("graphics", "A texture was sampled with the wrong color space, converting already-linear values a second time.",
     "Why did the rendered image look darker after decoding its colors twice?"),
    ("queue", "An unbounded producer continued enqueueing jobs after the consumer stalled, exhausting the process heap.",
     "Why did waiting work use all available memory when the receiver stopped?"),
    ("release", "Release CFZ-812 was postponed because the arm64 artifact failed signature verification.",
     "Find CFZ-812 and explain why shipment was postponed."),
    ("capture", "The browser virtualized the transcript and removed the source node before the second stable observation, leaving a recorded gap.",
     "Why could the extension not confirm the earlier message after scrolling?"),
]
NEGATIVES_V2 = ["What was the exact peak resident memory in bytes?", "What was the signing certificate serial number?",
                "What is the boiling point of liquid nitrogen?", "Find CFZ-813"]

# Diagnostic suite added in pass 127. Includes deliberate echo stress
# cases; this is not an independent real-world or unseen holdout.
CASES_V3 = [
    ("shader", "The derived graphics program became stale after the macro definitions changed. Removing it corrected the output.",
     "cache invalidation"),
    ("storage", "The writer renames a temporary file after synchronizing it, rather than overwriting the destination in place.",
     "atomic publish"),
    ("timer", "A monotonic counter replaced wall-clock time so clock corrections no longer caused negative durations.",
     "What caused elapsed measurements to jump backward?"),
    ("queue", "The downloader limits outstanding requests to four, preventing a stalled receiver from exhausting the heap.",
     "How did the application prevent excessive waiting work when the consumer stalled?"),
    ("mesh", "La malla se importó con una escala incorrecta porque las coordenadas estaban en centímetros.",
     "¿Por qué la malla tenía dimensiones incorrectas?"),
    ("test", "The verification harness compares the original and reconstructed bytes before reporting successful recovery.",
     "How does the verification harness detect corrupted reconstructed bytes?"),
    ("config", "Build KM-4217 requires the alternate graphics backend because its device lacks the optional feature.",
     "Find KM-4217"),
    ("failure", "The launcher could not start because the executable was linked for the wrong CPU architecture.",
     "Why was the program unable to run on the target processor?"),
]
NEGATIVES_V3 = ["What was the precise heap size in bytes?", "What was the exact graphics driver version?",
                "Who discovered penicillin?", "Find KM-4218"]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--binary", type=Path, required=True)
    p.add_argument("--bge-home", type=Path, required=True)
    p.add_argument("--suite",choices=["original","v2","v3"],default="original")
    args = p.parse_args()
    binary, model = args.binary.resolve(strict=True), args.bge_home.resolve(strict=True)
    cases,negative_goals={"original":(CASES,NEGATIVES),"v2":(CASES_V2,NEGATIVES_V2),
                          "v3":(CASES_V3,NEGATIVES_V3)}[args.suite]
    with tempfile.TemporaryDirectory(prefix="cfplus-owned-holdout-") as tmp:
        root = Path(tmp)
        cfg = root / "config.json"
        cfg.write_text(json.dumps({"memory": {"dir": str(root / "state"), "transcriptsEnabled": True}}))
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root), "CODEX_FREE_BGE_HOME": str(model)}

        def cli(*parts, text=None):
            result = subprocess.run([str(binary), "context-history", *parts, "--work-dir", str(root), "--config", str(cfg)],
                                    cwd=root, env=env, input=text, text=True, capture_output=True, timeout=60, check=True)
            return json.loads(result.stdout)

        for chat, fact, _ in cases:
            cli("import", "--conversation", chat, "--file", "-", "--confirm",
                text=json.dumps({"message_id": "source", "role": "assistant", "text": fact}) + "\n")
        if args.suite == "v3":
            for chat, _, goal in cases[:2]:
                cli("import", "--conversation", "echo-"+chat, "--file", "-", "--confirm",
                    text="".join(json.dumps({"message_id": f"question-{i}", "role": "user", "text": goal})+"\n"
                                 for i in range(16)))
        built = cli("build-semantic-index", "--confirm")
        assert built["ready"] and built["model"] == "bge-small-en-v1.5-onnx-int8", built

        def retrieve(goal, enabled):
            preview = cli("chat-preview", "--conversation", "unseen", "--file", "-", "--include-project-memory",
                          "--context-bytes", "8192", "--automatic-semantic-recall", str(enabled).lower(), text=goal)
            assert preview["local_only"] and not preview["project_memory_sent"]
            if not preview["project_memory_in_preview"]:
                return []
            page = json.loads(preview["input"][-2]["content"].split("\n", 1)[1])
            rows = page["transcript"]["messages"] if page["scope"] == "context" else page["messages"]
            return [{"chat": row["conversation"], "kind": row.get("match_kind", "lexical")} for row in rows]

        report = {}
        for enabled in [False, True]:
            positives = []
            negatives = []
            for expected, _, goal in cases:
                rows = retrieve(goal, enabled)
                ids = [row["chat"] for row in rows]
                positives.append({"case": expected, "rank": ids.index(expected)+1 if expected in ids else 0, "rows": rows})
            for goal in negative_goals:
                negatives.append({"goal": goal, "rows": retrieve(goal, enabled)})
            report["semantic_enabled" if enabled else "default"] = {
                "top1": sum(row["rank"] == 1 for row in positives),
                "any_recovered": sum(row["rank"] > 0 for row in positives),
                "positive_count": len(positives), "negative_queries_without_candidates": sum(not row["rows"] for row in negatives),
                "negative_count": len(negatives), "positives": positives, "negatives": negatives,
            }
        assert not report["semantic_enabled"]["negatives"][-1]["rows"], "absent exact identifier must not be broadened"
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
