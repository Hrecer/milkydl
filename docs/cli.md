# milkydl CLI 文档

> 定位：无头、纯 CLI 下载器。输入 BV 号（或 av 号 / 视频 URL / 收藏夹 fid），按归档数据规范 v1.0 输出归档目录。

---

## 0. 形态

- 形态：独立 git repo，单 crate（不用 workspace）。
- 二进制：`milkydl`。
- 不包含：数据库、Web UI、定时任务、通知、多账号、任何常驻进程。文件层是唯一状态。
- 归档输出格式：见 §5（归档数据规范 v1.0）。

```
milky-dl/
├─ Cargo.toml / Cargo.lock
├─ README.md
├─ docs/
│  └─ cli.md
├─ src/
│  ├─ main.rs            clap 入口
│  ├─ input.rs           BV/av/URL/b23/fid 解析
│  ├─ state.rs           cookie + suspend_until 持久化
│  ├─ options.rs         FilterOption/并发/限速等运行参数
│  ├─ progress.rs        NDJSON 事件输出
│  ├─ resolve.rs         view 信息解析与 probe 探测
│  ├─ workflow.rs        单视频完整流水线
│  ├─ fav.rs             收藏夹同步
│  ├─ check.rs           可用性扫描 → status.json
│  ├─ format/            v1.0 写出器（纯 JSON/文件层）
│  │  ├─ mod.rs          atomic write、ISO 时间、quality/codec 名称表
│  │  ├─ video.rs        video.json
│  │  ├─ favorite.rs     favorite.json
│  │  ├─ download.rs     download.json（含 history 合并）
│  │  ├─ status.rs       status.json
│  │  └─ cover.rs        封面下载 + 魔数嗅探扩展名
│  ├─ downloader.rs      分块下载、断点续传与源池调度
│  ├─ utils/             文件名清洗等工具
│  └─ bilibili/          B 站接口客户端与弹幕、字幕解析
└─ ...
```

---

## 1. 模块职责

| 模块 | 职责 |
|---|---|
| `bilibili/credential.rs` | WBI 签名、二维码登录、Cookie 自动刷新、buvid3 获取。 |
| `bilibili/subtitle.rs` | SRT 字幕序列化，含 `format_time`。 |
| `bilibili/error.rs` | `BiliError`、风险控制与常规错误判定。 |
| `bilibili/danmaku/mod.rs` | 弹幕模块导出。 |
| `bilibili/danmaku/model.rs` | 弹幕 seg.so protobuf 定义（手写 prost）。 |
| `bilibili/danmaku/danmu.rs` | `Danmu` / `DanmuType`。 |
| `bilibili/danmaku/drawable.rs` | 弹幕绘制实体。 |
| `bilibili/danmaku/canvas/mod.rs` | `DanmakuOption`、`CanvasConfig`、轨道分配。 |
| `bilibili/danmaku/canvas/lane.rs` | 弹幕碰撞计算。 |
| `bilibili/danmaku/ass_writer.rs` | ASS 输出（供 `derived/`）。 |
| `bilibili/danmaku/writer.rs` | 弹幕 JSON 与 ASS 写出：`write_json(path)` 与 `write_ass(path, option)`。JSON 必须在任何画布转换**之前**从原始 `Danmu` 列表生成（见 §4 注意点 1）。 |
| `utils/filenamify.rs` | 文件名清洗（收藏夹目录名）。 |
| `downloader.rs` | 分块下载、重试、断点续传、源池冷却与并发调度；ffmpeg 路径与并发配置由调用方传入。 |
| `bilibili/client.rs` | 请求客户端封装：默认 UA/Referer、gzip、超时 10s、cookie 拼装、限流、`check_refresh`、`wbi_img`、`inner_client`。 |
| `bilibili/video.rs` | `get_view_info`（wbi/view）、`get_tags`、`get_danmaku_writer`、`get_danmaku_segment`、`get_page_analyzer`（qn=127/fnval=4048/fourk=1）、`get_subtitles`（过滤 AI 字幕）、`get_pages`。 |
| `bilibili/analyzer.rs` | `VideoQuality` / `AudioQuality` / `VideoCodecs` / `FilterOption` / `Stream` / `BestStream` / `PageAnalyzer::best_stream` / `Stream::urls`（CDN 排序）。 |
| `bilibili/favorite_list.rs` | `get_info`、`into_video_stream`（ps=20、order=mtime、has_more 翻页）、只读列表扫描。 |
| `bilibili/me.rs` | `get_created_favorites`（`fav/folder/created/list-all`，登录后可列自己的收藏夹）+ `FavoriteItem` 类型 + `mid()`。 |
| `bilibili/mod.rs` | `MIXIN_KEY`（ArcSwapOption）+ `set_global_mixin_key`、`Validate`、`ErrorForStatusExt`（403/412 → BiliError）、`WbiSign` + `sign_request`、`Stat`、`PageInfo` / `Dimension` / `Video` 导出；`VideoInfo` 枚举保留 `Detail` + `Favorite` 两个变体，`Detail` 保留全部字段（含 staff/is_upower_*/redirect_url/state，check 命令要用）。 |

