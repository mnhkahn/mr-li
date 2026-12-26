#!/usr/bin/env bash
# Setup and manage the local lightweight intent-router (llama-server + Qwen2.5-0.5B-Instruct).
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=../lib/common.sh
source "$SCRIPT_DIR/../lib/common.sh"

ROOT="$(mrli_root "$0")"
ENV_FILE="${MR_LI_ENV:-$ROOT/.env}"
DATA_DIR="$(mrli_data_dir "$ROOT")"
BIN_DIR="$DATA_DIR/bin"
MODEL_DIR="$DATA_DIR/models"
LOG_FILE="$DATA_DIR/llama-server.log"
PID_FILE="$DATA_DIR/llama-server.pid"

SERVER_BIN="$BIN_DIR/llama-server"
MODEL_NAME="$(mrli_read_env MR_LI_LOCAL_MODEL_NAME "Qwen2.5-0.5B-Instruct-Q4_K_M.gguf" "$ENV_FILE")"
MODEL_PATH="$MODEL_DIR/$MODEL_NAME"
MODEL_URL="$(mrli_read_env MR_LI_LOCAL_MODEL_URL "https://hf-mirror.com/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/main/qwen2.5-0.5b-instruct-q4_k_m.gguf" "$ENV_FILE")"

HOST="$(mrli_read_env MR_LI_LOCAL_ROUTER_HOST "127.0.0.1" "$ENV_FILE")"
PORT="$(mrli_read_env MR_LI_LOCAL_ROUTER_PORT "18080" "$ENV_FILE")"
CTX_SIZE="$(mrli_read_env MR_LI_LOCAL_ROUTER_CTX "1024" "$ENV_FILE")"
THREADS="$(mrli_read_env MR_LI_LOCAL_ROUTER_THREADS "4" "$ENV_FILE")"

usage() {
  cat <<'EOF'
用法：scripts/plugins/local-router.sh <command> [args...]

命令：
  setup                 下载模型、安装 llama-server 并启动服务
  install               仅下载模型与安装 llama-server
  uninstall [--purge]   停止服务并删除 llama-server（--purge 一并删除模型与日志）
  start|stop|restart    启动/停止/重启 llama-server
  status                查看本地意图路由服务状态
  -h, --help            显示帮助信息
EOF
}

ensure_model() {
  mkdir -p "$MODEL_DIR"
  if [[ -s "$MODEL_PATH" ]]; then
    echo "[ok] 模型已存在: $MODEL_PATH"
    return 0
  fi
  echo "[download] 正在下载模型: $MODEL_NAME"
  local tmp="$MODEL_PATH.part"
  curl -fL --retry 3 --progress-bar -C - -o "$tmp" "$MODEL_URL"
  mv "$tmp" "$MODEL_PATH"
  echo "[ok] 模型下载完成: $MODEL_PATH"
}

ensure_server_bin() {
  mkdir -p "$BIN_DIR"
  if [[ -x "$SERVER_BIN" ]]; then
    echo "[ok] llama-server 已存在: $SERVER_BIN"
    return 0
  fi
  if command -v llama-server >/dev/null 2>&1; then
    ln -sf "$(command -v llama-server)" "$SERVER_BIN"
    echo "[ok] 已复用系统 llama-server: $(command -v llama-server)"
    return 0
  fi
  echo "[build] 未检测到 llama-server，开始从源码编译单文件版本..."
  local work="/tmp/mr-li-llama.cpp"
  rm -rf "$work"
  git clone --depth 1 https://github.com/ggml-org/llama.cpp.git "$work"
  local jobs
  jobs="$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 4)"
  local metal_flag="OFF"
  if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" ]]; then
    metal_flag="ON"
  fi
  cmake -S "$work" -B "$work/build" \
    -DBUILD_SHARED_LIBS=OFF \
    -DGGML_METAL="$metal_flag" \
    -DLLAMA_CURL=OFF \
    -DLLAMA_BUILD_TESTS=OFF \
    -DLLAMA_BUILD_EXAMPLES=OFF
  cmake --build "$work/build" --target llama-server -j "$jobs"
  cp "$work/build/bin/llama-server" "$SERVER_BIN"
  chmod +x "$SERVER_BIN"
  rm -rf "$work"
  echo "[ok] llama-server 编译完成: $SERVER_BIN"
}

is_running() {
  if [[ -f "$PID_FILE" ]]; then
    local pid
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      return 0
    fi
  fi
  curl -sf --max-time 2 "http://$HOST:$PORT/health" >/dev/null 2>&1
}

start_server() {
  if is_running; then
    echo "[ok] llama-server 已在运行 (http://$HOST:$PORT)"
    return 0
  fi
  [[ -x "$SERVER_BIN" ]] || { echo "缺少 ${SERVER_BIN}，请先运行 install" >&2; exit 1; }
  [[ -s "$MODEL_PATH" ]] || { echo "缺少 ${MODEL_PATH}，请先运行 install" >&2; exit 1; }
  mkdir -p "$DATA_DIR"
  nohup "$SERVER_BIN" \
    -m "$MODEL_PATH" \
    --host "$HOST" --port "$PORT" \
    -c "$CTX_SIZE" -t "$THREADS" \
    >>"$LOG_FILE" 2>&1 &
  echo $! > "$PID_FILE"
  for _ in $(seq 1 30); do
    if curl -sf --max-time 2 "http://$HOST:$PORT/health" >/dev/null 2>&1; then
      echo "[ok] llama-server 已启动: http://$HOST:$PORT (pid $(cat "$PID_FILE"))"
      return 0
    fi
    sleep 0.5
  done
  echo "[warn] llama-server 启动超时，请查看日志: $LOG_FILE" >&2
  exit 1
}

stop_server() {
  if [[ -f "$PID_FILE" ]]; then
    local pid
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      echo "[ok] 已停止 llama-server (pid $pid)"
    fi
    rm -f "$PID_FILE"
  else
    echo "[ok] 未找到 PID 文件"
  fi
}

cmd_uninstall() {
  local purge=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) purge=1; shift ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  stop_server
  rm -f "$SERVER_BIN" "$PID_FILE"
  if (( purge == 1 )); then
    rm -f "$MODEL_PATH" "$MODEL_PATH.part" "$LOG_FILE"
    echo "[ok] 已卸载 llama-server 并清理模型与日志（${MODEL_PATH}、${LOG_FILE}）"
  else
    echo "[ok] 已卸载 llama-server（${SERVER_BIN}）；模型已保留在 ${MODEL_PATH}，如需一并删除请追加 --purge。"
  fi
}

status_server() {
  local bin_s="missing" model_s="missing"
  [[ -x "$SERVER_BIN" ]] && bin_s="ok"
  [[ -s "$MODEL_PATH" ]] && model_s="ok"
  if is_running; then
    echo "[running] http://$HOST:$PORT bin=$bin_s model=$model_s (log: $LOG_FILE)"
  else
    echo "[stopped] http://$HOST:$PORT bin=$bin_s model=$model_s"
  fi
}

case "${1:-setup}" in
  setup)
    ensure_model
    ensure_server_bin
    start_server
    ;;
  install)
    ensure_model
    ensure_server_bin
    ;;
  uninstall)
    shift
    cmd_uninstall "$@"
    ;;
  start)
    start_server
    ;;
  stop)
    stop_server
    ;;
  restart)
    stop_server
    start_server
    ;;
  status)
    status_server
    ;;
  -h|--help|help)
    usage
    ;;
  *)
    usage >&2
    exit 2
    ;;
esac
