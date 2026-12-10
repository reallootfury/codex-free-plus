"""Cross-platform tests of the Windows capture path without modifying HKCU."""
import json
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from install_native_host import install, windows_launch_config
from native_host import CaptureError, FRAME, HOST_NAME, MAX_STATUS_BYTES, read_windows_status


EXTENSION = "a" * 32
ORIGIN = f"chrome-extension://{EXTENSION}/"


class WindowsPipeTests(unittest.TestCase):
    def run_child(self, code):
        return read_windows_status([sys.executable, "-I", "-c", code], Path.cwd())

    def test_receipt_and_exact_limit(self):
        self.assertEqual(self.run_child("print('{\\\"ok\\\":true}', end='')"), b'{"ok":true}')
        self.assertEqual(len(self.run_child(f"print('x'*{MAX_STATUS_BYTES}, end='')")), MAX_STATUS_BYTES)

    def test_oversize_exit_and_timeout(self):
        with self.assertRaisesRegex(CaptureError, "invalid archive status"):
            self.run_child(f"print('x'*{MAX_STATUS_BYTES + 1}, end='')")
        with self.assertRaisesRegex(CaptureError, "lookup failed"):
            self.run_child("raise SystemExit(3)")
        with patch("native_host.STATUS_TIMEOUT", 0.2):
            with self.assertRaisesRegex(CaptureError, "timed out"):
                self.run_child("import time; time.sleep(10)")


class WindowsLauncherTests(unittest.TestCase):
    def test_real_bridge_archive(self):
        binary = os.environ.get("CODEX_FREE_WINDOWS_LAUNCHER")
        bridge = os.environ.get("CODEX_FREE_CAPTURE_TEST_BINARY")
        if not binary or not bridge:
            self.skipTest("Set both launcher and bridge paths")
        with tempfile.TemporaryDirectory(prefix="capture bridge ' ") as directory:
            root = Path(directory).resolve()
            launcher = root / Path(binary).name
            shutil.copy2(binary, launcher)
            shutil.copy2(Path(__file__).with_name("native_host.py"), root / "native_host.py")
            config = root / "settings.json"
            config.write_text(json.dumps({"memory": {"dir": str(root / "archive"),
                "transcriptsEnabled": True}}), encoding="utf-8")
            (root / "launch.args").write_bytes(windows_launch_config(
                Path(bridge).resolve(), root, config, EXTENSION))
            conversation = "01234567-89ab-cdef-0123-456789abcdef"
            body = "Windows archive smoke: synthetic visible text"
            digest = hashlib.sha256(json.dumps(["user", body], separators=(",", ":")).encode()).hexdigest()
            message_id = conversation + "-" + digest
            def invoke(value):
                data = json.dumps(value).encode()
                response = subprocess.run([launcher, ORIGIN, "--parent-window=0"],
                    input=FRAME.pack(len(data)) + data, capture_output=True, timeout=60, check=True)
                size, = FRAME.unpack_from(response.stdout)
                self.assertEqual(size, len(response.stdout) - FRAME.size)
                return json.loads(response.stdout[FRAME.size:])
            request = {"conversation": conversation,
                       "messages": [{"role": "user", "message_id": message_id, "text": body}]}
            self.assertEqual(invoke(request), {"ok": True})
            self.assertEqual(invoke(request), {"ok": True})
            status = invoke({"type": "status", "conversation": conversation})
            self.assertEqual(status, {"ok": True, "savedMessages": 1, "retired": False})
            before = invoke({"type": "archive-health"})
            self.assertTrue(before["archive_recall_allowed"])
            self.assertEqual(before["browser_records"], 1)
            self.assertGreater(before["database_bytes"], 0)
            config.write_text(json.dumps({"memory": {"dir": str(root / "archive"),
                "transcriptsEnabled": False}}), encoding="utf-8")
            disabled = invoke({"type": "archive-health"})
            self.assertTrue(disabled["archive_recall_allowed"])
            self.assertFalse(disabled["recall_allowed"])
            self.assertIsNone(disabled["browser_records"])
            self.assertIsNone(disabled["browser_message_ids"])
            self.assertEqual(disabled["database_bytes"], before["database_bytes"])
            self.assertNotIn("working", disabled)
            self.assertNotIn(body, json.dumps(disabled))

    def test_launcher_origin_and_framing(self):
        binary = os.environ.get("CODEX_FREE_WINDOWS_LAUNCHER")
        if not binary:
            self.skipTest("Set CODEX_FREE_WINDOWS_LAUNCHER to a built launcher")
        with tempfile.TemporaryDirectory(prefix="capture launcher ' ") as directory:
            root = Path(directory).resolve()
            launcher = root / Path(binary).name
            shutil.copy2(binary, launcher)
            host = root / "native_host.py"
            shutil.copy2(Path(__file__).with_name("native_host.py"), host)
            config = root / "settings.json"
            config.write_text("{}", encoding="utf-8")
            (root / "launch.args").write_bytes(windows_launch_config(
                Path(sys.executable).resolve(), root, config, EXTENSION))
            body = b'{"type":"capture-capabilities"}'
            request = FRAME.pack(len(body)) + body
            result = subprocess.run([launcher, ORIGIN, "--parent-window=0"],
                                    input=request, capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            length, = FRAME.unpack_from(result.stdout)
            self.assertEqual(length, len(result.stdout) - FRAME.size)
            self.assertEqual(json.loads(result.stdout[FRAME.size:]), {"ok": True, "packedText": True})
            for args in ([launcher, "chrome-extension://" + "b"*32 + "/"],
                         [launcher, ORIGIN, "--unexpected"]):
                result = subprocess.run(args, input=request, capture_output=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")

    def test_registration_refuses_existing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            config = root / "settings.json"
            config.write_text("{}", encoding="utf-8")
            launcher = root / "launcher.exe"
            launcher.write_bytes(b"test")
            writes = {}
            class Key:
                def __enter__(self): return self
                def __exit__(self, *args): pass
            def open_key(*args):
                if writes:
                    return Key()
                raise FileNotFoundError
            registry = SimpleNamespace(HKEY_CURRENT_USER=1, KEY_READ=2, KEY_SET_VALUE=4,
                KEY_WOW64_32KEY=8, KEY_WOW64_64KEY=16, REG_SZ=1,
                OpenKey=open_key, CreateKeyEx=lambda *a: Key(),
                SetValueEx=lambda handle, name, reserved, kind, value: writes.update(manifest=value))
            args = SimpleNamespace(browser="chrome", extension_id=EXTENSION,
                executable=str(Path(sys.executable).resolve()), project=str(root), config=str(config),
                windows_launcher=str(launcher), refresh_helper=False, repoint_from=None)
            with patch.dict(sys.modules, {"winreg": registry}):
                manifest = install(args, root, "Windows")
                self.assertEqual(writes["manifest"], str(manifest))
                definition = json.loads(manifest.read_text(encoding="utf-8"))
                self.assertEqual(definition["allowed_origins"], [ORIGIN])
                self.assertEqual(definition["name"], HOST_NAME)
                self.assertEqual(Path(definition["path"]).read_bytes(), b"test")
                with self.assertRaisesRegex(CaptureError, "already exists"):
                    install(args, root, "Windows")


if __name__ == "__main__":
    unittest.main()
