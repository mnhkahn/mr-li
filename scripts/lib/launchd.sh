#!/usr/bin/env bash
# Shared launchd & crontab helpers for mr-li scripts.
# Pure function definitions only; sourcing this file has no side effects.

mrli_launchctl() {
  "${MR_LI_LAUNCHCTL_BIN:-/bin/launchctl}" "$@"
}

mrli_crontab() {
  "${MR_LI_CRONTAB_BIN:-/usr/bin/crontab}" "$@"
}

mrli_service_label() {
  printf 'com.cyeam.mr-li.%s\n' "$1"
}

mrli_jellyfin_enabled() {
  local root="${1:-$(mrli_root)}"
  local env_file="${MR_LI_ENV:-$root/.env}"
  local val
  val="$(mrli_read_env MR_LI_JELLYFIN_ENABLED "false" "$env_file")"
  [[ "$val" == "true" ]]
}

mrli_service_names() {
  local root="${1:-$(mrli_root)}"
  if mrli_jellyfin_enabled "$root"; then
    printf '%s\n' "opencode bridge watchdog jellyfin"
  else
    printf '%s\n' "opencode bridge watchdog"
  fi
}

mrli_crontab_read() {
  local out_file="$1"
  local err_file="${2:-}"
  local tmp_err=""
  if [[ -z "$err_file" ]]; then
    tmp_err="$(mktemp /tmp/mr-li-crontab-err.XXXXXX)"
    err_file="$tmp_err"
  fi
  if ! mrli_crontab -l > "$out_file" 2> "$err_file"; then
    if /usr/bin/grep -q 'no crontab for' "$err_file"; then
      : > "$out_file"
    else
      cat "$err_file" >&2
      [[ -n "$tmp_err" ]] && rm -f "$tmp_err"
      return 1
    fi
  fi
  [[ -n "$tmp_err" ]] && rm -f "$tmp_err"
  return 0
}

mrli_crontab_upsert() {
  local begin="$1"
  local end="$2"
  local content="$3"
  local tmp_cur tmp_next
  tmp_cur="$(mktemp /tmp/mr-li-cron-cur.XXXXXX)"
  tmp_next="$(mktemp /tmp/mr-li-cron-next.XXXXXX)"

  if ! mrli_crontab_read "$tmp_cur"; then
    rm -f "$tmp_cur" "$tmp_next"
    return 1
  fi

  /usr/bin/awk -v b="$begin" -v e="$end" '
    $0 == b { skip = 1; next }
    $0 == e { skip = 0; next }
    !skip { lines[++n] = $0 }
    END {
      while (n > 0 && lines[n] ~ /^[[:space:]]*$/) n--
      for (i = 1; i <= n; i++) print lines[i]
    }
  ' "$tmp_cur" > "$tmp_next"

  if [[ -s "$tmp_next" ]]; then
    printf '\n' >> "$tmp_next"
  fi
  printf '%s\n%s\n%s\n' "$begin" "$content" "$end" >> "$tmp_next"

  local rc=0
  mrli_crontab "$tmp_next" || rc=$?
  rm -f "$tmp_cur" "$tmp_next"
  return "$rc"
}

mrli_crontab_remove() {
  local begin="$1"
  local end="$2"
  local tmp_cur tmp_next
  tmp_cur="$(mktemp /tmp/mr-li-cron-cur.XXXXXX)"
  tmp_next="$(mktemp /tmp/mr-li-cron-next.XXXXXX)"

  if ! mrli_crontab_read "$tmp_cur"; then
    rm -f "$tmp_cur" "$tmp_next"
    return 1
  fi

  /usr/bin/awk -v b="$begin" -v e="$end" '
    $0 == b { skip = 1; next }
    $0 == e { skip = 0; next }
    !skip { lines[++n] = $0 }
    END {
      while (n > 0 && lines[n] ~ /^[[:space:]]*$/) n--
      for (i = 1; i <= n; i++) print lines[i]
    }
  ' "$tmp_cur" > "$tmp_next"

  local rc=0
  mrli_crontab "$tmp_next" || rc=$?
  rm -f "$tmp_cur" "$tmp_next"
  return "$rc"
}

