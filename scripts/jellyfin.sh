#!/usr/bin/env bash
# Backward-compatible wrapper; implementation lives in scripts/plugins/jellyfin.sh.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "$0")/.." && pwd)"
exec "$ROOT/scripts/plugins/jellyfin.sh" "$@"
