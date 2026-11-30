#!/usr/bin/env python3
"""Exercise the installed transport against a local real HTTP/1.1 server."""

from __future__ import annotations

import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    seen: list[tuple[str, str, bytes, str, str]] = []

    def respond(self, status: int, body: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self) -> None:  # noqa: N802 - stdlib handler API
        self.seen.append(("GET", self.path, b"", self.headers.get("Accept", ""), ""))
        if self.path == "/health":
            self.respond(200, b'{"ok":true}')
        elif self.path == "/large":
            self.respond(200, b"x" * 128)
        elif self.path == "/slow":
            time.sleep(0.6)
            self.respond(200, b'{"ok":true}')
        else:
            self.respond(404, b"not found")

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler API
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.seen.append(("POST", self.path, body, self.headers.get("Accept", ""),
                          self.headers.get("Content-Type", "")))
        self.respond(201, b"{}")

    def log_message(self, _format: str, *_args: object) -> None:
        pass


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: curl_transport_e2e.py <smoke-binary>")
    Handler.seen = []
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        subprocess.run([sys.argv[1], f"http://127.0.0.1:{server.server_port}"],
                       check=True, timeout=20)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    posts = [entry for entry in Handler.seen if entry[0] == "POST"]
    assert len(posts) == 1, f"POST must be sent exactly once, got {len(posts)}"
    method, path, body, accept, content_type = posts[0]
    assert method == "POST" and path == "/app/backtest"
    assert body == b'{"schema_version":1}'
    assert accept == "application/json"
    assert content_type == "application/json"
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
