#!/usr/bin/env python3
"""Exercise owned-host fallback with the real local model and isolated data.

No live account, network request, API key, or existing archive is used.
This is a path/threshold regression, not an independent quality holdout.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--bge-home", type=Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    model = args.bge_home.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cfplus-semantic-smoke-") as tmp:
        root = Path(tmp)
        config = root / "config.json"
        config.write_text(json.dumps({"memory": {"dir": str(root / "state"), "transcriptsEnabled": True}}))
        env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root), "CODEX_FREE_BGE_HOME": str(model)}

        def cli(*parts, text=None):
            result = subprocess.run([str(binary), "context-history", *parts, "--work-dir", str(root), "--config", str(config)],
                                    cwd=root, env=env, input=text, text=True, capture_output=True, timeout=60, check=True)
            return json.loads(result.stdout)

        facts = {
            "thermal": "Dust obstructed the heatsink fins and reduced airflow despite the fan operating normally.",
            "clock": "Wall clock jumped backward after synchronization; elapsed time now comes from a monotonic timer.",
            "layout": "The narrow screen clipped the confirmation dialog; wrapping the action row fixed it.",
            "food": "A banana is a yellow fruit grown on a tropical plant.",
        }
        for chat, fact in facts.items():
            cli("import", "--conversation", chat, "--file", "-", "--confirm",
                text=json.dumps({"message_id": "source", "role": "assistant", "text": fact}) + "\n")
        state = cli("build-semantic-index", "--confirm")
        assert state["ready"] and state["model"] == "bge-small-en-v1.5-onnx-int8", state

        def preview(goal, override=None):
            extra = [] if override is None else ["--automatic-semantic-recall", str(override).lower()]
            return cli("chat-preview", "--conversation", "new-chat", "--file", "-", "--include-project-memory",
                       "--metadata-only", "--context-bytes", "8192", *extra, text=goal)

        results = []
        for chat, goal in [
            ("thermal", "Why was the cooling system ineffective even though its blower worked?"),
            ("clock", "How did we prevent time adjustments from corrupting duration measurements?"),
            ("layout", "What fixed buttons disappearing on a small display?"),
            ("food", "Which yellow fruit grows on a tropical plant?"),
        ]:
            before = preview(goal)
            after = preview(goal, True)
            explicit = cli("semantic-search", "--file", "-", "--limit", "2", "--minimum-similarity", "0.65", text=goal)
            rows = explicit["messages"]
            assert before["evidence_counts"]["semantic_matches"] == 0
            assert after["encoded_input_bytes"] <= 8192 and after["local_only"] and not after["project_memory_sent"]
            if before["evidence_counts"]["transcript_matches"] == 0 and rows:
                assert after["evidence_counts"]["semantic_matches"] > 0, (chat, after)
            results.append({"case": chat, "default_matches": before["evidence_counts"]["transcript_matches"],
                            "automatic_semantic_matches": after["evidence_counts"]["semantic_matches"],
                            "explicit_expected": any(row["conversation"] == chat for row in rows),
                            "explicit_top_score": rows[0]["score"] if rows else None})
        for goal in ["Find `unrecorded exact phrase`", "Find QZ-981"]:
            assert preview(goal, True)["evidence_counts"]["semantic_matches"] == 0
        assert config.read_text() == json.dumps({"memory": {"dir": str(root / "state"), "transcriptsEnabled": True}})
        print(json.dumps({"model": state["model"], "cases": results,
                          "semantic_recovered_cases": sum(row["automatic_semantic_matches"] > 0 for row in results)}, indent=2))


if __name__ == "__main__":
    main()
