use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures::stream::{self, StreamExt, TryStreamExt};
use futures::stream::FuturesUnordered;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use crate::bilibili::{BestStream, BiliClient, BiliError, Credential, PageInfo, Video, VideoInfo};
use crate::downloader::{Downloader, TransferProgress};
use crate::format::download::{PageRecord, upsert_page_record};
use crate::format::favorite::write_favorite_json;
use crate::format::video::{VideoJsonInput, write_video_json};
use crate::options::RunOptions;
use crate::progress::Progress;

/// 散装视频（无收藏夹归属）的占位收藏夹
pub const UNCATEGORIZED_FID: i64 = 0;
pub const UNCATEGORIZED_NAME: &str = "未分类";

fn tool_string() -> String {
    format!("milkydl@{}", env!("CARGO_PKG_VERSION"))
}

/// 从错误链中提取风控类 BiliError（412/403 状态码、-352 风控响应、空流均算）。
/// 风控必须中止整轮并落盘 suspend，不能继续请求。
pub fn risk_error_of(e: &anyhow::Error) -> Option<BiliError> {
    e.chain()
        .filter_map(|c| c.downcast_ref::<BiliError>())
        .find(|b| b.is_risk_control_related())
        .cloned()
}

/// 记录风控暂停（2h）并通知
fn suspend_after_risk(ctx: DownloadCtx<'_>, e: &BiliError) -> Result<()> {
    let mut state = crate::state::State::load(&ctx.options.state_root)?;
    state.suspend(Duration::from_secs(2 * 3600));
    state.save(&ctx.options.state_root)?;
    ctx.progress
        .risk(&format!("检测到风控：{e}"), state.suspend_until.as_deref().unwrap_or(""));
    Ok(())
}

/// 收藏夹目录：重点-<name>-<fid>。
/// 若 library 下已有以 `-<fid>` 结尾的目录则复用（标题改过名也不重命名，只增不删）。
/// 注意必须比对完整数字段，避免 fid=123 误匹配 `-5123`。
pub async fn ensure_fav_dir(library_root: &Path, fid: i64, title: &str) -> Result<PathBuf> {
    let mut entries = tokio::fs::read_dir(library_root).await;
    if let Ok(entries) = &mut entries {
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("重点-") && parse_fav_fid(&name) == Some(fid) {
                return Ok(entry.path());
            }
        }
    }
    let dir = library_root.join(format!("重点-{}-{fid}", crate::utils::filenamify::filenamify(title)));
    tokio::fs::create_dir_all(&dir).await?;
    Ok(dir)
}

/// 从 `重点-<name>-<fid>` 目录名解析 fid（与 App 端同一规则，锚定末尾数字段）
pub fn parse_fav_fid(dir_name: &str) -> Option<i64> {
    dir_name.rsplit_once('-')?.1.parse().ok()
}

