#!/bin/bash
# Backward-compatible wrapper; implementation lives in scripts/plugins/voice.sh.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
case "${1:-}" in
  install|uninstall|status|--help|-h|help)
    exec "$ROOT/scripts/plugins/voice.sh" "$@"
    ;;
  *)
    exec "$ROOT/scripts/plugins/voice.sh" install "$@"
    ;;
esac
