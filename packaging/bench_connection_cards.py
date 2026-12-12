"""Measure Tk card redraw versus unchanged refresh with synthetic metadata only."""
import argparse
from pathlib import Path
import statistics
import tempfile
import time
import tkinter as tk

from control_panel import build_panel, default_preferences, PreferenceStore


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cards", type=int, default=16)
    parser.add_argument("--refreshes", type=int, default=10)
    parser.add_argument("--trials", type=int, default=7)
    args = parser.parse_args()
    if not 1 <= args.cards <= 50 or not 1 <= args.refreshes <= 100 or not 1 <= args.trials <= 30:
        parser.error("Use 1-50 cards, 1-100 refreshes and 1-30 trials")
    with tempfile.TemporaryDirectory(prefix="cf-card-bench-") as folder:
        base = Path(folder).resolve()
        pref, config = base / "panel.json", base / "fixture.json"
        config.write_text("{}", encoding="utf-8")
        defaults = default_preferences(base / "control_panel.py")
        PreferenceStore(pref, defaults).save({**defaults, "config": str(config)})
        root = tk.Tk()
        root.withdraw()
        try:
            ui = build_panel(root, pref)
            render = ui["render_connections"]
            rows = [{"path": str(base / f"fixture-{i}.json"), "tunnel": "tunnel_" + f"{i:032x}",
                     "credential": True, "integrations": ["Synthetic_MCP"], "total": 1, "readable": True}
                    for i in range(args.cards)]
            labels = {row["path"]: f"Fixture {i}" for i, row in enumerate(rows)}
            samples = {True: [], False: []}
            for trial in range(args.trials):
                for force in ([True, False] if trial % 2 == 0 else [False, True]):
                    # Warm the same card state outside each timed batch. Changing
                    # one same-width title forces a redraw of the equivalent layout.
                    render(rows, labels, str(config))
                    root.update_idletasks()
                    original = ui["connections_cards"].winfo_children()
                    start = time.perf_counter()
                    for j in range(args.refreshes):
                        names = dict(labels)
                        if force:
                            names[rows[0]["path"]] = f"Fixture {j % 2 + 1}"
                        render(rows, names, str(config))
                        root.update_idletasks()
                    samples[force].append((time.perf_counter() - start) * 1000)
                    if not force:
                        assert ui["connections_cards"].winfo_children() == original
            redraw, cached = (statistics.median(samples[mode]) for mode in (True, False))
            print(f"{args.cards} synthetic cards, {args.refreshes} refreshes, {args.trials} trials")
            print(f"Forced redraw median: {redraw:.3f} ms; unchanged refresh median: {cached:.3f} ms")
        finally:
            root.destroy()


if __name__ == "__main__":
    main()
