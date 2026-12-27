#!/usr/bin/env bash
# Configure camera paths without reading secrets aloud or changing Homebridge accounts.
set -euo pipefail
set +x
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=../lib/common.sh
source "$SCRIPT_DIR/../lib/common.sh"

ROOT="$(mrli_root "$0")"
ENV_FILE="${MR_LI_ENV:-$ROOT/.env}"

usage() {
  cat <<'EOF'
用法：scripts/plugins/camera.sh <command> [args...]

命令：
  install               交互式配置摄像头（Homebridge config.json、米家 did、FFmpeg）并写入 .env
  uninstall [--purge]   安全移除 .env 中的摄像头配置键（不影响其他密钥）
  status                查看摄像头配置状态
  -h, --help            显示帮助信息
EOF
}

ask() {
  printf '%s [%s]: ' "$1" "$2"
  IFS= read -r REPLY
  REPLY="${REPLY:-$2}"
}

cmd_install() {
  cd "$ROOT"
  [[ -t 0 && -f "$ENV_FILE" ]] || { echo '请先运行 init.sh，再在交互终端运行本脚本。' >&2; exit 1; }
  ask 'Homebridge 当前使用的 config.json 绝对路径' "$HOME/.homebridge-server/config.json"
  local camera_home_config="$REPLY"
  [[ "$camera_home_config" == /* && -f "$camera_home_config" ]] || { echo '配置文件不存在。' >&2; exit 1; }
  ask '摄像头设备 ID（米家 did，仅数字）' ''
  local camera_device_id="$REPLY"
  [[ "$camera_device_id" =~ ^[0-9]{1,24}$ ]] || { echo '设备 ID 必须是 1–24 位数字。' >&2; exit 1; }
  ask '兼容当前 macOS 的 FFmpeg 绝对路径' "$HOME/.local/opt/ffmpeg-homebridge-2.1.0/ffmpeg"
  local camera_ffmpeg="$REPLY"
  [[ "$camera_ffmpeg" == /* && -x "$camera_ffmpeg" ]] || { echo 'FFmpeg 路径不可执行。' >&2; exit 1; }
  "$camera_ffmpeg" -version >/dev/null 2>&1 || { echo '此 FFmpeg 与系统不兼容。' >&2; exit 1; }
  python3 - "$ENV_FILE" "$camera_home_config" "$camera_device_id" "$camera_ffmpeg" <<'PY'
from pathlib import Path
import json, sys
env_file, home, did, ffmpeg = sys.argv[1:]
config = json.loads(Path(home).read_text())
if not any(p.get('platform') == 'XiaomiGo2rtc' for p in config.get('platforms', [])):
    raise SystemExit('请先在 Homebridge 安装并配置 homebridge-xiaomi-go2rtc。')
values = {'MR_LI_HOMEBRIDGE_CONFIG': home, 'MR_LI_CAMERA_DID': did, 'MR_LI_FFMPEG_BIN': ffmpeg}
p = Path(env_file)
lines = [line for line in p.read_text().splitlines() if line.split('=', 1)[0].strip() not in values]
def quote(value):
    return '"' + value.replace('\\', '\\\\').replace('"', '\\"').replace('$', '\\$') + '"'
lines.extend(k + '=' + quote(v) for k, v in values.items())
temp = p.parent / (p.name + '.camera-tmp')
with temp.open('x') as f:
    f.write('\n'.join(lines) + '\n')
temp.chmod(0o600)
temp.replace(p)
print('摄像头配置已写入 .env；未显示或改动现有密钥。')
PY
  echo '请在 go2rtc 页面 Add → Xiaomi 连接米家账号，再重启桥接服务。'
  echo '飞书指令：/photo 当前照片；/video 默认录 10 秒；/video 20 录 20 秒。'
}

cmd_uninstall() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) shift ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  if [[ ! -f "$ENV_FILE" ]]; then
    echo "未找到配置文件：${ENV_FILE}（无需移除摄像头配置）。"
    return 0
  fi
  python3 - "$ENV_FILE" <<'PY'
from pathlib import Path
import sys
p = Path(sys.argv[1])
keys = {'MR_LI_HOMEBRIDGE_CONFIG', 'MR_LI_CAMERA_DID', 'MR_LI_FFMPEG_BIN'}
orig_lines = p.read_text().splitlines()
new_lines = [line for line in orig_lines if line.split('=', 1)[0].strip() not in keys]
if len(new_lines) == len(orig_lines):
    print('未在配置文件中发现摄像头配置键，无需修改。')
else:
    temp = p.parent / (p.name + '.camera-tmp')
    if temp.exists():
        temp.unlink()
    with temp.open('x') as f:
        f.write(('\n'.join(new_lines) + '\n') if new_lines else '')
    temp.chmod(0o600)
    temp.replace(p)
    print('已从配置中移除摄像头配置键（MR_LI_HOMEBRIDGE_CONFIG / MR_LI_CAMERA_DID / MR_LI_FFMPEG_BIN），其他密钥保持不变。')
PY
}

cmd_status() {
  local hb did ffmpeg
  hb="$(mrli_read_env MR_LI_HOMEBRIDGE_CONFIG "" "$ENV_FILE")"
  did="$(mrli_read_env MR_LI_CAMERA_DID "" "$ENV_FILE")"
  ffmpeg="$(mrli_read_env MR_LI_FFMPEG_BIN "" "$ENV_FILE")"
  local hb_s="unset" did_s="unset" ff_s="unset"
  if [[ -n "$hb" ]]; then
    [[ -f "$hb" ]] && hb_s="ok" || hb_s="missing-file"
  fi
  [[ -n "$did" ]] && did_s="configured"
  if [[ -n "$ffmpeg" ]]; then
    [[ -x "$ffmpeg" ]] && ff_s="ok" || ff_s="not-executable"
  fi
  echo "camera: homebridge=$hb_s did=$did_s ffmpeg=$ff_s (env: $ENV_FILE)"
}

case "${1:-status}" in
  install) shift; cmd_install "$@" ;;
  uninstall) shift; cmd_uninstall "$@" ;;
  status) cmd_status ;;
  -h|--help|help) usage ;;
  *)
    usage >&2
    exit 2
    ;;
esac
