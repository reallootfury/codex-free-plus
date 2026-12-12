#!/usr/bin/env python3
"""Evaluate real MCP recall on labeled, synthetic engineering conversations.

This creates and removes a fresh project and archive. It uses local loopback
only. The optional BGE path must already contain an installed local model.
Timings are per warm MCP call. Context sizes describe returned tool data,
without estimating model tokens or claiming host-side prompt injection.
"""
import argparse
import csv
from dataclasses import dataclass
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from time import perf_counter_ns

from bench_cold_start import measure

FIXTURE = Path(__file__).with_name("fixtures") / "engineering_recall.txt"
LIMIT = 5
MAX_RESPONSE = 1024 * 1024
EXACT_ABSENCES = {f"neg-{number:02}" for number in range(1, 7)}


@dataclass(frozen=True)
class Case:
    id: str
    category: str
    question: str
    answer: str
    stale: str

    @property
    def gold(self):
        return (self.id, "answer:0") if self.answer else None


def load_fixture():
    payload = FIXTURE.read_bytes()
    rows = [Case(**row) for row in csv.DictReader(payload.decode("utf-8").splitlines(), delimiter="|")]
    if len({row.id for row in rows}) != len(rows) or sum(row.gold is not None for row in rows) < 100:
        raise ValueError("The engineering fixture needs 100 independently labeled positives and unique IDs")
    return rows, hashlib.sha256(payload).hexdigest()


def conversation(source, key, role, text):
    return {"id": source, "current_node": key, "mapping": {
        key: {"parent": None, "message": {
            "author": {"role": role}, "content": {"content_type": "text", "parts": [text]},
        }},
    }}


def fixture_archive(cases):
    stale = [conversation(f"superseded-{case.id}", "stale", "assistant", case.stale)
             for case in cases if case.stale]
    answers = []
    distractors = []
    for case in cases:
        if not case.gold:
            continue
        body = case.answer
        if case.category == "buried_evidence":
            prefix = "Run diagnostics recorded the pipeline startup and reviewed routine event markers. "
            suffix = "The remaining fixture entries describe the test setup and review process. "
            body = f"{prefix * 80}\n{body}\n{suffix * 24}"
        answers.append(conversation(case.id, "answer", "assistant", body))
        if case.category == "exact_identifier":
            # Full-text substring lookups may see these prefix collisions.
            distractor = re.sub(r"\b[A-Za-z]+(?:-[A-Za-z]+)*-\d+\b",
                                lambda hit: hit[0] + "9x", case.answer)
            distractors.append(conversation(f"collision-{case.id}", "near", "assistant", distractor))
        if case.id.endswith("-01") and case.category != "exact_identifier":
            distractors.append(conversation(f"question-{case.id}", "echo", "user", case.question))
    return stale + answers + distractors


