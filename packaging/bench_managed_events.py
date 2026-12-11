"""Synthetic noisy lifecycle stream; never reads real server logs."""
import io

from managed_bridge import read_events


def main():
    noise = b"2026-12-11T12:00:00Z INFO synthetic request completed\n" * 500
    markers = (b"Codex Free MCP Bridge (Rust) running on http://127.0.0.1\r\n"
               b"Tools loaded (42): fixture\n"
               b"OpenAI Secure MCP Tunnel: ready\n"
               b"OpenAI Secure MCP Tunnel: restart attempt 1\n"
               b"OpenAI Secure MCP Tunnel: restarted; fixture\n")
    expected = ["Local server listening", "42 tools loaded", "Tunnel ready (reported)",
                "Tunnel reconnecting", "Tunnel ready (reported)"]
    stream = io.BytesIO((noise + markers) * 200)
    events = []
    read_events(stream, events.append)
    assert events == expected * 200


if __name__ == "__main__":
    main()
