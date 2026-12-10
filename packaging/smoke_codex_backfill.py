#!/usr/bin/env python3
"""Read-only Codex history protocol fixture and authenticated recovery smoke.

The child is a synthetic executable; no real Codex login/history is used.
"""
import argparse
import http.client
import json
import os
from pathlib import Path
import subprocess
import tempfile
from bench_cold_start import measure

FAKE = r'''
import json, os, sys
assert sys.argv[1:] == ["app-server", "--listen", "stdio://"]
mode = __MODE__
initialized = False
def item(kind, identity, **fields):
    return {"type":kind,"id":identity,**fields}
def turn(identity, items, status="completed"):
    return {"id":identity,"status":status,"itemsView":"full","items":items}
for line in sys.stdin:
    r=json.loads(line)
    method=r["method"]
    params=r.get("params",{})
    if method=="initialize":
        assert not initialized
        assert params["clientInfo"]["name"]=="codex-free-plus-history"
        result={"userAgent":"fixture"}
    elif method=="initialized":
        assert "id" not in r
        initialized=True
        continue
    elif method=="thread/read":
        assert initialized and params=={"threadId":"selected","includeTurns":False}
        result={"thread":{"id":"selected","ephemeral":False,
                "cwd":os.path.dirname(os.getcwd()) if mode=="foreign" else os.getcwd()}}
    elif method=="thread/turns/list":
        assert initialized and params["threadId"]=="selected"
        assert params["limit"]==4 and params["sortDirection"]=="asc" and params["itemsView"]=="full"
        if mode=="approval":
            print(json.dumps({"id":900,"method":"item/commandExecution/requestApproval","params":{}}),flush=True)
            continue
        if params.get("cursor") is None:
            result={"data":[turn("t1",[
                item("userMessage","u1",content=[{"type":"text","text":"missed prompt 42"},{"type":"localImage","path":"private-fixture-image"}]),
                item("agentMessage","a1",text="live answer 42",phase="final_answer"),
                item("reasoning","r1",text="excluded-reasoning-fixture"),
                item("commandExecution","c1",aggregatedOutput="excluded-command-fixture")])],
                "nextCursor":"page-two"}
            if mode=="summary":
                result["data"][0]["itemsView"]="summary"
        else:
            assert params["cursor"]=="page-two"
            result={"data":[turn("t2",[item("agentMessage","a2",text="recovered final 42 é 🚀",phase="final_answer")],"failed"),
                            {"id":"active","status":"inProgress","itemsView":"full","items":[item("agentMessage","partial",text="excluded-active-fixture")]}],
                    "nextCursor":"page-two" if mode=="repeat" else None}
            if mode=="finished":
                result["data"][1]["status"]="completed"
                result["data"][1]["items"][0]["text"]="newly finished turn 43"
            if mode=="stale":
                print(json.dumps({"id":r["id"],"error":{"code":-32602,"message":"invalid cursor"}}),flush=True)
                continue
    else:
        raise AssertionError("Unexpected method; read-only fixture")
    print(json.dumps({"id":r["id"],"result":result}),flush=True)
'''


