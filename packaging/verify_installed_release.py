"""Exercise the distributed payload, not the checkout's test binary.

Native release artifact -> temporary installation -> authenticated MCP ->
cleanup. No persistent configuration, OS permissions, desktop images or input.
Windows setup/uninstall is tested separately in the disposable CI runner;
locally we can exercise its exact verified portable payload.
"""
import argparse
import base64
from contextlib import contextmanager
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time

from package_release import ROOT, verify_macos_bundle
from package_unix_installer import INSTALL_PATH, architecture
from package_windows_installer import stage_payload
from managed_bridge import _request_windows_shutdown
from synthetic_vision import choose, png as synthetic_png


def checked_archive(path):
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if path.with_name(path.name + ".sha256").read_text(encoding="ascii").strip() != f"{digest}  {path.name}":
        raise ValueError("Release checksum mismatch")
    return path


def isolated_environment(work):
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "WINDIR", "COMSPEC") if k in os.environ}
    for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME",
                "XDG_DATA_HOME", "XDG_CACHE_HOME", "TMPDIR", "TMP", "TEMP", "CODEX_HOME"):
        env[key] = str(work)
    return env


@contextmanager
def temporary_installation():
    directory = tempfile.TemporaryDirectory(prefix="cfp-installed-", dir=ROOT / "target")
    scratch = Path(directory.name).resolve()
    try:
        yield scratch
    finally:
        # On Windows a stdio upstream can take a short time to observe EOF
        # after the bridge exits. Do not treat an executable sharing lock as
        # successful cleanup, and do not terminate unrelated processes.
        deadline = time.monotonic() + 10
        while True:
            try:
                directory.cleanup()
                break
            except PermissionError:
                if os.name != "nt" or time.monotonic() >= deadline:
                    raise
                time.sleep(.1)
        if scratch.exists():
            raise RuntimeError("Temporary test installation was not removed")


