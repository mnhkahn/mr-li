#!/bin/sh
# Clean fullscreen Home Assistant E-Ink dashboard launcher with diagnostics

APP_DIR="/mnt/us/extensions/WebLaunch"
APPREG="/var/local/appreg.db"
APP_ID="com.mrli.dashboard"
URL="http://192.168.1.12:18081/kindle"
LOG="$APP_DIR/debug.log"

{
    echo "=== $(date) ==="
    if [ -f "$APP_DIR/url.txt" ]; then
        RAW_URL=$(head -n 1 "$APP_DIR/url.txt" | tr -d "\r\n ")
        if [ -n "$RAW_URL" ]; then
            URL="$RAW_URL"
        fi
    fi
    echo "URL=$URL"

    MY_IP=$(ifconfig 2>/dev/null | sed -n 's/.*inet \(addr:\)\{0,1\}\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\).*/\2/p' | grep -v '^127\.' | head -n 1)
    echo "MY_IP=$MY_IP"

    DIAG=""
    if [ -z "$MY_IP" ]; then
        DIAG="Kindle 未获取到 Wi-Fi IP，请先检查网络连接"
    elif command -v curl >/dev/null 2>&1; then
        HTTP_CODE=$(curl -s -o /dev/null -w "%{http_code}" --connect-timeout 3 --max-time 4 "$URL" 2>&1)
        if [ "$HTTP_CODE" != "200" ]; then
            sleep 2
            HTTP_CODE=$(curl -s -o /dev/null -w "%{http_code}" --connect-timeout 3 --max-time 4 "$URL" 2>&1)
        fi
        echo "CURL_RESULT=$HTTP_CODE"
        if [ "$HTTP_CODE" != "200" ]; then
            DIAG="无法访问服务端 ($URL)，curl 返回: $HTTP_CODE (Kindle IP: $MY_IP)"
        fi
    elif command -v wget >/dev/null 2>&1; then
        if ! wget -q -T 4 -O /dev/null "$URL" 2>&1; then
            sleep 2
            if ! wget -q -T 4 -O /dev/null "$URL" 2>&1; then
                DIAG="无法访问服务端 ($URL)，wget 失败 (Kindle IP: $MY_IP)"
            fi
        fi
    fi
    echo "DIAG=$DIAG"

    SAFE_DIAG=$(printf '%s' "$DIAG" | tr '\r\n' '  ' | sed 's/\\/\\\\/g; s/"/\\"/g')
    cat > "$APP_DIR/settings.js" <<JSEOF
var settings = { url: "$URL", diag: "$SAFE_DIAG", kindleIp: "$MY_IP" };
JSEOF

    REG=$(sqlite3 "$APPREG" "SELECT value FROM properties WHERE handlerId=\"$APP_ID\" AND name=\"command\";" 2>&1)
    echo "REG=$REG"
    if [ -z "$REG" ]; then
        sqlite3 "$APPREG" "DELETE FROM properties WHERE handlerId=\"$APP_ID\"; DELETE FROM handlerIds WHERE handlerId=\"$APP_ID\";"
        sqlite3 "$APPREG" "INSERT INTO handlerIds VALUES (\"$APP_ID\");"
        sqlite3 "$APPREG" "INSERT INTO properties (handlerId, name, value) VALUES (\"$APP_ID\",\"command\",\"/usr/bin/mesquite -l $APP_ID -c file://$APP_DIR/bin/\");"
        sqlite3 "$APPREG" "INSERT INTO properties (handlerId, name, value) VALUES (\"$APP_ID\",\"framework\",\"\");"
        sqlite3 "$APPREG" "INSERT INTO properties (handlerId, name, value) VALUES (\"$APP_ID\",\"unloadPolicy\",\"unloadOnPause\");"
        echo "REGISTERED_APP=1"
    fi
} >> "$LOG" 2>&1

# Start local battery/exit helper detached from KUAL
if [ -f "$APP_DIR/bin/helper.sh" ]; then
    sh "$APP_DIR/bin/helper.sh" </dev/null >/dev/null 2>&1 &
fi

# Stop ALL legacy night_sleep daemons (pidfile alone misses orphaned instances)
stop_night_sleep() {
    if [ -f /tmp/mrli_sleep.pid ]; then
        kill "$(cat /tmp/mrli_sleep.pid 2>/dev/null)" 2>/dev/null || true
        rm -f /tmp/mrli_sleep.pid
    fi
    ps 2>/dev/null | grep '[n]ight_sleep' | while read -r _pid _rest; do
        [ -n "$_pid" ] && kill "$_pid" 2>/dev/null || true
    done
}
stop_night_sleep

# Apply cached custom E-Ink wallpapers immediately, then sync latest over Wi-Fi in background
if [ -f "$APP_DIR/bin/screensaver.sh" ]; then
    sh "$APP_DIR/bin/screensaver.sh" </dev/null >/dev/null 2>&1 || true
    sh "$APP_DIR/bin/screensaver.sh" sync </dev/null >/dev/null 2>&1 &
fi

# Force frontlight completely off (lipc + warm light + sysfs fallback for older PW/Voyage)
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

# Delay appmgrd start slightly so KUAL finishes closing first (prevents immediate exit race)
(
    sleep 1
    turn_off_frontlight
    lipc-set-prop com.lab126.btfd BTenable 0 2>/dev/null || true
    # Allow native Kindle screensaver & Suspend-to-RAM on cover close / power button / idle
    lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
    lipc-set-prop com.lab126.appmgrd stop "$APP_ID" 2>/dev/null || true
    sleep 1
    OUT=$(lipc-set-prop com.lab126.appmgrd start "app://$APP_ID" 2>&1)
    echo "START_OUT=$OUT" >> "$LOG" 2>&1
    # Re-apply after app launch in case powerd/pillow restores saved brightness
    sleep 3
    turn_off_frontlight
    lipc-set-prop com.lab126.powerd preventScreenSaver 0 2>/dev/null || true
) </dev/null >/dev/null 2>&1 &

exit 0
