#!/bin/bash
# 拉取 esp32-toolbox，并把台灯 HA 包和自定义集成同步到 HA 配置目录。
# 桥接（ha_reload）和 HA 都跑在 Mac mini 上，所以默认在本机执行；
# 在别的电脑上手动试跑时设置 MR_LI_SYNC_VIA_MACMINI=1，会通过 macmini 命令在 Mac mini 上执行。
# 首次运行会自动 clone。只同步 HA 配置里已存在的 packages/mr_li_*.yaml，不会新增可选包（如 mr_li_light.yaml）。
# 最后一行输出机器可读结果：SYNC packages_changed=0|1 component_changed=0|1
set -eu

body() {
cat <<'REMOTE'
set -eu
REPO="${HA_TOOLBOX_REPO:-https://github.com/mnhkahn/esp32-toolbox.git}"
T="${HA_TOOLBOX_DIR:-$HOME/code/esp32-toolbox}"
SRC="$T/firmware/desk-lamp/home-assistant"
C="${HA_CONFIG_DIR:-$HOME/Services/home-assistant/config}"

if [ ! -d "$T/.git" ]; then
  mkdir -p "$(dirname "$T")"
  git clone --quiet "$REPO" "$T"
else
  git -C "$T" pull --ff-only --quiet
fi
echo "toolbox $(git -C "$T" rev-parse --short HEAD)"

pkg=0
for f in "$C"/packages/mr_li_*.yaml; do
  [ -e "$f" ] || continue
  s="$SRC/$(basename "$f")"
  [ -f "$s" ] || continue
  if ! cmp -s "$s" "$f"; then
    cp "$s" "$f"
    echo "updated packages/$(basename "$f")"
    pkg=1
  fi
done

comp=0
if [ -d "$C/custom_components/mr_li_esp32_lan" ]; then
  changes=$(rsync -ai --delete --exclude __pycache__ \
    "$SRC/custom_components/mr_li_esp32_lan/" "$C/custom_components/mr_li_esp32_lan/" | wc -l | tr -d ' ')
  if [ "$changes" != "0" ]; then
    echo "updated custom_components/mr_li_esp32_lan"
    comp=1
  fi
fi
echo "SYNC packages_changed=$pkg component_changed=$comp"
REMOTE
}

if [ "${MR_LI_SYNC_VIA_MACMINI:-0}" = "1" ]; then
  MACMINI="${MR_LI_MACMINI:-$HOME/.local/bin/macmini}"
  [ -x "$MACMINI" ] || MACMINI=macmini
  body | "$MACMINI" 'bash -s'
else
  body | bash -s
fi
