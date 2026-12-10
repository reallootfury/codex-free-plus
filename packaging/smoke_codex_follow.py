#!/usr/bin/env python3
"""Exercise an unattended Codex follower with a synthetic stdio server."""
import argparse
import http.client
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
from bench_cold_start import measure


FAKE = r'''
import json, sys
from pathlib import Path
assert sys.argv[1:] == ["app-server", "--listen", "stdio://"]
def emit(r, result):
    print(json.dumps({"id": r["id"], "result": result}), flush=True)
for line in sys.stdin:
    r = json.loads(line)
    method, args = r["method"], r.get("params", {})
    with open("trace.jsonl", "a", encoding="utf-8") as f:
        f.write(json.dumps([method, args.get("itemsView"), args.get("cursor"), args.get("threadId")]) + "\n")
    fixture = json.loads(Path("fixture.json").read_text())
    if method == "initialize":
        assert args["capabilities"]["experimentalApi"]
        emit(r, {"userAgent": "fixture"})
    elif method == "initialized":
        assert "id" not in r
    elif method == "thread/read":
        assert args["threadId"] in ("demo", "new", "older-a", "older-b", "saved-a", "saved-b", "saved-c") and args["includeTurns"] is False
        emit(r, {"thread": {"id": args["threadId"], "ephemeral": False,
              "cwd": str(Path.cwd().parent if fixture["foreign"] or args["threadId"] == fixture.get("moved_thread") else Path.cwd()),
              "updatedAt": fixture.get("updated_at"),
              "historyMode": "paginated" if fixture.get("paginated") else "legacy"}})
    elif method == "thread/list":
        assert args["cwd"] == str(Path.cwd()) and args["currentAccountOnly"] and args["useStateDbOnly"]
        if args["archived"]:
            cursor = args.get("cursor")
            old_id, next_cursor = {None: ("saved-a", "archived-page-b"),
                                   "archived-page-b": ("saved-b", "archived-page-c"),
                                   "archived-page-c": ("saved-c", None)}[cursor]
            data = [{"id": old_id, "cwd": str(Path.cwd()), "ephemeral": False, "source": "cli"},
                    {"id": "archived-outside", "cwd": str(Path.cwd().parent), "ephemeral": False, "source": "cli"}]
            if cursor is None and fixture.get("overlap"):
                data.append({"id": "new", "cwd": str(Path.cwd()), "ephemeral": False, "source": "cli"})
            emit(r, {"data": data, "nextCursor": next_cursor})
            continue
        data = [
            {"id": "demo", "cwd": str(Path.cwd()), "ephemeral": False, "source": "cli"},
            {"id": "outside", "cwd": str(Path.cwd().parent), "ephemeral": False, "source": "cli"},
            {"id": "ephemeral", "cwd": str(Path.cwd()), "ephemeral": True, "source": "cli"},
        ]
        if fixture["new_thread"]:
            data.insert(0, {"id": "new", "cwd": str(Path.cwd()), "ephemeral": False, "source": "appServer"})
        next_cursor = None
        if fixture["backlog"]:
            cursor = args.get("cursor")
            if cursor is None:
                next_cursor = "older-page-a"
            else:
                assert cursor in ("older-page-a", "older-page-b")
                old_id = "older-a" if cursor == "older-page-a" else "older-b"
                data = [{"id": old_id, "cwd": str(Path.cwd()), "ephemeral": False, "source": "cli"},
                        {"id": "outside-backlog", "cwd": str(Path.cwd().parent), "ephemeral": False, "source": "cli"}]
                next_cursor = "older-page-b" if cursor == "older-page-a" else None
        emit(r, {"data": data, "nextCursor": next_cursor})
    elif method == "thread/turns/list":
        if (fixture.get("disconnect_cursor") is not None
                and args.get("cursor") == fixture["disconnect_cursor"]
                and args["threadId"] == "demo" and args["itemsView"] == "full"
                and not Path("disconnect-once").exists()):
            Path("disconnect-once").touch()
            sys.exit(0)
        assert args["threadId"] in ("demo", "new", "older-a", "older-b", "saved-a", "saved-b", "saved-c")
        start = int(args.get("cursor", "0"))
        limit = args["limit"]
        numbers = {"new": 90, "older-a": 91, "older-b": 92, "saved-a": 93, "saved-b": 94, "saved-c": 95}
        all_turns = list(reversed(fixture["turns"])) if args["threadId"] == "demo" else [(numbers[args["threadId"]], "completed")]
        if args["sortDirection"] == "asc":
            all_turns.reverse()
        else:
            assert args["sortDirection"] == "desc"
        data = []
        for number, status in all_turns[start:start+limit]:
            row = {"id": f"t{number}", "status": status, "itemsView": args["itemsView"]}
            if args["itemsView"] == "full":
                assert not fixture.get("paginated")
                row["items"] = [
                    {"type": "agentMessage", "id": f"a{number}", "phase": "final_answer",
                     "text": f"exact fixture reply {number} é 🚀" if fixture.get("changed_turn") != number else "conflicting revised fixture"},
                    {"type": "commandExecution", "id": f"x{number}",
                     "aggregatedOutput": "never-store-tool-fixture"},
                    {"type": "agentMessage", "id": f"hidden{number}", "phase": "final_answer",
                     "text": "never-store-hidden-fixture",
                     "moderation": {"moderated": True, "display": {"mode": "hide"}}},
                ]
            else:
                assert args["itemsView"] == "notLoaded"
                assert fixture.get("paginated") or (limit == 1 and start == 0)
            data.append(row)
        next_cursor = str(start+limit) if start+limit < len(all_turns) else None
        emit(r, {"data": data, "nextCursor": next_cursor})
    elif method == "thread/items/list":
        assert fixture.get("paginated") and args["threadId"] == "demo"
        assert args["limit"] == 16 and args["sortDirection"] == "asc"
        assert args["deferOutput"] == {"commandExecution": True, "mcpToolCall": True}
        turn = args["turnId"]
        number = int(turn[1:])
        assert [number, "completed"] in fixture["turns"]
        with open("item-trace.jsonl", "a", encoding="utf-8") as f:
            f.write(json.dumps([turn, args.get("cursor")]) + "\n")
        if args.get("cursor") is None:
            # One whole turn would exceed the 16 MiB wire limit. The
            # documented per-item view can omit successful tool output.
            data = [{"turnId": turn, "item": {"type": "commandExecution",
                     "id": f"long{number}-{i}", "aggregatedOutput": None}} for i in range(16)]
            next_cursor = "items-next"
        else:
            assert args["cursor"] == "items-next"
            data = [{"turnId": "wrong-turn" if fixture.get("foreign_item") else turn,
                     "item": {"type": "agentMessage", "id": f"a{number}", "phase": "final_answer",
                              "text": f"exact fixture reply {number} é 🚀"}}]
            next_cursor = None
        emit(r, {"data": data, "nextCursor": next_cursor})
    else:
        raise AssertionError(f"Unexpected write, turn start, approval or enumeration: {method}")
'''

