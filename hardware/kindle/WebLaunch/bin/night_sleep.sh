#!/bin/sh
# Overnight deep-sleep manager for Kindle (Scheme A):
# - 00:00–08:00 Beijing time: Wi-Fi off, allow Suspend-to-RAM, hardware RTC wake at 08:00
# - 08:00–24:00 Beijing time: stays asleep in big chunks (zero CPU overhead)

APP_DIR="/mnt/us/extensions/WebLaunch"
APP_ID="com.mrli.dashboard"
PIDFILE="/tmp/mrli_sleep.pid"
LOG="$APP_DIR/sleep.log"
QUIET_END_SECS=28800 # 08:00:00 Beijing time

if [ -f "$PIDFILE" ]; then
    OLD_PID=$(cat "$PIDFILE" 2>/dev/null)
    if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
        kill "$OLD_PID" 2>/dev/null || true
        sleep 1
    fi
fi
echo $$ > "$PIDFILE"
trap 'rm -f "$PIDFILE"' EXIT INT TERM

turn_off_frontlight() {
    lipc-set-prop com.lab126.powerd alsEnabled 0 2>/dev/null || true
    lipc-set-prop com.lab126.powerd flIntensity 0 2>/dev/null || true
    lipc-set-prop com.lab126.powerd warmth 0 2>/dev/null || true
    for _bl in /sys/class/backlight/*/brightness /sys/devices/system/fl_tps6116x/fl_tps6116x0/fl_intensity; do
        if [ -w "$_bl" ]; then
            echo 0 > "$_bl" 2>/dev/null || true
        fi
    done
}

# Seconds since Beijing midnight (0..86399), immune to Kindle TZ/UTC quirks
beijing_secs_today() {
    _epoch=$(date +%s 2>/dev/null || echo 0)
    echo $(( (_epoch + 28800) % 86400 ))
}

log() {
    echo "$(date) $*" >> "$LOG" 2>&1
}

log "night_sleep started pid=$$"

while true; do
    BJ=$(beijing_secs_today)

    if [ "$BJ" -lt "$QUIET_END_SECS" ]; then
        WAKE_SECS=$((QUIET_END_SECS - BJ))
        # Avoid tiny sleep cycles right near 08:00
        if [ "$WAKE_SECS" -lt 120 ]; then
            sleep "$WAKE_SECS"
            continue
        fi

        log "entering overnight sleep: bj_secs=$BJ wake_in=${WAKE_SECS}s"
        turn_off_frontlight
        lipc-set-prop com.lab126.btfd BTenable 0 2>/dev/null || true
        lipc-set-prop com.lab126.cmd wirelessEnable 0 2>/dev/null || true
        lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true

        # Program hardware RTC wake alarm for 08:00 Beijing time
        lipc-set-prop -i com.lab126.powerd rtcWakeup "$WAKE_SECS" 2>/dev/null || true
        if command -v rtcwake >/dev/null 2>&1; then
            rtcwake -m no -s "$WAKE_SECS" 2>/dev/null || true
        fi

        # Trigger sleep immediately if screen is currently active
        PWR_STATE=$(lipc-get-prop com.lab126.powerd state 2>/dev/null || echo "")
        log "powerd state before sleep: $PWR_STATE"
        case "$PWR_STATE" in
            *Active*)
                if command -v powerd_test >/dev/null 2>&1; then
                    powerd_test -p 2>/dev/null || true
                fi
                ;;
        esac

        # Wait until 08:00 Beijing time (CPU is frozen in Suspend-to-RAM during sleep)
        while true; do
            sleep 60
            NOW_BJ=$(beijing_secs_today)
            if [ "$NOW_BJ" -ge "$QUIET_END_SECS" ]; then
                break
            fi
        done

        # Morning wake sequence at 08:00
        log "morning wake at bj_secs=$(beijing_secs_today)"
        PWR_STATE=$(lipc-get-prop com.lab126.powerd state 2>/dev/null || echo "")
        case "$PWR_STATE" in
            *Screen*|*Ready*|*Suspended*)
                lipc-set-prop com.lab126.powerd wakeUp 1 2>/dev/null || true
                if command -v powerd_test >/dev/null 2>&1; then
                    powerd_test -p 2>/dev/null || true
                fi
                sleep 2
                ;;
        esac

        lipc-set-prop com.lab126.powerd preventScreenSaver 1 2>/dev/null || true
        turn_off_frontlight
        lipc-set-prop com.lab126.cmd wirelessEnable 1 2>/dev/null || true

        # Wait briefly for Wi-Fi to reconnect before refreshing dashboard
        _w=0
        while [ "$_w" -lt 15 ]; do
            _ip=$(ifconfig 2>/dev/null | sed -n 's/.*inet \(addr:\)\{0,1\}\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\).*/\2/p' | grep -v '^127\.' | head -n 1)
            [ -n "$_ip" ] && break
            sleep 1
            _w=$((_w + 1))
        done

        lipc-set-prop com.lab126.appmgrd stop "$APP_ID" 2>/dev/null || true
        sleep 1
        lipc-set-prop com.lab126.appmgrd start "app://$APP_ID" 2>/dev/null || true
        sleep 3
        turn_off_frontlight
        log "morning dashboard restored"
    else
        # Daytime: sleep in large chunks until 00:00 Beijing time
        TO_MIDNIGHT=$((86400 - BJ))
        if [ "$TO_MIDNIGHT" -gt 3600 ]; then
            sleep 3600
        elif [ "$TO_MIDNIGHT" -gt 60 ]; then
            sleep $((TO_MIDNIGHT - 30))
        else
            sleep $((TO_MIDNIGHT + 5))
        fi
    fi
done
