#!/usr/bin/env python3
"""A stdio MCP server with one tool, for the MCP demo tape.

Speaks newline-delimited JSON-RPC: answers initialize, tools/list and
tools/call (a search over a fixed list of notes), empty lists for prompts
and resources, "method not found" for anything else, and a parse error for
a line that is not a JSON object.
"""

import json
import sys

NOTES = [
    "Release checklist: tests, changelog, tag, publish.",
    "Sync conflicts are kept as <note>.conflict.md.",
    "Export skips notes tagged private unless --all is given.",
]

TOOL = {
    "name": "search_notes",
    "description": "Search the user's notes for a word.",
    "inputSchema": {
        "type": "object",
        "properties": {"query": {"type": "string", "description": "The word to look for"}},
        "required": ["query"],
    },
}


def result(request):
    method = request.get("method")
    params = request.get("params") or {}
    if method == "initialize":
        return {
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "notes", "version": "0.1.0"},
        }
    if method == "tools/list":
        return {"tools": [TOOL]}
    if method == "tools/call":
        args = params.get("arguments")
        query = str(args.get("query", "")).lower() if isinstance(args, dict) else ""
        hits = [note for note in NOTES if query in note.lower()] or ["No notes match."]
        return {"content": [{"type": "text", "text": "\n".join(hits)}]}
    if method == "prompts/list":
        return {"prompts": []}
    if method == "resources/list":
        return {"resources": []}
    if method == "ping":
        return {}
    return None


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            request = None
        if not isinstance(request, dict):
            response = {
                "jsonrpc": "2.0",
                "id": None,
                "error": {"code": -32700, "message": "parse error"},
            }
            sys.stdout.write(json.dumps(response) + "\n")
            sys.stdout.flush()
            continue
        if "id" not in request:
            continue
        answer = result(request)
        if answer is None:
            response = {
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32601, "message": "method not found"},
            }
        else:
            response = {"jsonrpc": "2.0", "id": request["id"], "result": answer}
        sys.stdout.write(json.dumps(response) + "\n")
        sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
