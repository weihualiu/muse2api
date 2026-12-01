#!/bin/bash
# 卸载 muse2api 的 launchd 常驻服务（不删数据）
set -uo pipefail
LABEL="local.muse2api"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
UID_NUM="$(id -u)"

launchctl bootout "gui/$UID_NUM/$LABEL" 2>/dev/null || launchctl unload "$PLIST" 2>/dev/null || true
rm -f "$PLIST"
echo "已卸载 ${LABEL}（data/ 与 .env 保留）"
