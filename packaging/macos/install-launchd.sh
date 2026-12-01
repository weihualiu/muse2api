#!/bin/bash
# 把 muse2api 装成 macOS launchd 常驻服务（登录后自动启动，退出后自动拉起）
# 用法： ./install-launchd.sh   安装/更新并立即启动
#        ./uninstall-launchd.sh 卸载
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LABEL="local.muse2api"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
UID_NUM="$(id -u)"
say() { printf '%s\n' "$*"; }

[ -x "$DIR/muse2api" ] || { echo "错误：$DIR/muse2api 不存在或不可执行" >&2; exit 1; }
[ -f "$DIR/.env" ] || cp "$DIR/.env.example" "$DIR/.env"
mkdir -p "$DIR/data" "$DIR/logs" "$HOME/Library/LaunchAgents"

cat > "$PLIST" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key>
  <array><string>$DIR/muse2api</string></array>
  <key>WorkingDirectory</key><string>$DIR</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>MUSE2API_HOME</key><string>$DIR</string>
    <key>RUST_LOG</key><string>info</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>$DIR/logs/launchd.out.log</string>
  <key>StandardErrorPath</key><string>$DIR/logs/launchd.err.log</string>
</dict>
</plist>
PLIST_EOF

# 已加载的先卸掉，保证读到新的 plist
launchctl bootout "gui/$UID_NUM/$LABEL" 2>/dev/null || launchctl unload "$PLIST" 2>/dev/null || true
sleep 1

if launchctl bootstrap "gui/$UID_NUM" "$PLIST" 2>/dev/null; then
  say "已通过 bootstrap 加载 $LABEL"
elif launchctl load -w "$PLIST" 2>/dev/null; then
  say "bootstrap 不可用，已用 load -w 加载 $LABEL"
else
  echo "错误：launchctl 加载失败。可在桌面会话里手动执行：" >&2
  echo "  launchctl bootstrap gui/$UID_NUM $PLIST" >&2
  exit 1
fi

sleep 1
PORT="$(sed -n 's/^[[:space:]]*MUSE2API_PORT=\([0-9]*\).*/\1/p' "$DIR/.env" | tail -1)"
PORT="${PORT:-18610}"
if curl -fsS -m 3 "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1; then
  say "服务已就绪：http://127.0.0.1:${PORT}/admin"
else
  say "守护进程已注册，但健康检查未通过。看日志： tail -f $DIR/logs/launchd.err.log"
fi
say "卸载： ./uninstall-launchd.sh"
