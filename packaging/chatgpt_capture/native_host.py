#!/usr/bin/env python3
"""Receive visible-text batches and handle local archive requests through Native Messaging."""

import argparse
import base64
import binascii
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import struct
import subprocess
import sys
import time


HOST_NAME = "org.codexfreeplus.chatgpt_capture"
EXTENSION_ID = re.compile(r"[a-p]{32}")
UUID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
CONVERSATION_ID = re.compile(UUID)
MESSAGE_ID = re.compile(UUID + r"-[0-9a-f]{64}")
FRAME = struct.Struct("=I")
MAX_FRAME_BYTES = 768 * 1024
MAX_MESSAGE_BYTES = 512 * 1024
LEGACY_LARGE_MESSAGE_BYTES = 1024 * 1024
MAX_LARGE_MESSAGE_BYTES = 2 * LEGACY_LARGE_MESSAGE_BYTES
MAX_LARGE_FRAME_BYTES = 3 * 1024 * 1024
MAX_MESSAGES = 16
IMPORT_TIMEOUT = 45
STATUS_TIMEOUT = 5
MAX_STATUS_BYTES = 16 * 1024
MAX_SAFE_INTEGER = (1 << 53) - 1
RETIRED_EXIT = 77
FINDER_OPEN = Path("/usr/bin/open")


class CaptureError(ValueError):
    """Validation errors containing only fixed operator-facing descriptions."""


class CaptureRetired(CaptureError):
    """The bridge rejected an operator-retired browser conversation."""


def local_paths(executable, project, config):
    paths = tuple(Path(value) for value in (executable, project, config))
    if any(not path.is_absolute() for path in paths):
        raise CaptureError("Use absolute paths for the bridge, project, and configuration.")
    try:
        executable, project, config = (path.resolve(strict=True) for path in paths)
    except (OSError, RuntimeError, ValueError):
        raise CaptureError("The configured bridge, project, or configuration is unavailable.") from None
    if not executable.is_file() or not os.access(executable, os.X_OK):
        raise CaptureError("The configured bridge is not executable.")
    if not project.is_dir() or not config.is_file() or not os.access(config, os.R_OK):
        raise CaptureError("The configured project or configuration is unavailable.")
    return executable, project, config


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise CaptureError("Duplicate JSON field in capture request.")
    return result


def read_request(stream):
    header = stream.read(FRAME.size)
    if len(header) != FRAME.size:
        raise CaptureError("Missing or truncated capture frame.")
    (size,) = FRAME.unpack(header)
    if not 0 < size <= MAX_LARGE_FRAME_BYTES:
        raise CaptureError("Capture frame exceeds its allowed size.")
    data = stream.read(size)
    if len(data) != size:
        raise CaptureError("Truncated capture frame.")
    try:
        request = json.loads(data.decode("utf-8"), object_pairs_hook=unique_object)
        if size > MAX_FRAME_BYTES and not (isinstance(request, dict) and set(request) == {"conversation", "messages"} and isinstance(request["messages"], list) and len(request["messages"]) == 1):
            raise CaptureError("Extended capture frames must contain one visible message.")
        return request
    except CaptureError:
        raise
    except (ValueError, RecursionError):
        raise CaptureError("Invalid capture JSON.") from None


def validate_conversation(conversation):
    if not isinstance(conversation, str) or not CONVERSATION_ID.fullmatch(conversation):
        raise CaptureError("Invalid conversation ID.")
    return conversation


