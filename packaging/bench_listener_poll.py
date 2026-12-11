"""Synthetic desktop listener configuration polling; never reads real credentials."""
import json
from pathlib import Path
import tempfile

from managed_bridge import ListenerPortSnapshot


def main():
    with tempfile.TemporaryDirectory(prefix="cf-listener-") as directory:
        path = Path(directory) / "profile.json"
        path.write_text(json.dumps({"port": 8766, "fixture": "x" * (512 * 1024)}),
                        encoding="utf-8")
        read_port = ListenerPortSnapshot().read
        for _ in range(200):
            assert read_port(path) == 8766


if __name__ == "__main__":
    main()
