#!/usr/bin/env python3
"""Synthetic CLI and authenticated MCP verification with Apple's actual model."""
import argparse
import http.client
import json
import os
from pathlib import Path
import subprocess
import tempfile
from time import perf_counter
from statistics import median
from contextlib import closing
from bench_cold_start import measure

CASES = [
    ("hang", "The app became unresponsive after loading the document.",
     "The program froze while opening a file."),
    ("running", "The athlete increased her speed during the last lap.",
     "The runner went faster toward the end of the race."),
    ("flight", "Our airplane departed several hours behind schedule.",
     "The flight took off late."),
    ("camera", "The photograph appeared blurry because the lens could not focus.",
     "The picture was fuzzy and lacked sharp detail."),
    ("storage", "All copies of the file disappeared after the disk failed.",
     "The hard drive crashed and the data was lost."),
    ("food", "She baked bread in a hot oven.",
     "A loaf was cooked at a high temperature."),
]
GENERALIZATION = [
    ("fuel", "He filled the tank with fuel before leaving.", "Gasoline was added to the vehicle before the trip."),
    ("weather", "The storm destroyed the power lines in the village.", "A severe weather event cut the town's electricity."),
    ("dental", "A dentist removed a rotten tooth.", "A decayed molar was extracted at the clinic."),
    ("child", "The child hid underneath the bed during the thunderstorm.",
     "A frightened kid took shelter below the mattress during thunder."),
]
# Candidate 54's engineering fixture. Known during Candidate 55 design and
# not an independent held-out set for the new terminology lane.
TECHNICAL = [
    ("cache", "Mark derived rows dirty whenever their originals change.", "Invalidate stale cached entries after edits."),
    ("resume", "The follower stores its progress after committing the page.", "After an unexpected shutdown, resume from the last saved cursor."),
    ("policy", "Validate every path against the workspace boundary before opening it.", "Reject accesses outside the project directory."),
    ("race", "A mutex prevents two writers from modifying the same state simultaneously.", "Serialize concurrent updates to avoid a data race."),
    ("encoding", "Advance the byte offset to the next valid character boundary.", "Avoid splitting a multibyte UTF-8 character when paging."),
    ("network", "Retry connection failures with exponential backoff and jitter.", "Increase delay between reconnect attempts and add a random offset."),
    ("quota", "Cap queued jobs and reject requests once the channel is full.", "Apply backpressure instead of letting pending work consume all memory."),
    ("release", "Do not install the staged bundle until it passes signature verification.", "Check the signed application before deploying it."),
]
TRANSFER = [
    ("lazy", "Defer work at startup by loading the diagnostic assets on demand.",
     "Can lazy initialization make launch quicker?"),
    ("publish", "Rename a temporary file once the output is complete.",
     "Does atomic publish prevent a torn write?"),
    ("tail", "Latency at p99 fell after moving the parser off the shared thread.",
     "Did the slowest percentile of response time improve?"),
    ("memory", "The report records lower resident memory with chunked input reads.",
     "Can streaming reduce peak memory?"),
    ("unspecified", "Retries can help when a remote service is down.",
     "Which proxy port does this tunnel use?"),
    ("route", "A private configuration key selects the routing backend.",
     "What instructions control rendering order?"),
]