---

## 2. 依赖（Cargo.toml）

```
anyhow 1.0.103 (backtrace)   arc-swap 1.9.2 (serde)   async-tempfile 0.8.0 (uuid)
chrono 0.4.45 (serde)        clap 4.6.1 (env,string)  cookie 0.18.1
dirs 6.0.0                   float-ord 0.3.2          futures 0.3.32
hex 0.4.3                    leaky-bucket 1.1.2       md5 0.8.1
memchr 2.8.3                 once_cell 1.21.4         parking_lot 0.12.5
prost 0.14.4                 rand 0.10.2              regex 1.13.0
reqwest 0.13.4 (query,form,charset,cookies,gzip,http2,json,rustls-no-provider,stream; default-features=false)
rsa 0.10.0-rc.18 (sha2)      rustls 0.23.41 (ring)    serde 1.0.228 (derive)
serde_json 1.0.150           serde_urlencoded 0.7.1   sha2 0.10.9
strum 0.28.0 (derive)        thiserror 2.0.18         tokio 1.52.3 (full)
tokio-util 0.7.18 (io,rt)    ua_generator 0.5.70      qrcode（终端二维码）
```

不需要：sea-orm、axum、handlebars、quick-xml、lettre、croner、sysinfo、git2/built、validator、uuid（除非 tempfile 要）、base64、either、itertools、toml。
版本号用 `env!("CARGO_PKG_VERSION")`。

---

## 3. CLI 契约

```bash
milkydl video <BV|av|URL>... [--fav <fid>] [--p all|1,3] [--force] [--dry-run]
milkydl fav <fid|URL> [--limit N] [--refresh-meta]
milkydl fav <fid|URL> --list [--since RFC3339] [--full] [--json]
                                          # 只读扫描云端列表，不下载、不写归档
milkydl check <BV...> | --fav <fid>       # 写 status.json，串行 ≥1.2s，412/-352 立即停
milkydl login                             # 终端二维码，保存加密 credential 到 state.bin
milkydl auth-status [--json]              # 只输出 loggedIn，不输出凭据
milkydl resolve <BV|av|URL> [--json]      # 只打印解析结果，不下载
milkydl probe <BV|av|URL> [--json]        # 只探测分 P/画质/估算大小，不下载
milkydl probe <BV> --exact --quality 80 --min-quality 80 --json
                                          # 选中画质做 Range 0-1 精确探测，不下载
```

全局参数：
- `--data-root <path>`（必填或存 state；只用于 library/tmp，默认无，防误写）
- `--state-root <path>`（登录态目录；缺省跟随 `--data-root`，调用方可显式指定用户数据目录下的 `auth/`）
- `--ffmpeg <path>`（默认 "ffmpeg"，启动时 `-version` 探测，失败即退出）
- `--json`：stdout 输出 NDJSON 事件（默认人类可读日志也走 stderr）
- 不提供 `--cookie`：凭据不进入 argv。登录只用 `login`，登录态只写 `state.bin`。
- `--concurrency <n>`（分块并发，默认 4，可由调用方传入）、`--rate-limit <n>/<ms>`（默认 4/250）
- 画质/编码：`--quality <max>`（默认 127）、`--min-quality`、`--codec avc,hevc,av1`、`--no-hdr`、`--no-dolby`、`--no-hires`、`--no-dolby-audio`
  - `probe --exact` 必须把 `--quality` 与 `--min-quality` 设为同一档，否则拒绝探测；下载要锁定同一档时也这样传。
