"""Exercise an isolated real Cargo+sccache build, without global configuration."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target" / "release" / "codex-free"


@unittest.skipUnless(os.name == "posix" and shutil.which("sccache") and shutil.which("cargo"), "requires native Unix Cargo and sccache")
class ManagedSccacheTest(unittest.TestCase):
    def test_cache_hit_and_daemon_cleanup(self):
        # Short socket paths on Darwin as well as Linux.
        with tempfile.TemporaryDirectory(prefix="cf-sc-", dir="/tmp") as tmp:
            root = Path(tmp).resolve()
            (root / "src").mkdir()
            (root / "Cargo.toml").write_text('[package]\nname="fixture"\nversion="0.1.0"\nedition="2024"\n[lib]\npath="src/lib.rs"\n')
            (root / "src/lib.rs").write_text('pub fn fixture() -> u32 { 42 }\n')
            env = os.environ.copy()
            env["SCCACHE_DIR"] = str(root / "unmanaged")
            env["SCCACHE_CONF"] = str(root / "invalid-global-config")
            env["SCCACHE_SERVER_UDS"] = str(root / "unmanaged.sock")
            base = [str(BIN), "compiler-cache", "--work-dir", str(root), "--backend", "sccache", "--budget-mib", "64"]
            def run(args, success=True):
                result = subprocess.run(args, cwd=root, env=env, text=True, capture_output=True, timeout=120)
                if success:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                else:
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                return result.stdout + result.stderr
            run(["cargo", "generate-lockfile", "--offline"])
            # A distribution can package older sccache builds without
            # private Unix-socket support. Exercise the rejection rather
            # than treating a PATH hit as a compatible managed backend.
            version = run(["sccache", "--version"]).strip()
            parsed = re.fullmatch(r"sccache (\d+)\.(\d+)\.(\d+)", version)
            if parsed and tuple(map(int, parsed.groups())) < (0, 20, 1):
                result = run(base + ["build"], success=False)
                self.assertIn("requires version 0.20.1 or newer", result)
                self.assertFalse((root / "target/.cf-sccache/server.sock").exists())
                self.assertFalse((root / "unmanaged.sock").exists())
                self.skipTest(f"{version}: verified rejection; managed cache-hit test requires 0.20.1+")
            cache = root / "target" / ".cf-sccache"
            try:
                run(base + ["build"])
                run(["cargo", "clean", "--target-dir", str(cache / "build")])
                result = run(base + ["build"])
                # Recompilation with identical inputs must produce a real hit.
                hits = re.search(r"(?m)^Cache hits\s+(\d+)\s*$", result)
                self.assertIsNotNone(hits, result)
                self.assertGreaterEqual(int(hits.group(1)), 1, result)
                status = run(base + ["status"])
                self.assertIn("daemon: stopped", status)
                self.assertIn("Last successful build statistics", status)
                self.assertIn(hits.group(0), status)
                (root / "src/lib.rs").write_text("not valid rust !!!\n")
                run(base + ["build"], success=False)
                self.assertIn("is stopped", run(base + ["stop"]))
                self.assertFalse((root / "unmanaged").exists())
                self.assertFalse((root / "unmanaged.sock").exists())
                print(f"Verified {hits.group(1)} isolated sccache hit(s) and failure-path daemon cleanup")
            finally:
                if cache.exists():
                    run(base + ["stop"])


if __name__ == "__main__":
    unittest.main()
