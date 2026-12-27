#!/bin/bash
# Backward-compatible wrapper; implementation lives in scripts/plugins/pose.sh.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
case "${1:-}" in
  install|uninstall|status|--help|-h|help)
    exec "$ROOT/scripts/plugins/pose.sh" "$@"
    ;;
  *)
    exec "$ROOT/scripts/plugins/pose.sh" install "$@"
    ;;
esac
