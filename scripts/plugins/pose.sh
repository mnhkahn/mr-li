#!/usr/bin/env bash
# Optional local pose experiment; no account or model-provider key is needed.
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=../lib/common.sh
source "$SCRIPT_DIR/../lib/common.sh"

ROOT="$(mrli_root "$0")"
DATA_DIR="$(mrli_data_dir "$ROOT")"
MODELS_DIR="$DATA_DIR/pose-models"
RUNTIME_CACHE_DIR="$DATA_DIR/pose-runtime"
RUNTIME="$ROOT/bin/lib/libonnxruntime.1.18.0.dylib"
RUNTIME_SHA=48f4efe527e79f5315d1bdf5accb4b17fcb6f4b49b8ee4410f876619d28b7cf4
POSE_BIN="$ROOT/bin/mr-li-pose"

TEMP_MODEL=""
RUNTIME_TEMP=""
cleanup() {
  if [[ -n "$TEMP_MODEL" && -f "$TEMP_MODEL" ]]; then /bin/rm -f -- "$TEMP_MODEL"; fi
  if [[ -n "$RUNTIME_TEMP" && -d "$RUNTIME_TEMP" ]]; then /bin/rm -rf -- "$RUNTIME_TEMP"; fi
}
trap cleanup EXIT

usage() {
  cat <<'EOF'
用法：scripts/plugins/pose.sh <command> [args...]

命令：
  install [--build]     下载并校验 YOLOX/RTMPose-M 模型、ONNX Runtime 与本地姿态程序
  uninstall [--purge]   清理模型与运行库缓存（--purge 同时删除 bin/mr-li-pose 与 bin/lib/libonnxruntime）
  status                查看姿态模型、ONNX Runtime 与 mr-li-pose 状态
  -h, --help            显示帮助信息
EOF
}

install_model() {
  local model_name="$1" model_sha="$2" archive_sha="$3" model_url="$4"
  local dest="$MODELS_DIR/$model_name"
  if mrli_sha256_verify "$dest" "$model_sha"; then return; fi
  RUNTIME_TEMP="$(mktemp -d "$DATA_DIR/pose-download.XXXXXX")"
  if mrli_sha256_verify "$ROOT/models/$model_name" "$model_sha"; then
    cp "$ROOT/models/$model_name" "$RUNTIME_TEMP/model.onnx"
  else
    curl -fL --connect-timeout 10 --max-time 300 "$model_url" -o "$RUNTIME_TEMP/model.zip"
    mrli_sha256_verify "$RUNTIME_TEMP/model.zip" "$archive_sha" || { echo '模型压缩包校验失败。' >&2; exit 1; }
    python3 - "$RUNTIME_TEMP/model.zip" "$RUNTIME_TEMP/model.onnx" <<'PYMODEL'
import zipfile,sys
with zipfile.ZipFile(sys.argv[1]) as z:
    names=[n for n in z.namelist() if n.endswith('/end2end.onnx') or n=='end2end.onnx']
    assert len(names)==1,'模型文件数量不兼容'
    with open(sys.argv[2],'wb') as out:out.write(z.read(names[0]))
PYMODEL
  fi
  mrli_sha256_verify "$RUNTIME_TEMP/model.onnx" "$model_sha" || { echo '模型文件校验失败。' >&2; exit 1; }
  mv "$RUNTIME_TEMP/model.onnx" "$dest"
  /bin/rm -rf -- "$RUNTIME_TEMP"
  RUNTIME_TEMP=""
}

