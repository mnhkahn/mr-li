#!/bin/sh
# Safe, rootfs-untouched custom screensaver manager for Kindle PW3 (5.16.x).
# Supports:
#   screensaver.sh          - apply local PNGs from /mnt/us/extensions/WebLaunch/screensavers/
#   screensaver.sh sync     - download latest wallpapers over Wi-Fi from mr-li server, then apply
#   screensaver.sh restore  - unmount and revert to stock Amazon screensavers
#
# Always copies PNGs into /var/tmp/mrli_screensavers/ (tmpfs) before bind-mounting onto
# /usr/share/blanket/screensaver so USB mass-storage unmounting of /mnt/us is never blocked.

APP_DIR="/mnt/us/extensions/WebLaunch"
SRC_DIR="$APP_DIR/screensavers"
TMP_DIR="/var/tmp/mrli_screensavers"
DL_DIR="/var/tmp/mrli_screensavers_dl"
LOCK_DIR="/var/tmp/mrli_screensavers.lock"
TARGET="/usr/share/blanket/screensaver"
LOG="$APP_DIR/screensaver.log"
DEFAULT_URL="http://192.168.1.12:18081/kindle"

log() {
    echo "$(date) $*" >> "$LOG" 2>&1
}

is_mounted() {
    grep -q " $TARGET " /proc/mounts 2>/dev/null
}

fetch_to_file() {
    _url="$1"
    _out="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --connect-timeout 5 --max-time 25 "$_url" -o "$_out" 2>> "$LOG"
        return $?
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 20 -O "$_out" "$_url" 2>> "$LOG"
        return $?
    fi
    log "neither curl nor wget available"
    return 1
}

resolve_base_url() {
    _raw="$DEFAULT_URL"
    if [ -f "$APP_DIR/url.txt" ]; then
        _line=$(head -n 1 "$APP_DIR/url.txt" | tr -d "\r\n ")
        [ -n "$_line" ] && _raw="$_line"
    fi
    # Strip trailing /kindle or path to get http://host:port
    printf '%s' "$_raw" | sed 's|^\(https\{0,1\}://[^/]*\).*|\1|'
}

