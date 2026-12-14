#!/usr/bin/env python3
"""Exercise warm catalogue search against a bounded, synthetic MCP upstream."""

import argparse
import hashlib
import http.client
import json
from pathlib import Path
import sys
import tempfile
import time

from bench_cold_start import measure


def upstream(count, startup_delay_ms, rich_source):
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        method = message["method"]
        if method == "initialize":
            if startup_delay_ms:
                time.sleep(startup_delay_ms / 1000)
            result = {"protocolVersion": message["params"]["protocolVersion"],
                      "capabilities": {"tools": {}},
                      "serverInfo": {"name": "catalogue-fixture", "version": "1"}}
            if rich_source:
                result["serverInfo"]["description"] = "Catalogue of shared read-only fixture records."
                result["instructions"] = "\n".join(
                    f"Group {group}: inspect shared records, validate artifact keys and confirm field coverage."
                    for group in range(24)
                )
        elif method == "tools/list":
            start = int(message.get("params", {}).get("cursor", 0))
            end = min(start + 1000, count)
            result = {"tools": [{"name": f"fixture_endpoint{i:05}_lookup",
                                  "description": "Inspect shared records in the synthetic catalogue.",
                                  "inputSchema": {"type": "object", "properties": {
                                      "artifactKey": {"type": "string", "description": "Key to inspect"}}}}
                                 for i in range(start, end)]}
            if end < count:
                result["nextCursor"] = str(end)
        else:
            raise ValueError("Only initialization and inventory are expected")
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)


def workload(_root, key, port, session, count, searches, mode, sources, source_searches):
    headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    digest = hashlib.sha256()
    latencies = []

    def call(request_id, tool, arguments):
        payload = json.dumps({"jsonrpc": "2.0", "id": request_id, "method": "tools/call",
                              "params": {"name": tool, "arguments": arguments}})
        started = time.perf_counter_ns()
        connection.request("POST", "/mcp", payload, headers)
        response = connection.getresponse()
        body = response.read(64 * 1024)
        elapsed = (time.perf_counter_ns() - started) / 1_000_000
        assert response.status == 200, (response.status, body[:300])
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        frame = json.loads(body)
        assert frame["id"] == request_id, frame
        result = frame["result"]
        assert not result.get("isError"), result
        return result["structuredContent"], elapsed

    try:
        connection.request("POST", "/mcp", '{"jsonrpc":"2.0","method":"notifications/initialized"}', headers)
        ready = connection.getresponse()
        assert ready.status in (200, 202, 204), ready.status
        ready.read()
        inventory, inventory_ms = call(2, "mcp_list_sources", {})
        assert inventory["total"] == sources and len(inventory["sources"]) == sources, inventory
        assert all(source["toolCount"] == count for source in inventory["sources"]), inventory
        for turn in range(source_searches):
            query = "shared coverage" if turn % 2 == 0 else "shared absentfixtureword"
            filtered, elapsed = call(turn + 3, "mcp_list_sources", {"query": query, "limit": 1})
            expected = sources if turn % 2 == 0 else 0
            assert filtered["total"] == expected and len(filtered["sources"]) == min(expected, 1), filtered
            digest.update(json.dumps(filtered, sort_keys=True, separators=(",", ":")).encode())
            latencies.append(elapsed)
        for turn in range(searches):
            index = (turn * 941 + 5) % count
            query = "shared records" if mode == "common" else f"endpoint{index:05}"
            if mode == "substring":
                query = f"point{index:05}"
            details, elapsed = call(turn + source_searches + 3, "mcp_search_tools", {"query": query, "source": "fixture", "limit": 3})
            latencies.append(elapsed)
            if mode == "common":
                assert details["total"] == count and len(details["matches"]) == 3, details
            else:
                expected = f"fixture_endpoint{index:05}_lookup"
                assert details["total"] == 1 and details["matches"][0]["toolName"] == expected, details
            digest.update(json.dumps(details, sort_keys=True, separators=(",", ":")).encode())
    finally:
        connection.close()
    print(f"Verified {searches} {mode} searches over {count} tools: {digest.hexdigest()}")
    if source_searches:
        print(f"Verified {source_searches} source filters across {sources} sources")
    print(json.dumps({"first_inventory_ms": inventory_ms}))
    if latencies:
        first = latencies[0]
        latencies.sort()
        print(json.dumps({"first_search_ms": first, **{
            f"p{p}_ms": latencies[(p * len(latencies) + 99) // 100 - 1] for p in (50, 95, 99)
        }}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--tools", type=int, default=10_000)
    parser.add_argument("--searches", type=int, default=256)
    parser.add_argument("--source-searches", type=int, default=0, help="Filter sources by shared metadata")
    parser.add_argument("--mode", choices=("sparse", "substring", "common"), default="sparse")
    parser.add_argument("--sources", type=int, default=1)
    parser.add_argument("--startup-delay-ms", type=int, default=0, help="Synthetic initialize delay per configured peer")
    parser.add_argument("--first-startup-delay-ms", type=int, help="Override the delay of the first configured peer")
    parser.add_argument("--defer-catalog-startup", action="store_true")
    parser.add_argument("--rich-source", action="store_true", help="Include shared instructions and source metadata")
    parser.add_argument("--native-only", action="store_true", help="Initialize the bridge without using the private catalogue")
    parser.add_argument("--upstream", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not (1 <= args.sources <= 16 and 3 <= args.tools and args.tools * args.sources <= 10_000
            and 0 <= args.searches <= 2048 and 0 <= args.startup_delay_ms <= 1000
            and (args.first_startup_delay_ms is None or 0 <= args.first_startup_delay_ms <= 1000)):
        parser.error("use 1..16 sources, 3..10000 total tools, 0..2048 searches and a 0..1000 ms delay")
    if not 0 <= args.source_searches <= 2048 or (args.source_searches and not args.rich_source):
        parser.error("--source-searches takes 0..2048 iterations and requires --rich-source")
    if args.upstream:
        upstream(args.tools, args.startup_delay_ms, args.rich_source)
        return
    if args.binary is None:
        parser.error("--binary is required")
    with tempfile.TemporaryDirectory(prefix="cfplus-catalogue-") as directory:
        def spec(delay):
            return {"command": sys.executable, "args": ["-B", str(Path(__file__).resolve()), "--upstream",
                    "--tools", str(args.tools), "--startup-delay-ms", str(delay),
                    *(["--rich-source"] if args.rich_source else [])], "mode": "catalog"}

        fixtures = {f"fixture_{i}": spec(args.startup_delay_ms) for i in range(1, args.sources)}
        first_delay = args.startup_delay_ms if args.first_startup_delay_ms is None else args.first_startup_delay_ms
        fixtures["fixture"] = spec(first_delay)
        config = {"mcpServers": fixtures, "performance": {"batchJobs": 4, "adaptiveWorkers": False,
                                                           "deferCatalogStartup": args.defer_catalog_startup}}
        def after_initialize(*params):
            workload(*params, args.tools, args.searches, args.mode, args.sources, args.source_searches)

        elapsed = measure(args.binary.resolve(strict=True), fixture_dir=Path(directory), fixture_config=config,
                          after_initialize=None if args.native_only else after_initialize)
        print(json.dumps({"initialize_ms": elapsed, "upstreams": args.sources,
                          "deferred": args.defer_catalog_startup}))


if __name__ == "__main__":
    main()
