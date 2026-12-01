# muse2api（Rust 重写版）

把 [muse.ai](https://muse.ai/) 网页端的多模态能力封装成 OpenAI 兼容 API 的 **Rust 实现**。
行为对齐原 Python 版（v1.6.12），HTTP 接口、`.env` 配置项、`data/*.json` 存储格式逐字段兼容，
可以直接接管已有部署的数据目录。

```
浏览器（用户/智能体）
      │  OpenAI 协议
      ▼
┌──────────────────────────────────────────┐
│ axum  (单进程, tokio 多线程)              │
│  ├ /v1/chat/completions  SSE             │
│  ├ /v1/images/*  /v1/videos/*            │
│  └ /admin/*  + admin.html                │
├──────────────────────────────────────────┤
│ 账号池 / 槽位信号量 / 排队 / 并行对冲      │
├──────────────────────────────────────────┤
│ 一条 WebSocket（CDP 多路复用）             │
│   ├ BrowserContext #1 ── page ── cookie A │
│   ├ BrowserContext #2 ── page ── cookie B │
│   └ BrowserContext #N ...                 │
└──────────────────────────────────────────┘
      │ CDP
      ▼  headless Chromium
```

## 为什么用 Rust 重写

原实现是「HTTP 框架 + 浏览器驱动」的胶水服务，瓶颈不在算法而在**资源占用与并发模型**：

| 维度 | Python 版 | Rust 版 | 说明 |
| --- | --- | --- | --- |
| 并发模型 | 每个请求一个线程 + 阻塞 `ws.recv()` | **tokio 任务 + `.await`** | 200 个排队请求 = 200 个 future，不占 200 个线程栈 |
| CDP 通信 | 每次调用拿锁、逐条读直到 id 匹配 | **单连接 + pending 表多路复用** | 大 base64 结果不会挡住其他调用的响应 |
| 启动到可服务 | 1.5–4 s（解释器导入 + 预热） | **0.11 s**（实测） | 进程内无解释器预热环节 |
| 流式吐字 | 生成器 + 线程间队列 | **mpsc + `Body::from_stream`** | 无跨线程拷贝阻塞 |
| 部署 | Python 3.10 + 7 个包 | **一个 5.6 MB 静态二进制**（实测） | `scp` 即部署，无依赖地狱；管理页已内嵌 |

> 关于常驻内存：Rust 一定比「解释器 + 7 个包 + GIL 堆」的 Python 少，但**本机没有可采信的数字**
> —— 服务端会把 Chromium 拉成自己的子进程，`ps`/`top` 在此环境被策略禁用、`getrusage(RUSAGE_CHILDREN)`
> 读数把浏览器算进来了，无法干净分离。要看真实值请在部署机上用
> `docker stats`（容器）或 `ps -o rss= -p $(pgrep -f muse2api)`（裸机）自行采样，
> 浏览器进程另算。

业务语义保持不变：账号池轮转、48h 会话续期、VM 唤醒、额度读取、
独立代理上下文、并发互斥、上游过载时的双路对冲、参考素材校验，
全部按原实现的规则移植（包括那些"看起来多余但踩过坑"的细节）。

## 快速开始

```bash
cargo build --release

cp .env.example .env          # 按需修改 MUSE2API_KEY
./target/release/muse2api     # 默认监听 0.0.0.0:18610
```

打开 `http://127.0.0.1:18610/admin`，在登录页粘贴密钥（保存在本机 localStorage，下次自动进入）。
**不要用 `?key=` 打开**，那会把密钥写进访问日志和浏览器历史。

管理页是参照 [www222fff/muse2api](https://github.com/www222fff/muse2api) 的 dashboard 重排的中文单页：
左侧导航（概览 / 账号池 / 任务 / 媒体库 / 接口测试 / 接入文档 / 获取 Cookie）、浅色/深色主题、
响应式布局；接口仍只调用本服务原有的 `/admin/*`，没有新增后端行为。每个账号卡片直接显示
**周用量百分比 + 进度条 + 面板给的重置日期与倒计时**（数据来自 `account.quota` 缓存，
点「刷新额度」或「刷新全部额度」才会打开设置面板实时读取）。

系统依赖只有 Chromium 和（可选）FFmpeg：

```bash
# Debian / Ubuntu
sudo apt-get install -y chromium ffmpeg
```

## 下载预编译包 / 发版

不想装 Rust 就直接用 [Releases](https://github.com/weihualiu/muse2api/releases) 里的压缩包，
解压后 `start.sh`（Windows 双击 `start.bat`）即可；包内 `README.md` 是安装说明。

| 平台 | 文件 |
| --- | --- |
| Windows x86_64 | `muse2api-<版本>-windows-x86_64.zip` |
| Linux x86_64（glibc ≥ 2.35） | `muse2api-<版本>-linux-x86_64.tar.gz` |
| macOS Apple Silicon | `muse2api-<版本>-macos-arm64.tar.gz` |
| macOS Intel | `muse2api-<版本>-macos-x86_64.tar.gz` |

另有 `SHA256SUMS.txt` 用于校验（`sha256sum -c SHA256SUMS.txt`）。

### 一键发版（GitHub Actions）

工作流文件：[`.github/workflows/release.yml`](.github/workflows/release.yml)

1. 打开仓库 **Actions → Release → Run workflow**；
2. `version` 填版本号（留空则用 `Cargo.toml` 里的版本，填 `1.6.13` 或 `v1.6.13` 都行），
   按需勾选 `prerelease`（标为预发布）/ `draft`（先存草稿）；
3. Run。流水线会依次：`cargo test`（不过就不发版）→ 四个平台编译、打包 →
   自动建 `v<版本>` 的 annotated tag → 建 Release → 挂上 4 个压缩包和 `SHA256SUMS.txt`。

也可以走命令行，版本号取自 tag：

```bash
git tag v1.6.13 && git push origin v1.6.13
```

- 手动触发时若同名 tag 已存在会直接失败，避免老版本的资产被悄悄覆盖；要重发就先删掉对应的 tag / Release。
- 标签只有和默认分支上的工作流一起存在时才会出现在 Actions 页面。
- 想加平台（比如 Linux arm64）就在 `release.yml` 的 matrix 里加一行，
  `platform` 是压缩包名后缀，`target` 是 Rust 三元组；打包脚本会自动带上对应的启动脚本。

本地打同样的包（在宿主机上）：

```bash
cargo build --release --target aarch64-apple-darwin     # 换成自己的 target
bash scripts/package.sh 1.6.13 macos-arm64 aarch64-apple-darwin
# → dist-assets/muse2api-1.6.13-macos-arm64.tar.gz
```

```powershell
cargo build --release --target x86_64-pc-windows-msvc
pwsh ./scripts/package.ps1 -Version 1.6.13 -Platform windows-x86_64 -Target x86_64-pc-windows-msvc
```

## 接口

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/v1/chat/completions` | 对话，支持 `stream=true` SSE |
| POST | `/v1/responses` | OpenAI Responses API（Codex 默认走这个） |
| POST | `/v1/images/generations` | 文生图（OpenAI Images 全字段） |
| POST | `/v1/images/edits` | 图生图，multipart 或 JSON（支持 `image[]` 多图） |
| POST | `/v1/images/variations` | 生成变体，不需要 prompt（multipart 或 JSON） |
| POST | `/v1/images/tasks` | 异步生图（202 + 轮询，本网关扩展） |
| GET | `/v1/images/tasks/{id}` | 轮询生图任务 |
| POST | `/v1/videos` | 创建视频任务 |
| GET | `/v1/videos/{id}` | 轮询视频任务 |
| GET | `/v1/media/{name}` | 生成的媒体文件 |
| GET | `/v1/media/{name}/thumbnail` | 视频缩略图（ffmpeg 按需生成） |
| GET | `/v1/models` | 模型列表（muse-spark / muse-image / muse-video，带 OpenAI 的 `created` 字段） |
| GET | `/v1/models/{id}` | 查单个模型；别名（如 `gpt-4o`）不进清单，返回 404 |
| GET | `/healthz` `/readyz` | 存活 / 就绪探针 |

管理接口与 Python 版一致：`/admin/status`、`/admin/accounts*`、
`/admin/tasks*`、`/admin/media*`、`/admin/apikey*`、`/admin/generation-queue`、
`/admin/keepalive/status`。管理页（`admin.html`）已重写为参考 dashboard 风格的单页，
只调用上述接口，不新增后端行为。

## `/v1/images*` 与 OpenAI 的兼容度

三个端点（generations / edits / variations）共用同一套校验，字段按官方 SDK 的
`ImageGenerateParams` / `ImageEditParams` / `ImageCreateVariationParams` 对齐：

| 字段 | 行为 |
| --- | --- |
| `prompt` | generations / edits 必填（≤32 000 字符）；variations 可省略，省略时用「保持主体与风格生成变体」 |
| `model` | 白名单：`muse-image`、`dall-e-*`、`gpt-image-*`（前缀放行后续版本）、`chatgpt-image-latest`；未知模型 → **404 `model_not_found`**；缺省 `muse-image` |
| `n` | 1–10，**顺序生成 n 张**（每张都真实消耗额度） |
| `size` | `WIDTHxHEIGHT` 解析成宽高比写进提示词；`auto`/缺省不加约束；边长 ≤4096、宽高比须在 1:3–3:1，否则 400 |
| `quality` | `low/medium/high/xhigh/max/auto/standard/hd` → 转成画质提示语 |
| `style` | `vivid/natural` → 转成风格提示语 |
| `background` | `transparent/opaque/auto` → 转成背景提示语；`transparent` 会把 `output_format` 钉成 png，配 `output_format=jpeg` 直接 400 |
| `output_format` | `png/jpeg/webp` **真转码**（`image` crate 解码后重编码）；`gif/svg` → 400 |
| `output_compression` | 0–100，仅 jpeg 生效；webp 只能无损，忽略压缩率 |
| `response_format` | `url` / `b64_json`；缺省跟随模型家族：`gpt-image*`、`chatgpt-image*` 用 `b64_json`（与 OpenAI 一致），其余用 `url` |
| `stream` | SSE，事件为 `image_generation.completed`（每张一条，含 b64_json、created_at、size、quality、output_format） |
| `mask` / `moderation` / `user` / `safety_identifier` / `partial_images` | 接受但不改变生成行为（muse 没有对应通道），见下方差异表 |

响应：`created` + `data[{url 或 b64_json, revised_prompt}]`，并回显实际生效的
`output_format` / `quality` / `background` / `size`（`size` 是**真实像素**，不是请求值）。
`url` **始终是带 scheme 的绝对地址**（如 `http://192.168.1.9:18610/v1/media/xxx.webp`）：
按 `MUSE2API_PUBLIC_BASE` → `X-Forwarded-Proto`/`X-Forwarded-Host` → `Host` → `127.0.0.1:<port>`
的顺序推断。客户端（Arcreel、各类 SDK）会把它直接当 URL 解析，返回相对路径会得到
`artifact URL scheme is not allowed: (none)` 这类报错。
错误：400 带 `param` 与 `code`（如 `{"param":"size","code":"invalid_value"}`）、
JSON 解析失败 400 `invalid_json`、未鉴权 401 且**先于请求体解析**返回。

有意保留的差异：

1. `output_format` 缺省时**保持源格式**（多为 webp），不主动重编码——省带宽与 CPU，
   响应里会如实回显真实格式；想统一成 png 就显式传 `output_format=png`。
2. `partial_images` 只能接受不能兑现：muse 一次性给成品，没有中间帧。
3. `mask` 不上送（传了反而污染生成），只在响应里正常返回结果。
4. `n>1` 是串行生成，耗时按 n 倍算。
5. `size` 只控制构图比例：muse 的实际分辨率由网页决定（实测 1:1 出 498×498、
   2:3 出 1280×1920），所以响应 `size` 回的是真实像素。

## 配置

所有 `MUSE2API_*` 环境变量（或 `.env`）含义与 Python 版相同：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `MUSE2API_KEY` | 自动生成 | 管理与 API 鉴权密钥，`m2a_` 开头 |
| `MUSE2API_HOST` / `MUSE2API_PORT` | `0.0.0.0` / `18610` | 监听地址 |
| `MUSE2API_CHROMIUM` | 自动探测 | Chromium 可执行文件 |
| `MUSE2API_CDP_PORT` | `19210` | CDP 调试端口 |
| `MUSE2API_CONCURRENCY` | `8` | 最大并发生成任务数 |
| `MUSE2API_IMAGE_TIMEOUT` / `_VIDEO_TIMEOUT` / `_CHAT_TIMEOUT` | 240 / 600 / 300 | 生成时限（秒） |
| `MUSE2API_REF_IMAGE_LOCAL_FILES` | `0` | 是否允许读取服务器本地参考文件 |
| `MUSE2API_REF_IMAGE_PRIVATE_FETCH` | `0` | 是否允许抓取内网/本机参考 URL（默认防 SSRF） |
| `MUSE2API_ESTIMATE_USAGE` | `0` | 按字符粗估 token，并打 `X-Muse2api-Usage: estimated` |
| `MUSE2API_TOOL_PROTOCOL` | `0` | 是否注入工具调用协议（默认关闭，见下） |
| `MUSE2API_BUSY_RETRIES` / `_BUSY_RETRY_DELAY` | 3 / 20 | 上游媒体服务过载后的重试策略 |
| `MUSE2API_VIDEO_HEDGE` / `_WINDOW` | 1 / 1200 | 过载期视频双路并行，先出片者为准 |
| `MUSE2API_FORCE_DOWNLOAD` | `0` | 排障用：跳过 blob 直取，强制走下载兜底（见「验证状态」） |

## 数据兼容

`data/accounts.json`、`data/tasks.json`、`data/generation-queue.json` 结构不变。
Rust 版会保留文件里的未知字段（`#[serde(flatten)]`），所以两个版本可以交替启动、
共用同一个数据目录做灰度/回滚。

## 与 Python 版的差异

刻意保留的差异只有这些：

- **不再有"在线一键升级"**：Rust 版是编译产物，改成 `git pull && cargo build --release` 后重启。
  管理页上的升级横幅接口未实现（返回 404）。
- **扩展包下载 / cookie 助手页**（`/admin/extension*`、`/admin/cookie-helper`）未移植；
  这两个功能只是分发静态文件，直接 `cp -r extension/` 即可。
- **`/v1/media/{name}` 的 Range 只做单段**：`bytes=a-b` / `bytes=a-` / `bytes=-n` 返回 206，
  多段 Range 退回 200 全量（浏览器与播放器实际只用单段）。Python 版走 Starlette
  `FileResponse`，多段也支持。
- 参考素材的 MIME 嗅探、时长校验、SSRF 防护按原逻辑重写，但错误文案略有合并。
- **`/v1/images*` 比 Python 版更贴 OpenAI 规范**（这是有意加强，不是回归）：
  新增 `variations` 路由、`size/quality/style/background/output_format/
  output_compression/n/stream` 全部生效、`png/jpeg/webp` 真转码、错误体带 `param`/`code`。
  Python 版只收了 `prompt/model/size/response_format`，其余字段忽略。

## 验证状态（重要）

### 真号实测（2026-11-30，一次完整闭环）

| 项目 | 结果 |
| --- | --- |
| `POST /admin/accounts/{id}/test` | `ok:true`，48 s（含页面加载 + 读额度） |
| 会话续签 | `/api/session` 正常，cookie 轮换后 `expires_at` 自动前移 |
| 额度读取 | 18.5 s；从设置页 DOM 拿到「免费版 / 周限额重置时间：12月5日 / 已使用 83%」→ `plan=免费版`、`weekly_used_pct=83.0`、`weekly_reset=12月5日` |
| 生图（同步） | 200，126 s，`via=blob`，1600×1600 WebP 384 KB，内容与提示词一致 |
| 生图（带参考图 `images/edits`） | 200，39 s，`via=blob`，1600×1600；产物哈希 ≠ 上传素材哈希，未把参考图当成品交付 |
| 生图（强制下载兜底） | 200，36 s，`via=download`，1920×1280 WebP，**与 blob 同分辨率** |
| 正常模式回归 | 200，38 s，`via=blob`，1920×1280，`mime=image/webp` |

截图/视图核对：三张产物分别为「木桌上的红苹果」「同一苹果变绿（编辑成功）」「窗台上的马克杯」，
无 UI 残留、无水印、无缩略图糊化，说明选择器、查看器取原图、上传素材哈希比对全部对现网页面成立。

### 这一轮修掉的真实缺陷（都是真号才暴露的）

1. **下载兜底从来没成功过**：`open_page` 给 Chromium 设的下载路径是
   `data/downloads/context-<id>/`（每上下文隔离），而兜底在监视父目录
   `data/downloads/` —— 文件其实下载了，只是永远看不见，180 s 后报「已生成但未能取回文件」。
2. **兜底假设页面有「下载/保存」按钮**：现网附件气泡上没有这个按钮（实测
   `aria-label` 里没有 下载/保存/download），所以原实现必然返回 `none`。
   现在改为「服务端带 cookie 直取 → 页面按钮 → 合成 `<a download>`」三级。
3. **兜底会把原图降级成缩略图**：原图取字节失败后 `selected_src` 落到附件缩略图，
   交付 498×332 而调用方要 1024。现在优先用查看器拿到的原图地址下载。
4. **下载路径的宽高是错的**：直接沿用附件元数据（缩略图尺寸），1920×1280 会报成 498×332。
   新增 `image_dimensions()`（PNG/JPEG/WebP VP8X/VP8/VP8L）按真实文件头解析，并加了单测。
5. **重置时间从来没解析出来**：现网简体面板写的是「周限额重置时间：12月5日」，
   旧正则只认「每週上限將於 X 重設」和英文 `Weekly limit resets on X`，所以 `weekly_reset` 一直为空。
   现在四种写法都认，并补了 3 个解析单测（`quota_reads_*`）。

### 环境/机制侧确认

- 编译零警告；`cargo build --release` 产 5.6 MB 单二进制，启动到可服务 0.11 s。
- 接口矩阵：`/healthz` `/readyz` `/v1/models`（无 key → 401）、`/admin`（内嵌 91 590 B 单页）、
  账号 batch 导入/改标签/启停/删除、`/admin/status` `/admin/tasks` `/admin/media`
  `/admin/generation-queue` `/admin/apikey`、异步任务排队与轮询。
- 管理页：登录、概览用量条、账号卡（用量/重置倒计时）、任务、媒体、接口测试、文档七个页面
  用真实账号数据在 1440 px 与 500 px 宽度、浅色/深色下逐页截图核对；点「刷新额度」实测
  18 s 返回并回填卡片。
- 重启/退出：SIGTERM 后 1 s 内退出、Chromium 子进程全部回收、端口释放；
  遗留 `queued/processing` 任务在下次启动被标为失败并写明原因。
- `cargo test`：49 个单测通过（尺寸解析 4 + 额度/重置时间 3 + MP4/WebM 时长 5 + 扩展名判定 2 +
  工具协议嗅探 3 + 工具调用解析 1 + Range 解析 2 + 请求体上限 1 + 模型清单/别名 5 +
  图像转码 7 + OpenAI Images 兼容 14 + 参考素材回填 1 + 绝对地址解析 1）。

### `/v1/images*` 兼容实测（2026-12-01）

零额度部分（无账号实例，校验在生成之前完成）：

| 用例 | 结果 |
| --- | --- |
| 缺 `prompt` / `n=0` / `n=11` / `size=abc` / `size=100x1000` | 400，`param` 分别指向 `prompt` / `n` / `size` |
| `output_format=gif`、`background=transparent&output_format=jpeg` | 400 `param=output_format` |
| `model` 传未知名 | 404 `code=model_not_found`，`param=model` |
| `n` 传字符串 `"1"` | 400 `code=invalid_json`（不再是 axum 的纯文本 422） |
| variations / edits 不带图 | 400 `param=image` |
| 上传 0 字节文件 | 400「参考素材为空（0 字节）」（原先会直穿到网页端变成空附件） |
| 未鉴权 + 非法 body | **401 优先**（鉴权提取器在 body 反序列化之前跑） |

真号三次生成（额度 93% → 95%）：

| 用例 | 结果 |
| --- | --- |
| `output_format=jpeg` + `response_format=url` | 200 / 103.6 s，落盘 `.jpg`（JPEG `ffd8ffe0`，84 967 B），`/v1/media` 返回 `image/jpeg`、Range 206，原 webp 已删除 |
| 官方 SDK `model=gpt-image-2` 不传 `response_format` | 47.0 s，`ImagesResponse` 解析成功，默认 `b64_json`（644 408 字符），解码为 webp **1280×1920** |
| SDK 不传 `output_format` | 响应 `output_format=webp`（回显真实格式，未强行转码） |
| `variations` + multipart 上传 | 65.2 s，`output_format=png` → 3.4 MB PNG，2:3 竖版 |

这轮真号抓到的 bug：multipart 上传的参考图**没有回填**进内部请求，prompt 构造误判成
「当前未提供任何参考图」，与实际附件自相矛盾（variations 第一次跑出来的提示词就是这个）。
已用 `attach_refs()` 修掉并补了单测。

`data[].url` 曾经是相对路径（`/v1/media/x.webp`），下游客户端把它当 URL 解析会直接失败
（Arcreel 报 `artifact URL scheme is not allowed: (none)`，虽然文件确实已落盘）。
现在按 `MUSE2API_PUBLIC_BASE` → 反代头 → `Host` → `127.0.0.1:<port>` 推断，**永远返回绝对地址**：

| 访问方式 | 响应里的 `url` |
| --- | --- |
| `curl 127.0.0.1:18610` | `http://127.0.0.1:18610/v1/media/x.webp` |
| `curl 192.168.1.9:18610`（LAN） | `http://192.168.1.9:18610/v1/media/x.webp` |
| 反代 + `X-Forwarded-Proto: https` | `https://muse.example.com/v1/media/x.webp` |
| 配 `MUSE2API_PUBLIC_BASE=https://api.example.com` | `https://api.example.com/v1/media/x.webp` |

真号复跑一次（额度 95% → 96%，37.7 s，1920×1280 webp）确认 `url` 已是绝对地址。

### 模型列表实测（2026-12-01）

用 `openai` Python SDK 3.61 直接打 `/v1/models`：

| 用例 | 结果 |
| --- | --- |
| `client.models.list()` | `SyncPage[Model]`，3 条：`muse-spark` / `muse-image` / `muse-video`，`created=1735689600` |
| `client.models.retrieve("muse-video")` | 200，返回单个 model 对象 |
| `client.models.retrieve("gpt-4o")` | `NotFoundError` 404（别名只用于请求映射，不进清单） |
| 无 header / 错 key / 非 `Bearer` 前缀 | 401，OpenAI 错误结构 |
| `bearer <key>` 小写、`HEAD` | 200 |

列表是**静态元数据**，不依赖账号，也不消耗额度；账号状态看 `/readyz`。此轮补掉两处 schema 缺口：
`created` 字段（原先缺省会 SDK 解析成 `None`）与 `GET /v1/models/{id}`（官方 SDK 的
`models.retrieve()` 会打这个路径，原先 404）。

### 生视频 / 流式对话实测（2026-12-01，真号，周额度 83% → 88%）

| 项目 | 结果 |
| --- | --- |
| 文生视频 6 秒（`POST /v1/videos`，blob 通道） | `completed`，**68.0 s**，`via=blob`，1280×720，5.95 MB，容器 `ftyp/isom` + `moov/mdat` |
| 文生视频（`MUSE2API_FORCE_DOWNLOAD=1`） | `completed`，**99.0 s**，`via=download`（`synth:no-button` 合成 `<a download>`），1280×720，2.60 MB |
| 视频落盘与播放 | 扩展名 `.mp4`、`kind=video`、`mime=video/mp4`；`/v1/media/*.mp4` 返回 206 + `Content-Range`，切片字节与源文件逐字节一致 |
| 实际时长 | 第二支**精确 6.00 s**（`mvhd` timescale 1000 / duration 6000）；第一支 10.00 s。**`duration` 只是提示词约束，上游不保证** |
| 流式对话（`stream:true`） | `role` 帧 0.01 s 即到；首字约 14–16 s（上游思考时间）；475 字分成 **244 帧**在 33–37 s 连续输出，非一次性倾泻 |
| 流式收尾 | `finish_reason=stop` → 可选 `usage` 帧 → `data: [DONE]` |
| `usage` | 默认全 0（与 Python 版一致）；`MUSE2API_ESTIMATE_USAGE=1` 才估算 |
| 工具调用（流式，`MUSE2API_TOOL_PROTOCOL=1`） | 先 `tool_calls` 头帧（`id`/`name`/空 `arguments`），再参数帧 `{"city":"上海"}`，`finish_reason=tool_calls`，最后 `[DONE]` |
| 工具调用（非流式） | `object=chat.completion`，`finish_reason=tool_calls`，`message.content=null`，`tool_calls` 含完整参数 |
| 正文以 JSON 开头（工具开着） | 仍逐帧流式 16 帧、`finish=stop`，未被误判成工具调用 |

取字节通道实测日志：`成品已落盘 … ext=.mp4 mime=video/mp4 via=blob`、`… mime= via=download`；
兜底那条走的正是「合成 `<a download>`」，现网附件气泡确实没有下载按钮。

视频缩略图需要系统装有 `ffmpeg`；缺失时 `/v1/media/{name}/thumbnail` 返回 503
「Video preview unavailable」（与 Python 版一致，不影响视频本身下载播放）。

### 参考素材作为输入实测（2026-12-01，真号，额度 88% → 93%）

`videos` / `audios` / `files` 三个字段此前只验过时长校验，本轮各跑了一次真实生成：

| 输入 | 结果 |
| --- | --- |
| `videos`（2.8 MB / 5.76 s MP4） | `completed`，**183.8 s**，1920×1080，8.29 MB，`mvhd` **6.00 s**；产物首帧与参考帧构图一致、整体转黄昏暖调，5 s 帧有轻微推近 |
| `audios`（96 KB / 3 s 440 Hz WAV） | `completed`，**97.3 s**，1280×720，2.96 MB；产物音轨用 WebAudio 解码后 **RMS 0.19418、440 Hz 峰值 0.13730**，与参考 wav（0.19420 / 0.13732）一致 —— 原始音频被原样合入 |
| `files`（681 B PDF，正文“a cat sleeping on a windowsill at noon”） | `completed`，**75.6 s**，1280×720，1.25 MB；产物画面正是**窗台上睡着的橘猫** —— 文档内容被读取并用于生成 |

三种素材走的都是同一条 `attach_images()` 上传链路（`data:<mime>;base64` → 页面 file input →
`hatch-chat-attachment-presentation-*` 确认），日志里 `attachment=hatch-chat-attachment-presentation-video`
说明上游对非图片附件同样建了附件气泡。产物帧用 Chrome headless + CDP 把 `<video>` seek 到指定时间、
drawImage 到 canvas 后截图取出（本机没有可解码 H.264 的 ffmpeg，Playwright 自带的那份只认 VP8）。

### 这一轮真号暴露并修掉的问题

1. **`/v1/media/*` 声明了 `Accept-Ranges: bytes` 却完全不处理 `Range` 头**：一律回 200 全量。
   这比「不支持」更糟——Safari/iOS 拿到 200 会直接拒播，其他浏览器也拖不动进度条。
   现在按单段 Range 返回 206 + `Content-Range`，越界返回 416（Python 版用 Starlette
   `FileResponse` 原生就有，属于 Rust 侧回归）。新增 `parse_range()` 与 2 个单测。
2. **工具协议下的前缀嗅探太窄**：muse 实际把工具调用写成 `json {"name":…,"arguments":{…}}`
   ——没有代码围栏、还带 `json` 前缀。旧规则只看开头两字符（`{`/`[`/```` ``` ````），
   `js` 因此被判成普通文本，**整个工具调用被当成内容吐给调用方**，`finish_reason` 也错成 `stop`。
   现在改为状态机 `sniff_tool_prefix()`：等前缀可判定再决定，`json` 后面跟 JSON 才算工具调用，
   `JSON 是一种…` 这类正文仍然流式。用真号抓到的那串原始输出做了断言测试。
3. **工具协议分支吞掉上游错误**（前一轮已修，本轮补验）：错误帧正常发出，不再伪装成正常结束。
4. **成品扩展名可能整个错**（前一轮已修）：`blob.type` 为空时 WebM 会存成 `.mp4`；
   下载兜底临时名猜成 `.png` 后会被「以图片冒充视频」误拒。`resolve_ext()` 按文件头纠正。
5. **请求体上限只有 2 MiB，参考素材根本传不进来**：axum 的 `Json` / `Multipart` 提取器默认
   2 MiB，而业务上限是「单个 40 MiB / 合计 100 MiB」。任何稍大的参考图、以及**全部**参考视频/
   音频/文档都会在进业务校验前被 413 掉，返回的还是纯文本
   `Failed to buffer the request body: length limit exceeded`，不走 OpenAI 错误结构。
   Python 版（Starlette）没有这个默认值，属于 Rust 侧回归。现在整个 router 挂
   `DefaultBodyLimit::max(MAX_REQUEST_BODY)`（100 MiB × 4/3 + 16 MiB ≈ 149 MiB），
   并补 1 个单测锁住「上限 > base64 膨胀后的素材总量」。正是这条卡住了参考视频这一路，
   所以它此前一直「没跑过」。

### 不需要额度也能验证的部分

| 项目 | 方法 | 结果 |
| --- | --- | --- |
| MP4 时长解析 | 手工构造 `ftyp`+`moov/mvhd`（v0 32 位 / v1 64 位） | `6.0` / `12.0` 秒；截断与垃圾输入返回 `None` |
| WebM 时长解析 | 构造 EBML `Segment/Info`（含 `TimecodeScale`、`Duration`） | `6.0` / `2.5` 秒，含默认时基 |
| 参考视频时长限制 | 真 HTTP 上传 240 s 与 2 s 的 MP4 | 240 s → 400「参考素材[0]: 参考视频时长 240 秒，超过 120 秒限制」；2 s → 正常入队 |
| 视频任务状态机 | 用失效号触发，观察 `queued→processing→failed` | 状态、`progress`、`total_elapsed`、错误原文、提示词注入（「时长严格为 6 秒」、16:9）均正确 |
| 流式错误帧 | 同上 | 先 `role` 帧、再 `error` 帧后断流；与 Python 版一致（都不补 `[DONE]`） |
| 工具协议错误帧 | `MUSE2API_TOOL_PROTOCOL=1` 同上 | 修复前回一个空的 `finish_reason: stop`，现正常发 `error` 帧 |
| 成品扩展名 | 单测覆盖「`blob.type` 为空 + WebM 字节」 | 得 `.webm`；修复前退化成 `.mp4`，下载兜底甚至退化成 `.png` 被误拒 |
| Range 解析 | 单测覆盖闭区间/开区间/后缀/越界/多段 | 206 的区间正确、越界 416、多段与非法格式退回 200 |
| 请求体上限 | 单测断言上限 > 100 MiB 的 base64 膨胀值、> 单张 40 MiB 膨胀值 | 修复前 axum 默认 2 MiB，参考视频必挂 413 |
| 图像转码 | 单测：png↔jpeg/webp 互转、JPEG 质量影响体积、垃圾输入拒绝、同格式透传 | 7 个用例全过（`ffd8` / `RIFF…WEBP` 魔数校验） |
| OpenAI Images 校验 | 单测 14 个 + 无账号实例 12 个 HTTP 用例 | 见上文「`/v1/images*` 兼容实测」 |

### 尚未验证

- 代理（`MUSE2API_PROXY`）与多账号并发切换：单号环境无法覆盖。
- 参考素材**混用**（例如同时传视频 + 图片 + 文档）只有单类型实测过；多附件时的
  `[视频1]/[图片1]` 编号与顺序是否被上游正确对应，未跑过。
- 额度耗尽后的行为（`weekly_used_pct` 接近 100% 时上游如何拒绝）未跑到。
- `/v1/images*` 的 `n>1` 只做了校验层验证，**没有真跑多图**（会成倍消耗额度）；
  `stream=true` 的 SSE 事件结构与单测一致，但未用真号端到端跑过。
- `edits` 的真实生成（multipart 带图）只验证到「解析 + 校验通过 + 走到生成」，
  没有真号出图；其与 variations 共用同一条 `handle_images`，variations 已实跑。

### 排障开关

`MUSE2API_FORCE_DOWNLOAD=1` 会让取字节时跳过 blob 直取，强制走下载兜底。
兜底链路平时不执行，没有这个开关就无法验证它还有效（本轮的三处缺陷正是靠它暴露的）。
返回体与日志里的 `via` 会如实标出实际通道：`blob` / `http`（服务端直取）/ `download`（页面下载）。
