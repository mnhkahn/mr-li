#!/bin/bash
# 预生成固定短语的克隆音色到 resource/voice/，运行时直接播放，无需逐句合成。
# 需在装有本地克隆引擎（.data/local-tts）和参考音频的 Mac mini 上运行。
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
OUT="$ROOT/resource/voice"
mkdir -p "$OUT"

generate() {
  local id="$1" text="$2"
  local cached
  # local-voice.sh prints the wav path first, then engine diagnostics.
  cached=$(printf '%s' "$text" | "$ROOT/scripts/local-voice.sh" --cache-only | head -1)
  if [[ ! -f "$cached" ]]; then
    echo "合成失败：$id ($text)" >&2
    exit 1
  fi
  cp "$cached" "$OUT/$id.wav"
  printf '%s.wav %s字节数 %s\n' "$id" "$(wc -c < "$OUT/$id.wav" | tr -d ' ')" "$text"
}

generate wake "我在，请说。"
generate goodbye "好的，再见。"
generate rate-limited "我听到了，但当前模型限流了，请稍后再试。"
generate failure "我听到了，但这次处理失败了，请稍后再试。"
generate private-notice "私人通知。"
generate system-news "系统新闻。"
# 与 src/speech.rs 的 WELCOME_HOME 保持一致，由欢迎回家触发（src/welcome.rs）。
generate welcome-home "欢迎回家，一路辛苦了！忙了一整天，到这里就先把工作放下吧。先喝口水，换双鞋，好好歇一歇。孩子今天的表现我都记着呢，想听汇报随时叫我。家里一切都好，安心休息。"
echo "DONE resource/voice"
