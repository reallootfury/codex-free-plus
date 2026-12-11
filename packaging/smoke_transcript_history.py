#!/usr/bin/env python3
"""Synthetic, opt-in CLI import and authenticated MCP restart verification."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import subprocess
import tempfile
from bench_cold_start import measure


def exercise(binary, root, key, port, session, phase):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    counter = 1
    marker = "synthetic-transcript-ABI-40"
    original = (marker + " exact \"quote\" \\ \x01 é 中 🚀\n") * 1200
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR") if k in os.environ}
    env.update({k: str(root) for k in ("HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP", "CODEX_HOME")})

    def rpc(method, params, notification=False):
        nonlocal counter
        counter += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = counter
        connection.request("POST", "/mcp", json.dumps(request), headers)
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
        assert data["id"] == counter
        return data["result"]

    def call(name, args, denied=False):
        r = rpc("tools/call", {"name": name, "arguments": args})
        assert bool(r.get("isError", False)) == denied, r
        text = "\n".join(c["text"] for c in r["content"] if c.get("type") == "text")
        if name == "recall" and not denied:
            assert r["structuredContent"]["content"] == text
            if "output_tokens" in args:
                mirror = json.dumps(r["structuredContent"], ensure_ascii=False, separators=(",", ":")).encode()
                assert len(mirror) <= args["output_tokens"] * 4
        return text

    def cli(*args, stdin=None, expected=True):
        command = [str(binary), "context-history", *args,
                   "--config", str(root / "config.json"), "--work-dir", str(root)]
        r = subprocess.run(command, input=stdin, capture_output=True, text=True, env=env, cwd=root, timeout=30)
        assert (r.returncode == 0) == expected, r.stderr
        assert marker not in r.stdout and marker not in r.stderr
        return json.loads(r.stdout.strip().splitlines()[-1]) if expected else None

    try:
        rpc("notifications/initialized", {}, notification=True)
        tools = {t["name"]: t for t in rpc("tools/list", {})["tools"]}
        assert "transcript" in tools["recall"]["inputSchema"]["properties"]["scope"]["enum"]
        assert "include_transcripts" in tools["recall"]["inputSchema"]["properties"]
        assert "capture_status" in tools["recall"]["inputSchema"]["properties"]
        assert "known_values" in tools["recall"]["inputSchema"]["properties"]
        assert "known_values" in tools["recall"]["inputSchema"]["properties"]["queries"]["items"]["properties"]
        sync_value = "synthetic reconciliation evidence é"
        sync_hash = hashlib.sha256(sync_value.encode()).hexdigest()
        if phase == "import":
            call("remember", {"scope": "archive", "notes": [{"key": "sync-fixture", "value": sync_value}]})
        comparison = json.loads(call("recall", {
            "scope": "archive", "manifest": True,
            "known_values": {"sync-fixture": sync_hash, "missing": sync_hash, "absent": "none"},
            "output_tokens": 128,
        }))
        assert comparison == {"scope": "archive", "compared": 3, "unchanged": 2, "differences": {"missing": "none"}}
        call("recall", {"scope": "archive", "known_values": {"sync-fixture": sync_hash}}, denied=True)
        capture_marker = "capture-only-fixture-41"
        f1 = json.dumps({"sequence": 1, "messages": [{"message_id": "one", "role": "user", "text": capture_marker}]}) + "\n"
        f2 = json.dumps({"sequence": 2, "messages": [{"message_id": "two", "role": "assistant", "text": "captured reply"}]}) + "\n"
        status_args = {"scope": "transcript", "conversation": "capture-fixture", "capture_status": True}
        queued = json.dumps({"message_id": "queued-one", "role": "user", "text": "queued fixture é 🚀"}) + "\n"
        queued_two = json.dumps({"message_id": "queued-two", "role": "assistant", "text": "queued response"}) + "\n"
        spool_args = {"scope": "transcript", "conversation": "spool:fixture", "source_order": True}
        if phase == "import":
            # Owned-host CLI preview is entirely local, and the production
            # request path must not start without explicit consent or a key.
            preview = cli("chat-preview", "--conversation", "fixture", stdin="local preview")
            assert preview["local_only"] and preview["input"] == [{"role": "user", "content": "local preview"}]
            assert not preview["project_memory_sent"]
            assert not cli("spool-status", "--conversation", "host:fixture")["exists"]
            cli("chat-turn", "--conversation", "fixture", "--turn", "one", "--model", "fixture-model", stdin="not sent", expected=False)
            cli("chat-turn", "--conversation", "fixture", "--turn", "one", "--model", "fixture-model", "--confirm", stdin="not sent", expected=False)
            assert not cli("spool-status", "--conversation", "host:fixture")["exists"]
            cli("chat-result", "--conversation", "fixture", "--turn", "one", expected=False)
            cli("spool-enqueue", "--conversation", "host:fixture", "--batch-id", "one", "--confirm", stdin=queued, expected=False)
            source = json.dumps({"message_id": "m1", "role": "user", "text": original}) + "\n"
            cli("import", "--conversation", "fixture-chat", "--file", "-", stdin=source, expected=False)
            assert cli("import", "--conversation", "fixture-chat", "--file", "-", "--confirm", stdin=source)["inserted"] == 1
            assert cli("import", "--conversation", "fixture-chat", "--file", "-", "--confirm", stdin=source)["unchanged"] == 1
            export = root / "selected-export.json"
            export.write_text(json.dumps([{"id": "chosen", "current_node": "answer", "mapping": {
                "root": {"parent": None, "message": None},
                "answer": {"parent": "root", "message": {"author": {"role": "assistant"}, "recipient": "all",
                    "channel": "final", "content": {"content_type": "text", "parts": ["secondary fixture ABI"]}}},
                "inactive": {"parent": "root", "message": {"author": {"role": "assistant"},
                    "content": {"content_type": "text", "parts": ["inactive fixture secret"]}}}
            }}]), encoding="utf-8")
            receipt = cli("import", "--conversation", "chosen", "--file", str(export), "--format", "chatgpt", "--confirm")
            assert receipt["inserted"] == 1 and receipt["source"]["inactive_nodes"] == 1
            cli("import-export", "--all", "--file", str(export), expected=False)
            batch = cli("import-export", "--all", "--file", str(export), "--confirm")
            assert batch["unchanged"] == 1 and batch["inserted"] == 0
            assert batch["conversations"][0]["source"]["inactive_nodes"] == 1
            assert cli("import-export", "--conversation", "chosen", "--file", str(export), "--confirm")["unchanged"] == 1
            cli("import-export", "--conversation", "missing", "--file", str(export), "--confirm", expected=False)
            stats = json.loads(call("recall", {"scope": "status"}))
            assert stats["transcripts_enabled"] and stats["transcript_messages"] == 2
            cli("import-export", "--all", "--include-alternates", "--file", str(export), "--confirm", expected=False)
            alternatives = cli("import-export", "--conversation", "chosen", "--include-alternates",
                               "--stream-large", "--file", str(export), "--confirm")
            assert alternatives["inserted"] == 1 and alternatives["unchanged"] == 1
            assert alternatives["coverage"] == "selected_active_and_alternate_visible_text_only"
            alt_address = {"scope": "transcript", "conversation": "export-alternates:chosen", "message_id": "inactive:0"}
            assert json.loads(call("recall", alt_address))["value"] == "inactive fixture secret"
            assert not json.loads(call("recall", {"scope": "transcript", "query": "inactive fixture secret"}))["messages"]
            supersede = ("supersede", "--conversation", "chosen", "--message-id", "answer:0",
                         "--replacement-conversation", "fixture-chat", "--replacement-message-id", "m1")
            cli(*supersede, expected=False)
            assert cli(*supersede, "--confirm")["changed"]
            revision_query = {"scope": "transcript", "ranked": True, "terms": ["secondary fixture ABI"]}
            assert json.loads(call("recall", revision_query))["messages"][0]["message_id"] == "answer:0"
            assert not json.loads(call("recall", {**revision_query, "current_only": True}))["messages"]
            assert cli("clear-supersession", "--conversation", "chosen", "--message-id", "answer:0", "--confirm")["changed"]
            assert json.loads(call("recall", {**revision_query, "current_only": True}))["messages"][0]["message_id"] == "answer:0"
            assert cli("chat-preview", "--conversation", "fixture", "--compact-history",
                       stdin="preview only")["compacted_prior_turns"] == 0
            guard=json.loads(call("recall", {"scope": "transcript", "ranked": True, "coverage_ranked": True,
                                             "terms": ["unavailable-8791", "secondary fixture ABI"]}))
            assert guard["ranking"] == "coverage_bm25" and guard["messages"] == []
            routed=json.loads(call("recall", {"scope": "context", "include_transcripts": True,
                                              "transcript_ranked": True, "transcript_coverage_ranked": True,
                                              "terms": ["secondary fixture ABI"], "output_tokens": 4096}))
            assert routed["transcript"]["messages"][0]["message_id"] == "answer:0"
            assert routed["transcript"]["messages"][0]["matched_terms"] == 1
            cli("spool-enqueue", "--conversation", "fixture", "--batch-id", "one", stdin=queued, expected=False)
            assert cli("spool-enqueue", "--conversation", "fixture", "--batch-id", "one", "--confirm", stdin=queued)["sequence"] == 1
            assert cli("spool-enqueue", "--conversation", "fixture", "--batch-id", "one", "--confirm", stdin=queued)["replayed"]
            assert cli("spool-enqueue", "--conversation", "fixture", "--batch-id", "two", "--confirm", stdin=queued_two)["sequence"] == 2
            assert cli("spool-status", "--conversation", "fixture")["pending_batches"] == 2
            audit = cli("spool-verify", "--conversation", "fixture", "--max-batches", "1")
            assert audit["verified_pending"] == 1 and audit["next_after_sequence"] == 1
            audit = cli("spool-verify", "--conversation", "fixture", "--after-sequence", "1")
            assert audit["verified_pending"] == 1 and audit["next_after_sequence"] is None
            assert json.loads(call("recall", spool_args))["messages"] == []
            assert cli("capture", "--conversation", "capture-fixture", stdin=f1, expected=False) is None
            r = cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=f1)
            assert r["sequence"] == 1 and r["replayed"] is False
            assert json.loads(call("recall", status_args))["committed_through"] == 1
            gap = f2.replace('"sequence": 2', '"sequence": 3', 1)
            cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=gap, expected=False)
            assert json.loads(call("recall", status_args))["messages"] == 1
            hook = {"session_id": "fixture-hook", "turn_id": "turn-1", "cwd": str(root),
                    "hook_event_name": "UserPromptSubmit", "prompt": "automatic hook user"}
            assert cli("codex-hook", "--confirm", stdin=json.dumps(hook)) == {}
            assert cli("codex-hook", "--confirm", stdin=json.dumps(hook)) == {}
            hook.update(hook_event_name="Stop", last_assistant_message="automatic hook reply")
            assert cli("codex-hook", "--confirm", stdin=json.dumps(hook)) == {}
            hook_info = json.loads(call("recall", {"scope": "transcript", "conversation": "codex-hook:fixture-hook", "capture_status": True}))
            assert hook_info["hook_paired_turns"] == 1 and hook_info["messages"] == 2
            event = {"method": "item/completed", "params": {"threadId": "selected", "turnId": "turn-1",
                     "item": {"type": "agentMessage", "id": "answer", "phase": "partial_answer", "text": "visible event fixture"}}}
            event_line = json.dumps(event) + "\n"
            assert cli("capture-codex", "--thread", "selected", "--confirm", stdin=event_line)["inserted"] == 1
            assert cli("capture-codex", "--thread", "selected", "--confirm", stdin=event_line)["unchanged"] == 1
            event["params"]["threadId"] = "foreign"
            assert cli("capture-codex", "--thread", "selected", "--confirm", stdin=json.dumps(event) + "\n")["ignored"] is True
        elif phase == "disabled":
            cli("chat-preview", "--conversation", "fixture", stdin="disabled", expected=False)
            assert not json.loads(call("recall", {"scope": "status"}))["transcripts_enabled"]
            call("recall", {"scope": "transcript", "conversation": "fixture-chat"}, denied=True)
            call("recall", {"scope": "context", "terms": [marker], "include_transcripts": True}, denied=True)
            call("recall", status_args, denied=True)
            cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=f2, expected=False)
            cli("spool-drain", "--conversation", "fixture", "--confirm", expected=False)
            assert cli("spool-status", "--conversation", "fixture")["pending_batches"] == 2
            # A locally confirmed deletion is still allowed when remote recall is disabled.
            assert cli("delete", "--conversation", "chosen", "--confirm")["deleted"] == 1
            return
        assert marker not in call("get_agent_brief", {})
        assert marker not in call("recall", {})
        assert marker not in call("recall", {"scope": "context", "terms": [marker]})
        page = json.loads(call("recall", {"scope": "transcript", "terms": [marker], "output_tokens": 128}))
        assert page["messages"][0]["conversation"] == "fixture-chat"
        assert "excerpt" not in page["messages"][0]
        pack = json.loads(call("recall", {"scope": "context", "goal": f'Find "{marker}"', "include_transcripts": True,
                                         "output_tokens": 2048}))
        assert marker in pack["transcript"]["messages"][0]["excerpt"]
        if phase == "restore":
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "export-alternates:chosen",
                                              "message_id": "inactive:0"}))["value"] == "inactive fixture secret"
            assert cli("delete", "--conversation", "export-alternates:chosen", "--confirm")["deleted"] == 1
            assert cli("spool-status", "--conversation", "fixture")["pending_batches"] == 2
            assert cli("spool-drain", "--conversation", "fixture", "--confirm")["delivered_batches"] == 2
            assert cli("spool-status", "--conversation", "fixture")["pending_bytes"] == 0
            cli("archive-verify", expected=False)
            verified = cli("archive-verify", "--confirm")
            assert verified["verified"] and verified["note_fts"] == "content_checked"
            assert verified["transcript_fts"] == "content_checked"
            assert verified["verified_capture_frames"] >= 2
            assert verified["incomplete_membership_frames"] == 0
            audit = cli("spool-verify", "--conversation", "fixture")
            assert audit["verified_delivered"] == 2 and audit["verified_pending"] == 0
            first = json.loads(call("recall", {**spool_args, "limit": 1, "output_tokens": 256}))
            assert first["messages"][0]["message_id"] == "queued-one" and first["source_order_complete"]
            second = json.loads(call("recall", {**spool_args, "after_sequence": first["next_after_sequence"],
                                                   "after_ordinal": first["next_after_ordinal"]}))
            assert second["messages"][0]["message_id"] == "queued-two"
            assert second["next_after_sequence"] is None
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "spool:fixture", "message_id": "queued-one"}))["value"] == "queued fixture é 🚀"
            cli("delete", "--conversation", "spool:fixture", "--confirm", expected=False)
            assert cli("spool-discard", "--conversation", "fixture", "--confirm")["retired"]
            assert cli("delete", "--conversation", "spool:fixture", "--confirm")["deleted"] == 2
            assert json.loads(call("recall", spool_args))["messages"] == []
            assert json.loads(call("recall", status_args))["committed_through"] == 1
            assert cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=f1)["replayed"] is True
            assert cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=f2)["committed_through"] == 2
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "capture-fixture", "message_id": "one"}))["value"] == capture_marker
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "codex-items:selected", "query": "visible event fixture"}))["messages"][0]["role"] == "assistant"
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "codex-hook:fixture-hook", "capture_status": True}))["hook_paired_turns"] == 1
            assert cli("delete", "--conversation", "capture-fixture", "--confirm")["deleted"] == 2
            assert json.loads(call("recall", status_args))["committed_through"] == 0
            cli("capture", "--conversation", "capture-fixture", "--confirm", stdin=f2, expected=False)
            assert json.loads(call("recall", {"scope": "transcript", "conversation": "chosen"}))["messages"] == []
            args = {"scope": "transcript", "conversation": "fixture-chat", "message_id": "m1",
                    "value_offset": 0, "output_tokens": 4096}
            restored = bytearray()
            for _ in range(128):
                p = json.loads(call("recall", args))
                assert p["value_offset"] == len(restored)
                assert p["value_sha256"] == hashlib.sha256(original.encode()).hexdigest()
                restored.extend(p["value"].encode())
                if p["next_value_offset"] is None:
                    break
                args.update(value_offset=p["next_value_offset"], value_sha256=p["value_sha256"])
            else:
                raise AssertionError("Transcript continuation did not terminate")
            assert restored.decode() == original
            cli("delete", "--conversation", "fixture-chat", expected=False)
            assert cli("delete", "--conversation", "fixture-chat", "--confirm")["deleted"] == 1
            assert json.loads(call("recall", {"scope": "transcript", "terms": [marker]}))["messages"] == []
            call("recall", {"scope": "transcript", "conversation": "fixture-chat", "message_id": "m1"}, denied=True)
    finally:
        connection.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release" / ("codex-free.exe" if os.name == "nt" else "codex-free"))
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-transcript-") as tmp:
        for phase in ("import", "disabled", "restore"):
            config = {"memory": {"dir": str(Path(tmp) / "state"), "transcriptsEnabled": phase != "disabled"}}
            measure(binary, fixture_dir=tmp, fixture_config=config,
                    after_initialize=lambda root, key, port, session: exercise(binary, root, key, port, session, phase))
    print("Authenticated transcript smoke: CLI consent, selected and alternate export, supersession, compact preview, sequenced capture, replay/gaps, Codex capture, restart, opt-out, exact recovery and deletion passed")
