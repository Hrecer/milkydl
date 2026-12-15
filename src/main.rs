#![allow(dead_code, unused_imports)]

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use tokio::process::Command;
#[macro_use]
extern crate tracing;

mod bilibili;
mod check;
mod downloader;
mod fav;
mod format;
mod input;
mod login;
mod options;
mod progress;
mod resolve;
mod state;
mod utils;
mod workflow;

use bilibili::{
    AudioQuality, BiliClient, DanmakuOption, FilterOption, Me, Video, VideoCodecs, VideoInfo,
    VideoQuality,
};
use options::{ConcurrentDownloadLimit, RateLimit, RunOptions};
use progress::Progress;
use state::State;

#[derive(Parser)]
#[command(name = "milkydl", version, about = "奶泡芙芙归档下载器（CLI）")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,

    /// 数据根目录（library 与 tmp 所在；必填，默认无，防误写）
    #[arg(long, global = true, env = "MILKYDL_DATA_ROOT")]
    data_root: Option<std::path::PathBuf>,

    /// 登录态目录（state.bin）；缺省跟随 --data-root
    #[arg(long, global = true, env = "MILKYDL_STATE_ROOT")]
    state_root: Option<std::path::PathBuf>,

    /// ffmpeg 可执行文件
    #[arg(long, global = true, default_value = "ffmpeg", env = "MILKYDL_FFMPEG")]
    ffmpeg: String,

    /// 输出 NDJSON 事件
    #[arg(long, global = true)]
    json: bool,

    /// 分块并发数
    #[arg(long, global = true, default_value_t = 4)]
    concurrency: usize,

    /// API 限速 limit/ms
    #[arg(long, global = true, default_value = "4/250")]
    rate_limit: String,

    /// 最高画质（16/32/64/80/112/116/120/125/126/127）
    #[arg(long, global = true, default_value_t = 127)]
    quality: usize,

    /// 最低画质
    #[arg(long, global = true, default_value_t = 16)]
    min_quality: usize,

    /// 编码偏好（逗号分隔：avc,hevc,av1）
    #[arg(long, global = true, default_value = "avc,hevc,av1")]
    codec: String,

    /// 排除 HDR
    #[arg(long, global = true)]
    no_hdr: bool,

    /// 排除杜比视界视频
    #[arg(long, global = true)]
    no_dolby: bool,

    /// 排除 Hi-Res 音频
    #[arg(long, global = true)]
    no_hires: bool,

    /// 排除杜比全景声音频
    #[arg(long, global = true)]
    no_dolby_audio: bool,

    /// 跳过弹幕
    #[arg(long, global = true)]
    no_danmaku: bool,

    /// 跳过字幕
    #[arg(long, global = true)]
    no_subtitle: bool,

    /// 跳过封面
    #[arg(long, global = true)]
    no_cover: bool,

    /// 跳过 ASS 派生文件
    #[arg(long, global = true)]
    no_ass: bool,

    /// 强制重下已完整的视频
    #[arg(long, global = true)]
    force: bool,

    /// 对已完整的视频也重新抓取字幕（补全历史遗漏）
    #[arg(long, global = true)]
    refresh_subtitles: bool,

    /// 只解析不下载
    #[arg(long, global = true)]
    dry_run: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 下载单个或多个视频
    Video {
        /// BV 号 / av 号 / 视频 URL / b23 短链
        inputs: Vec<String>,
        /// 归属收藏夹 fid（缺省放入 重点-未分类-0）
        #[arg(long)]
        fav: Option<i64>,
        /// 指定分 P（all 或 1,3,5）
        #[arg(long, default_value = "all")]
        p: String,
    },
    /// 同步整个收藏夹
    Fav {
        /// 收藏夹 fid 或 URL
        input: String,
        /// 最多处理多少个视频
        #[arg(long)]
        limit: Option<usize>,
        /// 对已完整的视频只刷新元数据（video.json/封面），不重下媒体
        #[arg(long)]
        refresh_meta: bool,
        /// 只读扫描收藏夹列表，不下载、不写归档
        #[arg(long)]
        list: bool,
        /// 增量起点（RFC3339）；只处理 fav_time >= since
        #[arg(long, requires = "list")]
        since: Option<String>,
        /// 忽略 since，拉取全量列表
        #[arg(long, requires = "list")]
        full: bool,
    },
    /// 可用性检查，写 status.json
    Check {
        /// BV 号列表（与 --fav 二选一）
        inputs: Vec<String>,
        /// 按收藏夹检查
        #[arg(long)]
        fav: Option<i64>,
    },
    /// 终端二维码登录
    Login,
    /// 查询登录态（只输出 loggedIn，不输出凭据）
    AuthStatus,
    /// 列出本人自建收藏夹（扫描用）
    Favorites,
    /// 只解析视频信息并打印
    Resolve {
        /// BV 号 / av 号 / 视频 URL
        input: String,
    },
    /// 下载前探测：分 P、各画质/编码、大小；不写归档
    Probe {
        /// BV 号 / av 号 / 视频 URL
        input: String,
        /// 用 --quality/--min-quality 选中的画质做 Range 精确探测
        #[arg(long)]
        exact: bool,
    },
}

