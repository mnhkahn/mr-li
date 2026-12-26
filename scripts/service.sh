#!/bin/bash
# launchd owns both processes directly; no background shell or nested supervisor.
set -euo pipefail
umask 077
SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$SCRIPT_DIR/lib/common.sh"
# shellcheck source=lib/launchd.sh
source "$SCRIPT_DIR/lib/launchd.sh"

ROOT="$(mrli_root "$0")"
DATA_DIR="$(mrli_data_dir "$ROOT")"
ACTION="${1:-status}"
MODE="${2:-user}"
if [[ "$(uname -s)" != Darwin ]]; then echo 'This service installer requires macOS.' >&2; exit 1; fi
if [[ "$MODE" == system ]]; then
  [[ "$ACTION" == render || ( "$EUID" == 0 && -n "${SUDO_USER:-}" && "$SUDO_USER" != root ) ]] || { echo 'Use: sudo scripts/service.sh install system (from the deployment user)' >&2; exit 1; }
  OWNER="${SUDO_USER:-$(id -un)}"
  OWNER_HOME="$(dscl . -read "/Users/$OWNER" NFSHomeDirectory 2>/dev/null | sed 's/^NFSHomeDirectory: //' || true)"
  if [[ -z "$OWNER_HOME" ]]; then
    if [[ "$OWNER" == "$(id -un)" && -n "${HOME:-}" ]]; then
      OWNER_HOME="$HOME"
    else
      OWNER_HOME="$(eval printf '%s' "~$OWNER")"
    fi
  fi
  DOMAIN=system
  PLIST_DIR=/Library/LaunchDaemons
else
  [[ "$MODE" == user && "$EUID" != 0 ]] || { echo 'For user mode, run without sudo.' >&2; exit 1; }
  OWNER="$(id -un)"; OWNER_HOME="$HOME"
  DOMAIN="gui/$(id -u)"
  PLIST_DIR="$HOME/Library/LaunchAgents"
fi
if [[ "$ACTION" == render ]]; then PLIST_DIR="$(mktemp -d /tmp/mr-li-plists.XXXXXX)"; fi
plist() { printf '%s/%s.plist\n' "$PLIST_DIR" "$(mrli_service_label "$1")"; }
make_plist() {
  local name="$1" bin
  bin="$(mrli_resolve_bin "$ROOT" || true)"
  mrli_render_service_plist "$(plist "$name")" "$name" "$MODE" "$DOMAIN" "$ROOT" "$OWNER" "$OWNER_HOME" "$bin" "$ACTION"
}
case "$ACTION" in
  render)
    for name in $(mrli_service_names "$ROOT"); do make_plist "$name"; done
    echo "Rendered only (not installed): $PLIST_DIR"
    ;;
  install)
    # Validate without making network requests or printing secrets. Do not install on development Mac.
    if [[ "$MODE" == system ]]; then sudo -u "$OWNER" "$ROOT/scripts/run.sh" check; else "$ROOT/scripts/run.sh" check; fi
    mkdir -p "$PLIST_DIR" "$ROOT/logs" "$DATA_DIR"
    chmod 700 "$ROOT/logs" "$DATA_DIR"
    if [[ "$MODE" == system ]]; then chown "$OWNER" "$ROOT/logs" "$DATA_DIR"; fi
    chmod 600 "${MR_LI_ENV:-$ROOT/.env}"
    if [[ "$MODE" == system ]]; then
      /usr/bin/install -d -o root -g wheel -m 755 '/Library/Application Support/com.cyeam.mr-li'
      /usr/bin/install -o root -g wheel -m 755 "$ROOT/scripts/watchdog-system.sh" '/Library/Application Support/com.cyeam.mr-li/watchdog.sh'
    fi
    for name in $(mrli_service_names "$ROOT"); do
      mrli_launchctl bootout "$DOMAIN/$(mrli_service_label "$name")" 2>/dev/null || true
      make_plist "$name"
      mrli_launchctl bootstrap "$DOMAIN" "$(plist "$name")"
    done
    echo "Installed in $DOMAIN. Inspect with: scripts/service.sh status $MODE"
    ;;
  status)
    for name in $(mrli_service_names "$ROOT"); do mrli_launchctl print "$DOMAIN/$(mrli_service_label "$name")" || true; done
    ;;
  restart)
    for name in opencode bridge; do mrli_launchctl kickstart -k "$DOMAIN/$(mrli_service_label "$name")"; done
    if mrli_jellyfin_enabled "$ROOT"; then mrli_launchctl kickstart -k "$DOMAIN/$(mrli_service_label jellyfin)" || true; fi
    ;;
  uninstall)
    for name in jellyfin watchdog bridge opencode; do
      mrli_launchctl bootout "$DOMAIN/$(mrli_service_label "$name")" 2>/dev/null || true
      # Leave the plist and data for inspection; bootout disables this installation until bootstrap.
      if [[ -f "$(plist "$name")" ]]; then /bin/mv "$(plist "$name")" "$(plist "$name").disabled"; fi
    done
    echo 'Services stopped. Configuration, logs and conversation data are retained.'
    ;;
  *) echo 'Usage: scripts/service.sh {render|install|status|restart|uninstall} [user|system]' >&2; exit 2;;
esac
