#!/usr/bin/env python3
"""Type-check native I/O, memory-pressure and managed-cache modules for other targets.

This deliberately excludes bundled C dependencies and the rest of the server.
It is not a native link, runtime, or full-server compatibility test.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", default="stable", help="rustup toolchain owning the installed targets")
    parser.add_argument("targets", nargs="+", choices=["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-pc-windows-gnu", "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc", "aarch64-apple-darwin", "x86_64-apple-darwin"])
    args = parser.parse_args()
    with (ROOT / "Cargo.lock").open("rb") as lock:
        versions = {p["name"]: p["version"] for p in tomllib.load(lock)["package"] if p["name"] in ("tokio", "tokio-uring", "libc", "clap", "anyhow", "tempfile")}
    target = ROOT / "target" / "native-io-check"
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="check-", dir=target) as tmp:
        tmp = Path(tmp)
        # The production code is compiled unchanged. Only the application
        # admission type is represented by its two actual semaphore fields.
        (tmp / "lib.rs").write_text(
            '#![allow(dead_code)]\nmod types { pub struct ScanPermit { _global: tokio::sync::OwnedSemaphorePermit, _project: Option<tokio::sync::OwnedSemaphorePermit> } }\n'
            '#[path=' + json.dumps(str(ROOT / "src/tools/native_file_io.rs")) + ']\nmod native_file_io;\n'
            '#[path=' + json.dumps(str(ROOT / "src/resource_pressure.rs")) + ']\nmod resource_pressure;\n'
            '#[path=' + json.dumps(str(ROOT / "src/compiler_cache.rs")) + ']\nmod compiler_cache;\n', encoding="utf-8")
        (tmp / "Cargo.toml").write_text(f'''[package]
name = "codex-free-native-io-check"
version = "0.0.0"
edition = "2024"
[lib]
path = "lib.rs"
[dependencies]
tokio = {{ version = "={versions['tokio']}", features = ["full"] }}
clap = {{ version = "={versions['clap']}", features = ["derive"] }}
anyhow = "={versions['anyhow']}"
tempfile = "={versions['tempfile']}"
[target.'cfg(unix)'.dependencies]
libc = "={versions['libc']}"
[target.'cfg(target_os="linux")'.dependencies]
tokio-uring = "={versions['tokio-uring']}"
[target.'cfg(windows)'.dependencies]
windows-sys = {{ version = "=0.59.0", features = ["Win32_Foundation", "Win32_Storage_FileSystem", "Win32_System_IO", "Win32_System_Threading", "Win32_System_SystemInformation"] }}
''', encoding="utf-8")
        shutil.copyfile(ROOT / "Cargo.lock", tmp / "Cargo.lock")
        env = os.environ.copy()
        env["RUSTC"] = subprocess.check_output(["rustup", "which", "--toolchain", args.toolchain, "rustc"], text=True).strip()
        for triple in args.targets:
            subprocess.run(["rustup", "run", args.toolchain, "cargo", "check", "--offline", "--lib", "--target", triple,
                            "--manifest-path", str(tmp / "Cargo.toml"), "--target-dir", str(target)], env=env, check=True)
            print(f"Native I/O, pressure and cache module type-check passed: {triple}", flush=True)


if __name__ == "__main__":
    main()
