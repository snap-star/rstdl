#!/usr/bin/env python3
"""Drive the rstdl TUI through a pty and send keypresses mid-run.

Captures the raw ANSI output to a file and optionally sends keys / runs shell
commands on a timeline. Used to verify live-theme behavior (`t` cycle, `r`
reload) without a real terminal.

Usage:
  capture-keys.py <output-file> <binary> <port> <script>

<script> is a `;;`-separated timeline of steps:
  k:<key>   write the given bytes to the TUI's stdin (e.g. k:t, k:r, k:q)
  p:<secs>  pause
  c:<cmd>   run a shell command (e.g. edit config.toml while the TUI runs)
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
script = sys.argv[4] if len(sys.argv) > 4 else ""
test_url = os.environ.get("RSTDL_TEST_URL", "http://127.0.0.1:9999/x.bin")

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
env = dict(os.environ)
env["RUST_LOG"] = "off"
p = subprocess.Popen(
    [binary, "tui", "-o", "/tmp/rstdl-keys", "-p", port],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    env=env,
    close_fds=True,
)
os.close(slave)

out = bytearray()


def drain(seconds=1.2):
    global out
    deadline = time.time() + seconds
    while time.time() < deadline:
        ready, _, _ = select.select([master], [], [], 0.2)
        if not ready:
            continue
        try:
            data = os.read(master, 65536)
            if not data:
                break
            out += data
        except OSError:
            break


time.sleep(3)
drain(1.0)
# Trigger an event via the local API so the events pane has content.
try:
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/download",
        data=json.dumps({"url": test_url}).encode(),
        headers={"Content-Type": "application/json"},
    )
    urllib.request.urlopen(req, timeout=3)
except Exception:
    pass

for step in script.split(";;"):
    step = step.strip()
    if not step:
        continue
    if step.startswith("k:"):
        os.write(master, step[2:].encode())
        drain(1.5)
    elif step.startswith("p:"):
        # Keep draining during the pause so the full animation/toast is captured.
        end = time.time() + float(step[2:])
        while time.time() < end:
            drain(1.0)
    elif step.startswith("c:"):
        subprocess.run(step[2:], shell=True)
        drain(0.5)

with open(out_file, "wb") as f:
    f.write(out)

p.send_signal(signal.SIGKILL)
try:
    p.wait(timeout=2)
except Exception:
    pass
print(f"captured {len(out)} bytes")