sync_from_server() {
    if ! mkdir "$LOCK_DIR" 2>/dev/null; then
        # Stale lock older than 5 minutes -> remove and continue
        if [ -n "$(find "$LOCK_DIR" -maxdepth 0 -mmin +5 2>/dev/null)" ]; then
            rmdir "$LOCK_DIR" 2>/dev/null || true
            mkdir "$LOCK_DIR" 2>/dev/null || return 0
        else
            return 0
        fi
    fi
    trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT INT TERM

    _base=$(resolve_base_url)
    _manifest="/var/tmp/mrli_ss_manifest.txt"
    if ! fetch_to_file "$_base/kindle/api/wallpapers.txt" "$_manifest"; then
        log "sync skipped: failed to fetch manifest from $_base"
        rm -f "$_manifest"
        return 1
    fi

    _remote_ver=$(sed -n '1s/^VERSION[[:space:]]*//p' "$_manifest" | tr -d "\r\n ")
    _local_ver=""
    if [ -f "$SRC_DIR/.version" ]; then
        _local_ver=$(head -n 1 "$SRC_DIR/.version" | tr -d "\r\n ")
    fi

    if [ -n "$_remote_ver" ] && [ "$_remote_ver" = "$_local_ver" ]; then
        log "sync up-to-date version=$_remote_ver"
        rm -f "$_manifest"
        return 0
    fi

    rm -rf "$DL_DIR"
    mkdir -p "$DL_DIR"
    _dl_count=0
    while IFS= read -r _name; do
        _name=$(printf '%s' "$_name" | tr -d "\r\n ")
        [ -z "$_name" ] && continue
        case "$_name" in
            VERSION*|*/*|*..*|.*) continue ;;
            *.png) ;;
            *) continue ;;
        esac
        if fetch_to_file "$_base/kindle/api/wallpapers/$_name" "$DL_DIR/$_name"; then
            if [ -s "$DL_DIR/$_name" ]; then
                _dl_count=$((_dl_count + 1))
            else
                rm -f "$DL_DIR/$_name"
            fi
        fi
    done < "$_manifest"
    rm -f "$_manifest"

    if [ "$_dl_count" -eq 0 ]; then
        log "sync aborted: downloaded 0 files"
        rm -rf "$DL_DIR"
        return 1
    fi

    mkdir -p "$SRC_DIR"
    rm -f "$SRC_DIR"/*.png 2>/dev/null || true
    cp "$DL_DIR"/*.png "$SRC_DIR"/ 2>/dev/null || true
    printf '%s\n' "$_remote_ver" > "$SRC_DIR/.version"
    rm -rf "$DL_DIR"
    log "synced $_dl_count wallpapers version=$_remote_ver from $_base"
    return 0
}

if [ "${1:-}" = "restore" ]; then
    if is_mounted; then
        umount "$TARGET" 2>> "$LOG" || umount -l "$TARGET" 2>> "$LOG" || true
        log "unmounted custom screensavers"
    fi
    rm -rf "$TMP_DIR"
    exit 0
fi

if [ "${1:-}" = "sync" ]; then
    sync_from_server || true
fi

if [ ! -d "$SRC_DIR" ]; then
    log "no screensavers dir: $SRC_DIR"
    exit 0
fi

# Check if there is at least one PNG (excluding macOS AppleDouble ._*)
HAS_PNG=0
for _f in "$SRC_DIR"/*.png; do
    [ -f "$_f" ] || continue
    case "$(basename "$_f")" in
        ._*) continue ;;
    esac
    HAS_PNG=1
    break
done

if [ "$HAS_PNG" -eq 0 ]; then
    log "no custom png files in $SRC_DIR"
    exit 0
fi

# Unmount first if already mounted so we can inspect the real stock directory
if is_mounted; then
    umount "$TARGET" 2>> "$LOG" || umount -l "$TARGET" 2>> "$LOG" || true
fi

if [ ! -d "$TARGET" ]; then
    log "target dir not found: $TARGET"
    exit 1
fi

# Detect stock screensaver filename prefix (e.g. bg_ss, bg_medium_ss, bg_xsmall_ss)
PREFIX=""
for _s in "$TARGET"/bg_*ss00.png "$TARGET"/bg_ss00.png; do
    if [ -f "$_s" ]; then
        _base=$(basename "$_s")
        PREFIX="${_base%00.png}"
        break
    fi
done
[ -z "$PREFIX" ] && PREFIX="bg_ss"

rm -rf "$TMP_DIR"
mkdir -p "$TMP_DIR"

# Copy non-screensaver stock assets (if any) and collect all stock screensaver names
STOCK_NAMES=""
for _s in "$TARGET"/*; do
    [ -f "$_s" ] || continue
    _base=$(basename "$_s")
    case "$_base" in
        "${PREFIX}"[0-9][0-9].png|bg_*ss[0-9][0-9].png|bg_ss[0-9][0-9].png)
            STOCK_NAMES="$STOCK_NAMES $_base"
            ;;
        *)
            cp "$_s" "$TMP_DIR/$_base" 2>/dev/null || true
            ;;
    esac
done

# Copy custom wallpapers once into tmpfs, then hardlink across all stock slots
# so blanket never hits a missing index even without restarting blanket.
CUSTOM_COUNT=0
for _f in "$SRC_DIR"/*.png; do
    [ -f "$_f" ] || continue
    case "$(basename "$_f")" in
        ._*) continue ;;
    esac
    cp "$_f" "$TMP_DIR/.custom_${CUSTOM_COUNT}.png"
    CUSTOM_COUNT=$((CUSTOM_COUNT + 1))
done

chmod 644 "$TMP_DIR"/.custom_*.png 2>/dev/null || true

IDX=0
if [ -n "$STOCK_NAMES" ]; then
    for _name in $STOCK_NAMES; do
        _pick=$((IDX % CUSTOM_COUNT))
        ln "$TMP_DIR/.custom_${_pick}.png" "$TMP_DIR/$_name" 2>/dev/null || cp "$TMP_DIR/.custom_${_pick}.png" "$TMP_DIR/$_name"
        IDX=$((IDX + 1))
    done
else
    while [ "$IDX" -lt "$CUSTOM_COUNT" ]; do
        NUM=$(printf "%02d" "$IDX")
        ln "$TMP_DIR/.custom_${IDX}.png" "$TMP_DIR/${PREFIX}${NUM}.png" 2>/dev/null || cp "$TMP_DIR/.custom_${IDX}.png" "$TMP_DIR/${PREFIX}${NUM}.png"
        IDX=$((IDX + 1))
    done
fi

rm -f "$TMP_DIR"/.custom_*.png 2>/dev/null || true

if mount -o bind "$TMP_DIR" "$TARGET" 2>> "$LOG"; then
    log "mounted $CUSTOM_COUNT custom screensavers across $IDX slots (prefix=$PREFIX) onto $TARGET"
else
    log "failed to bind-mount $TMP_DIR onto $TARGET"
    exit 1
fi

exit 0