/// 一次 `video` 子命令的完整流水线：视频间并发（buffer_unordered），
/// 单视频失败不影响其余。
/// 未指定 --fav 时先扫库：视频已属于某个收藏夹目录则原地处理，避免重复归档。
pub async fn download_videos(
    ctx: DownloadCtx<'_>,
    inputs: &[String],
    fav: Option<i64>,
    pages_sel: &str,
) -> Result<()> {
    let options = ctx.options;
    let library_root = options.library_root();
    // dry-run 不建任何目录
    let fav_dir = if options.dry_run {
        library_root.clone()
    } else if let Some(fid) = fav {
        // 已存在的收藏夹目录优先复用；不存在才取真实标题新建。
        // 不能拿「收藏夹<fid>」当占位标题建目录——目录名只增不删，错名会永久留下。
        match find_fav_dir(&library_root, fid).await {
            Some(dir) => dir,
            None => {
                let info = crate::bilibili::FavoriteList::new(ctx.client, fid.to_string(), ctx.credential)
                    .get_info()
                    .await
                    .with_context(|| format!("获取收藏夹 {fid} 信息失败"))?;
                let dir = ensure_fav_dir(&library_root, fid, &info.title).await?;
                write_favorite_json(&dir, fid, &info.title).await?;
                dir
            }
        }
    } else {
        // 散装视频：目录在逐个视频时按需创建（视频已属某收藏夹则不会用到未分类，
        // 先建会留下一个永久空目录）
        library_root.clone()
    };

    // 视频间并发 + 风控即停
    let tasks = stream::iter(inputs.iter())
        .map(|raw| {
            let fav_dir = fav_dir.clone();
            async move {
                match crate::resolve::resolve_bvid(ctx.client, raw).await {
                    Ok(bvid) => {
                        let target_dir = if fav.is_none() && !options.dry_run {
                            // 找到已有收藏夹下的 BV 目录 → 取其父目录作为 fav_dir；
                            // 都没有才落到「未分类」并补 favorite.json
                            match find_existing_video_dir(&options.library_root(), &bvid).await {
                                Some(video_dir) => video_dir
                                    .parent()
                                    .map(|p| p.to_path_buf())
                                    .unwrap_or_else(|| fav_dir.clone()),
                                None => {
                                    match ensure_fav_dir(&fav_dir, UNCATEGORIZED_FID, UNCATEGORIZED_NAME).await {
                                        Ok(dir) => {
                                            if let Err(e) =
                                                write_favorite_json(&dir, UNCATEGORIZED_FID, UNCATEGORIZED_NAME).await
                                            {
                                                tracing::warn!("写未分类 favorite.json 失败：{e:#}");
                                            }
                                            dir
                                        }
                                        Err(e) => return (bvid.clone(), Err(e)),
                                    }
                                }
                            }
                        } else {
                            fav_dir.clone()
                        };
                        let result = download_single_video(ctx, &target_dir, &bvid, pages_sel).await;
                        (bvid, result)
                    }
                    Err(e) => (raw.clone(), Err(e)),
                }
            }
        })
        .buffer_unordered(options.video_concurrency);
    let mut risk_hit: Option<BiliError> = None;
    {
        let mut stream = tasks.take_while(|(_, result)| {
            if let Err(e) = result
                && let Some(b) = risk_error_of(e)
            {
                risk_hit = Some(b);
            }
            futures::future::ready(risk_hit.is_none())
        });
        while let Some((bvid, result)) = stream.next().await {
            if let Err(e) = result {
                ctx.progress.error_anyhow(Some(&bvid), "download", &e, false);
                tracing::error!("{bvid} 下载失败：{e:#}");
            }
        }
    }
    if let Some(e) = risk_hit {
        suspend_after_risk(ctx, &e)?;
        bail!("风控中止：{e}（已暂停 2 小时，后续运行自动拒绝）");
    }
    Ok(())
}

