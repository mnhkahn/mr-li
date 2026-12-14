#!/bin/sh
# Zero-CPU idle local helper for Kindle battery & clean exit (127.0.0.1:18999)
# Uses POSIX mkfifo instead of `nc -e` for full Kindle BusyBox compatibility.

APP_DIR="/mnt/us/extensions/WebLaunch"
HANDLER="$APP_DIR/bin/handle.sh"
PIDFILE="/tmp/mrli_helper.pid"
FIFO="/tmp/mrli_helper.fifo"
LOG="$APP_DIR/helper.log"

if [ -f "$PIDFILE" ]; then
    OLD_PID=$(cat "$PIDFILE" 2>/dev/null)
    if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
        exit 0
    fi
fi
echo $$ > "$PIDFILE"
trap 'rm -f "$PIDFILE" "$FIFO"' EXIT INT TERM

rm -f "$FIFO"
mkfifo "$FIFO" || exit 1

FAILS=0
while true; do
    START_TS=$(date +%s 2>/dev/null || echo 0)
    nc -l -p 18999 < "$FIFO" | sh "$HANDLER" > "$FIFO" 2>> "$LOG"
    RC=$?
    END_TS=$(date +%s 2>/dev/null || echo 0)
    if [ "$RC" -ne 0 ] && [ "$END_TS" = "$START_TS" ]; then
        FAILS=$((FAILS + 1))
        echo "$(date) nc failed rc=$RC" >> "$LOG"
        [ "$FAILS" -ge 3 ] && exit 1
        sleep 2
    else
        FAILS=0
    fi
done