- `--no-danmaku`、`--no-subtitle`、`--no-cover`、`--no-ass`（默认全写；ass 指 derived/）
- `--force`：已完整的视频也重下（download.json 记 history）

stdout NDJSON 事件（`--json` 时）：
```json
{"type":"hello","version":"0.1.0","protocol":1}
{"type":"video_start","bvid":"BV1..","pages":3}
{"type":"page_progress","bvid":"BV1..","page":1,"downloaded":10485760,"total":337424126,"speed":8388608,"stage":"download"}
{"type":"page_done","bvid":"BV1..","page":1,"bytes":337424126,"sha256":".."}
{"type":"video_done","bvid":"BV1..","dir":"重点-示例夹-1000000001/BV1.."}
{"type":"risk","message":"412","suspendUntil":".."}
{"type":"error","bvid":"BV1..","page":1,"stage":"download","code":-404,"message":"稿件不可见","fatal":false}
```

### 3.1 probe 探测协议

`probe` 只读，不写归档文件，也不下载媒体。默认（不加 `--exact`）每 P 调一次 `playurl`，列出全部视频/音频流；`size` 字段存在时用它，否则用 `bandwidth × 分 P 时长 / 8` 估算，事件里 `estimated=true`。

```json
{"type":"probe_video","bvid":"BV1..","title":"..","pages":1}
{"type":"probe_page","page":1,"cid":1000000001,"title":"..","durationSeconds":1496,"width":1920,"height":1080}
{"type":"probe_track","page":1,"kind":"video","quality":80,"qualityName":"1080P","codec":"AVC","bandwidth":2500000,"sizeBytes":467500000,"estimated":false,"width":1920,"height":1080,"frameRate":"30"}
{"type":"probe_track","page":1,"kind":"audio","quality":30280,"qualityName":"192K","codec":"M4A","bandwidth":320000,"sizeBytes":59840000,"estimated":true,"width":null,"height":null,"frameRate":null}
{"type":"probe_size","page":1,"videoBytes":467500000,"audioBytes":59840000,"totalBytes":527340000,"exact":true}
{"type":"probe_totals","pages":1,"totalBytes":527340000,"exact":true,"failedPages":0}
{"type":"probe_done","pages":1,"totalBytes":527340000,"exact":true}
```

`--exact` 时用 `--quality/--min-quality` 选中的画质，复用 `PageAnalyzer::best_stream` 选流，再对视频/音频各发一次 `Range: bytes=0-1`，从 `Content-Range` 读精确总字节数；只取 2 字节，不下载响应体。单 P 大约 1 次 view + 1 次 playurl + 2 次 Range；多 P 线性增长。某 P 探测失败发 `probe_error` 并继续，`probe_totals.exact=false`。

`probe_size` 的 `totalBytes = videoBytes + audioBytes` 是下载流大小；ffmpeg 合并后的 `p<N>.mp4` 会多少量容器开销，最终以 `page_done.bytes` 为准。

`page_progress` 在下载中每 250ms 发一次，`speed` 是字节/秒的 10 点平滑值；视频+音频两路合计，`total` 可能为 0（服务器未给长度），消费方应把这种情况当作未知总量。断点续传或流刷新重试时 `downloaded` 可能回跳或略超 `total`，消费方应把百分比夹在 0–100；最终以 `page_done.bytes` 为准。

### 3.2 云端收藏夹列表扫描（fav --list）

`fav <fid> --list` 只读调用 `/x/v3/fav/resource/list`（`ps=20`、`order=mtime`、`type=2`、`platform=web`），不下载、不写归档，只发 NDJSON 事件。

```json
{"type":"cloud_favorite","fid":1000000001,"title":"重点示例夹","mediaCount":35,"observedAt":"2026-12-13T14:42:03+08:00"}
{"type":"cloud_video","bvid":"BV1..","aid":1000000001,"title":"..","upper":{"mid":10000001,"name":"示例UP"},"durationSeconds":4128,"cover":"http://i2.hdslb.com/..","publishedAt":"2024-09-01T19:00:00+08:00","favoritedAt":"2026-12-11T19:27:01+08:00","pageCount":1,"attr":0,"invalid":false}
{"type":"cloud_scan_done","pages":2,"videos":35,"cursor":"2026-12-11T19:27:01+08:00","reachedEnd":true,"full":true}
```

