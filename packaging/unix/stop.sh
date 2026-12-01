#!/usr/bin/env bash
# 停止 muse2api：先按 pidfile，再按进程名兜底（Linux / macOS 通用）
set -uo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PIDFILE="$DIR/data/muse2api.pid"

stop_pid() {
  local pid="$1"
  kill -TERM "$pid" 2>/dev/null || return 1
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.2
  done
  echo "进程 $pid 未在 10 秒内退出，发送 SIGKILL"
  kill -KILL "$pid" 2>/dev/null || true
}

if [ -f "$PIDFILE" ]; then
  PID="$(cat "$PIDFILE" 2>/dev/null || true)"
  if [ -n "${PID:-}" ] && kill -0 "$PID" 2>/dev/null; then
    stop_pid "$PID" && echo "已停止（pid ${PID}）"
    rm -f "$PIDFILE"
    exit 0
  fi
  rm -f "$PIDFILE"
fi

PIDS="$(pgrep -f "$DIR/muse2api" 2>/dev/null || true)"
if [ -z "$PIDS" ]; then
  echo "没有正在运行的 muse2api"
  exit 0
fi
for pid in $PIDS; do
  stop_pid "$pid" && echo "已停止（pid ${pid}）"
done
