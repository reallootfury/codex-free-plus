#!/usr/bin/env python3
"""Isolated MCP reads in a Git worktree with a persistent conversation checkpoint."""
import argparse
import http.client
import json
import subprocess
from pathlib import Path
from bench_cold_start import measure


def workload(root,key,port,session):
    subprocess.run(["git","init","-q",str(root)],check=True)
    for i in range(32):
        (root/f"f{i}.rs").write_text(f"// marker_{i}\n")
    headers={"Authorization":"Bearer "+key,"Content-Type":"application/json",
        "Accept":"application/json, text/event-stream","MCP-Protocol-Version":"2025-03-26"}
    if session: headers["Mcp-Session-Id"]=session
    conn=http.client.HTTPConnection("127.0.0.1",port,timeout=15)
    try:
        conn.request("POST","/mcp",json.dumps({"jsonrpc":"2.0","method":"notifications/initialized"}),headers)
        response=conn.getresponse();response.read();assert response.status in (200,202,204)
        for i in range(64):
            n=i%32
            params={"name":"read_file","arguments":{"path":f"f{n}.rs","limit":1},"_meta":{"openai/session":"synthetic-git-benchmark"}}
            conn.request("POST","/mcp",json.dumps({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":params}),headers)
            response=conn.getresponse();body=response.read(1024*1024)
            assert response.status==200,body[:500]
            if response.getheader("Content-Type", "").startswith("text/event-stream"):
                body=next(line[5:].strip() for line in body.splitlines() if line.startswith(b"data:") and line[5:].strip())
            value=json.loads(body)
            assert value["id"]==i+2 and not value["result"].get("isError",False),str(value)[:500]
            assert f"// marker_{n}" in value["result"]["content"][0]["text"]
        refs=subprocess.check_output(["git","-C",str(root),"for-each-ref","--format=%(refname)","refs/codex-free/review"]).splitlines()
        assert len(refs)==2,refs
        print("Verified 64 authenticated reads with two persistent Git review refs")
    finally:conn.close()


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__);p.add_argument("--binary",type=Path,required=True)
    args=p.parse_args();measure(args.binary.resolve(strict=True),after_initialize=workload)
