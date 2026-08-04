#!/usr/bin/env python3
"""Throttled, range-capable HTTP server for rstdl tests.

Each connection serves at ~1 MB/s (65536 bytes every 65 ms), so 4 parallel
Range connections download a 30 MB file in ~8 s — enough to interrupt
mid-flight for resume / crash tests.

Usage: throttle_server.py <port>   # serves the current working directory
"""
import http.server
import os
import re
import sys
import time


class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = os.path.normpath(os.path.join(os.getcwd(), self.path.lstrip("/")))
        if not os.path.isfile(path):
            self.send_error(404)
            return
        size = os.path.getsize(path)
        start, end = 0, size - 1
        status = 200
        rng = self.headers.get("Range")
        if rng:
            m = re.match(r"bytes=(\d+)-(\d*)", rng)
            if m:
                start = int(m.group(1))
                end = int(m.group(2)) if m.group(2) else size - 1
                status = 206
        length = max(0, end - start + 1)
        self.send_response(status)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(length))
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()
        with open(path, "rb") as f:
            f.seek(start)
            remaining = length
            while remaining > 0:
                buf = f.read(min(65536, remaining))
                if not buf:
                    break
                self.wfile.write(buf)
                self.wfile.flush()
                time.sleep(0.065)  # ~1 MB/s per connection
                remaining -= len(buf)

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
