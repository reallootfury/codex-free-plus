#!/usr/bin/env python3
"""Candidate 60 fresh synthetic holdout, no tuning against the results.

Report retrieval accuracy, not generation accuracy. Exact identifier
isolation is a correctness assertion; paraphrase scores are observations.
Only local synthetic data and the bundled on-device embedding model.
"""
import argparse
import http.client
import json
import os
from pathlib import Path
import subprocess
import tempfile
from bench_cold_start import measure

CASES = [
    ("clock", "Wall clock jumped backward after synchronization; elapsed time now comes from a monotonic timer.",
     "How did we prevent time adjustments from corrupting duration measurements?"),
    ("layout", "The narrow screen clipped the confirmation dialog; wrapping the action row fixed it.",
     "What fixed buttons disappearing on a small display?"),
    ("battery", "The polling loop woke the sleeping processor repeatedly, draining the laptop battery.",
     "Why was the computer losing charge while idle?"),
    ("audio", "Samples exceeded the maximum amplitude and were cut off, producing harsh distortion.",
     "What caused the loud parts of the recording to sound broken?"),
    ("build", "A transitive dependency introduced a circular reference between two packages.",
     "Why could the dependency graph no longer be ordered?"),
    ("storage", "A sudden power interruption left the replacement file only partially written.",
     "What happened to the output when electricity failed during the save?"),
    ("travel", "The connecting train left before our delayed arrival at the station.",
     "Why did we miss the next railway service?"),
    ("finance", "The grant pays tuition but excludes housing, food and transportation.",
     "Which living expenses are not covered by the award?"),
    ("exercise", "She reduced mileage for several days after developing calf soreness.",
     "How did the athlete adjust training when her lower leg hurt?"),
    ("school", "The assessor requested justification of the sampling method and measurement uncertainty.",
     "What was missing from the investigation methodology?"),
    ("network", "An incorrect DNS record pointed clients at the retired server address.",
     "Why did the domain resolve to the old machine?"),
    ("printing", "The first layer detached because the print bed was insufficiently warm.",
     "Why did the plastic part lose adhesion to the platform?"),
    ("graphics", "Two textures used mismatched color spaces, causing the final image to look washed out.",
     "What explained the pale rendering colors?"),
    ("concurrency", "The producer completed before the consumer installed its notification listener.",
     "Why did the waiting task miss the completion signal?"),
    ("backup", "The restore procedure had never been rehearsed despite successful nightly copies.",
     "What disaster recovery step had not been tested?"),
    ("privacy", "The diagnostic report recorded the secret token in plaintext.",
     "Which logging behavior exposed the credential?"),
]
NEGATIVES = [
    "Which marine animal has eight arms?",
    "Who painted the ceiling of the Sistine Chapel?",
    "How should I propagate an orchid?",
    "What is the distance from Earth to Neptune?",
    "How many players are on a volleyball team?",
    "What are the ingredients of a blueberry pie?",
]

