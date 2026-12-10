import base64
from pathlib import Path
import tempfile
import unittest
import zlib

import workspace_sync as sync


class ExchangeTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.source = Path(self.tmp.name) / "source"
        self.dest = Path(self.tmp.name) / "dest"
        self.source.mkdir()
        self.dest.mkdir()
        self.name = sync.ARTIFACTS + "data.bin"
        self.body = bytes(range(256)) * 71 + b"\x00\xff"

    def put(self, root, name, data):
        p = root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)

    def transfer(self, name=None, expected=None):
        name = name or self.name
        info = sync.file_info(self.source, name)
        size, sha = info["bytes"], info["sha256"]
        sync.prepare(self.source, name, sha, size)
        offset = sync.progress(self.dest, name, sha, size)
        while offset < size:
            frame = sync.chunk(self.source, name, offset, size, sha)
            offset = sync.append(self.dest, name, sha, size, frame)
            self.assertEqual(sync.append(self.dest, name, sha, size, frame), offset)
        result = sync.finish(self.dest, name, sha, size, expected)
        sync.release(self.source, name, sha)
        return result

    def test_resume_and_exact_binary(self):
        self.put(self.source, self.name, self.body)
        sha, size = sync.digest(self.body), len(self.body)
        sync.prepare(self.source, self.name, sha, size)
        frame = sync.chunk(self.source, self.name, 0, size, sha)
        self.assertEqual(frame["codec"], "zlib")
        self.assertEqual(sync.append(self.dest, self.name, sha, size, frame), sync.CHUNK)
        self.assertFalse((self.dest / self.name).exists())
        self.assertEqual(self.transfer(), "created")
        self.assertEqual((self.dest / self.name).read_bytes(), self.body)
        self.assertEqual(sync.finish(self.dest, self.name, sha, size), "unchanged")
        self.assertEqual(sync.manifest(self.source, [self.name]), sync.manifest(self.dest, [self.name]))

    def test_conflict_and_explicit_update(self):
        self.put(self.source, self.name, self.body)
        self.put(self.dest, self.name, b"other edit")
        with self.assertRaisesRegex(ValueError, "conflict"):
            self.transfer()
        self.assertEqual((self.dest / self.name).read_bytes(), b"other edit")
        self.assertEqual(self.transfer(expected=sync.digest(b"other edit")), "updated")
        self.assertEqual((self.dest / self.name).read_bytes(), self.body)

    def test_bad_frames_and_whole_hash(self):
        self.put(self.source, self.name, self.body)
        size = len(self.body)
        sha = sync.digest(self.body)
        sync.prepare(self.source, self.name, sha, size)
        frame = sync.chunk(self.source, self.name, 0, size, sha)
        for bad in (dict(frame, sha256="0"*64), dict(frame, data=base64.b64encode(zlib.compress(b"x"*(sync.CHUNK+1))).decode()), dict(frame, offset=1)):
            with self.assertRaises(ValueError):
                sync.append(self.dest, self.name, sha, size, bad)
        wrong = "0"*64
        for offset in range(0, size, sync.CHUNK):
            sync.append(self.dest, self.name, wrong, size, sync.chunk(self.source, self.name, offset, size, sha))
        with self.assertRaisesRegex(ValueError, "Whole-file"):
            sync.finish(self.dest, self.name, wrong, size)
        self.assertFalse((self.dest / self.name).exists())

    def test_private_paths_and_empty_source(self):
        for name in ("../README.md", "C:/README.md", ".env", "target/debug/codex-free", "src/../Cargo.toml", "src/CON.rs"):
            with self.assertRaises(ValueError):
                sync.file_info(self.source, name)
        self.put(self.source, "src/empty.rs", b"")
        self.assertEqual(self.transfer("src/empty.rs"), "created")
        # Assemble the deliberately synthetic marker at runtime so the
        # release secret scanner still rejects it in actual payloads.
        self.put(self.source, "src/private.rs", b"-----BEGIN " + b"PRIVATE KEY-----")
        with self.assertRaisesRegex(ValueError, "private content"):
            sync.file_info(self.source, "src/private.rs")
        with self.assertRaises(ValueError):
            sync.manifest(self.source, ["src/A.rs", "src/a.rs"])

    def test_symlink_parent(self):
        other = self.source / "other"
        other.mkdir()
        try:
            (self.source / "src").symlink_to(other, target_is_directory=True)
        except OSError:
            self.skipTest("Symlink privilege unavailable")
        with self.assertRaises(ValueError):
            sync.file_info(self.source, "src/file.rs")

    def test_snapshot_is_stable_and_rejects_changed_source(self):
        self.put(self.source, self.name, self.body)
        sha, size = sync.digest(self.body), len(self.body)
        sync.prepare(self.source, self.name, sha, size)
        self.put(self.source, self.name, b"x"*size)
        frame = sync.chunk(self.source, self.name, 0, size, sha)
        self.assertEqual(frame["sha256"], sync.digest(self.body[:sync.CHUNK]))
        sync.release(self.source, self.name, sha)
        with self.assertRaisesRegex(ValueError, "Source changed"):
            sync.prepare(self.source, self.name, sha, size)


if __name__ == "__main__":
    unittest.main()
