#!/usr/bin/env python3
"""Authenticated end-to-end MCP workload on an isolated synthetic repository.

Use CodSpeed exec for comparative timing. A direct invocation is a smoke test.
No production server, external service, user configuration or data is used.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import http.client
import json
from pathlib import Path
import threading

from bench_cold_start import measure


def workload(root, key, port, session):
    source = root / "src"
    source.mkdir()
    for i in range(32):
        (source / f"f{i}.rs").write_text(f"// workload_marker_{i}\n" + "fn fixture() {}\n" * 256)
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session

    def rpc(connection, method, params, request_id=None):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if request_id is not None:
            request["id"] = request_id
        connection.request("POST", "/mcp", json.dumps(request), headers)
        response = connection.getresponse()
        body = response.read(1024 * 1024 + 1)
        assert len(body) <= 1024 * 1024, "response exceeded fixture limit"
        if request_id is None:
            assert response.status in (200, 202, 204), (response.status, body)
            return None
        assert response.status == 200, (response.status, body)
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next((line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip()), b"")
        value = json.loads(body)
        assert value.get("id") == request_id and "result" in value, value
        return value["result"]

    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        rpc(conn, "notifications/initialized", {})
        tools = rpc(conn, "tools/list", {}, 2)["tools"]
        assert {"read_file", "grep"}.issubset({t["name"] for t in tools})
    finally:
        conn.close()

    def call(connection, tool, args, marker, request_id):
        result = rpc(connection, "tools/call", {"name": tool, "arguments": args}, request_id)
        assert not result.get("isError", False), result
        body = "\n".join(c.get("text", "") for c in result["content"] if c.get("type") == "text")
        assert marker in body, (tool, marker, body[:500])

    barrier = threading.Barrier(4, timeout=10)
    def worker(index):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            barrier.wait()
            for j in range(8):
                n = index * 8 + j
                marker = f"workload_marker_{n}"
                call(conn, "read_file", {"path": f"src/f{n}.rs", "byte_offset": 0, "byte_limit": 128}, marker, 100+2*n)
                call(conn, "grep", {"pattern": marker+r"$", "path": "src", "maxResults": 4, "workers": 2}, marker, 101+2*n)
        finally:
            conn.close()

    with ThreadPoolExecutor(max_workers=4) as executor:
        list(executor.map(worker, range(4)))
    print("Authenticated MCP workload: 64 successful tool calls across four connections")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/codex-free")
    args = parser.parse_args()
    measure(args.binary.resolve(strict=True), after_initialize=workload)
