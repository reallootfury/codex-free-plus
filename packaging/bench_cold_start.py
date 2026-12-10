#!/usr/bin/env python3
"""Fresh-process startup through authenticated MCP initialize on loopback.
No user configuration, external providers, project data or live server used."""
import argparse
from contextlib import nullcontext
import http.client
import json
import os
from pathlib import Path
import queue
import re
import secrets
import selectors
import statistics
import subprocess
import tempfile
import threading
import time


def read_ready_port(stream, deadline, wait_readable=None):
    """Bound the readiness scan and trust only this child's bind receipt."""
    output = bytearray()
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or (wait_readable is not None and not wait_readable(remaining)):
            raise RuntimeError("startup timeout")
        chunk = os.read(stream.fileno(), 8192)
        if not chunk:
            raise RuntimeError("server exited before readiness: " + output.decode(errors="replace"))
        output.extend(chunk)
        if len(output) > 1024 * 1024:
            raise RuntimeError("startup output exceeded bound")
        match = re.search(rb"running on http://127\.0\.0\.1:(\d+)\r?\n", output)
        if match:
            port = int(match.group(1))
            if not 0 < port <= 65535:
                raise RuntimeError("invalid readiness port")
            return port


def drain_output(stream):
    # Do not retain post-readiness logs. A child writing to an undrained
    # anonymous pipe can otherwise block serving requests (notably Windows).
    try:
        while os.read(stream.fileno(), 8192):
            pass
    except OSError:
        pass


def measure(binary, after_initialize=None, fixture_dir=None, fixture_config=None, bge_home=None):
    # Supplying a directory is only for an isolated restart fixture. The
    # default benchmark continues to create and clean a fresh temp root.
    with (tempfile.TemporaryDirectory(prefix="cfplus-start-") if fixture_dir is None else nullcontext(str(fixture_dir))) as tmp:
        root = Path(tmp)
        key = secrets.token_urlsafe(32)
        config = root / "config.json"
        fixture_settings = {"apiKey": key, "codexMcp": {"enabled": False},
                            "allowedCommands": ["echo"], "exec": {"mode": "allowlist"}}
        if fixture_config is not None:
            assert fixture_dir is not None
            fixture_settings.update(fixture_config)
        config.write_text(json.dumps(fixture_settings))
        env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR") if k in os.environ}
        env.update({k: tmp for k in ("HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP", "CODEX_HOME")})
        if bge_home is not None:
            env["CODEX_FREE_BGE_HOME"] = str(Path(bge_home).resolve(strict=True))
        start = time.perf_counter_ns()
        child = subprocess.Popen([str(binary), "--config", str(config), "--work-dir", tmp,
                                  "--listen-loopback", "--port", "0", "--require-authentication"],
                                 env=env, cwd=tmp, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        worker = None
        try:
            # Only use the port reported by this particular child after bind.
            deadline = time.monotonic() + 10
            if os.name == "nt":
                # Windows select() supports sockets, not anonymous process
                # pipes. A single blocking reader publishes one result.
                # Parent owns the deadline and always terminates/reaps the
                # isolated child before joining the reader.
                ready = queue.Queue(maxsize=1)
                def read():
                    try:
                        ready.put_nowait((read_ready_port(child.stdout, deadline), None))
                    except Exception as error:
                        ready.put_nowait((None, error))
                        return
                    drain_output(child.stdout)
                worker = threading.Thread(target=read, daemon=True)
                worker.start()
                try:
                    port, error = ready.get(timeout=max(0, deadline - time.monotonic()))
                except queue.Empty as exc:
                    raise RuntimeError("startup timeout") from exc
                if error is not None:
                    raise error
            else:
                with selectors.DefaultSelector() as sel:
                    sel.register(child.stdout, selectors.EVENT_READ)
                    port = read_ready_port(child.stdout, deadline, sel.select)
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                payload = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                               "clientInfo": {"name": "cold-start-fixture", "version": "1"}}})
                connection.request("POST", "/mcp", payload, {"Authorization": "Bearer " + key,
                    "Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
                response = connection.getresponse()
                body = response.read(1024 * 1024)
                assert response.status == 200, (response.status, body)
                if response.getheader("Content-Type", "").startswith("text/event-stream"):
                    body = next((line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip()), b"")
                try:
                    result = json.loads(body)
                except ValueError as error:
                    raise RuntimeError(f"Invalid initialize response: {response.getheader('Content-Type')}, {body[:512]!r}") from error
                assert result["id"] == 1 and result["result"]["serverInfo"]["name"] == "codex-free", result
                elapsed = (time.perf_counter_ns() - start) / 1e6
                assert child.poll() is None
                if after_initialize is not None:
                    if worker is None:
                        worker = threading.Thread(target=drain_output, args=(child.stdout,), daemon=True)
                        worker.start()
                    after_initialize(root, key, port, response.getheader("Mcp-Session-Id"))
                return elapsed
            finally:
                connection.close()
        finally:
            if child.poll() is None:
                child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)
            if worker is not None:
                worker.join(timeout=5)
            child.stdout.close()
            if worker is not None and worker.is_alive():
                raise RuntimeError("startup reader did not exit")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release" / ("codex-free.exe" if os.name == "nt" else "codex-free"))
    parser.add_argument("--samples", type=int, default=16)
    args = parser.parse_args()
    if not 1 <= args.samples <= 128:
        parser.error("samples must be 1..128")
    values = sorted(measure(args.binary.resolve(strict=True)) for _ in range(args.samples))
    print(f"MCP initialize median={statistics.median(values):.3f} ms p95={values[(95*len(values)+99)//100-1]:.3f} ms")