- `cloud_favorite` 每轮只发一次；`mediaCount` 是收藏夹当前总数，不是本轮新增数。
- `cloud_video` 按 `medias[]` 原顺序逐条发；时间字段是 `+08:00` RFC3339，缺失时为 `null`。失效判定：`invalid = attr 既不是 0 也不是 4`（0/4 视为有效）；失效条目也照常输出，`bvid` 可能为空，消费方用 `aid` 兜底识别。
- `cloud_scan_done.pages` 是实际请求到的最后一页；`videos` 是本轮发出的条数；`cursor` 是本轮见到的最大 `favoritedAt`，可直接作为下次 `--since`；`reachedEnd` 表示是否读到列表末尾（增量提前停止时为 `false`）；`full` 表示本轮是否全量。
- 增量：`--since <RFC3339>` 时从第一页按 `mtime` 读，遇到 `favoritedAt < since` 立即停；`favoritedAt == since` 仍会输出，避免同一秒新增被漏掉。`--full` 忽略 `--since` 拉全量；两者都不传等同于全量。
- 失败：分页请求或 `has_more` 解析失败直接返回非零退出，不推进 cursor；消费方不应把本轮结果写入缓存。

退出码：0 全成功 / 1 有失败 / 2 参数或环境错误。

---

## 4. 实现注意点

1. **弹幕 JSON 必须在画布转换之前生成**。`Canvas::draw()`（canvas/mod.rs:106）会把 Top/Bottom/Reverse 全部改成 Float 再画 ASS；必须保持先写 JSON 再画 ASS 的顺序。
2. **mode 命名要改成 v1.0**。`write_danmaku_json` 写的是 `right/left/top/bottom`（ArtPlayer 旧格式），v1.0 要求 `scroll/reverse/top/bottom`：`DanmuType::Float→"scroll"`、`Reverse→"reverse"`、`Top→"top"`、`Bottom→"bottom"`。字段名 `timeSeconds`（不是 `time`）、颜色 `#rrggbb` 小写。items 按 timeSeconds 升序。
3. **封面扩展名必须嗅探**。B 站封面 URL 常是 `.jpg` 但内容是 PNG/WebP。下载到临时文件后按魔数定扩展名（PNG `89 50 4E 47`、JPEG `FF D8`、WebP `RIFF....WEBP`），最终文件名 `cover.<ext>`，`video.json.cover.file` 写实际名。`isPlaceholder` 判定：URL 含 `be27fd62c99036dce67efface486fb0a88ffed06`。
4. **`get_danmaku_segment` 的 content-type 断言**：要求 `application/octet-stream`，否则把响应体拼进错误信息。保留该断言，但注意错误信息里 `res.text()` 已消费 body。
5. **弹幕分段枚举**：用 `ceil(duration/360)`（video.rs:122）。
6. **Hi-Res(FLAC) 音频合 mp4**：`-strict unofficial` 可用，Chromium 能播，保持默认，`--no-hires` 可关。
7. **`FilterOption` 默认值**：video 8K→360p、audio Hi-Res→64K、codecs AVC,HEV,AV1、no_* 全 false。
8. **WBI mixin key 每次命令启动时拉一次**（nav 接口），进程存活期内不刷新；fav 同步可能跑很久，key 日更不影响（同日内有效）。失败重试一次。
9. **风控识别**：`Validate` 里 code -352 / v_voucher → `RiskControlOccurred`；`ErrorForStatusExt` 里 412/403 → `InvalidStatusCode`；`is_risk_control_related()` 汇总。CLI 层加：命中即写 `state.suspend_until = now+2h` 并中止整轮。
10. **`fetch_parallel` 探测**：stream 用 `Range: bytes=0-0`（B 站 HEAD 可能 404），普通文件用 HEAD + Accept-Ranges。
11. **`multi_fetch_and_merge` 的 ffmpeg 参数**：`-c copy -strict unofficial -f mp4 -y`。可加 `-movflags +faststart`（播放器起播更快），加在 `-y` 前。
12. **`PageInfo.dimension.rotate != 0` 时宽高互换**（写 video.json pages[].width/height 时同样处理）。
13. **收藏夹目录复用**：目录名 `重点-<filenamify(title)>-<fid>`。若 library 下已存在以 `-<fid>` 结尾的目录（标题改过名），**复用旧目录不重命名**（只增不删）；找不到才按当前标题新建。
14. **散装视频（无 --fav 的单 BV）**：放进 `重点-未分类-0`（fid=0 占位，符合目录名规则 `重点-(.+)-(\d+)`，会显示为一个叫"未分类"的收藏夹）。`favorite.json` 也写（fid=0、title=未分类）。
15. **status.json 不要 note 字段**。只有 state/code/message/checkedAt。
16. **frozen 态的产生信号**：
    - `Detail.state != 0`（非开放浏览）→ frozen
    - `redirect_url.is_some()`（实为番剧/影视）→ frozen
    - `is_upower_exclusive && !is_upower_play`（充电专享无权）→ frozen
    - 错误码 -404/62002/62004/62012 → invalid
    - 412/-352/-101/-799/网络错误 → unknown（412/-352 额外触发全局暂停+中止扫描）
