"""Measure synchronous desktop profile switches with local synthetic settings.

Requires a Tk display. Does not start servers, process events, or read real
configurations. Measures callback work, not end-to-end rendering latency.
"""
import json
from pathlib import Path
import statistics
import sys
import tempfile
import time
import tkinter as tk
from unittest.mock import patch

from control_panel import PreferenceStore, build_panel, default_preferences


def main():
    with tempfile.TemporaryDirectory(prefix="cf-profile-bench-") as folder:
        base = Path(folder)
        profiles = {}
        for index, name in enumerate(("Alpha", "Beta")):
            project = base / name
            project.mkdir()
            config = base / (name + ".json")
            config.write_text("{}", encoding="utf-8")
            profiles[name] = dict(binary=sys.executable, project=str(project),
                                  config=str(config), development_port=str(8766 + index))
        defaults = default_preferences(__file__)
        path = base / "prefs.json"
        PreferenceStore(path, defaults).save({**defaults, **profiles["Alpha"],
                                             "server_profiles": profiles})
        root = tk.Tk()
        root.withdraw()
        try:
            ui = build_panel(root, path)
            ui["select_page"]("Profiles")
            def switch(count):
                for index in range(count):
                    name = "Beta" if index % 2 == 0 else "Alpha"
                    ui["server_profile_name"].set(name)
                    ui["profile_buttons"][1].invoke()
                    assert ui["variables"]["config"].get() == profiles[name]["config"]
                    assert ui["variables"]["development_port"].get() == profiles[name]["development_port"]
            switch(20)
            samples = []
            for _ in range(7):
                start = time.perf_counter_ns()
                switch(200)
                samples.append((time.perf_counter_ns() - start) / 1e6)
            manager = ui["managed_bridges"]
            with patch.object(manager, "select", wraps=manager.select) as select:
                switch(200)
                calls = select.call_count
            print(json.dumps({"switches": 200, "median_ms": statistics.median(samples),
                              "samples_ms": samples, "manager_select_calls": calls}))
        finally:
            root.destroy()


if __name__ == "__main__":
    main()
