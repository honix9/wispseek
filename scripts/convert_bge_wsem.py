#!/usr/bin/env python3
"""Convert BAAI/bge-small-zh-v1.5 (safetensors + vocab.txt) to compact WSEM v2 per-row int8 format."""

import hashlib
import json
import os
import struct
import sys
import numpy as np


def load_safetensors(path: str) -> dict[str, np.ndarray]:
    with open(path, "rb") as f:
        header_len = struct.unpack("<Q", f.read(8))[0]
        header = json.loads(f.read(header_len).decode("utf-8"))
        base = 8 + header_len
        tensors = {}
        for k, meta in header.items():
            if k == "__metadata__":
                continue
            dtype_str = meta["dtype"]
            shape = meta["shape"]
            start, end = meta["data_offsets"]
            f.seek(base + start)
            raw = f.read(end - start)
            if dtype_str == "F32":
                arr = np.frombuffer(raw, dtype="<f4").reshape(shape).copy()
            elif dtype_str == "F16":
                arr = np.frombuffer(raw, dtype="<f2").reshape(shape).astype(np.float32)
            elif dtype_str == "I64":
                arr = np.frombuffer(raw, dtype="<i8").reshape(shape).copy()
            else:
                raise ValueError(f"Unsupported dtype {dtype_str} for {k}")
            tensors[k] = arr
        return tensors


def write_qmat_i8(out, mat: np.ndarray):
    assert mat.ndim == 2, f"expected 2D matrix, got {mat.shape}"
    max_abs = np.max(np.abs(mat), axis=1)
    scales = np.maximum(max_abs / 127.0, 1e-8).astype("<f4")
    q = np.clip(np.rint(mat / scales[:, None]), -127, 127).astype(np.int8)
    out.write(scales.tobytes())
    out.write(q.tobytes())


def write_f32(out, arr: np.ndarray):
    out.write(arr.astype("<f4").tobytes())


def convert(src_dir: str, out_path: str):
    st_path = os.path.join(src_dir, "model.safetensors")
    vocab_path = os.path.join(src_dir, "vocab.txt")
    tensors = load_safetensors(st_path)

    with open(vocab_path, "r", encoding="utf-8") as vf:
        vocab_lines = [line.rstrip("\r\n") for line in vf]

    word_emb = tensors["embeddings.word_embeddings.weight"]
    pos_emb = tensors["embeddings.position_embeddings.weight"]
    tok_type_0 = tensors["embeddings.token_type_embeddings.weight"][0]
    vocab_size, hidden_size = word_emb.shape
    max_pos = pos_emb.shape[0]
    assert len(vocab_lines) == vocab_size, f"vocab len {len(vocab_lines)} != {vocab_size}"

    # Detect layers
    num_layers = 0
    while f"encoder.layer.{num_layers}.attention.self.query.weight" in tensors:
        num_layers += 1
    inter_size = tensors["encoder.layer.0.intermediate.dense.weight"].shape[0]
    num_heads = hidden_size // 64

    cls_id = vocab_lines.index("[CLS]")
    sep_id = vocab_lines.index("[SEP]")
    unk_id = vocab_lines.index("[UNK]")

    vocab_blob = "\n".join(vocab_lines).encode("utf-8")

    os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
    with open(out_path, "wb") as out:
        out.write(b"WSEM")
        out.write(
            struct.pack(
                "<HHHHHHIIII",
                2,  # version = 2 (int8 BERT encoder)
                hidden_size,
                num_layers,
                num_heads,
                inter_size,
                max_pos,
                vocab_size,
                cls_id,
                sep_id,
                unk_id,
            )
        )
        out.write(struct.pack("<I", len(vocab_blob)))
        out.write(vocab_blob)

        write_qmat_i8(out, word_emb)
        write_qmat_i8(out, pos_emb)
        write_f32(out, tok_type_0)
        write_f32(out, tensors["embeddings.LayerNorm.weight"])
        write_f32(out, tensors["embeddings.LayerNorm.bias"])

        for layer in range(num_layers):
            p = f"encoder.layer.{layer}"
            for name in [
                "attention.self.query",
                "attention.self.key",
                "attention.self.value",
                "attention.output.dense",
            ]:
                write_qmat_i8(out, tensors[f"{p}.{name}.weight"])
                write_f32(out, tensors[f"{p}.{name}.bias"])
            write_f32(out, tensors[f"{p}.attention.output.LayerNorm.weight"])
            write_f32(out, tensors[f"{p}.attention.output.LayerNorm.bias"])
            write_qmat_i8(out, tensors[f"{p}.intermediate.dense.weight"])
            write_f32(out, tensors[f"{p}.intermediate.dense.bias"])
            write_qmat_i8(out, tensors[f"{p}.output.dense.weight"])
            write_f32(out, tensors[f"{p}.output.dense.bias"])
            write_f32(out, tensors[f"{p}.output.LayerNorm.weight"])
            write_f32(out, tensors[f"{p}.output.LayerNorm.bias"])

    size = os.path.getsize(out_path)
    sha256 = hashlib.sha256(open(out_path, "rb").read()).hexdigest()
    print(
        f"Wrote {out_path}: {size:,} bytes ({size / (1024 * 1024):.2f} MiB), "
        f"layers={num_layers}, hidden={hidden_size}, heads={num_heads}, inter={inter_size}, "
        f"vocab={vocab_size}, sha256={sha256}"
    )


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print("Usage: convert_bge_wsem.py <src_dir> <out_wsem_path>")
        sys.exit(1)
    convert(sys.argv[1], sys.argv[2])
