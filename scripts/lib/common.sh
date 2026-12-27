#!/usr/bin/env bash
# Shared helper library for mr-li scripts.
# Pure function definitions only; sourcing this file has no side effects.

mrli_root() {
  local hint="${1:-}"
  if [[ -n "$hint" ]]; then
    local dir parent
    if [[ -d "$hint" ]]; then
      dir="$(cd -- "$hint" && pwd)"
    else
      dir="$(cd -- "$(dirname -- "$hint")" && pwd)"
    fi
    case "$(basename "$dir")" in
      lib|plugins)
        parent="$(dirname "$dir")"
        if [[ "$(basename "$parent")" == "scripts" ]]; then
          printf '%s\n' "$(dirname "$parent")"
          return 0
        fi
        ;;
      scripts)
        printf '%s\n' "$(dirname "$dir")"
        return 0
        ;;
    esac
    printf '%s\n' "$dir"
    return 0
  fi
  local lib_dir
  lib_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
  cd -- "$lib_dir/../.." && pwd
}

mrli_init_path() {
  local home_dir="${1:-${HOME:-}}"
  if [[ -n "$home_dir" ]]; then
    printf '%s\n' "${home_dir}/.local/bin:${home_dir}/.opencode/bin:${home_dir}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  else
    printf '%s\n' "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  fi
}

mrli_read_env() {
  local key="$1"
  local default="${2:-}"
  local env_file="${3:-${MR_LI_ENV:-$(mrli_root)/.env}}"
  local val=""

  if [[ "$key" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then
    val="${!key:-}"
    if [[ -n "$val" ]]; then
      printf '%s\n' "$val"
      return 0
    fi
  fi

  if [[ -f "$env_file" ]]; then
    val="$(/usr/bin/awk -v k="$key" '
      /^[[:space:]]*$/ { next }
      /^[[:space:]]*#/ { next }
      {
        line = $0
        sub(/\r$/, "", line)
        sub(/^[[:space:]]*/, "", line)
        if (line ~ /^export[[:space:]]+/) {
          sub(/^export[[:space:]]+/, "", line)
        }
        eq = index(line, "=")
        if (eq == 0) next
        lhs = substr(line, 1, eq - 1)
        sub(/[[:space:]]+$/, "", lhs)
        if (lhs != k) next

        rhs = substr(line, eq + 1)
        sub(/^[[:space:]]+/, "", rhs)
        sub(/[[:space:]]+$/, "", rhs)

        n = length(rhs)
        if (n >= 2 && substr(rhs, 1, 1) == "\"" && substr(rhs, n, 1) == "\"") {
          inner = substr(rhs, 2, n - 2)
          out = ""
          i = 1
          len = length(inner)
          while (i <= len) {
            ch = substr(inner, i, 1)
            if (ch == "\\" && i < len) {
              nxt = substr(inner, i + 1, 1)
              if (nxt == "\"" || nxt == "\\" || nxt == "$") {
                out = out nxt
                i += 2
                continue
              }
            }
            out = out ch
            i++
          }
          val = out
        } else if (n >= 2 && substr(rhs, 1, 1) == "\047" && substr(rhs, n, 1) == "\047") {
          val = substr(rhs, 2, n - 2)
        } else {
          sub(/[[:space:]]+#.*$/, "", rhs)
          sub(/[[:space:]]+$/, "", rhs)
          val = rhs
        }
        found = 1
      }
      END {
        if (found) print val
      }
    ' "$env_file")"
  fi

  if [[ -n "$val" ]]; then
    printf '%s\n' "$val"
  else
    printf '%s\n' "$default"
  fi
}

mrli_abs_path() {
  local p="$1"
  local base="${2:-$(pwd)}"
  case "$p" in
    /*) printf '%s\n' "$p" ;;
    .)  printf '%s\n' "${base%/}" ;;
    ./*) printf '%s/%s\n' "${base%/}" "${p#./}" ;;
    *)  printf '%s/%s\n' "${base%/}" "$p" ;;
  esac
}

mrli_data_dir() {
  local root="${1:-$(mrli_root)}"
  local env_file="${MR_LI_ENV:-$root/.env}"
  local raw
  raw="$(mrli_read_env MR_LI_DATA_DIR ".data" "$env_file")"
  mrli_abs_path "$raw" "$root"
}

mrli_profile_dir() {
  local root="${1:-$(mrli_root)}"
  local env_file="${MR_LI_ENV:-$root/.env}"
  local raw resolved
  raw="$(mrli_read_env MR_LI_PROFILE_DIR "" "$env_file")"
  if [[ -n "$raw" ]]; then
    resolved="$(mrli_abs_path "$raw" "$root")"
    if [[ -d "$resolved" ]]; then
      printf '%s\n' "$resolved"
      return 0
    fi
    return 1
  fi
  local rel
  for rel in "profiles/personal" "profiles/local"; do
    if [[ -d "$root/$rel" ]]; then
      printf '%s\n' "$root/$rel"
      return 0
    fi
  done
  return 1
}

mrli_resolve_bin() {
  local root="${1:-$(mrli_root)}"
  local bin="${MR_LI_BIN:-$root/bin/mr-li}"
  if [[ -x "$bin" ]]; then
    printf '%s\n' "$bin"
    return 0
  fi
  if [[ -x "$root/bin/mr-li" ]]; then
    printf '%s\n' "$root/bin/mr-li"
    return 0
  fi
  if [[ -x "$root/target/release/mr-li" ]]; then
    printf '%s\n' "$root/target/release/mr-li"
    return 0
  fi
  printf '%s\n' "$bin"
  return 1
}

mrli_clean_python_env() {
  unset __PYVENV_LAUNCHER__ PYTHONHOME PYTHONPATH
}

mrli_sha256_verify() {
  local file="$1"
  local expected="$2"
  local actual=""
  [[ -f "$file" ]] || return 1
  if command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file" | /usr/bin/awk '{print $1}')"
  elif command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | /usr/bin/awk '{print $1}')"
  else
    return 1
  fi
  [[ "$actual" == "$expected" ]]
}
