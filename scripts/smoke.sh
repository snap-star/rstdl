#!/usr/bin/env bash
# Smoke test for rstdl:
#   1. starts a throttled local HTTP server (range-capable) with a random 30 MB file
#   2. downloads it with the segmented engine (multi-connection)
#   3. kills rstdl mid-download, restarts it, and verifies resume from disk
#   4. verifies the final file is byte-identical and staging was cleaned up
set -euo pipefail

RSTDL="$(cd "$(dirname "$0")/.." && pwd)/target/debug/rstdl"
TEST=/tmp/rstdl-test
PORT=4700
WWW_PORT=8099

cleanup() {
    pkill -f 'rstdl serve' 2>/dev/null || true
    pkill -f "throttle_server.py" 2>/dev/null || true
}
trap cleanup EXIT
cleanup

rm -rf "$TEST"
mkdir -p "$TEST/www" "$TEST/dl"
dd if=/dev/urandom of="$TEST/www/bigfile.bin" bs=1M count=30 status=none
ORIG_HASH=$(sha256sum "$TEST/www/bigfile.bin" | awk '{print $1}')

# Throttled, range-capable server (~1 MB/s per connection, so 4 connections
# download 30 MB in ~8 s — enough to interrupt mid-flight).
cp "$(dirname "$0")/throttle_server.py" "$TEST/throttle_server.py"
(cd "$TEST/www" && nohup python3 "$TEST/throttle_server.py" "$WWW_PORT" >/dev/null 2>&1 &)
sleep 1

echo "== start rstdl serve =="
RUST_LOG=off nohup "$RSTDL" serve -p "$PORT" -o "$TEST/dl" >"$TEST/serve1.log" 2>&1 &
sleep 3
STATUS=$(curl -sf "http://127.0.0.1:$PORT/status")
echo "$STATUS"
echo "$STATUS" | grep -q '"app":"rstdl"' || { echo "FAIL: /status did not return expected JSON"; exit 1; }

echo "== add download =="
"$RSTDL" add "http://127.0.0.1:$WWW_PORT/bigfile.bin" -p "$PORT"
sleep 4
echo "== staging mid-download (expect part.0..part.N) =="
ls "$TEST/dl/.rstdl"/*/ 2>/dev/null | head -14 || true

echo "== simulate crash: kill serve =="
pkill -f 'rstdl serve'
sleep 1

echo "== restart serve (should recover + resume) =="
RUST_LOG=off nohup "$RSTDL" serve -p "$PORT" -o "$TEST/dl" >"$TEST/serve2.log" 2>&1 &
sleep 3
echo "-- items after recovery:"
{ curl -sf "http://127.0.0.1:$PORT/items" | head -c 700; echo; } || true
echo "-- staging after recovery:"
ls "$TEST/dl/.rstdl"/*/ 2>/dev/null | head -14 || true

status_of_bigfile() {
    { curl -sf "http://127.0.0.1:$PORT/items" | python3 -c "import sys,json; d=json.load(sys.stdin); print(next((i['status'] for i in d if i['name']=='bigfile.bin'), 'missing'))"; } || echo missing
}
COMPLETED=0
for i in $(seq 1 30); do
    S=$(status_of_bigfile)
    echo "poll $i: $S"
    case "$S" in
    Completed) COMPLETED=1; break ;;
    esac
    sleep 2
done

pkill -f 'rstdl serve' 2>/dev/null || true

echo "== integrity =="
[[ "$COMPLETED" -eq 1 ]] || { echo "FAIL: download did not complete within timeout"; exit 1; }
[[ -f "$TEST/dl/bigfile.bin" ]] || { echo "FAIL: output file missing"; exit 1; }
FINAL_HASH=$(sha256sum "$TEST/dl/bigfile.bin" | awk '{print $1}')
echo "expected: $ORIG_HASH"
echo "got:      $FINAL_HASH"
[[ "$ORIG_HASH" == "$FINAL_HASH" ]] || { echo "FAIL: sha256 mismatch"; exit 1; }

echo "== final download dir (expect bigfile.bin, no .rstdl) =="
ls "$TEST/dl/"
[[ ! -d "$TEST/dl/.rstdl" ]] || { echo "FAIL: staging dir not cleaned up"; exit 1; }

echo "== serve2 log tail =="
tail -5 "$TEST/serve2.log"

echo "== ALL CHECKS PASSED =="
