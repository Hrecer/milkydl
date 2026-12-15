use anyhow::{Context, Result, bail};

use crate::bilibili::{BestStream, BiliClient, Credential, PageInfo, Video, VideoInfo};
use crate::downloader::Downloader;
use crate::input;
use crate::options::RunOptions;
use crate::progress::Progress;

/// 解析任意输入为 BV 号；b23 短链跟随重定向
pub async fn resolve_bvid(client: &BiliClient, raw: &str) -> Result<String> {
    match input::parse_input(raw)? {
        input::ParsedInput::Bvid(bvid) => Ok(bvid),
        input::ParsedInput::Av(aid) => input::av_to_bv(aid),
        input::ParsedInput::Url(url) => {
            if url.contains("b23.tv") {
                let resp = client
                    .inner_client()
                    .head(&url)
                    .send()
                    .await
                    .context("b23 短链解析失败")?;
                let final_url = resp.url().as_str().to_string();
                if let Some(bvid) = input::normalize_bvid(&final_url) {
                    return Ok(bvid);
                }
                bail!("b23 短链重定向后未找到 BV 号：{final_url}");
            }
            if let Some(bvid) = input::normalize_bvid(&url) {
                return Ok(bvid);
            }
            bail!("URL 中未找到 BV 号：{url}");
        }
    }
}

/// 下载前探测：分 P、各画质/编码、估算或精确大小；不写任何归档文件。
///
/// - 默认只拉 view + 每 P 的 playurl，输出全部流与估算大小；
/// - `exact` 时用当前 FilterOption 选中画质，再用 Range 0-1 探测视频/音频精确字节数。
pub async fn probe_video(
    options: &RunOptions,
    client: &BiliClient,
    downloader: &Downloader,
    progress: &Progress,
    credential: &Credential,
    input: &str,
    exact: bool,
) -> Result<()> {
    let bvid = resolve_bvid(client, input).await?;
    let video = Video::new(client, &bvid, credential);
    let view = video.get_view_info().await?;
    let VideoInfo::Detail { title, pages, .. } = view else {
        bail!("view 接口返回了非 Detail 数据");
    };

    progress.probe_video(&bvid, &title, pages.len());
    if !options.json {
        println!("BV: {bvid}");
        println!("标题: {title}");
        println!("分 P: {}", pages.len());
    }

    // 一次 playurl 列出全部流；精确探测复用同一份 analyzer，避免重复请求。
    let mut analyzers = Vec::with_capacity(pages.len());
    let mut failed_pages = 0usize;
    for page in &pages {
        let (width, height) = page_dimension(page);
        progress.probe_page(page.page, page.cid, &page.name, page.duration, width, height);
        if !options.json {
            println!(
                "P{}  {}  {}s  {}x{}",
                page.page, page.name, page.duration, width, height
            );
        }
        let analyzer = match video.get_page_analyzer(page).await {
            Ok(analyzer) => analyzer,
            Err(error) => {
                failed_pages += 1;
                progress.probe_error(page.page, &format!("{error:#}"));
                continue;
            }
        };
        for track in analyzer.tracks() {
            let estimated_bytes = track
                .size
                .or_else(|| track.bandwidth.map(|bandwidth| bandwidth * page.duration as u64 / 8));
            progress.probe_track(
                page.page,
                track.kind,
                track.quality,
                &track.quality_name,
                &track.codec,
                track.bandwidth,
                estimated_bytes,
                track.size.is_none(),
                track.width,
                track.height,
                track.frame_rate.as_deref(),
            );
            if !options.json {
                println!(
                    "  [{}] {} {} {}  {}",
                    track.kind,
                    track.quality_name,
                    track.codec,
                    track
                        .bandwidth
                        .map(|b| format!("{} kbps", b / 1000))
                        .unwrap_or_default(),
                    estimated_bytes
                        .map(|bytes| format!("约 {:.1} MB", bytes as f64 / 1048576.0))
                        .unwrap_or_else(|| "大小未知".to_string())
                );
            }
        }
        analyzers.push((page, analyzer));
    }

    if !exact {
        progress.probe_done(pages.len(), 0, false);
        return Ok(());
    }

    let mut total_bytes = 0u64;
    let mut all_exact = failed_pages == 0;
    for (page, mut analyzer) in analyzers {
        let selected = match select_streams(&mut analyzer, options) {
            Ok(selected) => selected,
            Err(error) => {
                failed_pages += 1;
                all_exact = false;
                progress.probe_error(page.page, &format!("{error:#}"));
                continue;
            }
        };
        let video_urls: Vec<&str> = selected.video_urls.iter().map(String::as_str).collect();
        let video_bytes = downloader.probe_size(&video_urls).await;
        let audio_bytes = match selected.audio_urls.as_deref() {
            Some(urls) => {
                let audio_urls: Vec<&str> = urls.iter().map(String::as_str).collect();
                downloader.probe_size(&audio_urls).await
            }
            None => Some(0),
        };
        let page_total = match (video_bytes, audio_bytes) {
            (Some(video), Some(audio)) => Some(video + audio),
            _ => None,
        };
        if let Some(page_total) = page_total {
            total_bytes += page_total;
        } else {
            failed_pages += 1;
            all_exact = false;
        }
        progress.probe_size(page.page, video_bytes, audio_bytes, page_total);
        if !options.json {
            println!(
                "P{} 视频 {} / 音频 {} / 合计 {}",
                page.page,
                format_bytes(video_bytes),
                format_bytes(audio_bytes),
                format_bytes(page_total)
            );
        }
    }
    progress.probe_totals(pages.len(), total_bytes, all_exact, failed_pages);
    progress.probe_done(pages.len(), total_bytes, all_exact);
    if !options.json {
        println!(
            "总计: {}（{}）",
            format_bytes(Some(total_bytes)),
            if all_exact { "精确" } else { "部分/估算" }
        );
    }
    Ok(())
}

struct SelectedStreams {
    video_urls: Vec<String>,
    audio_urls: Option<Vec<String>>,
}

/// 复用 PageAnalyzer::best_stream 的选择逻辑（画质/编码/音频过滤）。
fn select_streams(analyzer: &mut crate::bilibili::PageAnalyzer, options: &RunOptions) -> Result<SelectedStreams> {
    match analyzer.best_stream(&options.filter_option)? {
        BestStream::Mixed(stream) => Ok(SelectedStreams {
            video_urls: stream.urls(options.cdn_sorting).into_iter().map(str::to_string).collect(),
            audio_urls: None,
        }),
        BestStream::VideoAudio { video, audio } => Ok(SelectedStreams {
            video_urls: video.urls(options.cdn_sorting).into_iter().map(str::to_string).collect(),
            audio_urls: audio
                .map(|audio| audio.urls(options.cdn_sorting).into_iter().map(str::to_string).collect()),
        }),
    }
}

fn page_dimension(page: &PageInfo) -> (u32, u32) {
    match page.dimension.as_ref() {
        Some(dimension) if dimension.rotate == 0 => (dimension.width, dimension.height),
        Some(dimension) => (dimension.height, dimension.width),
        None => (0, 0),
    }
}

fn format_bytes(bytes: Option<u64>) -> String {
    bytes
        .map(|bytes| format!("{:.1} MB", bytes as f64 / 1048576.0))
        .unwrap_or_else(|| "未知".to_string())
}
