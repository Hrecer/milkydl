use std::path::Path;

use anyhow::{Context, Result, bail};
use futures::StreamExt;

use crate::bilibili::{BiliClient, Credential, FavoriteList, Video, VideoInfo};
use crate::downloader::Downloader;
use crate::format::favorite::write_favorite_json;
use crate::format::video::{VideoJsonInput, write_video_json};
use crate::options::RunOptions;
use crate::progress::Progress;
use crate::workflow::{download_pages, ensure_fav_dir, read_cover_file, read_existing_favorited_at, select_pages, video_complete};

/// 收藏夹同步：拉取全部视频列表 → 对缺失/不完整的逐个下载。
/// 不做「命中重复即停」的增量截断——用户删过本地目录时也要能补回；
/// 幂等由 video_complete 判定承担（整页列表 API 调用成本可接受）。
pub async fn sync_favorite(
    options: &RunOptions,
    client: &BiliClient,
    downloader: &Downloader,
    progress: &Progress,
    fid: i64,
    limit: Option<usize>,
    credential: &Credential,
) -> Result<()> {
    let favorite = FavoriteList::new(client, fid.to_string(), credential);
    let info = favorite.get_info().await.context("获取收藏夹信息失败")?;
    if info.id != fid {
        bail!("收藏夹 fid 不匹配：接口返回 {}，请求 {fid}", info.id);
    }
    let library_root = options.library_root();
    let fav_dir = if options.dry_run {
        library_root.clone()
    } else {
        tokio::fs::create_dir_all(&library_root).await?;
        ensure_fav_dir(&library_root, fid, &info.title).await?
    };
    tracing::info!("收藏夹「{}」（{fid}）→ {}", info.title, fav_dir.display());
    if !options.dry_run {
        write_favorite_json(&fav_dir, fid, &info.title).await?;
    }

    // 收集列表（分页全量；limit 截断）
    let mut bvids: Vec<(String, Option<String>)> = Vec::new();
    let mut stream = Box::pin(favorite.into_video_stream());
    while let Some(item) = stream.next().await {
        let item = item.context("拉取收藏夹列表失败")?;
        let VideoInfo::Favorite {
            bvid, fav_time, attr, ..
        } = item
        else {
            bail!("收藏夹接口返回了非 Favorite 数据");
        };
        if attr != 0 && attr != 4 {
            // 已失效的收藏项跳过（valid = attr==0 || attr==4）
            tracing::info!("{bvid} 已失效（attr={attr}），跳过");
            continue;
        }
        bvids.push((bvid, Some(crate::format::to_local_rfc3339(&fav_time))));
        if let Some(limit) = limit
            && bvids.len() >= limit
        {
            break;
        }
    }
    drop(stream);
    tracing::info!("列表共 {} 个有效视频", bvids.len());

    let mut downloaded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    for (bvid, favorited_at) in &bvids {
        let ctx = crate::workflow::DownloadCtx {
            options,
            client,
            downloader,
            progress,
            credential,
        };
        match sync_one(ctx, &fav_dir, bvid, favorited_at.as_deref()).await
        {
            Ok(true) => downloaded += 1,
            Ok(false) => skipped += 1,
            Err(e) => {
                failed += 1;
                progress.error_anyhow(Some(bvid), "download", &e, false);
                tracing::error!("{bvid} 同步失败：{e:#}");
                // 风控类错误直接中止整轮（与 check 的 suspend 语义一致）
                if is_risk_control(&e) {
                    let mut state = crate::state::State::load(&options.state_root)?;
                    state.suspend(std::time::Duration::from_secs(2 * 3600));
                    state.save(&options.state_root)?;
                    progress.risk("检测到风控，收藏夹同步中止", state.suspend_until.as_deref().unwrap_or(""));
                    break;
                }
            }
        }
    }
    progress.fav_summary(&info.title, bvids.len(), downloaded, skipped, failed);
    tracing::info!(
        "收藏夹「{}」完成：新下载 {downloaded}，跳过 {skipped}，失败 {failed}",
        info.title
    );
    Ok(())
}

fn is_risk_control(e: &anyhow::Error) -> bool {
    crate::workflow::risk_error_of(e).is_some()
}

/// 同步单个收藏夹视频。返回 Ok(true)=本次有下载，Ok(false)=完整跳过。
async fn sync_one(
    ctx: crate::workflow::DownloadCtx<'_>,
    fav_dir: &Path,
    bvid: &str,
    favorited_at: Option<&str>,
) -> Result<bool> {
    let options = ctx.options;
    let video = Video::new(ctx.client, bvid, ctx.credential);
    let view = video.get_view_info().await?;
    let tags = video.get_tags().await.unwrap_or_default();
    let VideoInfo::Detail { pages, cover, .. } = &view else {
        bail!("view 接口返回了非 Detail 数据");
    };
    let pages = pages.clone();
    let selected = select_pages(&pages, "all")?;
    let dir = fav_dir.join(bvid);

    if !options.force && !options.refresh_subtitles && video_complete(options, &dir, &selected).await {
        if !options.refresh_meta {
            ctx.progress.video_skipped(bvid);
            return Ok(false);
        }
        // --refresh-meta：只刷新 VIDEO 元数据与封面，不碰媒体与账本
        ctx.progress.video_start(bvid, 0);
        if options.dry_run {
            return Ok(false);
        }
        tokio::fs::create_dir_all(&dir).await?;
        let cover_file = if options.no_cover || cover.is_empty() {
            None
        } else {
            match crate::format::cover::download_cover(ctx.downloader, cover, &dir, &options.download).await {
                Ok(name) => Some(name),
                Err(e) => {
                    tracing::warn!("{bvid} 封面刷新失败：{e:#}");
                    read_cover_file(&dir).await
                }
            }
        };
        let favorited_at = match favorited_at {
            Some(s) => Some(s.to_string()),
            None => read_existing_favorited_at(&dir).await,
        };
        write_video_json(
            &dir,
            VideoJsonInput {
                view: &view,
                tags: &tags,
                cover_file: cover_file.as_deref(),
                favorited_at: favorited_at.as_deref(),
            },
        )
        .await?;
        let rel = dir
            .strip_prefix(options.library_root())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        ctx.progress.video_done(bvid, &rel);
        return Ok(false);
    }

    ctx.progress.video_start(bvid, selected.len());
    if options.dry_run {
        tracing::info!("{bvid}（{} 个分 P）计划下载（dry-run）", selected.len());
        return Ok(false);
    }

    tokio::fs::create_dir_all(&dir).await?;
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

    // favoritedAt 优先用列表值；列表缺失时保留旧值，绝不抹掉
    let favorited_at = match favorited_at {
        Some(s) => Some(s.to_string()),
        None => read_existing_favorited_at(&dir).await,
    };
    write_video_json(
        &dir,
        VideoJsonInput {
            view: &view,
            tags: &tags,
            cover_file: cover_file.as_deref(),
            favorited_at: favorited_at.as_deref(),
        },
    )
    .await?;
    pages_result?;
    let rel = dir
        .strip_prefix(options.library_root())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    ctx.progress.video_done(bvid, &rel);
    Ok(true)
}
