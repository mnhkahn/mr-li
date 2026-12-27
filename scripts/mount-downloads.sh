#!/usr/bin/env bash
# 在当前 Mac 上挂载远程 Mac 的 Mr.Li 下载共享目录（SMB）。
# 用法：
#   scripts/mount-downloads.sh [open|mount|umount|status|install-agent|uninstall-agent|setup-server] [--host HOST] [--user USER] [--share SHARE]
#
# 配置来源优先级：命令行参数 > 环境变量 > .env > profile.json（smb_host / smb_user）
#   MR_LI_SMB_HOST   远程主机的局域网 IP 或 .local 主机名（如 192.168.1.10 或 macmini.local）
#   MR_LI_SMB_USER   远程主机的登录用户名（可选，留空由钥匙串/系统弹窗处理）
#   MR_LI_SMB_SHARE  共享名，默认 MrLiDownloads
#   MR_LI_SMB_PATH   服务端要共享的目录（仅 setup-server 用），默认 ~/TeacherLiWorkspace/downloads

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$SCRIPT_DIR/lib/common.sh"

ROOT="$(mrli_root "$0")"
ENV_FILE="${MR_LI_ENV:-$ROOT/.env}"

ACTION=""
CLI_HOST=""
CLI_USER=""
CLI_SHARE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --host)
      CLI_HOST="${2:-}"
      shift 2
      ;;
    --user)
      CLI_USER="${2:-}"
      shift 2
      ;;
    --share)
      CLI_SHARE="${2:-}"
      shift 2
      ;;
    -h|--help)
      echo "用法：$0 [open|mount|umount|status|install-agent|uninstall-agent|setup-server] [--host HOST] [--user USER] [--share SHARE]"
      exit 0
      ;;
    *)
      if [[ -z "$ACTION" ]]; then
        ACTION="$1"
        shift
      else
        echo "未知参数：$1" >&2
        exit 1
      fi
      ;;
  esac
done

ACTION="${ACTION:-open}"

read_profile_smb_field() {
  local field="$1"
  local profile_dir=""
  profile_dir="$(mrli_profile_dir "$ROOT" 2>/dev/null || true)"
  if [[ -z "$profile_dir" || ! -f "$profile_dir/profile.json" ]]; then
    return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$profile_dir/profile.json" "$field" <<'PY' 2>/dev/null || true
import json, sys
try:
    data = json.load(open(sys.argv[1], encoding="utf-8"))
except Exception:
    sys.exit(0)
val = data.get(sys.argv[2])
if not val and isinstance(data.get("integrations"), dict):
    val = data["integrations"].get(sys.argv[2])
if isinstance(val, str) and val.strip():
    print(val.strip())
PY
  fi
}

HOST="${CLI_HOST:-$(mrli_read_env MR_LI_SMB_HOST "" "$ENV_FILE")}"
if [[ -z "$HOST" ]]; then
  HOST="$(read_profile_smb_field smb_host)"
fi

USER_NAME="${CLI_USER:-$(mrli_read_env MR_LI_SMB_USER "" "$ENV_FILE")}"
if [[ -z "$USER_NAME" ]]; then
  USER_NAME="$(read_profile_smb_field smb_user)"
fi

SHARE="${CLI_SHARE:-$(mrli_read_env MR_LI_SMB_SHARE "MrLiDownloads" "$ENV_FILE")}"
MOUNT_POINT="/Volumes/${SHARE}"
LABEL="com.mrli.mount-downloads"
PLIST="$HOME/Library/LaunchAgents/${LABEL}.plist"

require_host() {
  if [[ -z "$HOST" ]]; then
    echo "请先配置 SMB 主机地址（MR_LI_SMB_HOST、.env、profile.json 或 --host）：" >&2
    echo "  export MR_LI_SMB_HOST=192.168.x.x   # 或 macmini.local" >&2
    echo "  $0 $* --host 192.168.x.x" >&2
    exit 1
  fi
}

smb_url() {
  if [[ -n "$USER_NAME" ]]; then
    echo "smb://${USER_NAME}@${HOST}/${SHARE}"
  else
    echo "smb://${HOST}/${SHARE}"
  fi
}

is_mounted() {
  mount | grep -Fq " on ${MOUNT_POINT} ("
}

smb_reachable() {
  nc -z -G 2 "$HOST" 445 >/dev/null 2>&1
}

