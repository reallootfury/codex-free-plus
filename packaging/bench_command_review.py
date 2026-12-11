"""Compare legacy two-process Mac review with a shared discovery snapshot."""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile


def main():
    helper = Path(__file__).resolve().with_name("development_tools.py")
    with tempfile.TemporaryDirectory(prefix="cf-review-") as directory:
        root = Path(directory).resolve()
        config = root / "config.json"
        config.write_text('{"allowedCommands":["git"]}')
        bin_dir = root / "bin"
        bin_dir.mkdir()
        system = platform.system()
        manager = {"Darwin": "brew", "Linux": "apt-get", "Windows": "winget"}[system]
        suffix = ".exe" if system == "Windows" else ""
        for name in (manager, "git", "python3", "sudo"):
            path = bin_dir / (name + suffix)
            path.write_text("fixture only")
            path.chmod(0o700)
        env = {**os.environ, "PATH": str(bin_dir)}
        def call(*args):
            return json.loads(subprocess.check_output(
                [sys.executable, "-I", "-B", str(helper), *args], cwd=root, env=env))
        if "--legacy" in sys.argv:
            rows = call("--config", str(config), "--inventory")
            plan = call("--provision", "performance")
        else:
            snapshot = call("--config", str(config), "--review-profile", "performance")
            rows, plan = snapshot["rows"], snapshot["plan"]
        by_name = {row["command"]: row for row in rows}
        assert by_name["git"]["availability"] == "Found on PATH"
        assert by_name["git"]["permission"] == "Allowed"
        assert by_name["rg"]["availability"] == "Not found"
        assert plan["manager"] == manager and plan["packages"]
        assert "rg" in plan["requested_commands"]
        assert config.read_text() == '{"allowedCommands":["git"]}'


if __name__ == "__main__":
    main()
