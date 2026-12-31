#!/usr/bin/env python3
"""A scripted OpenAI-compatible chat endpoint for recording the TUI demos.

Serves POST .../chat/completions, streamed (SSE) when the request asks for
it and as one JSON message otherwise, POST .../embeddings and GET
.../models. The wire format follows the test fake in tests/common/fake_llm.rs.
An embedding is a hashed bag of words, so the same text always gets the same
vector and texts that share words land close together.

Replies come from a scenario file:

    {
      "model": "demo-model",
      "replies": [
        {"match": "fizzbuzz", "text": "Here is ..."},
        {"match": "run the tests", "tool_calls": [{"name": "run_tests", "arguments": {}}]},
        {"match_tool": "passed", "text": "All green.", "delay_ms": 500}
      ]
    }

A request is answered with the first unused reply whose `match` is a
substring of the last user message or whose `match_tool` is a substring of
the last tool result, whichever the request ends with. With no such reply
the first unused reply without either key is taken, in file order. A reply
with "repeat": true stays available after use. `delay_ms` holds the answer
back before the first byte, and `pace_ms` (default 20) spaces the word-sized
chunks of a streamed text reply.

A reply with a `capture` regex fits only a request where the regex is found
in the text of some message, and `{captured}` in its tool-call arguments is
replaced with what the regex matched. That lets a scripted tool call pass on
a value the run made up, such as the handle of a steer.

The log gets a `request` and a `reply` line per chat request. A request no
reply fits is answered with a fixed fallback text and logged as
`reply <FALLBACK>`, and on SIGTERM every reply that was never used is logged
as an `unused` line, followed by a final `done` line; record.sh fails the tape
on a fallback, an `unused` line or a missing `done`.

record.sh adds the scenario's optional "config" string (YAML) to the demo
config.yaml, where its top-level keys replace the same keys of the shared
config; this server ignores it, and any other top-level key, such as a
"note" explaining the scenario.

It listens on 127.0.0.1 unless --host names another address; record.sh
passes 0.0.0.0 when a worker box must reach it as host.docker.internal.

Usage: mock_llm.py --scenario <file> --port-file <file> [--log <file>] [--host <addr>]
"""

import argparse
import hashlib
import itertools
import json
import math
import os
import re
import signal
import socketserver
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Handler threads share the log, and record.sh greps it line by line, so a
# line must never be split by another thread's write.
LOG_LOCK = threading.Lock()

DEFAULT_PACE_MS = 20
FALLBACK_TEXT = "mock llm: no reply scripted"
EMBEDDING_DIMENSIONS = 64


class Scenario:
    def __init__(self, path):
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
        self.model = data.get("model", "demo-model")
        self.replies = data.get("replies", [])
        self.used = [False] * len(self.replies)
        self.lock = threading.Lock()
        self.call_ids = itertools.count(1)

    def pick(self, messages):
        last = messages[-1] if messages else {}
        role = last.get("role")
        text = content_text(last.get("content"))
        if role != "tool":
            text = content_text(last_with_role(messages, "user").get("content"))
        key = "match_tool" if role == "tool" else "match"
        everything = "\n".join(content_text(message.get("content")) for message in messages)
        with self.lock:
            for i, reply in enumerate(self.replies):
                if self.available(i) and key in reply and reply[key] in text:
                    captured = self.captured(reply, everything)
                    if captured is not None:
                        return self.take(i), captured
            for i, reply in enumerate(self.replies):
                if self.available(i) and "match" not in reply and "match_tool" not in reply:
                    captured = self.captured(reply, everything)
                    if captured is not None:
                        return self.take(i), captured
        return None, None

    @staticmethod
    def captured(reply, text):
        """What the reply's `capture` regex matched in `text`, "" without one, None when it finds nothing."""
        if "capture" not in reply:
            return ""
        found = re.search(reply["capture"], text)
        return found.group(0) if found else None

    def available(self, i):
        return not self.used[i] or self.replies[i].get("repeat")

    def take(self, i):
        reply = self.replies[i]
        self.used[i] = True
        return reply

    def unused(self):
        with self.lock:
            return [reply for reply, used in zip(self.replies, self.used) if not used]

    def tool_calls(self, reply, captured=""):
        calls = []
        for call in reply.get("tool_calls", []):
            arguments = call.get("arguments", {})
            if not isinstance(arguments, str):
                arguments = json.dumps(arguments)
            # The arguments are JSON, so the value goes in escaped as a JSON string's insides.
            arguments = arguments.replace("{captured}", json.dumps(captured)[1:-1])
            with self.lock:
                call_id = f"call_{next(self.call_ids)}"
            calls.append(
                {
                    "id": call_id,
                    "type": "function",
                    "function": {"name": call["name"], "arguments": arguments},
                }
            )
        return calls


def last_with_role(messages, role):
    for message in reversed(messages):
        if message.get("role") == role:
            return message
    return {}


def content_text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "".join(part.get("text", "") for part in content if isinstance(part, dict))
    return ""


def word_chunks(text):
    return re.findall(r"\s*\S+|\s+", text)


