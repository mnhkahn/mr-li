#!/bin/bash
# Unattended startup without administrator access: cron loads Background launchd jobs.
set -euo pipefail
umask 077
SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$SCRIPT_DIR/lib/common.sh"
# shellcheck source=lib/launchd.sh
source "$SCRIPT_DIR/lib/launchd.sh"

ROOT="$(mrli_root "$0")"
if [[ -z "${MR_LI_SKIP_DSCL_HOME:-}" ]]; then
  DSCL_HOME="$(/usr/bin/dscl . -read "/Users/$(id -un)" NFSHomeDirectory 2>/dev/null | /usr/bin/sed 's/^NFSHomeDirectory: //' || true)"
  if [[ -n "$DSCL_HOME" ]]; then
    export HOME="$DSCL_HOME"
  fi
fi
export PATH="$(mrli_init_path "$HOME")"
DOMAIN="user/$(id -u)"
DATA_DIR="$(mrli_data_dir "$ROOT")"
STATE="$DATA_DIR/boot-launchd"

render_boot_plists() {
  local dest="$1" rendered
  rendered="$(/bin/bash "$ROOT/scripts/service.sh" render user | /usr/bin/sed -n 's/^Rendered only (not installed): //p')"
  [[ -d "$rendered" ]] || { echo 'Cannot render launchd jobs.' >&2; exit 1; }
  for name in $(mrli_service_names "$ROOT"); do
    local p="$dest/$(mrli_service_label "$name").plist"
    cp "$rendered/$(mrli_service_label "$name").plist" "$p"
    /usr/bin/plutil -insert LimitLoadToSessionType -string Background "$p"
    if [[ "$name" == watchdog ]]; then
      /usr/bin/plutil -replace ProgramArguments -xml '<array/>' "$p"
      /usr/bin/plutil -insert ProgramArguments.0 -string /bin/bash "$p"
      /usr/bin/plutil -insert ProgramArguments.1 -string "$ROOT/scripts/boot-start.sh" "$p"
      /usr/bin/plutil -insert ProgramArguments.2 -string watchdog "$p"
    fi
    /usr/bin/plutil -lint "$p"
  done
  rm -rf "$rendered"
}

ensure_jobs() {
  for name in $(mrli_service_names "$ROOT"); do
    local p="$STATE/$(mrli_service_label "$name").plist"
    if [[ ! -f "$p" ]]; then continue; fi
    if ! mrli_launchctl print "$DOMAIN/$(mrli_service_label "$name")" >/dev/null 2>&1; then
      mrli_launchctl bootstrap "$DOMAIN" "$p"
      printf '%s Loaded %s in %s\n' "$(date '+%F %T %z')" "$name" "$DOMAIN"
    fi
  done
  date +%s > "$STATE/last-check"
}

case "${1:-ensure}" in
  render)
    [[ "$(uname -s)" == Darwin ]] || { echo 'This service renderer requires macOS.' >&2; exit 1; }
    out_dir="$(mktemp -d /tmp/mr-li-boot-plists.XXXXXX)"
    render_boot_plists "$out_dir"
    echo "Rendered only (not installed): $out_dir"
    ;;
  install)
    [[ "$(uname -s)" == Darwin && "$EUID" != 0 ]] || { echo 'Run as the deployment user on macOS, without sudo.' >&2; exit 1; }
    "$ROOT/scripts/run.sh" check
    mkdir -p "$STATE" "$ROOT/logs"
    # Preserve unrelated crontab entries and user LaunchAgents for rollback.
    stamp="$(date '+%Y%m%d-%H%M%S')"
    backup="$STATE/backup-$stamp"
    mkdir -p "$backup"
    mrli_crontab_read "$backup/crontab" "$backup/crontab.error"
    render_boot_plists "$STATE"
    # Remove the login-only copies to avoid duplicate bridges after desktop login.
    for name in jellyfin watchdog bridge opencode; do
      agent="$HOME/Library/LaunchAgents/$(mrli_service_label "$name").plist"
      if [[ -f "$agent" ]]; then mv "$agent" "$backup/"; fi
      mrli_launchctl bootout "gui/$(id -u)/$(mrli_service_label "$name")" 2>/dev/null || true
      mrli_launchctl bootout "$DOMAIN/$(mrli_service_label "$name")" 2>/dev/null || true
    done
    # Validate Background bootstrapping before installing the startup schedule.
    ensure_jobs
    cron_block="$(printf '@reboot /bin/bash "%s/scripts/boot-start.sh" ensure >> "%s/logs/boot-start.log" 2>&1\n* * * * * /bin/bash "%s/scripts/boot-start.sh" ensure >> "%s/logs/boot-start.log" 2>&1' "$ROOT" "$ROOT" "$ROOT" "$ROOT")"
    mrli_crontab_upsert '# BEGIN MR-LI BOOT' '# END MR-LI BOOT' "$cron_block"
    printf 'Installed unattended startup in %s; backups: %s\n' "$DOMAIN" "$backup"
    ;;
  ensure) ensure_jobs ;;
  watchdog)
    exec "$ROOT/scripts/run.sh" watchdog "$DOMAIN"
    ;;
  status)
    for name in $(mrli_service_names "$ROOT"); do
      mrli_launchctl print "$DOMAIN/$(mrli_service_label "$name")" || true
    done
    ;;
  restart)
    for name in opencode bridge; do
      mrli_launchctl kickstart -k "$DOMAIN/$(mrli_service_label "$name")"
    done
    if mrli_jellyfin_enabled "$ROOT"; then
      mrli_launchctl kickstart -k "$DOMAIN/$(mrli_service_label jellyfin)" || true
    fi
    ;;
  uninstall)
    for name in jellyfin watchdog bridge opencode; do
      mrli_launchctl bootout "$DOMAIN/$(mrli_service_label "$name")" 2>/dev/null || true
      p="$STATE/$(mrli_service_label "$name").plist"
      if [[ -f "$p" ]]; then mv "$p" "$p.disabled"; fi
    done
    mrli_crontab_remove '# BEGIN MR-LI BOOT' '# END MR-LI BOOT'
    echo 'Unattended boot services stopped and crontab block removed.'
    ;;
  *) echo 'Usage: scripts/boot-start.sh {install|ensure|watchdog|render|status|restart|uninstall}' >&2; exit 2 ;;
esac
