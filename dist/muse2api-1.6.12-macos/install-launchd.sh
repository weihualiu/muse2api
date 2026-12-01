#!/bin/bash
# 安装为 launchd 用户级服务：开机自启、崩溃自动拉起
# 卸载： ./uninstall-launchd.sh
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LABEL="com.muse2api.agent"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

[ -f "$DIR/.env" ] || { cp "$DIR/.env.example" "$DIR/.env"; chmod 600 "$DIR/.env"; }
mkdir -p "$DIR/logs" "$HOME/Library/LaunchAgents"

cat > "$PLIST" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>$DIR/muse2api</string>
    </array>
    <key>WorkingDirectory</key>
    <string>${DIR}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>MUSE2API_HOME</key>
        <string>${DIR}</string>
        <key>RUST_LOG</key>
        <string>info</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>$DIR/logs/muse2api.log</string>
    <key>StandardErrorPath</key>
    <string>$DIR/logs/muse2api.err.log</string>
</dict>
</plist>
PLIST_EOF

plutil -lint "$PLIST" >/dev/null || { echo "plist 校验失败：$PLIST"; exit 1; }

# 先停掉手动启动的实例，避免端口冲突
"$DIR/stop.sh" >/dev/null 2>&1 || true

UID_NUM="$(id -u)"
# 新版 macOS 用 bootstrap；老系统退回 load -w
launchctl bootout "gui/$UID_NUM/com.muse2api.agent" 2>/dev/null || true
if ! launchctl bootstrap "gui/$UID_NUM" "$PLIST" 2>/dev/null; then
  launchctl unload "$PLIST" 2>/dev/null || true
  launchctl load -w "$PLIST" || {
    echo "launchd 拒绝加载（常见原因：当前会话不是图形登录会话，例如通过 ssh 或自动化环境执行）。"
    echo "请在「终端」里以桌面登录用户身份再执行一次；plist 已生成在 $PLIST"
    exit 1
  }
fi

sleep 2
if launchctl print "gui/$UID_NUM/com.muse2api.agent" >/dev/null 2>&1; then
  echo "已安装并启动：$LABEL"
  echo "  日志： $DIR/logs/muse2api.log"
  echo "  停止： launchctl bootout gui/$UID_NUM/com.muse2api.agent"
  echo "  卸载： $DIR/uninstall-launchd.sh"
else
  echo "launchd 未接管，请检查 $DIR/logs/muse2api.err.log"
  exit 1
fi
