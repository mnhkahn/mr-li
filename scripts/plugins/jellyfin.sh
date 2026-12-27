#!/usr/bin/env bash
# 原生 macOS Jellyfin 家庭影院管理插件（无 Docker，适配 Intel / Apple Silicon Mac mini）。
#
# 用法：
#   scripts/plugins/jellyfin.sh install [--tarball <本地tar.gz>]   下载并安装官方 macOS 便携版与 jellyfin-ffmpeg
#   scripts/plugins/jellyfin.sh uninstall [--purge]                停止服务并清理便携安装目录（--purge 同时清理配置/数据/缓存）
#   scripts/plugins/jellyfin.sh install-ffmpeg                     安装官方 jellyfin-ffmpeg（含 ffmpeg + ffprobe）
#   scripts/plugins/jellyfin.sh optimize                           开启 Apple VideoToolbox 硬解并优化转码/扫描配置
#   scripts/plugins/jellyfin.sh run                                前台运行（供 launchd 托管使用）
#   scripts/plugins/jellyfin.sh start|stop|restart                 通过当前用户 launchd 启动/停止/重启
#   scripts/plugins/jellyfin.sh status                             查看运行状态、局域网入口与下载目录路径
#   scripts/plugins/jellyfin.sh guide                              打印首次初始化与极米/Kodi 接入指引

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=../lib/common.sh
source "$SCRIPT_DIR/../lib/common.sh"
# shellcheck source=../lib/launchd.sh
source "$SCRIPT_DIR/../lib/launchd.sh"

ROOT="$(mrli_root "$0")"
ENV_FILE="${MR_LI_ENV:-$ROOT/.env}"

WORKSPACE="$(mrli_read_env MR_LI_WORKSPACE "$ROOT" "$ENV_FILE")"
DATA_DIR="$(mrli_data_dir "$ROOT")"
DOWNLOAD_DIR="$(mrli_abs_path "$(mrli_read_env MR_LI_DOWNLOAD_DIR "downloads" "$ENV_FILE")" "$WORKSPACE")"
FFMPEG_CFG="$(mrli_read_env MR_LI_FFMPEG_BIN "ffmpeg" "$ENV_FILE")"
JELLYFIN_FFMPEG_CFG="$(mrli_read_env MR_LI_JELLYFIN_FFMPEG_BIN "" "$ENV_FILE")"
JELLYFIN_BIN_CFG="$(mrli_read_env MR_LI_JELLYFIN_BIN "" "$ENV_FILE")"
JELLYFIN_URL="$(mrli_read_env MR_LI_JELLYFIN_URL "http://127.0.0.1:8096" "$ENV_FILE")"
JELLYFIN_PUBLIC_URL="$(mrli_read_env MR_LI_JELLYFIN_PUBLIC_URL "" "$ENV_FILE")"
JELLYFIN_PROXY="$(mrli_read_env MR_LI_JELLYFIN_PROXY "" "$ENV_FILE")"

JF_HOME="$DATA_DIR/jellyfin"
JF_APP="$JF_HOME/app"
JF_FFMPEG="$JF_HOME/ffmpeg"
JF_DATA="$JF_HOME/data"
JF_CACHE="$JF_HOME/cache"
JF_CONFIG="$JF_HOME/config"
JF_LOGS="$JF_HOME/logs"
LABEL="$(mrli_service_label jellyfin)"

usage() {
  cat <<'EOF'
用法：scripts/plugins/jellyfin.sh <command> [args...]

命令：
  install [--tarball <path>]   下载并安装官方 macOS 便携版与 jellyfin-ffmpeg
  uninstall [--purge]          停止服务并删除便携安装目录（默认保留配置/缓存/数据；--purge 一并删除）
  install-ffmpeg               安装官方 jellyfin-ffmpeg（含 ffmpeg + ffprobe）
  optimize                     开启 Apple VideoToolbox 硬解并优化转码/扫描配置
  run                          前台运行（供 launchd 托管使用）
  start|stop|restart           通过当前用户 launchd 启动/停止/重启
  status                       查看运行状态、局域网入口与下载目录路径
  guide                        打印首次初始化与极米/Kodi 接入指引
  -h, --help                   显示帮助信息
EOF
}

