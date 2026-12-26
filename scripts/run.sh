#!/bin/bash
set -euo pipefail
umask 077
SCRIPT_DIR="$(cd -- "$(dirname -- "$0")" && pwd)"
if [[ -f "$SCRIPT_DIR/lib/common.sh" ]]; then
  # shellcheck source=lib/common.sh
  source "$SCRIPT_DIR/lib/common.sh"
  ROOT="$(mrli_root "$0")"
  cd "$ROOT"
  export PATH="$(mrli_init_path "$HOME")"
  export MR_LI_ENV="${MR_LI_ENV:-$ROOT/.env}"
  if ! BIN="$(mrli_resolve_bin "$ROOT")"; then
    echo 'Missing binary: run scripts/build-release.sh first.' >&2
    exit 1
  fi
else
  ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
  cd "$ROOT"
  export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  export MR_LI_ENV="${MR_LI_ENV:-$ROOT/.env}"
  BIN="${MR_LI_BIN:-$ROOT/bin/mr-li}"
  if [[ ! -x "$BIN" ]]; then BIN="$ROOT/target/release/mr-li"; fi
  if [[ ! -x "$BIN" ]]; then echo 'Missing binary: run scripts/build-release.sh first.' >&2; exit 1; fi
fi
if [[ "$#" == 0 ]]; then set -- bridge; fi
exec "$BIN" "$@"
