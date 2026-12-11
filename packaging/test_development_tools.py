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
