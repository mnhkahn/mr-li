#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APK_PATH="$SCRIPT_DIR/build/mrli-xgimi-launcher.apk"

HOST_ARG=()
SKIP_BUILD=0
LAUNCH_ARG=(--launch)

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host)
            HOST_ARG=(--host "$2")
            shift 2
            ;;
        --no-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-launch)
            LAUNCH_ARG=()
            shift
            ;;
        -h|--help)
            echo "用法: $0 [--host <投影仪IP>] [--no-build] [--no-launch]"
            exit 0
            ;;
        *)
            echo "未知参数: $1" >&2
            exit 2
            ;;
    esac
done

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    "$SCRIPT_DIR/build.sh"
fi

if [[ ! -f "$APK_PATH" ]]; then
    echo "错误：未找到 APK：$APK_PATH" >&2
    exit 1
fi

exec /usr/bin/python3 "$REPO_ROOT/scripts/xgimi-push-apk.py" install \
    "$APK_PATH" \
    --package com.mrli.launcher \
    "${HOST_ARG[@]}" \
    "${LAUNCH_ARG[@]}"
