#!/usr/bin/env python3
"""End-to-end check of a running node-terminal, standard library only.

    smoke.py HOST PORT TOKEN [--version V] [--fingerprint AB:CD:..]

Connects over wss:// like a browser tab would, logs in with TOKEN, opens a
shell, has it compute something, reads the answer back from the terminal
output, exits it, and checks that a wrong token is refused. With
--fingerprint, the certificate the node serves must be the one it printed.
"""

import argparse
import base64
import hashlib
import json
import os
import socket
import ssl
import struct
import sys
import time

TIMEOUT = 20


def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)


class WebSocket:
    def __init__(self, host, port):
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE  # self-signed; checked by fingerprint instead
        raw = socket.create_connection((host, port), timeout=TIMEOUT)
        self.sock = ctx.wrap_socket(raw, server_hostname=host)
        der = self.sock.getpeercert(binary_form=True)
        self.fingerprint = ":".join(f"{b:02X}" for b in hashlib.sha256(der).digest())
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall(
            (
                f"GET /ws HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\n"
                f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                "Sec-WebSocket-Version: 13\r\n\r\n"
            ).encode()
        )
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = self.sock.recv(1)
            if not chunk:
                raise EOFError("connection closed during the WebSocket handshake")
            head += chunk
        status = head.split(b"\r\n", 1)[0].decode(errors="replace")
        if " 101 " not in status + " ":
            fail(f"WebSocket upgrade refused: {status}")
        self.buf = b""

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def send(self, opcode, payload):
        header = bytes([0x80 | opcode])
        n = len(payload)
        if n < 126:
            header += bytes([0x80 | n])
        elif n < 65536:
            header += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            header += bytes([0x80 | 127]) + struct.pack(">Q", n)
        mask = os.urandom(4)
        body = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(header + mask + body)

    def send_json(self, msg):
        self.send(1, json.dumps(msg).encode())

    def recv(self):
        """Returns (opcode, payload) of the next whole message; answers pings."""
        data, first_op = b"", None
        while True:
            b0, b1 = self._read(2)
            op, n = b0 & 0x0F, b1 & 0x7F
            if n == 126:
                n = struct.unpack(">H", self._read(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", self._read(8))[0]
            payload = self._read(n)
            if op == 9:
                self.send(10, payload)
                continue
            if op == 10:
                continue
            if op == 8:
                return 8, payload
            if first_op is None:
                first_op = op
            data += payload
            if b0 & 0x80:
                return first_op, data


def expect_json(ws, kind, deadline):
    while time.time() < deadline:
        try:
            op, payload = ws.recv()
        except EOFError:
            fail(f"connection closed while waiting for {kind!r}")
        if op == 8:
            reason = payload[2:].decode(errors="replace")
            fail(f"node closed the connection while waiting for {kind!r}: {reason}")
        if op == 1:
            msg = json.loads(payload)
            if msg.get("type") == kind:
                return msg
            if msg.get("type") == "error":
                fail(f"node error while waiting for {kind!r}: {msg.get('message')}")
    fail(f"timed out waiting for {kind!r}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("host")
    ap.add_argument("port", type=int)
    ap.add_argument("token")
    ap.add_argument("--version", help="the version the node must report")
    ap.add_argument("--fingerprint", help="SHA-256 the served certificate must have")
    args = ap.parse_args()
    deadline = time.time() + TIMEOUT

    # The node (or docker's port forward) may not be listening quite yet.
    while True:
        try:
            ws = WebSocket(args.host, args.port)
            break
        except (OSError, EOFError) as e:
            if time.time() > deadline:
                fail(f"cannot connect to {args.host}:{args.port}: {e}")
            time.sleep(0.5)
    if args.fingerprint and ws.fingerprint != args.fingerprint.upper():
        fail(f"served certificate {ws.fingerprint} is not the logged {args.fingerprint}")
    print(f"ok: TLS, certificate {ws.fingerprint[:23]}...")

    ws.send_json({"type": "auth", "token": args.token})
    hello = expect_json(ws, "hello", deadline)
    if args.version and hello.get("version") != args.version:
        fail(f"node reports version {hello.get('version')!r}, expected {args.version!r}")
    print(f"ok: logged in to node {hello.get('node')!r} as {hello.get('user')!r}, version {hello.get('version')}")

    ws.send_json({"type": "open", "cols": 100, "rows": 30})
    ready = expect_json(ws, "ready", deadline)
    print(f"ok: shell {ready.get('shell')!r} started (session {ready.get('session')})")

    # The shell computes the number, so seeing it proves a real shell ran it.
    ws.send(2, b"echo smoke-$((6 * 7))-done\r")
    out = b""
    while b"smoke-42-done" not in out:
        if time.time() > deadline:
            fail(f"no answer from the shell; got {out[-300:]!r}")
        op, payload = ws.recv()
        if op == 2:
            out += payload
        elif op == 8:
            fail("node closed the connection before the shell answered")
    print("ok: the shell ran a command and its output came back")

    ws.send(2, b"exit\r")
    done = expect_json(ws, "exit", deadline)
    if done.get("code") != 0:
        fail(f"shell exited with {done}")
    print("ok: shell exited cleanly")

    bad = WebSocket(args.host, args.port)
    bad.send_json({"type": "auth", "token": "wrong-" + args.token})
    try:
        while True:
            op, payload = bad.recv()
            if op == 8:
                break
            if op == 1 and json.loads(payload).get("type") == "hello":
                fail("a wrong token was accepted")
    except EOFError:
        pass
    print("ok: a wrong token is refused")


if __name__ == "__main__":
    main()