resolve_jellyfin_bin() {
  if [[ -n "$JELLYFIN_BIN_CFG" && -f "$JELLYFIN_BIN_CFG" && -x "$JELLYFIN_BIN_CFG" ]]; then
    printf '%s' "$JELLYFIN_BIN_CFG"
    return 0
  fi
  for cand in \
    "$JF_APP/jellyfin" \
    "$JF_APP/jellyfin/jellyfin" \
    "/Applications/Jellyfin Server.app/Contents/MacOS/jellyfin" \
    "/Applications/Jellyfin.app/Contents/MacOS/jellyfin" \
    "$(command -v jellyfin 2>/dev/null || true)"; do
    if [[ -n "$cand" && -f "$cand" && -x "$cand" ]]; then
      printf '%s' "$cand"
      return 0
    fi
  done
  return 1
}

resolve_web_dir() {
  local bin="$1" dir
  dir="$(dirname "$bin")"
  for cand in \
    "$dir/jellyfin-web" \
    "$JF_APP/jellyfin-web" \
    "/Applications/Jellyfin Server.app/Contents/Resources/jellyfin-web"; do
    if [[ -d "$cand" ]]; then
      printf '%s' "$cand"
      return 0
    fi
  done
  return 1
}

has_sibling_ffprobe() {
  local bin="$1"
  [[ -n "$bin" && -x "$bin" && -x "$(dirname "$bin")/ffprobe" ]]
}

resolve_ffmpeg() {
  local cand=""
  if [[ -n "$JELLYFIN_FFMPEG_CFG" && -x "$JELLYFIN_FFMPEG_CFG" ]]; then
    printf '%s' "$JELLYFIN_FFMPEG_CFG"
    return 0
  fi
  # 优先使用自带 ffprobe 的官方 jellyfin-ffmpeg（缺少 ffprobe 会导致无法探测流信息而强制转码）
  if has_sibling_ffprobe "$JF_FFMPEG/ffmpeg"; then
    printf '%s' "$JF_FFMPEG/ffmpeg"
    return 0
  fi
  if has_sibling_ffprobe "$FFMPEG_CFG"; then
    printf '%s' "$FFMPEG_CFG"
    return 0
  fi
  cand="$(command -v ffmpeg 2>/dev/null || true)"
  if has_sibling_ffprobe "$cand"; then
    printf '%s' "$cand"
    return 0
  fi
  # 兜底：返回可用 ffmpeg（即便缺少 ffprobe）
  if [[ -x "$FFMPEG_CFG" ]]; then
    printf '%s' "$FFMPEG_CFG"
    return 0
  fi
  command -v "$FFMPEG_CFG" 2>/dev/null || printf '%s' "$cand"
}

lan_ip() {
  ipconfig getifaddr en0 2>/dev/null || ipconfig getifaddr en1 2>/dev/null || echo "127.0.0.1"
}

public_entry() {
  if [[ -n "$JELLYFIN_PUBLIC_URL" ]]; then
    printf '%s' "${JELLYFIN_PUBLIC_URL%/}"
    return
  fi
  local port
  port="$(printf '%s' "$JELLYFIN_URL" | /usr/bin/sed -n 's|.*:\([0-9][0-9]*\).*|\1|p')"
  printf 'http://%s:%s' "$(lan_ip)" "${port:-8096}"
}