def verify_native_ingress(rpc, tools, work):
    for name, file_argument, target_argument in (
        ("import_host_file", "file", "path"),
        ("import_host_files", "files", "targets"),
    ):
        tool = tools.get(name, {})
        schema = tool.get("inputSchema", {})
        properties = schema.get("properties", {})
        file_schema = schema.get("$defs", {}).get("OpenAIFile", {})
        file_properties = file_schema.get("properties", {})
        native_file = properties.get(file_argument, {})
        target = schema
        if file_argument == "files":
            targets = properties.get(target_argument, {})
            for array in (native_file, targets):
                if (array.get("type"), array.get("minItems"), array.get("maxItems")) != ("array", 1, 8):
                    raise RuntimeError("MCP native batch import lost its bounded file or target array")
            native_file = native_file.get("items", {})
            target = targets.get("items", {})
            if set(target.get("required", [])) != {"path"}:
                raise RuntimeError("MCP native batch import target path is not required")
        target_properties = target.get("properties", {})
        if (tool.get("_meta", {}).get("openai/fileParams") != [file_argument]
                or set(schema.get("required", [])) != {file_argument, target_argument}
                or native_file.get("$ref") != "#/$defs/OpenAIFile"
                or file_schema.get("type") != "object"
                or set(file_schema.get("required", [])) != {"download_url", "file_id"}
                or set(file_properties) != {"download_url", "file_id", "file_name", "mime_type"}
                or any(field.get("type") != "string" for field in file_properties.values())
                or target_properties.get("path", {}).get("type") != "string"
                or target_properties.get("sha256", {}).get("type") != "string"):
            raise RuntimeError(f"Unexpected MCP native file contract for {name}")

    filename = "native-import-fixture.bin"
    sandbox_link = "sandbox:/mnt/data/generated-fixture.bin"
    incomplete = {"download_url": sandbox_link}
    sandbox_reference = {"download_url": sandbox_link, "file_id": "file_fixture"}
    blocked = {"download_url": "https://127.0.0.1:1/file?receipt=synthetic-receipt-value",
               "file_id": "synthetic-native-file-id"}
    requests = (
        ("import_host_file", {"file": incomplete, "path": filename}, "invalid_file_reference"),
        ("import_host_file", {"file": sandbox_link, "path": filename}, "invalid_file_reference"),
        ("import_host_file", {"file": sandbox_reference, "path": filename}, "untrusted_file_url"),
        ("import_host_files", {"files": [incomplete], "targets": [{"path": filename}]},
         "invalid_file_reference"),
        ("import_host_files", {"files": [sandbox_link], "targets": [{"path": filename}]},
         "invalid_file_reference"),
        ("import_host_files", {"files": [sandbox_reference], "targets": [{"path": filename}]},
         "untrusted_file_url"),
        ("import_host_files", {"files": [sandbox_link, sandbox_link], "targets": [{"path": filename}]},
         "invalid_file_batch"),
        ("import_host_file", {"file": blocked, "path": filename, "sha256": "invalid"}, "invalid_file_sha256"),
        ("import_host_files", {"files": [blocked], "targets": [{"path": filename, "sha256": "invalid"}]},
         "invalid_file_sha256"),
        ("import_host_files", {"files": [blocked, blocked], "targets": [{"path": filename}, {"path": filename.upper()}]},
         "invalid_file_batch"),
    )
    # The fixtures contain no reachable URL. Each request checks runtime
    # validation independently of the ChatGPT host's native-file binding.
    for request_id, (name, arguments, code) in enumerate(requests, 70):
        result = rpc("tools/call", {"name": name, "arguments": arguments}, request_id)
        if (not result.get("isError") or not any(
                item.get("type") == "text" and item.get("text", "").startswith(code + ":")
                for item in result.get("content", [])) or (work / filename).exists()):
            raise RuntimeError(f"MCP {name} did not reject {code} without publishing a file")

    # These inputs pass envelope validation and reach the shared import path.
    # Its default wildcard policy rejects loopback before any download.
    paths = ("native-import-z.bin", "native-import-a.bin")
    result = rpc("tools/call", {"name": "import_host_files", "arguments": {
        "files": [blocked, blocked], "targets": [{"path": path} for path in paths],
    }}, 80)
    receipt = result.get("structuredContent", {})
    rows = [(row.get("path"), row.get("error", {}).get("code")) for row in receipt.get("files", [])]
    serialized = json.dumps(result)
    if (result.get("isError") is not True or receipt.get("imported") != 0 or receipt.get("failed") != len(paths)
            or rows != [(path, "untrusted_file_url") for path in paths]
            or any((work / path).exists() for path in paths)
            or any(marker in serialized for marker in ("synthetic-receipt-value", blocked["file_id"]))):
        raise RuntimeError("MCP native batch import did not preserve ordered, redacted failure receipts")
    print("PASS native import contracts, malformed envelopes and redacted batch failure receipts via authenticated MCP")


def verify_native_egress(rpc, work):
    path = work / "native-export-fixture.bin"
    original = b"codex-free export fixture\x00\x80\xff\r\n"
    path.write_bytes(original)
    exported = rpc("tools/call", {"name": "export_host_file",
                   "arguments": {"path": path.name}}, 60)
    receipt = exported.get("structuredContent", {})
    expected = {"path": path.name, "name": path.name, "bytes": len(original),
                "sha256": hashlib.sha256(original).hexdigest(),
                "mimeType": "application/octet-stream"}
    links = [item for item in exported.get("content", []) if item.get("type") == "resource_link"]
    if (exported.get("isError") or any(receipt.get(key) != value for key, value in expected.items())
            or len(links) != 1 or links[0].get("name") != path.name
            or links[0].get("mimeType") != expected["mimeType"]):
        raise RuntimeError("MCP native export receipt or resource link mismatch")
    uri = links[0].get("uri", "")
    if not re.fullmatch(r"codex-free://artifact/[A-Za-z0-9_-]+", uri):
        raise RuntimeError("MCP native export did not return an opaque artifact URI")
    path.write_bytes(b"changed after export")
    resource = rpc("resources/read", {"uri": uri}, 61)["contents"]
    if (len(resource) != 1 or resource[0].get("uri") != uri
            or resource[0].get("mimeType") != expected["mimeType"]
            or base64.b64decode(resource[0].get("blob", ""), validate=True) != original):
        raise RuntimeError("MCP exported snapshot did not preserve exact bytes")
    path.unlink()
    print("PASS disposable native file export and exact snapshot via authenticated MCP")


