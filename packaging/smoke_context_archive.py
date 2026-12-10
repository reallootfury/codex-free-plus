#!/usr/bin/env python3
"""Verify explicitly archived project notes across two authenticated processes.

Uses only a temporary synthetic repository, credentials and HOME.
"""
import argparse
import hashlib
import http.client
import json
from pathlib import Path
import tempfile
from bench_cold_start import measure


def exercise(port, key, session, restore):
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    request_id = 2

    def rpc(method, params, notification=False):
        nonlocal request_id
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = request_id
            request_id += 1
        conn.request("POST", "/mcp", json.dumps(request), headers)
        response = conn.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert len(body) <= 1024 * 1024
        if notification:
            assert response.status in (200, 202, 204), (response.status, body)
            return None
        assert response.status == 200, (response.status, body)
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        payload = json.loads(body)
        assert payload.get("id") == request["id"] and "result" in payload, payload
        return payload["result"]

    def call(name, args):
        result = rpc("tools/call", {"name": name, "arguments": args})
        assert not result.get("isError", False), result
        text = "\n".join(c.get("text", "") for c in result["content"] if c.get("type") == "text")
        if name == "recall" and "output_tokens" in args:
            mirror = result["structuredContent"]
            assert mirror["content"] == text
            assert len(json.dumps(mirror, ensure_ascii=False, separators=(",", ":")).encode()) <= args["output_tokens"] * 4
        return text

    try:
        rpc("notifications/initialized", {}, notification=True)
        tools = {t["name"]: t for t in rpc("tools/list", {})["tools"]}
        assert "scope" in tools["remember"]["inputSchema"]["properties"]
        assert "scope" in tools["recall"]["inputSchema"]["properties"]
        assert "notes" in tools["remember"]["inputSchema"]["properties"]
        assert "keys" in tools["recall"]["inputSchema"]["properties"]
        assert "handoff" in tools["remember"]["inputSchema"]["properties"]
        assert "after_key" in tools["recall"]["inputSchema"]["properties"]
        assert "expected_id" in tools["remember"]["inputSchema"]["properties"]
        assert "include_evidence" in tools["recall"]["inputSchema"]["properties"]
        assert "snapshot_evidence" in tools["remember"]["inputSchema"]["properties"]
        assert "queries" in tools["recall"]["inputSchema"]["properties"]
        assert "build_index" in tools["remember"]["inputSchema"]["properties"]
        assert "summary_only" in tools["recall"]["inputSchema"]["properties"]
        assert "status" in tools["recall"]["inputSchema"]["properties"]["scope"]["enum"]
        assert "context" in tools["recall"]["inputSchema"]["properties"]["scope"]["enum"]
        marker = "persistent_fixture_31"
        checkpoint = "continuation_fixture_33: next verify renderer"
        frozen = ("original evidence 🚀 é \"quote\" \\ \n \x01 " * 48)
        if not restore:
            assert "Archived" in call("remember", {"scope": "archive", "key": "archive-check", "value": marker})
            assert "Archived 2 notes atomically" in call("remember", {"scope": "archive", "notes": [
                {"key": "batch-one", "value": marker + "_one"},
                {"key": "batch-two", "value": marker + "_two"},
            ]})
            assert marker not in call("recall", {})
            assert "Saved project handoff" in call("remember", {"handoff": checkpoint, "archive_keys": ["archive-check"], "expected_revision": "none"})
            assert checkpoint in call("recall", {})
            first = json.loads(call("remember", {"scope": "checkpoints", "task": "renderer", "expected_id": 0,
                "handoff": "named original milestone", "archive_keys": ["batch-one"],
                "notes": [{"key": "batch-one", "value": marker + "_one"}]}))
            second = json.loads(call("remember", {"scope": "checkpoints", "task": "renderer", "expected_id": first["id"],
                "handoff": "named latest milestone", "archive_keys": ["batch-one"]}))
            assert second["id"] > first["id"]
            assert "Remembered 2 working notes atomically" in call("remember", {"scope": "working", "notes": [
                {"key": "working-a", "value": "working fixture A"}, {"key": "working-b", "value": "working fixture B"}]})
            saved = json.loads(call("remember", {"scope": "checkpoints", "task": "snapshot-task", "expected_id": 0,
                "handoff": "frozen checkpoint body", "snapshot_evidence": True, "archive_keys": ["frozen-evidence"],
                "notes": [{"key": "frozen-evidence", "value": frozen}]}))
            assert saved["snapshot_evidence"] is True
            assert "Archived" in call("remember", {"scope": "archive", "key": "frozen-evidence", "value": "current replacement evidence"})
            long_summary = json.loads(call("remember", {"scope": "checkpoints", "task": "summary-fixture", "expected_id": 0,
                "handoff": frozen}))
            json.loads(call("remember", {"scope": "checkpoints", "task": "summary-fixture", "expected_id": long_summary["id"],
                "handoff": "new summary without old evidence"}))
            assert json.loads(call("remember", {"scope": "checkpoints", "build_index": True}))["index_ready"]
        else:
            assert marker not in call("recall", {})
            brief = call("get_agent_brief", {})
            assert checkpoint in brief and marker in brief
            assert marker + "_one" not in brief and marker + "_two" not in brief
            assert "Named task checkpoints" in brief and '"task":"renderer"' in brief
            assert "named original milestone" not in brief and "named latest milestone" not in brief
            assert "working fixture A" in brief and "working fixture B" in brief
            stats = json.loads(call("recall", {"scope": "status"}))
            assert stats["archive"]["history_index"] == "ready"
            assert stats["archive"]["tasks"] == 3 and stats["archive"]["revisions"] == 5
            assert stats["working"]["recoverable_notes"] == 2
            historical_match = json.loads(call("recall", {"scope": "checkpoints", "terms": ["original evidence"], "limit": 1}))
            old_summary = historical_match["matches"][0]
            assert old_summary["task"] == "summary-fixture"
            goal = {"goal": 'Find "original evidence" in summary-fixture', "include_history": True, "keys_only": True}
            goal_page = json.loads(call("recall", {"scope": "context", **goal}))
            assert "original evidence" in goal_page["search_terms"]
            assert any(row["id"] == old_summary["id"] for row in goal_page["history_matches"])
            second_query = {"terms": ["snapshot-task"], "keys_only": True}
            batch = json.loads(call("recall", {"scope": "context", "queries": [goal, second_query]}))
            assert batch["pages"][0] == goal_page
            assert batch["pages"][1] == json.loads(call("recall", {"scope": "context", **second_query}))
            summary_args = {"scope": "checkpoints", "task": "summary-fixture", "checkpoint_id": old_summary["id"],
                            "summary_only": True, "value_offset": 0, "output_tokens": 128}
            recovered_summary = bytearray()
            for _ in range(128):
                chunk = json.loads(call("recall", summary_args))
                assert chunk["value_offset"] == len(recovered_summary)
                assert chunk["value_sha256"] == hashlib.sha256(frozen.encode()).hexdigest()
                recovered_summary.extend(chunk["value"].encode())
                if chunk["next_value_offset"] is None:
                    break
                assert chunk["next_value_offset"] == len(recovered_summary)
                summary_args.update(value_offset=chunk["next_value_offset"], value_sha256=chunk["value_sha256"])
            else:
                raise AssertionError("summary chunk cursor did not terminate")
            assert recovered_summary.decode() == frozen
            assert json.loads(call("remember", {"scope": "checkpoints", "drop_index": True}))["index_removed"]
            assert json.loads(call("recall", {"scope": "checkpoints", "terms": ["original evidence"], "limit": 1})) == historical_match
            assert json.loads(call("recall", {"scope": "status"}))["archive"]["history_index"] == "absent"
            assert json.loads(call("remember", {"scope": "checkpoints", "build_index": True}))["index_ready"]
            relevance = json.loads(call("recall", {"scope": "context", "terms": ["snapshot-task", "frozen-evidence"]}))
            assert relevance["task_matches"][0]["task"] == "snapshot-task"
            assert "summary" not in relevance["task_matches"][0]
            assert relevance["archive"]["notes"][0]["value"] == "current replacement evidence"
            revision = relevance["task_matches"][0]["id"]
            historical = json.loads(call("recall", {"scope": "checkpoints", "task": "snapshot-task", "checkpoint_id": revision, "include_evidence": True}))
            assert historical["linked_evidence_mode"] == "frozen"
            assert historical["linked_evidence"]["notes"][0]["value"] == frozen
            chunk_args = {"scope": "checkpoints", "task": "snapshot-task", "checkpoint_id": revision,
                          "evidence_key": "frozen-evidence", "value_offset": 0, "output_tokens": 128}
            recovered = bytearray()
            for _ in range(128):
                chunk = json.loads(call("recall", chunk_args))
                assert chunk["value_offset"] == len(recovered)
                assert chunk["value_sha256"] == hashlib.sha256(frozen.encode()).hexdigest()
                recovered.extend(chunk["value"].encode())
                next_offset = chunk["next_value_offset"]
                if next_offset is None:
                    break
                assert next_offset == len(recovered)
                chunk_args.update(value_offset=next_offset, value_sha256=chunk["value_sha256"])
            else:
                raise AssertionError("frozen chunk cursor did not terminate")
            assert recovered.decode() == frozen
            queries = [
                {"task": "summary-fixture", "checkpoint_id": old_summary["id"], "summary_only": True, "value_offset": 0},
                {"task": "snapshot-task", "checkpoint_id": revision, "evidence_key": "frozen-evidence", "value_offset": 0},
            ]
            recovered_batch = {"summary-fixture": bytearray(), "frozen-evidence": bytearray()}
            for _ in range(128):
                pages = json.loads(call("recall", {"scope": "checkpoints", "queries": queries, "output_tokens": 256}))["pages"]
                assert len(pages) == len(queries)
                next_queries = []
                for query, page in zip(queries, pages):
                    target = recovered_batch[page["key"]]
                    assert page["checkpoint_id"] == query["checkpoint_id"]
                    assert page["value_offset"] == len(target)
                    assert page["value_sha256"] == hashlib.sha256(frozen.encode()).hexdigest()
                    target.extend(page["value"].encode())
                    if page["next_value_offset"] is not None:
                        assert page["next_value_offset"] == len(target)
                        next_queries.append(dict(query, value_offset=page["next_value_offset"], value_sha256=page["value_sha256"]))
                if not next_queries:
                    break
                queries = next_queries
            else:
                raise AssertionError("checkpoint batch cursor did not terminate")
            assert all(value.decode() == frozen for value in recovered_batch.values())
            archive_chunks = json.loads(call("recall", {"scope": "archive", "queries": [
                {"key": "batch-one", "value_offset": 0}, {"key": "frozen-evidence", "value_offset": 0}], "output_tokens": 256}))["pages"]
            assert [page["value"] for page in archive_chunks] == [marker + "_one", "current replacement evidence"]
            assert all(page["next_value_offset"] is None for page in archive_chunks)
            batches = json.loads(call("recall", {"scope": "archive", "queries": [
                {"terms": ["frozen-evidence"], "limit": 1},
                {"key": "batch-one", "keys_only": True}]}))
            assert batches["pages"][0]["notes"][0]["value"] == "current replacement evidence"
            assert batches["pages"][1]["notes"][0]["key"] == "batch-one"
            assert "Removed" in call("remember", {"scope": "archive", "key": "frozen-evidence", "value": ""})
            gone = json.loads(call("recall", {"scope": "checkpoints", "task": "snapshot-task", "checkpoint_id": revision, "include_evidence": True}))
            assert gone["linked_evidence_mode"] == "frozen" and gone["linked_evidence"]["notes"] == []
            assert json.loads(call("remember", {"scope": "checkpoints", "task": "snapshot-task", "expected_id": revision, "delete_task": True}))["deleted_revisions"] == 1
            named = json.loads(call("recall", {"scope": "checkpoints", "task": "renderer", "include_evidence": True}))
            latest = named["checkpoints"][0]
            assert latest["summary"] == "named latest milestone"
            assert named["linked_evidence"]["notes"][0]["value"] == marker + "_one"
            older = json.loads(call("recall", {"scope": "checkpoints", "task": "renderer", "before_id": named["next_before_id"]}))
            assert older["checkpoints"][0]["summary"] == "named original milestone"
            assert older["next_before_id"] is None
            assert json.loads(call("remember", {"scope": "checkpoints", "task": "renderer", "expected_id": latest["id"], "delete_task": True}))["deleted_revisions"] == 2
            assert json.loads(call("recall", {"scope": "checkpoints", "task": "renderer"}))["checkpoints"] == []
            assert checkpoint in call("recall", {})
            assert checkpoint not in call("recall", {"keys_only": True})
            v = json.loads(call("recall", {"scope": "archive", "key": "archive-check"}))
            assert v["notes"][0]["key"] == "archive-check" and v["notes"][0]["value"] == marker
            batch = json.loads(call("recall", {"scope": "archive", "keys": ["batch-two", "missing", "batch-one", "batch-two"]}))
            assert [(n["key"], n["value"]) for n in batch["notes"]] == [
                ("batch-one", marker + "_one"), ("batch-two", marker + "_two")]
            assert batch["next_offset"] is None
            ranked = json.loads(call("recall", {"scope": "archive", "terms": ["batch-one", "archive-check"], "limit": 2}))
            assert {n["key"] for n in ranked["notes"]} == {"archive-check", "batch-one"}
            cursor = json.loads(call("recall", {"scope": "archive", "after_key": "", "limit": 1}))
            assert cursor["notes"][0]["key"] == "archive-check"
            assert cursor["next_after_key"] == "archive-check"
            cursor = json.loads(call("recall", {"scope": "archive", "after_key": cursor["next_after_key"], "limit": 2}))
            assert [n["key"] for n in cursor["notes"]] == ["batch-one", "batch-two"]
            assert cursor["next_after_key"] is None
            assert "Removed" in call("remember", {"scope": "archive", "key": "archive-check", "value": ""})
            assert json.loads(call("recall", {"scope": "archive", "key": "archive-check"}))["notes"] == []
            assert "Cleared project handoff" in call("remember", {"handoff": ""})
            brief = call("get_agent_brief", {})
            assert checkpoint not in brief and marker not in brief
    finally:
        conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/codex-free")
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-archive-restart-") as tmp:
        measure(binary, fixture_dir=tmp, after_initialize=lambda root, key, port, session: exercise(port, key, session, False))
        measure(binary, fixture_dir=tmp, after_initialize=lambda root, key, port, session: exercise(port, key, session, True))
    print("Authenticated archive smoke: restart, historical index and scan parity, capacity status, lossless individual/batched summaries and evidence, relevance search, batch queries, working batch, deletion and isolation passed")
