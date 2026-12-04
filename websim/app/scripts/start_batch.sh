#!/usr/bin/env bash
# Start the table batch FULLY DETACHED — immune to:
#   - the launching shell exiting (new session via setsid, stdin from /dev/null)
#   - SIGHUP on SSH logout (nohup)
#   - agent background-shell timeouts (own session + process group, so a
#     timeout's kill -9 on its own group cannot reach the driver)
# It dies only on machine reboot — and the driver is resume-safe (tables
# already in the seed DB are skipped), so just re-run after a reboot.
#
#   scripts/start_batch.sh [--root <dir>] [--workers 2] [more batch_tables.mjs flags]
#
#   progress:  tail -f /tmp/opencode/batch100.log
#   stop:      kill "$(cat /tmp/opencode/batch100.pid)"
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LOG=/tmp/opencode/batch100.log
PIDF=/tmp/opencode/batch100.pid
mkdir -p /tmp/opencode

if pgrep -f "^node .*batch_tables\.mjs" >/dev/null 2>&1; then
	echo "batch already running (PID $(pgrep -f '^node .*batch_tables\.mjs' | head -1))"
	exit 1
fi

setsid nohup node "$HERE/batch_tables.mjs" "$@" >> "$LOG.driver.out" 2>&1 < /dev/null &
sleep 2
# pgrep, not $!: setsid may fork (background job already a group leader),
# in which case $! is the short-lived parent.
PID="$(pgrep -f '^node .*batch_tables\.mjs' | head -1 || true)"
if [ -n "$PID" ]; then
	echo "$PID" > "$PIDF"
	echo "batch started detached: PID $PID (own session $(ps -o sess= -p "$PID" | tr -d ' '))"
	echo "  log:    $LOG"
	echo "  stop:   kill \$(cat $PIDF)"
else
	echo "batch FAILED to start — see $LOG.driver.out"
	exit 1
fi
