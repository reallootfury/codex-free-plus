"""Synthetic, isolated CMake clean-rebuild fixture. Run through CodSpeed."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cached", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="plus-compiler-cache-") as temp:
        root = Path(temp)
        env = os.environ.copy()
        # Use a disposable local cache, independent of user cache contents.
        for name in list(env):
            if name.startswith("CCACHE_"):
                del env[name]
        config = root / "ccache.conf"
        config.write_text("max_size = 128M\n", encoding="utf-8")
        env.update(CCACHE_CONFIGPATH=str(config), CCACHE_DIR=str(root / "cache"))

        def run(*command, capture=False):
            result = subprocess.run(command, cwd=root, env=env,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    text=True, check=False)
            if result.returncode:
                raise RuntimeError(f"{command!r}: {result.stdout}")
            return result.stdout if capture else None

        (root / "CMakeLists.txt").write_text(
            "cmake_minimum_required(VERSION 3.16)\nproject(cache_fixture C)\n"
            "add_library(fixture STATIC " + " ".join(f"f{i}.c" for i in range(24)) + ")\n",
            encoding="utf-8")
        for i in range(24):
            (root / f"f{i}.c").write_text(
                "#include <stdint.h>\n" + "\n".join(
                    f"uint32_t f_{i}_{j}(uint32_t x) {{ return (x * {j+3}u) ^ (x >> 3); }}"
                    for j in range(200)), encoding="utf-8")
        run("cmake", "-S", ".", "-B", "build", "-G", "Unix Makefiles",
            "-DCMAKE_BUILD_TYPE=Release")
        configure = ["cmake", "-S", ".", "-B", "build"]
        if args.cached:
            configure += ["-DCMAKE_C_COMPILER_LAUNCHER=ccache",
                          "-DCMAKE_CXX_COMPILER_LAUNCHER=ccache"]
        run(*configure)
        for _ in range(4):
            run("cmake", "--build", "build", "--clean-first", "--parallel", "4")
            assert (root / "build" / "libfixture.a").stat().st_size > 0
        if args.cached:
            import json
            stats = json.loads(run("ccache", "--print-stats", "--format=json", capture=True))
            # ccache JSON contains direct/preprocessed hits in its stats object.
            counters = stats.get("stats", stats)
            hits = int(counters.get("direct_cache_hit", 0)) + int(counters.get("preprocessed_cache_hit", 0))
            assert hits >= 72, stats
            print(f"verified {hits} cached compilations")


if __name__ == "__main__":
    main()