fn parse_codecs(raw: &str) -> Result<Vec<VideoCodecs>> {
    raw.split(',')
        .map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "avc" => Ok(VideoCodecs::AVC),
            "hevc" | "hev" => Ok(VideoCodecs::HEV),
            "av1" | "av01" => Ok(VideoCodecs::AV1),
            other => bail!("未知编码：{other}（支持 avc,hevc,av1）"),
        })
        .collect()
}

fn parse_rate_limit(raw: &str) -> Result<RateLimit> {
    let (limit, duration) = raw
        .split_once('/')
        .context("--rate-limit 格式应为 limit/ms，如 4/250")?;
    let limit: usize = limit.trim().parse()?;
    let duration: u64 = duration.trim().parse()?;
    if limit == 0 || duration == 0 {
        bail!("--rate-limit 的 limit 与 ms 都必须 ≥ 1");
    }
    Ok(RateLimit { limit, duration })
}

fn build_options(cli: &Cli) -> Result<RunOptions> {
    if cli.concurrency == 0 {
        bail!("--concurrency 必须 ≥ 1");
    }
    let data_root = cli
        .data_root
        .clone()
        .context("缺少 --data-root（或环境变量 MILKYDL_DATA_ROOT）")?;
    let state_root = cli.state_root.clone().unwrap_or_else(|| data_root.clone());
    let filter_option = FilterOption {
        video_max_quality: VideoQuality::from_repr(cli.quality)
            .context("--quality 非法（支持 16/32/64/80/112/116/120/125/126/127）")?,
        video_min_quality: VideoQuality::from_repr(cli.min_quality)
            .context("--min-quality 非法")?,
        audio_max_quality: if cli.no_hires {
            AudioQuality::Quality192k
        } else {
            AudioQuality::QualityHiRES
        },
        audio_min_quality: AudioQuality::Quality64k,
        codecs: parse_codecs(&cli.codec)?,
        no_dolby_video: cli.no_dolby,
        no_dolby_audio: cli.no_dolby_audio,
        no_hdr: cli.no_hdr,
        no_hires: cli.no_hires,
    };
    Ok(RunOptions {
        data_root,
        state_root,
        ffmpeg: cli.ffmpeg.clone(),
        ffmpeg_version: String::new(),
        filter_option,
        danmaku_option: DanmakuOption::default(),
        download: ConcurrentDownloadLimit {
            concurrency: cli.concurrency,
            ..Default::default()
        },
        rate_limit: Some(parse_rate_limit(&cli.rate_limit)?),
        page_concurrency: 2,
        video_concurrency: 3,
        force: cli.force,
        refresh_subtitles: cli.refresh_subtitles,
        refresh_meta: false,
        dry_run: cli.dry_run,
        json: cli.json,
        no_danmaku: cli.no_danmaku,
        no_subtitle: cli.no_subtitle,
        no_cover: cli.no_cover,
        no_ass: cli.no_ass,
        cdn_sorting: true,
    })
}

async fn ensure_ffmpeg(ffmpeg: &str) -> Result<String> {
    let output = Command::new(ffmpeg)
        .arg("-version")
        .output()
        .await
        .with_context(|| format!("ffmpeg 不存在或无法执行：{ffmpeg}（用 --ffmpeg 指定路径）"))?;
    if !output.status.success() {
        bail!("ffmpeg -version 执行失败：{ffmpeg}");
    }
    let first_line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    Ok(first_line)
}

