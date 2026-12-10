#!/usr/bin/env python3
"""Isolated, opt-in Rust instrumentation PGO; never install the candidate.

Training exercises only synthetic examples, not live projects or credentials.
Use CodSpeed on matching-compiler baseline and candidate before promoting.
"""
import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
TRAIN = [
    ("bench_pipeline", ["--train"]),
    ("bench_structured_output", ["--check"]),
    ("bench_compare_context", ["--check"]),
    ("bench_wide_inventory", ["indexed", "--check"]),
    ("bench_wide_inventory", ["pool", "--check"]),
    ("bench_index_connection", ["--check"]),
]


def run(cmd, env=None, capture=False, cwd=ROOT):
    print("+", shlex.join(str(x) for x in cmd), flush=True)
    result = subprocess.run([str(x) for x in cmd], cwd=cwd, env=env,
                            text=True, capture_output=capture, check=True)
    if capture:
        if result.stderr:
            print(result.stderr, file=sys.stderr, end="")
        if "LLVM Profile Error" in result.stderr or "LLVM Profile Error" in result.stdout:
            raise RuntimeError("LLVM profiling runtime rejected the instrumented binary")
        return result.stdout


def stage_environment(base, host, flags, native_flag):
    env = base.copy()
    env["RUSTFLAGS"] = flags
    if "apple-darwin" in host:
        # cc 1.4.3 forwards Rust PGO flags to Apple Clang. Apple's raw
        # profile format may differ from rustc's compiler-rt. Keep C/C++
        # dependencies uninstrumented and use Rust-only PGO on Darwin.
        # cc appends environment flags after inherited Rust flags.
        for name in ("CFLAGS", "CXXFLAGS"):
            key = f"{name}_{host}"
            env[key] = " ".join(filter(None, (env.get(key), native_flag)))
    return env


