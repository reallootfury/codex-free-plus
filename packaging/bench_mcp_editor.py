"""Local synthetic MCP editor benchmark; no servers or credentials are used."""
import argparse
import json
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

from development_tools import mcp_editor


def invoke(helper, path, request=None):
    mode = "--mcp-editor" if request is not None else "--mcp-inventory"
    completed = subprocess.run([sys.executable, "-I", "-B", str(helper), "--config", str(path), mode],
                               input=json.dumps(request).encode() if request is not None else b"",
                               capture_output=True, check=True, timeout=10)
    result = json.loads(completed.stdout)
    assert not result.get("error"), result.get("error")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-blob", help="Git blob of an earlier helper for unchanged-save comparison")
    parser.add_argument("--trials", type=int, default=12)
    parser.add_argument("--inventory-flow", choices=("separate", "combined"),
                        help="Benchmark equivalent local inventory and names retrieval")
    args = parser.parse_args()
    assert 2 <= args.trials <= 100
    helper = Path(__file__).resolve().with_name("development_tools.py")
    fixture = json.dumps({"fixture": "x" * (512 * 1024), "mcpServers": {
        f"Fixture_{i}": {"command": "synthetic-mcp-server"} for i in range(64)}}).encode()
    with tempfile.TemporaryDirectory(prefix="cf-mcp-editor-") as directory:
        root = Path(directory).resolve()
        if args.inventory_flow:
            path = root / "inventory.json"
            path.write_bytes(fixture)
            for _ in range(args.trials):
                if args.inventory_flow == "separate":
                    inventory = invoke(helper, path)
                    names = invoke(helper, path, {"action": "list"})["names"]
                else:
                    inventory = invoke(helper, path, {"action": "inspect"})
                    names = inventory["names"]
                assert inventory["total"] == 64 and names == [f"Fixture_{i}" for i in range(64)]
            return
        previous = None
        if args.baseline_blob:
            previous = root / "previous_helper.py"
            previous.write_bytes(subprocess.check_output(["git", "cat-file", "blob", args.baseline_blob]))
        measurements = {"save_then_inspect": [], "save_with_snapshot": []}
        if previous:
            measurements.update(previous_unchanged_save=[], optimized_unchanged_save=[])
        for index in range(args.trials):
            results = {}
            order = list(measurements)
            if index % 2:
                order.reverse()
            for mode in order:
                path = root / f"{mode}-{index}.json"
                path.write_bytes(fixture)
                loaded = mcp_editor(path, {"action": "load", "name": "Fixture_0"})
                request = {"action": "save", "name": "Fixture_0", "revision": loaded["revision"],
                           "fields": loaded["fields"]}
                if mode.startswith("save_"):
                    request["fields"]["disabled"] = "true"
                start = time.perf_counter_ns()
                result = invoke(previous if mode == "previous_unchanged_save" else helper, path, request)
                if mode == "save_then_inspect":
                    inventory = invoke(helper, path)
                else:
                    inventory = result["inventory"]
                measurements[mode].append((time.perf_counter_ns() - start) / 1_000_000)
                assert result["saved"] and inventory["total"] == 64
                results[mode] = {key: value for key, value in inventory.items() if key != "names"}
                if mode == "optimized_unchanged_save":
                    assert result["unchanged"] and path.read_bytes() == fixture
            assert results["save_then_inspect"] == results["save_with_snapshot"]
            if previous:
                assert results["previous_unchanged_save"] == results["optimized_unchanged_save"]
        print(json.dumps({"trials_per_case": args.trials, "fixture_bytes": len(fixture),
                          "median_ms": {name: round(statistics.median(values), 3)
                                        for name, values in measurements.items()}}, indent=2))


if __name__ == "__main__":
    main()
