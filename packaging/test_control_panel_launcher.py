"""Launch the Python manager through the real scripts using a harmless fixture."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class DesktopLauncherTests(unittest.TestCase):
    def test_console_free_entrypoint_invokes_manager(self):
        import runpy
        from unittest.mock import patch
        with patch("control_panel.main") as main:
            runpy.run_path(str(Path(__file__).with_name("launch_control_panel.pyw")), run_name="__main__")
            main.assert_called_once_with()

    def test_normal_and_legacy_alias_launch_python_even_with_retired_manifest(self):
        try:
            import tkinter
        except ImportError:
            if os.name == "nt":
                self.skipTest("Windows launcher requires a working Tk interpreter")
        with tempfile.TemporaryDirectory(prefix="panel-launch-") as directory:
            root = Path(directory)
            folder = root / "source checkout" / "packaging"
            folder.mkdir(parents=True)
            (folder / "native-manager").mkdir()
            (folder / "native-manager/Cargo.toml").touch()
            launcher = "launch_control_panel.cmd" if os.name == "nt" else "launch_control_panel.sh"
            script = folder / launcher
            shutil.copyfile(Path(__file__).resolve().with_name(launcher), script)
            fixture = folder / "control_panel.py"
            fixture.write_text(
                "import json,sys\nfrom pathlib import Path\n"
                "Path(__file__).with_name('result.json').write_text(json.dumps(sys.argv[1:]))\n",
                encoding="utf-8",
            )
            receipt = folder / "result.json"
            command = [str(script)] if os.name == "nt" else ["/bin/sh", str(script)]
            env = {**os.environ, "PYTHON": sys.executable}
            for args in ([], ["--classic"]):
                result = subprocess.run(command + args, cwd=root, env=env,
                    capture_output=True, text=True, timeout=20)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(json.loads(receipt.read_text()), ["--detach-window"] if os.name == "nt" else [])
                receipt.unlink()
            result = subprocess.run(command + ["--native"], cwd=root, env=env,
                capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 2)
            self.assertIn("retired", result.stdout + result.stderr)
            self.assertFalse(receipt.exists())


if __name__ == "__main__":
    unittest.main()
