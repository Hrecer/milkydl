use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use tokio::time::{Instant, sleep};

use crate::bilibili::{BiliClient, BiliError, Credential, Video, VideoInfo};
use crate::format::status::write_status_json;
use crate::options::RunOptions;
use crate::progress::Progress;
use crate::state::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilityState {
    Ok,
    Invalid,
    Frozen,
    Unknown,
}

impl AvailabilityState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Invalid => "invalid",
            Self::Frozen => "frozen",
            Self::Unknown => "unknown",
        }
    }
}

struct ScanOutcome {
    state: AvailabilityState,
    code: Option<i64>,
    message: String,
}

/// 可用性检查：串行、间隔 ≥1.2s，遇 412/-352 立即停并落盘 suspend
pub async fn check_videos(
    options: &RunOptions,
    client: &BiliClient,
    progress: &Progress,
    inputs: &[String],
    fav: Option<i64>,
    credential: &Credential,
) -> Result<()> {
    let library_root = options.library_root();
    let targets = collect_targets(&library_root, client, inputs, fav).await?;
    if targets.is_empty() {
        anyhow::bail!("没有可检查的视频");
    }
    tracing::info!("待检查 {} 个视频", targets.len());

    let interval = Duration::from_millis(1200);
    let mut last = Instant::now() - interval;
    let (mut ok, mut invalid, mut frozen, mut unknown) = (0usize, 0usize, 0usize, 0usize);
    let mut aborted = false;
    for (bvid, dir) in &targets {
        let elapsed = last.elapsed();
        if elapsed < interval {
            sleep(interval - elapsed).await;
        }
        last = Instant::now();

        let outcome = check_video(client, credential, bvid).await;
        match outcome.state {
            AvailabilityState::Ok => ok += 1,
            AvailabilityState::Invalid => invalid += 1,
            AvailabilityState::Frozen => frozen += 1,
            AvailabilityState::Unknown => unknown += 1,
        }
        progress.check_result(bvid, outcome.state.as_str(), outcome.code, &outcome.message);
        if let Some(dir) = dir {
            if let Err(e) = write_status_json(dir, outcome.state.as_str(), outcome.code, &outcome.message).await {
                tracing::warn!("{bvid} 写 status.json 失败：{e:#}");
            }
        } else {
            tracing::info!("{bvid} 不在本地库中，跳过 status.json");
        }
        tracing::info!(
            "{bvid} → {} {}{}",
            outcome.state.as_str(),
            outcome
                .code
                .map(|c| format!("({c}) "))
                .unwrap_or_default(),
            outcome.message
        );

        // 风控：落盘 suspend（2h），中止本轮
        if outcome.state == AvailabilityState::Unknown && matches!(outcome.code, Some(412) | Some(-352)) {
            let mut state = State::load(&options.state_root)?;
            state.suspend(Duration::from_secs(2 * 3600));
            state.save(&options.state_root)?;
            progress.risk("检测到风控（412/-352），已停止本轮扫描", state.suspend_until.as_deref().unwrap_or(""));
            progress.error(None, "扫描因风控中止", false);
            aborted = true;
            break;
        }
    }
    progress.check_summary(targets.len(), ok, invalid, frozen, unknown, aborted);
    Ok(())
}

/// 目标集合：输入逐个解析并定位本地目录；--fav 则扫描库内该收藏夹的所有 BV 目录
async fn collect_targets(
    library_root: &Path,
    client: &BiliClient,
    inputs: &[String],
    fav: Option<i64>,
) -> Result<Vec<(String, Option<PathBuf>)>> {
    if let Some(fid) = fav {
        let fav_dir = find_fav_dir(library_root, fid)
            .ok_or_else(|| anyhow::anyhow!("库中没有收藏夹 {fid} 的目录（先运行 fav 同步）"))?;
        let re = regex::Regex::new(r"^BV1[0-9A-Za-z]{9}$")?;
        let mut entries = tokio::fs::read_dir(&fav_dir).await?;
        let mut targets = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if re.is_match(&name) {
                targets.push((name, Some(entry.path())));
            }
        }
        targets.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok(targets);
    }
    let mut targets = Vec::new();
    for raw in inputs {
        let bvid = crate::resolve::resolve_bvid(client, raw).await?;
        let dir = find_video_dir(library_root, &bvid);
        targets.push((bvid, dir));
    }
    Ok(targets)
}