def embed(text):
    vector = [0.0] * EMBEDDING_DIMENSIONS
    for word in re.findall(r"[a-z0-9]+", text.lower()):
        digest = hashlib.sha256(word.encode()).digest()
        vector[digest[0] % EMBEDDING_DIMENSIONS] += 1.0 if digest[1] % 2 else -1.0
    norm = math.sqrt(sum(v * v for v in vector)) or 1.0
    return [v / norm for v in vector]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    scenario = None
    log_file = None

    @classmethod
    def write_log(cls, text):
        if cls.log_file:
            with LOG_LOCK:
                cls.log_file.write(text)
                cls.log_file.flush()

    def log_message(self, format, *args):
        self.write_log("%s\n" % (format % args))

    def log_body(self, body, reply):
        if self.log_file:
            messages = body.get("messages") or [{}]
            last = messages[-1]
            asked = "%s: %s" % (last.get("role"), content_text(last.get("content"))[:200])
            if reply is None:
                summary = "<FALLBACK>"
            else:
                summary = json.dumps({k: v for k, v in reply.items() if k != "text"})
            self.write_log("request %s\nreply %s\n" % (json.dumps(asked), summary))

    def do_GET(self):
        if not self.path.rstrip("/").endswith("/models"):
            self.send_plain(404, "not found")
            return
        body = {
            "object": "list",
            "data": [{"id": self.scenario.model, "object": "model", "owned_by": "demo"}],
        }
        self.send_json(body)

    def do_POST(self):
        embeddings = self.path.endswith("/embeddings")
        if not embeddings and not self.path.endswith("/chat/completions"):
            self.send_plain(404, "not found")
            return
        length = int(self.headers.get("Content-Length", "0"))
        try:
            body = json.loads(self.rfile.read(length) or b"{}")
        except json.JSONDecodeError as err:
            self.send_plain(400, f"body is not JSON: {err}")
            return
        if embeddings:
            self.send_embeddings(body)
            return
        reply, captured = self.scenario.pick(body.get("messages", []))
        self.log_body(body, reply)
        if reply is None:
            reply = {"text": FALLBACK_TEXT}
        time.sleep(reply.get("delay_ms", 0) / 1000)
        calls = self.scenario.tool_calls(reply, captured or "")
        if body.get("stream") is True:
            self.send_stream(reply, calls)
        else:
            self.send_message(reply, calls)

    def send_embeddings(self, body):
        texts = body.get("input", [])
        if isinstance(texts, str):
            texts = [texts]
        self.log_message("embeddings for %d texts", len(texts))
        self.send_json(
            {
                "object": "list",
                "model": body.get("model", ""),
                "data": [
                    {"object": "embedding", "index": i, "embedding": embed(text)}
                    for i, text in enumerate(texts)
                ],
            }
        )

    def send_message(self, reply, calls):
        if calls:
            message = {"role": "assistant", "content": None, "tool_calls": calls}
            finish_reason = "tool_calls"
        else:
            message = {"role": "assistant", "content": reply.get("text", "")}
            finish_reason = "stop"
        self.send_json(
            {
                "id": "demo",
                "object": "chat.completion",
                "model": self.scenario.model,
                "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
            }
        )

    def send_stream(self, reply, calls):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        if calls:
            deltas = [{"tool_calls": [dict(call, index=i)]} for i, call in enumerate(calls)]
            finish_reason = "tool_calls"
        else:
            deltas = [{"content": chunk} for chunk in word_chunks(reply.get("text", ""))]
            finish_reason = "stop"
        pace = reply.get("pace_ms", DEFAULT_PACE_MS) / 1000
        try:
            for delta in deltas:
                self.write_frame({"choices": [{"index": 0, "delta": delta}]})
                time.sleep(pace)
            self.write_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}]})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def write_frame(self, frame):
        self.wfile.write(f"data: {json.dumps(frame)}\n\n".encode())
        self.wfile.flush()

    def send_json(self, body):
        payload = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        self.wfile.write(payload)

    def send_plain(self, status, text):
        payload = text.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        self.wfile.write(payload)


class LoopbackServer(ThreadingHTTPServer):
    """ThreadingHTTPServer without the reverse lookup HTTPServer.server_bind
    does for its server_name, which no handler here reads. On macOS that
    lookup of 127.0.0.1 can stall for seconds, past record.sh's wait for the
    port file."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--scenario", required=True)
    parser.add_argument("--port-file", required=True)
    parser.add_argument("--log")
    parser.add_argument("--host", default="127.0.0.1")
    args = parser.parse_args()

    Handler.scenario = Scenario(args.scenario)
    if args.log:
        Handler.log_file = open(args.log, "a", buffering=1, encoding="utf-8")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    server = LoopbackServer((args.host, 0), Handler)
    server.daemon_threads = True
    with open(args.port_file + ".part", "w", encoding="utf-8") as f:
        f.write(str(server.server_address[1]))
    # record.sh polls for the port file, so it must appear complete.
    os.replace(args.port_file + ".part", args.port_file)
    try:
        server.serve_forever()
    except (KeyboardInterrupt, SystemExit):
        pass
    if Handler.log_file:
        unused = [
            "unused %s\n" % json.dumps({k: v for k, v in reply.items() if k != "text"})
            for reply in Handler.scenario.unused()
        ]
        # Without this line record.sh treats the log as cut short.
        Handler.write_log("".join(unused) + "done\n")
        Handler.log_file.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
