#!/usr/bin/env python3
"""Isolated durable MCP command/recovery workload for CodSpeed."""
import argparse
import http.client
import json
from pathlib import Path
import tempfile
from bench_cold_start import measure


def workload(root, key, port, session):
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    seq = 1
    def call(name, args):
        nonlocal seq
        seq += 1
        conn.request("POST", "/mcp", json.dumps({"jsonrpc":"2.0", "id":seq,"method":"tools/call",
            "params":{"name":name,"arguments":args}}), headers)
        response = conn.getresponse()
        body = response.read(1024*1024+1)
        assert response.status == 200 and len(body)<=1024*1024, body[:500]
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        value = json.loads(body)
        assert value["id"] == seq and not value["result"].get("isError",False), str(value)[:500]
        return value["result"]
    try:
        conn.request("POST", "/mcp", json.dumps({"jsonrpc":"2.0","method":"notifications/initialized"}), headers)
        r=conn.getresponse(); r.read(); assert r.status in (200,202,204)
        for i in range(24):
            recovery=f"{i:032x}"
            marker=f"journal_work_{i}"
            result=call("exec_command",{"cmd":"echo "+marker,"recovery_key":recovery,"yield_time_ms":1000})
            assert result["structuredContent"]["exit_code"]==0, result
            recovered=json.loads(call("recover_command",{"recovery_key":recovery})["content"][0]["text"])
            assert recovered["phase"]=="exited" and recovered["exit_code"]==0, recovered
            assert recovered["output"]==marker+"\n", recovered
        print("Verified 24 journaled commands and 24 durable recoveries")
    finally:
        conn.close()


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--binary",type=Path,required=True)
    args=p.parse_args()
    with tempfile.TemporaryDirectory(prefix="cfplus-journal-bench-") as root:
        measure(args.binary.resolve(strict=True),after_initialize=workload,fixture_dir=Path(root),
            fixture_config={"performance":{"commandJournal":True,"commandLogBytes":65536,"commandCacheBytes":16777216}})