mrli_render_service_plist() {
  local plist_out="$1"
  local name="$2"
  local mode="$3"
  local domain="$4"
  local root="$5"
  local owner="$6"
  local owner_home="$7"
  local bin="$8"
  local action="${9:-render}"

  local plist_dir path_env p
  plist_dir="$(dirname "$plist_out")"
  path_env="$(mrli_init_path "$owner_home")"
  p="$(mktemp "$plist_dir/.mr-li.XXXXXX")"

  /usr/bin/plutil -create xml1 "$p"
  /usr/bin/plutil -insert Label -string "$(mrli_service_label "$name")" "$p"
  /usr/bin/plutil -insert ProgramArguments -xml '<array/>' "$p"
  if [[ "$name" == watchdog && "$mode" == system ]]; then
    /usr/bin/plutil -insert ProgramArguments.0 -string /bin/bash "$p"
    /usr/bin/plutil -insert ProgramArguments.1 -string '/Library/Application Support/com.cyeam.mr-li/watchdog.sh' "$p"
    /usr/bin/plutil -insert ProgramArguments.2 -string "$root" "$p"
    /usr/bin/plutil -insert ProgramArguments.3 -string "$owner" "$p"
  elif [[ "$name" == jellyfin ]]; then
    /usr/bin/plutil -insert ProgramArguments.0 -string /bin/bash "$p"
    /usr/bin/plutil -insert ProgramArguments.1 -string "$root/scripts/jellyfin.sh" "$p"
    /usr/bin/plutil -insert ProgramArguments.2 -string run "$p"
  else
    /usr/bin/plutil -insert ProgramArguments.0 -string "$bin" "$p"
    /usr/bin/plutil -insert ProgramArguments.1 -string "$name" "$p"
    if [[ "$name" == watchdog ]]; then
      /usr/bin/plutil -insert ProgramArguments.2 -string "$domain" "$p"
    fi
  fi

  if [[ "$name" == watchdog ]]; then
    /usr/bin/plutil -insert StartInterval -integer 60 "$p"
  else
    /usr/bin/plutil -insert KeepAlive -bool true "$p"
    /usr/bin/plutil -insert ThrottleInterval -integer 15 "$p"
    /usr/bin/plutil -insert ExitTimeOut -integer 30 "$p"
  fi

  /usr/bin/plutil -insert RunAtLoad -bool true "$p"
  /usr/bin/plutil -insert Umask -integer 63 "$p"
  /usr/bin/plutil -insert WorkingDirectory -string "$root" "$p"
  /usr/bin/plutil -insert EnvironmentVariables -xml '<dict/>' "$p"
  /usr/bin/plutil -insert EnvironmentVariables.HOME -string "$owner_home" "$p"
  /usr/bin/plutil -insert EnvironmentVariables.PATH -string "$path_env" "$p"
  /usr/bin/plutil -insert EnvironmentVariables.MR_LI_ENV -string "${MR_LI_ENV:-$root/.env}" "$p"
  /usr/bin/plutil -insert StandardOutPath -string "$root/logs/$name.log" "$p"
  /usr/bin/plutil -insert StandardErrorPath -string "$root/logs/$name.error.log" "$p"

  if [[ "$name" == jellyfin ]]; then
    # Jellyfin needs normal CPU and disk I/O priority for streaming and hardware transcoding.
    /usr/bin/plutil -insert ProcessType -string Standard "$p"
  else
    /usr/bin/plutil -insert ProcessType -string Background "$p"
  fi

  if [[ "$mode" == system ]]; then
    # Only the root-owned watchdog wrapper runs as root; the agent runs as OWNER.
    if [[ "$name" != watchdog ]]; then
      /usr/bin/plutil -insert UserName -string "$owner" "$p"
    fi
    if [[ "$action" != render ]]; then
      chown root:wheel "$p"
    fi
    chmod 644 "$p"
  else
    chmod 600 "$p"
  fi

  /usr/bin/plutil -lint "$p"
  /bin/mv "$p" "$plist_out"
}
