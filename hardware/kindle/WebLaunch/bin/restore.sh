#!/bin/sh
# Restore normal Kindle reading mode
if [ -f /tmp/mrli_sleep.pid ]; then
    kill "$(cat /tmp/mrli_sleep.pid 2>/dev/null)" 2>/dev/null || true
    rm -f /tmp/mrli_sleep.pid
fi
ps 2>/dev/null | grep '[n]ight_sleep' | while read -r _pid _rest; do
    [ -n "$_pid" ] && kill "$_pid" 2>/dev/null || true
done
lipc-set-prop com.lab126.appmgrd stop com.mrli.dashboard 2>/dev/null || true
lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
lipc-set-prop com.lab126.winmgr orientationLock U 2>/dev/null || true
lipc-set-prop com.lab126.cmd wirelessEnable 1 2>/dev/null || true
lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
exit 0
