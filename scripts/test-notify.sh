#!/usr/bin/env bash
# End-to-end test for notifications:
#   1. serve mode + command hook: a completing download and a failing download
#      must each fire a notification (checked via the command-hook log).
#   2. TUI mode: the completed toast must appear in the terminal output.
set -u

RSTDL="$(cd "$(dirname "$0")/.." && pwd)/target/debug/rstdl"
SCRIPTS="$(cd "$(dirname "$0")" && pwd)"
TEST=/tmp/rstdl-notify-test
SRV_PORT=8093
API_PORT=4717

cleanup() {
    pkill -x rstdl 2>/dev/null
    pkill -f '[t]hrottle_server' 2>/dev/null
}
trap cleanup EXIT
cleanup
sleep 1

rm -rf "$TEST"
mkdir -p "$TEST/www" "$TEST/config/rstdl" "$TEST/state/rstdl" "$TEST/dl"

export XDG_CONFIG_HOME="$TEST/config"
export XDG_STATE_HOME="$TEST/state"

python3 - "$TEST/config/rstdl/config.toml" <<'PY'
import pathlib, sys
pathlib.Path(sys.argv[1]).write_text(
    "[notifications]\n"
    'command = "echo \'%k|%t|%b\' >> /tmp/rstdl-notify-test/cmd.log"\n'
)
PY

dd if=/dev/urandom of="$TEST/www/ok.bin" bs=1M count=2 status=none
(cd "$TEST/www" && nohup python3 "$SCRIPTS/throttle_server.py" "$SRV_PORT" >/dev/null 2>&1 &)
sleep 1

echo "== serve mode =="
RUST_LOG=off nohup "$RSTDL" serve -p "$API_PORT" -o "$TEST/dl" >"$TEST/serve.log" 2>&1 &
sleep 3
"$RSTDL" add "http://127.0.0.1:$SRV_PORT/ok.bin" -p "$API_PORT" >/dev/null
"$RSTDL" add "http://127.0.0.1:$SRV_PORT/missing.bin" -p "$API_PORT" >/dev/null
sleep 15
echo "-- command-hook log (expect Completed + Failed lines):"
cat "$TEST/cmd.log" 2>/dev/null || echo "NO CMD LOG"
echo "-- GET /events?since=0 (expect Completed + Failed events):"
curl -s "http://127.0.0.1:$API_PORT/events?since=0" | python3 -c '
import json, sys
d = json.load(sys.stdin)
print("seq:", d["seq"])
for e in d["events"]:
    print(e["seq"], e["kind"], "|", e["title"], "|", e["body"])
'
echo "-- GET /events?since=<seq> (expect empty, i.e. since filtering):"
LASTSEQ=$(curl -s "http://127.0.0.1:$API_PORT/events?since=0" | python3 -c 'import json,sys; print(json.load(sys.stdin)["seq"])')
curl -s "http://127.0.0.1:$API_PORT/events?since=$LASTSEQ" | python3 -c '
import json, sys
d = json.load(sys.stdin)
print("events after since=", len(d["events"]), "(expect 0)")
'
pkill -x rstdl
sleep 1

echo "== TUI toast =="
pkill -f '[t]hrottle_server'
sleep 1
(cd "$TEST/www" && nohup python3 "$SCRIPTS/throttle_server.py" "$SRV_PORT" >/dev/null 2>&1 &)
RSTDL_TEST_URL="http://127.0.0.1:$SRV_PORT/ok.bin" \
    timeout 30 python3 "$SCRIPTS/capture-keys.py" "$TEST/out.txt" "$RSTDL" "$API_PORT" 'p:12.0'
echo "-- toast text occurrences:"
grep -ao 'Download completed' "$TEST/out.txt" | wc -l
grep -ao 'Completed: Download completed[^M]*' "$TEST/out.txt" | sort -u | head -2
echo "-- event-log line (bell + kind present in raw stream):"
grep -aoc '🔔' "$TEST/out.txt"
grep -ao '🔔[^M]*Completed[^M]*' "$TEST/out.txt" | sort -u | head -2

cleanup
echo "== done =="
