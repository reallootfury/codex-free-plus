"""Measure stock synthetic benchmark commands and write one JSON report to stdout."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
WORKLOADS = {
    "listener-poll": ("bench_listener_poll.py", (), False),
    "managed-events": ("bench_managed_events.py", (), False),
    "connection-inventory": ("bench_connection_inventory.py", ("--mode", "overview-combined", "--trials", "1"), False),
    "connection-inventory-repeated": ("bench_connection_inventory.py", ("--mode", "overview-cached", "--trials", "12"), False),
    "desktop-connections": ("bench_connection_inventory.py", ("--mode", "desktop-combined", "--trials", "1"), False),
    "mcp-cold-start": ("bench_cold_start.py", ("--samples", "1"), True),
    "mcp-workload": ("bench_mcp_workload.py", (), True),
    "mcp-catalog-sparse": ("bench_mcp_catalog.py", (), True),
    "mcp-catalog-substring": ("bench_mcp_catalog.py", ("--mode", "substring"), True),
    "mcp-catalog-common": ("bench_mcp_catalog.py", ("--mode", "common"), True),
    "mcp-catalog-source-metadata": ("bench_mcp_catalog.py", ("--rich-source", "--mode", "common", "--searches", "16"), True),
    "mcp-catalog-source-filter": ("bench_mcp_catalog.py", ("--rich-source", "--sources", "8", "--tools", "16", "--searches", "0", "--source-searches", "128"), True),
    "mcp-upstream-startup": ("bench_mcp_catalog.py", ("--sources", "8", "--tools", "16", "--searches", "1", "--startup-delay-ms", "120"), True),
    "mcp-upstream-startup-skewed": (
        "bench_mcp_catalog.py",
        ("--sources", "8", "--tools", "16", "--searches", "1",
         "--startup-delay-ms", "75", "--first-startup-delay-ms", "250"),
        True,
    ),
    "mcp-deferred-catalog-first-use": (
        "bench_mcp_catalog.py",
        ("--sources", "8", "--tools", "16", "--searches", "1",
         "--startup-delay-ms", "120", "--defer-catalog-startup"),
        True,
    ),
}
HOME_VARS = ("HOME", "USERPROFILE", "CODEX_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
             "XDG_DATA_HOME", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TMP", "TEMP")
RSS_UNIT_BYTES = {"darwin": 1, "linux": 1024}


def base_environment():
    return {key: os.environ[key] for key in ("PATH", "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT")
            if key in os.environ}


def git_revision():
    env = {**base_environment(), "GIT_OPTIONAL_LOCKS": "0"}

    def read(*args):
        return subprocess.run(["git", "-c", "core.fsmonitor=false", *args], cwd=ROOT,
                              env=env, capture_output=True, timeout=5, check=True).stdout.strip()

    try:
        head = read("rev-parse", "HEAD").decode("ascii")
    except (OSError, ValueError, subprocess.SubprocessError):
        return {"head": None, "dirty": None}
    try:
        dirty = bool(read("status", "--porcelain=v1", "--untracked-files=normal"))
    except (OSError, subprocess.SubprocessError):
        dirty = None
    return {"head": head, "dirty": dirty}


def measure(command, rss_unit):
    with tempfile.TemporaryDirectory(prefix="cfplus-bench-") as directory:
        env = {**base_environment(), **dict.fromkeys(HOME_VARS, directory)}
        start = time.perf_counter_ns()
        with subprocess.Popen(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL) as child:
            usage = None
            if rss_unit is not None:
                _, status, usage = os.wait4(child.pid, 0)
                child.returncode = os.waitstatus_to_exitcode(status)
            else:
                child.wait()
            wall_ns = time.perf_counter_ns() - start
        if child.returncode:
            raise RuntimeError(f"Benchmark command exited with status {child.returncode}")
    return {
        "wall_ms": wall_ns / 1_000_000,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1_000 if usage is not None else None,
        "peak_rss_bytes": usage.ru_maxrss * rss_unit if usage is not None and usage.ru_maxrss > 0 else None,
    }


def percentiles(values):
    ordered = sorted(value for value in values if value is not None)
    return {f"p{p}": ordered[(p * len(ordered) + 99) // 100 - 1] if ordered else None
            for p in (50, 95, 99)}


def binary_digest(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def run(workload, trials, warmups, binary):
    script, args, _ = WORKLOADS[workload]
    command = [sys.executable, "-E", "-s", "-B", f"packaging/{script}", *args]
    if binary is not None:
        command += ["--binary", str(binary)]
    revision = git_revision()
    rss_unit = RSS_UNIT_BYTES.get(sys.platform) if hasattr(os, "wait4") else None
    for _ in range(warmups):
        measure(command, rss_unit)
    samples = [measure(command, rss_unit) for _ in range(trials)]
    return {
        "schema_version": 1,
        "workload": workload,
        "command": command,
        "workload_sha256": binary_digest(ROOT / "packaging" / script),
        "binary_sha256": binary_digest(binary) if binary is not None else None,
        "revision": revision,
        "environment": {"os": platform.system(), "os_release": platform.release(),
                        "machine": platform.machine(), "processor": platform.processor() or None,
                        "logical_cpus": os.cpu_count(), "python": platform.python_version()},
        "cache_policy": {"fresh_process_and_home_per_trial": True, "warmup_trials": warmups,
                         "host_os_caches": "uncontrolled"},
        "measurement_scope": "whole command from spawn to exit, including interpreter and fixture setup",
        "resource_accounting": {
            "cpu_ms": "OS wait4 user plus system time; may include reaped descendants" if rss_unit is not None else None,
            "peak_rss_bytes": "OS wait4 peak RSS; not concurrent process-tree memory" if rss_unit is not None else None,
        },
        "percentile_method": "nearest-rank",
        "trial_count": trials,
        "samples": samples,
        "summary": {metric: percentiles(sample[metric] for sample in samples) for metric in samples[0]},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workload", choices=WORKLOADS)
    parser.add_argument("--trials", type=int, default=10, help="Measured fresh processes (default: 10)")
    parser.add_argument("--warmups", type=int, default=2, help="Unmeasured fresh processes (default: 2)")
    parser.add_argument("--binary", type=Path, help="Prebuilt bridge executable, required for MCP workloads")
    args = parser.parse_args()
    if not 1 <= args.trials <= 1000 or not 0 <= args.warmups <= 100:
        parser.error("use 1-1000 trials and 0-100 warmups")
    if WORKLOADS[args.workload][2] != (args.binary is not None):
        parser.error("--binary is required for MCP workloads and accepted only for those workloads")
    try:
        binary = args.binary.resolve(strict=True) if args.binary is not None else None
        if binary is not None and not binary.is_file():
            raise ValueError("--binary must be a regular file")
        report = run(args.workload, args.trials, args.warmups, binary)
        print(json.dumps(report, indent=2, allow_nan=False))
    except (OSError, ValueError, RuntimeError) as error:
        parser.exit(1, f"Benchmark failed: {error}\n")


if __name__ == "__main__":
    main()
