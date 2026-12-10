import io
import json
from pathlib import Path
import socket
import sys
import tempfile
import time
import unittest

from managed_bridge import ManagedBridge, read_events, port_occupied, configured_port, listener_status, port_override, EVENT_LIMIT, poll_interval_ms


class ManagedBridgeTests(unittest.TestCase):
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


if __name__ == "__main__":
    unittest.main()
