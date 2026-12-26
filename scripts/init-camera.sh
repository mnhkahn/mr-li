#!/bin/bash
# Backward-compatible wrapper; implementation lives in scripts/plugins/camera.sh.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
case "${1:-}" in
  install|uninstall|status|--help|-h|help)
    exec "$ROOT/scripts/plugins/camera.sh" "$@"
    ;;
  *)
    exec "$ROOT/scripts/plugins/camera.sh" install "$@"
    ;;
esac
