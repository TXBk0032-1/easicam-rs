#!/bin/sh
# 通过已安装的命令行入口验证常驻、唤起、释放与退出。
set -eu
easicam_home=$(mktemp -d)
export XDG_RUNTIME_DIR="$easicam_home/runtime" XDG_CONFIG_HOME="$easicam_home/config"
export XDG_STATE_HOME="$easicam_home/state"
mkdir -m 700 "$XDG_RUNTIME_DIR"
easicam resident &
resident=$!
trap 'kill "$resident" 2>/dev/null || true; rm -rf "$easicam_home"' EXIT
i=0
while [ "$(easicam status)" != resident ]; do
    kill -0 "$resident"
    i=$((i + 1))
    [ "$i" -lt 60 ]
    sleep 0.25
done
test "$(easicam show)" = shown
test "$(easicam status)" = alive
test "$(easicam release)" = released
test "$(easicam status)" = resident
test "$(easicam quit)" = quitting
wait "$resident"
test "$(easicam status)" = "not running"
