#!/usr/bin/env bash
# Smoke test for rstdl:
#   1. starts a throttled local HTTP server (range-capable) with a random 30 MB file
#   2. downloads it with the segmented engine (multi-connection)
#   3. kills rstdl mid-download, restarts it, and verifies resume from disk
#   4. verifies the final file is byte-identical and staging was cleaned up
set -u

RSTDL="$(cd "$(dirname "$0")/.." && pwd)/target/debug/rstdl"
TEST=/tmp/rstdl-test
PORT=4700
WWW_PORT=8099

cleanup() {
    pkill -f 'rstdl serve' 2>/dev/null
    pkill -f "throttle_server.py" 2>/dev/null
}
trap cleanup EXIT
cleanup

rm -rf "$TEST"
mkdir -p "$TEST/www" "$TEST/dl"
dd if=/dev/urandom of="$TEST/www/bigfile.bin" bs=1M count=30 status=none

# Throttled, range-capable server (~1 MB/s per connection, so 4 connections
# download 30 MB in ~8 s — enough to interrupt mid-flight).
cat > "$TEST/throttle_server.py" <<'PY'
import http.server, sys, time, os, re

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = os.path.normpath(os.path.join(os.getcwd(), self.path.lstrip('/')))
        if not os.path.isfile(path):
            self.send_error(404)
            return
        size = os.path.getsize(path)
        start, end = 0, size - 1
        status = 200
        rng = self.headers.get('Range')
        if rng:
            m = re.match(r'bytes=(\d+)-(\d*)', rng)
            if m:
                start = int(m.group(1))
                end = int(m.group(2)) if m.group(2) else size - 1
                status = 206
        length = max(0, end - start + 1)
        self.send_response(status)
        self.send_header('Content-Type', 'application/octet-stream')
        self.send_header('Content-Length', str(length))
        if status == 206:
            self.send_header('Content-Range', f'bytes {start}-{end}/{size}')
        self.send_header('Accept-Ranges', 'bytes')
        self.end_headers()
        with open(path, 'rb') as f:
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
PY
(cd "$TEST/www" && nohup python3 "$TEST/throttle_server.py" "$WWW_PORT" >/dev/null 2>&1 &)
sleep 1

echo "== start rstdl serve =="
RUST_LOG=off nohup "$RSTDL" serve -p "$PORT" -o "$TEST/dl" >"$TEST/serve1.log" 2>&1 &
sleep 3
curl -s "http://127.0.0.1:$PORT/status"; echo

echo "== add download =="
"$RSTDL" add "http://127.0.0.1:$WWW_PORT/bigfile.bin" -p "$PORT" || echo "ADD FAILED"
sleep 4
echo "== staging mid-download (expect part.0..part.N) =="
ls -la "$TEST/dl/.rstdl"/*/ 2>/dev/null | head -14

echo "== simulate crash: kill serve =="
pkill -f 'rstdl serve'
sleep 1

echo "== restart serve (should recover + resume) =="
RUST_LOG=off nohup "$RSTDL" serve -p "$PORT" -o "$TEST/dl" >"$TEST/serve2.log" 2>&1 &
sleep 3
echo "-- items after recovery:"
curl -s "http://127.0.0.1:$PORT/items" | head -c 700; echo
echo "-- staging after recovery:"
ls -la "$TEST/dl/.rstdl"/*/ 2>/dev/null | head -14

status_of_bigfile() {
    curl -s "http://127.0.0.1:$PORT/items" | python3 -c "import sys,json; d=json.load(sys.stdin); print(next((i['status'] for i in d if i['name']=='bigfile.bin'), 'missing'))"
}
for i in $(seq 1 30); do
    S=$(status_of_bigfile)
    echo "poll $i: $S"
    case "$S" in
    Completed) break ;;
    esac
    sleep 2
done

pkill -f 'rstdl serve'
echo "== integrity =="
sha256sum "$TEST/www/bigfile.bin" "$TEST/dl/bigfile.bin"
echo "== final download dir (expect bigfile.bin, no .rstdl) =="
ls -la "$TEST/dl/"
echo "== serve2 log tail =="
tail -5 "$TEST/serve2.log"