def evaluate(port, key, session, thresholds=()):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    counter = 0
    def call(method, params, notification=False):
        nonlocal counter
        counter += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = counter
        conn.request("POST", "/mcp", json.dumps(request), headers)
        response = conn.getresponse()
        body = response.read(1024*1024+1)
        assert len(body) <= 1024*1024
        if notification:
            assert response.status in (200, 202, 204)
            return
        assert response.status == 200
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(l[5:].strip() for l in body.splitlines() if l.startswith(b"data:") and l[5:].strip())
        data = json.loads(body)
        assert data["id"] == counter and not data["result"].get("isError"), data
        return json.loads(data["result"]["structuredContent"]["content"])
    def search(scope, goal, threshold=None):
        q = {"scope": scope, "goal": goal, "limit": 3}
        if scope == "transcript":
            q.update(ranked=True, coverage_ranked=True, current_only=True)
        elif threshold is not None:
            q["minimum_similarity"] = threshold
        return call("tools/call", {"name": "recall", "arguments": q})["messages"]
    try:
        call("notifications/initialized", {}, notification=True)
        metrics = {}
        def score(scope, threshold=None):
            ranks = []
            missed = []
            for chat, _, goal in CASES:
                ids = [m["conversation"] for m in search(scope, goal, threshold)]
                rank = ids.index(chat)+1 if chat in ids else 0
                ranks.append(rank)
                if rank == 0:
                    missed.append(chat)
            return {
                "queries": len(CASES),
                "top1": sum(r == 1 for r in ranks),
                "top3": sum(r > 0 for r in ranks),
                "mrr_at_3": round(sum(1/r for r in ranks if r)/len(ranks), 4),
                "negative_empty": sum(not search(scope, goal, threshold) for goal in NEGATIVES),
                "negative_queries": len(NEGATIVES),
                "missed_top3": missed,
            }
        for scope in ("transcript", "semantic", "hybrid"):
            metrics[scope] = score(scope)
        for i in range(8):
            expected = f"exact-{i}"
            rows = search("hybrid", f"Find QZ-{4100+i} and VTX-{5200+i}")
            assert rows and rows[0]["conversation"] == expected, rows
            assert all(r["conversation"] == expected for r in rows), rows
        for i in range(4):
            assert not search("hybrid", f"Find QZ-{4100+i} and VTX-{9900+i}")
        metrics["exact"] = {"top1": 8, "positive_queries": 8, "negative_empty": 4, "negative_queries": 4}
        if thresholds:
            sweep = []
            for threshold in thresholds:
                row = {"minimum_similarity": threshold}
                for scope in ("semantic", "hybrid"):
                    row[scope] = score(scope, threshold)
                for i in range(8):
                    rows = search("hybrid", f"Find QZ-{4100+i} and VTX-{5200+i}", threshold)
                    assert rows and all(r["conversation"] == f"exact-{i}" for r in rows), rows
                for i in range(4):
                    assert not search("hybrid", f"Find QZ-{4100+i} and VTX-{9900+i}", threshold)
                row["exact_checks"] = 12
                sweep.append(row)
            metrics["threshold_sweep"] = sweep
        print(json.dumps(metrics, sort_keys=True))
    finally:
        conn.close()

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path,
        default=Path(__file__).resolve().parents[1]/"target/plus-dist/Codex Free Plus.app/Contents/Resources/codex-free")
    parser.add_argument("--bge-home", type=Path)
    parser.add_argument("--threshold", type=float, action="append", default=[],
                        help="Also evaluate this explicit semantic threshold through real MCP; repeat up to eight times.")
    args = parser.parse_args()
    if len(args.threshold) > 8 or any(not 0 <= t <= 1 for t in args.threshold):
        parser.error("Specify at most eight thresholds in [0, 1].")
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-eval-60-") as d:
        root = Path(d)
        cfg = root/"config.json"
        memory = {"dir": str(root/"state"), "transcriptsEnabled": True}
        cfg.write_text(json.dumps({"memory": memory}), encoding="utf-8")
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root)}
        if args.bge_home:
            env["CODEX_FREE_BGE_HOME"] = str(args.bge_home.resolve(strict=True))
        def cli(*args, text=None):
            r = subprocess.run([str(binary), "context-history", *args, "--config", str(cfg),
                                "--work-dir", str(root)], input=text, encoding="utf-8",
                               capture_output=True, timeout=45, env=env, cwd=root, check=True)
            return json.loads(r.stdout)
        def add(chat, body):
            cli("import", "--conversation", chat, "--file", "-", "--confirm",
                text=json.dumps({"message_id": "source", "role": "assistant", "text": body})+"\n")
        for chat, body, _ in CASES:
            add(chat, body)
        for i in range(8):
            add(f"exact-{i}", f"QZ-{4100+i} and VTX-{5200+i} jointly identify the verified configuration.")
            add(f"distractor-{i}", f"QZ-{4100+i} and VTX-{5200+i}9 identify a different configuration.")
        built = cli("build-semantic-index", "--confirm")
        assert built["ready"]
        assert built["model"] == ("bge-small-en-v1.5-onnx-int8" if args.bge_home else "apple-nlembedding-en"), built
        measure(binary, fixture_dir=root, fixture_config={"memory": memory},
                after_initialize=lambda r,k,p,s: evaluate(p,k,s,tuple(dict.fromkeys(args.threshold))),
                bge_home=args.bge_home)

if __name__ == "__main__":
    main()