cmd_install() {
  [[ "$(uname -s)" == Darwin ]] || { echo "当前脚本仅支持 macOS。" >&2; exit 1; }
  local tarball=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --tarball) tarball="${2:-}"; shift 2 ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  mkdir -p "$JF_APP" "$JF_DATA" "$JF_CACHE" "$JF_CONFIG" "$JF_LOGS" "$DOWNLOAD_DIR"

  local tmp_tar=""
  if [[ -z "$tarball" ]]; then
    local arch repo_arch base_url filename
    arch="$(uname -m)"
    case "$arch" in
      x86_64) repo_arch="amd64" ;;
      arm64)  repo_arch="arm64" ;;
      *) echo "不支持的 CPU 架构：$arch" >&2; exit 1 ;;
    esac
    base_url="https://repo.jellyfin.org/files/server/macos/latest-stable/${repo_arch}/"
    echo "正在查询官方最新 macOS (${repo_arch}) 便携版：${base_url}"
    filename="$(curl -fsSL "$base_url" \
      | /usr/bin/grep -oE 'jellyfin_[0-9][^"<>]*\.tar\.(gz|xz)' \
      | /usr/bin/grep -v '\.sha' \
      | /usr/bin/tail -n 1 || true)"
    if [[ -z "$filename" ]]; then
      echo "无法从官方镜像获取安装包文件名。也可手动下载或执行 'brew install --cask jellyfin'，或使用 --tarball <路径>。" >&2
      exit 1
    fi
    tmp_tar="$(mktemp /tmp/jellyfin-macos.XXXXXX)"
    trap 'rm -f "$tmp_tar"' EXIT
    echo "正在下载：${base_url}${filename}"
    curl -fL --progress-bar "${base_url}${filename}" -o "$tmp_tar"
    tarball="$tmp_tar"
  fi

  [[ -f "$tarball" ]] || { echo "安装包不存在：$tarball" >&2; exit 1; }
  local stage
  stage="$(mktemp -d /tmp/jellyfin-extract.XXXXXX)"
  tar -xf "$tarball" -C "$stage"
  local src_dir="$stage"
  if [[ ! -f "$src_dir/jellyfin" || ! -x "$src_dir/jellyfin" ]]; then
    local found
    found="$(/usr/bin/find "$stage" -maxdepth 3 -name jellyfin -type f -perm -111 | head -n 1 || true)"
    if [[ -n "$found" ]]; then
      src_dir="$(dirname "$found")"
    fi
  fi
  [[ -f "$src_dir/jellyfin" && -x "$src_dir/jellyfin" ]] || { rm -rf "$stage"; echo "解压后未找到 jellyfin 可执行文件。" >&2; exit 1; }

  rm -rf "$JF_APP"
  mkdir -p "$JF_APP"
  cp -R "$src_dir"/. "$JF_APP/"
  rm -rf "$stage"
  xattr -dr com.apple.quarantine "$JF_APP" 2>/dev/null || true

  echo "Jellyfin 已安装到：$JF_APP"
  cmd_install_ffmpeg || echo "警告：jellyfin-ffmpeg 自动安装失败，可稍后执行 scripts/jellyfin.sh install-ffmpeg" >&2
  cmd_guide
}

cmd_uninstall() {
  local purge=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --purge) purge=1; shift ;;
      *) echo "未知参数：$1" >&2; exit 2 ;;
    esac
  done

  cmd_stop || true
  rm -rf "$JF_APP" "$JF_FFMPEG"
  if (( purge == 1 )); then
    rm -rf "$JF_HOME"
    echo "已卸载 Jellyfin 并清理数据目录：${JF_HOME}（下载媒体目录 ${DOWNLOAD_DIR} 已保留）"
  else
    echo "已卸载 Jellyfin 便携程序（${JF_APP}、${JF_FFMPEG}）。配置、缓存与数据已保留在 ${JF_HOME}；如需一并删除请追加 --purge。"
  fi
}

