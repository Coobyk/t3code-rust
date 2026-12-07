#!/usr/bin/env bash
set -euo pipefail
mkdir -p /tmp/xkbdev
ln -sf /usr/lib/x86_64-linux-gnu/libxkbcommon.so.0 /tmp/xkbdev/libxkbcommon.so
ln -sf /usr/lib/x86_64-linux-gnu/libdbus-1.so.3 /tmp/xkbdev/libdbus-1.so
