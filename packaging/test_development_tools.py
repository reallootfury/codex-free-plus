import unittest
import json
from pathlib import Path
import tempfile
import os

from development_tools import report, merge_config, review_summary, provision_plan, install_reviewed, local_lookup, main, desktop_provision_plan, install_desktop_reviewed, desktop_failure, package_choices, select_package_plan
from unittest.mock import patch
import subprocess
import sys
import io
from unittest.mock import MagicMock


class DevelopmentToolsTests(unittest.TestCase):
    def test_connection_inventory_discovers_distinct_configs_and_redacts_credentials(self):
        from development_tools import connection_inventory
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory).resolve()
            base = home / ".codex-free"
            base.mkdir()
            first = base / "codex.config.json"
            second = base / "roblox.config.json"
            first.write_text(json.dumps({"openaiTunnel":{"tunnelId":"tunnel_"+"a"*32,
                             "apiKeyRef":"file:/private-reference"}}), encoding="utf-8")
            second.write_text(json.dumps({"openaiTunnel":{"tunnelId":"tunnel_"+"z"*32,
                              "apiKeyRef":"env:PRIVATE_NAME"}, "mcpServers":{"Roblox_Studio":{"command":"private-command"}}}), encoding="utf-8")
            (base / "unrelated.config.json").write_text('{"secret":"private-value"}', encoding="utf-8")
            with patch("development_tools.Path.home", return_value=home):
                rows = connection_inventory([str(first), str(first)])
            self.assertEqual([row["path"] for row in rows], [str(first), str(second)])
            self.assertEqual(rows[1]["tunnel"], "tunnel_" + "z"*32)
            self.assertEqual(rows[1]["integrations"], ["Roblox_Studio"])
            self.assertTrue(rows[0]["credential"])
            for value in ("private-reference", "PRIVATE_NAME", "private-command", "private-value"):
                self.assertNotIn(value, json.dumps(rows))

    def test_combined_connection_inspection_reuses_selected_read(self):
        from development_tools import connection_inventory, connection_inspection, mcp_inventory, config_read
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            first, second = root / "first.json", root / "second.json"
            first.write_text("{}", encoding="utf-8")
            second.write_text(json.dumps({"mcpServers": {"Roblox_Studio": {"command": "private-command"}},
                                          "openaiTunnel": {"tunnelId": "tunnel_" + "a"*32,
                                                           "apiKeyRef": "env:PRIVATE_KEY"}}), encoding="utf-8")
            paths = [str(first), str(second), str(second)]
            expected = {"connections": connection_inventory(paths, discover=False),
                        "inventory": mcp_inventory(str(second), local_names=True)}
            with patch("development_tools.config_read", wraps=config_read) as read:
                combined = connection_inspection(paths, str(second), discover=False)
                self.assertEqual(read.call_count, 2)
            self.assertEqual(combined, expected)
            self.assertNotIn("private-command", json.dumps(combined))
            self.assertNotIn("PRIVATE_KEY", json.dumps(combined))
            with self.assertRaises(ValueError):
                connection_inspection([str(first)], str(second), discover=False)
            second.unlink()
            report = connection_inspection(paths, str(second), discover=False)
            self.assertIsNotNone(report["inventory"]["issue"])
            self.assertFalse(report["connections"][1]["readable"])

    def test_connection_refresh_cache_rechecks_paths_and_only_reparses_changes(self):
        from development_tools import connection_inspection, connection_inventory
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            first, second = root / "first.json", root / "second.json"
            first.write_text('{"mcpServers":{"Alpha":{"command":"private-1"}}}', encoding="utf-8")
            second.write_text('{"mcpServers":{"Bravo":{"command":"private-2"}}}', encoding="utf-8")
            paths = [str(first), str(second)]
            cache = {}
            initial = connection_inspection(paths, str(first), discover=False, cache=cache)
            initial["connections"][0]["integrations"].clear()
            initial["inventory"]["rows"].clear()
            with patch("development_tools.json.loads", wraps=json.loads) as parse:
                repeated = connection_inspection(paths, str(first), discover=False, cache=cache)
                self.assertEqual(parse.call_count, 0)
                self.assertEqual(repeated["connections"][0]["integrations"], ["Alpha"])
                self.assertEqual(len(repeated["inventory"]["rows"]), 1)

                replacement = root / "replace.json"
                replacement.write_text('{"mcpServers":{"Delta":{"command":"private-3"}}}', encoding="utf-8")
                info = second.stat()
                os.utime(replacement, ns=(info.st_atime_ns, info.st_mtime_ns))
                replacement.replace(second)
                updated = connection_inspection(paths, str(second), discover=False, cache=cache)
                self.assertEqual(parse.call_count, 1)
                self.assertEqual(updated["connections"][1]["integrations"], ["Delta"])
                self.assertEqual(updated["inventory"]["names"], ["Delta"])
                self.assertNotIn("private-3", repr(cache))

                second.unlink()
                rows = connection_inventory(paths, discover=False, cache=cache)
                self.assertFalse(rows[1]["readable"])
                self.assertNotIn(str(second), cache)
                self.assertEqual(parse.call_count, 1)

    def test_connection_inventory_discovers_standard_nested_mac_config(self):
        from development_tools import connection_inventory, connection_display_name
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory).resolve()
            base = home / ".codex-free" / "plus-local"
            base.mkdir(parents=True)
            standard = base / "mac-settings.json"
            fixture = json.dumps({"openaiTunnel": {"tunnelId": "tunnel_" + "a" * 32,
                                                   "apiKeyRef": "env:FIXTURE_KEY"}})
            standard.write_text(fixture, encoding="utf-8")
            (base / "unrelated-settings.json").write_text(fixture, encoding="utf-8")
            with patch("development_tools.Path.home", return_value=home):
                rows = connection_inventory([])
                self.assertEqual([row["path"] for row in rows], [str(standard)])
                self.assertEqual(connection_display_name(rows[0]), "Codex-Free-Plus")
                self.assertEqual(connection_inventory([str(standard)]), rows)
                self.assertEqual(connection_inventory([], discover=False), [])

    def test_connection_display_name_and_local_key(self):
        from development_tools import connection_display_name, local_connection_key
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            config = root / "roblox.config.json"
            key = root / "fixture.key"
            key.write_text("synthetic_test_key\n", encoding="utf-8")
            if os.name != "nt":
                key.chmod(0o600)
            identifier = "tunnel_" + "b"*32
            config.write_text(json.dumps({"openaiTunnel": {"tunnelId": identifier,
                              "apiKeyRef": "file:" + str(key)}}), encoding="utf-8")
            row = {"path": str(config), "integrations": ["Roblox_Studio"]}
            self.assertEqual(connection_display_name(row), "Roblox Studio")
            self.assertEqual(connection_display_name(row, "My Roblox"), "My Roblox")
            self.assertEqual(local_connection_key(config, identifier), "synthetic_test_key")
            with self.assertRaises(ValueError):
                local_connection_key(config, "tunnel_" + "a"*32)
            if os.name != "nt":
                key.chmod(0o644)
                with self.assertRaises(ValueError):
                    local_connection_key(config, identifier)
            config.write_text(json.dumps({"openaiTunnel": {"tunnelId": identifier,
                              "apiKeyRef": "env:FIXTURE_REVEAL_KEY"}}), encoding="utf-8")
            with patch.dict(os.environ, {"FIXTURE_REVEAL_KEY": "synthetic_env_key"}):
                self.assertEqual(local_connection_key(config, identifier), "synthetic_env_key")

    def test_local_tunnel_setup_reference_and_stale_revision(self):
        from development_tools import mcp_editor
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text('{"apiKey":"old-fixture","allowedCommands":["git"],"mcpServers":{"Example":{"command":"fixture"}}}', encoding="utf-8")
            loaded = mcp_editor(path, {"action": "tunnel-load"})
            self.assertEqual(loaded["fields"]["legacy"], "true")
            self.assertNotIn("old-fixture", json.dumps(loaded))
            request = {"action": "tunnel-save", "revision": loaded["revision"],
                       "tunnelId": "tunnel_" + "z"*32, "apiKeyRef": "env:FIXTURE_KEY"}
            with self.assertRaises(ValueError):
                mcp_editor(path, request)
            request["removeLegacy"] = True
            self.assertTrue(mcp_editor(path, request)["saved"])
            config = json.loads(path.read_text(encoding="utf-8"))
            self.assertNotIn("apiKey", config)
            self.assertEqual(config["openaiTunnel"]["apiKeyRef"], "env:FIXTURE_KEY")
            self.assertEqual(config["allowedCommands"], ["git"])
            self.assertIn("Example", config["mcpServers"])
            self.assertEqual(len(list(path.parent.glob("*.pre-tunnel-setup.*.bak"))), 1)
            with self.assertRaises(ValueError):
                mcp_editor(path, request)

    def test_local_tunnel_setup_new_key_is_separate_and_never_returned(self):
        from development_tools import mcp_editor
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory).resolve()
            path = home / "new.json"
            with patch("development_tools.Path.home", return_value=home):
                loaded = mcp_editor(path, {"action": "tunnel-load"})
                self.assertEqual(loaded["revision"], "missing")
                request = {"action": "tunnel-save", "revision": loaded["revision"],
                           "tunnelId": "tunnel_" + "a"*32, "key": "synthetic_runtime_key"}
                result = mcp_editor(path, request)
                self.assertTrue(result["saved"])
                self.assertNotIn(request["key"], json.dumps(result))
                config = json.loads(path.read_text(encoding="utf-8"))
                self.assertNotIn(request["key"], json.dumps(config))
                ref = config["openaiTunnel"]["apiKeyRef"]
                key_file = Path(ref[5:])
                self.assertEqual(key_file.read_text(encoding="utf-8"), request["key"] + "\n")
                if os.name != "nt":
                    self.assertEqual(key_file.stat().st_mode & 0o777, 0o600)
                loaded = mcp_editor(path, {"action": "tunnel-load"})
                self.assertEqual(loaded["fields"]["apiKeyRef"], ref)
                self.assertNotIn(request["key"], json.dumps(loaded))
                request.update(revision=loaded["revision"], key="synthetic_replacement_key")
                mcp_editor(path, request)
                self.assertEqual(key_file.read_text(encoding="utf-8"), "synthetic_runtime_key\n")
                self.assertNotEqual(json.loads(path.read_text(encoding="utf-8"))["openaiTunnel"]["apiKeyRef"], ref)

    def test_generic_remote_setup_does_not_modify_existing_entries(self):
        from development_tools import mcp_editor
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text('{"mcpServers":{"Existing":{"command":"fixture"}}}', encoding="utf-8")
            before = path.read_bytes()
            remote = mcp_editor(path, {"action": "load", "name": "Remote", "preset": "http"})
            self.assertEqual(remote["fields"]["transport"], "http")
            existing = mcp_editor(path, {"action": "load", "name": "Existing", "preset": "http"})
            self.assertEqual(existing["fields"]["transport"], "stdio")
            github = mcp_editor(path, {"action": "load", "name": "GitHub", "preset": "github"})["fields"]
            self.assertEqual(github["url"], "https://api.githubcopilot.com/mcp/readonly")
            self.assertEqual(github["disabled"], "true")
            playwright = mcp_editor(path, {"action": "load", "name": "Playwright", "preset": "playwright"})["fields"]
            self.assertIn("@playwright/mcp@latest", json.loads(playwright["args"]))
            self.assertEqual(playwright["disabled"], "true")
            self.assertEqual(path.read_bytes(), before)

    def test_local_inventory_names_are_opt_in_and_bounded(self):
        from development_tools import mcp_editor, mcp_inventory
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text(json.dumps({"mcpServers": {
                "Example": {"command": "private-command", "env": {"TOKEN": "private-value"}},
                "x" * 129: {"command": "private-command"},
                "Roblox_Studio": {"command": "private-command"},
            }}), encoding="utf-8")
            public = mcp_inventory(path)
            self.assertNotIn("names", public)
            self.assertNotIn("Example", json.dumps(public))
            local = mcp_inventory(path, local_names=True)
            self.assertEqual(local["names"], ["Example", None, "Roblox_Studio"])
            self.assertEqual(mcp_editor(path, {"action": "inspect"}), local)
            self.assertEqual(mcp_editor(path, {"action": "list"})["names"], ["Example", "Roblox_Studio"])
            self.assertNotIn("private-command", json.dumps(local))
            self.assertNotIn("private-value", json.dumps(local))

    def test_mcp_editor_unchanged_save_preserves_implicit_defaults(self):
        from development_tools import mcp_editor
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            original = {"mcpServers": {"Example": {"command": "fixture", "env": {"TOKEN": "local"}}}}
            path.write_text(json.dumps(original), encoding="utf-8")
            before = path.read_bytes()
            loaded = mcp_editor(path, {"action": "load", "name": "Example"})
            request = {"action": "save", "name": "Example", "revision": loaded["revision"], "fields": loaded["fields"]}
            result = mcp_editor(path, request)
            self.assertTrue(result["unchanged"])
            self.assertFalse(result["restart_required"])
            self.assertEqual(path.read_bytes(), before)
            self.assertEqual(list(path.parent.glob("*.bak")), [])
            loaded["fields"]["disabled"] = "true"
            result = mcp_editor(path, request)
            self.assertTrue(result["restart_required"])
            spec = json.loads(path.read_text(encoding="utf-8"))["mcpServers"]["Example"]
            self.assertEqual(spec, {**original["mcpServers"]["Example"], "disabled": True})

    def test_local_mcp_editor_round_trip_preserves_unrelated_configuration(self):
        from development_tools import mcp_editor, mcp_inventory
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            original = {"openaiTunnel": {"apiKeyRef": "env:PRIVATE"}, "allowedCommands": ["git"],
                        "mcpServers": {"Other": {"command": "unchanged", "env": {"KEY": "private-value"}}}}
            path.write_text(json.dumps(original), encoding="utf-8")
            before = path.read_bytes()
            with patch("development_tools.platform.system", return_value="Darwin"), \
                 patch("development_tools.subprocess.Popen", side_effect=AssertionError("executed command")), \
                 patch("socket.getaddrinfo", side_effect=AssertionError("queried DNS")):
                entry = mcp_editor(path, {"action": "load", "name": "Roblox_Studio", "preset": True})
                self.assertFalse(entry["exists"])
                self.assertEqual(entry["fields"]["command"], "/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP")
                self.assertEqual(path.read_bytes(), before)
                req = {"action": "save", "name": "Roblox_Studio", "revision": entry["revision"], "fields": entry["fields"]}
                self.assertTrue(mcp_editor(path, req)["restart_required"])
                current = json.loads(path.read_text(encoding="utf-8"))
                self.assertEqual(current["openaiTunnel"], original["openaiTunnel"])
                self.assertEqual(current["allowedCommands"], original["allowedCommands"])
                self.assertEqual(current["mcpServers"]["Other"], original["mcpServers"]["Other"])
                self.assertEqual(current["mcpServers"]["Roblox_Studio"]["command"], entry["fields"]["command"])
                self.assertEqual(mcp_editor(path, {"action": "list"})["names"], ["Other", "Roblox_Studio"])
                with self.assertRaises(ValueError):
                    mcp_editor(path, req)
                other = mcp_editor(path, {"action": "load", "name": "Other"})
                self.assertTrue(other["protected"])
                self.assertNotIn("private-value", json.dumps(other))
                other["fields"]["disabled"] = "true"
                mcp_editor(path, {"action": "save", "name": "Other", "revision": other["revision"], "fields": other["fields"]})
                self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["mcpServers"]["Other"]["env"], {"KEY": "private-value"})
                self.assertNotIn("private-value", json.dumps(mcp_inventory(path)))
                loaded = mcp_editor(path, {"action": "load", "name": "Roblox_Studio"})
                mcp_editor(path, {"action": "remove", "name": "Roblox_Studio", "revision": loaded["revision"]})
                self.assertEqual(mcp_editor(path, {"action": "list"})["names"], ["Other"])
                self.assertIn(before, [file.read_bytes() for file in path.parent.glob("*.bak")])

    def test_local_mcp_editor_http_validation_and_platform_preset(self):
        from development_tools import mcp_editor
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text("{}", encoding="utf-8")
            with patch("development_tools.platform.system", return_value="Windows"):
                preset = mcp_editor(path, {"action": "load", "name": "Roblox_Studio", "preset": True})
                self.assertEqual(preset["fields"]["command"], "cmd.exe")
                self.assertEqual(json.loads(preset["fields"]["args"]), ["/c", r"%LOCALAPPDATA%\Roblox\mcp.bat"])
            with patch("development_tools.platform.system", return_value="Linux"), self.assertRaises(ValueError):
                mcp_editor(path, {"action": "load", "name": "Roblox_Studio", "preset": True})
            entry = mcp_editor(path, {"action": "load", "name": "Remote"})
            fields = entry["fields"]
            fields.update(transport="http", url="https://example.invalid/mcp", bearerTokenEnvVar="MCP_TOKEN", mode="catalog", tools='["read"]', startupTimeoutSec="5")
            request = {"action": "save", "name": "Remote", "revision": entry["revision"], "fields": fields}
            for url in ("http://example.invalid/mcp", "https://user:password@example.invalid/mcp", "file:///tmp/mcp"):
                fields["url"] = url
                with self.assertRaises(ValueError):
                    mcp_editor(path, request)
                self.assertEqual(path.read_bytes(), b"{}")
            fields["url"] = "https://example.invalid/mcp"
            mcp_editor(path, request)
            spec = json.loads(path.read_text(encoding="utf-8"))["mcpServers"]["Remote"]
            self.assertEqual(spec["bearerTokenEnvVar"], "MCP_TOKEN")
            self.assertEqual(spec["tools"], ["read"])
            self.assertEqual(spec["startupTimeoutSec"], 5)
            self.assertNotIn("command", spec)

    def test_combined_review_explains_every_missing_command_and_reuses_lookup(self):
        from development_tools import command_review
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory).resolve() / "config.json"
            config.write_text('{"allowedCommands":["git"]}')
            probes = []
            def lookup(name):
                probes.append(name)
                return {"brew": "/opt/homebrew/bin/brew", "git": "/usr/bin/git"}.get(name)
            before = config.read_bytes()
            review = command_review(config, "Darwin", "performance", lookup, selected=["rg"])
            rows = {row["command"]: row for row in review["rows"]}
            self.assertEqual(rows["rg"]["package"], "ripgrep")
            self.assertEqual(rows["fd"]["package"], "fd")
            self.assertEqual(rows["git"]["action"], "Ready")
            self.assertIsNone(rows["xcodebuild"]["package"])
            self.assertEqual(rows["xcodebuild"]["action"], "Manual setup / PATH")
            self.assertEqual(review["plan"]["packages"], ["ripgrep"])
            self.assertEqual(review["plan"]["selected"], ["rg"])
            self.assertEqual(len(probes), len(set(probes)))
            self.assertEqual(config.read_bytes(), before)
            blocked = command_review(config, "Darwin", "performance", lambda _: None)
            self.assertEqual(blocked["rows"][0]["action"], "Installer unavailable")
            linux_brew = provision_plan("Linux", "performance", lambda name: "/opt/linuxbrew/bin/brew" if name == "brew" else None)
            self.assertNotIn("swift-format", linux_brew["requested_commands"])
            self.assertNotIn("swift-format", linux_brew["packages"])

    def test_gui_inventory_is_catalog_only_and_read_only(self):
        from development_tools import inventory_rows
        result = report("Windows", ["git", "node", "private-custom-name"],
                        lambda name: {"git": "git.exe", "rg": "rg.exe",
                                      "python": r"C:\Users\fixture\WindowsApps\python.exe"}.get(name))
        rows = {row["command"]: row for row in inventory_rows(result)}
        self.assertNotIn("private-custom-name", rows)
        self.assertEqual(rows["git"]["permission"], "Allowed")
        self.assertEqual(rows["rg"]["permission"], "Not granted")
        self.assertEqual(rows["node"]["availability"], "Not found")
        self.assertEqual(rows["node"]["permission"], "Allowed")
        self.assertEqual(rows["python"]["availability"], "Unverified alias")
        self.assertEqual(rows["python"]["permission"], "Not granted")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text('{"allowedCommands":["private-custom-name"],"other":"private-value"}')
            original = path.read_bytes()
            with patch("sys.argv", ["development_tools.py", "--config", str(path), "--inventory"]), \
                 patch("sys.stdout", new_callable=io.StringIO) as output:
                main()
                self.assertNotIn("private-", output.getvalue())
                self.assertTrue(json.loads(output.getvalue()))
            self.assertEqual(path.read_bytes(), original)

    def test_mcp_inventory_reports_only_configured_metadata_without_execution(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "private-config.json"
            path.write_text(json.dumps({"mcpServers": {
                "private-local-name": {"command": "private-command", "args": ["private-arg"],
                                       "env": {"private-env": "private-value"}, "cwd": "private-cwd"},
                "private-remote-name": {
                    "disabled": True, "type": "Streamable_HTTP", "mode": "gateway",
                    "url": "https://private-host.invalid/private-path?key=private-token",
                    "bearerTokenEnvVar": "private-bearer-env",
                    "httpHeaders": {"private-header": "private-header-value"},
                    "envHttpHeaders": {"private-other-header": "private-header-env"},
                    "tools": ["private-allow1", "private-allow2"],
                    "disabledTools": ["private-exclusion"], "startupTimeoutSec": 0,
                    "toolTimeoutSec": 2.5,
                },
                "private-invalid-name": {
                    "disabled": "private-flag", "command": "private-command", "url": "private-url",
                    "mode": "private-mode", "tools": [False], "disabledTools": {},
                    "startupTimeoutSec": True, "toolTimeoutSec": -1,
                },
            }}), encoding="utf-8")
            original = path.read_bytes()
            with patch("sys.argv", ["development_tools.py", "--config", str(path), "--mcp-inventory"]), \
                 patch("sys.stdout", new_callable=io.StringIO) as output, \
                 patch("development_tools.subprocess.Popen", side_effect=AssertionError("launched process")), \
                 patch("socket.getaddrinfo", side_effect=AssertionError("queried DNS")):
                self.assertIsNone(main())
            self.assertNotIn("private-", output.getvalue())
            report = json.loads(output.getvalue())
            self.assertEqual(report, {"total": 3, "truncated": False, "issue": None, "rows": [
                {"index": 1, "enabled": True, "transport": "stdio", "exposure": "direct",
                 "allow_count": None, "exclude_count": 0, "startup_timeout": "default",
                 "tool_timeout": "default", "issue": None},
                {"index": 2, "enabled": False, "transport": "http", "exposure": "gateway",
                 "allow_count": 2, "exclude_count": 1, "startup_timeout": "configured",
                 "tool_timeout": "configured", "issue": None},
                {"index": 3, "enabled": None, "transport": "unknown", "exposure": "unknown",
                 "allow_count": None, "exclude_count": None, "startup_timeout": "invalid",
                 "tool_timeout": "invalid", "issue": "The enabled setting is invalid."},
            ]})
            self.assertEqual(path.read_bytes(), original)
            self.assertEqual(list(path.parent.iterdir()), [path])

    def test_mcp_inventory_recognizes_only_the_fixed_roblox_preset(self):
        from development_tools import mcp_inventory
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text(json.dumps({"mcpServers": {
                "Roblox_Studio": {"command": "private-command"},
                "Roblox_Studio-private-token": {"command": "private-command"},
            }}), encoding="utf-8")
            result = mcp_inventory(path)
            self.assertEqual(result["rows"][0]["preset"], "Roblox Studio")
            self.assertNotIn("preset", result["rows"][1])
            self.assertNotIn("private-", json.dumps(result))

    def test_mcp_inventory_is_bounded_and_sanitizes_config_errors(self):
        from development_tools import CONFIG_LIMIT, mcp_inventory

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "private-config.json"
            for raw in (b"[]", b'{"private-key":1,"private-key":2}',
                        b'\xffprivate-value', b" " * (CONFIG_LIMIT + 1),
                        b'{"mcpServers": ["private-value"]}'):
                with self.subTest(length=len(raw)):
                    path.write_bytes(raw)
                    report = mcp_inventory(path)
                    self.assertEqual(report["rows"], [])
                    self.assertIsNotNone(report["issue"])
                    self.assertNotIn("private-", json.dumps(report))
            path.write_text('{"mcpServers":null,"other":"private-value"}', encoding="utf-8")
            self.assertEqual(mcp_inventory(path), {"rows": [], "total": 0, "truncated": False, "issue": None})
            specs = {f"private-server-{i}": {"command": "private-command"} for i in range(130)}
            path.write_text(json.dumps({"mcpServers": specs}), encoding="utf-8")
            report = mcp_inventory(path)
            self.assertEqual(report["total"], 130)
            self.assertTrue(report["truncated"])
            self.assertEqual([row["index"] for row in report["rows"]], list(range(1, 129)))

    def test_mcp_inventory_cannot_combine_with_config_writes(self):
        with patch("sys.argv", ["development_tools.py", "--config", "private", "--mcp-inventory", "--apply"]), \
             patch("sys.stderr", new_callable=io.StringIO) as error, \
             patch("development_tools.merge_config", side_effect=AssertionError("entered a write path")):
            with self.assertRaises(SystemExit) as invalid:
                main()
        self.assertEqual(invalid.exception.code, 2)
        self.assertIn("--mcp-inventory requires --config and is read-only", error.getvalue())
        self.assertNotIn("private", error.getvalue())

    def test_mcp_inventory_explains_individual_configuration_issues(self):
        from development_tools import mcp_inventory

        rows = [
            ({"url": "https://private.invalid/", "type": "sse"}, "unknown",
             "The transport settings are missing or inconsistent."),
            ({"command": "private-tool", "httpHeaders": {"Authorization": "private-token"}},
             "stdio", "The stdio transport has HTTP settings."),
            ({"url": "https://private.invalid/", "cwd": "private-directory"},
             "http", "The HTTP transport has stdio settings."),
            ({"command": "private-tool", "mode": []}, "stdio", "The exposure mode is invalid."),
            ({"command": "private-tool", "disabledTools": [7]}, "stdio", "The tool filters are invalid."),
            ({"command": "private-tool", "toolTimeoutSec": 2**64}, "stdio", "A timeout setting is invalid."),
            (False, "unknown", "The integration settings must be an object."),
        ]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory).resolve() / "config.json"
            path.write_text(json.dumps({"mcpServers": {str(i): row[0] for i, row in enumerate(rows)}}), encoding="utf-8")
            result = mcp_inventory(path)
        self.assertNotIn("private-", json.dumps(result))
        self.assertEqual([(row["transport"], row["issue"]) for row in result["rows"]],
                         [(transport, issue) for _, transport, issue in rows])

    def test_streamed_installer_combines_output_and_reports_exit(self):
        from development_tools import stream_install_step
        chunks = []
        args = [sys.executable, "-u", "-c",
                "import os,sys; os.write(1,b'installing\\n'); os.write(2,b'authorization failed\\n'); sys.exit(1)"]
        with self.assertRaises(subprocess.CalledProcessError) as failure:
            stream_install_step(args, output=chunks.append, stdin=subprocess.DEVNULL,
                                shell=False, check=True)
        self.assertEqual(failure.exception.returncode, 1)
        actual = "".join(chunks[1:])
        self.assertIn("installing\n", actual)
        self.assertIn("authorization failed\n", actual)
        self.assertIn("Process exited with code 1", actual)

    def test_llvm_repair_preserves_user_path_and_never_changes_machine_key(self):
        if os.name != "nt":
            self.skipTest("Windows registry contract")
        from development_tools import repair_llvm_path
        import winreg
        registry = MagicMock(wraps=winreg)
        for name in ("HKEY_CURRENT_USER", "KEY_QUERY_VALUE", "KEY_SET_VALUE", "REG_SZ", "REG_EXPAND_SZ"):
            setattr(registry, name, getattr(winreg, name))
        registry.CreateKeyEx = MagicMock()
        registry.QueryValueEx = MagicMock(return_value=(r"C:\Existing;%LOCALAPPDATA%\Tools;", winreg.REG_EXPAND_SZ))
        registry.SetValueEx = MagicMock()
        key = registry.CreateKeyEx.return_value.__enter__.return_value
        with patch.dict(sys.modules, {"winreg": registry}), \
             patch("development_tools.llvm_path_repair", return_value=r"C:\Program Files\LLVM\bin"), \
             patch("development_tools.refresh_windows_path") as refresh, \
             patch("development_tools.local_lookup", return_value=lambda name: r"C:\Program Files\LLVM\bin\clang.exe"):
            with self.assertRaisesRegex(ValueError, "changed"):
                repair_llvm_path(r"C:\Unreviewed")
            registry.SetValueEx.assert_not_called()
            repair_llvm_path(r"C:\Program Files\LLVM\bin")
            registry.CreateKeyEx.assert_called_once_with(winreg.HKEY_CURRENT_USER, "Environment", 0,
                                                    winreg.KEY_QUERY_VALUE | winreg.KEY_SET_VALUE)
            registry.SetValueEx.assert_called_once_with(key, "Path", 0, winreg.REG_EXPAND_SZ,
                r"C:\Existing;%LOCALAPPDATA%\Tools;C:\Program Files\LLVM\bin")
            refresh.assert_called_once()

    def test_desktop_linux_plan_binds_elevation_and_confirmation(self):
        paths = {"apt-get": "/usr/bin/apt-get", "sudo": "/usr/bin/sudo", "pkexec": "/usr/bin/pkexec"}
        plan = desktop_provision_plan("Linux", "build", paths.get, wsl=False)
        self.assertEqual(plan["steps"][0][:6], ["/usr/bin/pkexec", "/usr/bin/apt-get", "--no-install-recommends", "--no-remove", "--assume-yes", "install"])
        calls = []
        def execute(args, **kwargs):
            calls.append(args)
            self.assertFalse(kwargs["shell"])
            self.assertEqual(kwargs["stdin"], subprocess.DEVNULL)
        with patch("development_tools.platform.release", return_value="linux"):
            with self.assertRaisesRegex(ValueError, "changed"):
                install_desktop_reviewed({**plan, "steps": [["unreviewed"]]}, which=paths.get, run=execute)
            self.assertEqual(calls, [])
            self.assertTrue(install_desktop_reviewed(plan, which=paths.get, run=execute))
        self.assertEqual(calls, plan["steps"])
        del paths["pkexec"]
        self.assertEqual(desktop_provision_plan("Linux", "build", paths.get)["steps"][0][:3], ["/usr/bin/sudo", "-n", "/usr/bin/apt-get"])
        paths = {"dnf": "/usr/bin/dnf", "pkexec": "/usr/bin/pkexec"}
        self.assertIn("--assumeyes", desktop_provision_plan("Linux", "build", paths.get, wsl=False)["steps"][0])
        paths["dnf"] = "/home/fixture/bin/dnf"
        self.assertTrue(desktop_provision_plan("Linux", "build", paths.get)["blocked"])

    def test_wsl_uses_cached_sudo_without_spawning_terminal_and_reports_failure(self):
        paths = {"apt-get": "/usr/bin/apt-get", "sudo": "/usr/bin/sudo", "pkexec": "/usr/bin/pkexec"}
        plan = desktop_provision_plan("Linux", "build", paths.get, wsl=True)
        self.assertEqual(plan["steps"][0][:3], ["/usr/bin/sudo", "-n", "/usr/bin/apt-get"])
        self.assertIn("WSL", desktop_failure("install", subprocess.CalledProcessError(1, plan["steps"][0])))
        paths["x-terminal-emulator"] = "/usr/bin/x-terminal-emulator"
        plan = desktop_provision_plan("Linux", "build", paths.get, wsl=True)
        self.assertEqual(plan["steps"][0][:3], ["/usr/bin/sudo", "-n", "/usr/bin/apt-get"])

    def test_retired_native_ipc_is_not_a_cli_entry_point(self):
        helper = Path(__file__).resolve().with_name("development_tools.py")
        result = subprocess.run([sys.executable, "-I", "-B", str(helper), "--desktop-request"],
                                input=b"{}", capture_output=True, check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"unrecognized arguments", result.stderr)

    def test_winget_noop_continues_but_still_requires_path(self):
        paths = {"winget": r"C:\fixture\winget.exe"}
        plan = desktop_provision_plan("Windows", "build", paths.get, selected=["rg", "cmake"])
        calls = []
        def execute(args, **kwargs):
            calls.append(args)
            if "BurntSushi.ripgrep.MSVC" in args:
                raise subprocess.CalledProcessError(-1978335189, args)
            paths["cmake"] = r"C:\fixture\cmake.exe"
        self.assertEqual(install_desktop_reviewed(plan, which=paths.get, run=execute), ["rg"])
        self.assertEqual(calls, plan["steps"])
        failure = subprocess.CalledProcessError(-1978334975, plan["steps"][0])
        self.assertIn("0x8A150101", desktop_failure("install", failure))
        self.assertIn("BurntSushi.ripgrep.MSVC", desktop_failure("install", failure))
        with self.assertRaises(subprocess.CalledProcessError):
            install_desktop_reviewed(desktop_provision_plan("Windows", "build", paths.get, selected=["rg"]),
                                     which=paths.get, run=lambda *a, **k: (_ for _ in ()).throw(failure))

    def test_desktop_windows_keeps_agreements_and_skips_unmapped(self):
        paths = {"winget": r"C:\fixture\winget.exe", "git": r"C:\fixture\git.exe"}
        plan = desktop_provision_plan("Windows", "essential", paths.get)
        self.assertNotIn("Git.Git", plan["packages"])
        self.assertTrue(all("--accept-package-agreements" not in step for step in plan["steps"]))
        self.assertTrue(all("--disable-interactivity" in step and "--silent" in step for step in plan["steps"]))
        self.assertTrue(all("--accept-source-agreements" not in step for step in plan["steps"]))
        if os.name == "nt":
            calls = []
            def execute(args, **kwargs):
                calls.append(args)
                self.assertEqual(kwargs["creationflags"], subprocess.CREATE_NO_WINDOW)
                self.assertEqual(kwargs["stdin"], subprocess.DEVNULL)
                self.assertEqual(kwargs["stdout"], subprocess.DEVNULL)
                self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
            install_desktop_reviewed(plan, which=paths.get, run=execute)
            self.assertEqual(calls, plan["steps"])

    def test_checklist_narrowing_matches_fresh_install_plan(self):
        for system, manager, manager_path in (
                ("Windows", "winget", r"C:\fixture\winget.exe"),
                ("Darwin", "brew", "/opt/homebrew/bin/brew"),
                ("Linux", "apt-get", "/usr/bin/apt-get")):
            with self.subTest(system=system):
                paths = {manager: manager_path, "sudo": "/usr/bin/sudo", "git": "/usr/bin/git"}
                plan = desktop_provision_plan(system, "performance", paths.get)
                groups = package_choices(plan)
                selected = [package for package, names in groups if "node" in names or "rg" in names]
                narrowed = select_package_plan(plan, selected)
                self.assertEqual(narrowed, desktop_provision_plan(system, "performance", paths.get,
                                    selected=narrowed["selected"]))
                self.assertNotIn("git", narrowed["selected"])
                self.assertEqual(set(narrowed["packages"]), set(selected))
                with self.assertRaisesRegex(ValueError, "reviewed"):
                    select_package_plan(plan, ["unreviewed"])

    def test_targeted_provisioning_is_small_and_deduplicated(self):
        paths = {"brew": "/opt/homebrew/bin/brew", "git": "/usr/bin/git"}
        plan = provision_plan("Darwin", "performance", paths.get,
                              selected=["npm", "node", "npm", "git"])
        self.assertEqual(plan["packages"], ["node"])
        self.assertEqual(plan["requested_commands"], ["git", "node", "npm"])
        self.assertEqual(plan["selected"], ["git", "node", "npm"])
        with self.assertRaisesRegex(ValueError, "not mapped"):
            provision_plan("Darwin", "essential", paths.get, selected=["sccache"])
        with self.assertRaisesRegex(ValueError, "not mapped"):
            provision_plan("Darwin", "performance", paths.get, selected=["arbitrary-package"])

    def test_targeted_install_rechecks_only_requested_tools(self):
        paths = {"brew": "/opt/homebrew/bin/brew"}
        plan = provision_plan("Darwin", "performance", paths.get, selected=["rg"])
        def execute(args, **kwargs):
            self.assertEqual(args, ["/opt/homebrew/bin/brew", "install", "ripgrep"])
            paths["rg"] = "/opt/homebrew/bin/rg"
        self.assertEqual(install_reviewed(plan, which=paths.get, run=execute), [])

    def test_targeted_lookup_does_not_probe_unrelated_commands(self):
        probes = []
        def lookup(name):
            probes.append(name)
            return {"brew": "/opt/homebrew/bin/brew", "rg": "/usr/bin/rg"}.get(name)
        plan = provision_plan("Darwin", "performance", lookup, selected=["rg"])
        self.assertEqual(probes, ["brew", "rg"])
        self.assertEqual(plan["packages"], [])
        self.assertEqual(plan["remaining_unmapped"], [])
        probes.clear()
        self.assertEqual(install_reviewed(plan, which=lookup), [])
        self.assertEqual(probes, ["brew", "rg", "rg"])

    def test_targeted_permission_review_cannot_add_unrelated_tools(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
            available = lambda name: name in {"git", "rg", "clang", "cargo"}
            reviewed = merge_config(path, "Darwin", which=available, review=True, candidates=["rg"])
            self.assertEqual(reviewed["suggested_additions"], ["rg"])
            merge_config(path, "Darwin", apply=True, which=available,
                         expected=reviewed["review_token"], candidates=["rg"])
            self.assertEqual(json.loads(path.read_bytes())["allowedCommands"], ["git", "rg"])

    def test_roblox_review_is_scoped_to_game_development_tools(self):
        from development_tools import command_review
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
            paths = {"brew": "/opt/homebrew/bin/brew", "git": "/usr/bin/git",
                     "rojo": "/opt/homebrew/bin/rojo", "blender": "/opt/homebrew/bin/blender",
                     "luau": "/opt/homebrew/bin/luau", "cargo": "/usr/bin/cargo"}
            result = command_review(path, "Darwin", "roblox", paths.get)
            rows = {row["command"]: row for row in result["rows"]}
            self.assertEqual(rows["rojo"]["permission"], "Not granted")
            self.assertEqual(rows["blender"]["availability"], "Found on PATH")
            self.assertNotIn("cargo", rows)
            self.assertNotIn("rojo", result["plan"]["packages"])
            self.assertIn("wally", result["plan"]["packages"])
            self.assertNotIn("rust", result["plan"]["packages"])
            self.assertEqual(path.read_text(), '{"allowedCommands":["git"]}')

    def test_web_review_excludes_roblox_and_native_build_tools(self):
        from development_tools import command_review
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
            result = command_review(path, "Darwin", "web", lambda name: "/usr/bin/" + name)
            names = {row["command"] for row in result["rows"]}
            self.assertIn("node", names)
            self.assertIn("typescript-language-server", names)
            self.assertNotIn("rojo", names)
            self.assertNotIn("cargo", names)

    def test_roblox_asset_tools_are_reviewed_without_automatic_grants(self):
        from development_tools import command_review, command_catalog
        names = set("ffmpeg ffprobe magick git-lfs assimp gltf-transform basisu sox soxi "
                    "opusenc opusdec fonttools pyftsubset optipng jpegoptim gifsicle "
                    "potrace resvg fswatch watchexec pngquant oxipng vips cwebp dwebp".split())
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            original = '{"allowedCommands":["git"],"port":8766}'
            path.write_text(original, encoding="utf-8")
            for system in ("Darwin", "Windows", "Linux"):
                self.assertLessEqual(len(command_catalog(system)), 128)
                result = command_review(path, system, "roblox", lambda name:
                                        "/usr/bin/" + name if name in names else None)
                rows = {row["command"]: row for row in result["rows"]}
                self.assertTrue(names.issubset(rows))
                self.assertTrue(all(rows[name]["availability"] == "Found on PATH"
                                    and rows[name]["permission"] == "Not granted"
                                    for name in names))
            self.assertEqual(path.read_text(), original)

    def test_all_tools_review_combines_categories_without_duplicate_commands(self):
        from development_tools import command_review, command_catalog
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
            for system in ("Darwin", "Windows", "Linux"):
                result = command_review(path, system, "all", lambda name: None)
                names = [row["command"] for row in result["rows"]]
                self.assertEqual(set(names), set(command_catalog(system)))
                self.assertEqual(len(names), len(set(names)))
                self.assertTrue({"cargo", "rojo", "luau", "typescript-language-server"}.issubset(names))
                self.assertNotIn("bash", names)
            plan = provision_plan("Darwin", "all", lambda name: "/opt/homebrew/bin/brew" if name == "brew" else None)
            self.assertTrue({"rojo", "rust", "ripgrep"}.issubset(plan["packages"]))
            self.assertEqual(len(plan["packages"]), len(set(plan["packages"])))
            self.assertEqual(path.read_text(), '{"allowedCommands":["git"]}')

    def test_copy_permission_candidates_preserves_target_and_ignores_unknowns(self):
        from development_tools import copied_command_candidates
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp).resolve() / "source.json"
            target = source.with_name("target.json")
            source.write_text('{"allowedCommands":["git","rojo","unknown","bash"],"port":3000}', encoding="utf-8")
            target.write_text('{"allowedCommands":["git"],"port":8766,"mcpServers":{"Roblox_Studio":{}}}', encoding="utf-8")
            candidates = copied_command_candidates(source, "Darwin")
            self.assertEqual(set(candidates), {"git", "rojo"})
            lookup = lambda name: "/usr/bin/" + name
            reviewed = merge_config(target, "Darwin", which=lookup, candidates=candidates, review=True)
            self.assertEqual(reviewed["suggested_additions"], ["rojo"])
            merge_config(target, "Darwin", apply=True, which=lookup, candidates=candidates,
                         expected=reviewed["review_token"])
            self.assertEqual(json.loads(target.read_text()),
                             {"allowedCommands":["git","rojo"],"port":8766,"mcpServers":{"Roblox_Studio":{}}})
            self.assertEqual(json.loads(source.read_text())["port"], 3000)

    def test_permission_editor_requires_exact_review_and_installed_selection(self):
        from development_tools import permission_editor
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            original = {"allowedCommands":["git"], "port":8766, "mcpServers":{"Example":{}}}
            path.write_text(json.dumps(original), encoding="utf-8")
            lookup = lambda name: "/opt/homebrew/bin/" + name if name in {"git", "rojo", "luau", "blender"} else None
            result = permission_editor(path, "Darwin", {"action":"review","commands":["rojo","luau"]}, lookup)
            self.assertEqual(json.loads(path.read_text()), original)
            for names in (["missing"], ["bash"], ["wally"], ["git"], ["rojo","rojo"]):
                with self.assertRaises(ValueError):
                    permission_editor(path, "Darwin", {"action":"review","commands":names}, lookup)
            changed = {**original, "port":9000}
            path.write_text(json.dumps(changed), encoding="utf-8")
            with self.assertRaises(ValueError):
                permission_editor(path, "Darwin", {"action":"apply","commands":result["commands"],"revision":result["revision"]}, lookup)
            self.assertEqual(json.loads(path.read_text()), changed)
            path.write_text(json.dumps(original), encoding="utf-8")
            saved = permission_editor(path, "Darwin", {"action":"apply","commands":result["commands"],"revision":result["revision"]}, lookup)
            self.assertTrue(saved["saved"])
            self.assertEqual(json.loads(path.read_text()), {**original,"allowedCommands":["git","rojo","luau"]})
            self.assertEqual(json.loads(path.with_name("config.json.pre-development-tools.bak").read_text()), original)

    def test_windows_build_profile_offers_rust_without_forced_sdk(self):
        paths = {"winget": r"C:\fixture\winget.exe"}
        plan = provision_plan("Windows", "build", paths.get, selected=["cargo", "rustc"])
        self.assertEqual(plan["packages"], ["Rustlang.Rustup"])
        self.assertEqual(plan["requested_commands"], ["cargo", "rustc"])
        self.assertIn("Rustlang.Rustup", plan["steps"][0])
        self.assertNotIn("--accept-package-agreements", plan["steps"][0])

    def test_windows_extra_performance_tools_are_mapped(self):
        plan = provision_plan("Windows", "performance",
            lambda name: r"C:\fixture\winget.exe" if name == "winget" else None,
            selected=["fd", "jq", "ruff", "shellcheck"])
        self.assertEqual(plan["packages"], ["sharkdp.fd", "jqlang.jq", "astral-sh.ruff", "koalaman.shellcheck"])
        self.assertFalse(plan["remaining_unmapped"])
        self.assertEqual(len(plan["steps"]), 4)

    def test_provision_profiles_group_shared_packages_and_skip_present(self):
        paths = {"brew": "/opt/homebrew/bin/brew", "git": "/usr/bin/git", "python3": "/usr/bin/python3"}
        essential = provision_plan("Darwin", "essential", paths.get)
        self.assertEqual(essential["packages"], ["node", "ripgrep"])
        self.assertEqual(essential["steps"], [["/opt/homebrew/bin/brew", "install", "node", "ripgrep"]])
        full = provision_plan("Darwin", "performance", paths.get)
        self.assertEqual(full["packages"].count("rust"), 1)
        self.assertIn("sccache", full["packages"])
        self.assertNotIn("sccache", essential["packages"])

    def test_linux_plan_never_updates_repository_or_removes_packages(self):
        paths = {"apt-get": "/usr/bin/apt-get", "sudo": "/usr/bin/sudo"}
        plan = provision_plan("Linux", "build", paths.get)
        self.assertEqual(plan["steps"][0][:5], ["/usr/bin/sudo", "/usr/bin/apt-get", "--no-install-recommends", "--no-remove", "install"])
        self.assertNotIn("update", plan["steps"][0])
        self.assertNotIn("-y", plan["steps"][0])
        self.assertIn("ninja-build", plan["packages"])
        del paths["sudo"]
        self.assertTrue(provision_plan("Linux", "build", paths.get)["blocked"])
        self.assertTrue(provision_plan("Linux", "build", paths.get, elevated=True)["steps"])
        paths["dnf"] = "/usr/bin/dnf"
        self.assertTrue(provision_plan("Linux", "build", paths.get)["blocked"])

    def test_windows_alias_and_exact_packages(self):
        paths = {"winget": r"C:\Users\fixture\AppData\Local\Microsoft\WindowsApps\winget.exe",
                 "python": r"C:\Users\fixture\AppData\Local\Microsoft\WindowsApps\python.exe",
                 "git": r"C:\Program Files\Git\cmd\git.exe"}
        plan = provision_plan("Windows", "essential", paths.get)
        self.assertEqual(plan["packages"], ["Python.Python.3.13", "OpenJS.NodeJS.LTS", "BurntSushi.ripgrep.MSVC"])
        self.assertTrue(all(step[1:3] == ["install", "--id"] and step[-4:] == ["--exact", "--source", "winget", "--no-upgrade"] for step in plan["steps"]))
        paths["winget"] = r"C:\fixture\winget.cmd"
        self.assertTrue(provision_plan("Windows", "essential", paths.get)["blocked"])

    def test_stale_plan_and_partial_install_are_not_retried(self):
        paths = {"winget": r"C:\fixture\winget.exe"}
        plan = provision_plan("Windows", "essential", paths.get)
        calls = []
        def fail(args, **kwargs):
            calls.append((args, kwargs))
            raise subprocess.CalledProcessError(1, args)
        with self.assertRaises(subprocess.CalledProcessError):
            install_reviewed(plan, which=paths.get, run=fail)
        self.assertEqual(len(calls), 1)
        self.assertFalse(calls[0][1]["shell"])
        self.assertTrue(calls[0][1]["check"])
        paths["git"] = r"C:\fixture\git.exe"
        with self.assertRaisesRegex(ValueError, "changed"):
            install_reviewed(plan, which=paths.get, run=fail)
        self.assertEqual(len(calls), 1)

    def test_successful_package_receipt_requires_fresh_discovery(self):
        paths = {"brew": "/opt/homebrew/bin/brew"}
        plan = provision_plan("Darwin", "essential", paths.get)
        calls = []
        def execute(args, **kwargs):
            calls.append(args)
            self.assertEqual(kwargs["env"]["HOMEBREW_NO_INSTALL_UPGRADE"], "1")
            paths.update({"git": "/usr/bin/git", "python3": "/usr/bin/python3", "node": "/usr/local/bin/node"})
        self.assertEqual(install_reviewed(plan, which=paths.get, run=execute), ["npm", "rg"])
        self.assertEqual(len(calls), 1)

    def test_lookup_uses_absolute_path_snapshot_once_per_inventory(self):
        with patch("development_tools.local_lookup", return_value=lambda n: n == "git") as lookup:
            report("Linux", [])
            self.assertEqual(lookup.call_count, 1)
            provision_plan("Linux", "essential")
            self.assertEqual(lookup.call_count, 2)

    def test_local_cli_refuses_noninteractive_install(self):
        helper = Path(__file__).resolve().with_name("development_tools.py")
        result = subprocess.run([sys.executable, "-I", "-B", str(helper), "--provision",
                                 "essential", "--install"], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"local interactive terminal", result.stderr)

    def test_cli_permission_merge_is_separate_from_installation(self):
        class Terminal(io.StringIO):
            def isatty(self):
                return True
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "config.json"
            original = b'{"allowedCommands":["git"],"exec":{"mode":"allowlist"}}'
            path.write_bytes(original)
            paths = {"brew": "/opt/homebrew/bin/brew", "git": "/usr/bin/git",
                     "python3": "/usr/bin/python3", "node": "/usr/local/bin/node",
                     "npm": "/usr/local/bin/npm", "rg": "/usr/local/bin/rg"}
            args = ["development_tools.py", "--provision", "essential", "--install", "--config", str(path)]
            with patch("development_tools.platform.system", return_value="Darwin"), \
                    patch("development_tools.local_lookup", return_value=paths.get), \
                    patch("development_tools.sys.argv", args), \
                    patch("development_tools.sys.stdin", Terminal()), \
                    patch("development_tools.sys.stdout", Terminal()), \
                    patch("development_tools.install_reviewed", return_value=["rg"]) as install, \
                    patch("builtins.input", side_effect=AssertionError("must not ask for permissions after incomplete setup")):
                self.assertEqual(main(), 1)
                install.assert_called_once()
            self.assertEqual(path.read_bytes(), original)
            with patch("development_tools.platform.system", return_value="Darwin"), \
                    patch("development_tools.local_lookup", return_value=paths.get), \
                    patch("development_tools.sys.argv", args), \
                    patch("development_tools.sys.stdin", Terminal()), \
                    patch("development_tools.sys.stdout", Terminal()), \
                    patch("development_tools.install_reviewed", return_value=[]), \
                    patch("builtins.input", return_value="no") as confirm:
                main()
                confirm.assert_called_once()
            self.assertEqual(path.read_bytes(), original)
            with patch("development_tools.platform.system", return_value="Darwin"), \
                    patch("development_tools.local_lookup", return_value=paths.get), \
                    patch("development_tools.sys.argv", args), \
                    patch("development_tools.sys.stdin", Terminal()), \
                    patch("development_tools.sys.stdout", Terminal()), \
                    patch("development_tools.install_reviewed", return_value=[]), \
                    patch("builtins.input", return_value="ALLOW"):
                main()
            self.assertEqual(json.loads(path.read_bytes())["allowedCommands"], ["git", "node", "npm", "python3", "rg"])
            self.assertEqual(path.with_name("config.json.pre-development-tools.bak").read_bytes(), original)

    def test_merge_preserves_existing_policy_and_only_installed_candidates(self):
        result = report("Linux", ["git", "custom-build", "git"],
                        which=lambda name: "/synthetic/" + name if name in
                        {"git", "rustc", "cmake", "sudo", "strace"} else None)
        self.assertEqual(result["suggested_additions"], ["rustc", "cmake", "strace"])
        self.assertEqual(result["merged_allowed_commands"], ["git", "custom-build", "rustc", "cmake", "strace"])
        self.assertNotIn("sudo", result["installed_candidates"])
        self.assertFalse(result["policy_changed"])

    def test_native_tools_are_platform_specific(self):
        for system, expected in [("Windows", "dumpbin"), ("Darwin", "xctrace"), ("Linux", "perf")]:
            result = report(system, [], which=lambda _: True)
            self.assertIn(expected, result["installed_candidates"])
            self.assertEqual(len(result["installed_candidates"]), len(set(result["installed_candidates"])))

    def test_readiness_distinguishes_policy_path_and_store_aliases(self):
        paths = {"git": r"C:\Program Files\Git\cmd\git.exe",
                 "python": r"C:\Users\fixture\AppData\Local\Microsoft\WindowsApps\python.exe",
                 "rustc": r"C:\toolchain\rustc.exe"}
        result = report("Windows", ["git", "python", "node"], which=paths.get)
        self.assertEqual(result["ready_candidates"], ["git"])
        self.assertEqual(result["suggested_additions"], ["rustc"])
        self.assertEqual(result["unverified_candidates"], ["python"])
        self.assertEqual(result["allowed_not_found"], ["node"])
        self.assertNotIn("python", result["installed_candidates"])
        self.assertNotIn("python", result["suggested_additions"])
        self.assertIn("WindowsApps", review_summary(result))
        self.assertIn("node", review_summary(result))
        self.assertIn("running bridge", review_summary(result))

    def test_no_additions_does_not_hide_missing_software(self):
        result = report("Darwin", ["git", "node"], which=lambda n: n == "git")
        self.assertEqual(result["suggested_additions"], [])
        self.assertIn("node", result["allowed_not_found"])
        self.assertIn("Not found on this PATH", review_summary(result))
        self.assertIn("No new permissions proposed", review_summary(result))
        self.assertNotIn("everything", review_summary(result).lower())

    def test_invalid_allowlist_rejected(self):
        for value in (None, {}, [None], [""], ["x"*257], ["git"]*4097):
            with self.assertRaises(ValueError):
                report("Linux", value, which=lambda _: True)

    def test_operator_merge_preserves_unrelated_values_and_original(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "fixture.json"
            original = {"allowedCommands": ["git", "custom-build"], "exec": {"mode": "allowlist"},
                        "memory": {"transcriptsEnabled": False}, "fixture": {"unknown": 123}}
            raw = json.dumps(original).encode()
            path.write_bytes(raw)
            if os.name != "nt":
                path.chmod(0o600)
            available = lambda name: name in {"git", "rustc", "sudo"}
            dry = merge_config(path, "Linux", which=available)
            self.assertFalse(dry["policy_changed"])
            self.assertEqual(path.read_bytes(), raw)
            result = merge_config(path, "Linux", apply=True, which=available)
            self.assertTrue(result["policy_changed"])
            self.assertEqual(result["suggested_additions"], ["rustc"])
            self.assertEqual(json.loads(path.read_bytes()), {**original, "allowedCommands": ["git", "custom-build", "rustc"]})
            self.assertEqual(path.with_name("fixture.json.pre-development-tools.bak").read_bytes(), raw)
            if os.name != "nt":
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertFalse(merge_config(path, "Linux", apply=True, which=available)["policy_changed"])
            second_raw = path.read_bytes()
            second = merge_config(path, "Linux", apply=True, which=lambda _: True)
            self.assertTrue(second["policy_changed"])
            self.assertEqual(path.with_name(second["backup_name"]).read_bytes(), second_raw)
            self.assertEqual(path.with_name("fixture.json.pre-development-tools.bak").read_bytes(), raw)

    def test_invalid_configuration_preserved(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "fixture.json"
            for raw in (b'{"allowedCommands":null}', b'{"exec":{},"exec":{}}', b'{"value":NaN}'):
                path.write_bytes(raw)
                with self.assertRaises(ValueError):
                    merge_config(path, "Linux", apply=True, which=lambda _: True)
                self.assertEqual(path.read_bytes(), raw)
            path.write_text("{}", encoding="utf-8")
            result = merge_config(path, "Linux", which=lambda name: name == "rustc")
            self.assertIn("cargo", result["merged_allowed_commands"])
            self.assertIn("rustc", result["merged_allowed_commands"])

    def test_approval_rejects_changed_configuration_or_discovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp).resolve() / "fixture.json"
            path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
            available = lambda name: name in {"git", "rustc"}
            reviewed = merge_config(path, "Linux", which=available, review=True)
            token = reviewed["review_token"]
            with self.assertRaisesRegex(ValueError, "changed"):
                merge_config(path, "Linux", apply=True, which=lambda _: True, expected=token)
            path.write_text('{"allowedCommands":["git"],"port":12345}', encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "changed"):
                merge_config(path, "Linux", apply=True, which=available, expected=token)
            self.assertFalse(path.with_name("fixture.json.pre-development-tools.bak").exists())


if __name__ == "__main__":
    unittest.main()