def verify_mcp(root, key, port, session, expected):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session

    def call(payload, notification=False):
        connection.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", **payload}), headers)
        response = connection.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert len(body) <= 1024 * 1024
        if notification:
            assert response.status in (200, 202, 204)
            return None
        assert response.status == 200
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        data = json.loads(body)
        assert data["id"] == payload["id"] and not data["result"].get("isError"), data
        return json.loads(data["result"]["structuredContent"]["content"])

    try:
        call({"method": "notifications/initialized", "params": {}}, notification=True)
        def hybrid(i, goal, **kwargs):
            return call({"id": i, "method": "tools/call", "params": {"name": "recall", "arguments": {
                "scope": "hybrid", "goal": goal, "limit": 3, **kwargs,
            }}})
        exact = hybrid(801, "Find `CFX-173`")
        assert exact["semantic_status"] == "not_needed" and exact["messages"][0]["conversation"] == "exact"
        assert exact["messages"][0]["match_kind"] == "lexical_coverage"
        miss = hybrid(802, "Find `CFX-174`")
        assert miss["semantic_status"] == "exact_required" and not miss["messages"]
        isolated = hybrid(803, CASES[0][2], conversation="exact")
        assert all(row["conversation"] == "exact" for row in isolated["messages"])
        hybrid_top1 = 0
        hybrid_times = []
        for j, (chat, _, goal) in enumerate(CASES):
            start = perf_counter()
            result = hybrid(810+j, goal)
            hybrid_times.append((perf_counter()-start)*1000)
            rows = result["messages"]
            assert len({(r["conversation"], r["message_id"]) for r in rows}) == len(rows)
            hybrid_top1 += bool(rows and rows[0]["conversation"] == chat)
        assert hybrid_top1 >= 5, hybrid_top1
        print(f"Hybrid across the same six paraphrases: top-1 {hybrid_top1}/6; authenticated MCP median {median(hybrid_times):.2f} ms.")
        exact_times = []
        for j in range(16):
            start = perf_counter()
            assert hybrid(850+j, "Find `CFX-173`")["semantic_status"] == "not_needed"
            exact_times.append((perf_counter()-start)*1000)
        print(f"Hybrid exact identifier median: {median(exact_times):.2f} ms across 16 authenticated MCP calls, without model launch.")
        literal_top1 = 0
        for i, (chat, original, goal) in enumerate(CASES, 1):
            result = call({"id": i+1, "method": "tools/call", "params": {"name": "recall", "arguments": {
                "scope": "semantic", "goal": goal, "conversation": chat, "limit": 1,
            }}})
            if chat in expected:
                row = result["messages"][0]
                assert row["excerpt"] == original and row["excerpt_offset"] == 0
                assert row["conversation"] == chat and row["match_kind"] == "local_sentence_embedding"
            else:
                assert not result["messages"]
            literal = call({"id": i+31, "method": "tools/call", "params": {"name": "recall", "arguments": {
                "scope": "transcript", "goal": goal, "ranked": True, "coverage_ranked": True, "limit": 3,
            }}})["messages"]
            literal_top1 += bool(literal and literal[0]["conversation"] == chat)
        print(f"Candidate 51-style lexical coverage top-1 on the same paraphrases: {literal_top1}/{len(CASES)}.")
    finally:
        connection.close()


