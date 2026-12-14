import base64
import http.client
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import unittest
import zlib

import workspace_sync as sync
from bench_cold_start import measure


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

    def install_cli(self, root):
        package = root / "packaging"
        package.mkdir()
        for name in ("workspace_sync.py", "package_source.py"):
            shutil.copyfile(Path(sync.__file__).with_name(name), package / name)

    def cli(self, root, action, payload, *, positional=False):
        encoded = payload if isinstance(payload, bytes) else json.dumps(payload, ensure_ascii=False).encode("utf-8")
        arg = encoded.decode("utf-8") if positional else "-"
        return subprocess.run([sys.executable, "-B", str(root / "packaging/workspace_sync.py"), action, arg],
                              input=b"" if positional else encoded, capture_output=True, cwd=root, timeout=10)

    def test_subprocess_stdin_relay_resumes_with_binary_and_unicode(self):
        source = self.source.with_name("source with spaces")
        dest = self.dest.with_name("destination with spaces")
        source.mkdir()
        dest.mkdir()
        for root in (source, dest):
            self.install_cli(root)
        name = sync.ARTIFACTS + "generated résumé.bin"
        body = random.Random(2).randbytes(sync.CHUNK) + b"a" * 100
        self.put(source, name, body)

        def invoke(root, action, data, *, positional=False):
            result = self.cli(root, action, data, positional=positional)
            self.assertEqual(result.returncode, 0, result.stderr.decode("utf-8", errors="replace"))
            return json.loads(result.stdout)

        info, = invoke(source, "manifest", {"paths": [name]}, positional=True)
        payload = {"path": name, "sha256": info["sha256"], "size": info["bytes"]}
        self.assertEqual(payload["sha256"], sync.digest(body))
        self.assertEqual(invoke(source, "prepare", payload), "ready")
        raw = invoke(source, "chunk", {**payload, "offset": 0})
        self.assertEqual(raw["codec"], "raw")
        self.assertEqual(invoke(dest, "append", {**payload, "frame": raw}), sync.CHUNK)
        self.assertEqual(invoke(dest, "append", {**payload, "frame": raw}), sync.CHUNK)
        self.assertFalse((dest / name).exists())

        offset = invoke(dest, "progress", payload)
        self.assertEqual(offset, sync.CHUNK)
        compressed = invoke(source, "chunk", {**payload, "offset": offset})
        self.assertEqual(compressed["codec"], "zlib")
        self.assertEqual(invoke(dest, "append", {**payload, "frame": compressed}), len(body))

        self.put(dest, name, b"existing fixture")
        conflict = self.cli(dest, "finish", payload)
        self.assertNotEqual(conflict.returncode, 0)
        self.assertIn(b"conflict", conflict.stderr)
        self.assertEqual((dest / name).read_bytes(), b"existing fixture")
        (dest / name).unlink()
        self.assertEqual(invoke(dest, "finish", payload), "created")
        self.assertEqual((dest / name).read_bytes(), body)
        self.assertEqual(invoke(dest, "manifest", {"paths": [name]}), [info])
        self.assertEqual(invoke(source, "release", payload), "released")

    def test_subprocess_rejects_oversized_or_multiple_stdin_requests(self):
        self.install_cli(self.source)
        valid = b'{"paths":["src/missing.rs"]}'
        oversized = self.cli(self.source, "manifest", valid + b" " * (128 * 1024))
        self.assertNotEqual(oversized.returncode, 0)
        self.assertIn(b"request exceeds the byte limit", oversized.stderr)
        self.assertEqual(oversized.stdout, b"")
        multiple = self.cli(self.source, "manifest", valid + b"\n" + valid)
        self.assertNotEqual(multiple.returncode, 0)
        self.assertEqual(multiple.stdout, b"")

    def test_request_file_is_scoped_and_byte_limited(self):
        self.install_cli(self.source)
        name = sync.REQUESTS + "request.json"
        valid = b'{"paths":["src/missing.rs"]}'
        self.put(self.source, name, valid)
        accepted = self.cli(self.source, "manifest", ("@" + name).encode(), positional=True)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout)[0]["bytes"], None)
        self.put(self.source, name, valid + b" " * sync.MAX_REQUEST_BYTES)
        oversized = self.cli(self.source, "manifest", ("@" + name).encode(), positional=True)
        self.assertNotEqual(oversized.returncode, 0)
        self.assertIn(b"request exceeds the byte limit", oversized.stderr)
        for bad in ("@packaging/fixture.json", "@" + sync.REQUESTS + "../fixture.json"):
            rejected = self.cli(self.source, "manifest", bad.encode(), positional=True)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertEqual(rejected.stdout, b"")

    def test_subprocess_batch_can_resume_a_single_frame_transfer(self):
        for root in (self.source, self.dest):
            self.install_cli(root)
        name = sync.ARTIFACTS + "generated résumé.bin"
        body = random.Random(42).randbytes(sync.CHUNK) + b"x" * sync.CHUNK + b"\x00\xff"
        self.put(self.source, name, body)
        payload = {"path": name, "sha256": sync.digest(body), "size": len(body)}

        def invoke(root, action, request):
            result = self.cli(root, action, request)
            self.assertEqual(result.returncode, 0, result.stderr.decode("utf-8", errors="replace"))
            return json.loads(result.stdout)

        invoke(self.source, "prepare", payload)
        first = invoke(self.source, "chunk", {**payload, "offset": 0})
        self.assertEqual(invoke(self.dest, "append", {**payload, "frame": first}), sync.CHUNK)
        frames = invoke(self.source, "chunks", {**payload, "offset": 0})
        self.assertEqual(frames[0], first)
        self.assertEqual([frame["codec"] for frame in frames], ["raw", "zlib", "raw"])
        request = {**payload, "frames": frames}
        self.assertEqual(invoke(self.dest, "append-batch", request), len(body))
        self.assertEqual(invoke(self.dest, "append-batch", request), len(body))
        self.assertFalse((self.dest / name).exists())
        self.assertEqual(invoke(self.dest, "finish", payload), "created")
        self.assertEqual((self.dest / name).read_bytes(), body)

    def test_batch_prevalidates_every_frame_and_existing_overlap(self):
        self.put(self.source, self.name, self.body)
        size, sha = len(self.body), sync.digest(self.body)
        sync.prepare(self.source, self.name, sha, size)
        with self.assertRaisesRegex(ValueError, "frames"):
            sync.chunks(self.source, self.name, 0, size, sha, limit=9)
        frames = sync.chunks(self.source, self.name, 0, size, sha)
        corrupt = [*frames[:-1], {**frames[-1], "sha256": "0" * 64}]
        with self.assertRaisesRegex(ValueError, "Chunk integrity"):
            sync.append_batch(self.dest, self.name, sha, size, corrupt)
        self.assertEqual(sync.progress(self.dest, self.name, sha, size), 0)
        with self.assertRaisesRegex(ValueError, "contiguous"):
            sync.append_batch(self.dest, self.name, sha, size, [frames[0], frames[-1]])
        self.assertEqual(sync.progress(self.dest, self.name, sha, size), 0)

        staged = sync.stage_path(self.dest, self.name, sha)
        staged.parent.mkdir(parents=True)
        prefix = bytearray(self.body[:sync.CHUNK + 9])
        prefix[-1] ^= 1
        staged.write_bytes(prefix)
        with self.assertRaisesRegex(ValueError, "Conflicting staged bytes"):
            sync.append_batch(self.dest, self.name, sha, size, frames)
        self.assertEqual(staged.read_bytes(), prefix)
        staged.write_bytes(self.body[:sync.CHUNK + 9])
        resume = sync.chunks(self.source, self.name, sync.CHUNK + 9, size, sha)
        self.assertEqual(sync.append_batch(self.dest, self.name, sha, size, resume), size)
        self.assertEqual(sync.finish(self.dest, self.name, sha, size), "created")
        self.assertEqual((self.dest / self.name).read_bytes(), self.body)

    def test_batch_fits_reply_budget_and_resumes_at_returned_offset(self):
        rng = random.Random(42)
        body = rng.randbytes(sync.CHUNK) + b"x" * sync.CHUNK + rng.randbytes(sync.CHUNK)
        size, sha = len(body), sync.digest(body)
        self.put(self.source, self.name, body)
        sync.prepare(self.source, self.name, sha, size)

        budget = sync.MIN_REPLY_BYTES
        with self.assertRaisesRegex(ValueError, "maxReplyBytes"):
            sync.chunks(self.source, self.name, 0, size, sha, max_reply_bytes=budget - 1)
        frames = sync.chunks(self.source, self.name, 0, size, sha, max_reply_bytes=budget)
        self.assertEqual([frame["codec"] for frame in frames], ["raw", "zlib"])
        self.assertLessEqual(len(json.dumps(frames, separators=(",", ":"))), budget)
        offset = sync.append_batch(self.dest, self.name, sha, size, frames)
        self.assertEqual(offset, sync.CHUNK * 2)
        later = sync.chunks(self.source, self.name, offset, size, sha, max_reply_bytes=budget)
        self.assertEqual(len(later), 1)
        self.assertEqual(sync.append_batch(self.dest, self.name, sha, size, later), size)
        self.assertEqual(sync.finish(self.dest, self.name, sha, size), "created")
        self.assertEqual((self.dest / self.name).read_bytes(), body)

    def test_progress_recognizes_verified_completion_after_lost_reply(self):
        size, sha = len(self.body), sync.digest(self.body)
        self.put(self.source, self.name, self.body)
        self.assertEqual(self.transfer(), "created")
        self.assertEqual(sync.progress(self.dest, self.name, sha, size), size)
        self.assertEqual(sync.finish(self.dest, self.name, sha, size), "unchanged")

        sync.prepare(self.source, self.name, sha, size)
        first = sync.chunk(self.source, self.name, 0, size, sha)
        self.assertEqual(sync.append(self.dest, self.name, sha, size, first), sync.CHUNK)
        self.assertEqual(sync.finish(self.dest, self.name, sha, size), "unchanged")
        self.assertFalse(sync.stage_path(self.dest, self.name, sha).exists())

        self.put(self.dest, self.name, b"z" * size)
        self.assertEqual(sync.progress(self.dest, self.name, sha, size), 0)
        with self.assertRaisesRegex(ValueError, "conflict"):
            sync.finish(self.dest, self.name, sha, size)

    def test_large_compressed_batch_stays_within_reply_and_decoded_limits(self):
        for root in (self.source, self.dest):
            self.install_cli(root)
        body = b"synthetic fixture" * (sync.CHUNK * 65 // len(b"synthetic fixture"))
        self.put(self.source, self.name, body)
        payload = {"path": self.name, "sha256": sync.digest(body), "size": len(body)}
        self.assertEqual(self.cli(self.source, "prepare", payload).returncode, 0)

        budget = 24 * 1024
        request = {**payload, "offset": 0, "limit": 64, "maxReplyBytes": budget}
        reply = self.cli(self.source, "chunks", request)
        self.assertEqual(reply.returncode, 0, reply.stderr.decode(errors="replace"))
        self.assertLessEqual(len(reply.stdout.rstrip()), budget)
        frames = json.loads(reply.stdout)
        self.assertEqual(len(frames), 64)
        self.assertTrue(all(frame["codec"] == "zlib" for frame in frames))
        rejected = self.cli(self.dest, "append-batch", {**payload, "frames": frames + frames[:1]})
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn(b"1..64 frames", rejected.stderr)
        appended = self.cli(self.dest, "append-batch", {**payload, "frames": frames})
        self.assertEqual(appended.returncode, 0, appended.stderr.decode(errors="replace"))
        offset = json.loads(appended.stdout)
        self.assertEqual(offset, sync.CHUNK * 64)
        last = self.cli(self.source, "chunks", {**request, "offset": offset})
        self.assertEqual(last.returncode, 0, last.stderr.decode(errors="replace"))
        self.assertEqual(sync.append_batch(self.dest, self.name, payload["sha256"], len(body),
                                           json.loads(last.stdout)), len(body))
        self.assertEqual(self.cli(self.dest, "finish", payload).returncode, 0)
        self.assertEqual((self.dest / self.name).read_bytes(), body)

    @unittest.skipUnless(os.environ.get("CODEX_FREE_WORKSPACE_SYNC_TEST_BINARY"), "Requires a staged bridge binary")
    def test_authenticated_mcp_batch_relay(self):
        binary = Path(os.environ["CODEX_FREE_WORKSPACE_SYNC_TEST_BINARY"]).resolve(strict=True)
        command = sys.executable
        settings = {"allowedCommands": [command], "output": {"maxToolOutputTokens": 16384}}
        rng = random.Random(42)
        body = rng.randbytes(sync.CHUNK) + b"x" * sync.CHUNK + rng.randbytes(sync.CHUNK) + b"\x00\xff"
        for root in (self.source, self.dest):
            self.install_cli(root)
        self.put(self.source, self.name, body)
        payload = {"path": self.name, "sha256": sync.digest(body), "size": len(body)}

        def client(key, port, session):
            headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
                       "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
            if session:
                headers["Mcp-Session-Id"] = session
            request_id = 1

            def rpc(method, params=None):
                nonlocal request_id
                request = {"jsonrpc": "2.0", "method": method}
                if params is not None:
                    request_id += 1
                    request.update(id=request_id, params=params)
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                try:
                    connection.request("POST", "/mcp", json.dumps(request), headers)
                    response = connection.getresponse()
                    body = response.read(128 * 1024 + 1)
                    self.assertLessEqual(len(body), 128 * 1024)
                    if params is None:
                        self.assertIn(response.status, (200, 202, 204))
                        return None
                    self.assertEqual(response.status, 200)
                    if response.getheader("Content-Type", "").startswith("text/event-stream"):
                        body = next(line[5:].strip() for line in body.splitlines()
                                    if line.startswith(b"data:") and line[5:].strip())
                    value = json.loads(body)
                    self.assertEqual(value["id"], request_id)
                    return value["result"]
                finally:
                    connection.close()

            rpc("notifications/initialized")

            def action(name, arguments):
                result = rpc("tools/call", {"name": "run_command", "arguments": {
                    "command": command, "args": ["-B", "packaging/workspace_sync.py", name,
                                                 arguments if isinstance(arguments, str) else json.dumps(arguments)],
                }})
                self.assertFalse(result.get("isError"), result)
                return json.loads(result["structuredContent"]["content"].splitlines()[0])

            return rpc, action

        def source_connected(_root, key, port, session):
            _, source = client(key, port, session)
            self.assertEqual(source("prepare", payload), "ready")

            def dest_connected(_root, key, port, session):
                rpc, dest = client(key, port, session)
                offset = dest("progress", payload)
                batches = []
                while offset < len(body):
                    frames = source("chunks", {**payload, "offset": offset, "maxReplyBytes": sync.MIN_REPLY_BYTES})
                    batches.append([frame["codec"] for frame in frames])
                    request = {**payload, "frames": frames}
                    path = sync.REQUESTS + f"fixture-{offset}.json"
                    saved = rpc("tools/call", {"name": "write_file", "arguments": {
                        "path": path, "content": json.dumps(request),
                    }})
                    self.assertFalse(saved.get("isError"), saved)
                    next_offset = dest("append-batch", "@" + path)
                    self.assertGreater(next_offset, offset)
                    self.assertEqual(dest("append-batch", "@" + path), next_offset)
                    offset = next_offset
                self.assertEqual(batches, [["raw", "zlib"], ["raw", "raw"]])
                self.assertEqual(dest("finish", payload), "created")
                self.assertEqual(dest("progress", payload), len(body))
                self.assertEqual((self.dest / self.name).read_bytes(), body)

            measure(binary, fixture_dir=self.dest, fixture_config=settings, after_initialize=dest_connected)
            self.assertEqual(source("release", payload), "released")

        measure(binary, fixture_dir=self.source, fixture_config=settings, after_initialize=source_connected)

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
