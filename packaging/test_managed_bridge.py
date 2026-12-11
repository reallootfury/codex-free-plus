import io
import json
from pathlib import Path
import socket
import sys
import tempfile
import time
import unittest

from managed_bridge import (ManagedBridge, ManagedBridges, read_events, port_occupied, configured_port,
                            configured_tunnel_fingerprint, listener_status, port_override, EVENT_LIMIT,
                            poll_interval_ms, ListenerPortSnapshot)
from unittest.mock import patch


class ManagedBridgeTests(unittest.TestCase):
    def test_advisory_port_snapshot_invalidates_on_edit_replace_delete_and_switch(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "profile.json"
            other = Path(directory) / "other.json"
            path.write_text('{"port":8766}')
            other.write_text('{"port":9876}')
            snapshot = ListenerPortSnapshot()
            with patch("managed_bridge.configured_port", wraps=configured_port) as read:
                self.assertEqual(snapshot.read(path), 8766)
                for _ in range(10):
                    self.assertEqual(snapshot.read(path), 8766)
                self.assertEqual(read.call_count, 1)
                path.write_text('{"port":8767,"changed":true}')
                self.assertEqual(snapshot.read(path), 8767)
                other.replace(path)
                self.assertEqual(snapshot.read(path), 9876)
                other.write_text('{"port":4567}')
                self.assertEqual(snapshot.read(other), 4567)
                self.assertEqual(snapshot.read(path), 9876)
                path.unlink()
                self.assertIsNone(snapshot.read(path))
                path.write_text('{"port":true}')
                self.assertIsNone(snapshot.read(path))
                path.write_text('{"port":0}')
                self.assertEqual(snapshot.read(path), 0)

    def test_adaptive_polling(self):
        for phase in ("Starting", "Stopping", "Tunnel reconnecting"):
            self.assertEqual(poll_interval_ms(phase), 250)
        for phase in ("Local server listening", "Tunnel ready (reported)"):
            self.assertEqual(poll_interval_ms(phase), 1000)

    def test_only_curated_bounded_events(self):
        data = (b"private arbitrary text\n" + b"x"*100000 +
                b"OpenAI Secure MCP Tunnel: ready\n" +
                b"Tools loaded (42): private suffix\r\n" +
                b"OpenAI Secure MCP Tunnel: ready\n")
        events = []
        read_events(io.BytesIO(data), events.append)
        self.assertEqual(events, ["42 tools loaded", "Tunnel ready (reported)"])
        manager = ManagedBridge()
        for _ in range(EVENT_LIMIT + 100):
            manager.emit("fixture event")
        self.assertEqual(len(manager.snapshot()[2]), EVENT_LIMIT)

    def test_noisy_stream_preserves_exact_marker_semantics(self):
        data = (b"2026 INFO Tools loaded (42): ordinary log\n"
                b"\xffOpenAI Secure MCP Tunnel: ready\n"
                b"Tools loaded (1234567890): invalid\n"
                b"Tools loaded (-1): invalid\n"
                b"Tools loaded (00042): fixture\r\n"
                b"OpenAI Secure MCP Tunnel: ready suffix\n"
                b"Codex Free MCP Bridge (Rust) running on http://127.0.0.1\r\n"
                b"OpenAI Secure MCP Tunnel: restart attempt 1\n"
                b"OpenAI Secure MCP Tunnel: restarted; fixture\n"
                b"OpenAI Secure MCP Tunnel: ready")
        events = []
        read_events(io.BytesIO(data), events.append)
        self.assertEqual(events, ["42 tools loaded", "Local server listening",
                                 "Tunnel reconnecting", "Tunnel ready (reported)",
                                 "Tunnel ready (reported)"])

    def test_stream_recovers_after_exact_and_oversized_lines(self):
        from managed_bridge import LINE_LIMIT, lifecycle_event
        marker = b"Tools loaded (42): "
        exact = marker + b"x" * (LINE_LIMIT - len(marker) - 1) + b"\n"
        too_long = exact[:-1] + b"x\n"
        continuation = b"x" * (LINE_LIMIT + 1) + b"Tools loaded (99): hidden\n"
        data = exact + too_long + continuation + b"Tools loaded (7): visible"
        events = []
        read_events(io.BytesIO(data), events.append)
        self.assertEqual(events, ["42 tools loaded", "7 tools loaded"])
        self.assertIsNone(lifecycle_event(b"ordinary log"))
        self.assertEqual(lifecycle_event(b"Tools loaded (7): visible"), "7 tools loaded")

    def test_port_occupied(self):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            self.assertTrue(port_occupied(listener.getsockname()[1]))
        self.assertFalse(port_occupied(0))
        with self.assertRaises(ValueError):
            port_occupied(True)

    def test_authentication_required(self):
        with self.assertRaisesRegex(ValueError, "Authentication"):
            ManagedBridge().start([sys.executable, "-c", "pass"], ".")

    def test_independent_port_overrides(self):
        self.assertIsNone(port_override(""))
        self.assertEqual(port_override("3002"), 3002)
        for invalid in ("0", "1023", "65536", "abc", " 3002", "+3002", True):
            with self.assertRaises(ValueError):
                port_override(invalid)
        with tempfile.TemporaryDirectory() as directory, socket.socket() as listener:
            profile = Path(directory) / "development.config.json"
            profile.write_text('{"port":0}')
            listener.bind(("127.0.0.1",0))
            listener.listen(2)
            port = listener.getsockname()[1]
            self.assertEqual(listener_status(profile), (0,False))
            self.assertEqual(listener_status(profile, override=str(port)), (port,True))
            self.assertEqual(profile.read_text(), '{"port":0}')

    def test_selected_profile_probe(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            config = home / "development.config.json"
            self.assertEqual(listener_status(config, 0), (0, False))
            self.assertIsNone(configured_port(config))
            with socket.socket() as listener:
                listener.bind(("127.0.0.1",0))
                listener.listen(4)
                port = listener.getsockname()[1]
                config.write_text(json.dumps({"port":port,"apiKey":"fixture-secret"}))
                self.assertEqual(listener_status(config), (port, True))
            self.assertEqual(listener_status(config), (port, False))
            config.write_text('{"port":true}')
            self.assertIsNone(configured_port(config))

    def test_real_child_lifecycle_and_restart(self):
        # The fixture listens to both platform shutdown signals. It never
        # opens a bridge, reads configuration or connects to the network.
        program = ("import signal,time,sys\n"
                   "def stop(*args): sys.exit(0)\n"
                   "signal.signal(signal.SIGINT,stop)\n"
                   "signal.signal(signal.SIGTERM,stop)\n"
                   "print('OpenAI Secure MCP Tunnel: ready',flush=True)\n"
                   "while True: time.sleep(.05)\n")
        with tempfile.TemporaryDirectory() as directory:
            manager = ManagedBridge()
            args = [sys.executable, "-u", "-c", program, "--require-authentication"]
            for _ in range(2):
                manager.start(args, directory)
                child = manager.process
                try:
                    deadline = time.monotonic() + 5
                    while manager.snapshot()[0] != "Tunnel ready (reported)" and time.monotonic() < deadline:
                        time.sleep(.02)
                    self.assertEqual(manager.snapshot()[0], "Tunnel ready (reported)")
                    with self.assertRaises(ValueError):
                        manager.start(args, directory)
                    self.assertTrue(manager.stop())
                    deadline = time.monotonic() + 8
                    while manager.active() and time.monotonic() < deadline:
                        manager.poll()
                        time.sleep(.02)
                    self.assertFalse(manager.active())
                    self.assertEqual(child.returncode, 0)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.wait(timeout=5)

    def test_two_owned_processes_keep_independent_lifecycles(self):
        program = ("import signal,socket,sys,time\n"
                   "def stop(*args): sys.exit(0)\n"
                   "signal.signal(signal.SIGINT,stop)\n"
                   "signal.signal(signal.SIGTERM,stop)\n"
                   "with socket.socket() as listener:\n"
                   " listener.bind(('127.0.0.1',int(sys.argv[-1])))\n"
                   " listener.listen(8)\n"
                   " print('Codex Free MCP Bridge (Rust) running on http://127.0.0.1',flush=True)\n"
                   " while True: time.sleep(.05)\n")

        def until(predicate):
            deadline = time.monotonic() + 8
            while not predicate() and time.monotonic() < deadline:
                owned.poll()
                time.sleep(.02)
            self.assertTrue(predicate())

        owned, children = ManagedBridges(), []
        with tempfile.TemporaryDirectory() as directory:
            first, second = (Path(directory) / name for name in ("first.json", "second.json"))
            with socket.socket() as primary, socket.socket() as secondary:
                primary.bind(("127.0.0.1", 0))
                secondary.bind(("127.0.0.1", 0))
                ports = (primary.getsockname()[1], secondary.getsockname()[1])
            for index, config in enumerate((first, second)):
                config.write_text(json.dumps({"port": ports[index], "apiKey": "fixture-secret",
                    "openaiTunnel": {"tunnelId": "tunnel_" + "ab"[index] * 32}}))
            fingerprints = [configured_tunnel_fingerprint(path) for path in (first, second)]
            self.assertEqual([len(digest) for digest in fingerprints], [32, 32])
            self.assertNotEqual(*fingerprints)
            args = [sys.executable, "-u", "-c", program, "--require-authentication"]
            try:
                owned.select(first)
                owned.start([*args, str(ports[0])], directory, configuration=first,
                            port=ports[0], tunnel=fingerprints[0], label="One")
                one = owned.selected
                children.append(one.process)
                until(lambda: one.state()[0] == "Local server listening")
                self.assertTrue(owned.active_for(first.parent / "alias" / ".." / first.name))
                owned.select(second)
                with self.assertRaisesRegex(ValueError, "active or still finishing"):
                    owned.start(args, directory, configuration=first, port=0, tunnel=None, label="Two")
                with self.assertRaisesRegex(ValueError, "using the selected port"):
                    owned.start(args, directory, configuration=second, port=ports[0], tunnel=fingerprints[1], label="Two")
                with self.assertRaisesRegex(ValueError, "using the selected tunnel"):
                    owned.start(args, directory, configuration=second, port=ports[1], tunnel=fingerprints[0], label="Two")
                with self.assertRaisesRegex(ValueError, "Could not verify"):
                    owned.start(args, directory, configuration=second, port=ports[1], tunnel=b"", label="Two")
                owned.start([*args, str(ports[1])], directory, configuration=second,
                            port=ports[1], tunnel=fingerprints[1], label="Two")
                two = owned.selected
                children.append(two.process)
                until(lambda: two.state()[0] == "Local server listening")
                self.assertEqual([session.label for session in owned.running()], ["One", "Two"])
                self.assertTrue(all(map(port_occupied, ports)))

                owned.select(first)
                self.assertIs(owned.selected, one)
                self.assertTrue(owned.selected.stop())
                until(lambda: not one.active())
                self.assertFalse(port_occupied(ports[0]))
                self.assertTrue(port_occupied(ports[1]))
                self.assertIsNone(children[1].poll())
                owned.start([*args, str(ports[0])], directory, configuration=first,
                            port=ports[0], tunnel=fingerprints[0], label="One")
                children.append(owned.selected.process)
                until(lambda: owned.selected.state()[0] == "Local server listening")
                self.assertTrue(two.active())
                owned.stop_all()
                until(lambda: not owned.running())
                self.assertEqual([child.returncode for child in children], [0, 0, 0])
            finally:
                for child in children:
                    if child.poll() is None:
                        child.kill()
                        child.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