def validate_request(request):
    if not isinstance(request, dict) or request.keys() != {"conversation", "messages"}:
        raise CaptureError("Expected a conversation ID and visible messages.")
    conversation, messages = request["conversation"], request["messages"]
    validate_conversation(conversation)
    if not isinstance(messages, list) or not 1 <= len(messages) <= MAX_MESSAGES:
        raise CaptureError("Expected 1 through 16 visible messages.")
    seen = set()
    max_text = MAX_LARGE_MESSAGE_BYTES if len(messages) == 1 else MAX_MESSAGE_BYTES
    payload = bytearray()
    for message in messages:
        if not isinstance(message, dict) or message.keys() not in ({"message_id", "role", "text"}, {"message_id", "role", "text_b64"}):
            raise CaptureError("Invalid visible message fields.")
        message_id, role = message["message_id"], message["role"]
        if not isinstance(message_id, str) or not MESSAGE_ID.fullmatch(message_id):
            raise CaptureError("Invalid visible message ID.")
        if message_id in seen:
            raise CaptureError("Duplicate visible message ID.")
        seen.add(message_id)
        if role not in ("user", "assistant"):
            raise CaptureError("Only visible user and assistant text can be imported.")
        packed = "text_b64" in message
        if packed:
            encoded = message["text_b64"]
            if not isinstance(encoded, str) or len(encoded) > 4 * ((max_text + 2) // 3):
                raise CaptureError("Invalid encoded visible message.")
            try:
                raw = base64.b64decode(encoded, validate=True)
                size = len(raw)
                if size > max_text or len(encoded) != 4 * ((size + 2) // 3):
                    raise ValueError("Noncanonical encoding")
                # Strict decoding validates full quanta. Compare the final
                # padded quantum for canonical padding and zero unused bits.
                tail = size % 3
                if tail and base64.b64encode(raw[-tail:]) != encoded[-4:].encode("ascii"):
                    raise ValueError("Noncanonical encoding")
                body = raw.decode("utf-8")
                del raw
            except (ValueError, UnicodeError, binascii.Error):
                raise CaptureError("Invalid encoded visible message.") from None
        else:
            body = message["text"]
        if not isinstance(body, str):
            raise CaptureError("Only visible user and assistant text can be imported.")
        if not body or body.isspace() or "\0" in body or len(body) > max_text:
            raise CaptureError("Visible message is empty, contains NUL, or exceeds its byte limit.")
        try:
            # Small strings and ASCII are already bounded by their character
            # lengths. Packed text was sized in bytes before UTF-8 decoding.
            if (not packed and len(body) > max_text // 4 and not body.isascii()
                    and len(body.encode("utf-8")) > max_text):
                raise CaptureError("Visible message is empty, contains NUL, or exceeds its byte limit.")
            quoted = json.dumps(body, ensure_ascii=False).encode("utf-8")
        except UnicodeError:
            raise CaptureError("Invalid visible message text.") from None
        role_bytes = role.encode("ascii")
        # Reuse the same JSON string bytes in the extension's [role, text]
        # revision digest and in the bridge's JSONL import.
        digest = hashlib.sha256(b'["' + role_bytes + b'",')
        digest.update(quoted)
        digest.update(b']')
        if message_id[-64:] != digest.hexdigest():
            raise CaptureError("Visible message revision digest does not match its contents.")
        payload.extend(b'{"message_id":"' + message_id.encode("ascii") + b'","role":"' + role_bytes + b'","text":')
        payload.extend(quoted)
        del quoted
        payload.extend(b'}\n')
    return conversation, payload


def validate_status_request(request):
    if request.keys() != {"type", "conversation"} or request["type"] != "status":
        raise CaptureError("Expected a status request with one conversation ID.")
    return validate_conversation(request["conversation"])


def write_response(stream, response):
    encoded = json.dumps(response, separators=(",", ":")).encode("utf-8")
    stream.write(FRAME.pack(len(encoded)))
    stream.write(encoded)
    stream.flush()


def import_messages(executable, project, config, conversation, payload):
    try:
        result = subprocess.run(
            [executable, "context-history", "import", "--work-dir", project,
             "--config", config, "--conversation", "web-visible:" + conversation,
             "--format", "jsonl", "--file", "-", "--confirm"],
            input=payload, cwd=project, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, timeout=IMPORT_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        raise CaptureError("The local import timed out. You can retry the same messages.") from None
    except OSError:
        raise CaptureError("The local bridge could not start.") from None
    if result.returncode == RETIRED_EXIT:
        raise CaptureRetired("This conversation has been retired from browser capture.")
    if result.returncode != 0:
        raise CaptureError("The local import failed. Check transcript settings and archive capacity.")


def read_status_receipt(command, project, *, env=None):
    if os.name == "nt":
        response = read_windows_status(command, project, env=env)
        return decode_status(response)
    deadline = time.monotonic() + STATUS_TIMEOUT
    response = bytearray()
    try:
        with subprocess.Popen(command, cwd=project, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env) as process:
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(process.stdout, selectors.EVENT_READ)
                    while len(response) <= MAX_STATUS_BYTES:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0 or not selector.select(remaining):
                            raise CaptureError("The local archive status lookup timed out.")
                        chunk = os.read(process.stdout.fileno(), MAX_STATUS_BYTES + 1 - len(response))
                        if not chunk:
                            break
                        response.extend(chunk)
                if len(response) > MAX_STATUS_BYTES:
                    raise CaptureError("The local bridge returned an invalid archive status.")
                if process.wait(timeout=max(0, deadline - time.monotonic())) != 0:
                    raise CaptureError("The local archive status lookup failed.")
            finally:
                if process.poll() is None:
                    process.kill()
    except subprocess.TimeoutExpired:
        raise CaptureError("The local archive status lookup timed out.") from None
    except OSError:
        raise CaptureError("The local archive status lookup failed.") from None
    return decode_status(response)


def decode_status(response):
    try:
        return json.loads(response.decode("utf-8"), object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        raise CaptureError("The local bridge returned an invalid archive status.") from None


def read_windows_status(command, project, *, env=None):
    # Windows anonymous pipes cannot be monitored by selectors. One bounded
    # reader owns the pipe; this one-request host can exit even if an inherited
    # handle prevents EOF after the child has been terminated.
    import queue
    import threading

    deadline = time.monotonic() + STATUS_TIMEOUT
    result = queue.Queue(maxsize=1)
    try:
        process = subprocess.Popen(command, cwd=project, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   bufsize=0, env=env)
    except OSError:
        raise CaptureError("The local archive status lookup failed.") from None

    def read():
        try:
            with process.stdout as stream:
                data = bytearray()
                while len(data) <= MAX_STATUS_BYTES:
                    chunk = stream.read(MAX_STATUS_BYTES + 1 - len(data))
                    if not chunk:
                        break
                    data.extend(chunk)
                result.put(data)
        except OSError:
            result.put(None)

    try:
        threading.Thread(target=read, daemon=True).start()
        response = result.get(timeout=max(0, deadline - time.monotonic()))
        if response is None:
            raise CaptureError("The local archive status lookup failed.")
        if len(response) > MAX_STATUS_BYTES:
            raise CaptureError("The local bridge returned an invalid archive status.")
        if process.wait(timeout=max(0, deadline - time.monotonic())) != 0:
            raise CaptureError("The local archive status lookup failed.")
        return response
    except (queue.Empty, subprocess.TimeoutExpired):
        raise CaptureError("The local archive status lookup timed out.") from None
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def capture_status(executable, project, config, conversation):
    source = "web-visible:" + conversation
    receipt = read_status_receipt(
        [executable, "context-history", "capture-status", "--work-dir", project,
         "--config", config, "--conversation", source], project,
    )
    web = receipt.get("web_visible") if isinstance(receipt, dict) else None
    if not isinstance(web, dict) or receipt.get("conversation") != source:
        raise CaptureError("The local bridge returned an invalid archive status.")
    saved = web.get("observed_message_ids")
    retired = web.get("retired")
    if type(saved) is not int or not 0 <= saved <= MAX_SAFE_INTEGER or type(retired) is not bool:
        raise CaptureError("The local bridge returned an invalid archive status.")
    return {"ok": True, "savedMessages": saved, "retired": retired}


def capture_status_batch(executable, project, config, request):
    conversations = request.get("conversations")
    if request.keys() != {"type", "conversations"} or not isinstance(conversations, list) or not 1 <= len(conversations) <= 32:
        raise CaptureError("Expected 1 through 32 conversation IDs.")
    for conversation in conversations:
        validate_conversation(conversation)
    if len(set(conversations)) != len(conversations):
        raise CaptureError("Duplicate conversation ID.")
    command = [executable, "context-history", "capture-status-batch", "--work-dir", project, "--config", config]
    for conversation in conversations:
        command.extend(["--conversation", "web-visible:" + conversation])
    receipt = read_status_receipt(command, project)
    rows = receipt.get("rows") if isinstance(receipt, dict) else None
    if not isinstance(rows, list) or len(rows) != len(conversations):
        raise CaptureError("The local bridge returned invalid batch status.")
    result = []
    for conversation, row in zip(conversations, rows):
        if not isinstance(row, dict) or row.get("conversation") != "web-visible:" + conversation:
            raise CaptureError("The local bridge returned invalid batch status.")
        saved, retired = row.get("savedMessages"), row.get("retired")
        if type(saved) is not int or not 0 <= saved <= MAX_SAFE_INTEGER or type(retired) is not bool:
            raise CaptureError("The local bridge returned invalid batch status.")
        result.append({"conversation": conversation, "savedMessages": saved, "retired": retired})
    return {"ok": True, "rows": result}


def archive_folder(executable, project, config):
    receipt = read_status_receipt(
        [executable, "context-history", "archive-location", "--work-dir", project,
         "--config", config], project,
    )
    directory = receipt.get("directory") if isinstance(receipt, dict) else None
    if (not isinstance(directory, str) or "\0" in directory or not Path(directory).is_absolute()
            or type(receipt.get("exists")) is not bool):
        raise CaptureError("The local bridge returned an invalid archive folder.")
    return {"ok": True, "directory": directory, "exists": receipt["exists"],
            "revealSupported": sys.platform == "darwin" and os.access(FINDER_OPEN, os.X_OK)}


def reveal_archive(folder, project):
    if not folder["exists"]:
        raise CaptureError("The archive folder has not been created yet.")
    if not folder["revealSupported"]:
        raise CaptureError("Open the configured archive folder in your file manager.")
    try:
        subprocess.run([FINDER_OPEN, folder["directory"]], cwd=project, check=True,
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=STATUS_TIMEOUT)
    except (OSError, subprocess.SubprocessError):
        raise CaptureError("Finder could not open the configured archive folder.") from None
    return {"ok": True}


def archive_health(executable, project, config):
    # A scoped environment hint keeps the same command compatible with old
    # bridge binaries (which ignore it) without a capability probe or retry.
    env = dict(os.environ, CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY="1")
    receipt = read_status_receipt(
        [executable, "context-history", "memory-health", "--work-dir", project,
         "--config", config], project, env=env,
    )
    if not isinstance(receipt, dict):
        raise CaptureError("The local bridge returned an invalid memory report.")
    result = {"ok": True}
    for key in ("transcripts_enabled", "persistent_memory_enabled", "recall_allowed"):
        value = receipt.get(key)
        if type(value) is not bool:
            raise CaptureError("The local bridge returned an invalid memory report.")
        result[key] = value
    archive_allowed = receipt.get("archive_recall_allowed")
    if archive_allowed is not None and type(archive_allowed) is not bool:
        raise CaptureError("The local bridge returned an invalid archive policy.")
    result["archive_recall_allowed"] = archive_allowed
    capacity_allowed = archive_allowed if archive_allowed is not None else result["recall_allowed"]
    for key in ("transcript_records", "conversations", "browser_records", "browser_conversations"):
        value = receipt.get(key)
        if key not in receipt or (value is not None and
                                  (type(value) is not int or not 0 <= value <= MAX_SAFE_INTEGER)):
            raise CaptureError("The local bridge returned an invalid memory report.")
        result[key] = value if result["recall_allowed"] else None
    # Older memory-health implementations may omit capacity metadata.
    for key in ("archive_quota_bytes", "database_bytes", "reusable_page_bytes",
                "browser_message_ids", "browser_edited_ids", "browser_unrecognized_records"):
        value = receipt.get(key)
        if value is not None and (type(value) is not int or not 0 <= value <= MAX_SAFE_INTEGER):
            raise CaptureError("The local bridge returned invalid archive capacity.")
        permitted = (key == "archive_quota_bytes" or
                     (result["recall_allowed"] if key.startswith("browser_") else capacity_allowed))
        result[key] = value if permitted else None
    over = receipt.get("over_quota")
    if over is not None and type(over) is not bool:
        raise CaptureError("The local bridge returned invalid archive capacity.")
    result["over_quota"] = over if capacity_allowed else None
    return result


def serve(args, source, sink):
    try:
        if not EXTENSION_ID.fullmatch(args.extension_id) or args.origin != (
            f"chrome-extension://{args.extension_id}/"
        ):
            raise CaptureError("This browser extension is not registered for capture.")
        executable, project, config = local_paths(args.executable, args.project, args.config)
        request = read_request(source)
        if isinstance(request, dict) and request.get("type") == "capture-capabilities":
            if request.keys() != {"type"}:
                raise CaptureError("Capture capability requests do not accept additional fields.")
            response = {"ok": True, "packedText": True}
        elif isinstance(request, dict) and request.get("type") in ("large-capture-capabilities", "extended-capture-capabilities"):
            if request.keys() != {"type"}:
                raise CaptureError("Capture capability requests do not accept additional fields.")
            receipt = read_status_receipt([executable, "context-history", "capture-limits", "--work-dir", project, "--config", config], project)
            extended = request["type"] == "extended-capture-capabilities"
            field = "maxExtendedTextBytes" if extended else "maxTextBytes"
            limit = MAX_LARGE_MESSAGE_BYTES if extended else LEGACY_LARGE_MESSAGE_BYTES
            if not isinstance(receipt, dict) or receipt.get(field) != limit:
                raise CaptureError("The installed bridge does not support extended capture.")
            response = {"ok": True, "maxTextBytes": limit}
        elif isinstance(request, dict) and request.get("type") == "archive-health":
            if request.keys() != {"type"}:
                raise CaptureError("Archive health requests do not accept additional fields.")
            response = archive_health(executable, project, config)
        elif isinstance(request, dict) and request.get("type") == "status-batch":
            response = capture_status_batch(executable, project, config, request)
        elif isinstance(request, dict) and request.get("type") in ("archive-location", "reveal-archive"):
            if request.keys() != {"type"}:
                raise CaptureError("Archive folder requests do not accept any additional fields.")
            folder = archive_folder(executable, project, config)
            response = reveal_archive(folder, project) if request["type"] == "reveal-archive" else folder
        elif isinstance(request, dict) and "type" in request:
            conversation = validate_status_request(request)
            response = capture_status(executable, project, config, conversation)
        else:
            conversation, payload = validate_request(request)
            del request  # Release the received frame contents before starting the bridge.
            import_messages(executable, project, config, conversation, payload)
            response = {"ok": True}
    except CaptureRetired:
        response = {"ok": False, "retired": True}
    except CaptureError as error:
        response = {"ok": False, "error": str(error)}
    except OSError:
        response = {"ok": False, "error": "The local capture connection failed."}
    try:
        write_response(sink, response)
    except OSError:
        # The caller may close the pipe after a commit; retrying the same IDs is safe.
        pass


def main():
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--executable", required=True)
    parser.add_argument("--project", required=True)
    parser.add_argument("--config", required=True)
    parser.add_argument("--extension-id", required=True)
    parser.add_argument("origin")
    args = parser.parse_args()
    if os.name == "nt":
        import msvcrt
        msvcrt.setmode(sys.stdin.fileno(), os.O_BINARY)
        msvcrt.setmode(sys.stdout.fileno(), os.O_BINARY)
    serve(args, sys.stdin.buffer, sys.stdout.buffer)


if __name__ == "__main__":
    main()
