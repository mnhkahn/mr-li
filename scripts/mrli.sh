#!/usr/bin/env bash
# Unified top-level CLI entrypoint for mr-li operations.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$SCRIPT_DIR/lib/common.sh"

ROOT="$(mrli_root "$0")"
PLUGINS_DIR="$ROOT/scripts/plugins"

usage() {
  cat <<'EOF'
用法：scripts/mrli.sh <command> [args...]

命令：
  onboard [--quickstart|--manual|--help]                   交互式引导向导（Profile、通道、AI Agent、插件、服务）
  agent {list|setup|test|--help}                           管理与检测 AI Agent 后端（OpenRouter / OpenCode / CLI）
  dashboard [--port 18081] [--no-open]                     打开本地 Web Control UI（/dashboard）
  init [args...]                                           初始化 .env 配置（委托 scripts/init.sh）
  build [args...]                                          构建发布包（委托 scripts/build-release.sh）
  service {render|install|status|restart|uninstall} [user|system|boot]
                                                           管理 launchd 服务（boot 模式委托 scripts/boot-start.sh）
  deploy [args...]                                         自动部署（委托 scripts/auto-deploy.py）
  plugin list                                              列出所有插件及状态摘要
  plugin <name> <action> [args...]                         执行指定插件动作
  plugin <action> <name> [args...]                         等价写法（action 在前、plugin 在后）
  profile {path|init|show|validate} [args...]              管理个人环境配置覆盖（profiles/）
  doctor                                                   只读环境体检（仓库、.env、二进制、PATH、插件状态）
  -h, --help                                               显示帮助信息
EOF
}