17. **time 格式**：全部 `to_rfc3339` 本地时区（+08:00），秒精度（B 站为 Unix 秒）。`archivedAt`/`observedAt`/`collectedAt`/`checkedAt`/`downloadedAt` 同格式。
18. **原子写**：tmp 文件 + rename。
19. **下载器返回的 sha256**：合并后文件流式 SHA-256（1MB 缓冲）。
20. **`Stream::urls(cdn_sorting)`** 的 CDN 排序保留（upos > cn > mcdn > pcdn）。

---

## 5. 归档数据规范 v1.0 写出器（字段映射表）

### 5.1 `video.json`
| 字段 | 取值 |
|---|---|
| schemaVersion: 1 / kind: "video" | 常量 |
| bvid | 输入/接口 |
| title | Detail.title |
| description | Detail.intro（`desc` 字段，保留换行） |
| publishedAt | Detail.pubtime → RFC3339 本地 |
| createdAt | Detail.ctime → 同上 |
| durationSeconds | Σ pages[].durationSeconds |
| owner.mid/name/avatarUrl | Detail.upper.{mid,name,face} |
| pages[] | Detail.pages[]：cid、number=page、title=part、durationSeconds=duration、width/height（rotate 互换） |
| tags[] | `get_tags()` 返回的字符串数组 |
| stats{view,danmaku,reply,favorite,coin,share,like,collectedAt} | Detail.stat + 采集时刻 |
| cover{file,sourceUrl,isPlaceholder} | 嗅探后的实际文件名、Detail.cover、占位图 hash 判定 |
| favoritedAt | fav 同步时来自 Favorite 变体 fav_time；单 BV 为 null |
| archivedAt | 本次写 video.json 的时刻 |

### 5.2 `favorite.json`（夹级一份）
fid、title（`FavoriteListInfo`）、resourceType: 2、observedAt: 本次同步时刻。

### 5.3 `download.json`（视频级）
```json
{ "schemaVersion":1, "kind":"download",
  "pages": { "1": {
    "videoStream": {"quality":127,"qualityName":"8K","codec":"HEVC"},
    "audioStream": {"quality":30280,"qualityName":"192K"},   // 无声视频为 null
    "merge": "ffmpeg -c copy",
    "sizeBytes": 337424126, "sha256": "..", "downloadedAt": "..",
    "tool": "milkydl@0.1.0", "ffmpeg": "<ffmpeg -version 首行版本串>"
  }},
  "history": [ ...同 pages[N] 结构，另加 "page": N ]
}
```
- qualityName 映射：16→360P 32→480P 64→720P 80→1080P 112→1080P+ 116→1080P60 120→4K 125→HDR 126→杜比视界 127→8K 30216→64K 30232→132K 30280→192K 30250→杜比全景声 30251→Hi-Res。
- codec 名：AVC→"AVC"、HEV→"HEVC"、AV1→"AV1"。
- history 合并：旧 pages[N] 压入 history，新记录覆盖 pages[N]；history 上限 20（超出丢最旧）。
- Mixed 流（flv/mp4 单流）：videoStream=该流摘要、audioStream=null。

### 5.4 `p<N>.danmaku.json`
`{schemaVersion:1,kind:"danmaku",page:N,items:[{timeSeconds,mode,color,text}]}`，见 §4 注意点 1/2。有弹幕才写。