fn find_fav_dir(library_root: &Path, fid: i64) -> Option<PathBuf> {
    let entries = std::fs::read_dir(library_root).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("重点-") && crate::workflow::parse_fav_fid(&name) == Some(fid) {
            return Some(entry.path());
        }
    }
    None
}

fn find_video_dir(library_root: &Path, bvid: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(library_root).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let candidate = entry.path().join(bvid);
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

/// 单个视频检查。view 成功时判定 frozen 信号：
/// 番剧/影视重定向、非开放浏览、充电专享无权 → frozen。
async fn check_video(client: &BiliClient, credential: &Credential, bvid: &str) -> ScanOutcome {
    match Video::new(client, bvid, credential).get_view_info().await {
        Ok(VideoInfo::Detail {
            state,
            redirect_url,
            is_upower_exclusive,
            is_upower_play,
            ..
        }) => {
            if redirect_url.is_some() {
                return ScanOutcome {
                    state: AvailabilityState::Frozen,
                    code: Some(0),
                    message: "番剧/影视重定向，非普通视频".to_string(),
                };
            }
            if state != 0 {
                return ScanOutcome {
                    state: AvailabilityState::Frozen,
                    code: Some(0),
                    message: format!("非开放浏览（state={state}）"),
                };
            }
            if is_upower_exclusive && !is_upower_play {
                return ScanOutcome {
                    state: AvailabilityState::Frozen,
                    code: Some(0),
                    message: "充电专享，无观看权限".to_string(),
                };
            }
            ScanOutcome {
                state: AvailabilityState::Ok,
                code: Some(0),
                message: String::new(),
            }
        }
        Ok(_) => ScanOutcome {
            state: AvailabilityState::Ok,
            code: Some(0),
            message: String::new(),
        },
        Err(e) => classify_scan_error(e),
    }
}

/// 错误分类（含 -404/62002/62004/62012 → invalid）
fn classify_scan_error(e: anyhow::Error) -> ScanOutcome {
    if let Some(inner) = e.downcast_ref::<BiliError>() {
        match inner {
            BiliError::ErrorResponse { code, message, .. } => {
                let msg = message.clone().unwrap_or_default();
                if matches!(code, -404 | 62002 | 62004 | 62012) {
                    return ScanOutcome {
                        state: AvailabilityState::Invalid,
                        code: Some(*code),
                        message: msg,
                    };
                }
                let label = match *code {
                    412 | -352 => "风控",
                    -101 => "登录失效",
                    -799 => "请求过频",
                    _ => msg.as_str(),
                };
                return ScanOutcome {
                    state: AvailabilityState::Unknown,
                    code: Some(*code),
                    message: label.to_string(),
                };
            }
            BiliError::RiskControlOccurred(_) => {
                return ScanOutcome {
                    state: AvailabilityState::Unknown,
                    code: Some(412),
                    message: "风控".to_string(),
                };
            }
            BiliError::InvalidStatusCode(code, _) => {
                let label = if *code == 412 {
                    "风控".to_string()
                } else {
                    format!("HTTP {code}")
                };
                return ScanOutcome {
                    state: AvailabilityState::Unknown,
                    code: Some(*code as i64),
                    message: label,
                };
            }
            _ => {}
        }
    }
    let text = e.to_string();
    let label = if text.contains("timeout") || text.contains("timed out") {
        "请求超时"
    } else if text.contains("connect") || text.contains("dns") {
        "网络错误"
    } else {
        ""
    };
    ScanOutcome {
        state: AvailabilityState::Unknown,
        code: None,
        message: if label.is_empty() {
            format!("{e:#}")
        } else {
            label.to_string()
        },
    }
}
