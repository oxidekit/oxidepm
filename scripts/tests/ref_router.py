"""Loopback-only reference router for the rolling reload container test."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection, HTTPException, RemoteDisconnected
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import sys
from threading import Lock

HOST = "127.0.0.1"
PORT = 8080


def fetch(conn, path, headers):
    """Make one HTTP request, without retries."""
    try:
        conn.request("GET", path, headers=headers)
        response = conn.getresponse()
        return response.status, response.read(), None
    except TimeoutError:
        return 504, b"", "timeout"
    except (ConnectionResetError, BrokenPipeError, RemoteDisconnected):
        return 502, b"", "reset"
    except OSError:
        return 502, b"", "connection_error"
    except HTTPException:
        return 502, b"", "invalid_response"


class Server(ThreadingHTTPServer):
    request_queue_size = 128

    def __init__(self, address, handler):
        self.workers = ThreadPoolExecutor(max_workers=48)
        super().__init__(address, handler)

    def process_request(self, request, client_address):
        self.workers.submit(self.process_request_thread, request, client_address)

    def server_close(self):
        super().server_close()
        self.workers.shutdown()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def reply(self, status, body):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


class Router(Server):
    def __init__(self):
        self.ports = tuple(map(int, Path("ports").read_text().split()))
        self.lock = Lock()
        self.cursor = 0
        self.in_flight = dict.fromkeys(self.ports, 0)
        self.outcomes = Counter()
        self.served = Counter()
        super().__init__((HOST, PORT), Route)

    def snapshot(self):
        with self.lock:
            return {"in_flight": dict(self.in_flight), "outcomes": dict(self.outcomes),
                    "served": dict(self.served)}

    def select(self, key):
        with self.lock:
            start = self.cursor if key is None else int(key)
            for offset in range(len(self.ports)):
                index = (start + offset) % len(self.ports)
                port = self.ports[index]
                if not Path(f"drain.{port}").exists():
                    if key is None:
                        self.cursor = index + 1
                    self.in_flight[port] += 1
                    return port
        return None


class Route(Handler):
    def do_GET(self):
        router = self.server
        if self.path == "/stats":
            self.reply(200, json.dumps(router.snapshot()).encode())
            return
        if self.path.startswith("/in-flight/"):
            port = self.path.rsplit("/", 1)[1]
            counts = router.snapshot()["in_flight"]
            values = {str(port): count for port, count in counts.items()}
            status, count = (200, values[port]) if port in values else (404, None)
            self.reply(status, json.dumps(count).encode())
            return

        # An optional routing key lets the test send its slow request to a known port.
        port = router.select(self.headers.get("X-Route-Key"))
        status, body, outcome = 503, b"", "no_backend"
        try:
            if port is not None:
                conn = HTTPConnection(HOST, port, timeout=5)
                try:
                    status, body, error = fetch(conn, self.path, {"Connection": "close"})
                    outcome = error or ("ok" if status == 200 else "non_200")
                finally:
                    conn.close()
            self.reply(status, body)
        except (ConnectionError, TimeoutError):
            outcome = "client_disconnected"
        finally:
            with router.lock:
                router.outcomes[outcome] += 1
                if port is not None:
                    router.in_flight[port] -= 1
                    if outcome == "ok":
                        router.served[port] += 1


if __name__ == "__main__":
    if sys.argv[1:] != ["serve"]:
        sys.exit("Usage: ref_router.py serve")
    with Router() as router:
        router.serve_forever()
