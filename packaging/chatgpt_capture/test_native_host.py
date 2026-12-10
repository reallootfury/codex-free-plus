"""Verify the browser-host protocol using an isolated real bridge archive."""

import hashlib
import base64
import io
import json
import os
from pathlib import Path
import shlex
import sqlite3
import stat
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from contextlib import closing
from unittest.mock import patch

from install_native_host import install
from native_host import CaptureError, FINDER_OPEN, FRAME, HOST_NAME, MAX_FRAME_BYTES, MAX_MESSAGE_BYTES, archive_health, read_status_receipt, read_windows_status, serve, validate_request


EXTENSION = "a" * 32
ORIGIN = f"chrome-extension://{EXTENSION}/"
CONVERSATION = "01234567-89ab-cdef-0123-456789abcdef"
BODY = "exact archived text é 中 🚀"
MESSAGE_ID = "abcdef01-2345-6789-abcd-ef0123456789-" + hashlib.sha256(json.dumps(["user", BODY], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
MESSAGE = {"message_id": MESSAGE_ID, "role": "user", "text": BODY}
DOCUMENT = {"conversation": CONVERSATION, "messages": [MESSAGE]}


def frame(value):
    data = json.dumps(value, ensure_ascii=False).encode()
    return FRAME.pack(len(data)) + data


class PackedValidationTests(unittest.TestCase):
    def test_status_environment_is_child_only_on_both_pipe_paths(self):
        key = "CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY"
        code = "import os,json; print(json.dumps(os.environ.get(" + repr(key) + ")))"
        command = [sys.executable, "-I", "-c", code]
        with patch.dict(os.environ, {key: "parent"}):
            env = dict(os.environ, **{key: "1"})
            self.assertEqual(read_status_receipt(command, Path.cwd(), env=env), "1")
            self.assertEqual(json.loads(read_windows_status(command, Path.cwd(), env=env)), "1")
            self.assertEqual(os.environ[key], "parent")
            self.assertEqual(read_status_receipt(command, Path.cwd()), "parent")

    def test_health_report_keeps_archive_policy_separate_and_filters_private_fields(self):
        receipt = {"transcripts_enabled": False, "persistent_memory_enabled": True,
                   "recall_allowed": False, "archive_recall_allowed": True,
                   "transcript_records": 9, "conversations": 2, "browser_records": 8,
                   "browser_conversations": 2, "browser_message_ids": 7,
                   "browser_edited_ids": 1, "browser_unrecognized_records": 0,
                   "archive_quota_bytes": 67108864, "database_bytes": 61440,
                   "reusable_page_bytes": 4096, "over_quota": False,
                   "working": {"payload_bytes": 512, "note": "private fixture"}}
        with patch("native_host.read_status_receipt", return_value=receipt) as read:
            result = archive_health("fixture", "fixture", "fixture")
            self.assertEqual(read.call_count, 1)
            self.assertEqual(read.call_args.kwargs["env"]["CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY"], "1")
            self.assertEqual(read.call_args.args[0],
                             ["fixture", "context-history", "memory-health", "--work-dir", "fixture", "--config", "fixture"])
            self.assertIs(result["archive_recall_allowed"], True)
            self.assertEqual(result["database_bytes"], 61440)
            for key in ("transcript_records", "conversations", "browser_records",
                        "browser_conversations", "browser_message_ids", "browser_edited_ids",
                        "browser_unrecognized_records"):
                self.assertIsNone(result[key])
            self.assertNotIn("working", result)
            self.assertNotIn("private fixture", json.dumps(result))
            receipt["archive_recall_allowed"] = False
            self.assertIsNone(archive_health("fixture", "fixture", "fixture")["database_bytes"])
            del receipt["archive_recall_allowed"]
            old = archive_health("fixture", "fixture", "fixture")
            self.assertIsNone(old["archive_recall_allowed"])
            self.assertIsNone(old["database_bytes"])
            receipt["archive_recall_allowed"] = 1
            with self.assertRaises(CaptureError):
                archive_health("fixture", "fixture", "fixture")

    def test_padding_is_canonical_even_with_matching_revision_digest(self):
        alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        for body in ("caféx", "caféx!", "caféx!?"):
            raw = body.encode("utf-8")
            encoded = base64.b64encode(raw).decode("ascii")
            digest = hashlib.sha256(json.dumps(["user", body], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
            mid = MESSAGE_ID.rsplit("-", 1)[0] + "-" + digest
            message = {"message_id": mid, "role": "user", "text_b64": encoded}
            request = dict(DOCUMENT, messages=[message])
            self.assertEqual(json.loads(validate_request(request)[1])["text"], body)
            for extra_padding in ("=", "==", "===="):
                message["text_b64"] = encoded + extra_padding
                with self.assertRaisesRegex(CaptureError, "Invalid encoded visible message"):
                    validate_request(request)

            padding = len(encoded) - len(encoded.rstrip("="))
            if padding:
                last_symbol = len(encoded) - padding - 1
                value = alphabet.index(encoded[last_symbol])
                for offset in range(1, 1 << (2 * padding)):
                    message["text_b64"] = encoded[:last_symbol] + alphabet[value + offset] + encoded[last_symbol + 1:]
                    with self.assertRaisesRegex(CaptureError, "Invalid encoded visible message"):
                        validate_request(request)


class NativeHostTests(unittest.TestCase):
    def setUp(self):
        binary = os.environ.get("CODEX_FREE_CAPTURE_TEST_BINARY")
        if not binary:
            self.skipTest("Set CODEX_FREE_CAPTURE_TEST_BINARY to an existing bridge binary")
        temp = tempfile.TemporaryDirectory(prefix="codex-free-capture-")
        self.addCleanup(temp.cleanup)
        base = Path(temp.name).resolve()
        project, home = base / "project with 'quotes", base / "browser home"
        home.mkdir()
        project.mkdir()
        self.config = base / "fixture configuration.json"
        self.state = base / "fixture state"
        self.configure(transcripts_enabled=True)
        self.args = SimpleNamespace(browser="chrome", extension_id=EXTENSION,
                                    executable=str(Path(binary).resolve()),
                                    project=str(project), config=str(self.config), refresh_helper=False,
                                    repoint_from=None)
        self.manifest = install(self.args, home, "Darwin")
        self.home = home
        self.definition = json.loads(self.manifest.read_text())
        self.launch = Path(self.definition["path"])

    def configure(self, transcripts_enabled):
        self.config.write_text(json.dumps({"memory": {"dir": str(self.state),
                                                       "transcriptsEnabled": transcripts_enabled}}))

    def invoke(self, payload, origin=ORIGIN):
        result = subprocess.run([self.launch, origin], input=payload, capture_output=True, check=True, timeout=60)
        self.assertEqual(result.stderr, b"")
        size, = FRAME.unpack_from(result.stdout)
        self.assertEqual(size, len(result.stdout) - FRAME.size)
        return json.loads(result.stdout[FRAME.size:])

    def history(self, action, conversation="web-visible:" + CONVERSATION):
        result = subprocess.run(
            [self.args.executable, "context-history", action, "--work-dir", self.args.project,
             "--config", str(self.config), "--conversation", conversation, "--confirm"],
            capture_output=True, check=True, timeout=30,
        )
        return json.loads(result.stdout.splitlines()[-1])

    def test_large_singleton_preserves_one_atomic_revision(self):
        body = "🚀" + '\\"\n' * 300000 + " final receipt QZ-116"
        body = "x" * (2 * 1024 * 1024 - len(body.encode("utf-8"))) + body
        digest = hashlib.sha256(json.dumps(["assistant", body], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
        mid = MESSAGE_ID.rsplit("-", 1)[0] + "-" + digest
        msg = {"message_id": mid, "role": "assistant", "text_b64": base64.b64encode(body.encode()).decode("ascii")}
        self.assertEqual(self.invoke(frame(dict(DOCUMENT, messages=[msg]))), {"ok": True})
        self.assertEqual(self.invoke(frame(dict(DOCUMENT, messages=[msg]))), {"ok": True})
        self.assertFalse(self.invoke(frame(dict(DOCUMENT, messages=[msg, MESSAGE])))["ok"])
        oversized = body + "x"
        oversized_digest = hashlib.sha256(json.dumps(["assistant", oversized], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
        oversized_msg = dict(msg, message_id=MESSAGE_ID.rsplit("-", 1)[0] + "-" + oversized_digest, text_b64=base64.b64encode(oversized.encode()).decode("ascii"))
        self.assertFalse(self.invoke(frame(dict(DOCUMENT, messages=[oversized_msg])))["ok"])
        self.assertEqual(self.invoke(frame({"type":"large-capture-capabilities"})),{"ok":True,"maxTextBytes":1048576})
        self.assertEqual(self.invoke(frame({"type":"extended-capture-capabilities"})),{"ok":True,"maxTextBytes":2097152})
        archive, = self.state.rglob("*.sqlite3")
        with closing(sqlite3.connect(archive)) as store:
            self.assertEqual(store.execute("SELECT message_id,body FROM transcript_messages").fetchall(),[(mid,body)])

    def test_committed_text_replays_without_duplication(self):
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        archive, = self.state.rglob("*.sqlite3")
        with closing(sqlite3.connect(archive)) as store:
            records = store.execute("SELECT conversation, message_id, role, body FROM transcript_messages").fetchall()
        self.assertEqual(records, [("web-visible:" + CONVERSATION, MESSAGE_ID, "user", BODY)])

    def test_escape_heavy_base64_capture_is_lossless_and_idempotent(self):
        self.assertEqual(self.invoke(frame({"type":"capture-capabilities"})),{"ok":True,"packedText":True})
        body = "\ufeff🚀" + '\\"\n' * 160000
        digest = hashlib.sha256(json.dumps(["assistant", body], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
        mid = MESSAGE_ID.rsplit("-", 1)[0] + "-" + digest
        encoded = base64.b64encode(body.encode()).decode("ascii")
        msg = {"message_id": mid, "role": "assistant", "text_b64": encoded}
        payload = frame(dict(DOCUMENT, messages=[msg]))
        self.assertLess(len(payload), MAX_FRAME_BYTES)
        self.assertEqual(self.invoke(payload), {"ok": True})
        self.assertEqual(self.invoke(payload), {"ok": True})
        for bad in ["/w==", "AA==", "YR==", "YQ==\n", "IA==", base64.b64encode(b"x"*(MAX_MESSAGE_BYTES+1)).decode()]:
            self.assertFalse(self.invoke(frame(dict(DOCUMENT, messages=[dict(msg, text_b64=bad)])))["ok"])
        archive, = self.state.rglob("*.sqlite3")
        with closing(sqlite3.connect(archive)) as store:
            self.assertEqual(store.execute("SELECT message_id,role,body FROM transcript_messages").fetchall(), [(mid,"assistant",body)])

    def test_status_counts_only_saved_messages_for_the_exact_conversation(self):
        status = frame({"type": "status", "conversation": CONVERSATION})
        self.assertEqual(self.invoke(status), {"ok": True, "savedMessages": 0, "retired": False})
        self.assertFalse(self.state.exists())

        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        revised = "edited browser text"
        digest = hashlib.sha256(json.dumps(["user", revised], separators=(",", ":")).encode()).hexdigest()
        edited = dict(MESSAGE, message_id=MESSAGE_ID.rsplit("-", 1)[0] + "-" + digest, text=revised)
        self.assertEqual(self.invoke(frame(dict(DOCUMENT, messages=[edited]))), {"ok": True})
        self.assertEqual(self.invoke(status), {"ok": True, "savedMessages": 1, "retired": False})
        other = frame({"type": "status", "conversation": "aaaa4567-89ab-cdef-0123-456789abcdef"})
        self.assertEqual(self.invoke(other), {"ok": True, "savedMessages": 0, "retired": False})

        self.assertEqual(self.history("delete")["deleted"], 2)
        self.assertEqual(self.invoke(status), {"ok": True, "savedMessages": 0, "retired": True})

    def test_status_rejects_unregistered_and_malformed_requests(self):
        request = {"type": "status", "conversation": CONVERSATION}
        wrong_origin = "chrome-extension://" + "b" * 32 + "/"
        self.assertEqual(self.invoke(frame(request), wrong_origin), {
            "ok": False, "error": "This browser extension is not registered for capture."})
        for invalid in [dict(request, conversation="../bad"), dict(request, messages=[]),
                        dict(request, type="delete"), {"type": "status"}]:
            with self.subTest(request=invalid):
                response = self.invoke(frame(invalid))
                self.assertEqual(set(response), {"ok", "error"})
                self.assertIs(response["ok"], False)
        self.assertFalse(self.state.exists())

    def test_archive_health_aggregates_without_text_or_creation(self):
        request = frame({"type": "archive-health"})
        initial = self.invoke(request)
        self.assertEqual(initial["browser_records"], 0)
        self.assertFalse(self.state.exists())
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        report = self.invoke(request)
        self.assertEqual(report["browser_records"], 1)
        self.assertEqual(report["browser_conversations"], 1)
        self.assertEqual(report["browser_message_ids"], 1)
        self.assertEqual(report["browser_edited_ids"], 0)
        self.assertEqual(report["browser_unrecognized_records"], 0)
        self.assertGreater(report["database_bytes"], 0)
        self.assertEqual(report["archive_quota_bytes"], 64 * 1024 * 1024)
        self.assertNotIn(BODY, json.dumps(report))
        self.assertFalse(self.invoke(frame({"type": "archive-health", "config": "/tmp/other"}))["ok"])
        self.configure(transcripts_enabled=False)
        disabled = self.invoke(request)
        self.assertFalse(disabled["recall_allowed"])
        self.assertTrue(disabled["archive_recall_allowed"])
        self.assertIsNone(disabled["browser_records"])
        self.assertIsNone(disabled["browser_message_ids"])
        self.assertEqual(disabled["database_bytes"], report["database_bytes"])
        self.assertNotIn("working", disabled)

    def test_batch_status_reconciles_observed_and_committed_without_text(self):
        other = "11111111-2222-3333-4444-555555555555"
        request = {"type": "status-batch", "conversations": [CONVERSATION, other]}
        initial = self.invoke(frame(request))
        self.assertEqual(initial, {"ok": True, "rows": [
            {"conversation": CONVERSATION, "savedMessages": 0, "retired": False},
            {"conversation": other, "savedMessages": 0, "retired": False}]})
        self.assertFalse(self.state.exists())
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        committed = self.invoke(frame(request))
        self.assertEqual(committed["rows"][0]["savedMessages"], 1)
        self.assertEqual(committed["rows"][1]["savedMessages"], 0)
        self.assertNotIn(BODY, json.dumps(committed))
        for invalid in [dict(request, conversations=[]), dict(request, conversations=[CONVERSATION]*2),
                        dict(request, conversations=["../bad"]), dict(request, config="bad"),
                        dict(request, conversations=[f"00000000-0000-4000-a000-{i:012d}" for i in range(33)])]:
            self.assertFalse(self.invoke(frame(invalid))["ok"])
        self.configure(transcripts_enabled=False)
        self.assertFalse(self.invoke(frame(request))["ok"])

    def test_exact_maximum_wire_frame_commits_all_records(self):
        def message(text):
            digest = hashlib.sha256(json.dumps(["assistant", text], separators=(",", ":")).encode()).hexdigest()
            return {"message_id": MESSAGE_ID.rsplit("-", 1)[0] + "-" + digest,
                    "role": "assistant", "text": text}
        messages = [message("a" * MAX_MESSAGE_BYTES), message("b" * (128*1024)), message("c")]
        request = {"conversation": CONVERSATION, "messages": messages}
        encode = lambda: json.dumps(request, separators=(",", ":")).encode()
        messages[2] = message("c" * (1 + MAX_FRAME_BYTES - len(encode())))
        payload = encode()
        self.assertEqual(len(payload), MAX_FRAME_BYTES)
        self.assertEqual(self.invoke(FRAME.pack(len(payload)) + payload), {"ok": True})
        self.assertEqual(self.invoke(frame({"type": "archive-health"}))["browser_records"], 3)
        archive, = self.state.rglob("*.sqlite3")
        with closing(sqlite3.connect(archive)) as store:
            self.assertEqual(store.execute("SELECT body FROM transcript_messages WHERE message_id=?",
                                           (messages[0]["message_id"],)).fetchone()[0],messages[0]["text"])

    def test_archive_location_is_read_only_and_matches_the_committed_path(self):
        request = frame({"type": "archive-location"})
        folder = self.invoke(request)
        self.assertEqual(set(folder), {"ok", "exists", "directory", "revealSupported"})
        self.assertIs(folder["ok"], True)
        self.assertIs(folder["exists"], False)
        self.assertEqual(folder["revealSupported"], sys.platform == "darwin" and os.access(FINDER_OPEN, os.X_OK))
        self.assertFalse(self.state.exists())

        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        archive, = self.state.rglob("notes.sqlite3")
        self.assertEqual(self.invoke(request), dict(folder, exists=True, directory=str(archive.parent)))

    def test_reveal_uses_only_the_registered_archive_folder(self):
        for kind in ("archive-location", "reveal-archive"):
            invalid = frame({"type": kind, "directory": "/tmp/other"})
            self.assertFalse(self.invoke(invalid)["ok"])
        self.assertFalse(self.state.exists())
        request = frame({"type": "reveal-archive"})
        self.assertFalse(self.invoke(request)["ok"])
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        archive, = self.state.rglob("notes.sqlite3")
        args = SimpleNamespace(**vars(self.args), origin=ORIGIN)
        sink = io.BytesIO()
        # Run the actual bridge locator, replacing only the desktop-opening call.
        with patch("native_host.sys.platform", "darwin"), patch("native_host.FINDER_OPEN", Path("/bin/sh")), \
                patch("native_host.subprocess.run") as open_folder:
            serve(args, io.BytesIO(request), sink)
        self.assertEqual(json.loads(sink.getvalue()[FRAME.size:]), {"ok": True})
        open_folder.assert_called_once()
        self.assertEqual(open_folder.call_args.args, ([Path("/bin/sh"), str(archive.parent)],))

    def test_status_projects_only_safe_fields_and_bounds_bridge_output(self):
        stub = self.home / "fixture bridge"
        request = frame({"type": "status", "conversation": CONVERSATION})
        args = SimpleNamespace(**vars(self.args))
        args.origin = ORIGIN
        args.executable = str(stub)

        def response(script):
            stub.write_text("#!/bin/sh\n" + script)
            stub.chmod(0o700)
            sink = io.BytesIO()
            serve(args, io.BytesIO(request), sink)
            return json.loads(sink.getvalue()[FRAME.size:])

        valid = json.dumps({"conversation": "web-visible:" + CONVERSATION,
                            "web_visible": {"observed_message_ids": 3, "retired": False},
                            "body": "private diagnostic text"})
        self.assertEqual(response("printf '%s\\n' '" + valid + "'\n"),
                         {"ok": True, "savedMessages": 3, "retired": False})
        wrong = valid.replace(CONVERSATION, "aaaa4567-89ab-cdef-0123-456789abcdef")
        invalid = {"ok": False, "error": "The local bridge returned an invalid archive status."}
        self.assertEqual(response("printf '%s\\n' '" + wrong + "'\n"), invalid)
        self.assertEqual(response("while :; do printf '%s\\n' 'private diagnostic text'; done\n"), invalid)
        with patch("native_host.STATUS_TIMEOUT", 0.05):
            self.assertEqual(response("exec /bin/sleep 5\n"),
                             {"ok": False, "error": "The local archive status lookup timed out."})

    def test_registration_is_private_and_rejects_replacement(self):
        self.assertEqual(self.definition["name"], HOST_NAME)
        self.assertEqual(self.definition["allowed_origins"], [ORIGIN])
        self.assertEqual(stat.S_IMODE(self.manifest.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.launch.stat().st_mode), 0o700)
        with self.assertRaises(CaptureError):
            install(self.args, self.home, "Darwin")

    def test_refresh_updates_only_the_helper_of_a_matching_registration(self):
        host = self.launch.with_name("native_host.py")
        original = host.read_bytes()
        host.write_text("old helper")
        manifest, launch = self.manifest.read_bytes(), self.launch.read_bytes()
        self.args.refresh_helper = True
        wrong = SimpleNamespace(**dict(vars(self.args), extension_id="b" * 32))
        with self.assertRaises(CaptureError):
            install(wrong, self.home, "Darwin")
        self.assertEqual(host.read_text(), "old helper")
        self.assertEqual(install(self.args, self.home, "Darwin"), self.manifest)
        self.assertEqual(host.read_bytes(), original)
        self.assertEqual(stat.S_IMODE(host.stat().st_mode), 0o600)
        self.assertEqual(self.manifest.read_bytes(), manifest)
        self.assertEqual(self.launch.read_bytes(), launch)

    def test_repoint_preserves_origin_archive_and_regains_capture_after_cleanup(self):
        previous_binary = self.home / "removed debug binary"
        previous_binary.write_text('#!/bin/sh\nexec ' + shlex.quote(self.args.executable) + ' "$@"\n')
        previous_binary.chmod(0o700)
        other_home = self.home / "other browser registration"
        previous = SimpleNamespace(**dict(vars(self.args), executable=str(previous_binary)))
        registration = install(previous, other_home, "Darwin")
        self.manifest = registration
        self.launch = Path(json.loads(registration.read_text())["path"])
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        original_manifest = registration.read_bytes()
        original_launcher = self.launch.read_bytes()
        original_helper = self.launch.with_name("native_host.py").read_bytes()
        previous_binary.unlink()
        moved = SimpleNamespace(**dict(vars(self.args), repoint_from=str(previous_binary)))
        with self.assertRaises(CaptureError):
            install(SimpleNamespace(**dict(vars(moved), repoint_from="/wrong/executable")), other_home, "Darwin")
        self.assertEqual(self.launch.read_bytes(), original_launcher)
        self.assertEqual(install(moved, other_home, "Darwin"), registration)
        self.assertEqual(stat.S_IMODE(self.launch.stat().st_mode), 0o700)
        self.assertEqual(registration.read_bytes(), original_manifest)
        self.assertEqual(self.launch.with_name("native_host.py").read_bytes(), original_helper)
        self.assertEqual(self.invoke(frame({"type": "status", "conversation": CONVERSATION}))["savedMessages"], 1)
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})

    def test_invalid_requests_cannot_create_history(self):
        wrong_origin = "chrome-extension://" + "b" * 32 + "/"
        self.assertFalse(self.invoke(frame(DOCUMENT), wrong_origin)["ok"])
        for payload in [FRAME.pack(MAX_FRAME_BYTES + 1), FRAME.pack(999) + b"{}",
                        frame(dict(DOCUMENT, messages=[MESSAGE, MESSAGE])),
                        frame(dict(DOCUMENT, messages=[dict(MESSAGE, role="tool")])),
                        frame(dict(DOCUMENT, messages=[dict(MESSAGE, text="changed text")])),
                        frame(dict(DOCUMENT, messages=[dict(MESSAGE, role="assistant")])),
                        frame(dict(DOCUMENT, messages=[MESSAGE, dict(MESSAGE, message_id=MESSAGE_ID[:-64] + "0" * 64)])),
                        frame(dict(DOCUMENT, messages=[dict(MESSAGE, text="é" * (1 + MAX_MESSAGE_BYTES // 2))])),
                        frame(dict(DOCUMENT, source="unexpected"))]:
            with self.subTest(prefix=payload[:4]):
                self.assertFalse(self.invoke(payload)["ok"])
        self.assertFalse(self.state.exists())

    def test_failed_bridge_returns_sanitized_error(self):
        self.configure(transcripts_enabled=False)
        result = self.invoke(frame(DOCUMENT))
        self.assertEqual(result, {"ok": False, "error": "The local import failed. Check transcript settings and archive capacity."})
        self.assertFalse(self.state.exists())

    def test_deleted_capture_cannot_reappear_from_a_queued_replay(self):
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        self.assertEqual(self.history("delete")["deleted"], 1)
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": False, "retired": True})

        other = dict(DOCUMENT, conversation="aaaa4567-89ab-cdef-0123-456789abcdef")
        self.assertEqual(self.invoke(frame(other)), {"ok": True})
        archive, = self.state.rglob("*.sqlite3")
        with closing(sqlite3.connect(archive)) as store:
            rows = store.execute("SELECT conversation FROM transcript_messages").fetchall()
        self.assertEqual(rows, [("web-visible:" + other["conversation"],)])

        self.assertTrue(self.history("allow-web-capture")["changed"])
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": True})
        self.assertFalse(self.history("allow-web-capture")["changed"])

    def test_deleting_before_first_delivery_blocks_the_pending_batch(self):
        self.assertEqual(self.history("delete")["retired"], True)
        self.assertEqual(self.invoke(frame(DOCUMENT)), {"ok": False, "retired": True})


if __name__ == "__main__":
    unittest.main()
