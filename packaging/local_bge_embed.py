"""Pinned offline BGE-small ONNX helper; launched in an isolated Python env.

No downloads, network inference, remote code, or model-provided commands.
The operator selects a trusted installation directory at server launch.
"""
import hashlib
import json
from pathlib import Path
import sys

REVISION = 61001
DIMENSIONS = 384
MODEL_SHA256 = "6c9c6101a956d62dfb5e7190c538226c0c5bb9cb27b651234b6df063ee7dbfe4"
TOKENIZER_SHA256 = "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66"
PREFIX = "Represent this sentence for searching relevant passages: "
MAX_BATCH = 8
MAX_PADDED_TOKENS = 2048
MAX_ATTENTION_PAIRS = 512 * 512

def batch_plan(lengths):
    """Length-bucketed batches under explicit padded-token and pair budgets."""
    if any(not 1 <= length <= 512 for length in lengths):
        raise ValueError("Invalid tokenized length")
    group = []
    for index in sorted(range(len(lengths)), key=lengths.__getitem__):
        length = lengths[index]
        count = len(group) + 1
        if group and (count > MAX_BATCH or count * length > MAX_PADDED_TOKENS
                      or count * length * length > MAX_ATTENTION_PAIRS):
            yield group
            group = []
        group.append(index)
    if group:
        yield group

def checked(path, expected, max_bytes):
    if path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= max_bytes:
        raise ValueError("Invalid local model asset")
    with path.open("rb") as f:
        actual = hashlib.file_digest(f, "sha256").hexdigest()
    if actual != expected:
        raise ValueError("Local model asset digest mismatch")
    return str(path)

class Embedder:
    def __init__(self, root):
        import numpy as np
        import onnxruntime as ort
        from tokenizers import Tokenizer
        model = checked(root/"model_quantized.onnx", MODEL_SHA256, 40*1024*1024)
        tokenizer = checked(root/"tokenizer.json", TOKENIZER_SHA256, 2*1024*1024)
        self.np = np
        self.tokenizer = Tokenizer.from_file(tokenizer)
        self.tokenizer.enable_truncation(max_length=512)
        self.tokenizer.no_padding()
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = 2
        opts.inter_op_num_threads = 1
        self.session = ort.InferenceSession(model, sess_options=opts, providers=["CPUExecutionProvider"])
        if [i.name for i in self.session.get_inputs()] != ["input_ids", "attention_mask", "token_type_ids"]:
            raise ValueError("Unexpected model inputs")
        if self.session.get_outputs()[0].shape[-1] != DIMENSIONS:
            raise ValueError("Unexpected model output shape")

    def encode(self, texts, query=False):
        if not isinstance(texts, list) or len(texts)>48 or any(
            not isinstance(t, str) or not t or len(t.encode())>4096 or "\0" in t for t in texts
        ) or not isinstance(query, bool):
            raise ValueError("Invalid local embedding request")
        if not texts:
            return []
        out = [None] * len(texts)
        np = self.np
        # Bound padded batch activations. Query instruction is used only
        # for retrieval requests, not indexed passages.
        encoded = self.tokenizer.encode_batch([PREFIX+t if query else t for t in texts])
        lengths = [len(e.ids) for e in encoded]
        for indices in batch_plan(lengths):
            batch = [encoded[i] for i in indices]
            width = max(lengths[i] for i in indices)
            data = {name: np.zeros((len(batch), width), dtype=np.int64)
                    for name in ("input_ids", "attention_mask", "token_type_ids")}
            for row, entry in enumerate(batch):
                n = len(entry.ids)
                data["input_ids"][row, :n] = entry.ids
                data["attention_mask"][row, :n] = entry.attention_mask
                data["token_type_ids"][row, :n] = entry.type_ids
            vectors = self.session.run(["last_hidden_state"], data)[0][:,0,:]
            norms = np.linalg.norm(vectors, axis=1, keepdims=True)
            if vectors.shape != (len(batch), DIMENSIONS) or not np.isfinite(vectors).all() or (norms<1e-12).any():
                raise ValueError("Invalid local embedding output")
            for index, vector in zip(indices, (vectors/norms).tolist()):
                out[index] = vector
        return out

def main():
    model = Embedder(Path(sys.argv[1]))
    while True:
        line = sys.stdin.buffer.readline(256*1024+1)
        if not line:
            return
        if len(line)>256*1024 or not line.endswith(b"\n"):
            raise ValueError("Oversized or incomplete request")
        request = json.loads(line)
        if not isinstance(request, dict) or set(request)-{"texts","query"}:
            raise ValueError("Invalid request fields")
        vectors = model.encode(request["texts"], request.get("query", False))
        print(json.dumps({"revision": REVISION, "dimensions": DIMENSIONS, "vectors": vectors},
                         allow_nan=False, separators=(",",":")), flush=True)

if __name__ == "__main__":
    try:
        main()
    except Exception:
        # Do not echo model input or environment paths.
        sys.exit("Local BGE embedding failed")
