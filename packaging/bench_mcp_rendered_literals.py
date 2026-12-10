#!/usr/bin/env python3
"""Isolated MCP rendered exact-alternative search, large generated source."""
import argparse
import http.client
import json
from pathlib import Path
from bench_cold_start import measure

def workload(root,key,port,session,positive_heavy=False,single_literal=False):
    folder=root/'src';folder.mkdir()
    source=folder/'generated.txt'
    source.write_bytes(b'x'*(16*1024*1024))
    headers={'Authorization':'Bearer '+key,'Content-Type':'application/json',
        'Accept':'application/json, text/event-stream','MCP-Protocol-Version':'2025-03-26'}
    if session:headers['Mcp-Session-Id']=session
    conn=http.client.HTTPConnection('127.0.0.1',port,timeout=15)
    seq=1
    def search():
        nonlocal seq
        seq+=1
        args={'literals':['MARKER31'] if single_literal else [f'MARKER{i:02}' for i in range(32)],'path':'src','workers':1}
        conn.request('POST','/mcp',json.dumps({'jsonrpc':'2.0','id':seq,'method':'tools/call','params':{'name':'grep','arguments':args}}),headers)
        r=conn.getresponse();body=r.read(1024*1024+1)
        assert r.status==200 and len(body)<=1024*1024
        if r.getheader('Content-Type','').startswith('text/event-stream'):
            body=next(l[5:].strip() for l in body.splitlines() if l.startswith(b'data:') and l[5:].strip())
        v=json.loads(body);assert v['id']==seq and not v['result'].get('isError',False),str(v)[:500]
        return v['result']['content'][0]['text']
    try:
        conn.request('POST','/mcp',json.dumps({'jsonrpc':'2.0','method':'notifications/initialized'}),headers)
        r=conn.getresponse();r.read();assert r.status in (200,202,204)
        if positive_heavy:
            with source.open('r+b') as f:
                f.seek(16*1024*1024-4099);f.write(b'MARKER31')
            for _ in range(16):assert 'MARKER31' in search()
        else:
            for _ in range(16):assert search()=='No matches found.'
        with source.open('r+b') as f:
            f.seek(65531);f.write(b'MARKER31')
        assert 'MARKER31' in search()
        print('Verified 16 '+('late positive' if positive_heavy else 'negative')+' rendered searches and one cross-buffer positive')
    finally:conn.close()

if __name__=='__main__':
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--binary',type=Path,required=True)
    p.add_argument('--positive-heavy',action='store_true')
    p.add_argument('--single-literal',action='store_true')
    args=p.parse_args();measure(args.binary.resolve(strict=True),after_initialize=lambda *a:workload(*a,positive_heavy=args.positive_heavy,single_literal=args.single_literal))
