#!/usr/bin/env python3
"""Bounded macOS incident sampler. No arguments, environments or chat data logged."""
import argparse
import json
import re
import subprocess
import sys
import time
from pathlib import PurePath


def command(*args):
    return subprocess.run(args, capture_output=True, text=True, check=True, timeout=5).stdout


def group(executable):
    name = PurePath(executable).name
    if name == "codex-free":
        return "bridge"
    if name == "tunnel-client-runtime":
        return "tunnel"
    if name == "Code Helper (Renderer)":
        return "vscode_renderer"
    if name == "Code Helper (Plugin)":
        return "vscode_extension_host"
    if name == "Code" or name.startswith("Code Helper"):
        return "vscode_other"
    if name == "codex":
        return "codex"
    if name in ("rustc", "cargo", "clang", "clang++", "cc", "ld", "lld"):
        return "compiler"
    if name == "codex-free-nl-embed":
        return "apple_embedding"
    if name.lower().startswith("python"):
        return "python_all"
    if name.startswith("Google Chrome"):
        return "chrome"
    return None


def summarize(processes):
    groups = {}
    for line in processes.splitlines():
        fields = line.strip().split(maxsplit=3)
        if len(fields) != 4:
            continue
        try:
            rss = int(fields[2])
        except ValueError:
            continue
        kind = group(fields[3])
        if kind is None or rss < 0:
            continue
        entry = groups.setdefault(kind, {"count": 0, "rss_kib_sum": 0, "rss_kib_max": 0})
        entry["count"] += 1
        entry["rss_kib_sum"] += rss
        entry["rss_kib_max"] = max(entry["rss_kib_max"], rss)
    return groups


def sample():
    swap = command("sysctl", "-n", "vm.swapusage")
    pressure = command("memory_pressure", "-Q")
    used = re.search(r"used\s*=\s*([0-9.]+)([KMG])", swap)
    free = re.search(r"System-wide memory free percentage:\s*(\d+)%", pressure)
    groups = summarize(command("ps", "-axo", "pid=,ppid=,rss=,comm="))
    return {"unix_time": time.time(),
            "swap_used_mib": (float(used[1]) * {"K": 1/1024, "M": 1, "G": 1024}[used[2]]) if used else None,
            "system_memory_free_percent": int(free[1]) if free else None,
            "groups": groups}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, choices=range(1, 121), default=30, metavar="1..120")
    parser.add_argument("--interval", type=int, choices=range(1, 11), default=2, metavar="1..10")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("This sampler requires macOS")
    start = time.monotonic()
    deadline = start + args.seconds
    while True:
        print(json.dumps(sample(), sort_keys=True), flush=True)
        now = time.monotonic()
        if now + args.interval > deadline:
            break
        time.sleep(args.interval)


if __name__ == "__main__":
    main()