cmd_mount() {
  local background="${1:-0}"
  require_host mount
  if is_mounted; then
    echo "已挂载：${MOUNT_POINT}"
    return 0
  fi
  if ! smb_reachable; then
    echo "无法连接 ${HOST}:445（不在同一局域网，或远程主机未开启 SMB 文件共享）" >&2
    return 1
  fi
  local url
  url="$(smb_url)"
  if [[ "$background" == "1" ]]; then
    # -g 后台挂载不抢焦点；首次需手动 mount 一次并勾选「在钥匙串中记住密码」
    open -g "$url"
  else
    open "$url"
  fi
  for _ in $(seq 1 20); do
    if is_mounted; then
      echo "挂载成功：${MOUNT_POINT}"
      return 0
    fi
    sleep 0.5
  done
  echo "已发起挂载请求（${url}）；如为首次连接，请在系统弹窗输入远程主机密码并勾选「在我的钥匙串中记住此密码」。"
}

cmd_open() {
  if ! is_mounted; then
    cmd_mount 0 || return 1
  fi
  if is_mounted; then
    open "$MOUNT_POINT"
  fi
}

cmd_umount() {
  if ! is_mounted; then
    echo "当前未挂载：${MOUNT_POINT}"
    return 0
  fi
  diskutil unmount "$MOUNT_POINT" >/dev/null 2>&1 || umount "$MOUNT_POINT"
  echo "已卸载：${MOUNT_POINT}"
}

cmd_status() {
  if is_mounted; then
    echo "挂载状态：已挂载 (${MOUNT_POINT})"
  else
    echo "挂载状态：未挂载"
  fi
  if [[ -n "$HOST" ]]; then
    if smb_reachable; then
      echo "SMB 连通：可达 (${HOST}:445)"
    else
      echo "SMB 连通：不可达 (${HOST}:445)"
    fi
  else
    echo "SMB 主机：未设置 MR_LI_SMB_HOST"
  fi
  if [[ -f "$PLIST" ]]; then
    echo "自动挂载：已安装 LaunchAgent (${LABEL})"
  else
    echo "自动挂载：未安装（按需手动挂载模式）"
  fi
}

cmd_install_agent() {
  require_host install-agent
  local self_path
  self_path="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat >"$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>${LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/bash</string>
    <string>${self_path}</string>
    <string>mount-bg</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>MR_LI_SMB_HOST</key>
    <string>${HOST}</string>
    <key>MR_LI_SMB_USER</key>
    <string>${USER_NAME}</string>
    <key>MR_LI_SMB_SHARE</key>
    <string>${SHARE}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>StartInterval</key>
  <integer>60</integer>
</dict>
</plist>
EOF
  launchctl bootout "gui/$(id -u)/${LABEL}" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST"
  echo "已启用 24 小时局域网自动挂载（每 60 秒检测一次 ${HOST}:445，离家自动跳过不卡 Finder）。"
  echo "提示：请先手动执行一次 '$0 mount' 并勾选「在我的钥匙串中记住此密码」。"
}

cmd_uninstall_agent() {
  launchctl bootout "gui/$(id -u)/${LABEL}" >/dev/null 2>&1 || true
  rm -f "$PLIST"
  echo "已停用并移除自动挂载 LaunchAgent。"
}

cmd_setup_server() {
  local dir
  dir="$(mrli_read_env MR_LI_SMB_PATH "${HOME}/TeacherLiWorkspace/downloads" "$ENV_FILE")"
  cat <<EOF
在部署机上执行以下两步即可开启 SMB 共享：

1. 创建下载目录并添加 SMB 共享点（名称 ${SHARE}）：
   mkdir -p "${dir}"
   sudo sharing -a "${dir}" -S "${SHARE}" -n "${SHARE}" -g 000

2. 确保 macOS 文件共享已开启（如未开启）：
   系统设置 -> 通用 -> 共享 -> 打开「文件共享」
   （或在终端执行：sudo launchctl load -w /System/Library/LaunchDaemons/com.apple.smbd.plist）

开启后回到当前电脑执行：
   MR_LI_SMB_HOST=<远程主机局域网IP> $0 open
EOF
}

case "$ACTION" in
  open) cmd_open ;;
  mount) cmd_mount 0 ;;
  mount-bg) cmd_mount 1 >/dev/null 2>&1 || true ;;
  umount|unmount) cmd_umount ;;
  status) cmd_status ;;
  install-agent) cmd_install_agent ;;
  uninstall-agent) cmd_uninstall_agent ;;
  setup-server) cmd_setup_server ;;
  *)
    echo "用法：$0 [open|mount|umount|status|install-agent|uninstall-agent|setup-server] [--host HOST] [--user USER] [--share SHARE]" >&2
    exit 1
    ;;
esac