### 5.5 `p<N>.<lang>.srt`
`subtitle.body.to_string()`，lang 用接口返回的 `lan`。AI 字幕已在接口层过滤。

### 5.6 `status.json`
`{schemaVersion:1,kind:"status",state,code,message,checkedAt}`。

### 5.7 `derived/p<N>.danmaku.ass`
`DanmakuWriter::write_ass` 输出。失败只 warn，不影响主产物。

---

## 6. 单视频流水线（workflow.rs）

```
ensure dirs: <favDir>/<BV>/  （与 derived/）
write favorite.json（若该夹首次出现）
get_view_info → 校验 kind/字段 → tags → 写 video.json（先写，后补 download.json）
for each page（page 级并发 2）:
    get_page_analyzer → best_stream（失败→STREAM_REFRESH_ATTEMPTS=2 轮刷新重试）
    stage 事件：parsing（解析流地址）→ downloading（传输中）→ merging（ffmpeg 合并中）
    download_streams → data_root/tmp/work/<rand>/ 清洗与合并（与最终文件同盘，完成后同盘 rename 归位，无跨盘拷贝）→ 落盘 p<N>.mp4（sha256 → size）
    download.json pages[N] 更新（原子写，保留 history）
    danmaku：get_danmaku_writer → write_json(p<N>.danmaku.json) + write_ass(derived/p<N>.danmaku.ass)
    subtitle：get_subtitles → p<N>.<lang>.srt
cover：Downloader::fetch → 嗅探 → cover.<ext>
```

工作区与清理：
- 清洗/合并中间文件统一放 `data_root/tmp/work/<rand>/`（不再用系统 TEMP），work 目录每次下载命令启动时清理超过 24h 的孤儿目录（进程被杀时 Drop 不执行留下的）。
- `tmp/resume/` 是断点续传数据，失败保留供重试，不参与孤儿清理，不要手动删。

幂等/跳过规则（`--force` 关闭）：
- 视频级：`video.json` 存在 且 所有 pages 的 `p<N>.mp4` 存在 且 `download.json.pages[N].sizeBytes == 磁盘 size` → 整体跳过（记 skipped 事件）。
- 单页：文件存在且大小匹配 → 跳过该页。
- 不完整的页 → 重下并记 history。
- 只增不删：任何情况下不删除已有文件（除非明确的 .tmp 残留）。

fav 同步（fav.rs）：
- `get_info` → 确定/复用目录 → 写 `favorite.json`（每次更新 observedAt）
- `into_video_stream()` 全量翻页（ps=20, order=mtime），**不提前停止**（用户删过本地目录时也能补回）；只对缺失/不完整的视频执行下载；`--limit N` 截断。
- 收藏夹内视频的 `favoritedAt` 取流里的 `fav_time`。

---

## 7. 事件协议与调用约定

- `login --json` 的 NDJSON 事件：
  - `{"type":"hello","version","protocol":1}` —— 进程启动
  - `{"type":"qrcode","url","svg"}` —— 二维码就绪；`svg` 为 240×240 SVG 字符串（qrcode crate 渲染，深色 `#191a1c` / 浅色 `#f5f6f2`），可直接内联显示
  - `{"type":"pending","message","scanned"}` —— 仅首次与状态变化时发送（未扫描 / 已扫描待确认）
  - `{"type":"success","statePath"}` —— 凭据已加密写入 `auth/state.bin`
  - `{"type":"error","message","fatal":true}` —— 二维码过期 / 轮询超时
  - 凭据自动续期在每次下载运行内完成（check_refresh），无需额外动作。
