"""Compare two reads per connection with one combined read using synthetic data."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from development_tools import connection_inspection, connection_inventory, mcp_inventory, tunnel_editor


def separate(paths):
    rows = []
    for path in dict.fromkeys(paths):
        report = mcp_inventory(path, local_names=True)
        fields = tunnel_editor(path, {"action": "tunnel-load"})["fields"]
        rows.append({"path": path, "tunnel": fields["tunnelId"],
                     "credential": bool(fields["apiKeyRef"]),
                     "integrations": report["names"][:8], "total": report["total"],
                     "readable": True})
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=("separate", "combined", "overview-separate", "overview-combined",
                                           "overview-cached", "desktop-separate", "desktop-combined"), required=True)
    parser.add_argument("--trials", type=int, default=4)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cf-connection-inventory-") as folder:
        root = Path(folder).resolve()
        paths = []
        for index in range(2 if args.mode.startswith("desktop-") else 16):
            path = root / f"fixture-{index}.json"
            fixture = {"openaiTunnel": {"tunnelId": "tunnel_" + f"{index:032x}",
                                        "apiKeyRef": "env:FIXTURE_TOKEN"},
                       "mcpServers": {f"Fixture_{n}": {"command": "fixture"} for n in range(32)},
                       "padding": "x" * (512 * 1024)}
            path.write_text(json.dumps(fixture), encoding="utf-8")
            paths.append(str(path))
        if args.mode.startswith("desktop-"):
            selected = paths[0]
            helper = Path(__file__).with_name("development_tools.py").resolve()
            env = dict(os.environ, HOME=str(root), USERPROFILE=str(root))
            def invoke(arguments, request=None):
                result = subprocess.run([sys.executable, "-I", "-B", str(helper), *arguments],
                                        input=request, capture_output=True, text=True, env=env,
                                        timeout=15, check=True)
                return json.loads(result.stdout)
            expected = {"connections": connection_inventory(paths, discover=False),
                        "inventory": mcp_inventory(selected, local_names=True)}
            for _ in range(args.trials):
                if args.mode == "desktop-separate":
                    actual = {"connections": invoke(["--connection-inventory", *paths]),
                              "inventory": invoke(["--config", selected, "--mcp-editor"], '{"action":"inspect"}')}
                else:
                    actual = invoke(["--connection-inventory", *paths, "--inspect-selected", selected])
                assert actual == expected
            return
        if args.mode.startswith("overview-"):
            selected = paths[0]
            def overview_separate():
                return {"connections": connection_inventory(paths, discover=False),
                        "inventory": mcp_inventory(selected, local_names=True)}
            expected = overview_separate()
            if args.mode in ("overview-combined", "overview-cached"):
                cache = {} if args.mode == "overview-cached" else None
                operation = lambda: connection_inspection(paths, selected, discover=False, cache=cache)
            else:
                operation = overview_separate
            for _ in range(args.trials):
                assert operation() == expected
            return
        expected = separate(paths)
        assert connection_inventory(paths, discover=False) == expected
        operation = separate if args.mode == "separate" else lambda p: connection_inventory(p, discover=False)
        for _ in range(args.trials):
            assert operation(paths) == expected


if __name__ == "__main__":
    main()
