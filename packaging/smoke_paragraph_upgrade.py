#!/usr/bin/env python3
"""Check fixed-window layout upgrade using a disposable local archive."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import tempfile

def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--binary",type=Path,required=True)
    ap.add_argument("--bge-home",type=Path,required=True)
    args=ap.parse_args()
    binary=args.binary.resolve(strict=True)
    model=args.bge_home.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-paragraph-upgrade-") as tmp:
        root=Path(tmp)
        cfg=root/"config.json"
        cfg.write_text(json.dumps({"memory":{"dir":str(root/"state"),"transcriptsEnabled":True}}))
        env={"PATH":os.environ["PATH"],"HOME":str(root),"TMPDIR":str(root),"CODEX_FREE_BGE_HOME":str(model)}
        def cli(*command,text=None,model_enabled=True):
            run_env=env.copy()
            if not model_enabled:run_env.pop("CODEX_FREE_BGE_HOME")
            r=subprocess.run([str(binary),"context-history",*command,"--config",str(cfg),"--work-dir",str(root)],
                             input=text,encoding="utf-8",capture_output=True,timeout=45,env=run_env,cwd=root,check=True)
            return json.loads(r.stdout)
        fact="The pump stopped because the intake was obstructed by sediment."
        body="Unrelated notes about exhibits. "*70+"\n"+fact+"\n"+"More exhibition details. "*100
        cli("import","--conversation","synthetic","--file","-","--confirm",
            text=json.dumps({"message_id":"source","role":"assistant","text":body})+"\n")
        assert cli("build-semantic-index","--confirm")["ready"]
        dbs=list((root/"state").rglob("notes.sqlite3"))
        assert len(dbs)==1,dbs
        with sqlite3.connect(dbs[0]) as conn:
            before=conn.execute("SELECT id,conversation,message_id,role,body FROM transcript_messages").fetchall()
            assert len(before)==1 and before[0][-1]==body
            # Simulate a readable float32 layout using dequantized vectors
            # (not a historical executable or independent model output).
            # Verify the new writer does not resume with old offsets.
            for row_id, offset, raw in conn.execute("SELECT id,offset,vector FROM transcript_semantic_vectors").fetchall():
                values=struct.unpack("384b",raw)
                norm=math.sqrt(sum(x*x for x in values))
                floats=struct.pack("<384f",*(x/norm for x in values))
                conn.execute("UPDATE transcript_semantic_vectors SET vector=? WHERE id=? AND offset=?",(floats,row_id,offset))
            conn.execute("UPDATE transcript_semantic_meta SET model_revision=model_revision & ?",(~(1<<29),))
            before_windows=conn.execute("SELECT id,offset,len FROM transcript_semantic_vectors ORDER BY id,offset").fetchall()
            before_cursor=conn.execute("SELECT cursor FROM transcript_semantic_meta").fetchone()
        float_status=cli("semantic-index-status",model_enabled=False)
        assert float_status["can_compact_without_embedding"] and float_status["vector_encoding"]=="float32_le",float_status
        result=cli("compact-semantic-index","--confirm",model_enabled=False)
        assert result["converted_vectors"]==len(before_windows) and result["embedding_calls"]==0,result
        assert result["old_vector_bytes"]==4*result["new_vector_bytes"],result
        assert cli("compact-semantic-index","--confirm",model_enabled=False)["already_compact"]
        with sqlite3.connect(dbs[0]) as conn:
            assert before==conn.execute("SELECT id,conversation,message_id,role,body FROM transcript_messages").fetchall()
            assert before_windows==conn.execute("SELECT id,offset,len FROM transcript_semantic_vectors ORDER BY id,offset").fetchall()
            assert before_cursor==conn.execute("SELECT cursor FROM transcript_semantic_meta").fetchone()
            for row_id,offset,raw in conn.execute("SELECT id,offset,vector FROM transcript_semantic_vectors").fetchall():
                values=struct.unpack("384b",raw)
                norm=math.sqrt(sum(x*x for x in values))
                conn.execute("UPDATE transcript_semantic_vectors SET vector=? WHERE id=? AND offset=?",
                             (struct.pack("<384f",*(x/norm for x in values)),row_id,offset))
            conn.execute("UPDATE transcript_semantic_meta SET model_revision=model_revision & ?",(~((1<<30)|(1<<29)),))
        old=cli("semantic-index-status")
        assert old["requires_rebuild"] and old["chunk_coverage"]=="overlapping" and old["vector_encoding"]=="float32_le",old
        old_search=cli("semantic-search","--minimum-similarity","0.0",text="Why did the pump stop?")
        assert old_search["vector_encoding"]=="float32_le" and old_search["messages"][0]["message_id"]=="source",old_search
        result=cli("build-semantic-index","--confirm")
        assert result["ready"] and result["chunk_coverage"]=="paragraph_overlapping" and result["vector_encoding"]=="int8_normalized",result
        with sqlite3.connect(dbs[0]) as conn:
            after=conn.execute("SELECT id,conversation,message_id,role,body FROM transcript_messages").fetchall()
            assert before==after
            windows=conn.execute("SELECT offset,len FROM transcript_semantic_vectors ORDER BY offset").fetchall()
            assert conn.execute("SELECT DISTINCT length(vector) FROM transcript_semantic_vectors").fetchall()==[(384,)]
            raw=body.encode()
            assert any(raw[offset:offset+size].decode().strip()==fact for offset,size in windows)
        print(json.dumps({"upgraded":True,"original_sha256":hashlib.sha256(body.encode()).hexdigest(),
                          "transcript_rows_preserved":len(after),"derived_windows":len(windows)}))

if __name__=="__main__":
    main()
