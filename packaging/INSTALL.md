# muse2api 安装与启动

本目录是 [muse2api](https://github.com/weihualiu/muse2api) 的预编译包：一个静态二进制 + 启动脚本，
不需要装 Rust、Python 或任何运行时库。**唯一必需的额外依赖是 Chromium / Chrome**（服务靠它跑上游网页端）。

| 文件 | 用途 |
| --- | --- |
| `muse2api` / `muse2api.exe` | 主程序（HTTP 服务 + 内嵌管理页） |
| `.env.example` | 配置模板，首次启动自动复制成 `.env` |
| `start.sh` / `stop.sh` | Linux、macOS 的启动 / 停止脚本 |
| `start.bat` / `stop.bat` | Windows 的启动 / 停止脚本 |
| `install-launchd.sh` | 仅 macOS：装成登录自启、崩溃自动拉起的常驻服务 |
| `admin.html` | 管理页源文件（磁盘版优先于二进制内嵌版，改完重启即生效） |
| `data/` | 账号、任务、媒体文件（备份这一个目录就够） |
| `VERSION` | 本包对应的版本号 |

## 1. 准备浏览器

程序会自己找常见的安装位置，找不到时才需要在 `.env` 里写路径。

- **Windows**：装 [Chrome](https://www.google.com/chrome/) 即可（Edge 也在探测列表里）。
- **macOS**：`brew install --cask google-chrome`，或从官网装 Chrome。
- **Linux**：`sudo apt-get install -y chromium`（Debian/Ubuntu）、`sudo dnf install chromium`（Fedora）。

可选：`ffmpeg` 用于 `/v1/media/{name}/thumbnail` 生成视频缩略图；不装只影响这一个接口（返回 503）。

## 2. 启动

### Windows

```bat
start.bat
```

### Linux / macOS

```bash
chmod +x muse2api start.sh stop.sh
./start.sh            # 前台运行，Ctrl-C 退出
./start.sh --check    # 只看环境检查结果，不启动
```

后台常驻：

```bash
nohup ./muse2api > logs/out.log 2>&1 &        # 简单方式
./stop.sh                                     # 停止（按 data/muse2api.pid）
```

macOS 还想开机自启、崩溃自动重启：

```bash
./install-launchd.sh
./uninstall-launchd.sh                        # 卸载（保留 .env 与 data/）
```

## 3. 第一次打开

1. 首次启动会在 `.env` 里生成 `MUSE2API_KEY`（形如 `m2a_...`），并打印在启动日志里。
2. 浏览器打开 `http://127.0.0.1:18610/admin`，在登录页粘贴这个 key。
   **不要用 `?key=` 打开**，那会把密钥写进访问日志和浏览器历史。
3. 在「账号池」里点「获取 Cookie」登录 muse.ai，账号加进来后即可调用 `/v1/*`。

客户端接入：

```bash
curl http://127.0.0.1:18610/v1/models \
  -H "Authorization: Bearer $MUSE2API_KEY"
```

把 `base_url` 填成 `http://<这台机器>:18610/v1`、`api_key` 填上面的 key，就能被 Cherry Studio、Open WebUI、
Codex、各类 OpenAI SDK 直接使用。

## 4. 常见配置（改 `.env` 后重启生效）

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `MUSE2API_KEY` | 自动生成 | 管理与 API 鉴权密钥 |
| `MUSE2API_HOST` / `MUSE2API_PORT` | `0.0.0.0` / `18610` | 监听地址与端口 |
| `MUSE2API_PUBLIC_BASE` | 空 | 对外地址。响应里的媒体 `url` 永远是绝对地址：留空时按请求头 `X-Forwarded-Proto/Host` 推断，都没有才回落 `http://127.0.0.1:<PORT>`。**被别的机器或容器调用时建议显式填写**，如 `https://muse.example.com` |
| `MUSE2API_CHROMIUM` | 自动探测 | 浏览器可执行文件完整路径 |
| `MUSE2API_CONCURRENCY` | 8（模板里写 2） | 最大并发生成任务数；一个任务一个无头标签页，内存小的机器调低 |
| `RUST_LOG` | `info` | 日志级别 |

## 5. 升级

停掉服务 → 把新包里的 `muse2api`(`.exe`) 覆盖旧的 → 启动。`data/` 与 `.env` 不用动，
数据格式与 Python 版 v1.6.12 逐字段兼容，可以直接接管旧部署的数据目录。

```bash
./stop.sh && cp -f /path/to/new/muse2api ./muse2api && ./start.sh
```

## 6. 排障

| 现象 | 处理 |
| --- | --- |
| 启动报「没找到 Chromium/Chrome」 | 装浏览器，或在 `.env` 里写 `MUSE2API_CHROMIUM=` 完整路径 |
| `/admin` 打不开 | 看端口是否被占用：`./start.sh --check`；容器里跑要确认端口已映射 |
| 返回的媒体 `url` 指向 `127.0.0.1` | 客户端和本服务不在同一台机器：设 `MUSE2API_PUBLIC_BASE` |
| 视频缩略图 503 | 装 `ffmpeg` |
| 想看详细日志 | `.env` 里 `RUST_LOG=debug` 后重启 |

更完整的接口清单、兼容度说明与实测记录见仓库 README：<https://github.com/weihualiu/muse2api>
