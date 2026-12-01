#!/bin/bash
# 卸载 launchd 服务（不影响 data/ 里的账号与产物）
set -uo pipefail
LABEL="com.muse2api.agent"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

UID_NUM="$(id -u)"
if launchctl print "gui/$UID_NUM/$LABEL" >/dev/null 2>&1; then
  launchctl bootout "gui/$UID_NUM/$LABEL" 2>/dev/null || launchctl unload -w "$PLIST" 2>/dev/null || true
fi

if [ -f "$PLIST" ]; then
  launchctl unload -w "$PLIST" 2>/dev/null || true
  rm -f "$PLIST"
  echo "已卸载 $LABEL"
else
  echo "未安装 $LABEL"
fi
