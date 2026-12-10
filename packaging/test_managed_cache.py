"""Real isolated CMake/ccache smoke test, no user cache or source touched."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target" / "release" / ("codex-free.exe" if os.name == "nt" else "codex-free")


@unittest.skipUnless(shutil.which("cmake") and shutil.which("ccache") and shutil.which("make") and os.name == "posix", "requires native Unix CMake, make and ccache")
class ManagedCacheTest(unittest.TestCase):
    def test_two_builds_and_explicit_trim(self):
        with tempfile.TemporaryDirectory(prefix="cf-cache-fixture-") as tmp:
            root = Path(tmp)
            (root / "CMakeLists.txt").write_text("cmake_minimum_required(VERSION 3.20)\nproject(CacheFixture C CXX)\nadd_executable(fixture main.c)\n")
            (root / "main.c").write_text("int main(void) {return 0;}\n")
            env = {k:v for k,v in os.environ.items() if not k.upper().startswith("CCACHE_")}
            # These hostile inherited values must not affect managed children.
            sentinel = root / "unmanaged"
            env["CCACHE_DIR"] = str(sentinel)
            env["CCACHE_CONFIGPATH"] = str(root / "nonexistent-user-config")
            def run(args, check=True):
                result = subprocess.run(args, cwd=root, env=env, capture_output=True, text=True, timeout=90)
                if check:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                return result
            run(["cmake", "-S", ".", "-B", "build", "-G", "Unix Makefiles"])
            base = [str(BIN), "compiler-cache", "--work-dir", str(root), "--budget-mib", "64"]
            run(base + ["build", "--configure"])
            run(["cmake", "--build", "build", "--target", "clean"])
            run(base + ["build"])
            managed = root / "build" / ".codex-free-ccache"
            self.assertFalse(sentinel.exists())
            stats_env = {k:v for k,v in env.items() if not k.upper().startswith("CCACHE_")}
            stats_env.update(CCACHE_DIR=str(managed / "data"), CCACHE_CONFIGPATH=str(managed / "ccache.conf"), CCACHE_REMOTE_STORAGE="")
            raw = subprocess.check_output(["ccache", "--print-stats"], cwd=root, env=stats_env, text=True)
            stats = dict(line.split() for line in raw.splitlines() if len(line.split()) == 2)
            hits = int(stats.get("direct_cache_hit", 0)) + int(stats.get("preprocessed_cache_hit", 0))
            self.assertGreaterEqual(hits, 1, raw)
            self.assertNotEqual(run(base + ["trim"], check=False).returncode, 0)
            run(base + ["trim", "--confirm-trim"])
            run(base + ["status"])
            self.assertFalse(sentinel.exists())
            print(f"Isolated ccache fixture observed {hits} cache hit(s)")


if __name__ == "__main__":
    unittest.main()