def verify_bridge(binary, work):
    work.mkdir()
    key = secrets.token_urlsafe(32)
    config = work / "config.json"
    settings = {"apiKey": key, "codexMcp": {"enabled": False}, "allowedCommands": ["echo"],
                "exec": {"mode": "allowlist"},
                "memory": {"enabled": True, "archiveMib": 64, "transcriptsEnabled": False}}
    config.write_text(json.dumps(settings), encoding="utf-8")
    env = isolated_environment(work)
    subprocess.run([str(binary), "--version"], cwd=work, env=env, check=True, timeout=10)
    log = work / "startup.log"
    options = {}
    if os.name == "nt":
        startup = subprocess.STARTUPINFO()
        startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        startup.wShowWindow = subprocess.SW_HIDE
        options.update(startupinfo=startup, creationflags=subprocess.CREATE_NEW_CONSOLE)
    with log.open("wb") as output:
        # Pick an available nonzero port for each server so that the same
        # command-line override used by the manager is exercised. Bind is
        # still authoritative if another process races this selection.
        with socket.socket() as probe:
            probe.bind(("127.0.0.1",0))
            requested_port = probe.getsockname()[1]
        args = [str(binary), "--config", str(config), "--work-dir", str(work),
                "--listen-loopback", "--port", str(requested_port), "--require-authentication"]
        child = subprocess.Popen(args,
                                 cwd=work, env=env, stdin=subprocess.DEVNULL,
                                 stdout=output, stderr=subprocess.STDOUT, **options)
        try:
            deadline = time.monotonic() + 15
            while True:
                if child.poll() is not None:
                    raise RuntimeError("Installed bridge exited before readiness")
                with log.open("rb") as stream:
                    data = stream.read(1024 * 1024 + 1)
                match = re.search(rb"running on http://127\.0\.0\.1:(\d+)\r?\n", data)
                if match:
                    port = int(match.group(1))
                    if port != requested_port:
                        raise RuntimeError("Installed server ignored its explicit port override")
                    break
                if len(data) > 1024 * 1024 or time.monotonic() >= deadline:
                    raise RuntimeError("Installed bridge readiness timeout or output overflow")
                time.sleep(.05)
            headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
                       "Accept": "application/json, text/event-stream"}

            def rpc(method, params, request_id=None, authorized=True):
                request = {"jsonrpc": "2.0", "method": method, "params": params}
                if request_id is not None:
                    request["id"] = request_id
                sent = dict(headers)
                if not authorized:
                    sent.pop("Authorization")
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                try:
                    connection.request("POST", "/mcp", json.dumps(request), sent)
                    response = connection.getresponse()
                    if not authorized:
                        if response.status not in (401, 403):
                            raise RuntimeError("Unauthenticated MCP request was not rejected")
                        return None
                    if response.status not in (200, 202, 204):
                        raise RuntimeError(f"Unexpected MCP HTTP status {response.status}")
                    session = response.getheader("Mcp-Session-Id")
                    if session:
                        headers["Mcp-Session-Id"] = session
                    if request_id is None:
                        return None
                    body = response.read(4 * 1024 * 1024 + 1)
                    if len(body) > 4 * 1024 * 1024:
                        raise RuntimeError("MCP smoke response exceeded bound")
                    if response.getheader("Content-Type", "").startswith("text/event-stream"):
                        values = (json.loads(line[5:].strip()) for line in body.splitlines()
                                  if line.startswith(b"data:") and line[5:].strip())
                    else:
                        values = (json.loads(body),)
                    for value in values:
                        if value.get("id") == request_id and "result" in value:
                            return value["result"]
                    raise RuntimeError("No matching MCP result")
                finally:
                    connection.close()

            init = {"protocolVersion": "2025-03-26", "capabilities": {},
                    "clientInfo": {"name": "installed-release-fixture", "version": "1"}}
            rpc("initialize", init, 1, authorized=False)
            result = rpc("initialize", init, 2)
            if result["serverInfo"]["name"] != "codex-free":
                raise RuntimeError("Unexpected installed bridge identity")
            headers["MCP-Protocol-Version"] = result["protocolVersion"]
            rpc("notifications/initialized", {})
            tools = {tool["name"]: tool for tool in rpc("tools/list", {}, 3)["tools"]}
            if not {"read_file", "view_image", "recall", "remember", "run_command"} <= tools.keys():
                raise RuntimeError("Missing development tools")
            verify_native_ingress(rpc, tools, work)
            verify_native_egress(rpc, work)
            if any(name.startswith("desktop_assist__") for name in tools):
                raise RuntimeError("Retired desktop tool still exposed")
            recall_tool = tools["recall"]
            if ("handoff_only=true" not in recall_tool["description"]
                    or recall_tool["inputSchema"]["properties"]["handoff_only"]["type"] != "boolean"
                    or "handoff_only" not in recall_tool["inputSchema"]["properties"]["value_offset"]["description"]):
                raise RuntimeError("Checkpoint recovery missing from advertised recall contract")
            # Same pathname, different generated pixels. Never capture the
            # real desktop or expose files outside this temporary workdir.
            path = work / "synthetic-freshness.png"
            previous = ()
            for request_id in (16, 17, 18):
                colors = choose(previous)
                expected = synthetic_png(colors)
                path.write_bytes(expected)
                visual = rpc("tools/call", {"name": "view_image",
                             "arguments": {"path": path.name}}, request_id)
                images = [c for c in visual.get("content", []) if c.get("type") == "image"]
                if (visual.get("isError") or len(images) != 1
                        or images[0].get("mimeType") != "image/png"
                        or base64.b64decode(images[0]["data"], validate=True) != expected):
                    raise RuntimeError("MCP synthetic visual freshness mismatch")
                previous = colors
            path.unlink()
            print("PASS three changing synthetic images via authenticated MCP at one pathname")
            # Confirm the native size gate rejects a generated oversized
            # image without returning any image content.
            path = work / "oversized-fixture.png"
            with path.open("wb") as stream:
                stream.write(synthetic_png(("red", "green", "blue")))
                stream.truncate(5 * 1024 * 1024 + 1)
            oversized = rpc("tools/call", {"name": "view_image",
                            "arguments": {"path": path.name}}, 19)
            if (not oversized.get("isError")
                    or "Image too large" not in json.dumps(oversized)
                    or any(c.get("type") == "image" for c in oversized.get("content", []))):
                raise RuntimeError("Oversized image escaped the native size gate")
            path.unlink()
            print("PASS oversized synthetic image rejected without returning pixels")
            # Exercise the effective request ceiling after MCP text
            # mirroring, not just Recall's internal result.
            notes = {"a-small":"first", "b-large":'🎮"\\\n' * 300, "c-small":"last"}
            for request_id, (note_key, value) in enumerate(notes.items(), 30):
                saved = rpc("tools/call", {"name":"remember", "arguments":{
                    "key":note_key, "value":value}}, request_id)
                if saved.get("isError"):
                    raise RuntimeError("Synthetic working-note save failed")
            def recall_text(arguments, request_id):
                result = rpc("tools/call", {"name":"recall", "arguments":arguments}, request_id)
                if result.get("isError"):
                    raise RuntimeError("Synthetic working-note recall failed")
                body = "\n".join(c["text"] for c in result["content"] if c["type"] == "text")
                if result.get("structuredContent", {}).get("content") != body:
                    raise RuntimeError("Working recall text mirror diverged")
                return body
            seen, offset = [], 0
            for request_id in range(33, 37):
                body = recall_text({"scope":"working", "offset":offset, "limit":32,
                                    "include_plan":False, "output_tokens":128}, request_id)
                if len(json.dumps({"content":body}, ensure_ascii=False, separators=(",",":")).encode()) > 512:
                    raise RuntimeError("Working recall exceeded effective output budget")
                seen.extend(key for key in notes if f"- {key}:" in body)
                if "- b-large:" in body and "value omitted" not in body:
                    raise RuntimeError("Oversized working value lacked recovery locator")
                cursor = re.search(r"next_offset=(none|[0-9]+)\)$", body)
                if cursor is None:
                    raise RuntimeError("Working recall lost its continuation cursor")
                if cursor.group(1) == "none":
                    break
                new_offset = int(cursor.group(1))
                if new_offset <= offset:
                    raise RuntimeError("Working recall cursor did not advance")
                offset = new_offset
            if seen != list(notes):
                raise RuntimeError("Working recall skipped or duplicated notes")
            exact = json.loads(recall_text({"scope":"working", "key":"b-large", "output_tokens":2048}, 37))
            if exact["value"] != notes["b-large"] or exact["next_value_offset"] is not None:
                raise RuntimeError("Working recall locator did not recover full value")
            print("PASS bounded working-note pages and lossless exact recovery via authenticated MCP")
            saved = rpc("tools/call", {"name":"remember", "arguments":{
                "handoff":"synthetic continuation checkpoint", "expected_revision":"none"}}, 40)
            if saved.get("isError"):
                raise RuntimeError("Synthetic handoff save failed")
            ordinary = recall_text({"output_tokens":128}, 41)
            if (len(json.dumps({"content":ordinary}, ensure_ascii=False, separators=(",",":")).encode()) > 512
                    or "synthetic continuation checkpoint" not in ordinary
                    or "Handoff revision:" not in ordinary or "keys_only=true" not in ordinary
                    or "plan_only=true" not in ordinary or "- b-large:" in ordinary):
                raise RuntimeError("Ordinary recall clipped state or lost recovery instructions")
            complete = recall_text({"output_tokens":2048}, 42)
            if any(f"- {key}: {value}" not in complete for key, value in notes.items()):
                raise RuntimeError("Ordinary recall changed a fitting saved state")
            print("PASS bounded ordinary recall preserves checkpoint and explicit recovery via authenticated MCP")
            archive_value = "synthetic archive note, not transcript content"
            saved = rpc("tools/call", {"name":"remember", "arguments":{
                "scope":"archive", "notes":[{"key":"archive-fixture","value":archive_value}]}}, 38)
            if saved.get("isError"):
                raise RuntimeError("Synthetic archive-note save failed")
            status = json.loads(recall_text({"scope":"status"}, 39))
            config_before = config.read_bytes()
            result = subprocess.run([str(binary), "context-history", "memory-health",
                                     "--work-dir", str(work), "--config", str(config)],
                                    cwd=work, env=env, check=True, capture_output=True, timeout=15)
            report = json.loads(result.stdout)
            expected_bytes = sum(len(k.encode("utf-8")) + len(v.encode("utf-8"))
                                 for k, v in notes.items())
            if (report["archive_recall_allowed"] is not True or report["recall_allowed"] is not False
                    or report["transcripts_enabled"] is not False
                    or report["transcript_records"] is not None or report["browser_message_ids"] is not None
                    or report["working"]["payload_bytes"] != expected_bytes
                    or report["working"]["recoverable_notes"] != len(notes)
                    or report["working"]["quota_bytes"] != status["working"]["quota_bytes"]
                    or report["database_bytes"] != status["archive"]["database_bytes"]
                    or report["database_bytes"] <= 0 or config_before != config.read_bytes()
                    or archive_value.encode() in result.stdout or notes["a-small"].encode() in result.stdout):
                raise RuntimeError("Installed memory health exposed unexpected data or disagreed with MCP status")
            print("PASS working and archive capacity with transcript access disabled; metadata only, configuration unchanged")
            scoped = subprocess.run([str(binary), "context-history", "memory-health",
                                     "--work-dir", str(work), "--config", str(config)],
                                    cwd=work, env=dict(env, CODEX_FREE_MEMORY_HEALTH_ARCHIVE_ONLY="1"),
                                    check=True, capture_output=True, timeout=15)
            scoped_report = json.loads(scoped.stdout)
            expected_report = dict(report)
            del expected_report["working"]
            if scoped_report != expected_report or config_before != config.read_bytes():
                raise RuntimeError("Archive-only health changed policy or returned working metadata")
            print("PASS archive-only health matches full archive metadata without the working-state report")
            boilerplate = "please continue the same previous prompt before implement all substantial optimizations everything"
            fixture_notes = [{"key":"instructions","value":boilerplate},
                             {"key":"thermal-evidence","value":"thermal throttling"}]
            for request_id, scope in enumerate(("working","archive"), 43):
                saved = rpc("tools/call", {"name":"remember","arguments":{
                    "scope":scope,"notes":fixture_notes}}, request_id)
                if saved.get("isError"):
                    raise RuntimeError("Synthetic goal-retrieval fixture save failed")
            goal = boilerplate + " thermal throttling"
            for request_id, variant in enumerate((goal,goal.upper()), 45):
                page = json.loads(recall_text({"scope":"context","goal":variant,
                                              "include_working":True,"limit":1}, request_id))
                if (page["search_terms"] != ["thermal","throttling"]
                        or page["working"]["notes"][0]["key"] != "thermal-evidence"
                        or page["archive"]["notes"][0]["key"] != "thermal-evidence"):
                    raise RuntimeError("Instruction boilerplate displaced relevant context")
            print("PASS case-independent instruction filtering and working/archive retrieval via authenticated MCP")
            # A fitting plan can still crowd the first long key out of
            # a tiny working page. Defer it only when needed for progress.
            long_key = "k" * 256
            long_value = "v" * 4096
            plan_step = "p" * 180
            saved = rpc("tools/call", {"name":"remember", "arguments":{
                "key":long_key, "value":long_value}}, 47)
            planned = rpc("tools/call", {"name":"update_plan", "arguments":{
                "plan":[{"step":plan_step,"status":"in_progress"}]}}, 48)
            if saved.get("isError") or planned.get("isError"):
                raise RuntimeError("Synthetic plan/key fixture save failed")
            for request_id, keys_only in enumerate((False, True), 49):
                page = recall_text({"scope":"working","query":long_key,
                                    "keys_only":keys_only,"output_tokens":128}, request_id)
                if (len(json.dumps({"content":page}, ensure_ascii=False, separators=(",",":")).encode()) > 512
                        or "plan_only=true" not in page or f"- {long_key}:" not in page
                        or "next_offset=none" not in page
                        or (not keys_only and "value omitted" not in page)):
                    raise RuntimeError("Fitting plan prevented working-page progress")
            recovered = json.loads(recall_text({"scope":"working","key":long_key,"output_tokens":2048}, 51))
            plan = json.loads(recall_text({"scope":"working","plan_only":True,"output_tokens":2048}, 52))
            if (recovered["value"] != long_value or recovered["next_value_offset"] is not None
                    or plan["next_value_offset"] is not None
                    or json.loads(plan["value"])["plan"][0]["step"] != plan_step):
                raise RuntimeError("Deferred plan or note could not be recovered exactly")
            print("PASS working-page plan deferral and lossless plan/key recovery via authenticated MCP")
            summary = ("é🎮 \"quoted\"\\\n" * 180)
            keys = ["archive-fixture", "linked-🎮"]
            saved = rpc("tools/call", {"name":"remember","arguments":{
                "handoff":summary,"archive_keys":keys}}, 200)
            if saved.get("isError"):
                raise RuntimeError("Large synthetic checkpoint save failed")
            ordinary_error = rpc("tools/call", {"name":"recall","arguments":{"output_tokens":128}}, 201)
            if not ordinary_error.get("isError") or "handoff_only=true" not in json.dumps(ordinary_error):
                raise RuntimeError("Ordinary recall lacked checkpoint recovery guidance")
            args = {"scope":"working","handoff_only":True,"value_offset":0,"output_tokens":128}
            chunks = []
            collected_bytes = 0
            first = None
            for request_id in range(202, 330):
                body = recall_text(args, request_id)
                if len(json.dumps({"content":body},ensure_ascii=False,separators=(",",":")).encode()) > 512:
                    raise RuntimeError("Checkpoint page exceeded mirrored output budget")
                page = json.loads(body)
                if page["key"] != "handoff" or page["value_offset"] != collected_bytes:
                    raise RuntimeError("Checkpoint chunk has incorrect cursor")
                if first is None:
                    first = page
                chunks.append(page["value"])
                collected_bytes += len(page["value"].encode())
                if page["next_value_offset"] is None:
                    break
                if page["next_value_offset"] != collected_bytes or not page["value"]:
                    raise RuntimeError("Checkpoint paging did not advance")
                args.update(value_offset=page["next_value_offset"],value_sha256=first["value_sha256"])
            else:
                raise RuntimeError("Checkpoint paging did not finish")
            joined = "".join(chunks)
            restored = json.loads(joined)
            if (len(chunks) < 2 or restored["value"] != summary or restored["archive_keys"] != keys
                    or collected_bytes != first["total_bytes"]
                    or hashlib.sha256(joined.encode()).hexdigest() != first["value_sha256"]):
                raise RuntimeError("Checkpoint lossless recovery failed")
            saved = rpc("tools/call", {"name":"remember","arguments":{
                "handoff":summary,"archive_keys":["changed"],"expected_revision":restored["handoff_revision"]}}, 330)
            if saved.get("isError"):
                raise RuntimeError("Recovered checkpoint revision could not guard write")
            stale = rpc("tools/call", {"name":"recall","arguments":{
                "handoff_only":True,"value_offset":first["next_value_offset"],
                "value_sha256":first["value_sha256"],"output_tokens":128}}, 331)
            # A changed checkpoint must report version mismatch even
            # when the old byte offset is no longer a UTF-8 boundary.
            if not stale.get("isError") or "version mismatch" not in json.dumps(stale):
                raise RuntimeError("Checkpoint paging accepted changed linked keys: " + json.dumps(stale))
            stale_version = rpc("tools/call", {"name":"recall","arguments":{
                "handoff_only":True,"value_offset":0,
                "value_sha256":first["value_sha256"],"output_tokens":128}}, 332)
            if not stale_version.get("isError") or "version mismatch" not in json.dumps(stale_version):
                raise RuntimeError("Changed checkpoint envelope retained its old digest")
            print("PASS lossless continuation checkpoint paging, CAS recovery and stale version rejection")
            print("PASS packaged authenticated MCP: unauthorized rejection, initialize and tool inventory")
        finally:
            if child.poll() is None:
                if os.name == "nt":
                    try:
                        _request_windows_shutdown(child)
                    except (OSError, subprocess.SubprocessError):
                        # This Popen owns exactly the test bridge.
                        child.terminate()
                else:
                    child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)