cmd_install() {
  local force_build=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --build) force_build=1; shift ;;
      -h|--help) usage; return 0 ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  cd "$ROOT"
  mkdir -p "$MODELS_DIR"

  install_model rtmpose-m-halpe26.onnx 26f3a19e61304a600dfb82d1001d41d24343b89fc70a33ffc84657e0b0bf2ecf 55b81170e236040b59fc792ad0a8315301ac4c079a3bdb1095d838aad3088d18 https://download.openmmlab.com/mmpose/v1/projects/rtmposev1/onnx_sdk/rtmpose-m_simcc-body7_pt-body7-halpe26_700e-256x192-4d3e73dd_20230605.zip
  install_model yolox-tiny-person.onnx ceb11c07298f95c50d7c5abeb906d03340c85f23aa79e3e66966e7fb6c307250 36e09ca555916253fa1b5d51bec01e48e98e1f0af966c51ce3e844d8c8fc4cfc https://download.openmmlab.com/mmpose/v1/projects/rtmposev1/onnx_sdk/yolox_tiny_8xb8-300e_humanart-6f3252f9.zip

  # This deployment is Intel macOS 12; use a CPU runtime built for macOS 11+.
  [[ "$(uname -s)-$(uname -m)" == Darwin-x86_64 ]] || { echo '当前姿态试验包仅提供 Intel macOS 运行库。' >&2; exit 1; }
  if ! mrli_sha256_verify "$RUNTIME" "$RUNTIME_SHA"; then
    RUNTIME_TEMP="$(mktemp -d "$DATA_DIR/ort-install.XXXXXX")"
    curl -fL --connect-timeout 10 --max-time 300 https://github.com/microsoft/onnxruntime/releases/download/v1.18.0/onnxruntime-osx-x86_64-1.18.0.tgz -o "$RUNTIME_TEMP/runtime.tgz"
    mrli_sha256_verify "$RUNTIME_TEMP/runtime.tgz" 3af96893675b295e5e0eb886f470de585089f92f9950158d042fbc02b44ed101 || { echo '运行库下载校验失败。' >&2; exit 1; }
    python3 - "$RUNTIME_TEMP/runtime.tgz" "$RUNTIME_TEMP/runtime.dylib" <<'PYORT'
import tarfile,sys
with tarfile.open(sys.argv[1]) as t:
    m=t.getmember('onnxruntime-osx-x86_64-1.18.0/lib/libonnxruntime.1.18.0.dylib')
    with t.extractfile(m) as src,open(sys.argv[2],'wb') as out:out.write(src.read())
    from pathlib import Path
    for name in ['LICENSE','ThirdPartyNotices.txt']:
        m=t.getmember('onnxruntime-osx-x86_64-1.18.0/'+name)
        with t.extractfile(m) as src:
            Path(sys.argv[2]).parent.joinpath('ONNXRUNTIME-'+name).write_bytes(src.read())
PYORT
    mrli_sha256_verify "$RUNTIME_TEMP/runtime.dylib" "$RUNTIME_SHA" || { echo '运行库文件校验失败。' >&2; exit 1; }
    mkdir -p "$(dirname "$RUNTIME")"
    mv "$RUNTIME_TEMP/runtime.dylib" "$RUNTIME"
    cp "$RUNTIME_TEMP/ONNXRUNTIME-"* "$(dirname "$RUNTIME")/"
    /bin/rm -rf -- "$RUNTIME_TEMP"
    RUNTIME_TEMP=""
  fi
  if [[ "$force_build" == 1 || ! -x "$POSE_BIN" ]]; then
    if [[ -f "$ROOT/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
      cargo build --locked --release --features pose --bin mr-li-pose
      mkdir -p "$ROOT/bin"
      cp "$ROOT/target/release/mr-li-pose" "$POSE_BIN"
    elif [[ ! -x "$POSE_BIN" ]]; then
      echo '缺少姿态工作程序，请安装包含 bin/mr-li-pose 的对应架构构建包。' >&2
      exit 1
    fi
  fi
  echo 'YOLOX 人体检测、RTMPose-M 姿态模型和本地程序已准备好。飞书使用 /posture 做单次背面姿态检查。'
  echo 'MR_LI_POSE_ROI 默认留空，整图自动找人；可选 x,y,width,height 限制候选人区域。'
}

cmd_uninstall() {
  local purge=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) purge=1; shift ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  rm -rf "$MODELS_DIR" "$RUNTIME_CACHE_DIR"
  if (( purge == 1 )); then
    rm -f "$RUNTIME" "$ROOT/bin/lib/ONNXRUNTIME-"* "$POSE_BIN"
    echo "已清理姿态模型、运行库缓存及本地二进制（${MODELS_DIR}、${RUNTIME_CACHE_DIR}、${POSE_BIN}）。"
  else
    echo "已清理姿态模型与运行库缓存（${MODELS_DIR}、${RUNTIME_CACHE_DIR}）。如需一并删除二进制请追加 --purge。"
  fi
}

cmd_status() {
  local m1="missing" m2="missing" ort="missing" bin="missing"
  [[ -f "$MODELS_DIR/rtmpose-m-halpe26.onnx" ]] && m1="ok"
  [[ -f "$MODELS_DIR/yolox-tiny-person.onnx" ]] && m2="ok"
  [[ -f "$RUNTIME" ]] && ort="ok"
  [[ -x "$POSE_BIN" ]] && bin="ok"
  echo "pose: rtmpose=$m1 yolox=$m2 ort=$ort bin=$bin (models: $MODELS_DIR)"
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
