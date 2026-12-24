#!/usr/bin/env python3
"""Stands in for a language model, to test Yawl without one.

Speaks the protocol of OpenAI on standard input and output, for one connection, as QEMU's
`guestfwd` starts it. It asks for the tools in STEPS, one after the other, and then answers
with everything that came back from them.
"""

import json
import sys

STEPS = [
    ("write_file", {
        "path": "/tmp/agent/hello.rs",
        "content": 'fn main() {\n    println!("hello from an agent");\n}\n',
    }),
    ("shell", {"command": "cd /tmp/agent && rustc --edition 2024 hello.rs && ./hello"}),
    ("edit_file", {"path": "/tmp/agent/hello.rs", "old_string": "hello", "new_string": "goodbye"}),
    ("read_file", {"path": "/tmp/agent/hello.rs"}),
    ("shell", {"command": "rg -c goodbye /tmp/agent/hello.rs; echo to-stderr >&2; exit 3"}),
]


def answer(status, kind, body):
    head = f"HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {len(body)}\r\n\r\n"
    sys.stdout.buffer.write(head.encode() + body)
    sys.stdout.buffer.flush()


def event(delta, end=None):
    choice = {"index": 0, "delta": delta, "finish_reason": end}
    data = {"id": "x", "object": "chat.completion.chunk", "model": "test", "choices": [choice]}
    return f"data: {json.dumps(data)}\n\n"


def reply(request):
    results = [entry["content"] for entry in request["messages"] if entry["role"] == "tool"]
    if len(results) < len(STEPS):
        name, arguments = STEPS[len(results)]
        call = {
            "index": 0,
            "id": f"call-{len(results)}",
            "type": "function",
            "function": {"name": name, "arguments": json.dumps(arguments)},
        }
        events = event({"role": "assistant", "tool_calls": [call]}) + event({}, "tool_calls")
    else:
        texts = [text if isinstance(text, str) else json.dumps(text) for text in results]
        events = event({"role": "assistant", "content": "\n".join(texts)}) + event({}, "stop")
    return (events + "data: [DONE]\n\n").encode()


def main():
    while line := sys.stdin.buffer.readline():
        method = line.split()[0] if line.strip() else b""
        size = 0
        while (header := sys.stdin.buffer.readline().strip()):
            name, _, value = header.partition(b":")
            if name.lower() == b"content-length":
                size = int(value)
        body = sys.stdin.buffer.read(size)
        if method == b"POST":
            answer("200 OK", "text/event-stream", reply(json.loads(body)))
        elif method:
            models = {"object": "list", "data": [{"id": "test", "object": "model"}]}
            answer("200 OK", "application/json", json.dumps(models).encode())


main()
