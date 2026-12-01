@echo off
rem 停止 muse2api（Windows）：先温和结束，再强杀（含无头浏览器子进程）
taskkill /IM muse2api.exe /T >nul 2>&1
if errorlevel 1 (
  echo 没有正在运行的 muse2api
  exit /b 0
)
timeout /t 3 /nobreak >nul
taskkill /F /IM muse2api.exe /T >nul 2>&1
echo 已停止 muse2api
