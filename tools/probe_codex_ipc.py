#!/usr/bin/env python3
"""Probe the Codex IDE-context socket.

Codex's CLI asks the IDE for context over a Unix socket at a fixed path,
framed as a little-endian u32 length followed by JSON. This script stands in
for the CLI so we can see whether anything is answering, and what it says.

Run it from a normal shell (sandboxes block Unix socket connects).
"""

import json
import os
import socket
import struct
import subprocess
import sys
import uuid

SOCKET = os.path.expanduser(
    os.environ.get("CODEX_HOME", "~/.codex") + "/ipc/ipc.sock"
)


def who_owns_it() -> None:
    print(f"--- socket: {SOCKET}")
    if not os.path.exists(SOCKET):
        print("    does not exist — nothing has ever bound it")
        return
    print(f"    mode {oct(os.stat(SOCKET).st_mode)[-4:]}")
    try:
        out = subprocess.run(
            ["lsof", "-nP", SOCKET], capture_output=True, text=True, timeout=10
        ).stdout.strip()
        print(out or "    lsof found no holder — the file is a leftover")
    except Exception as e:  # lsof missing or refused
        print(f"    lsof unavailable: {e}")


def request_context() -> None:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(5)
    try:
        sock.connect(SOCKET)
    except OSError as e:
        print(f"--- connect failed: {e}")
        print("    nothing is listening, so the path is free for us to bind")
        return

    print("--- connected; something is listening")
    payload = json.dumps(
        {
            "type": "request",
            "requestId": str(uuid.uuid4()),
            "sourceClientId": "probe",
            "version": 0,
            "method": "ide-context",
            "params": {"workspaceRoot": os.getcwd()},
        }
    ).encode()
    sock.sendall(struct.pack("<I", len(payload)) + payload)

    try:
        head = sock.recv(4)
    except OSError as e:
        print(f"    no reply: {e}")
        return
    if len(head) < 4:
        print(f"    peer closed without replying (got {len(head)} bytes)")
        return

    length = struct.unpack("<I", head)[0]
    body = b""
    while len(body) < length:
        chunk = sock.recv(length - len(body))
        if not chunk:
            break
        body += chunk
    print(f"    reply ({len(body)} bytes):")
    try:
        print(json.dumps(json.loads(body), indent=2, ensure_ascii=False)[:2000])
    except ValueError:
        print(body[:2000])
    sock.close()


if __name__ == "__main__":
    who_owns_it()
    request_context()
    sys.exit(0)