def percentiles(values):
    ordered = sorted(values)
    return {f"p{p}": round(ordered[(len(ordered) * p + 99) // 100 - 1], 4) for p in (50, 95, 99)}


def summarize(rows):
    positives = [row for row in rows if row["positive"]]
    negatives = [row for row in rows if not row["positive"]]
    stale_cases = [row for row in rows if row["has_superseded_answer"]]
    hits = sum(row["rank"] > 0 for row in positives)
    top1 = sum(row["rank"] == 1 for row in positives)
    evidence_hits = sum(row["excerpt_has_answer"] for row in positives)
    stale = sum(row["stale_returned"] for row in rows)
    return {
        "questions": len(rows),
        "positive_questions": len(positives),
        "top1_hits": top1,
        "top5_hits": hits,
        "recall_at_1": round(top1 / len(positives), 4) if positives else None,
        "recall_at_5": round(hits / len(positives), 4) if positives else None,
        "mrr_at_5": round(sum(1 / row["rank"] for row in positives if row["rank"]) /
                          len(positives), 4) if positives else None,
        "complete_excerpt_hits": evidence_hits,
        "negative_questions": len(negatives),
        "negative_empty": sum(row["candidates"] == 0 for row in negatives),
        "superseded_answer_questions": len(stale_cases),
        "superseded_answer_queries_with_stale": sum(row["stale_returned"] for row in stale_cases),
        "queries_with_any_stale": stale,
        "stale_query_rate": round(stale / len(rows), 4),
        "queries_with_stale_top1": sum(row["stale_top1"] for row in rows),
        "latency_ms": percentiles([row["latency_ms"] for row in rows]),
        "returned_context_bytes": percentiles([row["context_bytes"] for row in rows]),
        "returned_excerpt_bytes": percentiles([row["excerpt_bytes"] for row in rows]),
    }


def evaluate(port, key, session, cases, modes, details, check_invariants=False, repeated=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
    headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    serial = 0

    def call(method, params, notification=False):
        nonlocal serial
        serial += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = serial
        conn.request("POST", "/mcp", json.dumps(request), headers)
        response = conn.getresponse()
        data = response.read(MAX_RESPONSE + 1)
        assert len(data) <= MAX_RESPONSE, "Fixture response exceeded its transport limit"
        if notification:
            assert response.status in (200, 202, 204), response.status
            return None
        assert response.status == 200, response.status
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            # Streamable HTTP may send an empty priming SSE event before JSON.
            data = next(line[5:].strip() for line in data.splitlines()
                        if line.startswith(b"data:") and line[5:].strip())
        envelope = json.loads(data)
        assert envelope["id"] == serial and not envelope["result"].get("isError"), envelope
        return envelope["result"]["structuredContent"]["content"]

    def search(mode, goal, **filters):
        args = {"scope": mode, "goal": goal, "limit": LIMIT, **filters}
        if mode == "transcript":
            args.update(ranked=True, coverage_ranked=True, current_only=True, keys_only=False)
        payload = call("tools/call", {"name": "recall", "arguments": args})
        return json.loads(payload)["messages"], len(payload.encode("utf-8"))

    stale_ids = {(f"superseded-{case.id}", "stale:0") for case in cases if case.stale}
    categories = sorted({case.category for case in cases})
    output = {}
    try:
        call("notifications/initialized", {}, notification=True)
        for mode in modes:
            if repeated:
                case, count = repeated
                first = search(mode, case.question)
                durations = []
                for _ in range(count):
                    started = perf_counter_ns()
                    page = search(mode, case.question)
                    durations.append((perf_counter_ns() - started) / 1_000_000)
                    assert page == first, (mode, case.id, "repeated query changed its result")
                output[mode] = {"case": case.id, "queries": count, "latency_ms": percentiles(durations),
                                "returned_context_bytes": first[1]}
                continue
            search(mode, cases[0].question)
            rows = []
            for case in cases:
                started = perf_counter_ns()
                found, size = search(mode, case.question)
                elapsed = (perf_counter_ns() - started) / 1_000_000
                identities = [(item["conversation"], item["message_id"]) for item in found]
                if check_invariants:
                    assert not stale_ids.intersection(identities), (mode, case.id, "superseded source returned")
                    if mode != "semantic" and case.category == "exact_identifier":
                        assert identities == [case.gold], (mode, case.id, "exact identifier lost or mixed")
                    if mode != "semantic" and case.id in EXACT_ABSENCES:
                        assert not identities, (mode, case.id, "unrecorded exact identifier returned a match")
                rows.append({
                    "id": case.id,
                    "category": case.category,
                    "positive": case.gold is not None,
                    "has_superseded_answer": bool(case.stale),
                    "rank": identities.index(case.gold) + 1 if case.gold in identities else 0,
                    "excerpt_has_answer": bool(case.answer and any(
                        identity == case.gold and case.answer in item.get("excerpt", "")
                        for identity, item in zip(identities, found)
                    )),
                    "stale_returned": any(identity in stale_ids for identity in identities),
                    "stale_top1": bool(identities and identities[0] in stale_ids),
                    "candidates": len(identities),
                    "latency_ms": elapsed,
                    "context_bytes": size,
                    "excerpt_bytes": sum(len(item.get("excerpt", "").encode("utf-8")) for item in found),
                    **({"returned_ids": identities} if details else {}),
                })
            if check_invariants and mode != "semantic":
                scoped, _ = search(mode, cases[0].question, conversation=cases[0].id)
                assert [(row["conversation"], row["message_id"]) for row in scoped] == [cases[0].gold]
                foreign, _ = search(mode, cases[0].question, conversation=cases[1].id)
                assert not foreign, (mode, "exact evidence crossed the conversation boundary")
            output[mode] = {
                "overall": summarize(rows),
                "by_category": {tag: summarize([row for row in rows if row["category"] == tag])
                                for tag in categories},
                **({"cases": rows} if details else {}),
            }
    finally:
        conn.close()
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/codex-free"))
    parser.add_argument("--mode", choices=("transcript", "hybrid", "semantic"), action="append",
                        help="Repeat to select retrieval modes; defaults to lexical and hybrid.")
    parser.add_argument("--bge-home", type=Path, help="Optional existing local BGE installation.")
    parser.add_argument("--details", action="store_true", help="Include one result per synthetic question.")
    parser.add_argument("--check-invariants", action="store_true",
                        help="Fail on stale evidence, exact-anchor violations or cross-conversation leakage.")
    parser.add_argument("--repeat-query", nargs=2, metavar=("CASE_ID", "COUNT"),
                        help="Benchmark an exact repeated query instead of scoring the corpus.")
    args = parser.parse_args()
    modes = list(dict.fromkeys(args.mode or ("transcript", "hybrid")))
    if "semantic" in modes and args.bge_home is None:
        parser.error("--mode semantic requires an existing --bge-home")
    binary = args.binary.resolve(strict=True)
    cases, fixture_hash = load_fixture()
    repeated = None
    if args.repeat_query:
        case_id, count = args.repeat_query
        case = next((case for case in cases if case.id == case_id and case.gold), None)
        if case is None or not count.isdecimal() or not 1 <= int(count) <= 1024 or args.check_invariants:
            parser.error("--repeat-query requires a known positive case, count 1..1024, and no invariant gate")
        repeated = (case, int(count))
    corpus = fixture_archive(cases)
    with tempfile.TemporaryDirectory(prefix="cfplus-engineering-recall-") as directory:
        root = Path(directory)
        config = root / "config.json"
        memory = {"dir": str(root / "state"), "transcriptsEnabled": True}
        config.write_text(json.dumps({"memory": memory}), encoding="utf-8")
        env = {key: os.environ[key] for key in ("PATH", "SystemRoot", "WINDIR") if key in os.environ}
        env.update({key: directory for key in ("HOME", "USERPROFILE", "CODEX_HOME", "TMPDIR", "TMP", "TEMP")})
        if args.bge_home:
            env["CODEX_FREE_BGE_HOME"] = str(args.bge_home.resolve(strict=True))

        def cli(*parts):
            result = subprocess.run(
                [str(binary), "context-history", *parts, "--config", str(config), "--work-dir", directory],
                env=env, cwd=root, capture_output=True, text=True, encoding="utf-8", check=True, timeout=60,
            )
            return json.loads(result.stdout)

        archive = root / "synthetic-export.json"
        archive.write_text(json.dumps(corpus, ensure_ascii=False), encoding="utf-8")
        receipt = cli("import-export", "--all", "--file", str(archive), "--confirm")
        assert receipt["inserted"] == len(corpus), receipt
        for case in cases:
            if case.stale:
                receipt = cli("supersede", "--conversation", f"superseded-{case.id}", "--message-id", "stale:0",
                              "--replacement-conversation", case.id, "--replacement-message-id", "answer:0", "--confirm")
                assert receipt["changed"], receipt
        model = None
        if args.bge_home:
            state = cli("build-semantic-index", "--confirm", "--limit", "16", "--pages", "32")
            assert state["ready"] and state["model"] == "bge-small-en-v1.5-onnx-int8", state
            model = state["model"]
        results = {}

        def run_queries(_root, key, port, session):
            results.update(evaluate(port, key, session, cases, modes, args.details, args.check_invariants, repeated))

        measure(binary, after_initialize=run_queries, fixture_dir=root, fixture_config={"memory": memory},
                bge_home=args.bge_home)
        print(json.dumps({"fixture_sha256": fixture_hash, "corpus_conversations": len(corpus),
                          "invariants_checked": args.check_invariants,
                          "semantic_model": model, "modes": results}, sort_keys=True))


if __name__ == "__main__":
    main()
