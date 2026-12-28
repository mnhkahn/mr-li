#!/bin/bash
set -euo pipefail
umask 077
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$ROOT"
# 在小内存机器（<= 8 GB，如 4 GB Mac mini）上限制并发编译线程数，避免触发 Swap 抖动拖垮编译速度。
if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
  MEM_BYTES="$(sysctl -n hw.memsize 2>/dev/null || echo 0)"
  if [[ "$MEM_BYTES" =~ ^[0-9]+$ ]] && (( MEM_BYTES > 0 && MEM_BYTES <= 8589934592 )); then
    export CARGO_BUILD_JOBS=2
  fi
fi
# 部署构建在 mini 上跑：并行测试会因 CPU 和端口争抢把时序敏感的语音/HA 用例误报成失败，
# 挡住发布并误播升级失败，所以未跳过时单线程跑全套。
# 设置 MR_LI_SKIP_TESTS=1 时跳过部署机重复单测（由开发机或 CI 承担），避免 4 GB 机器编两遍。
if [[ "${MR_LI_SKIP_TESTS:-0}" != 1 ]]; then
  cargo test --locked -- --test-threads=1
fi
cargo build --locked --release
if [[ "${MR_LI_BUILD_POSE:-0}" == 1 ]]; then
  if [[ "${MR_LI_SKIP_TESTS:-0}" != 1 ]]; then
    cargo test --locked --features pose --bin mr-li-pose
  fi
  cargo build --locked --release --features pose --bin mr-li-pose
fi
PLATFORM="$(uname -s)-$(uname -m)"
DEST="$ROOT/dist/mr-li-$PLATFORM"
rm -rf -- "$DEST"
mkdir -p "$DEST/bin" "$DEST/scripts"
cp target/release/mr-li "$DEST/bin/"
CYEAM_CLI_REVISION="1f049cef59204134161cac1685e3fa6aa7f936bb"
TOOLS_CACHE_DIR="$ROOT/target/tools"
CACHED_CYEAM="$TOOLS_CACHE_DIR/cyeam-homework-status-$PLATFORM-$CYEAM_CLI_REVISION"
if [[ -x "$CACHED_CYEAM" ]]; then
  cp "$CACHED_CYEAM" "$DEST/bin/cyeam-homework-status"
else
  GO_BIN="$(command -v go || true)"
  if [[ -z "$GO_BIN" && -x /usr/local/go/bin/go ]]; then
    GO_BIN=/usr/local/go/bin/go
  fi
  if [[ -z "$GO_BIN" ]]; then
    echo 'Go is required to build the Homework CLI from GitHub.' >&2
    exit 1
  fi
  mkdir -p "$TOOLS_CACHE_DIR"
  CGO_ENABLED=0 GOTOOLCHAIN=go1.25.5 GOBIN="$DEST/bin" "$GO_BIN" install \
    -trimpath -ldflags="-s -w" "github.com/mnhkahn/cyeam-cli/cmd/cyeam@$CYEAM_CLI_REVISION"
  mv "$DEST/bin/cyeam" "$DEST/bin/cyeam-homework-status"
  cp "$DEST/bin/cyeam-homework-status" "$CACHED_CYEAM.tmp.$$"
  mv "$CACHED_CYEAM.tmp.$$" "$CACHED_CYEAM"
fi
MANIFEST="$ROOT/scripts/release-manifest.txt"
[[ -f "$MANIFEST" ]] || { echo "Missing release manifest: $MANIFEST" >&2; exit 1; }
MISSING_FILES=()
while IFS= read -r rel || [[ -n "$rel" ]]; do
  [[ -z "$rel" || "$rel" == \#* ]] && continue
  if [[ ! -f "$ROOT/$rel" ]]; then
    MISSING_FILES+=("$rel")
  fi
done < "$MANIFEST"
if (( ${#MISSING_FILES[@]} > 0 )); then
  printf 'Missing files listed in %s:\n' "$MANIFEST" >&2
  printf '  %s\n' "${MISSING_FILES[@]}" >&2
  exit 1
fi
while IFS= read -r rel || [[ -n "$rel" ]]; do
  [[ -z "$rel" || "$rel" == \#* ]] && continue
  mkdir -p "$DEST/$(dirname "$rel")"
  cp "$ROOT/$rel" "$DEST/$rel"
done < "$MANIFEST"
if [[ "${MR_LI_BUILD_POSE:-0}" == 1 ]]; then
  cp target/release/mr-li-pose "$DEST/bin/"
  if [[ -f .data/pose-runtime/lib/libonnxruntime.1.18.0.dylib ]]; then
    mkdir -p "$DEST/bin/lib"
    cp .data/pose-runtime/lib/* "$DEST/bin/lib/"
  fi
  mkdir -p "$DEST/models"
  for obsolete in movenet-lightning.onnx movenet-thunder.onnx rtmpose-s-halpe26.onnx; do
    rm -f -- "$DEST/models/$obsolete"
  done
  for name in rtmpose-m-halpe26.onnx yolox-tiny-person.onnx manifest.json; do
    if [[ -f ".data/pose-models/$name" ]]; then cp ".data/pose-models/$name" "$DEST/models/"; fi
  done
fi
mkdir -p "$DEST/resource"
cp resource/feishu-replies.txt "$DEST/resource/"
cp resource/morning-mood.wav resource/morning-rain.wav resource/morning-snow.wav resource/morning-wind.wav "$DEST/resource/"
mkdir -p "$DEST/resource/voice"
cp resource/voice/*.wav "$DEST/resource/voice/"
for profile_name in example personal; do
  if [[ -d "$ROOT/profiles/$profile_name" ]]; then
    mkdir -p "$DEST/profiles/$profile_name"
    cp -R "$ROOT/profiles/$profile_name/." "$DEST/profiles/$profile_name/"
    rm -f -- "$DEST/profiles/$profile_name/.env" "$DEST/profiles/$profile_name/.env."*
  fi
done
cp README.md .env.example opencode.example.json "$DEST/"
chmod +x "$DEST/bin/mr-li" "$DEST/scripts/"*.sh "$DEST/scripts/plugins/"*.sh
python3 scripts/auto-deploy.py manifest --package "$DEST" --source "$ROOT"
COPYFILE_DISABLE=1 tar -czf "$ROOT/dist/mr-li-$PLATFORM.tar.gz" -C "$ROOT/dist" "mr-li-$PLATFORM"
echo "Built: $ROOT/dist/mr-li-$PLATFORM.tar.gz"
echo 'The binary architecture must match the deployment Mac. No secrets or conversation data are packaged.'