def verify_duplicate_bind(binary, work):
    """A conflicting listener must not even start an upstream subprocess."""
    work.mkdir()
    marker = work / "upstream-started"
    config = work / "config.json"
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(4)
        settings = {"apiKey":secrets.token_urlsafe(32),"codexMcp":{"enabled":False},
                    "mcpServers":{"fixture":{"command":sys.executable,
                    "args":["-B","-c","from pathlib import Path; Path(" + repr(str(marker)) + ").touch()"],
                    "startupTimeoutSec":2}}}
        config.write_text(json.dumps(settings),encoding="utf-8")
        result = subprocess.run([str(binary),"--config",str(config),"--work-dir",str(work),
                                 "--listen-loopback","--port",str(listener.getsockname()[1]),
                                 "--require-authentication"], env=isolated_environment(work),cwd=work,
                                stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,
                                timeout=15)
        if result.returncode == 0 or marker.exists():
            raise RuntimeError("Duplicate bind initialized an upstream or did not fail")
    print("PASS duplicate occupied port rejected before upstream startup")


def verify_retired_entrypoints(binary, work):
    """Old launch commands must fail without opening a development endpoint."""
    work.mkdir()
    env = isolated_environment(work)
    help_result = subprocess.run([str(binary), "--help"], cwd=work, env=env,
                                 capture_output=True, check=True, timeout=10)
    if b"--desktop-only" in help_result.stdout:
        raise RuntimeError("Retired CLI flag still advertised")
    profile = work / "desktop.config.json"
    profile.write_text('{"port":0,"codexMcp":{"enabled":false}}', encoding="utf-8")
    original = profile.read_bytes()
    common = ["--work-dir", str(work), "--config", str(profile)]
    for args in (["--desktop-only", "retired-helper", *common, "--check-config"],
                 [*common, "--check-config"]):
        result = subprocess.run([str(binary), *args], cwd=work, env=env,
                                capture_output=True, timeout=10)
        if result.returncode == 0:
            raise RuntimeError("Retired desktop entrypoint accepted")
    if profile.read_bytes() != original:
        raise RuntimeError("Retired profile changed")
    legacy = work / "config.json"
    for name, command in (("desktop_assist", "retired-helper"), ("old_helper", "codex-free-desktop-assist.exe")):
        legacy.write_text(json.dumps({"port": 0, "codexMcp": {"enabled": False}, "mcpServers": {name: {"command": command}}}), encoding="utf-8")
        original = legacy.read_bytes()
        result = subprocess.run([str(binary), "--work-dir", str(work), "--config", str(legacy), "--check-config"],
                                cwd=work, env=env, capture_output=True, timeout=10)
        if result.returncode == 0 or b"Desktop Assistant was removed" not in result.stderr + result.stdout or legacy.read_bytes() != original:
            raise RuntimeError("Retired desktop upstream was not safely rejected")
    print("PASS retired CLI, profile and MCP registration rejected without mutation")


