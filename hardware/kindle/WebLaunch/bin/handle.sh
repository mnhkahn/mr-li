#!/bin/sh
# Per-request handler for local Kindle helper on 127.0.0.1:18999
read -r REQ_LINE
case "$REQ_LINE" in
  *"/sync-ss"*)
    BODY="OK"
    LEN=$(printf '%s' "$BODY" | wc -c | tr -d ' ')
    printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$LEN" "$BODY"
    if [ -f /mnt/us/extensions/WebLaunch/bin/screensaver.sh ]; then
      sh /mnt/us/extensions/WebLaunch/bin/screensaver.sh sync </dev/null >/dev/null 2>&1 &
    fi
    ;;
  *"/exit"*)
    BODY="OK"
    LEN=$(printf '%s' "$BODY" | wc -c | tr -d ' ')
    printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$LEN" "$BODY"
    (
      sleep 1
      if [ -f /tmp/mrli_sleep.pid ]; then
        kill "$(cat /tmp/mrli_sleep.pid 2>/dev/null)" 2>/dev/null || true
        rm -f /tmp/mrli_sleep.pid
      fi
      ps 2>/dev/null | grep '[n]ight_sleep' | while read -r _pid _rest; do
        [ -n "$_pid" ] && kill "$_pid" 2>/dev/null || true
      done
      lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
      lipc-set-prop com.lab126.winmgr orientationLock U 2>/dev/null || true
      lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
    ) </dev/null >/dev/null 2>&1 &
    ;;
  *)
    BATT=$(lipc-get-prop com.lab126.powerd battLevel 2>/dev/null | tr -dc '0-9')
    CHG=$(lipc-get-prop com.lab126.powerd isCharging 2>/dev/null | tr -dc '0-9')
    [ -z "$CHG" ] && CHG=0
    if [ -n "$BATT" ]; then
      BODY="window.__kindleBattery && window.__kindleBattery($BATT, $CHG);"
    else
      BODY="/* no battery */"
    fi
    LEN=$(printf '%s' "$BODY" | wc -c | tr -d ' ')
    printf 'HTTP/1.0 200 OK\r\nContent-Type: application/javascript\r\nCache-Control: no-store\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$LEN" "$BODY"
    ;;
esac
