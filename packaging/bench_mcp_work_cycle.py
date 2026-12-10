#!/usr/bin/env python3
"""Isolated authenticated MCP coding cycle. Benchmark only with CodSpeed.

Exercises short commands, batched source windows, and exact/regex searches.
Uses no live server, user files, account credentials or upstream connectors.
"""
import argparse
import http.client
import json
from pathlib import Path
from bench_cold_start import measure


def workload(root, key, port, session, reads_only=False, shared_windows=False, fused_files=False, mixed_paths=False, skills=False, rendered_paths=False, full_pages=False, uncounted_long_lines=False, regex_batch=False):
    source = root / "src"
    source.mkdir()
    if regex_batch:
        for i in range(4):
            (source / f"f{i}.rs").write_text("fn ordinary_fixture() { let value = 42; }\n"*5000+f"fn target_{i:02}(value: i32) {{}}\n")
    elif uncounted_long_lines:
        with (source / "generated.js").open("wb") as f:
            f.write(b"marker_117 ")
            block=b"x"*(1024*1024)
            for _ in range(64): f.write(block)
            f.write(b"\nnext source line\n")
    elif full_pages:
        (source / "page.rs").write_text("".join(f'// marker_{i:04} ordinary source text with "quotes" and café\n' for i in range(1500)), encoding="utf-8")
    elif skills:
        folder=root / ".agents" / "skills"
        for i in range(128):
            skill=folder / f"fixture-{i:03}"
            skill.mkdir(parents=True)
            (skill / "SKILL.md").write_text(f"---\nname: fixture-{i:03}\ndescription: Synthetic catalog descriptor {i:03}\n---\n"+"Ordinary engineering instructions. café 🚀\n"*4096,encoding="utf-8")
    elif mixed_paths or rendered_paths:
        for group in range(2):
            folder=source / f"g{group}"
            folder.mkdir()
            for i in range(256):
                (folder / f"f{i:03}.rs").write_text(f"MARKER{i:03}\n"+"ordinary source line\n"*32)
    elif fused_files:
        for i in range(8):
            (source / f"f{i}.rs").write_bytes((f"MARKER{i:02} ordinary source line\n".encode())*65536)
    elif shared_windows:
        (source / "large.rs").write_text("".join(f"// marker_{i:06}\n" for i in range(120000)))
    else:
        for i in range(256):
            (source / f"f{i:03}.rs").write_text(f"// marker_{i:03}\n" + "fn fixture() {}\n" * 64)
    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
               "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": "2025-03-26"}
    if session:
        headers["Mcp-Session-Id"] = session
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    sequence = 1

    def rpc(method, params, notification=False):
        nonlocal sequence
        sequence += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            request["id"] = sequence
        connection.request("POST", "/mcp", json.dumps(request), headers)
        response = connection.getresponse()
        body = response.read(2 * 1024 * 1024 + 1)
        assert len(body) <= 2 * 1024 * 1024
        if notification:
            assert response.status in (200, 202, 204)
            return None
        assert response.status == 200, (response.status, body[:500])
        if response.getheader("Content-Type", "").startswith("text/event-stream"):
            body = next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
        value = json.loads(body)
        assert value.get("id") == sequence and "result" in value
        return value["result"]

    def tool(name, args):
        result = rpc("tools/call", {"name": name, "arguments": args})
        assert not result.get("isError", False), str(result)[:500]
        return result

    def body(result):
        return "\n".join(c.get("text", "") for c in result["content"] if c.get("type") == "text")

    try:
        rpc("notifications/initialized", {}, True)
        assert {"read_files", "grep", "exec_command"}.issubset(t["name"] for t in rpc("tools/list", {})["tools"])
        if regex_batch:
            queries=[{"pattern":rf"^fn target_{i:02}\(\w+: i32\)","path":"src","workers":1} for i in range(8)]
            for _ in range(8):
                result=body(tool("grep_batch",{"queries":queries}))
                expected="\n\n".join(f"--- Query {i+1} ---\n"+(f"src/f{i}.rs:5001:fn target_{i:02}(value: i32) {{}}" if i<4 else "No matches found.") for i in range(8))
                assert result==expected,result[:1000]
            print("Verified 64 regular-expression queries across 160032 source lines")
            return
        if uncounted_long_lines:
            for _ in range(24):
                result=body(tool("read_file",{"path":"src/generated.js","limit":1,"count_total":False}))
                assert result.startswith("1\tmarker_117 ") and "total not counted" in result and "byte_offset=" in result,result[:500]
                prefix, footer=result.rsplit("\n\n(showing lines ",1)
                assert int(footer.split("byte_offset=")[1].split()[0])==len(prefix)-2
            print("Verified 24 bounded reads of a 64 MiB generated source line, with exact continuation offsets")
            return
        if full_pages:
            for i in range(96):
                offset=(i%3)*250
                result=body(tool("read_file",{"path":"src/page.rs","offset":offset,"limit":250}))
                expected="\n".join(f'{n+1}\t// marker_{n:04} ordinary source text with "quotes" and café' for n in range(offset,offset+250))
                assert result.startswith(expected+"\n\n(showing lines "),result[:500]
                assert f"of 1501" in result
            print("Verified 96 source page reads, 24000 numbered lines and continuation counts")
            return
        if skills:
            for i in range(12):
                result=tool("skills_list",{"query":f"fixture-{i:03}","limit":1})
                assert f"Synthetic catalog descriptor {i:03}" in body(result)
                result=tool("skills_read",{"name":f"fixture-{i:03}","limit":5})
                assert "Ordinary engineering instructions. café 🚀" in body(result)
            print("Verified 24 skill discovery and read requests over 128 synthetic skill packages")
            return
        if rendered_paths:
            queries=[{"pattern":f"MARKER{i*17:03}","path":f"src/g{g}","workers":1} for i in range(8) for g in range(2)]
            for _ in range(8):
                actual=body(tool("grep_batch",{"queries":queries}))
                for i in range(8):
                    for g in range(2):
                        assert f"src/g{g}/f{i*17:03}.rs:1:MARKER{i*17:03}" in actual,actual[:500]
                assert actual.count("--- Query ")==16
            print("Verified 128 rendered multi-directory searches over 512 source files")
            return
        if mixed_paths:
            queries=[{"pattern":f"MARKER{i*17:03}","path":f"src/g{g}","filesOnly":True,"workers":1} for i in range(8) for g in range(2)]
            expected="\n\n".join(f"--- Query {i*2+g+1} ---\nsrc/g{g}/f{i*17:03}.rs" for i in range(8) for g in range(2))
            for _ in range(8):
                actual=body(tool("grep_batch",{"queries":queries}))
                assert actual==expected,actual[:1000]
            print("Verified 128 interleaved multi-directory searches over 512 source files")
            return
        if fused_files:
            queries=[{"pattern":f"MARKER{i:02}","path":"src","filesOnly":True,"workers":1} for i in range(16)]
            expected="\n\n".join(f"--- Query {i+1} ---\n"+(f"src/f{i}.rs" if i<8 else "No matches found.") for i in range(16))
            for _ in range(8):
                actual=body(tool("grep_batch",{"queries":queries}))
                assert actual==expected,actual[:1000]
            print("Verified 128 batched exact file searches in eight large source files")
            return
        if shared_windows:
            offsets=[8000*i for i in range(15)]
            ops=[{"tool":"project_context","args":{"files":[{"path":"src/large.rs"}],"preview_bytes":0}}]
            ops += [{"tool":"read_file","args":{"path":"src/large.rs","offset":offset,"limit":1},"depends_on":[1]} for offset in offsets]
            for _ in range(16):
                result=body(tool("inspect_batch",{"operations":ops,"shared_snapshots":True}))
                for offset in offsets:
                    assert f"// marker_{offset:06}" in result, result[:500]
                assert "of 120001" in result, result[:500]
            print("Verified 240 shared-snapshot source windows with exact total counts")
            return
        for i in range(0 if reads_only else 24):
            marker = f"work_cycle_{i}"
            result = tool("exec_command", {"cmd": "echo " + marker, "yield_time_ms": 1000})
            assert marker in body(result) and result["structuredContent"]["exit_code"] == 0
        for repeat in range(16 if reads_only else 1):
            for i in range(4):
                files = [{"path": f"src/f{n:03}.rs", "limit": 1} for n in range(64*i,64*(i+1))]
                result = body(tool("read_files", {"files": files}))
                for n in range(64*i,64*(i+1)):
                    assert f"// marker_{n:03}" in result
        for _ in range(0 if reads_only else 4):
            assert body(tool("grep", {"literals": ["marker_255"], "path": "src", "filesOnly": True, "workers": 1})) == "src/f255.rs"
            assert "marker_255" in body(tool("grep", {"pattern": r"marker_255$", "path": "src", "workers": 1}))
        print("Verified 4096 file windows through authenticated MCP" if reads_only else "Verified 24 commands, 256 file windows, 8 searches through authenticated MCP")
    finally:
        connection.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--reads-only",action="store_true")
    parser.add_argument("--shared-windows",action="store_true")
    parser.add_argument("--fused-files",action="store_true")
    parser.add_argument("--mixed-paths",action="store_true")
    parser.add_argument("--skills",action="store_true")
    parser.add_argument("--rendered-paths",action="store_true")
    parser.add_argument("--full-pages",action="store_true")
    parser.add_argument("--uncounted-long-lines",action="store_true")
    parser.add_argument("--regex-batch",action="store_true")
    args = parser.parse_args()
    measure(args.binary.resolve(strict=True), after_initialize=lambda *a:workload(*a,reads_only=args.reads_only,shared_windows=args.shared_windows,fused_files=args.fused_files,mixed_paths=args.mixed_paths,skills=args.skills,rendered_paths=args.rendered_paths,full_pages=args.full_pages,uncounted_long_lines=args.uncounted_long_lines,regex_batch=args.regex_batch))
