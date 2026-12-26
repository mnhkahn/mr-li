#!/usr/bin/env bash
# Local voice recognition / microphone helper setup plugin.
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=../lib/common.sh
source "$SCRIPT_DIR/../lib/common.sh"

ROOT="$(mrli_root "$0")"
DATA_DIR="$(mrli_data_dir "$ROOT")"
VOICE_DIR="$DATA_DIR/voice"
VENV_DIR="$VOICE_DIR/venv"
VOICE_BIN_DIR="$VOICE_DIR/bin"
VOICE_MODELS_DIR="$VOICE_DIR/models"

usage() {
  cat <<'EOF'
用法：scripts/plugins/voice.sh <command> [args...]

命令：
  install [args...]     创建本地语音 Python 虚拟环境、编译录音权限助手并下载语音模型
  uninstall [--purge]   清理 .data/voice 下的 venv、bin、models（--purge 删除整个 voice 数据目录）
  status                查看本地语音环境与模型状态
  -h, --help            显示帮助信息
EOF
}

cmd_install() {
  cd "$ROOT"
  mrli_clean_python_env
  local python_bin="${MR_LI_SETUP_PYTHON:-python3}"
  mkdir -p "$VOICE_DIR"
  "$python_bin" -m venv "$VENV_DIR"
  local sherpa_version=1.12.38
  # Newer wheels link CoreML symbols unavailable on the Intel deployment Mac.
  if [[ "$(uname -s)" == Darwin && "$(sw_vers -productVersion | cut -d. -f1)" -lt 15 ]]; then
    sherpa_version=1.10.46
  fi
  "$VENV_DIR/bin/python" -m pip install "sherpa-onnx==$sherpa_version" 'sounddevice==0.5.3' 'numpy>=1.23,<3'
  bash "$ROOT/scripts/build-voice-mic.sh"
  exec "$VENV_DIR/bin/python" "$ROOT/scripts/setup-voice-models.py" "$@"
}

cmd_uninstall() {
  local purge=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) purge=1; shift ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  rm -rf "$VENV_DIR" "$VOICE_BIN_DIR" "$VOICE_MODELS_DIR"
  if (( purge == 1 )); then
    rm -rf "$VOICE_DIR"
    echo "已卸载本地语音环境并清理目录：${VOICE_DIR}"
  else
    echo "已清理本地语音 venv、bin、models（位于 ${VOICE_DIR}）。如需清理全部 voice 数据请追加 --purge。"
  fi
}

cmd_status() {
  local venv_s="missing" models_s="missing" bin_s="missing"
  [[ -x "$VENV_DIR/bin/python" ]] && venv_s="ok"
  [[ -d "$VOICE_MODELS_DIR" && -n "$(ls -A "$VOICE_MODELS_DIR" 2>/dev/null || true)" ]] && models_s="ok"
  [[ -d "$VOICE_BIN_DIR" && -n "$(ls -A "$VOICE_BIN_DIR" 2>/dev/null || true)" ]] && bin_s="ok"
  echo "voice: venv=$venv_s models=$models_s bin=$bin_s (dir: $VOICE_DIR)"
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
