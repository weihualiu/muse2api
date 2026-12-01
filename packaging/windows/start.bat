@echo off
rem muse2api 前台启动脚本（Windows）
rem 用法： 双击 start.bat，或在 cmd 里执行 start.bat
rem         另开一个 cmd 执行 stop.bat 停止
setlocal enabledelayedexpansion
cd /d "%~dp0"
set "MUSE2API_HOME=%~dp0"

if not exist "muse2api.exe" (
  echo 错误：同目录下找不到 muse2api.exe
  pause
  exit /b 1
)

if not exist ".env" (
  copy /Y ".env.example" ".env" >nul
  echo 已生成 .env（首次启动会自动生成 MUSE2API_KEY 并写回该文件）
)
if not exist "data" mkdir "data"
if not exist "logs" mkdir "logs"

rem 端口只用于提示，实际值以 .env / 环境变量为准
set "PORT=18610"
for /f "usebackq tokens=1,* delims==" %%A in (`findstr /b /c:"MUSE2API_PORT=" ".env" 2^>nul`) do (
  set "PORT=%%B"
  set "PORT=!PORT: =!"
)
if "!PORT!"=="" set "PORT=18610"

echo muse2api 启动中
echo   管理页 : http://127.0.0.1:!PORT!/admin
echo   接口   : http://127.0.0.1:!PORT!/v1
echo   密钥   : 见 .env 的 MUSE2API_KEY（首次启动会打印在下面的日志里）
echo.

muse2api.exe