async fn fetch_mixin_key(client: &BiliClient, state: &State) -> Result<()> {
    let mixin_key = client
        .wbi_img(&state.credential)
        .await
        .context("获取 wbi_img 失败")?
        .into_mixin_key()
        .context("解析 mixin key 失败")?;
    bilibili::set_global_mixin_key(mixin_key);
    Ok(())
}

/// 凭据到期自动刷新（check_refresh/refresh 流程，每次运行检查一次）。
/// 失败只 warn 不阻断：网络抖动不应阻断只读操作。
async fn maybe_refresh_credential(client: &BiliClient, state: &mut State, state_root: &std::path::Path) {
    match client.check_refresh(&state.credential).await {
        Ok(Some(new_credential)) => {
            state.credential = new_credential;
            match state.save(state_root) {
                Ok(()) => tracing::info!("B 站凭据已自动刷新并保存"),
                Err(e) => tracing::warn!("凭据刷新后保存失败：{e:#}"),
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("凭据刷新检查失败（忽略）：{e:#}"),
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("错误：{e:#}");
        std::process::exit(2);
    }
}

async fn run(cli: Cli) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("milkydl=info,warn")),
        )
        .init();

    let options = build_options(&cli)?;
    let progress = Progress::new(cli.json);
    progress.hello();
    match &cli.command {
        Cmd::Resolve { input } => {
            let state = load_state(&options)?;
            let client = BiliClient::new(options.rate_limit);
            fetch_mixin_key(&client, &state).await?;
            let bvid = resolve::resolve_bvid(&client, input).await?;
            let video = Video::new(&client, &bvid, &state.credential);
            let view = video.get_view_info().await?;
            let tags = video.get_tags().await.unwrap_or_default();
            let VideoInfo::Detail {
                title,
                intro,
                cover,
                upper,
                ctime,
                pubtime,
                stat,
                pages,
                ..
            } = view
            else {
                bail!("view 接口返回了非 Detail 数据");
            };
            if cli.json {
                let value = serde_json::json!({
                    "type": "resolve",
                    "bvid": bvid,
                    "title": title,
                    "description": intro,
                    "cover": cover,
                    "owner": { "mid": upper.mid, "name": upper.name, "avatarUrl": upper.face },
                    "createdAt": ctime.to_rfc3339(),
                    "publishedAt": pubtime.to_rfc3339(),
                    "stats": stat,
                    "tags": tags,
                    "pages": pages.iter().map(|p| serde_json::json!({
                        "cid": p.cid,
                        "number": p.page,
                        "title": p.name,
                        "durationSeconds": p.duration,
                        "width": p.dimension.as_ref().map(|d| if d.rotate == 0 { d.width } else { d.height }),
                        "height": p.dimension.as_ref().map(|d| if d.rotate == 0 { d.height } else { d.width }),
                    })).collect::<Vec<_>>(),
                });
                println!("{value}");
            } else {
                println!("BV: {bvid}");
                println!("标题: {title}");
                println!("UP: {} (UID {})", upper.name, upper.mid);
                println!("发布: {}", pubtime.to_rfc3339());
                println!(
                    "时长: {} 秒 / {} 个分 P",
                    pages.iter().map(|p| p.duration).sum::<u32>(),
                    pages.len()
                );
                for p in &pages {
                    let (w, h) = p
                        .dimension
                        .as_ref()
                        .map(|d| {
                            if d.rotate == 0 {
                                (d.width, d.height)
                            } else {
                                (d.height, d.width)
                            }
                        })
                        .unwrap_or((0, 0));
                    println!("  P{} {} [{} 秒 {}x{}] cid={}", p.page, p.name, p.duration, w, h, p.cid);
                }
                if !tags.is_empty() {
                    println!("标签: {}", tags.join(", "));
                }
                if let Some(stat) = stat {
                    println!(
                        "播放 {} / 弹幕 {} / 评论 {} / 收藏 {} / 投币 {} / 分享 {} / 点赞 {}",
                        stat.view, stat.danmaku, stat.reply, stat.favorite, stat.coin, stat.share, stat.like
                    );
                }
            }
            Ok(())
        }
        Cmd::Probe { input, exact } => {
            if *exact && cli.quality != cli.min_quality {
                bail!(
                    "probe --exact 需要 --quality 与 --min-quality 设为同一档（当前 {} / {}）",
                    cli.quality,
                    cli.min_quality
                );
            }
            let state = load_state(&options)?;
            let client = BiliClient::new(options.rate_limit);
            fetch_mixin_key(&client, &state).await?;
            let downloader = downloader::Downloader::new(
                client.client.clone(),
                options.ffmpeg.clone(),
                options.data_root.join("tmp").join("resume"),
                options.data_root.join("tmp").join("work"),
            );
            resolve::probe_video(
                &options,
                &client,
                &downloader,
                &progress,
                &state.credential,
                input,
                *exact,
            )
            .await?;
            Ok(())
        }
        Cmd::Video { inputs, fav, p } => {
            if inputs.is_empty() {
                bail!("至少提供一个 BV 号 / av 号 / URL");
            }
            let mut state = load_state(&options)?;
            state.ensure_not_suspended()?;
            if state.credential.sessdata.is_empty() {
                bail!("缺少凭据：请先运行 milkydl login");
            }
            let mut options = options;
            options.ffmpeg_version = ensure_ffmpeg(&options.ffmpeg).await?;
            let client = BiliClient::new(options.rate_limit);
            maybe_refresh_credential(&client, &mut state, &options.state_root).await;
            fetch_mixin_key(&client, &state).await?;
            downloader::cleanup_work_root(&options.data_root.join("tmp").join("work"), std::time::Duration::from_secs(24 * 3600)).await;
            // 断点孤儿（强杀/断电遗留、无人再续传）7 天后清理，与 work 目录同一套逻辑
            downloader::cleanup_work_root(&options.data_root.join("tmp").join("resume"), std::time::Duration::from_secs(7 * 24 * 3600)).await;
            let downloader = downloader::Downloader::new(
                client.client.clone(),
                options.ffmpeg.clone(),
                options.data_root.join("tmp").join("resume"),
                options.data_root.join("tmp").join("work"),
            );
            let ctx = workflow::DownloadCtx {
                options: &options,
                client: &client,
                downloader: &downloader,
                progress: &progress,
                credential: &state.credential,
            };
            workflow::download_videos(ctx, inputs, *fav, p).await?;
            if progress.had_error() {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Fav {
            input,
            limit,
            refresh_meta,
            list,
            since,
            full,
        } => {
            let mut state = load_state(&options)?;
            state.ensure_not_suspended()?;
            if state.credential.sessdata.is_empty() {
                bail!("缺少凭据：请先运行 milkydl login");
            }
            let fid = parse_fid(input)?;

            if *list {
                let since = if *full {
                    None
                } else {
                    since.as_deref().map(parse_since).transpose()?
                };
                let full_scan = *full || since.is_none();
                let client = BiliClient::new(options.rate_limit);
                maybe_refresh_credential(&client, &mut state, &options.state_root).await;
                fetch_mixin_key(&client, &state).await?;
                let favorite = bilibili::FavoriteList::new(&client, fid.to_string(), &state.credential);
                favorite.scan_videos(&progress, since, full_scan).await?;
                return Ok(());
            }

            let mut options = options;
            options.refresh_meta = *refresh_meta;
            options.ffmpeg_version = ensure_ffmpeg(&options.ffmpeg).await?;
            let client = BiliClient::new(options.rate_limit);
            maybe_refresh_credential(&client, &mut state, &options.state_root).await;
            fetch_mixin_key(&client, &state).await?;
            downloader::cleanup_work_root(&options.data_root.join("tmp").join("work"), std::time::Duration::from_secs(24 * 3600)).await;
            // 断点孤儿（强杀/断电遗留、无人再续传）7 天后清理，与 work 目录同一套逻辑
            downloader::cleanup_work_root(&options.data_root.join("tmp").join("resume"), std::time::Duration::from_secs(7 * 24 * 3600)).await;
            let downloader = downloader::Downloader::new(
                client.client.clone(),
                options.ffmpeg.clone(),
                options.data_root.join("tmp").join("resume"),
                options.data_root.join("tmp").join("work"),
            );
            fav::sync_favorite(
                &options,
                &client,
                &downloader,
                &progress,
                fid,
                *limit,
                &state.credential,
            )
            .await?;
            if progress.had_error() {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Check { inputs, fav } => {
            let mut state = load_state(&options)?;
            state.ensure_not_suspended()?;
            if state.credential.sessdata.is_empty() {
                bail!("缺少凭据：请先运行 milkydl login");
            }
            if inputs.is_empty() && fav.is_none() {
                bail!("请提供 BV 号列表或 --fav");
            }
            let client = BiliClient::new(options.rate_limit);
            maybe_refresh_credential(&client, &mut state, &options.state_root).await;
            fetch_mixin_key(&client, &state).await?;
            check::check_videos(&options, &client, &progress, inputs, *fav, &state.credential).await?;
            if progress.had_error() {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Login => {
            login::login(&options.state_root, cli.json).await?;
            Ok(())
        }
        Cmd::AuthStatus => {
            let state = State::load(&options.state_root)?;
            let logged_in = !state.credential.sessdata.is_empty();
            if cli.json {
                println!("{}", serde_json::json!({ "type": "auth_status", "loggedIn": logged_in }));
            } else {
                println!("{}", if logged_in { "已登录" } else { "未登录" });
            }
            Ok(())
        }
        Cmd::Favorites => {
            let mut state = load_state(&options)?;
            state.ensure_not_suspended()?;
            if state.credential.sessdata.is_empty() {
                bail!("缺少凭据：请先运行 milkydl login");
            }
            let client = BiliClient::new(options.rate_limit);
            maybe_refresh_credential(&client, &mut state, &options.state_root).await;
            let me = bilibili::Me::new(&client, &state.credential);
            let items = me.get_created_favorites().await?.unwrap_or_default();
            progress.favorite_list(&items);
            if !cli.json {
                for item in &items {
                    println!("{}\t{}\t{}", item.id, item.title, item.media_count);
                }
            }
            Ok(())
        }
    }
}

fn load_state(options: &RunOptions) -> Result<State> {
    State::load(&options.state_root)
}

fn parse_since(raw: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("--since 需要 RFC3339 时间（如 2026-12-12T12:34:56+08:00）：{raw}"))?
        .with_timezone(&Utc))
}

fn parse_fid(input: &str) -> Result<i64> {
    let input = input.trim();
    if let Ok(fid) = input.parse::<i64>() {
        return Ok(fid);
    }
    // 收藏夹 URL：https://space.bilibili.com/<mid>/favlist?fid=12345
    if let Some(caps) = regex::Regex::new(r"[?&]fid=(\d+)")?.captures(input) {
        return Ok(caps[1].parse()?);
    }
    bail!("无法识别的收藏夹输入：{input}（支持 fid 数字或含 fid= 的 URL）")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_debug_is_redacted() {
        let mut state = State::default();
        state.credential.sessdata = "secret-sessdata".into();
        state.credential.bili_jct = "secret-jct".into();
        state.credential.ac_time_value = "secret-ac".into();
        let text = format!("{state:?}");
        assert!(!text.contains("secret-sessdata"));
        assert!(!text.contains("secret-jct"));
        assert!(!text.contains("secret-ac"));
        assert!(text.contains("redacted"));
    }

    #[test]
    fn state_path_is_encrypted_bin() {
        let path = State::path(std::path::Path::new("auth"));
        assert_eq!(path, std::path::Path::new("auth/state.bin"));
    }

    #[cfg(windows)]
    #[test]
    fn state_bin_roundtrip_is_encrypted() {
        let dir = std::env::temp_dir().join(format!("milkydl-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = State::default();
        state.credential.sessdata = "secret-sessdata".into();
        state.credential.bili_jct = "secret-jct".into();
        state.save(&dir).unwrap();

        let body = std::fs::read(State::path(&dir)).unwrap();
        assert!(body.starts_with(b"MILKYDL-AUTH-1\n"));
        assert!(!body.windows(b"secret-sessdata".len()).any(|w| w == b"secret-sessdata"));

        let loaded = State::load(&dir).unwrap();
        assert_eq!(loaded.credential.sessdata, "secret-sessdata");
        assert_eq!(loaded.credential.bili_jct, "secret-jct");

        // 再写一次，验证已有 state.bin 的原子覆盖（Windows rename 语义）
        let mut second = loaded;
        second.credential.sessdata = "second-sessdata".into();
        second.save(&dir).unwrap();
        assert_eq!(State::load(&dir).unwrap().credential.sessdata, "second-sessdata");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