- `auth-status --json` → `{"type":"auth_status","loggedIn":bool}`。`state.bin` = `MILKYDL-AUTH-1\n` + DPAPI(CurrentUser) 密文；非 Windows 构建拒绝回落到明文。程序不包含 `state.json` 读取或迁移入口。
- `favorites --json` → `{"type":"favorite_list","total":N,"favorites":[{"fid","title","mediaCount","mid"}]}`。接口：`/x/v3/fav/folder/created/list-all`，带本人凭据可读私密夹。
- `probe <BV> --json [--exact --quality qn --min-quality qn]`：`probe_video` / `probe_page` / `probe_track` / `probe_size` / `probe_totals` / `probe_done`，失败 `probe_error`；只读，不写归档。
- 画质参数：`video` / `fav` 调用显式带 `--quality <qn> --min-quality <qn>`；当前只开放 80（1080P）和 64（720P），两值相同表示锁定该档。
- `video <BV> --json`：`hello` / `video_start{bvid,pages}` / `page_progress{bvid,page,downloaded,total,speed,stage}`（250ms）/ `page_done{bvid,page,bytes,sha256}` / `page_skipped` / `video_done{bvid,dir}` / `video_skipped` / `risk{message,suspendUntil}` / `error{bvid,page,stage,code,message,fatal}`。
- `fav <fid> --json`：事件同上，末尾给 `fav_summary{title,total,downloaded,skipped,failed}`；只增不删。
- `fav <fid> --list --json [--since RFC3339] [--full]`：只读，事件 `cloud_favorite` / `cloud_video` / `cloud_scan_done`，不写归档；`cloud_scan_done.cursor` 可作为下次增量起点。
- 只读边界：不调用任何站端写接口。

---

## 8. 下载器行为

- **对半拆分**：`downloader.rs` 采用「调度器 + 工作队列 + `SourcePool`」结构。块重试 4 次耗尽 → `WorkItem::split()` 对半拆两段重新入队，递归到 64 KiB 单页粒度才报错。并发上限由调度器 `tasks.len() < concurrency` 保证，无等待者、无丢失唤醒。
- **错误分层**：`classify_download_error()` —— `BiliError::InvalidStatusCode`（403/412）→ 禁用该源；HTTP 408/429/5xx → 可重试（冷却 `250ms × min(失败数,8)`）；网络/超时/截断 → 可重试；其它 4xx → 禁用该源。源池按 `(失败次数, 在飞数, 下标)` 轮换。
- **m4s 前缀**：`normalize_m4s()` 检测前 9 字节是否全 `0x30`，命中则跳过 9 字节另存临时文件参与 ffmpeg 合并，合并完随其余临时文件一并清理。
- **风控暂停**：`state.suspend` + 各命令入口 `ensure_not_suspended`；`risk_error_of` 穿透 anyhow context 链，412 不会因 `.context()` 包装而漏检。
- **镜像竞速探测**：`Downloader::probe_sources()` 在分块下载前并发探测**全部**备份源（视频流用 `GET Range: bytes=0-0`，普通文件用 `HEAD`，5s 超时），按首字节延迟升序排列健康源，探测失败的源排尾部并预置 1 次失败计数（冷却后可兜底）。探测全失败 → 回退串行按原顺序换源。测速结果仅作用于下载源池顺序，不影响产物。
- **断点续传**：
  - 每流中间态持久化到 `data_root/tmp/resume/<key>/`（`data` + `meta.json`），key = sha256(最终路径|video/audio/stream) 前 32 hex；**不属于归档数据规范产物**，成功后整目录删除，失败保留供下次续传。
  - 块大小 20 MiB；`meta.json` 记录每块已写区间（块内相对坐标，合并相邻区间），原子写；**先写数据后记进度**，崩溃时进度只落后于数据，重下少量区间、绝不错位。
  - 续传请求带 `If-Range: <etag>`（探测响应有 ETag 时）；服务器返回 200（无视 Range）或 Content-Range 起点/总大小不符 → `ResumeInvalidated`，调度器清空进度、禁用该源并整轮重试一次（此后不带 If-Range）。
  - `meta` 与数据文件不一致（长度不符）时丢弃旧进度；成功后校验每块区间完整覆盖（预分配使文件长度检查失效）。
  - 采用「单数据文件 + 区间进度」，续传粒度更细且保持先数据后元数据的崩溃安全序。

---

## 9. 环境与命令

- 构建：`cargo build --release`；edition 2024；依赖源 USTC 镜像。
- ffmpeg：通过 `--ffmpeg` 指定（默认 `ffmpeg`）。
- 数据根：通过 `--data-root` 指定。

## 10. 红线

- 只读 B 站接口，不调用站端写接口。
- 只增不删：不删除任何本地归档文件；失效只写 status。
- 输出必须 100% 符合归档数据规范 v1.0；格式有疑问时以规范为准，不改规范。
- 下载协议细节以归档数据规范 v1.0 为准。
