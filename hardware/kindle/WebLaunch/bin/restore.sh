#!/bin/sh
# Restore normal Kindle reading mode
lipc-set-prop com.lab126.appmgrd stop com.mrli.dashboard 2>/dev/null || true
lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
lipc-set-prop com.lab126.winmgr orientationLock U 2>/dev/null || true
lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home 2>/dev/null || true
exit 0
