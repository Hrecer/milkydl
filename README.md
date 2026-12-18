# milkydl

无头 CLI 下载器，用于 B 站收藏夹归档下载与检查，可配合 milkypuffie 使用。

## 功能

- 扫码登录：终端二维码登录，登录态由 Windows DPAPI（CurrentUser）加密保存到 `--state-root` 下的 `state.bin`（文件头 `MILKYDL-AUTH-1\n`）；登录态自动续期。
- 收藏夹同步：按收藏夹 fid（或收藏夹 URL）同步全部有效视频；支持 `--limit`、`--refresh-meta`；只读扫描 `--list` 支持 `--since` 增量与 `--full` 全量。
- 单视频下载：支持 BV 号、av 号、视频 URL 与 b23 短链；支持分 P 选择（`--p`）、强制重下（`--force`）、仅刷新字幕（`--refresh-subtitles`）、干跑（`--dry-run`）。
- 可用性检查：`check` 为视频写 `status.json`（`ok` / `invalid` / `frozen` / `unknown`），串行 ≥1.2 秒，遇 412/-352 立即落盘暂停状态并中止。
- 解析与探测：`resolve` 打印视频信息；`probe` 列出分 P、画质、编码与估算大小，`--exact` 用 Range 请求探测精确大小，不写归档。
- 归档输出：符合归档数据规范 v1.0；快速完整性以 `video.json` 与 `download.json` 账本核对；只增不删，修复/续传不预删已有副本。
- 下载行为：分块并发下载、块失败对半拆分重试、源池冷却、断点续传（`tmp/resume`）、m4s 前导填充剥离、工作区同盘原子归位（`tmp/work`）、风控暂停 2 小时并拒绝后续请求。

## 环境要求

- Rust 工具链（edition 2024）。
- ffmpeg 可执行文件：通过 `--ffmpeg` 指定，默认使用 PATH 中的 `ffmpeg`。
- Windows（登录态加密与 DPAPI 相关接口）。

## 构建与测试

```bash
cargo build --release   # 产物：target/release/milkydl.exe
cargo test
```

供 milkypuffie 使用时，将构建产物放到其 `resources/milkydl/milkydl.exe`；开发期也可直接使用 `../milky-dl/target/release/milkydl.exe`。

## 使用

```bash
milkydl --data-root <数据根> --state-root <登录态目录> login
milkydl --data-root <数据根> --state-root <登录态目录> --json auth-status
milkydl --data-root <数据根> --state-root <登录态目录> --json favorites

milkydl --data-root <数据根> --state-root <登录态目录> --ffmpeg <ffmpeg> \
  --json --quality 80 --min-quality 80 video <BV|av|URL>... [--fav <fid>] [--p all|1,3] [--force] [--dry-run]

milkydl --data-root <数据根> --state-root <登录态目录> --ffmpeg <ffmpeg> \
  --json --quality 80 --min-quality 80 fav <fid|URL> [--limit N] [--refresh-meta]

milkydl --data-root <数据根> --state-root <登录态目录> --json fav <fid|URL> --list [--since RFC3339] [--full]

milkydl --data-root <数据根> --state-root <登录态目录> --json check <BV...> | --fav <fid>
milkydl --data-root <数据根> --state-root <登录态目录> --json resolve <BV|av|URL> [--json]
milkydl --data-root <数据根> --state-root <登录态目录> --json probe <BV|av|URL> [--exact]
```

### 全局参数

| 参数 | 说明 |
|---|---|
| `--data-root <path>` | 数据根目录（环境变量 `MILKYDL_DATA_ROOT`） |
| `--state-root <path>` | 登录态目录；缺省跟随 `--data-root`（环境变量 `MILKYDL_STATE_ROOT`） |
| `--ffmpeg <path>` | ffmpeg 可执行文件，默认 `ffmpeg`（环境变量 `MILKYDL_FFMPEG`） |
| `--json` | stdout 输出 NDJSON 事件，人类可读日志走 stderr |
| `--concurrency <n>` | 分块并发数，默认 4 |
| `--rate-limit <limit>/<ms>` | API 限速，默认 `4/250` |
| `--quality` / `--min-quality` | 最高/最低画质，默认 127 / 16 |
| `--codec <list>` | 编码偏好，默认 `avc,hevc,av1` |
| `--no-hdr` / `--no-dolby` / `--no-hires` / `--no-dolby-audio` | 排除对应流 |
| `--no-danmaku` / `--no-subtitle` / `--no-cover` / `--no-ass` | 跳过对应产物 |
| `--force` | 已完整视频也重下并记入 history |
| `--refresh-subtitles` | 对已完整视频重新抓取字幕 |
| `--dry-run` | 只解析并报告计划，不下载 |

退出码：`0` 全部成功 / `1` 有失败 / `2` 参数或环境错误。

## 归档目录

```text
<data-root>/library/重点-<收藏夹名>-<fid>/
├─ favorite.json
└─ <BV>/
   ├─ video.json
   ├─ download.json
   ├─ status.json
   ├─ cover.<ext>
   ├─ p<N>.mp4
   ├─ p<N>.danmaku.json
   ├─ p<N>.<lang>.srt
   └─ derived/p<N>.danmaku.ass
```

下载临时文件位于 `<data-root>/tmp/work/`，断点续传数据位于 `<data-root>/tmp/resume/`。

## 安全与只读边界

- 对 B 站严格只读：仅扫码登录、Cookie 续期、读取视频信息与本人收藏夹，不调用站端写操作。
- 凭据只写入 `--state-root` 下的 `state.bin`，使用 Windows DPAPI（CurrentUser）加密；不提供 `--cookie` 参数，凭据不进入命令行或日志。
- 失效只写 `status.json`；不删除已有本地归档，不预删修复/续传副本。
