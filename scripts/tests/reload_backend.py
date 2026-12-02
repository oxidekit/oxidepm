"""HTTP backend for the rolling reload container test."""

import fcntl
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import signal
import sys
import time

from ref_router import fetch, Handler, HOST, Server


def record(port, event, generation, when=None):
    with Path(f"events.{port}").open("a") as log:
        print(json.dumps([event, os.getpid(), generation, when or time.monotonic()]), file=log)


class Backend(Server):
    daemon_threads = False
    timeout = 0.05

    def __init__(self, port, generation):
        self.port = port
        self.generation = generation
        self.body = json.dumps({"port": port, "pid": os.getpid(), "generation": generation}).encode()
        self.healthy = generation == 1 or not Path(f"fail-ready.{port}").exists()
        super().__init__((HOST, port), BackendRequest)


class BackendRequest(Handler):
    def do_GET(self):
        backend = self.server
        if self.path == "/health":
            self.reply(200 if backend.healthy else 503, b"{}")
        elif self.path == "/":
            self.reply(200, backend.body)
        elif self.path == "/slow":
            record(backend.port, "slow-start", backend.generation)
            time.sleep(2)
            record(backend.port, "slow-finish", backend.generation)
            self.reply(200, backend.body)
        else:
            self.reply(404, b"{}")


def serve(port):
    stopped_at = None

    def stop(*_):
        nonlocal stopped_at
        stopped_at = time.monotonic()

    signal.signal(signal.SIGTERM, stop)
    with Path(f"listener.{port}.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        version = Path(f"generation.{port}")
        generation = int(version.read_text()) + 1 if version.exists() else 1
        version.write_text(str(generation))
        record(port, "start", generation)
        if generation > 1 and Path(f"gate-start.{port}").exists():
            deadline = time.monotonic() + 8
            while not Path(f"allow-start.{port}").exists():
                if stopped_at or time.monotonic() >= deadline:
                    raise RuntimeError("replacement listener was not released")
                time.sleep(0.02)
        with Backend(port, generation) as server:
            record(port, "listen", generation)
            while stopped_at is None:
                server.handle_request()
        record(port, "term", generation, stopped_at)
        record(port, "exit", generation)


def check(port):
    conn = HTTPConnection(HOST, port, timeout=1)
    try:
        status, _, _ = fetch(conn, "/health", {"Connection": "close"})
        return 0 if status == 200 else 1
    finally:
        conn.close()


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "check":
        sys.exit(check(int(sys.argv[2])))
    serve(int(os.environ["PORT"]))