/// 单个视频的完整流程：元数据 → 封面与分 P 并发 → download.json
pub async fn download_single_video(
    ctx: DownloadCtx<'_>,
    fav_dir: &Path,
    bvid: &str,
    pages_sel: &str,
) -> Result<()> {
    let options = ctx.options;
    let video = Video::new(ctx.client, bvid, ctx.credential);
    let view = video.get_view_info().await?;
    let tags = video.get_tags().await.unwrap_or_default();
    let VideoInfo::Detail { pages, cover, .. } = &view else {
        bail!("view 接口返回了非 Detail 数据");
    };
    let pages = pages.clone();
    let selected = select_pages(&pages, pages_sel)?;

    let dir = fav_dir.join(bvid);

    // 幂等：视频完整（所有选中 P 的 mp4 与账本一致，且弹幕齐）→ 整体跳过。
    // --refresh-subtitles 时不整体跳过：进入页处理，视频/弹幕会按需跳过、字幕强制补抓
    if !options.force && !options.refresh_subtitles && video_complete(options, &dir, &selected).await {
        ctx.progress.video_skipped(bvid);
        tracing::info!("{bvid} 已完整，跳过（--force 可重下）");
        return Ok(());
    }

    ctx.progress.video_start(bvid, selected.len());

    // dry-run：只报告计划，不产生任何文件
    if options.dry_run {
        for page in &selected {
            tracing::info!(
                "{bvid} P{} {} ({}s {}x{}) 计划下载",
                page.page,
                page.name,
                page.duration,
                page.dimension.as_ref().map(|d| if d.rotate == 0 { d.width } else { d.height }).unwrap_or(0),
                page.dimension.as_ref().map(|d| if d.rotate == 0 { d.height } else { d.width }).unwrap_or(0),
            );
        }
        return Ok(());
    }

    tokio::fs::create_dir_all(&dir).await?;

    // 封面与分 P 并发：poster 下载与 page dispatch 同时进行
    let cover_fut = async {
        if options.no_cover || cover.is_empty() {
            return None;
        }
        match crate::format::cover::download_cover(ctx.downloader, cover, &dir, &options.download).await {
            Ok(name) => Some(name),
            Err(e) => {
                // 失败时保留旧封面引用：不能把一次网络抖动变成 video.json 里的 null
                tracing::warn!("{bvid} 封面下载失败（保留旧封面）：{e:#}");
                read_cover_file(&dir).await
            }
        }
    };
    let pages_fut = download_pages(ctx, &dir, bvid, &selected);
    let (cover_file, pages_result) = tokio::join!(cover_fut, pages_fut);

    // 无论分 P 成败都写 video.json：元数据先于完整下载落盘，只增不删。
    // favoritedAt 不在详情接口里：若已有 video.json 则原样保留（fav 同步写的值不能被抹掉）
    let existing_favorited_at = read_existing_favorited_at(&dir).await;
    write_video_json(
        &dir,
        VideoJsonInput {
            view: &view,
            tags: &tags,
            cover_file: cover_file.as_deref(),
            favorited_at: existing_favorited_at.as_deref(),
        },
    )
    .await?;

    pages_result?;

    let rel = dir
        .strip_prefix(options.library_root())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    ctx.progress.video_done(bvid, &rel);
    Ok(())
}

/// 按 fid 在 library 下查找已存在的收藏夹目录（末段数字精确匹配）
async fn find_fav_dir(library_root: &Path, fid: i64) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(library_root).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        if !entry.file_type().await.ok()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("重点-") && parse_fav_fid(&name) == Some(fid) {
            return Some(entry.path());
        }
    }
    None
}

/// 在库内所有 重点-* 收藏夹目录下查找已有视频目录
async fn find_existing_video_dir(library_root: &Path, bvid: &str) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(library_root).await.ok()?;
    while let Some(entry) = entries.next_entry().await.ok()? {
        if !entry.file_type().await.ok()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("重点-") {
            continue;
        }
        let candidate = entry.path().join(bvid);
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

/// 下载上下文：
/// 把跨函数共享的依赖打包，避免长参数列表。
#[derive(Clone, Copy)]
pub struct DownloadCtx<'a> {
    pub options: &'a RunOptions,
    pub client: &'a BiliClient,
    pub downloader: &'a Downloader,
    pub progress: &'a Progress,
    pub credential: &'a Credential,
}

