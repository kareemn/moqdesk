#!/usr/bin/env bash
# End-to-end test: share a headless Xvfb desktop, connect a headless viewer,
# type a shell command into an xterm on the host, and check that it ran.
set -euo pipefail

BIN=${BIN:-target/release}
DISPLAY_NUM=${DISPLAY_NUM:-:77}
PORT=${PORT:-4477}
WORK=$(mktemp -d)
OUT="$WORK/typed.txt"
PIDS=()
cleanup() {
	for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
	[[ "${KEEP:-}" == 1 ]] || rm -rf "$WORK"
}
trap cleanup EXIT

Xvfb "$DISPLAY_NUM" -screen 0 1280x720x24 -nolisten tcp &
PIDS+=($!)
for _ in $(seq 50); do xdpyinfo -display "$DISPLAY_NUM" >/dev/null 2>&1 && break; sleep 0.1; done

DISPLAY=$DISPLAY_NUM xterm -geometry 80x20+0+0 -e bash --noprofile --norc &
PIDS+=($!)

start_host() {
	local ticket=$1 log=$2
	shift 2
	XDG_STATE_HOME="$WORK/state" "$BIN/moqdesk-host" --display "$DISPLAY_NUM" --listen "127.0.0.1:$PORT" \
		--public-host 127.0.0.1 --token e2e --ticket-file "$ticket" "$@" >"$log" 2>&1 &
	HOST_PID=$!
	PIDS+=("$HOST_PID")
	for _ in $(seq 100); do [[ -s "$ticket" ]] && break; sleep 0.1; done
	[[ -s "$ticket" ]] || { cat "$log"; echo "host did not start"; exit 1; }
}

stop_host() {
	kill "$HOST_PID"
	wait "$HOST_PID" || true
	unset 'PIDS[-1]'
}

start_host "$WORK/ticket" "$WORK/host.log"
sleep 1 # let xterm map

echo "== bad token is rejected"
BAD=$(sed -E 's|/[0-9a-f]+#|/wrong#|' "$WORK/ticket")
if timeout 15 "$BIN/moqdesk-view" "$BAD" --view-only --snapshot "$WORK/bad.png" --timeout 3 >/dev/null 2>&1; then
	echo "FAIL: viewer with a bad token got video"
	exit 1
fi

echo "== video + keyboard/mouse round trip"
timeout 60 "$BIN/moqdesk-view" "$(cat "$WORK/ticket")" --click 100,100 \
	--type "echo moqdesk-ok > $OUT"$'\n' --wait 1.5 --snapshot "$WORK/snap.png"

for _ in $(seq 30); do [[ -s "$OUT" ]] && break; sleep 0.1; done
if [[ "$(cat "$OUT" 2>/dev/null)" != "moqdesk-ok" ]]; then
	echo "FAIL: typed command did not run on the host"
	cat "$WORK/host.log"
	exit 1
fi
[[ -s "$WORK/snap.png" ]] || { echo "FAIL: no snapshot"; exit 1; }

echo "== failed rotation leaves the running host's ticket valid"
if XDG_STATE_HOME="$WORK/state" timeout 10 "$BIN/moqdesk-host" --display "$DISPLAY_NUM" \
	--listen "127.0.0.1:$PORT" --public-host 127.0.0.1 --token e2e --rotate-identity \
	--ticket-file "$WORK/failed-ticket" >"$WORK/failed-host.log" 2>&1; then
	echo "FAIL: second host unexpectedly rotated an identity in use"
	exit 1
fi
grep -F "identity in use by a running host; stop it or pass --identity" "$WORK/failed-host.log"
[[ ! -e "$WORK/failed-ticket" ]]
timeout 15 "$BIN/moqdesk-view" "$(cat "$WORK/ticket")" --view-only --snapshot "$WORK/failed-rotation.png" --timeout 5

echo "== original ticket still works after host restart"
stop_host
start_host "$WORK/restarted-ticket" "$WORK/restarted-host.log"
timeout 15 "$BIN/moqdesk-view" "$(cat "$WORK/ticket")" --view-only --snapshot "$WORK/restarted.png" --timeout 5
cmp "$WORK/ticket" "$WORK/restarted-ticket"

echo "== rotation rejects the original ticket and accepts a fresh ticket"
stop_host
start_host "$WORK/rotated-ticket" "$WORK/rotated-host.log" --rotate-identity
if timeout 15 "$BIN/moqdesk-view" "$(cat "$WORK/ticket")" --view-only --snapshot "$WORK/old.png" --timeout 3 \
	>"$WORK/old.log" 2>&1; then
	echo "FAIL: viewer with the original fingerprint got video after rotation"
	exit 1
fi
grep -F "fingerprint mismatch" "$WORK/old.log"
timeout 15 "$BIN/moqdesk-view" "$(cat "$WORK/rotated-ticket")" --view-only --snapshot "$WORK/rotated.png" --timeout 5
if grep -F "failed to reload server certificates" "$WORK/rotated-host.log"; then
	echo "FAIL: certificate reload warning after successful rotation"
	exit 1
fi
echo "PASS"