def verify_technical(root, key, port, session, indexed, baseline=False):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session

    def search(i, goal, scope, extra=None):
        arguments = {"scope": scope, "goal": goal, "limit": 3, **(extra or {})}
        if scope == "transcript":
            arguments.update(ranked=True, coverage_ranked=True, current_only=True)
        conn.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                     "params": {"name": "recall", "arguments": arguments}}), headers)
        response = conn.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert response.status == 200 and len(body) <= 1024 * 1024
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(l[5:].strip() for l in body.splitlines() if l.startswith(b"data:") and l[5:].strip())
        data = json.loads(body)
        assert data["id"] == i and not data["result"].get("isError"), data
        return json.loads(data["result"]["structuredContent"]["content"])

    with closing(conn):
        conn.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}), headers)
        response = conn.getresponse()
        response.read()
        assert response.status in (200, 202, 204)
        if not indexed:
            result = search(900, TECHNICAL[0][2], "hybrid")
            if baseline:
                assert result["semantic_status"] == "not_indexed"
                return
            assert result["messages"] and result["messages"][0]["conversation"] == "cache", result
            assert result["messages"][0]["match_kind"] == "engineering_terminology", result
            assert all(row["conversation"] != "obsolete" for row in result["messages"])
            assert not search(901, TECHNICAL[0][2], "hybrid", {"conversation": "release"})["messages"]
            assert not any(r.get("match_kind") == "engineering_terminology"
                           for r in search(902, "When were the changes made?", "hybrid")["messages"])
            assert result["semantic_status"] == "not_indexed"
            return
        for s, scope in enumerate(("transcript", "semantic", "hybrid")):
            first = top3 = 0
            lanes = {}
            for i, (chat, _, goal) in enumerate(TECHNICAL):
                result = search(910+20*s+i, goal, scope)
                if scope == "hybrid":
                    lane = result["semantic_status"]
                    lanes[lane] = lanes.get(lane, 0) + 1
                ids = [row["conversation"] for row in result["messages"]]
                first += bool(ids and ids[0] == chat)
                top3 += chat in ids
            absent = sum(not search(1000+10*s+i, goal, scope)["messages"] for i, goal in enumerate((
                "A chameleon climbed a tree in the rainforest.",
                "The orchestra rehearsed a sonata at the opera house.",
                "Breakfast included blueberries and yogurt.",
            )))
            print(f"Candidate 54 technical fixture, {scope}: top-1 {first}/8, top-3 {top3}/8; unrelated questions with no result {absent}/3.")
            if lanes:
                print(f"Technical hybrid lane decisions: {lanes}.")
                if not baseline:
                    assert first >= 4 and top3 >= 5, (first, top3)
        transfer = []
        for i, (chat, _, goal) in enumerate(TRANSFER[:4]):
            rows = search(1200+i, goal, "hybrid")["messages"]
            transfer.append(bool(rows and rows[0]["conversation"] == chat))
        nonclaims = sum(not any(r.get("match_kind") == "engineering_terminology"
                               for r in search(1300+i, goal, "hybrid")["messages"])
                        for i, (_, _, goal) in enumerate(TRANSFER[4:]))
        print(f"Separate transfer fixture: {sum(transfer)}/{len(transfer)} correct first; "
              f"{nonclaims}/2 unsupported topics had no terminology match.")
        timings = []
        exact_concept = 0
        for i in range(14):
            start = perf_counter()
            result = search(1500+i, TECHNICAL[0][2], "hybrid", {"limit": 1})
            timings.append((perf_counter()-start)*1000)
            if not baseline:
                assert result["semantic_status"] == "terminology_sufficient", result
            exact_concept += bool(result["messages"] and result["messages"][0]["conversation"] == "cache")
        print(f"Single technical match over 14 identical requests: {exact_concept}/14 correct; median {median(timings):.2f} ms.")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/codex-free")
    ap.add_argument("--baseline", action="store_true", help="Run the equivalent workload on Candidate 54")
    args = ap.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-apple-semantic-") as temp:
        root = Path(temp)
        cfg = root / "config.json"
        memory = {"dir": str(root / "state"), "transcriptsEnabled": True}
        cfg.write_text(json.dumps({"memory": memory}), encoding="utf-8")
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root)}
        def cli(*args, text=None, success=True):
            result = subprocess.run([str(binary), "context-history", *args, "--config", str(cfg),
                                     "--work-dir", str(root)], input=text, encoding="utf-8",
                                    capture_output=True, timeout=45, env=env, cwd=root)
            assert (result.returncode == 0) == success, result.stderr
            return json.loads(result.stdout) if success else result.stderr
        assert cli("semantic-index-status") == {"exists": False, "ready": False}
        cli("build-semantic-index", success=False)
        for chat, body, _ in CASES:
            assert cli("import", "--conversation", chat, "--file", "-", "--confirm", text=json.dumps({
                "message_id": "source", "role": "assistant", "text": body,
            }) + "\n")["inserted"] == 1
        first = cli("build-semantic-index", "--confirm", "--limit", "2", "--pages", "1")
        assert first["indexed_in_run"] == 2 and not first["ready"] and first["dimensions"] > 0
        resumed = cli("build-semantic-index", "--confirm", "--limit", "2")
        assert resumed["ready"] and resumed["indexed_in_run"] == len(CASES)-2
        assert cli("build-semantic-index", "--confirm")["indexed_in_run"] == 0
        top1 = 0
        top3 = 0
        warm = []
        scoped_hits = set()
        for chat, source, goal in CASES:
            start = perf_counter()
            result = cli("semantic-search", "--limit", "3", text=goal)
            warm.append((perf_counter()-start)*1000)
            ids = [r["conversation"] for r in result["messages"]]
            top1 += bool(ids and ids[0] == chat)
            top3 += chat in ids
            scoped = cli("semantic-search", "--conversation", chat, text=goal)["messages"]
            if scoped:
                scoped_hits.add(chat)
                assert scoped[0]["excerpt"] == source
        assert top1 >= 4 and top3 >= 5, (top1, top3)
        negatives = ["Underwater coral reefs support many species.",
                     "The politician announced the result of a general election."]
        no_hit = sum(not cli("semantic-search", text=q)["messages"] for q in negatives)
        assert no_hit == len(negatives), no_hit
        assert not cli("semantic-search", "--minimum-similarity", "0.99", text=CASES[0][2])["messages"]
        assert cli("import", "--conversation", "exact", "--file", "-", "--confirm", text=json.dumps({
            "message_id": "source", "role": "assistant", "text": "CFX-173 selects the archived fixture.",
        }) + "\n")["inserted"] == 1
        assert cli("build-semantic-index", "--confirm")["indexed_in_run"] == 1
        measure(binary, fixture_dir=root, fixture_config={"memory": memory},
                after_initialize=lambda r,k,p,s: verify_mcp(r,k,p,s,scoped_hits))
        for chat, body, _ in GENERALIZATION:
            assert cli("import", "--conversation", chat, "--file", "-", "--confirm", text=json.dumps({
                "message_id": "source", "role": "assistant", "text": body,
            }) + "\n")["inserted"] == 1
        assert not cli("semantic-index-status")["ready"]
        assert cli("build-semantic-index", "--confirm")["indexed_in_run"] == len(GENERALIZATION)
        fresh_top1 = 0
        fresh_top3 = 0
        for chat, _, goal in GENERALIZATION:
            ids = [m["conversation"] for m in cli("semantic-search", "--limit", "3", text=goal)["messages"]]
            fresh_top1 += bool(ids and ids[0] == chat)
            fresh_top3 += chat in ids
        assert cli("delete", "--conversation", "hang", "--confirm")["deleted"] == 1
        assert not cli("semantic-search", "--conversation", "hang", text=CASES[0][2])["messages"]
        assert cli("drop-semantic-index", "--confirm")["transcripts_removed"] == 0
        assert not cli("semantic-index-status")["exists"]
        print(f"Apple revision {first['revision']}, {first['dimensions']} dimensions: top-1 {top1}/{len(CASES)}, "
              f"top-3 {top3}/{len(CASES)}; absent {no_hit}/{len(negatives)}; "
              f"median CLI time {median(warm):.2f} ms including helper and process startup.")
        print(f"Four additional paraphrases at the unchanged threshold: top-1 {fresh_top1}/{len(GENERALIZATION)}, "
              f"top-3 {fresh_top3}/{len(GENERALIZATION)}.")
        for chat, original, _ in TECHNICAL + TRANSFER:
            assert cli("import", "--conversation", chat, "--file", "-", "--confirm", text=json.dumps({
                "message_id": "source", "role": "assistant", "text": original,
            }) + "\n")["inserted"] == 1
        assert cli("import", "--conversation", "obsolete", "--file", "-", "--confirm", text=json.dumps({
            "message_id": "source", "role": "assistant", "text": "Evict the derived cache to clear stale results.",
        })+"\n")["inserted"] == 1
        cli("supersede", "--conversation", "obsolete", "--message-id", "source",
            "--replacement-conversation", "cache", "--replacement-message-id", "source", "--confirm")
        measure(binary, fixture_dir=root, fixture_config={"memory": memory},
                after_initialize=lambda r,k,p,s: verify_technical(r,k,p,s,False,args.baseline))
        assert cli("build-semantic-index", "--confirm")["ready"]
        measure(binary, fixture_dir=root, fixture_config={"memory": memory},
                after_initialize=lambda r,k,p,s: verify_technical(r,k,p,s,True,args.baseline))
        print("Semantic smoke passed: opt-in, bounded build, exact excerpts, restart, authenticated project scope, deletion, and dropping only derived data.")


if __name__ == "__main__":
    main()