def verify_recall(root, key, port, session):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    def rpc(request, notification=False):
        conn.request("POST", "/mcp", json.dumps({"jsonrpc": "2.0", **request}), headers)
        response = conn.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert len(body) <= 1024 * 1024
        if notification:
            assert response.status in (200, 202, 204)
            return None
        assert response.status == 200
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(l[5:].strip() for l in body.splitlines() if l.startswith(b"data:") and l[5:].strip())
        data = json.loads(body)
        assert data["id"] == request["id"] and not data["result"].get("isError")
        return json.loads(data["result"]["structuredContent"]["content"])
    try:
        rpc({"method": "notifications/initialized", "params": {}}, notification=True)
        result = rpc({"id": 2, "method": "tools/call", "params": {"name": "recall", "arguments": {
            "scope": "context", "include_transcripts": True, "transcript_ranked": True, "keys_only": False,
            "terms": ["exact fixture reply 8", "exact fixture reply 90"], "output_tokens": 4096,
        }}})
        records = {x["conversation"]: x["excerpt"] for x in result["transcript"]["messages"]}
        assert records == {"codex-items:demo": "exact fixture reply 8 é 🚀",
                           "codex-items:new": "exact fixture reply 90 é 🚀"}
    finally:
        conn.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path,
                        default=Path(__file__).resolve().parents[1] / "target/release/codex-free")
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-follow-") as temp:
        root = Path(temp)
        fake = root / "fake-codex"
        fake.write_text("#!/usr/bin/env python3\n" + FAKE, encoding="utf-8")
        fake.chmod(0o700)
        cfg = root / "config.json"
        cfg.write_text(json.dumps({"memory": {
            "dir": str(root / "state"), "transcriptsEnabled": True,
        }}), encoding="utf-8")
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root), "CODEX_HOME": str(root)}
        cli = [str(binary), "context-history", "follow-codex",
               "--work-dir", str(root), "--config", str(cfg),
               "--thread", "demo", "--codex-bin", str(fake), "--interval-seconds", "2",
               "--pages-per-poll", "1"]

        def fixture(turns, foreign=False, new_thread=False, backlog=False, overlap=False, moved_thread=None, updated_at=None, disconnect_cursor=None, changed_turn=None, paginated=False, foreign_item=False):
            staged = root / "incoming.json"
            staged.write_text(json.dumps({"turns": turns, "foreign": foreign, "new_thread": new_thread,
                                          "backlog": backlog, "overlap": overlap, "moved_thread": moved_thread,
                                          "updated_at": updated_at, "disconnect_cursor": disconnect_cursor,
                                          "changed_turn": changed_turn, "paginated": paginated,
                                          "foreign_item": foreign_item}), encoding="utf-8")
            staged.replace(root / "fixture.json")

        original = [(i, "completed") for i in range(1, 7)]
        fixture(original, foreign=True)
        refused = subprocess.run(cli + ["--confirm", "--polls", "1"], cwd=root, env=env,
                                 capture_output=True, timeout=45)
        assert refused.returncode != 0 and not (root / "state").exists()
        unconfirmed = subprocess.run(cli + ["--polls", "1"], cwd=root, env=env,
                                     capture_output=True, timeout=45)
        assert unconfirmed.returncode != 0 and not (root / "state").exists()
        fixture(original)
        with subprocess.Popen(cli + ["--confirm", "--polls", "6"], cwd=root,
                              env=env, stdout=subprocess.PIPE, text=True) as p:
            first = json.loads(p.stdout.readline())
            assert first["sweep_in_progress"] and first["inserted"] == 4
            assert first["pending_full_coverage"]["pages"] == 1
            assert first["pending_full_coverage"]["visible_records"] == 4
            assert first["last_full_coverage"] is None
            second = json.loads(p.stdout.readline())
            assert not second["sweep_in_progress"] and second["inserted"] == 2
            expected_coverage = {"pages": 2, "terminal_turns": 6, "visible_records": 6,
                                 "ignored_items": 12, "nontext_parts": 0, "non_success_turns": 0}
            assert second["last_full_coverage"] == expected_coverage
            assert second["pending_full_coverage"] is None
            third = json.loads(p.stdout.readline())
            assert third["idle"] and third["body_pages"] == 0
            assert third["last_full_coverage"] == expected_coverage
            fixture(original + [(7, "completed"), (8, "inProgress")])
            fourth = json.loads(p.stdout.readline())
            assert fourth["blocked_on_active"] and fourth["inserted"] == 1
            fixture(original + [(7, "completed"), (8, "completed")])
            fifth = json.loads(p.stdout.readline())
            assert not fifth["blocked_on_active"] and fifth["inserted"] == 1
            sixth = json.loads(p.stdout.readline())
            assert sixth["idle"] and sixth["body_pages"] == 0
            assert p.wait(timeout=15) == 0
        restart = subprocess.run(cli + ["--confirm", "--polls", "1"], cwd=root, env=env,
                                 capture_output=True, text=True, timeout=45, check=True)
        assert json.loads(restart.stdout)["idle"] and json.loads(restart.stdout)["body_pages"] == 0
        assert json.loads(restart.stdout)["last_full_coverage"] == expected_coverage
        assert "exact fixture reply" not in restart.stdout
        trace = [json.loads(l) for l in (root / "trace.jsonl").read_text().splitlines()]
        full = [row for row in trace if row[1] == "full"]
        probes = [row for row in trace if row[1] == "notLoaded"]
        assert len(full) == 4 and len(probes) == 4, trace
        # Same newest ID but an older persisted turn becomes visible.
        # Reconciliation must resume after a process restart.
        revised = [(0, "completed")] + original + [(7, "completed"), (8, "completed")]
        fixture(revised, updated_at=1000, disconnect_cursor="4")
        for index in range(3):
            result = json.loads(subprocess.run(cli + ["--confirm", "--polls", "1"], cwd=root, env=env,
                capture_output=True, text=True, timeout=45, check=True).stdout)
            assert result["reconciled_history"] == (index == 2)
            assert result["inserted"] == (1 if index == 2 else 0)
            assert result.get("transport_reconnects", 0) == (1 if index == 1 else 0)
        unchanged = json.loads(subprocess.run(cli + ["--confirm", "--polls", "1"], cwd=root, env=env,
            capture_output=True, text=True, timeout=45, check=True).stdout)
        assert unchanged["idle"] and unchanged["body_pages"] == 0
        # An edited message must not silently replace existing evidence.
        fixture(revised, updated_at=1001, changed_turn=8)
        conflict = json.loads(subprocess.run(cli + ["--confirm", "--polls", "1"], cwd=root, env=env,
            capture_output=True, text=True, timeout=45, check=True).stdout)
        assert conflict["new_source_revisions"] == 1
        assert conflict["disputed_messages"] == 1
        database, = (root / "state").glob("*/notes.sqlite3")
        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
            assert db.execute("SELECT count(*) FROM transcript_messages WHERE body='conflicting revised fixture'").fetchone()[0] == 0
        fixture(revised, updated_at=1001)
        review = [str(binary), "context-history", "source-revisions", "--work-dir", str(root),
                  "--config", str(cfg), "--conversation", "codex-items:demo"]
        versions = json.loads(subprocess.run(review, cwd=root, env=env, capture_output=True,
            text=True, timeout=45, check=True).stdout)
        assert len(versions["revisions"]) == 1 and "body" not in versions["revisions"][0]
        version_id = versions["revisions"][0]["revision_id"]
        exact = json.loads(subprocess.run(review + ["--revision-id", str(version_id)], cwd=root, env=env,
            capture_output=True, text=True, timeout=45, check=True).stdout)
        assert exact["body"] == "conflicting revised fixture"
        (root / "disconnect-once").unlink()
        fixture(revised, updated_at=1002, disconnect_cursor="4")
        # Here a page commits before the subprocess closes within the
        # same poll. Reconnect must preserve its durable CAS progress.
        multi = cli.copy()
        multi[multi.index("--pages-per-poll") + 1] = "3"
        recovered = json.loads(subprocess.run(multi + ["--confirm", "--polls", "1"], cwd=root,
            env=env, capture_output=True, text=True, timeout=45, check=True).stdout)
        assert recovered["transport_reconnects"] == 1
        assert recovered["reconciled_history"] and recovered["inserted"] == 0
        print("Historical reconciliation recovered a missed older turn across restarts, preserved conflicting edits separately, and resumed after transport EOF.")
        # Keep the recovered turn in later fixtures and expectations.
        original = [(0, "completed")] + original
        baseline = [str(binary), "context-history", "backfill-codex", "--work-dir", str(root),
                    "--config", str(cfg), "--thread", "demo", "--codex-bin", str(fake), "--confirm"]
        for _ in range(3):
            r = subprocess.run(baseline, cwd=root, env=env, capture_output=True,
                               text=True, timeout=45, check=True)
            pages = [json.loads(line) for line in r.stdout.splitlines()]
            assert len(pages) == 3 and sum(p["inserted"] for p in pages) == 0
        print("Synthetic steady state: 3 old idempotent rechecks fetched 9 full pages; 3 follower idle checks fetched 0 full pages.")
        project = [part for index, part in enumerate(cli) if index not in (cli.index("--thread"), cli.index("--thread")+1)]
        # A thread moved after discovery: the metadata recheck must deny
        # body access without preventing a different authorized thread.
        fixture(original + [(7, "completed"), (8, "completed")], new_thread=True, moved_thread="new")
        moved = json.loads(subprocess.run(project + ["--project", "--confirm", "--polls", "1"],
            cwd=root, env=env, capture_output=True, text=True, timeout=45, check=True).stdout)
        assert moved["authorization_failed_threads"] == 1
        assert moved["unresolved_selected_threads"] == 1
        assert not moved["all_selected_threads_caught_up"]
        assert moved["threads"][0]["authorization_failed"] and moved["threads"][0]["body_pages"] == 0
        assert moved["threads"][1]["idle"]
        trace = [json.loads(l) for l in (root / "trace.jsonl").read_text().splitlines()]
        assert not any(row[0] == "thread/turns/list" and row[3] == "new" for row in trace)
        fixture(original + [(7, "completed"), (8, "completed")])
        with subprocess.Popen(project + ["--project", "--confirm", "--polls", "2"], cwd=root,
                              env=env, stdout=subprocess.PIPE, text=True) as p:
            first = json.loads(p.stdout.readline())
            assert first["skipped_metadata_rows"] == 2 and len(first["threads"]) == 1 and first["threads"][0]["idle"]
            fixture(original + [(7, "completed"), (8, "completed")], new_thread=True)
            second = json.loads(p.stdout.readline())
            assert second["skipped_metadata_rows"] == 2 and len(second["threads"]) == 2
            assert second["threads"][0]["conversation"] == "codex-items:new" and second["threads"][0]["inserted"] == 1
            assert p.wait(timeout=15) == 0
        database, = (root / "state").glob("*/notes.sqlite3")
        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
            rows = db.execute("SELECT role,body FROM transcript_messages ORDER BY body").fetchall()
            assert rows == [("assistant", f"exact fixture reply {i} é 🚀") for i in (*range(0, 9), 90)]
        measure(binary, fixture_dir=root, fixture_config={
            "memory": {"dir": str(root / "state"), "transcriptsEnabled": True},
        }, after_initialize=verify_recall)
        command = [str(binary), "context-history", "delete", "--work-dir", str(root), "--config", str(cfg),
                   "--conversation", "codex-items:demo", "--confirm"]
        deleted = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True, timeout=15, check=True)
        assert json.loads(deleted.stdout)["deleted"] == 9
        restarted_project = subprocess.run(project + ["--project", "--confirm", "--polls", "1"], cwd=root,
                                           env=env, capture_output=True, text=True, timeout=45, check=True)
        assert json.loads(restarted_project.stdout)["threads"][1]["retired"]
        build = [str(binary), "context-history", "build-stem-index", "--work-dir", str(root), "--config", str(cfg), "--confirm"]
        built = subprocess.run(build, cwd=root, env=env, capture_output=True, text=True, timeout=15, check=True)
        assert json.loads(built.stdout)["ready"]
        semantic = binary.with_name("codex-free-nl-embed").is_file()
        if semantic:
            sb = subprocess.run([str(binary), "context-history", "build-semantic-index", "--confirm",
                                 "--work-dir", str(root), "--config", str(cfg)],
                                cwd=root, env=env, capture_output=True, text=True, timeout=45, check=True)
            assert json.loads(sb.stdout)["ready"]
        fixture(original + [(7, "completed"), (8, "completed")], new_thread=True, backlog=True)
        sweep = project + ["--project", "--sweep-older", "--confirm", "--polls", "1"]
        first = json.loads(subprocess.run(sweep, cwd=root, env=env, capture_output=True, text=True,
                                         timeout=45, check=True).stdout)
        # A fresh process must read the next older page, not the same one.
        second = json.loads(subprocess.run(sweep, cwd=root, env=env, capture_output=True, text=True,
                                          timeout=45, check=True).stdout)
        assert first["older_threads_in_poll"] == 1 and not first["discovery_pass_finished"]
        assert second["older_threads_in_poll"] == 1 and second["discovery_pass_finished"]
        assert second["stem_index_ready"]
        if semantic:
            assert first["semantic_index_ready"] and second["semantic_index_ready"]
        assert any(t["conversation"]=="codex-items:older-a" and t["inserted"]==1 for t in first["threads"])
        assert any(t["conversation"]=="codex-items:older-b" and t["inserted"]==1 for t in second["threads"])
        trace = [json.loads(l) for l in (root / "trace.jsonl").read_text().splitlines()]
        assert all(row[3] not in ("outside", "outside-backlog", "ephemeral") for row in trace)
        assert [row[2] for row in trace if row[0]=="thread/list"][-4:]==[None,"older-page-a",None,"older-page-b"]
        archived = sweep + ["--archived-only"]
        for bad in [cli+["--archived-only", "--confirm", "--polls", "1"],
                    [arg for arg in archived if arg != "--confirm"]]:
            denied = subprocess.run(bad, cwd=root, env=env, capture_output=True, text=True, timeout=45)
            assert denied.returncode != 0
        archived_results = [
            json.loads(subprocess.run(archived, cwd=root, env=env, capture_output=True,
                                     text=True, timeout=45, check=True).stdout) for _ in range(3)
        ]
        for receipt in archived_results:
            assert receipt["archived_only"] and receipt["skipped_metadata_rows"] == 2
        first, second, replayed = archived_results
        assert not first["discovery_pass_finished"] and second["discovery_pass_finished"]
        assert {r["conversation"] for r in second["threads"]} == {"codex-items:saved-a", "codex-items:saved-c"}
        assert sum(r["inserted"] for r in archived_results[0]["threads"]) == 2
        assert sum(r["inserted"] for r in second["threads"]) == 1
        assert sum(r["inserted"] for r in replayed["threads"]) == 0
        trace = [json.loads(l) for l in (root / "trace.jsonl").read_text().splitlines()]
        assert all(row[3] != "archived-outside" for row in trace)
        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
            assert db.execute("SELECT body FROM transcript_messages WHERE conversation LIKE 'codex-items:saved-%' ORDER BY body").fetchall() == [
                ("exact fixture reply 93 é 🚀",), ("exact fixture reply 94 é 🚀",), ("exact fixture reply 95 é 🚀",)]
        print("Archived-only selection collected three project threads over a restart, excluded foreign history, and inserted no duplicates on replay.")
        replay = json.loads(subprocess.run(sweep + ["--restart-discovery"], cwd=root, env=env, capture_output=True,
                                          text=True, timeout=45, check=True).stdout)
        assert not replay["discovery_pass_finished"]
        assert any(t["conversation"]=="codex-items:older-a" and t["inserted"]==0 for t in replay["threads"])
        together = sweep + ["--include-archived"]
        for bad in (together+["--archived-only"], together+["--thread-limit", "17"]):
            denied = subprocess.run(bad, cwd=root, env=env, capture_output=True, text=True, timeout=45)
            assert denied.returncode != 0
        fixture(original + [(7, "completed"), (8, "completed")], new_thread=True, backlog=True, overlap=True)
        def both(*more):
            r = subprocess.run(together + list(more), cwd=root, env=env, capture_output=True, text=True, timeout=45)
            assert r.returncode == 0, r.stderr
            return json.loads(r.stdout)
        first = both("--restart-discovery")
        second = both()
        for receipt in (first, second):
            assert receipt["include_archived"] and {lane["archived"] for lane in receipt["discovery"]} == {False, True}
            assert len({x["conversation"] for x in receipt["threads"]}) == len(receipt["threads"])
            assert sum(x["body_pages"] for x in receipt["threads"]) <= 64
        assert {thread["conversation"] for thread in first["threads"]}.issuperset(
            {"codex-items:older-a", "codex-items:saved-a", "codex-items:saved-b"})
        assert {thread["conversation"] for thread in second["threads"]}.issuperset(
            {"codex-items:older-b", "codex-items:saved-a", "codex-items:saved-c"})
        trace = [json.loads(l) for l in (root / "trace.jsonl").read_text().splitlines()]
        last_init = max(i for i, row in enumerate(trace) if row[0] == "initialize")
        assert sum(row[0]=="thread/read" and row[3]=="new" for row in trace[last_init:]) == 1
        print("Combined mode covered both listings, deduplicated an overlapping thread, and resumed both cursors after restart.")
        # Use separate archive state to prove the automatic item path can
        # independently ingest a paginated store after a fresh restart.
        cfg.write_text(json.dumps({"memory": {"dir": str(root / "paginated-state"),
                                            "transcriptsEnabled": True}}), encoding="utf-8")
        once = cli + ["--confirm", "--polls", "1"]
        fixture([(1, "completed")], paginated=True, updated_at=2000)
        first = json.loads(subprocess.run(once, cwd=root, env=env, capture_output=True,
                                         text=True, timeout=45, check=True).stdout)
        assert first["inserted"] == 1 and first["last_full_coverage"]["ignored_items"] == 16
        assert first["last_full_coverage"]["visible_records"] == 1
        fixture([(1, "completed"), (2, "completed")], paginated=True, foreign_item=True, updated_at=2001)
        rejected = subprocess.run(once, cwd=root, env=env, capture_output=True, text=True, timeout=45)
        assert rejected.returncode != 0 and "does not belong to the requested turn" in rejected.stderr
        fixture([(1, "completed"), (2, "completed")], paginated=True, updated_at=2001)
        recovered = json.loads(subprocess.run(once, cwd=root, env=env, capture_output=True,
                                             text=True, timeout=45, check=True).stdout)
        assert recovered["inserted"] == 1 and recovered["body_pages"] == 1
        idle = json.loads(subprocess.run(once, cwd=root, env=env, capture_output=True,
                                         text=True, timeout=45, check=True).stdout)
        assert idle["idle"]
        assert [json.loads(line) for line in (root / "item-trace.jsonl").read_text().splitlines()] == [
            ["t1", None], ["t1", "items-next"],
            ["t2", None], ["t2", "items-next"],
            ["t2", None], ["t2", "items-next"],
        ]
        replay = json.loads(subprocess.run(baseline + ["--resume"], cwd=root, env=env,
                                           capture_output=True, text=True, timeout=45, check=True).stdout)
        assert replay["history_exhausted"] and replay["records"] == 2 and replay["inserted"] == 0
        print("Paginated history captured exact visible text across item pages, rejected a wrong-turn item before commit, and skipped the committed anchor and idle bodies.")
    print("Codex follow smoke: automatic and rotating discovery, scope and opt-in, idle metadata only, stem index maintenance, interrupted-turn recovery, restart dedupe, authenticated cross-chat recall and deletion retirement passed")


if __name__ == "__main__":
    main()
