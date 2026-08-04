#!/usr/bin/env python3
"""Capture the raw ANSI output of the rstdl TUI through a pty.

Used to verify that theme colors reach the terminal. Prints the number of
bytes captured and writes them to a file given on the command line.

Usage: capture-tui.py <output-file> <binary> <port>
"""
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import urllib.request

out_file = sys.argv[1]
binary = sys.argv[2]
port = sys.argv[3]

master, slave = pty.openpty()
# Give the pty a real terminal size so the TUI renders a full screen.
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
env = dict(os.environ)
env["RUST_LOG"] = "off"
p = subprocess.Popen(
    [binary, "tui", "-o", "/tmp/rstdl-th5", "-p", port],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
)
os.close(slave)
time.sleep(3)

# Trigger an event via the local API so the events pane has content.
try:
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/download",
        data=json.dumps({"url": "http://127.0.0.1:9999/x.bin"}).encode(),
        headers={"Content-Type": "application/json"},
    )
    urllib.request.urlopen(req, timeout=3)
except Exception:
    pass

time.sleep(1.5)
out = b""
read_deadline = time.time() + 2.5  # the TUI redraws forever; cap the read window
while time.time() < read_deadline:
    ready, _, _ = select.select([master], [], [], 0.3)
    if not ready:
        continue
    try:
        data = os.read(master, 65536)
        if not data:
            break
        out += data
    except OSError:
        break

with open(out_file, "wb") as f:
    f.write(out)

p.send_signal(signal.SIGKILL)
try:
    p.wait(timeout=2)
except Exception:
    pass
print(f"captured {len(out)} bytes")