def exercise(binary, root, key, port, session, phase):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    index = 1
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR") if k in os.environ}
    env.update({k: str(root) for k in ("HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP", "CODEX_HOME")})

    def rpc(method, params, notification=False):
        nonlocal index
        index += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = index
        conn.request("POST", "/mcp", json.dumps(request), headers)
        response = conn.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert len(body) <= 1024 * 1024
        if notification:
            assert response.status in (200, 202, 204)
            return None
        assert response.status == 200
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        data = json.loads(body)
        assert data["id"] == index
        return data["result"]

    def recall(args, denied=False):
        r = rpc("tools/call", {"name": "recall", "arguments": {"scope": "transcript", **args}})
        assert bool(r.get("isError", False)) == denied, r
        if denied:
            return None
        text = "\n".join(c["text"] for c in r["content"] if c.get("type") == "text")
        assert r["structuredContent"]["content"] == text
        if "output_tokens" in args:
            assert len(json.dumps(r["structuredContent"], ensure_ascii=False, separators=(",", ":")).encode()) <= args["output_tokens"] * 4
        return json.loads(text)

    def cli(*args, stdin=None, success=True):
        r = subprocess.run([str(binary), "context-history", *args, "--work-dir", str(root),
                            "--config", str(root / "config.json")], input=stdin,
                           capture_output=True, text=True, env=env, cwd=root, timeout=45)
        assert (r.returncode == 0) == success, (r.returncode, r.stderr)
        for private in ("missed prompt 42", "live answer 42", "recovered final 42", "excluded-reasoning-fixture",
                        "excluded-command-fixture", "excluded-active-fixture", "private-fixture-image"):
            assert private not in r.stdout and private not in r.stderr
        return [json.loads(line) for line in r.stdout.splitlines() if line.strip()]

    def backfill(mode="ok", *args, success=True, confirm=True):
        fake = root / ("fixture-codex-" + mode)
        fake.write_text("#!/usr/bin/env python3\n" + FAKE.replace("__MODE__", repr(mode)), encoding="utf-8")
        fake.chmod(0o700)
        flags = ["--confirm"] if confirm else []
        return cli("backfill-codex", "--thread", "selected", "--codex-bin", str(fake), *flags, *args, success=success)

    def status():
        return recall({"conversation": "codex-items:selected", "capture_status": True})

    try:
        rpc("notifications/initialized", {}, notification=True)
        if phase == "initial":
            assert status()["messages"] == 0
            backfill("ok", success=False, confirm=False)
            backfill("foreign", success=False)
            backfill("approval", success=False)
            backfill("summary", success=False)
            assert status()["messages"] == 0
            event = {"method": "item/completed", "params": {"threadId": "selected", "turnId": "t1",
                     "item": {"type": "agentMessage", "id": "a1", "phase": "final_answer", "text": "live answer 42"}}}
            assert cli("capture-codex", "--thread", "selected", "--confirm",
                       stdin=json.dumps(event) + "\n")[0]["inserted"] == 1
            page = backfill("ok", "--max-pages", "1")[0]
            assert page["inserted"] == 1 and page["unchanged"] == 1
            assert page["next_cursor"] == "page-two" and not page["history_exhausted"]
            assert page["ignored_items"] == 2 and page["skipped_nontext_parts"] == 1
            assert status()["messages"] == 2
            tracked = backfill("ok", "--resume", "--max-pages", "1")[0]
            assert tracked["checkpointed"] and tracked["next_cursor"] == "page-two"
            assert status()["backfill"]["has_continuation"]
            assert status()["backfill"]["pages_committed"] == 1
            assert backfill("repeat", success=False)[0]["unchanged"] == 2
            assert status()["messages"] == 2
        else:
            assert status()["messages"] == 2
            page = backfill("ok", "--cursor", "page-two")[0]
            assert page["inserted"] == 1 and page["history_exhausted"]
            assert page["skipped_active_turns"] == 1 and page["non_success_turns"] == 1
            pages = backfill()
            assert len(pages) == 2 and sum(p["inserted"] for p in pages) == 0
            assert sum(p["unchanged"] for p in pages) == 3
            assert status()["messages"] == 3
            # The prior process's progress survives a separate authenticated
            # server restart. The active page must not be skipped permanently.
            before = status()["backfill"]
            assert before["pages_committed"] == 1 and before["has_continuation"]
            backfill("stale", "--resume", success=False)
            assert status()["backfill"] == before
            blocked = backfill("ok", "--resume")
            assert len(blocked) == 1
            assert blocked[0]["blocked_on_active"] and not blocked[0]["history_exhausted"]
            assert blocked[0]["next_cursor"] == "page-two"
            assert status()["backfill"]["blocked_on_active"]
            complete = backfill("finished", "--resume")
            assert len(complete) == 1
            assert complete[0]["history_exhausted"] and complete[0]["inserted"] == 1
            assert status()["backfill"]["last_sweep_exhausted"]
            assert status()["messages"] == 4
            # An exhausted sweep starts at the beginning next time.
            assert len(backfill("finished", "--resume")) == 2
            assert status()["backfill"]["pages_committed"] == 2
            # Explicit restart also begins at the first page.
            assert backfill("finished", "--restart", "--max-pages", "1")[0]["next_cursor"] == "page-two"
            assert status()["backfill"]["pages_committed"] == 1
            ranked = recall({"terms":["recovered final 42"],"ranked":True})
            assert ranked["ranking"] == "bm25" and not ranked["more_matches"]
            results = recall({"queries": [{"terms":["missed prompt 42"]}, {"terms":["live answer 42"]},
                                         {"terms":["recovered final 42"]}], "output_tokens": 1024})["pages"]
            queries = [{"conversation": "codex-items:selected", "message_id": p["messages"][0]["message_id"], "value_offset": 0}
                       for p in results]
            bodies = recall({"queries": queries, "output_tokens": 1024})["pages"]
            assert [p["value"] for p in bodies] == ["missed prompt 42", "live answer 42", "recovered final 42 é 🚀"]
            for excluded in ("private-fixture-image", "excluded-reasoning-fixture", "excluded-command-fixture", "excluded-active-fixture"):
                assert recall({"query": excluded})["messages"] == []
            recall({"queries": [queries[0], {"conversation":"codex-items:selected","message_id":"missing"}]}, denied=True)
            cli("delete", "--conversation", "codex-items:selected", "--confirm")
            assert status()["messages"] == 0 and "backfill" not in status()
    finally:
        conn.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/codex-free")
    binary = parser.parse_args().binary.resolve(strict=True)
    if os.name == "nt":
        raise SystemExit("Synthetic shebang executable fixture requires POSIX; Windows app-server runtime not verified")
    with tempfile.TemporaryDirectory(prefix="cfplus-backfill-") as tmp:
        for phase in ("initial", "restore"):
            measure(binary, fixture_dir=tmp,
                    fixture_config={"memory": {"dir": str(Path(tmp) / "state"), "transcriptsEnabled": True}},
                    after_initialize=lambda root, key, port, session: exercise(binary, root, key, port, session, phase))
    print("Authenticated Codex backfill smoke: read-only methods, consent/scope, full pages, restart/resume, live identity reconciliation, cursor cycle rejection, exclusions and batched recall passed")
