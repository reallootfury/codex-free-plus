import unittest
import os
import shlex
import json
from functools import wraps
from pathlib import Path
import subprocess
import tempfile
import sys
import time
import socket
import gc
from threading import Event
from unittest.mock import patch
from control_panel import make_overrides, make_args, terminal_command, parse_report, parse_memory_report, memory_args, probe_args, parse_probe_report, default_workspace, capture_registration_args, operation_directory, default_preferences, PreferenceStore, validate_preferences, build_panel, PREF_LIMIT, PRESETS, FIELDS, PANEL_PALETTES


class ControlPanelTests(unittest.TestCase):
    def test_named_server_profiles_roundtrip_and_reject_invalid_fields(self):
        defaults = default_preferences(__file__)
        self.assertEqual(defaults["page"], "Profiles")
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            entry = {"binary": str(root / "bridge"), "project": str(root / "game"),
                     "config": str(root / "roblox.json"), "development_port": "8766"}
            profiles = {"Roblox": entry}
            value = {**defaults, "server_profiles": profiles}
            path = root / "prefs.json"
            PreferenceStore(path, defaults).save(value)
            self.assertEqual(PreferenceStore(path, defaults).value["server_profiles"], profiles)
            for invalid in ({"Roblox": {**entry, "config": "relative.json"}},
                            {"Roblox": {**entry, "development_port": "0"}},
                            {"Roblox": {**entry, "apiKey": "not-allowed"}},
                            {str(i): entry for i in range(17)}):
                with self.assertRaises(ValueError):
                    validate_preferences({**defaults, "server_profiles": invalid}, defaults)

    def test_removed_assistant_preferences_migrate_without_losing_development_settings(self):
        defaults = default_preferences(__file__)
        legacy = {**defaults, "page":"Desktop Assistant", "development_port":"3002",
                  "desktop_port":"3001", "preview_duration":"Until stopped",
                  "preview_fps":"30", "preview_transport":"png"}
        migrated = validate_preferences(legacy, defaults)
        self.assertEqual(migrated["page"], "Workspace")
        self.assertEqual(migrated["development_port"], "3002")
        self.assertFalse((set(legacy)-set(defaults)) & set(migrated))
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder)/"preferences.json"
            path.write_text(json.dumps(legacy), encoding="utf-8")
            store = PreferenceStore(path, defaults)
            self.assertEqual(store.value, migrated)
            store.save(store.value)
            self.assertEqual(set(json.loads(path.read_text(encoding="utf-8"))), set(defaults))

    def test_saved_port_preferences_and_commands(self):
        defaults = default_preferences(__file__)
        prefs = validate_preferences({**defaults,"development_port":"3002"},defaults)
        self.assertEqual(prefs["development_port"],"3002")
        for mode in ("serve","validate","quickstart"):
            args = make_args("bridge","workspace","config",mode=mode,port="3002")
            self.assertEqual(args[args.index("--port")+1],"3002")
    def test_memory_summary_separates_policy_and_unknown_counts(self):
        from control_panel import memory_health_summary
        text = memory_health_summary({"persistent_memory_enabled": True,
                    "transcripts_enabled": False, "recall_allowed": False, "browser_message_ids": 0})
        self.assertIn("Project memory: Enabled", text)
        self.assertIn("Transcript access: Disabled", text)
        self.assertIn("Effective recall: Disabled", text)
        self.assertIn("message IDs: Not inspected", text)
        self.assertIn("Effective recall: Unknown", memory_health_summary({}))
        self.assertIn("message IDs: 0", memory_health_summary({"recall_allowed": True, "browser_message_ids": 0}))
    def test_memory_summary_reports_archive_capacity_without_guessing(self):
        from control_panel import memory_health_summary
        healthy = {"recall_allowed": True, "archive_quota_bytes": 64*1024*1024,
                   "database_bytes": 2*1024*1024, "reusable_page_bytes": 4096,
                   "over_quota": False}
        summary = memory_health_summary(healthy)
        self.assertIn("Archive quota: 64.0 MiB", summary)
        self.assertIn("Database pages: 2.0 MiB", summary)
        self.assertIn("Reusable pages: 4.0 KiB", summary)
        self.assertIn("3.1%", summary)
        self.assertIn("exceeds", memory_health_summary({**healthy,
            "database_bytes": 65*1024*1024, "over_quota": True}))
        for report in ({**healthy, "recall_allowed": False},
                       {**healthy, "database_bytes": None},
                       {**healthy, "database_bytes": -1},
                       {**healthy, "database_bytes": True},
                       {**healthy, "database_bytes": 2**100}):
            self.assertIn("Page usage: Not inspected", memory_health_summary(report))
        self.assertNotIn("%", memory_health_summary({**healthy, "archive_quota_bytes": 0}))

    def test_memory_summary_distinguishes_archive_from_transcript_policy(self):
        from control_panel import memory_health_summary
        report = {"persistent_memory_enabled": True, "transcripts_enabled": False,
                  "recall_allowed": False, "archive_recall_allowed": True,
                  "archive_quota_bytes": 64*1024*1024, "database_bytes": 57344,
                  "reusable_page_bytes": 0, "browser_message_ids": 999,
                  "working": {"payload_bytes": 8192, "quota_bytes": 16384,
                              "recoverable_notes": 11, "has_plan": False,
                              "has_handoff": True, "secret": "not metadata"}}
        parsed = parse_memory_report(json.dumps(report))
        self.assertNotIn("secret", parsed["working"])
        summary = memory_health_summary(parsed)
        self.assertIn("Effective recall: Disabled", summary)
        self.assertIn("message IDs: Not inspected", summary)
        self.assertIn("Archive access: Enabled", summary)
        self.assertIn("Database pages: 56.0 KiB", summary)
        self.assertIn("Working notes: 11", summary)
        self.assertIn("Working payload: 8.0 KiB / 16.0 KiB (50.0%)", summary)
        self.assertIn("Continuation checkpoint: Present", summary)
        self.assertNotIn("999", summary)
        for invalid in (True, -1, 2**100, None):
            unknown = {**report, "working": {**report["working"], "payload_bytes": invalid}}
            text = memory_health_summary(parse_memory_report(json.dumps(unknown)))
            self.assertIn("Working payload: Not inspected", text)
        self.assertIn("Page usage: Not inspected", memory_health_summary(
            {**report, "archive_recall_allowed": False}))

    def test_install_output_bounded_and_drained(self):
        from control_panel import InstallOutput
        output = InstallOutput()
        output.append("first\r\nsecond\rthird\x00")
        self.assertEqual(output.drain(), "first\nsecond\nthird")
        self.assertEqual(output.drain(), "")
        for _ in range(100):
            output.append("x"*4096)
        output.append("final failure\n")
        result = output.drain()
        self.assertLessEqual(len(result), 32810)
        self.assertTrue(result.startswith("[Earlier pending output omitted]"))
        self.assertTrue(result.endswith("final failure\n"))
        self.assertEqual(output.drain(), "")

    def test_install_output_retains_only_visible_tail(self):
        from control_panel import InstallOutput
        from collections import deque
        marker = "[Earlier pending output omitted]\n"
        for chunks in (["x"*4096]*100+["end"], ["abc"]*40,
                       ["é"*1500, "漢"*3200, "x"*4500]*20,
                       ["x"*4096]*8+["\x00", "z"], ["small"]):
            output = InstallOutput()
            old = deque(maxlen=32)
            dropped = False
            for chunk in chunks:
                sanitized = chunk.replace("\x00", "")
                dropped |= len(sanitized)>4096 or len(old)==32
                old.append(sanitized[-4096:])
                output.append(chunk)
                self.assertLessEqual(sum(map(len, output.chunks)), 32768)
            expected = "".join(old)
            if dropped or len(expected)>32768:
                expected = marker+expected[-32768:]
            self.assertEqual(output.drain(), expected)
            output.append("fresh")
            self.assertEqual(output.drain(), "fresh")

    def test_navigation_matches_mac_and_migrates_legacy_pages(self):
        from control_panel import PAGES, format_bytes
        import re
        swift = (Path(__file__).resolve().parents[1] / "macos-app/CodexFreeApp.swift").read_text(encoding="utf-8")
        declaration = swift.split("enum Page:")[1].split("var id:")[0]
        self.assertEqual(tuple(re.findall(r'= "([^"]+)"', declaration)), PAGES)
        defaults = default_preferences(__file__)
        for old, new in (("Context & memory", "Memory"), ("Server events", "Workspace")):
            self.assertEqual(validate_preferences({**defaults, "page": old}, defaults)["page"], new)
        self.assertEqual(format_bytes(2048), "2.0 KiB")
        self.assertEqual(format_bytes(None), "Not measured")
        self.assertEqual(format_bytes(True), "Not measured")
        self.assertEqual(format_bytes(2**100), "Not measured")

    def test_desktop_version_matches_macos_bundle(self):
        import plistlib
        from control_panel import PANEL_VERSION, PANEL_BUILD, PANEL_IDENTITY
        with (Path(__file__).resolve().parents[1] / "macos-app/Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
        self.assertEqual(PANEL_VERSION, info["CFBundleShortVersionString"])
        self.assertEqual(PANEL_BUILD, info["CFBundleVersion"])
        self.assertIn(PANEL_VERSION, PANEL_IDENTITY)

    def test_inventory_status(self):
        from control_panel import inventory_status
        for availability, permission, expected in (
            ("Found on PATH", "Allowed", "ready"),
            ("Found on PATH", "Not granted", "attention"),
            ("Not found", "Allowed", "missing"),
            ("Not found", "Not granted", "missing"),
            ("Unverified alias", "Allowed", "attention"),
            ("Unverified alias", "Not granted", "attention"),
        ):
            self.assertEqual(inventory_status(dict(availability=availability, permission=permission)), expected)

    def test_palette_contrast(self):
        def luminance(hex_color):
            channels = [int(hex_color[n:n+2], 16)/255 for n in (1,3,5)]
            linear = [c/12.92 if c <= 0.04045 else ((c+0.055)/1.055)**2.4 for c in channels]
            return sum(c*w for c,w in zip(linear,(0.2126,0.7152,0.0722)))
        for theme, colors in PANEL_PALETTES.items():
            from control_panel import INVENTORY_COLORS
            for role, color in INVENTORY_COLORS[theme].items():
                with self.subTest(theme=theme, inventory=role):
                    low, high = sorted((luminance(color), luminance(colors["inset"])))
                    self.assertGreaterEqual((high+0.05)/(low+0.05), 4.5)
            for role, color in colors.items():
                with self.subTest(theme=theme, role=role):
                    self.assertEqual(color[1:3], color[3:5])
                    self.assertEqual(color[3:5], color[5:7])
            for foreground, background, minimum in (
                ("fg","surface",4.5), ("fg","selected",4.5),
                ("muted","rail",4.5), ("muted","surface",4.5),
                ("on_accent","accent",4.5), ("on_accent","hover",4.5),
                ("strong","inset",3), ("strong","surface",3),
                ("accent","selected",4.5), ("accent","surface",3),
                ("muted","canvas",4.5),
            ):
                with self.subTest(theme=theme, foreground=foreground, background=background):
                    low, high = sorted((luminance(colors[foreground]), luminance(colors[background])))
                    self.assertGreaterEqual((high+0.05)/(low+0.05), minimum)

    def test_capture_chrome_is_neutral(self):
        import re
        css = (Path(__file__).parent / "chatgpt_capture/extension/capture.css").read_text(encoding="utf-8")
        roles = ("canvas", "panel", "inset", "ink", "muted", "line", "line-strong",
                 "accent", "accent-hover", "accent-pressed", "on-accent", "active-panel", "attention-panel")
        for role in roles:
            values = re.findall(r"--" + role + r":\s*#([0-9a-f]{6});", css)
            self.assertEqual(len(values), 2, role)
            for value in values:
                self.assertEqual(value[:2], value[2:4], role)
                self.assertEqual(value[2:4], value[4:], role)
        # Check readability of both neutral controls and the two semantic
        # status colors; do not require destructive/warning ink to be gray.
        def luminance(hex_value):
            values = [int(hex_value[n:n+2], 16)/255 for n in (0, 2, 4)]
            linear = [c/12.92 if c <= 0.04045 else ((c+0.055)/1.055)**2.4 for c in values]
            return sum(c*w for c,w in zip(linear,(0.2126,0.7152,0.0722)))
        for foreground, background in (("ink","panel"), ("muted","panel"), ("muted","inset"),
                                       ("muted","canvas"), ("on-accent","accent"),
                                       ("on-accent","accent-hover"), ("on-accent","accent-pressed"),
                                       ("success","active-panel"), ("attention","attention-panel")):
            a = re.findall(r"--" + foreground + r":\s*#([0-9a-f]{6});", css)
            b = re.findall(r"--" + background + r":\s*#([0-9a-f]{6});", css)
            self.assertEqual((len(a), len(b)), (2, 2))
            for ink, paper in zip(a,b):
                lo, hi = sorted((luminance(ink), luminance(paper)))
                self.assertGreaterEqual((hi+0.05)/(lo+0.05), 4.5, (foreground,background))
        swift = (Path(__file__).resolve().parents[1] / "macos-app/CodexFreeApp.swift").read_text(encoding="utf-8")
        for role, expected in (("canvasLight",250),("canvasDark",25),("railLight",244),
                               ("railDark",22),("cardDark",34),("accentLight",38),("accentDark",224)):
            self.assertIn(f"static let {role} = Color(white: {expected}.0 / 255)", swift)

    def test_profile_and_command(self):
        values = {k:n for (k,*_), n in zip(FIELDS, PRESETS["balanced"])}
        overrides = make_overrides("balanced", values)
        self.assertNotIn("deferCatalogStartup", overrides)
        self.assertIs(make_overrides("balanced", values, catalog_startup="On first use")["deferCatalogStartup"], True)
        self.assertIs(make_overrides("balanced", values, catalog_startup="At startup")["deferCatalogStartup"], False)
        args = make_args("/tmp/space path/codex-free", "/tmp/project x", "/tmp/config.json", overrides)
        self.assertIn("--require-authentication", args)
        self.assertEqual(shlex.split(terminal_command(args)), args)
        self.assertEqual(json.loads(args[args.index("--performance-overrides")+1])["scanSlots"], 8)
        values["scanSlots"] = 0
        with self.assertRaises(ValueError):
            make_overrides("balanced", values)

    def test_powershell_literal(self):
        self.assertEqual(terminal_command(["C:\\A's\\codex-free.exe", "$env:TEST", "a;b"], True),
                         "& 'C:\\A''s\\codex-free.exe' '$env:TEST' 'a;b'")
        self.assertEqual(make_args("bin", "project", "cfg", {"x":1}, "quickstart"),
                         ["bin","quickstart","--work-dir","project","--config","cfg"])

    def test_report_filters(self):
        self.assertEqual(parse_report('log\n{"valid":true,"version":"x","readOnlyRootCount":2,"secret":"hidden"}\n'), {"version":"x","readOnlyRootCount":2})
        with self.assertRaises(ValueError):
            parse_report('{"valid":false}')

    def test_memory_report_filters(self):
        self.assertEqual(memory_args("bin", "project", "cfg"), ["bin", "context-history", "memory-health", "--work-dir", "project", "--config", "cfg"])
        self.assertEqual(parse_memory_report('{"transcripts_enabled":true,"browser_records":5,"secret":"hidden","database_bytes":"invalid"}'), {"transcripts_enabled": True, "browser_records": 5})
        with self.assertRaises(ValueError):
            parse_memory_report('{"transcripts_enabled":1}')

    def test_local_recall_probe_filters_metadata(self):
        args = probe_args("bin", "project", "cfg", "probe-fixture", "synthetic query", 8192)
        self.assertIn("--metadata-only", args)
        self.assertIn("--include-project-memory", args)
        self.assertNotIn("synthetic query", args)
        self.assertNotIn("--transcript-access", args)
        self.assertEqual(operation_directory(args, "probe"), "project")
        for query in ("", " ", "\0", "😀"*257):
            with self.assertRaises(ValueError):
                probe_args("bin", "project", "cfg", "probe-fixture", query, 8192)
        value = {"local_only": True, "project_memory_sent": False,
                 "project_memory_in_preview": True, "context_bytes": 8192,
                 "encoded_input_bytes": 200, "omitted_prior_turns": 0,
                 "compacted_prior_turns": 0, "evidence_scope": "transcript",
                 "evidence_counts": {"task_matches": 0, "history_matches": 0,
                     "transcript_matches": 2, "archive_notes": 0, "semantic_matches": 1},
                 "raw_text": "synthetic private content"}
        result = parse_probe_report(json.dumps(value), 8192)
        self.assertNotIn("raw_text", result)
        self.assertEqual(result["evidence_counts"]["semantic_matches"], 1)
        for invalid in (dict(value, local_only=False), dict(value, project_memory_sent=True),
                        dict(value, encoded_input_bytes=8193),
                        dict(value, evidence_counts={**value["evidence_counts"], "semantic_matches": 3})):
            with self.assertRaises(ValueError):
                parse_probe_report(json.dumps(invalid), 8192)

    def test_checkout_defaults(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "Cargo.toml").touch()
            (root / "packaging").mkdir()
            panel = root / "packaging/control_panel.py"
            self.assertEqual(default_workspace(panel, True), (root / "target/release/codex-free.exe", root))
            self.assertEqual(default_workspace(panel, False), (root / "target/release/codex-free", root))
            self.assertEqual(default_workspace(root / "control_panel.py", True), (root / "codex-free.exe", None))

    def test_capture_registration_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            (root / "Cargo.toml").touch()
            capture = root / "packaging/chatgpt_capture"
            (capture / "extension").mkdir(parents=True)
            (capture / "extension/manifest.json").touch()
            (capture / "install_native_host.py").touch()
            launcher = capture / "windows-launcher/target/release/codex-free-capture-launcher.exe"
            launcher.parent.mkdir(parents=True)
            launcher.touch()
            panel = root / "packaging/control_panel.py"
            args = capture_registration_args(panel, "bin", "project", "cfg", "edge", "a"*32, True)
            self.assertEqual(args[args.index("--windows-launcher")+1], str(launcher))
            self.assertEqual(args[-1], "--confirm")
            self.assertEqual(operation_directory(args, "register"), "project")
            self.assertEqual(operation_directory(memory_args("bin", "project", "cfg"), "memory"), "project")
            self.assertNotIn("--windows-launcher", capture_registration_args(panel, "bin", "project", "cfg", "chrome", "a"*32, False))
            with self.assertRaises(ValueError):
                capture_registration_args(panel, "bin", "project", "cfg", "edge", "bad", True)


def fresh_aqua_interpreter(method):
    """Run each real Tk fixture in its own macOS process."""
    @wraps(method)
    def run(self):
        case = f"test_control_panel.{type(self).__name__}.{method.__name__}"
        marker = "CODEX_FREE_TEST_AQUA_CASE"
        if sys.platform != "darwin" or os.environ.get(marker) == case:
            return method(self)
        # Aqua's native event queue can wedge Tk.update() when another test
        # has already created and destroyed its Tk roots in this process.
        runner = """
import faulthandler
import sys
import unittest

faulthandler.dump_traceback_later(55, exit=True)
suite = unittest.defaultTestLoader.loadTestsFromName(sys.argv[1])
result = unittest.TextTestRunner(verbosity=2).run(suite)
if not result.wasSuccessful() or result.testsRun != 1:
    sys.exit(1)
if result.skipped:
    print(result.skipped[0][1])
    sys.exit(77)
"""
        child = subprocess.run([sys.executable, "-B", "-c", runner, case],
                               cwd=Path(__file__).resolve().parent,
                               env={**os.environ, marker: case}, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                               encoding="utf-8", errors="replace", timeout=60)
        if child.returncode == 77:
            self.skipTest(child.stdout.rstrip().splitlines()[-1])
        self.assertEqual(child.returncode, 0, child.stdout)

    return run


class PreferenceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        # Helpers reject linked config paths. macOS may spell its temporary
        # directory through /var even though that directory lives in /private.
        directory = Path(tmp.name).resolve(strict=True)
        self.path = directory / "panel.json"
        self.defaults = default_preferences(directory / "control_panel.py")

    def test_persistence_and_unchanged_write_elision(self):
        store = PreferenceStore(self.path, self.defaults)
        values = dict(self.defaults, binary="synthetic executable", appearance="Dark",
                      override=True, profile="custom", browser="edge",
                      extension_id="a"*32, page="Performance",
                      values={**self.defaults["values"], "scanSlots": 12},
                      unknown_secret="must not persist")
        self.assertTrue(store.save(values))
        first = self.path.read_bytes()
        self.assertNotIn(b"unknown_secret", first)
        reopened = PreferenceStore(self.path, self.defaults)
        self.assertEqual(reopened.value["binary"], "synthetic executable")
        self.assertEqual(reopened.value["appearance"], "Dark")
        self.assertEqual(reopened.value["values"]["scanSlots"], 12)
        self.assertTrue(reopened.value["override"])
        with patch("control_panel.os.replace", side_effect=AssertionError("Unchanged settings must not write")):
            self.assertFalse(reopened.save(values))
        self.assertEqual(self.path.read_bytes(), first)

    def test_invalid_or_future_preferences_are_not_overwritten(self):
        for raw in (b"bad json", b'{"version":2}', b"x"*(PREF_LIMIT+1)):
            self.path.write_bytes(raw)
            store = PreferenceStore(self.path, self.defaults)
            self.assertIsNotNone(store.error)
            with self.assertRaises(ValueError):
                store.save(self.defaults)
            self.assertEqual(self.path.read_bytes(), raw)

    def test_invalid_edit_preserves_last_valid_settings(self):
        store = PreferenceStore(self.path, self.defaults)
        store.save(self.defaults)
        raw = self.path.read_bytes()
        for bad in (True, 1.5, "", -1, 33, "99999999"):
            with self.assertRaises(ValueError):
                store.save(dict(self.defaults, values={**self.defaults["values"], "scanSlots": bad}))
        self.assertEqual(self.path.read_bytes(), raw)

    def test_conflict_and_failed_replace_preserve_existing_file(self):
        store = PreferenceStore(self.path, self.defaults)
        store.save(self.defaults)
        other = PreferenceStore(self.path, self.defaults)
        other.save(dict(self.defaults, appearance="Dark"))
        raw = self.path.read_bytes()
        with self.assertRaisesRegex(ValueError, "changed elsewhere"):
            store.save(self.defaults)
        with self.assertRaisesRegex(ValueError, "changed elsewhere"):
            store.save(dict(self.defaults, project="another"))
        with patch("control_panel.os.replace", side_effect=OSError("synthetic")):
            with self.assertRaises(OSError):
                other.save(dict(other.value, project="another"))
        self.assertEqual(self.path.read_bytes(), raw)
        self.assertEqual(list(self.path.parent.iterdir()), [self.path])

    @fresh_aqua_interpreter
    def test_actual_gui_close_and_reopen(self):
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        try:
            ui = build_panel(root, self.path)
            profile_root = self.path.parent
            profile_config = profile_root / "game.json"
            profile_config.write_text("{}")
            ui["variables"]["project"].set(str(profile_root))
            ui["variables"]["config"].set(str(profile_config))
            ui["variables"]["binary"].set(str(profile_root / "bridge"))
            ui["variables"]["development_port"].set("8766")
            ui["server_profile_name"].set("Roblox")
            ui["profile_buttons"][0].invoke()
            ui["variables"]["development_port"].set("9876")
            ui["profile_buttons"][1].invoke()
            self.assertEqual(ui["variables"]["development_port"].get(), "8766")
            self.assertEqual(ui["variables"]["config"].get(), str(profile_config))
            ui["profile_buttons"][2].invoke()
            self.assertIn("--require-authentication", root.clipboard_get())
            from control_panel import PANEL_IDENTITY
            self.assertIn(PANEL_IDENTITY, root.title())
            from tkinter import ttk
            style = ttk.Style(root)
            for theme in ("Light", "Dark"):
                ui["variables"]["appearance"].set(theme)
                colors = PANEL_PALETTES[theme]
                self.assertEqual(style.lookup("TCheckbutton", "indicatorbackground", ("selected",)), colors["accent"])
                self.assertEqual(style.lookup("TCheckbutton", "indicatorforeground", ("selected",)), colors["on_accent"])
                self.assertEqual(style.lookup("TCombobox", "fieldbackground", ("readonly", "focus")), colors["inset"])
                self.assertEqual(style.lookup("Selected.Nav.TButton", "foreground"), colors["accent"])
                for key in ("integration_rows", "integration_overview", "inventory_table"):
                    with self.subTest(theme=theme, table=key):
                        name = ui[key].cget("style") or "Treeview"
                        heading = name + ".Heading"
                        self.assertEqual(style.lookup(name, "fieldbackground"), colors["inset"])
                        self.assertEqual(style.lookup(name, "background"), colors["inset"])
                        self.assertEqual(style.lookup(name, "foreground"), colors["fg"])
                        self.assertEqual(style.lookup(name, "background", ("selected",)), colors["selected"])
                        self.assertEqual(style.lookup(name, "foreground", ("selected",)), colors["fg"])
                        self.assertEqual(style.lookup(heading, "background"), colors["surface"])
                        self.assertEqual(style.lookup(heading, "foreground"), colors["fg"])
                        self.assertEqual(style.lookup(heading, "background", ("active",)), colors["selected"])
                        self.assertEqual(style.lookup(heading, "foreground", ("active",)), colors["fg"])
            self.assertGreaterEqual(int(ui["inventory_table"].cget("height")), 14)
            ui["select_page"]("Workspace")
            with patch.object(ui["pages"]["Workspace"], "grid", side_effect=AssertionError("Same page must not relayout")):
                ui["select_page"]("Workspace")
            ui["workspace_button"].invoke()
            ui["variables"]["binary"].set("synthetic.exe")
            ui["variables"]["appearance"].set("Dark")
            ui["variables"]["override"].set(True)
            ui["values"]["scanSlots"].set("12")
            ui["select_page"]("Performance")
            root.update_idletasks()
            ui["close"]()
        finally:
            try:
                root.destroy()
            except tk.TclError:
                pass
        root = tk.Tk()
        root.withdraw()
        try:
            ui = build_panel(root, self.path)
            self.assertIn("Roblox", PreferenceStore(self.path, self.defaults).value["server_profiles"])
            self.assertEqual(ui["variables"]["binary"].get(), "synthetic.exe")
            self.assertEqual(ui["variables"]["appearance"].get(), "Dark")
            self.assertEqual(ui["variables"]["profile"].get(), "custom")
            self.assertEqual(ui["values"]["scanSlots"].get(), "12")
            self.assertEqual(ui["variables"]["page"].get(), "Performance")
            self.assertTrue(ui["variables"]["override"].get())
            # A rapid succession of changes produces one deferred commit.
            with patch("control_panel.os.replace", wraps=os.replace) as replace:
                ui["values"]["scanSlots"].set("13")
                ui["values"]["scanSlots"].set("14")
                root.after(650, root.quit)
                root.mainloop()
                self.assertEqual(replace.call_count, 1)
            self.assertEqual(PreferenceStore(self.path, self.defaults).value["values"]["scanSlots"], 14)
            # Reassigning the same value must not launch a preference worker.
            with patch("control_panel.PreferenceStore.save", autospec=True) as save:
                for _ in range(20):
                    ui["values"]["scanSlots"].set("14")
                    ui["variables"]["appearance"].set("Dark")
                root.after(650, root.quit)
                root.mainloop()
                save.assert_not_called()
            # Simulate a slow filesystem commit. The Tk loop must still
            # service input while a durable automatic save is blocked.
            import threading
            entered, release, finished = (threading.Event() for _ in range(3))
            saves, responsive = [], []
            original_save = PreferenceStore.save
            def slow_save(store, value):
                saves.append(int(value["values"]["scanSlots"]))
                first = not entered.is_set()
                if first:
                    entered.set()
                    release.wait(1.5)
                try:
                    return original_save(store, value)
                finally:
                    if first:
                        finished.set()
            def heartbeat():
                if not entered.is_set():
                    root.after(10, heartbeat)
                    return
                responsive.append(not finished.is_set())
                ui["values"]["scanSlots"].set("16")
                release.set()
            def complete():
                if len(saves) == 2 and "Preferences saved" in ui["save_status"].get():
                    root.quit()
                else:
                    root.after(20, complete)
            with patch("control_panel.PreferenceStore.save", autospec=True, side_effect=slow_save):
                ui["values"]["scanSlots"].set("15")
                root.after(10, heartbeat)
                root.after(20, complete)
                timeout = root.after(3000, root.quit)
                root.mainloop()
                root.after_cancel(timeout)
                release.set()
            self.assertEqual(responsive, [True])
            self.assertEqual(saves, [15, 16])
            self.assertEqual(PreferenceStore(self.path, self.defaults).value["values"]["scanSlots"], 16)
        finally:
            root.destroy()

    @fresh_aqua_interpreter
    def test_gui_manages_real_fixture_and_reviews_command_access(self):
        # Retire any previous Tk fixture cycles on this thread, not a new
        # subprocess worker's allocation-triggered GC.
        gc.collect()
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        config_file = self.path.with_name("fixture.json")
        config_file.write_text('{"allowedCommands":["git"],"port":0,"auth":true}', encoding="utf-8")
        program = (
            "import sys,json,signal,time\n"
            "cfg=json.load(open(sys.argv[sys.argv.index('--config')+1]))\n"
            "if '--check-config' in sys.argv:\n"
            " print(json.dumps({'valid':True,'port':cfg['port'],'bearerConfigured':cfg['auth']}));sys.exit(0)\n"
            "if 'memory-health' in sys.argv:\n"
            " print(json.dumps({'transcripts_enabled':False,'database_bytes':2048}));sys.exit(0)\n"
            "assert '--require-authentication' in sys.argv\n"
            "def stop(*args):sys.exit(0)\n"
            "signal.signal(signal.SIGINT,stop);signal.signal(signal.SIGTERM,stop)\n"
            "print('Tools loaded (42): fixture',flush=True)\n"
            "print('OpenAI Secure MCP Tunnel: ready',flush=True)\n"
            "while True:time.sleep(.05)\n")
        def fixture_args(binary, project, config, overrides=None, mode="serve"):
            return [sys.executable, "-u", "-c", program,
                    *make_args(binary, project, config, overrides, mode)[1:]]
        def until(condition):
            deadline = time.monotonic() + 12
            while not condition() and time.monotonic() < deadline:
                root.update()
                time.sleep(.02)
            self.assertTrue(condition())
        ui = build_panel(root, self.path)
        self.assertEqual(set(ui["pages"]), {"Workspace","Profiles","Integrations","Performance","Memory","Storage","Diagnostics","Settings"})
        try:
            ui["variables"]["binary"].set(sys.executable)
            ui["variables"]["project"].set(str(self.path.parent))
            ui["variables"]["config"].set(str(config_file))
            manager = ui["managed_bridges"].selected
            with patch("control_panel.make_args", side_effect=fixture_args):
                with socket.socket() as listener:
                    listener.bind(("127.0.0.1", 0))
                    # This fixture does not accept connections. Leave room for
                    # repeated idle probes throughout the GUI test.
                    listener.listen(128)
                    # Detect the terminal listener on the chosen override,
                    # even when the selected profile still specifies port 0.
                    ui["variables"]["development_port"].set(str(listener.getsockname()[1]))
                    until(lambda: ui["process_metric"].get() == "External listener")
                    self.assertTrue(ui["start_button"].instate(["disabled"]))
                    self.assertTrue(ui["stop_button"].instate(["disabled"]))
                    self.assertFalse(ui["command_button"].instate(["disabled"]))
                    self.assertFalse(ui["bulk_install_button"].instate(["disabled"]))
                    with patch("control_panel.desktop_provision_plan", return_value=None), \
                         patch("control_panel.local_lookup", return_value=lambda name: name == "git"):
                        original = config_file.read_bytes()
                        ui["command_button"].invoke()
                        until(lambda: "Review only" in ui["status"].get())
                        self.assertEqual(config_file.read_bytes(), original)
                        self.assertFalse(ui["review_rows"])
                        table = ui["inventory_table"]
                        rows = [table.item(i, "values") for i in table.get_children()]
                        self.assertIn(("git", "Found on PATH", "Allowed", "Ready"), rows)
                        self.assertIn(("rg", "Not found", "Not granted", "Review installation"), rows)
                        tags = {table.item(i, "values")[0]: table.item(i, "tags")
                                for i in table.get_children()}
                        self.assertEqual(tags["git"], ("ready",))
                        self.assertEqual(tags["rg"], ("missing",))
                        item_ids = table.get_children()
                        for theme, expected in (("Light", ("#17652D", "#A12525", "#805500")),
                                                ("Dark", ("#84DB99", "#FF9292", "#F4CB70"))):
                            ui["variables"]["appearance"].set(theme)
                            self.assertEqual(tuple(str(table.tag_configure(tag, "foreground"))
                                                   for tag in ("ready", "missing", "attention")), expected)
                            self.assertEqual(table.get_children(), item_ids)
                    from development_tools import desktop_provision_plan
                    package_plan = desktop_provision_plan("Darwin", "essential",
                        lambda name: "/opt/homebrew/bin/brew" if name == "brew" else None)
                    with patch("control_panel.desktop_provision_plan", return_value=package_plan), \
                         patch("control_panel.llvm_path_repair", return_value=None), \
                         patch("control_panel.install_desktop_reviewed", return_value=[]) as install:
                        before = config_file.read_bytes()
                        ui["bulk_install_button"].invoke()
                        until(lambda: "ripgrep" in ui["review_rows"])
                        install.assert_not_called()
                        self.assertTrue(all(v.get() for v in ui["review_rows"].values()))
                        ui["review_actions"]["yes"].invoke()
                        until(lambda: "Package installation finished" in ui["status"].get())
                        install.assert_called_once()
                        self.assertEqual(install.call_args.args[0]["packages"], package_plan["packages"])
                        self.assertEqual(config_file.read_bytes(), before)
                        self.assertFalse(ui["review_rows"])
                        self.assertEqual(ui["process_metric"].get(), "External listener")
                    ui["start_button"].invoke()
                    self.assertFalse(manager.active())
                ui["variables"]["development_port"].set("")
                config_file.write_text('{"allowedCommands":["git"],"port":0,"auth":false}')
                until(lambda: not ui["start_button"].instate(["disabled"]))
                ui["start_button"].invoke()
                until(lambda: "configure authentication first" in ui["status"].get())
                self.assertFalse(manager.active())
                config_file.write_text('{"allowedCommands":["git"],"port":0,"auth":true}')
                ui["start_button"].invoke()
                until(lambda: ui["managed_status"].get() == "Tunnel ready (reported)")
                self.assertEqual(ui["tools_metric"].get(), "42")
                self.assertEqual(ui["process_metric"].get(), "Active")
                self.assertFalse(ui["command_button"].instate(["disabled"]))
                self.assertFalse(ui["bulk_install_button"].instate(["disabled"]))
                with patch("control_panel.desktop_provision_plan", return_value=None), \
                     patch("control_panel.local_lookup", return_value=lambda name: name == "git"):
                    original = config_file.read_bytes()
                    ui["command_button"].invoke()
                    until(lambda: "Review only" in ui["status"].get())
                    self.assertEqual(config_file.read_bytes(), original)
                    self.assertFalse(ui["review_rows"])
                self.assertTrue(ui["start_button"].instate(["disabled"]))
                first = manager.process
                ui["restart_button"].invoke()
                until(lambda: manager.process is not None and manager.process is not first and
                      ui["managed_status"].get() == "Tunnel ready (reported)")
                self.assertEqual(first.returncode, 0)
                ui["stop_button"].invoke()
                until(lambda: not manager.active())
                self.assertTrue(ui["stop_button"].instate(["disabled"]))
                self.assertEqual(ui["process_metric"].get(), "Stopped")
            from control_panel import memory_args
            def fixture_memory(binary, project, config):
                return [sys.executable, "-u", "-c", program, *memory_args(binary, project, config)[1:]]
            with patch("control_panel.memory_args", side_effect=fixture_memory):
                ui["select_page"]("Memory")
                ui["memory_button"].invoke()
                until(lambda: "Local archive health retrieved" in ui["status"].get())
                self.assertIn("Transcript access: Disabled", ui["memory_summary"].get())
                self.assertEqual(ui["variables"]["page"].get(), "Memory")
                ui["select_page"]("Storage")
                ui["storage_button"].invoke()
                until(lambda: "Storage inspection complete" in ui["status"].get())
                self.assertEqual(ui["archive_size"].get(), "2.0 KiB")
                self.assertNotEqual(ui["disk_free"].get(), "Not measured")
                self.assertEqual(ui["variables"]["page"].get(), "Storage")
            ui["variables"]["project"].set(str(self.path.parent / "changed"))
            self.assertEqual(ui["archive_size"].get(), "Not measured")
            self.assertIn("Not inspected", ui["memory_summary"].get())
            ui["variables"]["project"].set(str(self.path.parent))
            ui["tool_setup_menu"].invoke(2)
            command = root.clipboard_get()
            self.assertIn("development_tools.py", command)
            self.assertIn("performance", command)
            self.assertIn("--install", command)
            self.assertNotIn("--apply", command)
            self.assertNotIn("--config", command)
            ui["tool_setup_menu"].invoke(4)
            command = root.clipboard_get()
            self.assertIn("--tool", command)
            self.assertIn("sccache", command)
            self.assertNotIn("--apply", command)
            ui["tool_setup_menu"].invoke(8)
            command = root.clipboard_get()
            self.assertIn("--config", command)
            self.assertIn(str(config_file), command)
            self.assertNotIn("--apply", command)
            from development_tools import merge_config
            def fixture_merge(*args, **kwargs):
                kwargs["which"] = lambda name: name in {"git", "rustc", "rg"}
                return merge_config(*args, **kwargs)
            # A real GUI callback must never turn a failed installation or a
            # rejected permission prompt into an allowlist edit.
            from development_tools import desktop_provision_plan
            plan = desktop_provision_plan("Darwin", "essential",
                                         lambda name: {"brew": "/opt/homebrew/bin/brew"}.get(name))
            original = config_file.read_bytes()
            with patch("control_panel.merge_config", side_effect=fixture_merge), \
                 patch("control_panel.desktop_provision_plan", return_value=plan), \
                 patch("control_panel.llvm_path_repair", return_value=None), \
                 patch("control_panel.install_desktop_reviewed", return_value=["rg"]) as install:
                self.assertFalse(ui["bulk_install_button"].instate(["disabled"]))
                ui["bulk_install_button"].invoke()
                until(lambda: "ripgrep" in ui["review_rows"])
                self.assertTrue(all(var.get() for var in ui["review_rows"].values()))
                install.assert_not_called()
                for key, variable in ui["review_rows"].items():
                    variable.set(key == "ripgrep")
                ui["review_actions"]["copy"].invoke()
                copied = root.clipboard_get()
                self.assertIn("--tool", copied)
                self.assertIn("rg", copied)
                self.assertNotIn("--config", copied)
                self.assertNotIn("--apply", copied)
                self.assertNotIn("cmake", copied)
                ui["review_actions"]["yes"].invoke()
                until(lambda: "not on PATH" in ui["status"].get())
                self.assertEqual(install.call_args.args[0]["packages"], ["ripgrep"])
                self.assertEqual(config_file.read_bytes(), original)
                console = ui["console_text"]
                self.assertIn("not on PATH", console.get("1.0", "end-1c"))
                ui["copy_install_button"].invoke()
                self.assertEqual(root.clipboard_get(), copied)
                ui["select_page"]("Workspace")
                root.update()
                self.assertIn("not on PATH", console.get("1.0", "end-1c"))
                ui["select_page"]("Settings")
                root.update()
                self.assertIn("not on PATH", console.get("1.0", "end-1c"))
                ui["copy_console"]()
                self.assertIn("not on PATH", root.clipboard_get())
                install.return_value = []
                ui["command_button"].invoke()
                until(lambda: "ripgrep" in ui["review_rows"])
                for key, variable in ui["review_rows"].items():
                    variable.set(key == "ripgrep")
                ui["review_actions"]["yes"].invoke()
                until(lambda: "rustc" in ui["review_rows"])
                ui["review_actions"]["cancel"].invoke()
                self.assertEqual(ui["status"].get(), "Command access unchanged.")
                self.assertEqual(config_file.read_bytes(), original)
                ui["command_button"].invoke()
                until(lambda: "ripgrep" in ui["review_rows"])
                ui["review_actions"]["cancel"].invoke()
                self.assertEqual(install.call_count, 2)
                self.assertEqual(config_file.read_bytes(), original)
                ui["command_button"].invoke()
                until(lambda: "ripgrep" in ui["review_rows"])
                for variable in ui["review_rows"].values():
                    variable.set(False)
                ui["review_actions"]["yes"].invoke()
                until(lambda: "rustc" in ui["review_rows"])
                ui["review_rows"]["rg"].set(False)
                ui["review_actions"]["yes"].invoke()
                until(lambda: "Command access updated" in ui["status"].get())
                self.assertEqual(install.call_count, 2)
            self.assertEqual(json.loads(config_file.read_bytes())["allowedCommands"], ["git", "rustc"])
            # A known LLVM install with missing PATH offers repair instead
            # of reinstalling, then still requires separate permission review.
            windows_plan = desktop_provision_plan("Windows", "build",
                lambda name: r"C:\fixture\winget.exe" if name == "winget" else None)
            with patch("control_panel.merge_config", side_effect=fixture_merge), \
                 patch("control_panel.desktop_provision_plan", return_value=windows_plan), \
                 patch("control_panel.llvm_path_repair", return_value=r"C:\Program Files\LLVM\bin"), \
                 patch("control_panel.repair_llvm_path") as repair, \
                 patch("control_panel.install_desktop_reviewed") as install:
                before = config_file.read_bytes()
                ui["command_button"].invoke()
                until(lambda: "repair-llvm" in ui["review_rows"])
                self.assertNotIn("LLVM.LLVM", ui["review_rows"])
                for key, variable in ui["review_rows"].items():
                    variable.set(key == "repair-llvm")
                ui["review_actions"]["yes"].invoke()
                until(lambda: "rg" in ui["review_rows"])
                repair.assert_called_once_with(r"C:\Program Files\LLVM\bin")
                install.assert_not_called()
                ui["review_actions"]["cancel"].invoke()
                self.assertEqual(config_file.read_bytes(), before)
            self.assertTrue(config_file.with_name("fixture.json.pre-development-tools.bak").is_file())
        finally:
            child = ui["managed_bridges"].selected.process
            if child is not None and child.poll() is None:
                child.kill()
                child.wait(timeout=5)
            root.destroy()

    @fresh_aqua_interpreter
    def test_gui_inspects_roblox_and_clears_stale_profile_results(self):
        gc.collect()
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        selected = self.path.with_name("roblox.json")
        selected.write_text(json.dumps({"mcpServers": {
            "Roblox_Studio": {"command": "private-command"},
            "private-token": {"command": "private-command", "disabled": True},
        }}), encoding="utf-8")
        saved_profile = dict(binary=sys.executable, project=str(self.path.parent),
                             config=str(selected), development_port="8766")
        PreferenceStore(self.path, self.defaults).save({**self.defaults,
                                                        "server_profiles": {"Roblox": saved_profile}})
        ui = build_panel(root, self.path)
        try:
            ui["select_page"]("Integrations")
            ui["integration_profile_combo"].set("Roblox")
            manager = ui["managed_bridges"]
            with patch.object(manager, "select", wraps=manager.select) as select:
                ui["integration_load_button"].invoke()
                self.assertEqual(select.call_count, 1, "profile selection batches configuration and port changes")
            self.assertEqual(ui["variables"]["config"].get(), str(selected))
            self.assertEqual(ui["variables"]["development_port"].get(), "8766")
            self.assertTrue(ui["integration_button"].instate(["disabled"]), "loading a profile starts inspection")
            deadline = time.monotonic() + 5
            while ui["integration_button"].instate(["disabled"]) and time.monotonic() < deadline:
                root.update()
                time.sleep(.02)
            tree = ui["integration_rows"]
            rows = [tree.item(item, "values") for item in tree.get_children()]
            self.assertEqual(rows, [("Roblox_Studio", "Enabled", "stdio", "direct"),
                                    ("private-token", "Disabled", "stdio", "direct")])
            self.assertEqual(tuple(ui["editor_combo"]["values"]), ("Roblox_Studio", "private-token"))
            self.assertTrue(ui["save"]())
            self.assertEqual(PreferenceStore(self.path, self.defaults).value["config"], self.defaults["config"])
            ui["integration_workspace_button"].invoke()
            self.assertEqual(ui["variables"]["config"].get(), self.defaults["config"])
            deadline = time.monotonic() + 5
            while ui["integration_button"].instate(["disabled"]) and time.monotonic() < deadline:
                root.update()
                time.sleep(.02)
            self.assertEqual(tree.get_children(), ())
            ui["manage_profiles_button"].invoke()
            self.assertEqual(ui["variables"]["page"].get(), "Profiles")
            ui["variables"]["config"].set(str(self.path.with_name("other.json")))
            self.assertEqual(tree.get_children(), ())
            self.assertIn("changed", ui["integration_status"].get())
        finally:
            root.destroy()

    @fresh_aqua_interpreter
    def test_gui_mcp_editor_load_review_save_and_refresh(self):
        gc.collect()
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        selected = self.path.with_name("editor-config.json")
        selected.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
        PreferenceStore(self.path, self.defaults).save({**self.defaults, "config": str(selected)})
        ui = build_panel(root, self.path)
        try:
            ui["select_page"]("Integrations")
            buttons = ui["editor_buttons"]
            def wait():
                deadline = time.monotonic() + 5
                while ui["integration_button"].instate(["disabled"]) and time.monotonic() < deadline:
                    root.update()
                    time.sleep(.02)
                self.assertFalse(ui["integration_button"].instate(["disabled"]))
            ui["editor_name"].set("Example")
            buttons["Load / new"].invoke()
            wait()
            self.assertIn("New entry ready", ui["editor_status"].get())
            ui["editor_fields"]["command"].set("synthetic-mcp-server")
            before = selected.read_bytes()
            with patch("tkinter.messagebox.askyesno", return_value=False):
                buttons["Review & save"].invoke()
            self.assertEqual(selected.read_bytes(), before)
            with patch("tkinter.messagebox.askyesno", return_value=True), \
                 patch("control_panel.mcp_inventory", side_effect=AssertionError("redundant inventory read")):
                buttons["Review & save"].invoke()
                wait()
            self.assertIn("Saved with backup", ui["editor_status"].get())
            config = json.loads(selected.read_text(encoding="utf-8"))
            self.assertEqual(config["allowedCommands"], ["git"])
            self.assertEqual(config["mcpServers"]["Example"]["command"], "synthetic-mcp-server")
            self.assertEqual(len(ui["integration_rows"].get_children()), 1)
            self.assertEqual(tuple(ui["editor_combo"]["values"]), ("Example",))
            buttons["List entries"].invoke()
            wait()
            self.assertEqual(tuple(ui["editor_combo"]["values"]), ("Example",))
            buttons["Load / new"].invoke()
            wait()
            self.assertEqual(ui["editor_fields"]["command"].get(), "synthetic-mcp-server")
            ui["variables"]["config"].set(str(self.path.with_name("new-config.json")))
            self.assertEqual(ui["editor_name"].get(), "")
            self.assertEqual(ui["editor_fields"]["command"].get(), "")
        finally:
            root.destroy()

    @fresh_aqua_interpreter
    def test_gui_discovers_connection_and_saves_tunnel_reference(self):
        gc.collect()
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        config_path = self.path.with_name("bridge.config.json")
        config_path.write_text('{"allowedCommands":["git"]}', encoding="utf-8")
        roblox = self.path.with_name("roblox.config.json")
        roblox.write_text(json.dumps({"mcpServers":{"Roblox_Studio":{"command":"fixture"}},
                                     "openaiTunnel":{"tunnelId":"tunnel_"+"b"*32,
                                                     "apiKeyRef":"env:FIXTURE_ROBLOX_KEY"}}), encoding="utf-8")
        PreferenceStore(self.path, self.defaults).save({**self.defaults, "config": str(config_path)})
        from development_tools import connection_inspection, connection_inventory
        ui = build_panel(root, self.path)

        def fixture_inventory(paths, *, cache):
            return connection_inventory([*paths, str(roblox)], discover=False, cache=cache)

        def fixture_inspection(paths, selected, *, cache):
            return connection_inspection([*paths, str(roblox)], selected, discover=False, cache=cache)

        def wait():
            deadline = time.monotonic() + 5
            while ui["integration_button"].instate(["disabled"]) and time.monotonic() < deadline:
                root.update()
                time.sleep(.02)
            self.assertFalse(ui["integration_button"].instate(["disabled"]))
        try:
            with patch("control_panel.connection_inventory", side_effect=fixture_inventory):
                ui["select_page"]("Profiles")
                ui["connections_refresh"].invoke()
                wait()
            cards = ui["connections_cards"]
            children = cards.winfo_children()
            def visible_values():
                return [str(widget.cget("text")) if "text" in widget.keys() else widget.get()
                        for card in cards.winfo_children() for widget in card.winfo_children()
                        if "text" in widget.keys() or isinstance(widget, tk.Entry) or widget.winfo_class() == "TEntry"]
            values = visible_values()
            self.assertIn("Roblox Studio", values)
            self.assertIn("tunnel_"+"b"*32, values)
            self.assertNotIn("FIXTURE_ROBLOX_KEY", str(values))
            workspace_card = next(card for card in children if any(
                "text" in widget.keys() and widget.cget("text") == "Codex-Free-Plus"
                for widget in card.winfo_children()))
            workspace_title = next(widget for widget in workspace_card.winfo_children()
                                   if "text" in widget.keys() and widget.cget("text") == "Codex-Free-Plus")
            self.assertEqual(workspace_title.winfo_class(), "TButton")
            workspace_title.invoke()
            self.assertEqual(ui["variables"]["page"].get(), "Workspace")
            self.assertEqual(ui["variables"]["config"].get(), str(config_path))
            attached_button = next(widget for widget in workspace_card.winfo_children()
                                   if "text" in widget.keys() and widget.cget("text") == "Manage attached tools")
            attached_button.invoke()
            self.assertEqual(ui["variables"]["page"].get(), "Integrations")
            self.assertEqual(ui["variables"]["config"].get(), str(config_path))
            self.assertFalse(ui["managed_bridges"].running(), "navigation must not launch a bridge")
            ui["select_page"]("Profiles")
            roblox_title = next(widget for card in children for widget in card.winfo_children()
                                if "text" in widget.keys() and widget.cget("text") == "Roblox Studio")
            self.assertEqual(roblox_title.winfo_class(), "TButton")
            with patch("tkinter.filedialog.askdirectory", return_value="") as choose_workspace:
                roblox_title.invoke()
                choose_workspace.assert_called_once()
            self.assertEqual(ui["variables"]["page"].get(), "Profiles", "cancelled import stays on Connections")
            overview = ui["integration_overview"]
            overview_values = [overview.item(item, "values") for item in overview.get_children()]
            self.assertEqual(len(overview_values), 2)
            self.assertIn(("Codex-Free-Plus", "0", "No external MCP servers"), overview_values)
            self.assertIn(("Roblox Studio", "1", "Roblox_Studio"), overview_values)
            self.assertNotIn("FIXTURE_ROBLOX_KEY", str(overview_values))
            with patch("control_panel.connection_inspection", side_effect=fixture_inspection), \
                    patch("control_panel.mcp_inventory", side_effect=AssertionError("redundant selected read")):
                ui["select_page"]("Integrations")
                ui["integration_overview_button"].invoke()
                wait()
                self.assertEqual([overview.item(item, "values") for item in overview.get_children()], overview_values)
                self.assertIn("No explicit MCP entries", ui["integration_status"].get())
            ui["select_page"]("Profiles")
            with patch("control_panel.connection_inventory", side_effect=fixture_inventory):
                ui["connections_refresh"].invoke()
                wait()
            self.assertEqual(cards.winfo_children(), children, "unchanged inventory retains widgets")
            roblox_card = next(card for card in children if any("text" in widget.keys() and widget.cget("text") == "Roblox Studio" for widget in card.winfo_children()))
            details = next(widget for widget in roblox_card.winfo_children() if "text" in widget.keys() and widget.cget("text") == "Configuration details")
            details.invoke()
            rows = connection_inventory([str(config_path), str(roblox)], discover=False)
            ui["render_connections"](rows, {str(config_path): "Renamed workspace"}, str(config_path))
            self.assertTrue(roblox_card.winfo_exists(), "an unrelated title change retains the Roblox card")
            self.assertTrue(any("text" in w.keys() and w.cget("text") == str(roblox) and w.winfo_manager() == "grid"
                                for w in roblox_card.winfo_children()), "expanded details survive unrelated updates")
            ui["render_connections"](list(reversed(rows)), {str(config_path): "Renamed workspace"}, str(config_path))
            self.assertEqual(int(roblox_card.grid_info()["row"]), 0)
            ui["render_connections"]([rows[1]], {}, str(config_path))
            self.assertEqual(cards.winfo_children(), [roblox_card], "removed connection is destroyed without rebuilding survivors")
            reveal = next(widget for widget in roblox_card.winfo_children() if "text" in widget.keys() and widget.cget("text") == "Reveal key")
            with patch("tkinter.messagebox.askyesno", return_value=False), patch("control_panel.local_connection_key") as read_key:
                reveal.invoke()
                read_key.assert_not_called()
            def inspect_and_close(dialog):
                field = next(widget for widget in dialog.winfo_children() if widget.winfo_class() == "TEntry")
                self.assertEqual(field.get(), "synthetic_reveal_key")
                hide = next(widget for widget in dialog.winfo_children() if "text" in widget.keys() and widget.cget("text") == "Hide key")
                hide.invoke()
                self.assertFalse(dialog.winfo_exists())
            with patch.dict(os.environ, {"FIXTURE_ROBLOX_KEY": "synthetic_reveal_key"}), \
                    patch("tkinter.messagebox.askyesno", return_value=True), \
                    patch("tkinter.messagebox.showwarning") as warning, \
                    patch.object(tk.Toplevel, "grab_set", autospec=True) as grab, \
                    patch.object(root, "wait_window", side_effect=inspect_and_close) as wait_for_dialog:
                reveal.invoke()
            warning.assert_not_called()
            grab.assert_called_once()
            wait_for_dialog.assert_called_once()
            self.assertNotIn("synthetic_reveal_key", str(visible_values()))
            ui["tunnel_buttons"][0].invoke()
            wait()
            ui["tunnel_id"].set("tunnel_" + "c"*32)
            ui["tunnel_ref"].set("env:FIXTURE_RUNTIME_KEY")
            before = config_path.read_bytes()
            with patch("tkinter.messagebox.askyesno", return_value=False):
                ui["tunnel_buttons"][1].invoke()
            self.assertEqual(config_path.read_bytes(), before)
            with patch("tkinter.messagebox.askyesno", return_value=True):
                ui["tunnel_buttons"][1].invoke()
                wait()
            config = json.loads(config_path.read_text(encoding="utf-8"))
            self.assertEqual(config["openaiTunnel"]["apiKeyRef"], "env:FIXTURE_RUNTIME_KEY")
            self.assertEqual(config["allowedCommands"], ["git"])
            self.assertEqual(ui["tunnel_key"].get(), "")
            self.assertIn("Saved locally", ui["tunnel_status"].get())
        finally:
            root.destroy()

    @fresh_aqua_interpreter
    def test_gui_loads_and_controls_two_owned_profiles(self):
        gc.collect()
        try:
            import tkinter as tk
            root = tk.Tk()
        except (ImportError, RuntimeError):
            self.skipTest("Tk unavailable")
        except Exception as exc:
            if type(exc).__name__ == "TclError":
                self.skipTest("Graphical session unavailable")
            raise
        root.withdraw()
        program = (
            "import sys,json,signal,time\n"
            "if '--check-config' in sys.argv:\n"
            " print(json.dumps({'valid':True,'port':0,'tunnelConfigured':True}));sys.exit(0)\n"
            "assert '--require-authentication' in sys.argv\n"
            "def stop(*args):sys.exit(0)\n"
            "signal.signal(signal.SIGINT,stop);signal.signal(signal.SIGTERM,stop)\n"
            "print('Local fixture diagnostic redacted',flush=True)\n"
            "print('OpenAI Secure MCP Tunnel: ready',flush=True)\n"
            "while True:time.sleep(.05)\n")

        def fixture_args(binary, project, config, overrides=None, mode="serve"):
            return [sys.executable, "-u", "-c", program,
                    *make_args(binary, project, config, overrides, mode)[1:]]

        def until(condition):
            deadline = time.monotonic() + 12
            while not condition() and time.monotonic() < deadline:
                root.update()
                time.sleep(.02)
            self.assertTrue(condition())

        def choose(name):
            picker = ui["connection_picker"]
            picker.current(tuple(picker["values"]).index(f"Saved: {name}"))
            ui["choose_connection"]()
            self.assertEqual(ui["variables"]["config"].get(), profiles[name]["config"])
            return ui["managed_bridges"].selected

        profiles = {}
        for name in ("Alpha", "Beta"):
            config = self.path.with_name(f"{name}.json")
            config.write_text(json.dumps({"port": 0,
                "openaiTunnel": {"tunnelId": "tunnel_" + name[0].lower() * 32}}))
            profiles[name] = dict(binary=sys.executable, project=str(self.path.parent), config=str(config),
                                  development_port="")
        profiles["Bad"] = {**profiles["Alpha"], "binary": str(self.path.with_name("missing-bridge")),
                           "config": str(self.path.with_name("bad.json"))}
        PreferenceStore(self.path, self.defaults).save({**self.defaults, **profiles["Alpha"],
                                                        "server_profiles": profiles})
        ui = build_panel(root, self.path)
        owned = ui["managed_bridges"]
        children = []
        try:
            self.assertEqual(ui["connection_settings"].winfo_manager(), "")
            self.assertEqual(ui["tunnel_settings"].winfo_manager(), "")
            ui["advanced_visible"].set(True)
            ui["toggle_connection_settings"]()
            self.assertEqual(ui["connection_settings"].winfo_manager(), "grid")
            self.assertEqual(ui["tunnel_settings"].winfo_manager(), "grid")
            ui["advanced_visible"].set(False)
            ui["toggle_connection_settings"]()
            self.assertEqual(ui["connection_settings"].winfo_manager(), "")
            with patch("control_panel.make_args", side_effect=fixture_args):
                alpha = choose("Alpha")
                ui["start_button"].invoke()
                until(lambda: alpha.state()[0] == "Tunnel ready (reported)")
                children.append(alpha.process)
                beta = choose("Beta")
                self.assertIsNot(alpha, beta)
                self.assertTrue(alpha.active())
                self.assertTrue(ui["stop_button"].instate(["disabled"]))
                ui["start_button"].invoke()
                until(lambda: beta.state()[0] == "Tunnel ready (reported)")
                children.append(beta.process)
                self.assertIn("Alpha", ui["running_profiles"].get())
                self.assertIn("Beta", ui["running_profiles"].get())
                ui["restart_button"].invoke()
                until(lambda: beta.process is not None and beta.process is not children[-1] and
                      beta.state()[0] == "Tunnel ready (reported)")
                children.append(beta.process)
                self.assertIsNone(children[0].poll())
                self.assertEqual(children[1].poll(), 0)
                self.assertIs(choose("Alpha"), alpha)
                ui["stop_button"].invoke()
                until(lambda: not alpha.active())
                self.assertTrue(beta.active())
                self.assertNotIn("Alpha", ui["running_profiles"].get())

                self.assertIs(choose("Beta"), beta)
                from control_panel import run_local_check
                entered, release = Event(), Event()
                def delayed_check(*args):
                    entered.set()
                    if not release.wait(5):
                        return None
                    return run_local_check(*args)
                with patch("control_panel.run_local_check", side_effect=delayed_check):
                    ui["start_all_button"].invoke()
                    try:
                        until(entered.is_set)
                        ui["cancel_all_button"].invoke()
                    finally:
                        release.set()
                    until(lambda: "queue cancelled" in ui["status"].get())
                self.assertFalse(alpha.active())
                self.assertTrue(beta.active())
                ui["stop_button"].invoke()
                until(lambda: not beta.active())

                # Stop All also cancels validation of the first process,
                # when no owned process exists yet.
                entered.clear()
                release.clear()
                with patch("control_panel.run_local_check", side_effect=delayed_check):
                    ui["start_button"].invoke()
                    try:
                        until(entered.is_set)
                        self.assertFalse(ui["stop_all_button"].instate(["disabled"]))
                        ui["stop_all_button"].invoke()
                    finally:
                        release.set()
                    until(lambda: "Start cancelled" in ui["status"].get())
                self.assertFalse(owned.running())
                self.assertTrue(ui["stop_all_button"].instate(["disabled"]))

                ui["start_all_button"].invoke()
                until(lambda: "queue complete" in ui["status"].get())
                self.assertIn("2 requested", ui["status"].get())
                self.assertIn("1 failed", ui["status"].get())
                self.assertIs(owned.selected, beta)
                self.assertEqual(ui["variables"]["config"].get(), profiles["Beta"]["config"])
                until(lambda: len(owned.running()) == 2 and
                      all(session.bridge.state()[0] == "Tunnel ready (reported)" for session in owned.running()))
                children.extend(session.bridge.process for session in owned.running())
                ui["stop_all_button"].invoke()
                until(lambda: not owned.running())

                ui["start_button"].invoke()
                until(lambda: beta.state()[0] == "Tunnel ready (reported)")
                children.append(beta.process)
                self.assertTrue(ui["save"]())
                with patch("tkinter.messagebox.askyesno", return_value=True):
                    ui["close"]()
                    until(lambda: not owned.running())
                self.assertEqual([child.poll() for child in children], [0] * 6)
        finally:
            for child in [*children, *(session.bridge.process for session in owned.running())]:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)
            try:
                root.destroy()
            except tk.TclError:
                pass


if __name__ == "__main__":
    unittest.main()
