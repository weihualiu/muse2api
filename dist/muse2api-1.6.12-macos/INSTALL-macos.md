# muse2api · macOS 部署说明

一个 5.6 MB 的静态二进制，没有 Python/Node 依赖。它自己拉起一个无头 Chrome 去操作
muse.ai 网页端，对外提供 OpenAI 兼容接口。

## 包内容

```
muse2api-1.6.12-macos/
├── muse2api                 主程序（单文件二进制）
├── start.sh                 启动（前台，自动检查环境、生成 .env）
├── stop.sh                  停止（pidfile → 进程名兜底）
├── install-launchd.sh       装成开机自启的用户级服务
├── uninstall-launchd.sh     卸载该服务
├── .env.example             配置模板
├── README.md                接口、配置项、已实测项与已知差异
├── data/                    数据目录（账号、任务、生成的图片/视频）
└── logs/                    launchd 模式的日志
```

管理页（91 KB 单页）已经编译进二进制，`data/` 与 Python 版逐字段兼容，可以互相接管。

## 前置条件

| 项目 | 要求 |
| --- | --- |
| 系统 | macOS 12 及以上 |
| 芯片 | 用 `file muse2api` 看：显示 `universal` 则 Intel/Apple Silicon 通用；只显示 `arm64` 则仅 Apple Silicon |
| 浏览器 | **必须**装 Google Chrome、Chromium 或 Edge 之一（三者选其一即可，自动探测 `/Applications`） |
| ffmpeg | 可选，只用于视频缩略图；不装则该接口返回 503，不影响视频本身 |
| 磁盘 | 每支 6 秒视频约 1–8 MB，按用量留空间 |

## 三步启动

```bash
tar -xzf muse2api-1.6.12-macos.tar.gz
cd muse2api-1.6.12-macos

# 若压缩包是浏览器/邮件下载的，先去掉隔离属性，否则会被 Gatekeeper 拦下
xattr -d com.apple.quarantine muse2api 2>/dev/null || true
chmod +x muse2api start.sh stop.sh install-launchd.sh uninstall-launchd.sh

./start.sh --check      # 只体检：浏览器路径、端口、数据目录
./start.sh              # 前台启动，Ctrl-C 退出
```

启动日志里会出现：

```
muse2api (rust) listening on http://0.0.0.0:18610
管理面板: http://127.0.0.1:18610/admin  ·  接口: http://127.0.0.1:18610/v1
未配置 MUSE2API_KEY，已自动生成并写入 .env: m2a_xxxxxxxx
```

打开 `http://127.0.0.1:18610/admin`，粘贴这个 `m2a_...` 密钥登录（密钥存在浏览器
localStorage，下次直接进）。**不要用 `?key=` 打开**，那会写进访问日志和浏览器历史。

## 接入账号

1. 管理页 →「获取 Cookie」，按提示在浏览器里登录 muse.ai 后复制整段 cookie；
2. 「账号池」→ 粘贴 → 保存，卡片上会显示周用量百分比、重置日期与倒计时；
3. 点「刷新额度」会真的打开设置面板读一次（约 18 s），别频繁点。

cookie 关键项是 `hatch_sess` / `hatch_vml` / `hatch_gw`。**`expires_at` 只是属性日期，
不代表会话有效**，服务只认 `GET /api/session` 返回 200；失效时卡片会变红并写明原因，
换一份 cookie 即可。

## 开机自启（launchd）

```bash
./install-launchd.sh      # 生成 ~/Library/LaunchAgents/com.muse2api.agent.plist 并加载
tail -f logs/muse2api.log # 看日志
./uninstall-launchd.sh    # 卸载（data/ 里的账号和产物不受影响）
```

launchd 模式下崩溃会被自动拉起（`KeepAlive`），日志写到 `logs/muse2api.log`。

## 客户端接入

```bash
curl http://127.0.0.1:18610/v1/models -H "Authorization: Bearer m2a_xxx"

curl http://127.0.0.1:18610/v1/chat/completions \
  -H "Authorization: Bearer m2a_xxx" -H "Content-Type: application/json" \
  -d '{"model":"muse-spark","messages":[{"role":"user","content":"你好"}]}'
```

任何 OpenAI SDK 把 `base_url` 指向 `http://127.0.0.1:18610/v1` 即可；
模型名：`muse-spark`（对话）、`muse-image`（生图）、`muse-video`（生视频）。

## 常见问题

**「无法打开 muse2api，因为无法验证开发者」**
压缩包经浏览器下载会带 quarantine 属性，执行 `xattr -d com.apple.quarantine muse2api`。
本二进制未做代码签名与公证。

**启动报「没找到 Chromium/Chrome」**
装 Chrome，或在 `.env` 里写完整路径：
`MUSE2API_CHROMIUM=/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`。

**端口被占用**
改 `.env` 的 `MUSE2API_PORT`，或先 `./stop.sh`。`lsof -iTCP:18610 -sTCP:LISTEN` 可查占用人。

**视频缩略图 503**
没装 `ffmpeg`。`brew install ffmpeg` 后重启服务即可。

**想从别的机器访问**
默认监听 `0.0.0.0`，但 macOS 防火墙可能拦。建议前面套一层反代（Caddy/Nginx）并启用 HTTPS：
密钥走明文 HTTP 传出去不安全。

**并发很高会不会卡**
每支视频/图片都要占一个无头浏览器标签。示例配置的 `MUSE2API_CONCURRENCY=2` 是按普通
Mac 定的；内存富裕可调到 4–8，别把机器压到换页。

**备份/迁移**
只需要备份 `data/`（`accounts.json`、`tasks.json`、`generation-queue.json`、
`media/` 里的产物）。Rust 版保留未知字段，可以直接拿 Python 版的 `data/` 顶上。

## 校验

压缩包旁边的 `SHA256SUMS` 用来校验下载完整性（把它和 tar.gz 放在同一目录）：

```bash
shasum -a 256 -c SHA256SUMS
```