is_plugin_name() {
  local name="$1"
  [[ -n "$name" && "$name" != */* && -f "$PLUGINS_DIR/$name.sh" ]]
}

is_known_plugin_action() {
  case "$1" in
    install|uninstall|status|start|stop|restart|run|guide|setup|optimize|install-ffmpeg|--help|-h)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

list_plugin_names() {
  local f
  for f in "$PLUGINS_DIR"/*.sh; do
    [[ -f "$f" ]] || continue
    basename "$f" .sh
  done
}

cmd_service() {
  local action="${1:-status}"
  local mode="${2:-user}"
  case "$action" in
    render|install|status|restart|uninstall) ;;
    -h|--help|help)
      echo 'Usage: scripts/mrli.sh service {render|install|status|restart|uninstall} [user|system|boot]'
      return 0
      ;;
    *)
      echo "Unknown service action: $action" >&2
      echo 'Usage: scripts/mrli.sh service {render|install|status|restart|uninstall} [user|system|boot]' >&2
      exit 2
      ;;
  esac
  case "$mode" in
    boot)
      exec /bin/bash "$ROOT/scripts/boot-start.sh" "$action"
      ;;
    user|system)
      exec /bin/bash "$ROOT/scripts/service.sh" "$action" "$mode"
      ;;
    *)
      echo "Unknown service mode: $mode (expected user, system, or boot)" >&2
      exit 2
      ;;
  esac
}

cmd_plugin_list() {
  local name out first_line
  for name in $(list_plugin_names); do
    out="$(/bin/bash "$PLUGINS_DIR/$name.sh" status 2>&1 || true)"
    first_line="$(printf '%s\n' "$out" | head -n 1)"
    printf '%-14s %s\n' "$name" "${first_line:-unknown}"
  done
}

cmd_plugin() {
  local first="${1:-list}"
  case "$first" in
    list)
      cmd_plugin_list
      return 0
      ;;
    -h|--help|help)
      echo 'Usage: scripts/mrli.sh plugin {list|<name> <action> [args...]|<action> <name> [args...]}'
      echo "Available plugins: $(list_plugin_names | tr '\n' ' ')"
      return 0
      ;;
  esac

  local plugin="" action=""
  if is_plugin_name "$first"; then
    plugin="$first"
    action="${2:-status}"
    shift
    if [[ $# -gt 0 ]]; then shift; fi
  elif is_known_plugin_action "$first" && [[ $# -ge 2 ]] && is_plugin_name "$2"; then
    action="$first"
    plugin="$2"
    shift 2
  else
    echo "Unknown plugin or action: $*" >&2
    echo "Available plugins: $(list_plugin_names | tr '\n' ' ')" >&2
    exit 2
  fi

  exec /bin/bash "$PLUGINS_DIR/$plugin.sh" "$action" "$@"
}

cmd_profile_init() {
  local force=0
  local target=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --force|-f)
        force=1
        shift
        ;;
      -h|--help)
        echo "Usage: scripts/mrli.sh profile init [target_dir] [--force]"
        return 0
        ;;
      *)
        if [[ -z "$target" ]]; then
          target="$1"
          shift
        else
          echo "Unexpected argument: $1" >&2
          exit 2
        fi
        ;;
    esac
  done
  target="${target:-$ROOT/profiles/personal}"
  target="$(mrli_abs_path "$target" "$PWD")"
  local template="$ROOT/profiles/example"
  if [[ ! -d "$template" ]]; then
    echo "Template directory not found: $template" >&2
    exit 1
  fi
  mkdir -p "$target"
  local src rel dst copied=0 skipped=0
  while IFS= read -r -d '' src; do
    rel="${src#"$template"/}"
    dst="$target/$rel"
    mkdir -p "$(dirname "$dst")"
    if [[ -e "$dst" && "$force" -ne 1 ]]; then
      skipped=$((skipped + 1))
    else
      cp "$src" "$dst"
      copied=$((copied + 1))
    fi
  done < <(find "$template" -type f -print0)
  echo "profile init: target=$target copied=$copied skipped=$skipped"
}

cmd_profile_path() {
  local dir
  if dir="$(mrli_profile_dir "$ROOT")"; then
    printf '%s\n' "$dir"
    return 0
  fi
  echo "No active profile directory found (expected MR_LI_PROFILE_DIR, profiles/personal, or profiles/local)" >&2
  return 1
}

cmd_profile_show() {
  local dir="${1:-}"
  if [[ -z "$dir" ]]; then
    dir="$(mrli_profile_dir "$ROOT" 2>/dev/null || true)"
  else
    dir="$(mrli_abs_path "$dir" "$PWD")"
  fi
  if [[ -z "$dir" || ! -d "$dir" ]]; then
    echo "profile: (none — using built-in backward-compatible defaults)"
    return 0
  fi
  python3 - "$dir" <<'PY'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
print(f"profile_dir: {root}")

def load_json(name):
    p = root / name
    if not p.is_file():
        return None
    return json.loads(p.read_text(encoding="utf-8"))

profile = load_json("profile.json") or {}
devices = load_json("devices.json") or {}
schedules_raw = load_json("schedules.json")
if isinstance(schedules_raw, dict):
    schedules = schedules_raw.get("schedules", [])
elif isinstance(schedules_raw, list):
    schedules = schedules_raw
else:
    schedules = []

print(f"assistant_name: {profile.get('assistant_name') or '(default)'}")
print(f"service_label_prefix: {profile.get('service_label_prefix') or '(default)'}")
loc = profile.get("location") or {}
print(
    f"location: city={loc.get('city') or '(default)'} "
    f"lat={loc.get('latitude')} lon={loc.get('longitude')} tz={loc.get('timezone') or '(default)'}"
)
speech = profile.get("speech") or {}
print(
    f"speech: voice={speech.get('default_voice') or '(default)'} "
    f"audio_device={speech.get('audio_device') or '(default)'}"
)
plugins = (profile.get("plugins") or {}).get("enabled") or []
print(f"plugins_enabled: {', '.join(plugins) if plugins else '(none)'}")
print(f"welcome_person_entity: {devices.get('welcome_person_entity') or '(default)'}")
print(f"schedules: {len(schedules)}")
prompts = [
    name for name in ("system.md", "welcome.md")
    if (root / "prompts" / name).is_file()
    and (root / "prompts" / name).read_text(encoding="utf-8").strip()
]
print(f"prompts: {', '.join(prompts) if prompts else '(none)'}")
PY
}

cmd_profile_validate() {
  local dir="${1:-}"
  if [[ -z "$dir" ]]; then
    dir="$(mrli_profile_dir "$ROOT" 2>/dev/null || true)"
  else
    dir="$(mrli_abs_path "$dir" "$PWD")"
  fi
  if [[ -z "$dir" || ! -d "$dir" ]]; then
    echo "Profile directory not found: ${dir:-<none>}" >&2
    return 1
  fi
  python3 - "$dir" <<'PY'
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
errors = []

def check_json(name, required=False):
    p = root / name
    if not p.is_file():
        if required:
            errors.append(f"missing required file: {p}")
        return None
    try:
        return json.loads(p.read_text(encoding="utf-8"))
    except Exception as exc:
        errors.append(f"invalid JSON in {p}: {exc}")
        return None

profile = check_json("profile.json", required=True)
if profile is not None:
    if not isinstance(profile, dict):
        errors.append("profile.json must be a JSON object")
    else:
        loc = profile.get("location")
        if loc is not None:
            if not isinstance(loc, dict):
                errors.append("profile.json: location must be an object")
            else:
                for coord in ("latitude", "longitude"):
                    val = loc.get(coord)
                    if val is not None and not isinstance(val, (int, float)):
                        errors.append(f"profile.json: location.{coord} must be a number")
        plugins = profile.get("plugins")
        if plugins is not None and not isinstance(plugins, dict):
            errors.append("profile.json: plugins must be an object")

devices = check_json("devices.json", required=False)
if devices is not None and not isinstance(devices, dict):
    errors.append("devices.json must be a JSON object")

schedules_raw = check_json("schedules.json", required=False)
if schedules_raw is not None:
    if isinstance(schedules_raw, dict):
        schedules = schedules_raw.get("schedules")
    else:
        schedules = schedules_raw
    if not isinstance(schedules, list):
        errors.append("schedules.json must be a JSON array or {\"schedules\": [...]}")
    else:
        allowed_types = {"prompt", "command", "script"}
        for idx, item in enumerate(schedules):
            if not isinstance(item, dict):
                errors.append(f"schedules.json[{idx}] must be an object")
                continue
            for key in ("id", "cron", "target"):
                if not isinstance(item.get(key), str) or not item[key].strip():
                    errors.append(f"schedules.json[{idx}].{key} must be a non-empty string")
            atype = item.get("action_type")
            if atype not in allowed_types:
                errors.append(
                    f"schedules.json[{idx}].action_type must be one of {sorted(allowed_types)}, got {atype!r}"
                )

if errors:
    for err in errors:
        print(f"ERROR: {err}", file=sys.stderr)
    sys.exit(1)

print(f"profile validate: ok ({root})")
PY
}

cmd_profile() {
  local sub="${1:-show}"
  case "$sub" in
    path)
      shift || true
      cmd_profile_path "$@"
      ;;
    init)
      shift
      cmd_profile_init "$@"
      ;;
    show)
      shift || true
      cmd_profile_show "$@"
      ;;
    validate)
      shift || true
      cmd_profile_validate "$@"
      ;;
    -h|--help|help)
      echo 'Usage: scripts/mrli.sh profile {path|init [dir] [--force]|show [dir]|validate [dir]}'
      ;;
    *)
      echo "Unknown profile action: $sub" >&2
      echo 'Usage: scripts/mrli.sh profile {path|init [dir] [--force]|show [dir]|validate [dir]}' >&2
      exit 2
      ;;
  esac
}

cmd_onboard() {
  local mode="quickstart"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --quickstart)
        mode="quickstart"
        shift
        ;;
      --manual)
        mode="manual"
        shift
        ;;
      -h|--help|help)
        cat <<'EOF'
Usage: scripts/mrli.sh onboard [--quickstart|--manual|--help]

引导式初始化向导：
  --quickstart   快速初始化 profiles/personal/、助手名称、城市与插件开关（默认）
  --manual       分步引导 Profile、飞书/AI Agent/HA 配置、插件选择及可选后台服务安装
  -h, --help     显示帮助信息
EOF
        return 0
        ;;
      *)
        echo "Unknown onboard option: $1" >&2
        echo "Usage: scripts/mrli.sh onboard [--quickstart|--manual|--help]" >&2
        exit 2
        ;;
    esac
  done

  local target="$ROOT/profiles/personal"
  echo "=== mr-li onboard ($mode) ==="
  if [[ ! -d "$target" ]]; then
    cmd_profile_init "$target"
  else
    echo "Profile directory already exists: $target"
  fi

  local assistant_name city plugins_csv
  read -r -p "助手名称 (assistant_name，回车保留当前值): " assistant_name || true
  read -r -p "所在城市 (如 北京 / Shanghai / Tokyo，回车保留当前值): " city || true
  echo "可用插件: ha, kindle, download, jellyfin, music, voice, camera, news, welcome, tablet, wechat, reminders, proxy"
  read -r -p "启用插件列表（逗号分隔；留空表示默认全部启用，输入 keep 保留现有）: " plugins_csv || true

  python3 - "$target/profile.json" "$assistant_name" "$city" "$plugins_csv" <<'PY'
import json
from pathlib import Path
import sys

p = Path(sys.argv[1])
name, city, plugins_csv = sys.argv[2].strip(), sys.argv[3].strip(), sys.argv[4].strip()
data = json.loads(p.read_text(encoding="utf-8")) if p.is_file() else {}
if name:
    data["assistant_name"] = name
if city:
    loc = data.setdefault("location", {})
    loc["city"] = city
if plugins_csv.lower() != "keep":
    plugins = data.setdefault("plugins", {})
    if plugins_csv:
        plugins["enabled"] = [item.strip() for item in plugins_csv.split(",") if item.strip()]
    else:
        plugins["enabled"] = []
p.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(f"Updated {p}")
PY

  local env_file="${MR_LI_ENV:-$ROOT/.env}"
  if [[ "$mode" == "manual" ]]; then
    echo "--- 核心通道与集成引导 ---"
    if [[ ! -f "$env_file" ]]; then
      echo "未检测到 $env_file，可运行 scripts/mrli.sh init 交互式生成飞书 / OpenCode / HA 配置。"
    else
      echo "已检测到 $env_file。"
    fi
    echo "AI Agent 后端配置提示：运行 scripts/mrli.sh agent setup"
    local install_svc=""
    read -r -p "是否现在安装用户级后台服务 (launchd user)？[y/N]: " install_svc || true
    if [[ "$install_svc" == "y" || "$install_svc" == "Y" ]]; then
      cmd_service install user
    fi
  else
    if [[ ! -f "$env_file" ]]; then
      echo "下一步：运行 scripts/mrli.sh init 配置飞书 / AI Agent / HA 密钥（.env）"
    fi
    echo "下一步：运行 scripts/mrli.sh agent test 检查 AI 后端，或 scripts/mrli.sh dashboard 打开控制台"
  fi
}

cmd_agent_list() {
  local env_file="${MR_LI_ENV:-$ROOT/.env}"
  local assembled_path
  assembled_path="$(mrli_init_path "$HOME")"
  local or_key="" oc_url=""
  or_key="${OPENROUTER_API_KEY:-}"
  oc_url="${OPENCODE_URL:-}"
  if [[ -z "$or_key" && -f "$env_file" ]]; then
    or_key="$(mrli_read_env_value "$env_file" OPENROUTER_API_KEY 2>/dev/null || true)"
  fi
  if [[ -z "$oc_url" && -f "$env_file" ]]; then
    oc_url="$(mrli_read_env_value "$env_file" OPENCODE_URL 2>/dev/null || true)"
  fi
  oc_url="${oc_url:-http://127.0.0.1:4096}"

  echo "=== Supported AI Agent Backends ==="
  if [[ -n "$or_key" ]]; then
    echo "  openrouter    [configured]  OPENROUTER_API_KEY set (default free model: openrouter/free)"
  else
    echo "  openrouter    [not set]     set OPENROUTER_API_KEY in .env"
  fi
  if PATH="$assembled_path" command -v opencode >/dev/null 2>&1; then
    echo "  opencode      [installed]   $(PATH="$assembled_path" command -v opencode) (endpoint: $oc_url)"
  else
    echo "  opencode      [missing]     install opencode or set OPENCODE_BIN (endpoint: $oc_url)"
  fi
  local cli
  for cli in agy kilo traecli cline; do
    if PATH="$assembled_path" command -v "$cli" >/dev/null 2>&1; then
      echo "  cli:$cli      [installed]   $(PATH="$assembled_path" command -v "$cli")"
    else
      echo "  cli:$cli      [missing]     optional CLI agent backend"
    fi
  done
}

cmd_agent_setup() {
  local env_file="${MR_LI_ENV:-$ROOT/.env}"
  echo "=== AI Agent Setup ==="
  echo "配置目标文件：$env_file"
  echo "支持通过以下环境变量接入 AI Agent 后端："
  echo "  1) OpenRouter: OPENROUTER_API_KEY=sk-or-..."
  echo "  2) OpenCode:   OPENCODE_URL=http://127.0.0.1:4096  OPENCODE_SERVER_PASSWORD=..."
  echo "  3) CLI Agents: MR_LI_ANTIGRAVITY_BIN / MR_LI_KILO_BIN / MR_LI_TRAE_BIN / MR_LI_CLINE_BIN"
  if [[ ! -t 0 ]]; then
    return 0
  fi
  local key=""
  read -r -p "输入 OPENROUTER_API_KEY（回车跳过不修改）: " key || true
  if [[ -n "$key" ]]; then
    python3 - "$env_file" "$key" <<'PY'
from pathlib import Path
import sys

p = Path(sys.argv[1])
key = sys.argv[2].strip()
lines = p.read_text(encoding="utf-8").splitlines() if p.is_file() else []
updated = False
for idx, line in enumerate(lines):
    if line.startswith("OPENROUTER_API_KEY="):
        lines[idx] = f"OPENROUTER_API_KEY={key}"
        updated = True
        break
if not updated:
    lines.append(f"OPENROUTER_API_KEY={key}")
p.write_text("\n".join(lines) + "\n", encoding="utf-8")
print(f"Updated OPENROUTER_API_KEY in {p}")
PY
  fi
}

cmd_agent_test() {
  local env_file="${MR_LI_ENV:-$ROOT/.env}"
  local oc_url="${OPENCODE_URL:-}"
  if [[ -z "$oc_url" && -f "$env_file" ]]; then
    oc_url="$(mrli_read_env_value "$env_file" OPENCODE_URL 2>/dev/null || true)"
  fi
  oc_url="${oc_url:-http://127.0.0.1:4096}"
  echo "=== AI Agent Read-Only Check ==="
  cmd_agent_list
  if command -v curl >/dev/null 2>&1; then
    if curl -fsS --noproxy '*' --max-time 2 "${oc_url%/}/global/health" >/dev/null 2>&1; then
      echo "opencode health: reachable (${oc_url%/}/global/health)"
    else
      echo "opencode health: not reachable (${oc_url%/}/global/health)"
    fi
  fi
}

cmd_agent() {
  local sub="${1:-list}"
  case "$sub" in
    list)
      shift || true
      cmd_agent_list "$@"
      ;;
    setup)
      shift || true
      cmd_agent_setup "$@"
      ;;
    test)
      shift || true
      cmd_agent_test "$@"
      ;;
    -h|--help|help)
      echo 'Usage: scripts/mrli.sh agent {list|setup|test|--help}'
      ;;
    *)
      echo "Unknown agent action: $sub" >&2
      echo 'Usage: scripts/mrli.sh agent {list|setup|test|--help}' >&2
      exit 2
      ;;
  esac
}

cmd_dashboard() {
  local port="18081"
  local no_open=0
  local orig_args=("$@")
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -h|--help|help)
        echo 'Usage: scripts/mrli.sh dashboard [--port 18081] [--no-open]'
        return 0
        ;;
      --no-open)
        no_open=1
        shift
        ;;
      --port)
        port="${2:-}"
        if [[ -z "$port" ]]; then
          echo "--port requires a value" >&2
          exit 2
        fi
        shift 2
        ;;
      --port=*)
        port="${1#--port=}"
        shift
        ;;
      *)
        echo "Unknown dashboard option: $1" >&2
        echo 'Usage: scripts/mrli.sh dashboard [--port 18081] [--no-open]' >&2
        exit 2
        ;;
    esac
  done

  local bin_path
  if bin_path="$(mrli_resolve_bin "$ROOT" 2>/dev/null)"; then
    exec "$bin_path" dashboard "${orig_args[@]}"
  fi

  local overview_url="http://127.0.0.1:${port}/api/dashboard/overview"
  local dashboard_url="http://127.0.0.1:${port}/dashboard"
  if command -v curl >/dev/null 2>&1 && curl -fsS --noproxy '*' --max-time 2 "$overview_url" >/dev/null 2>&1; then
    echo "Control UI is running: $dashboard_url"
    if [[ "$no_open" -eq 0 && "$(uname -s)" == "Darwin" ]]; then
      open "$dashboard_url" >/dev/null 2>&1 || true
    fi
  else
    echo "Control UI 未在 127.0.0.1:${port} 响应。"
    echo "请先启动服务：mr-li trace-server  或检查  scripts/mrli.sh service status"
    echo "启动后访问：$dashboard_url"
  fi
}

cmd_doctor() {
  local env_file="${MR_LI_ENV:-$ROOT/.env}"
  local data_dir bin_path assembled_path
  data_dir="$(mrli_data_dir "$ROOT")"
  assembled_path="$(mrli_init_path "$HOME")"

  echo "=== mr-li doctor (read-only) ==="
  echo "root: $ROOT"
  if [[ -f "$env_file" ]]; then
    echo "env: ok ($env_file)"
  else
    echo "env: missing ($env_file) — run 'scripts/mrli.sh init' to create"
  fi
  echo "data_dir: $data_dir"
  if bin_path="$(mrli_resolve_bin "$ROOT")"; then
    echo "binary: ok ($bin_path)"
  else
    echo "binary: missing ($bin_path) — run 'scripts/mrli.sh build' or 'cargo build --release'"
  fi
  echo "path: $assembled_path"
  local tool
  for tool in opencode python3 curl plutil; do
    if PATH="$assembled_path" command -v "$tool" >/dev/null 2>&1; then
      echo "tool[$tool]: ok ($(PATH="$assembled_path" command -v "$tool"))"
    else
      echo "tool[$tool]: missing"
    fi
  done
  echo "--- plugins ---"
  cmd_plugin_list
}

case "${1:-help}" in
  onboard)
    shift
    cmd_onboard "$@"
    ;;
  agent)
    shift
    cmd_agent "$@"
    ;;
  dashboard)
    shift
    cmd_dashboard "$@"
    ;;
  init)
    shift
    exec /bin/bash "$ROOT/scripts/init.sh" "$@"
    ;;
  build)
    shift
    exec /bin/bash "$ROOT/scripts/build-release.sh" "$@"
    ;;
  service)
    shift
    cmd_service "$@"
    ;;
  deploy)
    shift
    exec python3 "$ROOT/scripts/auto-deploy.py" "$@"
    ;;
  plugin)
    shift
    cmd_plugin "$@"
    ;;
  profile)
    shift
    cmd_profile "$@"
    ;;
  doctor)
    shift
    cmd_doctor "$@"
    ;;
  -h|--help|help)
    usage
    ;;
  *)
    echo "Unknown command: $1" >&2
    usage >&2
    exit 2
    ;;
esac
