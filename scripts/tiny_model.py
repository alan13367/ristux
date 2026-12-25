"""Makes a file with a tiny language model of random numbers, to test the engine without a real one.

It has the shape of a Qwen3, and its answers make no sense, but are always the same.
"""

import random
import struct

EMBEDDING, HEADS, KEY_HEADS, HEAD, FEED, LAYERS, CONTEXT = 32, 4, 2, 8, 48, 2, 256
UINT32, INT32, FLOAT32, BOOL, STRING, ARRAY = 4, 5, 6, 7, 8, 9


def text(value):
    data = value.encode()
    return struct.pack("<Q", len(data)) + data


def tokens():
    """All bytes as GPT-2 writes them, two pairs, and the marks around messages."""
    usual = [*range(33, 127), *range(161, 173), *range(174, 256)]
    others = [byte for byte in range(256) if byte not in usual]
    names = {byte: chr(byte) for byte in usual} | {byte: chr(256 + i) for i, byte in enumerate(others)}
    return [names[byte] for byte in range(256)] + ["ab", "abc", "<|im_start|>", "<|im_end|>"]


def make(name="tiny"):
    words = tokens()
    numbers = random.Random(1)

    def strings(values):
        return ARRAY, struct.pack("<IQ", STRING, len(values)) + b"".join(map(text, values))

    kinds = [1] * 258 + [3] * 2
    settings = {
        "general.architecture": (STRING, text("qwen3")),
        "general.name": (STRING, text(name)),
        "qwen3.attention.layer_norm_rms_epsilon": (FLOAT32, struct.pack("<f", 1e-6)),
        "qwen3.rope.freq_base": (FLOAT32, struct.pack("<f", 10000)),
        "tokenizer.ggml.model": (STRING, text("gpt2")),
        "tokenizer.ggml.pre": (STRING, text("qwen2")),
        "tokenizer.ggml.tokens": strings(words),
        "tokenizer.ggml.token_type": (ARRAY, struct.pack(f"<IQ{len(kinds)}i", INT32, len(kinds), *kinds)),
        "tokenizer.ggml.merges": strings(["a b", "ab c"]),
        "tokenizer.ggml.eos_token_id": (UINT32, struct.pack("<I", 259)),
        "tokenizer.ggml.add_bos_token": (BOOL, b"\0"),
        "tokenizer.chat_template": (STRING, text("<|im_start|>{{ messages }}<|im_end|>")),
    }
    for key, value in {
        "block_count": LAYERS,
        "context_length": CONTEXT,
        "embedding_length": EMBEDDING,
        "feed_forward_length": FEED,
        "attention.head_count": HEADS,
        "attention.head_count_kv": KEY_HEADS,
        "attention.key_length": HEAD,
        "attention.value_length": HEAD,
    }.items():
        settings[f"qwen3.{key}"] = (UINT32, struct.pack("<I", value))

    parts = {"token_embd.weight": [EMBEDDING, len(words)], "output_norm.weight": [EMBEDDING]}
    for layer in range(LAYERS):
        for key, shape in {
            "attn_norm": [EMBEDDING],
            "attn_q": [EMBEDDING, HEADS * HEAD],
            "attn_k": [EMBEDDING, KEY_HEADS * HEAD],
            "attn_v": [EMBEDDING, KEY_HEADS * HEAD],
            "attn_output": [HEADS * HEAD, EMBEDDING],
            "attn_q_norm": [HEAD],
            "attn_k_norm": [HEAD],
            "ffn_norm": [EMBEDDING],
            "ffn_gate": [EMBEDDING, FEED],
            "ffn_up": [EMBEDDING, FEED],
            "ffn_down": [FEED, EMBEDDING],
        }.items():
            parts[f"blk.{layer}.{key}.weight"] = shape

    head = b"GGUF" + struct.pack("<IQQ", 3, len(parts), len(settings))
    for key, (kind, value) in settings.items():
        head += text(key) + struct.pack("<I", kind) + value
    data = b""
    for key, shape in parts.items():
        head += text(key) + struct.pack(f"<I{len(shape)}QIQ", len(shape), *shape, 0, len(data))
        count = shape[0] * (shape[1] if len(shape) > 1 else 1)
        middle, width = (1, 0.1) if len(shape) == 1 else (0, shape[0] ** -0.5)
        values = [middle + width * numbers.uniform(-1, 1) for _ in range(count)]
        data += struct.pack(f"<{count}f", *values)
        data += bytes(-len(data) % 32)
    return head + bytes(-len(head) % 32) + data
