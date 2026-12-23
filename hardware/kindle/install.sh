#!/bin/bash
# Sync Kindle KUAL WebLaunch extension to a USB-mounted Kindle.
# Usage: hardware/kindle/install.sh [kindle_mount_path] [dashboard_url]

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "$0")" && pwd)"
MOUNT="${1:-/Volumes/Kindle}"
URL_OVERRIDE="${2:-}"

if [[ ! -d "$MOUNT" ]]; then
  echo "未检测到 Kindle 挂载目录：$MOUNT" >&2
  echo "请先用 USB 线将 Kindle 连接到电脑，或传入自定义挂载路径。" >&2
  exit 1
fi

TARGET="$MOUNT/extensions/WebLaunch"
mkdir -p "$TARGET/bin"

cp "$ROOT/WebLaunch/menu.json" "$TARGET/menu.json"
cp "$ROOT/WebLaunch/url.txt" "$TARGET/url.txt"
cp "$ROOT/WebLaunch/settings.js" "$TARGET/settings.js"
cp "$ROOT/WebLaunch/bin/"* "$TARGET/bin/"
rm -f "$TARGET/bin/night_sleep.sh"

if [[ -d "$ROOT/WebLaunch/screensavers" ]]; then
  mkdir -p "$TARGET/screensavers"
  rm -f "$TARGET/screensavers/"*.png 2>/dev/null || true
  cp "$ROOT/WebLaunch/screensavers/"*.png "$TARGET/screensavers/" 2>/dev/null || true
  rm -f "$TARGET/screensavers"/._* 2>/dev/null || true
fi

if [[ -n "$URL_OVERRIDE" ]]; then
  printf '%s\n' "$URL_OVERRIDE" > "$TARGET/url.txt"
  printf 'var settings = { url: "%s" };\n' "$URL_OVERRIDE" > "$TARGET/settings.js"
fi

chmod +x "$TARGET/bin/"*.sh
rm -f "$TARGET"/._* "$TARGET/bin"/._* 2>/dev/null || true
sync

echo "已安装到：$TARGET"
echo "目标地址：$(head -n 1 "$TARGET/url.txt")"
echo "请在访达推出 Kindle 后，在 KUAL 中点击 HA Dashboard (Fullscreen)。"