cmd_install_ffmpeg() {
  [[ "$(uname -s)" == Darwin ]] || { echo "当前脚本仅支持 macOS。" >&2; exit 1; }
  local arch base_url filename tmp_tar stage src_dir found
  arch="$(uname -m)"
  case "$arch" in
    x86_64|arm64) ;;
    *) echo "不支持的 CPU 架构：$arch" >&2; exit 1 ;;
  esac

  filename=""
  base_url=""
  for series in latest-7.x latest-8.x; do
    local cand_url="https://repo.jellyfin.org/files/ffmpeg/macos/${series}/${arch}/"
    local cand_file
    cand_file="$(curl -fsSL "$cand_url" 2>/dev/null \
      | /usr/bin/grep -oE 'jellyfin-ffmpeg_[0-9][^"<>]*\.tar\.(xz|gz)' \
      | /usr/bin/grep -v '\.sha' \
      | /usr/bin/tail -n 1 || true)"
    if [[ -n "$cand_file" ]]; then
      base_url="$cand_url"
      filename="$cand_file"
      break
    fi
  done
  if [[ -z "$filename" ]]; then
    echo "无法从官方镜像获取 jellyfin-ffmpeg (${arch}) 安装包。" >&2
    return 1
  fi

  tmp_tar="$(mktemp /tmp/jellyfin-ffmpeg.XXXXXX)"
  stage="$(mktemp -d /tmp/jellyfin-ffmpeg-extract.XXXXXX)"
  trap 'rm -f "$tmp_tar"; rm -rf "$stage"' RETURN
  echo "正在下载官方 jellyfin-ffmpeg：${base_url}${filename}"
  curl -fL --progress-bar "${base_url}${filename}" -o "$tmp_tar"
  tar -xf "$tmp_tar" -C "$stage"

  src_dir="$stage"
  if [[ ! -x "$src_dir/ffmpeg" ]]; then
    found="$(/usr/bin/find "$stage" -maxdepth 3 -name ffmpeg -type f -perm -111 | head -n 1 || true)"
    if [[ -n "$found" ]]; then
      src_dir="$(dirname "$found")"
    fi
  fi
  if [[ ! -x "$src_dir/ffmpeg" || ! -x "$src_dir/ffprobe" ]]; then
    echo "解压后未找到完整的 ffmpeg + ffprobe 可执行文件。" >&2
    return 1
  fi

  rm -rf "$JF_FFMPEG"
  mkdir -p "$JF_FFMPEG"
  cp -R "$src_dir"/. "$JF_FFMPEG/"
  xattr -dr com.apple.quarantine "$JF_FFMPEG" 2>/dev/null || true

  if ! "$JF_FFMPEG/ffmpeg" -version >/dev/null 2>&1 || ! "$JF_FFMPEG/ffprobe" -version >/dev/null 2>&1; then
    echo "下载的 jellyfin-ffmpeg 无法在当前 macOS 版本运行。" >&2
    return 1
  fi
  echo "已安装 jellyfin-ffmpeg + ffprobe 到：$JF_FFMPEG"
}