def probe_mixed_profile(work, rust, host, base, profdata):
    """Prove generation, merge and use across the Rust/C boundary first."""
    project = work / "probe"
    (project / "src").mkdir(parents=True)
    (project / "Cargo.toml").write_text(
        '[package]\nname="pgo-mixed-probe"\nversion="0.0.0"\n'
        'edition="2024"\n[build-dependencies]\ncc="=1.4.3"\n'
        '[profile.release]\nlto="thin"\n', encoding="utf-8")
    (project / "build.rs").write_text(
        'fn main(){cc::Build::new().file("native.c").compile("pgo_native");}\n',
        encoding="utf-8")
    (project / "native.c").write_text(
        'unsigned native_value(unsigned n){return n*3u+7u;}\n', encoding="utf-8")
    (project / "src/main.rs").write_text(
        'unsafe extern "C" { fn native_value(n:u32)->u32; }\n'
        'fn main(){let n=std::hint::black_box(5u32);'
        'assert_eq!(unsafe{native_value(n)},22);println!("mixed PGO probe passed");}\n',
        encoding="utf-8")
    raw = project / "raw"
    raw.mkdir()
    merged = project / "probe.profdata"
    run(rust + ["cargo", "generate-lockfile", "--offline"], env=base, cwd=project)
    common = rust + ["cargo", "build", "--release", "--locked", "--offline",
                     "--target", host]
    generate = stage_environment(base, host, f"-Cprofile-generate={raw}",
                                 "-fno-profile-generate")
    generate["LLVM_PROFILE_FILE"] = str(raw / "%m-%p.profraw")
    run(common + ["--target-dir", project/"generate"], env=generate, cwd=project)
    suffix = ".exe" if "windows" in host else ""
    binary = f"pgo-mixed-probe{suffix}"
    print(run([project/"generate"/host/"release"/binary], env=generate, capture=True))
    profiles = sorted(raw.glob("*.profraw"))
    if not profiles or not all(p.stat().st_size for p in profiles):
        raise RuntimeError("mixed-language probe generated no usable profiles")
    run([profdata, "merge", "-sparse", *profiles, "-o", merged])
    optimize = stage_environment(base, host, f"-Cprofile-use={merged}", "-fno-profile-use")
    run(common + ["--target-dir", project/"use"], env=optimize, cwd=project)
    print(run([project/"use"/host/"release"/binary], capture=True))
    print("Mixed Rust/C generation, merge and profile-use probe passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", default="stable")
    parser.add_argument("--work", default="target/pgo7-experiment")
    parser.add_argument("--profdata", default="llvm-profdata")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--execute", action="store_true")
    parser.add_argument("--probe-only", action="store_true",
                        help="Run the mixed Rust/C profile preflight without building the bridge")
    parser.add_argument("--baseline", action="store_true",
                        help="Also build a same-compiler non-PGO baseline for CodSpeed A/B")
    args = parser.parse_args()
    if not 1 <= args.jobs <= 8:
        parser.error("jobs must be 1..8")
    work = (ROOT / args.work).resolve()
    if work.parent != (ROOT / "target").resolve() or not work.name.startswith("pgo"):
        parser.error("work must be a new pgo* directory directly under target/")
    if work.exists():
        parser.error("work directory exists; choose a fresh name to preserve evidence")
    rust = ["rustup", "run", args.toolchain]
    compiler = run(["rustup", "which", "--toolchain", args.toolchain, "rustc"], capture=True).strip()
    version = run(rust + ["rustc", "-vV"], capture=True)
    host = re.search(r"^host: (\S+)", version, re.M).group(1)
    llvm = re.search(r"^LLVM version: (\d+)", version, re.M).group(1)
    prof_version = run([args.profdata, "--version"], capture=True)
    prof_llvm = re.search(r"LLVM version (\d+)", prof_version)
    if not prof_llvm or prof_llvm.group(1) != llvm:
        raise RuntimeError("llvm-profdata major version does not match rustc LLVM")
    print(version, prof_version, sep="\n")
    raw = work / "raw"
    merged = work / "merged.profdata"
    targets = ["--bin", "codex-free"]
    for name in dict.fromkeys(name for name, _ in TRAIN):
        targets += ["--example", name]
    common = rust + ["cargo", "build", "--release", "--locked", "--offline",
                     "-j", str(args.jobs), "--target", host]
    stages = [(work/"instrumented", f"-Cprofile-generate={raw}"),
              (work/"optimized", f"-Cprofile-use={merged}")]
    if args.baseline:
        print("Same-compiler baseline:", work/"baseline")
    print("Training examples:", TRAIN)
    for output, flags in stages:
        print("RUSTFLAGS=", flags, "\n", shlex.join(map(str,common+["--target-dir",output]+targets)))
    if not args.execute and not args.probe_only:
        return
    raw.mkdir(parents=True)
    env = os.environ.copy()
    # Keep the selected compiler/flags isolated from the operator's shell.
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
        env.pop(key, None)
    # Cargo can resolve a different compiler through PATH (e.g. Homebrew).
    # Pin the actual rustc used in both stages to the inspected toolchain.
    env["RUSTC"] = compiler
    probe_mixed_profile(work, rust, host, env, args.profdata)
    if args.probe_only:
        return
    generate = stage_environment(env, host, stages[0][1], "-fno-profile-generate")
    run(common + ["--target-dir", stages[0][0]] + targets, env=generate)
    suffix = ".exe" if "windows" in host else ""
    release = stages[0][0] / host / "release"
    # Distinct process/profile names avoid overwriting training evidence.
    generate["LLVM_PROFILE_FILE"] = str(raw / "%m-%p.profraw")
    for name, flags in TRAIN:
        print(run([release/"examples"/(name+suffix)]+flags, env=generate,capture=True))
    print(run([release/("codex-free"+suffix),"--version"],env=generate,capture=True))
    profiles = sorted(raw.glob("*.profraw"))
    if not profiles or not all(p.stat().st_size for p in profiles):
        raise RuntimeError("training did not emit nonempty raw profiles")
    run([args.profdata,"merge","-sparse",*profiles,"-o",merged])
    run([args.profdata,"show",merged])
    optimize = stage_environment(env, host, stages[1][1], "-fno-profile-use")
    run(common+["--target-dir",stages[1][0]]+targets,env=optimize)
    optimized = stages[1][0]/host/"release"
    for name, flags in TRAIN:
        # The pipeline train mode executes the same synthetic assertions.
        print(run([optimized/"examples"/(name+suffix)]+flags,capture=True))
    if args.baseline:
        run(common+["--target-dir",work/"baseline"]+targets,env=env)
        print("Same-compiler baseline:", work/"baseline"/host/"release")
    print("Experimental candidate:", optimized/("codex-free"+suffix))
    print("Not installed. Same-compiler CodSpeed A/B and full release tests required.")


if __name__ == "__main__":
    main()
