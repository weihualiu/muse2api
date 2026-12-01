#!/usr/bin/env bash
# muse2api 前台启动脚本（Linux / macOS 通用）
# 用法： ./start.sh           前台运行，Ctrl-C 退出
#        ./start.sh --check   只做环境检查，不启动
#        ./stop.sh            另开终端停止（后台运行时用）
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$DIR"
export MUSE2API_HOME="$DIR"

say() { printf '%s\n' "$*"; }
die() { printf '错误：%s\n' "$*" >&2; exit 1; }

# ---------- 首次运行：从模板生成 .env ----------
if [ ! -f .env ]; then
  cp .env.example .env
  chmod 600 .env 2>/dev/null || true
  say "已生成 .env（首次启动会自动生成 MUSE2API_KEY 并写回该文件）"
fi

# ---------- 读配置 ----------
read_env() { sed -n "s/^[[:space:]]*$1=\(.*\)$/\1/p" .env | tail -1; }

PORT="$(read_env MUSE2API_PORT)"
PORT="${PORT:-18610}"
CHROME_BIN="$(read_env MUSE2API_CHROMIUM)"

# ---------- Chromium 探测 ----------
if [ -z "$CHROME_BIN" ] || [ ! -x "$CHROME_BIN" ]; then
  CHROME_BIN=""
  for c in "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
           "/Applications/Chromium.app/Contents/MacOS/Chromium" \
           "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge" \
           /usr/bin/chromium /usr/bin/chromium-browser /snap/bin/chromium \
           /usr/bin/google-chrome /usr/bin/google-chrome-stable; do
    if [ -x "$c" ]; then CHROME_BIN="$c"; break; fi
  done
  if [ -z "$CHROME_BIN" ]; then
    for n in chromium chromium-browser google-chrome google-chrome-stable; do
      if command -v "$n" >/dev/null 2>&1; then CHROME_BIN="$(command -v "$n")"; break; fi
    done
  fi
fi

if [ "${1:-}" = "--check" ]; then
  say "安装目录 : $DIR"
  say "浏览器   : ${CHROME_BIN:-未找到（需安装 Chromium/Chrome，或在 .env 里设 MUSE2API_CHROMIUM）}"
  say "端口     : $PORT"
  say "数据目录 : $DIR/data"
  say "ffmpeg   : $(command -v ffmpeg || echo '未安装（视频缩略图将返回 503，不影响其他功能）')"
  [ -n "$CHROME_BIN" ] || exit 1
  say "检查通过。"
  exit 0
fi

[ -n "$CHROME_BIN" ] || die "没找到 Chromium/Chrome。装一个，或在 .env 里设置 MUSE2API_CHROMIUM=/完整/路径"

# ---------- 权限与目录 ----------
[ -x ./muse2api ] || chmod +x ./muse2api
mkdir -p data logs

# 端口占用检查（只提示，不阻断：换端口请改 .env）
if command -v curl >/dev/null 2>&1 && curl -fsS -m 2 "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1; then
  say "警告：127.0.0.1:${PORT} 已有 muse2api 在跑。若是上一次的实例，先执行 ./stop.sh"
fi

echo $$ > data/muse2api.pid
trap 'rm -f data/muse2api.pid' EXIT

say "muse2api 启动中"
say "  管理页 : http://127.0.0.1:${PORT}/admin"
say "  接口   : http://127.0.0.1:${PORT}/v1"
say "  密钥   : 见 .env 的 MUSE2API_KEY（首次启动会打印在下面的日志里）"
say ""

# 用绝对路径启动：stop.sh 的 pgrep 兜底才能精确匹配到本目录的进程
exec "$DIR/muse2api"