cmd_optimize() {
  [[ "$(uname -s)" == Darwin ]] || { echo "当前脚本仅支持 macOS。" >&2; exit 1; }
  local ffmpeg_bin
  ffmpeg_bin="$(resolve_ffmpeg)"
  if ! has_sibling_ffprobe "$ffmpeg_bin"; then
    echo "检测到当前 ffmpeg 缺少配套 ffprobe（会导致所有影片强制转码），正在安装官方 jellyfin-ffmpeg..."
    cmd_install_ffmpeg
    ffmpeg_bin="$(resolve_ffmpeg)"
  fi

  local has_vt="false"
  if [[ -n "$ffmpeg_bin" ]] && "$ffmpeg_bin" -hwaccels 2>/dev/null | /usr/bin/grep -qw videotoolbox; then
    has_vt="true"
  fi
  local arch cpu_brand ncpu mem_bytes
  arch="$(uname -m)"
  cpu_brand="$(sysctl -n machdep.cpu.brand_string 2>/dev/null || true)"
  ncpu="$(sysctl -n hw.logicalcpu 2>/dev/null || echo 4)"
  mem_bytes="$(sysctl -n hw.memsize 2>/dev/null || echo 8589934592)"

  mkdir -p "$JF_CONFIG"
  /usr/bin/python3 - "$JF_CONFIG" "$ffmpeg_bin" "$has_vt" "$arch" "$cpu_brand" "$ncpu" "$mem_bytes" <<'PY'
import os, re, shutil, sys
import xml.etree.ElementTree as ET

cfg_dir, ffmpeg_bin, has_vt_s, arch, cpu_brand, ncpu_s, mem_s = sys.argv[1:8]
has_vt = has_vt_s == "true"
ncpu = int(ncpu_s)
mem_gb = int(mem_s) / (1024 ** 3)

hw_codecs = ["h264"]
allow_hevc_enc = False
if arch == "arm64":
    hw_codecs = ["h264", "hevc", "vp9"]
    allow_hevc_enc = True
else:
    m = re.search(r"i[3579]-(\d{4,5})", cpu_brand)
    if m and int(m.group(1)) >= 6000:
        hw_codecs = ["h264", "hevc"]

def set_text(root, tag, value):
    el = root.find(tag)
    if el is None:
        el = ET.SubElement(root, tag)
    el.text = value

enc_path = os.path.join(cfg_dir, "encoding.xml")
if os.path.exists(enc_path):
    shutil.copy2(enc_path, enc_path + ".bak")
    tree = ET.parse(enc_path)
    root = tree.getroot()
else:
    root = ET.Element("EncodingOptions")
    tree = ET.ElementTree(root)

if ffmpeg_bin:
    set_text(root, "EncoderAppPathDisplay", ffmpeg_bin)
if has_vt:
    set_text(root, "HardwareAccelerationType", "videotoolbox")
    set_text(root, "EnableHardwareEncoding", "true")
    codecs_el = root.find("HardwareDecodingCodecs")
    if codecs_el is None:
        codecs_el = ET.SubElement(root, "HardwareDecodingCodecs")
    codecs_el.clear()
    for c in hw_codecs:
        s = ET.SubElement(codecs_el, "string")
        s.text = c

set_text(root, "AllowHevcEncoding", "true" if allow_hevc_enc else "false")
set_text(root, "AllowAv1Encoding", "false")
set_text(root, "EncoderPreset", "superfast")
set_text(root, "EnableThrottling", "true")
set_text(root, "ThrottleDelaySeconds", "180")
set_text(root, "EnableSegmentDeletion", "true")
set_text(root, "SegmentKeepSeconds", "300")
set_text(root, "EnableSubtitleExtraction", "true")
set_text(root, "DownMixAudioBoost", "3")
set_text(root, "DownMixStereoAlgorithm", "NightmodeDialogue")
if hasattr(ET, "indent"):
    ET.indent(tree, space="  ")
tree.write(enc_path, encoding="utf-8", xml_declaration=True)
print(f"已优化 {enc_path}: hwaccel={'videotoolbox' if has_vt else 'none'}, codecs={hw_codecs}, preset=superfast, throttling=true")

sys_path = os.path.join(cfg_dir, "system.xml")
if os.path.exists(sys_path) and (ncpu <= 4 or mem_gb <= 8):
    shutil.copy2(sys_path, sys_path + ".bak")
    stree = ET.parse(sys_path)
    sroot = stree.getroot()
    set_text(sroot, "LibraryScanFanoutConcurrency", "2")
    set_text(sroot, "LibraryMetadataRefreshConcurrency", "2")
    if hasattr(ET, "indent"):
        ET.indent(stree, space="  ")
    stree.write(sys_path, encoding="utf-8", xml_declaration=True)
    print(f"已优化 {sys_path}: 限制后台扫描并发为 2（适配 {ncpu} 核 / {mem_gb:.0f}GB 内存）")
PY
  echo "配置已更新。请重启 Jellyfin（scripts/jellyfin.sh restart）后执行一次媒体库刷新（/cinema refresh）以重新探测所有影片流信息。"
}

cmd_run() {
  local bin web_dir ffmpeg_bin
  bin="$(resolve_jellyfin_bin)" || {
    echo "未找到 jellyfin 可执行文件，请先运行：scripts/jellyfin.sh install" >&2
    exit 1
  }
  mkdir -p "$JF_DATA" "$JF_CACHE" "$JF_CONFIG" "$JF_LOGS"
  local args=(
    --datadir "$JF_DATA"
    --cachedir "$JF_CACHE"
    --configdir "$JF_CONFIG"
    --logdir "$JF_LOGS"
  )
  if web_dir="$(resolve_web_dir "$bin")"; then
    args+=(--webdir "$web_dir")
  fi
  ffmpeg_bin="$(resolve_ffmpeg)"
  if [[ -n "$ffmpeg_bin" ]]; then
    args+=(--ffmpeg "$ffmpeg_bin")
  fi
  export DOTNET_SYSTEM_GLOBALIZATION_INVARIANT=false
  if [[ -n "$JELLYFIN_PROXY" ]]; then
    export HTTP_PROXY="$JELLYFIN_PROXY"
    export HTTPS_PROXY="$JELLYFIN_PROXY"
    export http_proxy="$JELLYFIN_PROXY"
    export https_proxy="$JELLYFIN_PROXY"
    export NO_PROXY="127.0.0.1,localhost,::1,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,.local"
    export no_proxy="$NO_PROXY"
  fi
  exec "$bin" "${args[@]}"
}

