use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::bilibili::{DanmakuOption, FilterOption};

/// 并发下载相关配置
#[derive(Serialize, Deserialize, Clone)]
pub struct ConcurrentDownloadLimit {
    pub enable: bool,
    pub concurrency: usize,
    pub threshold: u64,
}

impl Default for ConcurrentDownloadLimit {
    fn default() -> Self {
        Self {
            enable: true,
            concurrency: 4,
            threshold: 20 * (1 << 20), // 20 MB
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct RateLimit {
    pub limit: usize,
    pub duration: u64,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            limit: 4,
            duration: 250,
        }
    }
}

/// 一次运行的完整参数（由 CLI 解析而来）
pub struct RunOptions {
    pub data_root: PathBuf,
    /// 登录态目录（state.bin）；默认跟随 data_root，App 传软件 auth 目录
    pub state_root: PathBuf,
    pub ffmpeg: String,
    /// ffmpeg -version 首行（写进 download.json）
    pub ffmpeg_version: String,
    pub filter_option: FilterOption,
    pub danmaku_option: DanmakuOption,
    pub download: ConcurrentDownloadLimit,
    pub rate_limit: Option<RateLimit>,
    pub page_concurrency: usize,
    pub video_concurrency: usize,
    pub force: bool,
    pub dry_run: bool,
    pub json: bool,
    pub no_danmaku: bool,
    pub no_subtitle: bool,
    pub no_cover: bool,
    pub no_ass: bool,
    /// 对已完整的视频也重新抓字幕（字幕接口无法区分「本来没有」与「没抓到」）
    pub refresh_subtitles: bool,
    /// 收藏夹同步时，对已完整的视频只刷新元数据（video.json / 封面），不重下媒体
    pub refresh_meta: bool,
    pub cdn_sorting: bool,
}

impl RunOptions {
    pub fn library_root(&self) -> PathBuf {
        self.data_root.join("library")
    }
}
