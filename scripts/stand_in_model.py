#!/usr/bin/env python3
"""Stands in for a language model, to test Yawl without one.

Speaks the protocol of OpenAI on standard input and output, for one connection, as QEMU's
`guestfwd` starts it. It asks for the tools in STEPS, one after the other, and then answers
with everything that came back from them.

Without a stream, it answers with what the request had, to test the model service. Below
`/strict`, it only accepts one key, and repeats a wrong one, as some providers do. `/tiny.gguf`
is a file with a model.
"""

import json
import pathlib
import sys

KEY = "Bearer the-secret-key"

STEPS = [
    ("write_file", {
        "path": "/tmp/agent/hello.rs",
        "content": 'fn main() {\n    println!("hello from an agent");\n}\n',
    }),
    ("shell", {"command": "cd /tmp/agent && rustc --edition 2024 hello.rs && ./hello"}),
    ("edit_file", {"path": "/tmp/agent/hello.rs", "old_string": "hello", "new_string": "goodbye"}),
    ("read_file", {"path": "/tmp/agent/hello.rs"}),
    ("shell", {"command": "rg -c goodbye /tmp/agent/hello.rs; echo to-stderr >&2; exit 3"}),
    # The commands are in a sandbox, always in the same one.
    ("shell", {"command": "cat ~/.yawl/config.json; echo stays > ~/mine; sleep 500 > /dev/null 2>&1 & exit 0"}),
    ("shell", {"command": "cat ~/mine; echo left-$(pgrep -c -f 'sleep 50[0]')"}),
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


def next_step(text):
    """What `screen do` gets, for the task to multiply with the calculator."""
    def number(thing):
        lines = [line.split() for line in text.split("The screen now")[1].splitlines() if thing in line]
        return int(lines[0][0].strip("[]")) if lines else None
    done = text.split("Steps so far:")[1].split("The screen now")[0]
    if 'button "7"' not in text:
        return {"why": "I need it", "do": "open", "name": "calculator"}
    if '"42"' in text:
        return {"why": "it is there", "do": "done", "text": "It is 42."}
    if 'button \\"7' not in done:
        return {"why": "the first number", "do": "click", "on": number('button "7"')}
    if "no thing with the number" not in done:
        return {"why": "a mistake", "do": "click", "on": 9999}
    return {"why": "the rest", "do": "type", "text": "*6\n"}


def describe(request, key):
    last = request["messages"][-1]["content"]
    if last.startswith("Task: "):
        content = "<think>Hm {</think>```json\n" + json.dumps(next_step(last)) + "\n```"
        message = {"role": "assistant", "content": content}
        return json.dumps({"choices": [{"index": 0, "message": message}]}).encode()
    usage = {"prompt_tokens": 100, "completion_tokens": 20}
    content = f"{request['model']} heard: {last} (with {'the' if key == KEY else 'no'} key)"
    message = {"role": "assistant", "content": content}
    return json.dumps({"choices": [{"index": 0, "message": message}], "usage": usage}).encode()


def main():
    while line := sys.stdin.buffer.readline():
        method = line.split()[0] if line.strip() else b""
        path = line.split()[1] if line.strip() else b""
        size = 0
        key = ""
        while (header := sys.stdin.buffer.readline().strip()):
            name, _, value = header.partition(b":")
            if name.lower() == b"content-length":
                size = int(value)
            if name.lower() == b"authorization":
                key = value.decode().strip()
        body = sys.stdin.buffer.read(size)
        if path.startswith(b"/strict") and key != KEY:
            message = {"error": {"message": f"wrong key: {key}"}}
            answer("401 Unauthorized", "application/json", json.dumps(message).encode())
        elif method == b"POST" and not json.loads(body).get("stream"):
            answer("200 OK", "application/json", describe(json.loads(body), key))
        elif method == b"POST":
            answer("200 OK", "text/event-stream", reply(json.loads(body)))
        elif path == b"/tiny.gguf":
            sys.path.insert(0, str(pathlib.Path(__file__).parent))
            import tiny_model
            answer("200 OK", "application/octet-stream", tiny_model.make())
        elif method:
            models = {"object": "list", "data": [{"id": name, "object": "model"} for name in ("test", "other")]}
            answer("200 OK", "application/json", json.dumps(models).encode())


main()