launchd_domain() {
  if mrli_launchctl print "user/$(id -u)/$LABEL" >/dev/null 2>&1; then
    echo "user/$(id -u)"
  else
    echo "gui/$(id -u)"
  fi
}

cmd_start() {
  local dom
  dom="$(launchd_domain)"
  if mrli_launchctl print "$dom/$LABEL" >/dev/null 2>&1; then
    mrli_launchctl kickstart -k "$dom/$LABEL"
    echo "已通过 launchd ($dom) 启动 $LABEL"
  else
    echo "尚未安装 Jellyfin launchd 任务。"
    echo "请在 .env 中设置 MR_LI_JELLYFIN_ENABLED=true 后运行 scripts/service.sh install（或 scripts/boot-start.sh install），"
    echo "或直接前台调试运行：scripts/jellyfin.sh run"
    exit 1
  fi
}

cmd_stop() {
  local dom
  dom="$(launchd_domain)"
  mrli_launchctl bootout "$dom/$LABEL" 2>/dev/null || true
  echo "已停止 $LABEL ($dom)"
}

cmd_status() {
  local bin entry status_tmp
  bin="$(resolve_jellyfin_bin || true)"
  entry="$(public_entry)"
  echo "二进制：${bin:-未安装（请运行 scripts/jellyfin.sh install）}"
  echo "数据目录：$JF_HOME"
  echo "下载媒体目录：$DOWNLOAD_DIR"
  echo "局域网入口：$entry"
  status_tmp="$(mktemp /tmp/mr-li-jf-status.XXXXXX)"
  if curl -fsS --max-time 3 "${JELLYFIN_URL%/}/System/Info/Public" >"$status_tmp" 2>/dev/null; then
    echo "HTTP 状态：在线 (${JELLYFIN_URL%/})"
    /bin/cat "$status_tmp"
    echo ""
  else
    echo "HTTP 状态：离线 (${JELLYFIN_URL%/})"
  fi
  rm -f "$status_tmp"
}

cmd_guide() {
  local entry
  entry="$(public_entry)"
  cat <<EOF

=== Jellyfin 家庭影院接入指引 ===
1. 在 .env 中开启集成：
   MR_LI_JELLYFIN_ENABLED=true
   MR_LI_JELLYFIN_URL=http://127.0.0.1:8096

2. 注册并启动后台服务（随 mr-li 一起开机自启）：
   scripts/boot-start.sh install   # 无人登录 Mac mini 推荐
   # 或：scripts/service.sh install user

3. 浏览器打开完成首次向导（仅 1 分钟）：
   ${entry}
   - 添加媒体库时选择目录：${DOWNLOAD_DIR}
     （建议按 movies/ 和 tv/ 分别添加「电影」与「节目」媒体库）

4. 开启极米投影 Kodi「零输入自动发现」：
   - 进入 Jellyfin 控制台 → 插件 → 目录 → 安装官方「DLNA」插件并重启 Jellyfin
   - 在极米投影 Kodi 里：视频 → 文件 → 添加视频 → 浏览 → UPnP 设备 → 直接选中 Jellyfin 即可看片
   - 或在极米投影直接安装「Jellyfin for Android TV」客户端，填入 ${entry}

5. 开启飞书 /cinema 命令与下载完成自动刷新媒体库：
   - Jellyfin 控制台 → API 密钥 → 新建密钥 → 写入 .env 的 MR_LI_JELLYFIN_API_KEY
   - 重启 mr-li 后，飞书发 /cinema status 或 /cinema recent 验证
EOF
}

case "${1:-status}" in
  install) shift; cmd_install "$@" ;;
  uninstall) shift; cmd_uninstall "$@" ;;
  install-ffmpeg) shift; cmd_install_ffmpeg "$@" ;;
  optimize) shift; cmd_optimize "$@" ;;
  run) cmd_run ;;
  start|restart) cmd_start ;;
  stop) cmd_stop ;;
  status) cmd_status ;;
  guide) cmd_guide ;;
  -h|--help|help) usage ;;
  *)
    usage >&2
    exit 2
    ;;
esac