/// 分 P 并发处理（buffer_unordered(page_concurrency)）
pub async fn download_pages(ctx: DownloadCtx<'_>, dir: &Path, bvid: &str, selected: &[PageInfo]) -> Result<()> {
    // 分 P 并发 + 风控即停
    let json_lock = Arc::new(Mutex::new(()));
    let tasks = stream::iter(selected.iter())
        .map(|page| {
            let json_lock = json_lock.clone();
            async move {
                download_one_page(ctx, dir, bvid, page, &json_lock)
                    .await
                    .with_context(|| format!("P{}", page.page))
            }
        })
        .buffer_unordered(ctx.options.page_concurrency);
    let mut failed = 0usize;
    let mut risk_hit: Option<BiliError> = None;
    let mut first_error: Option<anyhow::Error> = None;
    {
        let mut stream = tasks.take_while(|result| {
            if let Err(e) = result
                && let Some(b) = risk_error_of(e)
            {
                risk_hit = Some(b);
            }
            futures::future::ready(risk_hit.is_none())
        });
        while let Some(result) = stream.next().await {
            if let Err(e) = result {
                failed += 1;
                tracing::error!("{bvid} {e:#}");
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    if let Some(b) = risk_hit {
        return Err(anyhow::Error::new(b).context(format!("{bvid} 触发风控")));
    }
    if let Some(e) = first_error {
        // 保留原始错误链，附带失败计数
        return Err(e.context(format!("{bvid} {failed} 个分 P 处理失败")));
    }
    Ok(())
}

/// 单页处理：视频 / 弹幕 / 字幕三任务并发
async fn download_one_page(
    ctx: DownloadCtx<'_>,
    dir: &Path,
    bvid: &str,
    page: &PageInfo,
    json_lock: &Mutex<()>,
) -> Result<()> {
    let options = ctx.options;
    let page_path = dir.join(format!("p{}.mp4", page.page));
    let video_needed = options.force || !page_complete(dir, page).await;
    let danmaku_needed = !options.no_danmaku
        && (video_needed || !tokio::fs::metadata(danmaku_path(dir, page)).await.is_ok());
    // 字幕无法区分「本来就没有」和「没取到」：默认只在重下视频时抓，
    // --refresh-subtitles 强制对已完整视频补抓
    let subtitle_needed = !options.no_subtitle && (video_needed || options.refresh_subtitles);

    if !video_needed && !danmaku_needed && !subtitle_needed {
        ctx.progress.page_skipped(bvid, page.page as u32);
        return Ok(());
    }

    let video_fut = async {
        if !video_needed {
            return Ok::<(), anyhow::Error>(());
        }
        // 先落账本骨架：中途被杀会留下「账本存在但该页缺失」的痕迹，
        // 下次 page_complete 判否，不会把半截 mp4 当成完整文件
        {
            let _guard = json_lock.lock().await;
            crate::format::download::ensure_download_ledger(dir).await?;
        }
        let (bytes, sha256, streams) = download_page_video(ctx, bvid, page, &page_path).await?;
        {
            let _guard = json_lock.lock().await;
            let (video_stream, audio_stream, merge) = PageRecord::from_streams(&streams);
            upsert_page_record(
                dir,
                PageRecord {
                    page: page.page,
                    video: video_stream,
                    audio: audio_stream,
                    merge,
                    size_bytes: bytes,
                    sha256: sha256.clone(),
                    downloaded_at: crate::format::now_rfc3339(),
                    tool: tool_string(),
                    ffmpeg: options.ffmpeg_version.clone(),
                },
            )
            .await?;
        }
        ctx.progress.page_done(bvid, page.page as u32, bytes, sha256.as_deref());
        tracing::info!("{bvid} P{} 完成 {:.1} MB", page.page, bytes as f64 / 1048576.0);
        Ok(())
    };
    let danmaku_fut = async {
        if !danmaku_needed {
            return Ok(());
        }
        match fetch_danmaku(ctx, bvid, page, dir).await {
            Ok(()) => Ok(()),
            Err(e) => {
                // 风控必须上抛（对子任务风控错误 bail）；
                // 普通失败不阻断页面，danmaku.json 缺失会在下次运行自动补抓
                if let Some(b) = risk_error_of(&e) {
                    return Err(anyhow::Error::new(b).context(format!("P{} 弹幕触发风控", page.page)));
                }
                tracing::warn!("{bvid} P{} 弹幕获取失败（下次运行自动重试）：{e:#}", page.page);
                Ok(())
            }
        }
    };
    let subtitle_fut = async {
        if !subtitle_needed {
            return Ok(());
        }
        match fetch_subtitle(ctx, bvid, page, dir).await {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(b) = risk_error_of(&e) {
                    return Err(anyhow::Error::new(b).context(format!("P{} 字幕触发风控", page.page)));
                }
                tracing::warn!("{bvid} P{} 字幕获取失败：{e:#}", page.page);
                Ok(())
            }
        }
    };
    let (video_result, danmaku_result, subtitle_result) = tokio::join!(video_fut, danmaku_fut, subtitle_fut);
    video_result?;
    danmaku_result?;
    subtitle_result?;
    Ok(())
}

fn danmaku_path(dir: &Path, page: &PageInfo) -> PathBuf {
    dir.join(format!("p{}.danmaku.json", page.page))
}

/// 页面视频下载：analyzer → best_stream → 流刷新重试，
/// 成功返回 (字节数, sha256, 实际使用的流)
async fn download_page_video(
    ctx: DownloadCtx<'_>,
    bvid: &str,
    page: &PageInfo,
    page_path: &Path,
) -> Result<(u64, Option<String>, BestStream)> {
    const STREAM_REFRESH_ATTEMPTS: u32 = 2;
    let video = Video::new(ctx.client, bvid, ctx.credential);
    let mut last_err: Option<anyhow::Error> = None;
    let mut streams: Option<BestStream> = None;
    for attempt in 0..=STREAM_REFRESH_ATTEMPTS {
        let current = match streams.take() {
            Some(s) => s,
            None => {
                ctx.progress.stage(bvid, page.page as u32, "parsing");
                video
                    .get_page_analyzer(page)
                    .await?
                    .best_stream(&ctx.options.filter_option)?
            }
        };
        match download_with_progress(ctx, bvid, page, &current, page_path).await {
            Ok(()) => {
                let bytes = tokio::fs::metadata(page_path).await.map(|m| m.len()).unwrap_or(0);
                let sha256 = match file_sha256(page_path).await {
                    Ok(hash) => Some(hash),
                    Err(e) => {
                        tracing::warn!("{bvid} P{} sha256 计算失败：{e:#}", page.page);
                        None
                    }
                };
                return Ok((bytes, sha256, current));
            }
            Err(e) => {
                tracing::warn!(
                    "{bvid} P{} 第 {} 次下载失败{}：{e:#}",
                    page.page,
                    attempt + 1,
                    if attempt < STREAM_REFRESH_ATTEMPTS { "，刷新流地址重试" } else { "，放弃" }
                );
                last_err = Some(e);
            }
        }
    }
    Err(last_err.expect("at least one attempt"))
}

async fn download_with_progress(
    ctx: DownloadCtx<'_>,
    bvid: &str,
    page: &PageInfo,
    streams: &BestStream,
    page_path: &Path,
) -> Result<()> {
    let progress = TransferProgress::new();
    ctx.progress.stage(bvid, page.page as u32, "downloading");
    let on_merge = || ctx.progress.stage(bvid, page.page as u32, "merging");
    let mut download = Box::pin(download_streams(
        ctx.downloader,
        streams,
        page_path,
        ctx.options,
        &progress,
        &on_merge,
    ));
    let mut samples: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut emit = |bytes: u64| {
        let now = Instant::now();
        samples.push_back((now, bytes));
        while samples.len() > 10 {
            samples.pop_front();
        }
        let (first_at, first_bytes) = samples.front().copied().unwrap_or((now, bytes));
        let elapsed = now.duration_since(first_at).as_secs_f64();
        let speed = if elapsed > 0.0 {
            bytes.saturating_sub(first_bytes) as f64 / elapsed
        } else {
            0.0
        };
        ctx.progress
            .page_progress(bvid, page.page as u32, bytes, progress.total(), speed);
    };
    emit(0);
    loop {
        tokio::select! {
            result = &mut download => {
                emit(progress.downloaded());
                return result;
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                emit(progress.downloaded());
            }
        }
    }
}

async fn download_streams(
    downloader: &Downloader,
    streams: &BestStream,
    page_path: &Path,
    options: &RunOptions,
    progress: &TransferProgress,
    on_merge: &(dyn Fn() + Send + Sync),
) -> Result<()> {
    match streams {
        BestStream::Mixed(s) => {
            downloader
                .multi_fetch(&s.urls(options.cdn_sorting), page_path, &options.download, Some(progress))
                .await
        }
        BestStream::VideoAudio { video, audio: None } => {
            downloader
                .multi_fetch(&video.urls(options.cdn_sorting), page_path, &options.download, Some(progress))
                .await
        }
        BestStream::VideoAudio { video, audio: Some(audio) } => {
            downloader
                .multi_fetch_and_merge(
                    &video.urls(options.cdn_sorting),
                    &audio.urls(options.cdn_sorting),
                    page_path,
                    &options.download,
                    Some(progress),
                    Some(on_merge),
                )
                .await
        }
    }
}

/// 弹幕：JSON 真相层 + ASS 派生层（JSON 必须在画布转换之前从原始数据生成）
async fn fetch_danmaku(
    ctx: DownloadCtx<'_>,
    bvid: &str,
    page: &PageInfo,
    dir: &Path,
) -> Result<()> {
    let video = Video::new(ctx.client, bvid, ctx.credential);
    let writer = video.get_danmaku_writer(page).await?;
    writer.write_json(&danmaku_path(dir, page)).await?;
    if !ctx.options.no_ass {
        let ass_path = dir.join("derived").join(format!("p{}.danmaku.ass", page.page));
        if let Err(e) = writer.write_ass(ass_path, &ctx.options.danmaku_option).await {
            tracing::warn!("{bvid} P{} ASS 生成失败（不影响主产物）：{e:#}", page.page);
        }
    }
    Ok(())
}

/// 字幕：按语言写 p<N>.<lang>.srt（AI 字幕已在上游过滤）
async fn fetch_subtitle(
    ctx: DownloadCtx<'_>,
    bvid: &str,
    page: &PageInfo,
    dir: &Path,
) -> Result<()> {
    let video = Video::new(ctx.client, bvid, ctx.credential);
    let subtitles = video.get_subtitles(page).await?;
    let tasks = subtitles
        .into_iter()
        .map(|subtitle| {
            let path = dir.join(format!("p{}.{}.srt", page.page, subtitle.lan));
            async move { tokio::fs::write(path, subtitle.body.to_string()).await }
        })
        .collect::<FuturesUnordered<_>>();
    tasks.try_collect::<()>().await?;
    Ok(())
}

/// 流式计算 SHA-256
pub async fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 解析 --p 选择：all 或 1,3,5。重复序号去重——同页两个任务会并发写同一个 mp4。
pub fn select_pages(pages: &[PageInfo], selection: &str) -> Result<Vec<PageInfo>> {
    if selection.trim().eq_ignore_ascii_case("all") {
        return Ok(pages.to_vec());
    }
    let mut wanted: Vec<i32> = Vec::new();
    for part in selection.split(',') {
        let n = part.trim().parse::<i32>().context("--p 格式应为 all 或 1,3,5")?;
        ensure!(n > 0, "--p 的序号必须 ≥ 1");
        if !wanted.contains(&n) {
            wanted.push(n);
        }
    }
    let selected: Vec<PageInfo> = pages
        .iter()
        .filter(|p| wanted.contains(&p.page))
        .cloned()
        .collect();
    if selected.is_empty() {
        bail!("--p 没有匹配到任何分 P（共 {} 个）", pages.len());
    }
    Ok(selected)
}

/// 单页视频是否已完整：
/// - 无账本（迁移来的旧数据）→ 文件非空即完整
/// - 有账本 → 大小必须与 pages[N].sizeBytes 一致（账本缺该页视为未完成）
async fn page_complete(dir: &Path, page: &PageInfo) -> bool {
    let file = dir.join(format!("p{}.mp4", page.page));
    let Ok(meta) = tokio::fs::metadata(&file).await else {
        return false;
    };
    if meta.len() == 0 {
        return false;
    }
    match read_download_json(dir).await {
        None => true,
        Some(doc) => {
            doc.pointer(&format!("/pages/{}", page.page))
                .and_then(|p| p.get("sizeBytes"))
                .and_then(|s| s.as_u64())
                == Some(meta.len())
        }
    }
}

/// 视频级幂等：video.json 存在（必需文件）、所有选中 P 完整、
/// 弹幕齐全（未禁用时）、封面文件存在（未禁用时）
pub async fn video_complete(options: &RunOptions, dir: &Path, selected: &[PageInfo]) -> bool {
    if selected.is_empty() {
        return false;
    }
    if !tokio::fs::metadata(dir.join("video.json")).await.is_ok() {
        return false;
    }
    for page in selected {
        if !page_complete(dir, page).await {
            return false;
        }
        if !options.no_danmaku && !tokio::fs::metadata(danmaku_path(dir, page)).await.is_ok() {
            return false;
        }
    }
    if !options.no_cover
        && let Some((source_url, file)) = read_cover_info(dir).await
        // 有源 URL 却没落盘文件 → 上次封面下载失败，下次应补抓；
        // 源 URL 本来就为空 → 该视频确实没有封面，不算不完整
        && !source_url.is_empty()
        && file.as_deref().is_none_or(|f| !dir.join(f).exists())
    {
        return false;
    }
    true
}

async fn read_cover_info(dir: &Path) -> Option<(String, Option<String>)> {
    let body = tokio::fs::read(dir.join("video.json")).await.ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    let cover = value.get("cover")?;
    let source = cover.get("sourceUrl")?.as_str()?.to_string();
    let file = cover.get("file").and_then(|f| f.as_str()).map(|s| s.to_string());
    Some((source, file))
}

pub async fn read_cover_file(dir: &Path) -> Option<String> {
    let body = tokio::fs::read(dir.join("video.json")).await.ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    value.get("cover")?.get("file")?.as_str().map(|s| s.to_string())
}

pub async fn read_download_json(dir: &Path) -> Option<serde_json::Value> {
    let body = tokio::fs::read(dir.join("download.json")).await.ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    if value.get("kind").and_then(|k| k.as_str()) != Some("download") {
        return None;
    }
    Some(value)
}

/// 读已有 video.json 的 favoritedAt（不存在或为 null 则 None）
pub async fn read_existing_favorited_at(dir: &Path) -> Option<String> {
    let body = tokio::fs::read(dir.join("video.json")).await.ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    value.get("favoritedAt")?.as_str().map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_error_survives_context_layers() {
        let inner = anyhow::Error::new(BiliError::InvalidStatusCode(412, "Precondition Failed"));
        let wrapped = inner.context("P1").context("BV1xx411c7mD 1 个分 P 处理失败");
        let found = risk_error_of(&wrapped).expect("risk error must be found through context");
        assert!(matches!(found, BiliError::InvalidStatusCode(412, _)));
    }

    #[test]
    fn ordinary_error_is_not_risk() {
        let e = anyhow::anyhow!("connection reset").context("P1");
        assert!(risk_error_of(&e).is_none());
    }

    #[test]
    fn video_streams_empty_counts_as_risk() {
        let e = anyhow::Error::new(BiliError::VideoStreamsEmpty);
        assert!(risk_error_of(&e).is_some());
    }
}

#[cfg(test)]
mod fav_dir_tests {
    use super::*;

    #[test]
    fn parses_fid_from_dir_name() {
        assert_eq!(parse_fav_fid("重点-示例夹-987654321"), Some(987654321));
        assert_eq!(parse_fav_fid("重点-未分类-0"), Some(0));
        assert_eq!(parse_fav_fid("重点-带-横线-的-名字-123"), Some(123));
        assert_eq!(parse_fav_fid("重点-no-fid"), None);
    }

    #[test]
    fn fid_suffix_must_match_whole_number() {
        // fid=123 不能匹配 重点-xxx-5123
        assert_ne!(parse_fav_fid("重点-xxx-5123"), Some(123));
        assert_eq!(parse_fav_fid("重点-xxx-5123"), Some(5123));
    }
}