def verify_development(binary, scratch):
    verify_retired_entrypoints(binary, scratch / "retired")
    verify_bridge(binary, scratch / "development")
    verify_duplicate_bind(binary, scratch / "duplicate")


def verify_no_assistance_payload(app):
    for path in app.rglob("*"):
        if path.name.lower() in {"codex-free-desktop-assist", "codex-free-desktop-assist.exe",
                                  "codex-free-wgc-preview.exe", "codex-free-wgc-preview"}:
            raise RuntimeError("Retired desktop helper present in payload: " + path.name)


def verify(out, installed=None):
    system = platform.system()
    arch = architecture()
    with temporary_installation() as scratch:
        if system == "Windows":
            app = installed or scratch / "application"
            if installed is None:
                stage_payload(out / "codex-free-plus-windows-x86_64.zip", app)
            verify_no_assistance_payload(app)
            verify_development(app / "codex-free.exe", scratch)
        elif system == "Linux":
            deb = checked_archive(out / f"codex-free-plus-linux-{arch}.deb")
            subprocess.run(["dpkg-deb", "--extract", str(deb), str(scratch / "application")], check=True, timeout=60)
            app = scratch / "application" / INSTALL_PATH
            verify_no_assistance_payload(app)
            verify_development(app / "codex-free", scratch)
        elif system == "Darwin":
            dmg = checked_archive(out / f"codex-free-plus-darwin-{arch}.dmg")
            mount = scratch / "mount"
            mount.mkdir()
            # Read-only mount at our unique directory. Never use an existing
            # volume or copy into the user's actual Applications folder.
            subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint",
                            str(mount), str(dmg)], check=True, timeout=60)
            try:
                app = scratch / "Codex Free Plus.app"
                subprocess.run(["ditto", str(mount / app.name), str(app)], check=True, timeout=60)
                verify_macos_bundle(app)
                resources = app / "Contents/Resources"
                verify_no_assistance_payload(app)
                verify_development(resources / "codex-free", scratch)
            finally:
                subprocess.run(["hdiutil", "detach", str(mount)], check=True, timeout=30)
        else:
            raise ValueError("Unsupported native test host")
    print("PASS temporary MCP configuration and installation cleanup")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "target/plus-dist")
    parser.add_argument("--installed", type=Path, help="Explicit Windows CI setup installation")
    parser.add_argument("--binary", type=Path, help="Test an explicit newly built development binary instead")
    args = parser.parse_args()
    if args.installed and platform.system() != "Windows":
        parser.error("--installed is for the disposable Windows installer test")
    if args.binary:
        if args.installed:
            parser.error("--binary cannot be combined with --installed")
        with temporary_installation() as scratch:
            verify_development(args.binary.resolve(strict=True), scratch)
        print("PASS temporary development verification cleanup")
    else:
        verify(args.out.resolve(), args.installed.resolve(strict=True) if args.installed else None)
