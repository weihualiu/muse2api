#!/bin/bash
# muse2api 前台启动脚本（macOS）
# 用法： ./start.sh          前台运行，Ctrl-C 退出
#        ./stop.sh          另开终端停止
#        ./start.sh --check 只做环境检查，不启动
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$DIR"
export MUSE2API_HOME="$DIR"

say() { printf '%s\n' "$*"; }
die() { printf '错误：%s\n' "$*" >&2; exit 1; }

# ---------- 首次运行：从模板生成 .env ----------
if [ ! -f .env ]; then
  cp .env.example .env
  chmod 600 .env
  say "已生成 .env（首次启动会自动生成 MUSE2API_KEY 并写回该文件）"
fi

# ---------- 读端口 ----------
PORT="$(sed -n 's/^[[:space:]]*MUSE2API_PORT=\([0-9]*\).*/\1/p' .env | tail -1)"
PORT="${PORT:-18610}"

# ---------- Chromium 检查 ----------
CHROME_BIN="$(sed -n 's/^[[:space:]]*MUSE2API_CHROMIUM=\(.*\)$/\1/p' .env | tail -1)"
if [ -z "$CHROME_BIN" ] || [ ! -x "$CHROME_BIN" ]; then
  for c in "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
           "/Applications/Chromium.app/Contents/MacOS/Chromium" \
           "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"; do
    if [ -x "$c" ]; then CHROME_BIN="$c"; break; fi
  done
fi
[ -n "${CHROME_BIN:-}" ] && [ -x "$CHROME_BIN" ] || die "没找到 Chromium/Chrome。装一个，或在 .env 里设置 MUSE2API_CHROMIUM=/完整/路径"

# ---------- 权限 ----------
[ -x ./muse2api ] || chmod +x ./muse2api
mkdir -p data logs

if [ "${1:-}" = "--check" ]; then
  say "安装目录 : $DIR"
  say "浏览器   : $CHROME_BIN"
  say "端口     : $PORT"
  say "数据目录 : $DIR/data"
  say "ffmpeg   : $(command -v ffmpeg || echo '未安装（视频缩略图将返回 503，不影响其他功能）')"
  say "检查通过。"
  exit 0
fi

# 端口占用检查（只提示，不阻断：换端口请改 .env）
if nc -z 127.0.0.1 "$PORT" 2>/dev/null; then
  say "警告：127.0.0.1:$PORT 已被占用。若是上一次的 muse2api，先执行 ./stop.sh"
fi

echo $$ > data/muse2api.pid
trap 'rm -f data/muse2api.pid' EXIT

say "muse2api 启动中"
say "  管理页 : http://127.0.0.1:$PORT/admin"
say "  接口   : http://127.0.0.1:$PORT/v1"
say "  密钥   : 见 .env 的 MUSE2API_KEY（首次启动会打印在下面的日志里）"
say ""

exec ./muse2api
