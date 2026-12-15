use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use crate::bilibili::{BiliError, FavoriteItem};

/// 进度输出：--json 时 stdout 输出 NDJSON 事件；否则人类可读走 stderr（由 tracing 负责）。
pub struct Progress {
    json: bool,
    had_error: AtomicBool,
}

impl Progress {
    pub fn new(json: bool) -> Self {
        Self {
            json,
            had_error: AtomicBool::new(false),
        }
    }

    fn emit(&self, value: serde_json::Value) {
        if self.json {
            println!("{value}");
        }
    }

    pub fn hello(&self) {
        self.emit(json!({
            "type": "hello",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": 1,
        }));
    }

    pub fn video_start(&self, bvid: &str, pages: usize) {
        self.emit(json!({ "type": "video_start", "bvid": bvid, "pages": pages }));
    }

    pub fn page_done(&self, bvid: &str, page: u32, bytes: u64, sha256: Option<&str>) {
        self.emit(json!({
            "type": "page_done", "bvid": bvid, "page": page, "bytes": bytes, "sha256": sha256,
        }));
    }

    pub fn page_skipped(&self, bvid: &str, page: u32) {
        self.emit(json!({ "type": "page_skipped", "bvid": bvid, "page": page }));
    }

    pub fn video_done(&self, bvid: &str, dir: &str) {
        self.emit(json!({ "type": "video_done", "bvid": bvid, "dir": dir }));
    }

    pub fn video_skipped(&self, bvid: &str) {
        self.emit(json!({ "type": "video_skipped", "bvid": bvid }));
    }

    /// 下载阶段标记：parsing（解析流地址）/ downloading（传输中）/ merging（ffmpeg 合并中）
    pub fn stage(&self, bvid: &str, page: u32, stage: &str) {
        self.emit(json!({
            "type": "stage", "bvid": bvid, "page": page, "stage": stage,
        }));
    }

    /// 下载中的字节进度（250ms 采样；视频+音频合计）
    pub fn page_progress(&self, bvid: &str, page: u32, downloaded: u64, total: u64, speed: f64) {
        self.emit(json!({
            "type": "page_progress",
            "bvid": bvid,
            "page": page,
            "downloaded": downloaded,
            "total": total,
            "speed": speed.max(0.0).round() as u64,
            "stage": "download",
        }));
    }

    pub fn probe_video(&self, bvid: &str, title: &str, pages: usize) {
        self.emit(json!({
            "type": "probe_video", "bvid": bvid, "title": title, "pages": pages,
        }));
    }

    pub fn probe_page(&self, page: i32, cid: i64, title: &str, duration: u32, width: u32, height: u32) {
        self.emit(json!({
            "type": "probe_page", "page": page, "cid": cid, "title": title,
            "durationSeconds": duration, "width": width, "height": height,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn probe_track(
        &self,
        page: i32,
        kind: &str,
        quality: u32,
        quality_name: &str,
        codec: &str,
        bandwidth: Option<u64>,
        bytes: Option<u64>,
        estimated: bool,
        width: Option<u32>,
        height: Option<u32>,
        frame_rate: Option<&str>,
    ) {
        self.emit(json!({
            "type": "probe_track", "page": page, "kind": kind,
            "quality": quality, "qualityName": quality_name, "codec": codec,
            "bandwidth": bandwidth, "sizeBytes": bytes, "estimated": estimated,
            "width": width, "height": height, "frameRate": frame_rate,
        }));
    }

    pub fn probe_size(&self, page: i32, video_bytes: Option<u64>, audio_bytes: Option<u64>, total_bytes: Option<u64>) {
        self.emit(json!({
            "type": "probe_size", "page": page,
            "videoBytes": video_bytes, "audioBytes": audio_bytes,
            "totalBytes": total_bytes, "exact": total_bytes.is_some(),
        }));
    }

    pub fn probe_totals(&self, pages: usize, total_bytes: u64, exact: bool, failed_pages: usize) {
        self.emit(json!({
            "type": "probe_totals", "pages": pages, "totalBytes": total_bytes,
            "exact": exact, "failedPages": failed_pages,
        }));
    }

    pub fn probe_done(&self, pages: usize, total_bytes: u64, exact: bool) {
        self.emit(json!({
            "type": "probe_done", "pages": pages, "totalBytes": total_bytes, "exact": exact,
        }));
    }

    pub fn probe_error(&self, page: i32, message: &str) {
        self.emit(json!({
            "type": "probe_error", "page": page, "message": message,
        }));
    }

    /// 结构化错误：保留 message 兼容旧调用方，额外带官方 code/stage/bvid/page。
    pub fn error_detail(
        &self,
        bvid: Option<&str>,
        page: Option<i32>,
        stage: &str,
        code: Option<i64>,
        message: &str,
        fatal: bool,
    ) {
        self.had_error.store(true, Ordering::Relaxed);
        self.emit(json!({
            "type": "error", "bvid": bvid, "page": page, "stage": stage,
            "code": code, "message": message, "fatal": fatal,
        }));
    }

    /// 从任意错误链里取 BiliError::ErrorResponse 的官方 code/message。
    pub fn error_anyhow(&self, bvid: Option<&str>, stage: &str, error: &anyhow::Error, fatal: bool) {
        let mut code = None;
        let mut official = None;
        for cause in error.chain() {
            match cause.downcast_ref::<BiliError>() {
                Some(BiliError::ErrorResponse {
                    code: c, message, ..
                }) => {
                    code = Some(*c);
                    official = message.clone();
                    break;
                }
                Some(BiliError::InvalidStatusCode(status, reason)) => {
                    code = Some(*status as i64);
                    official = Some((*reason).to_string());
                    break;
                }
                _ => {}
            }
        }
        let message = official.unwrap_or_else(|| format!("{error:#}"));
        self.error_detail(bvid, None, stage, code, &message, fatal);
    }

    pub fn cloud_favorite(&self, fid: i64, title: &str, media_count: i64) {
        self.emit(json!({
            "type": "cloud_favorite", "fid": fid, "title": title,
            "mediaCount": media_count, "observedAt": crate::format::now_rfc3339(),
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cloud_video(
        &self,
        bvid: &str,
        aid: i64,
        title: &str,
        upper_mid: i64,
        upper_name: &str,
        duration: u32,
        cover: &str,
        pub_time: Option<&str>,
        fav_time: Option<&str>,
        page_count: u32,
        attr: i64,
    ) {
        self.emit(json!({
            "type": "cloud_video", "bvid": bvid, "aid": aid, "title": title,
            "upper": { "mid": upper_mid, "name": upper_name },
            "durationSeconds": duration, "cover": cover,
            "publishedAt": pub_time, "favoritedAt": fav_time,
            "pageCount": page_count, "attr": attr,
            "invalid": attr != 0 && attr != 4,
        }));
    }

    pub fn cloud_scan_done(
        &self,
        pages: u32,
        videos: usize,
        cursor: Option<&str>,
        reached_end: bool,
        full: bool,
    ) {
        self.emit(json!({
            "type": "cloud_scan_done", "pages": pages, "videos": videos,
            "cursor": cursor, "reachedEnd": reached_end, "full": full,
        }));
    }

    pub fn risk(&self, message: &str, suspend_until: &str) {
        self.emit(json!({
            "type": "risk", "message": message, "suspendUntil": suspend_until,
        }));
    }

    pub fn check_result(&self, bvid: &str, state: &str, code: Option<i64>, message: &str) {
        self.emit(json!({
            "type": "check", "bvid": bvid, "state": state, "code": code, "message": message,
        }));
    }

    pub fn check_summary(&self, scanned: usize, ok: usize, invalid: usize, frozen: usize, unknown: usize, aborted: bool) {
        self.emit(json!({
            "type": "check_summary", "scanned": scanned, "ok": ok, "invalid": invalid,
            "frozen": frozen, "unknown": unknown, "abortedByRiskControl": aborted,
        }));
    }

    pub fn fav_summary(&self, title: &str, total: usize, downloaded: usize, skipped: usize, failed: usize) {
        self.emit(json!({
            "type": "fav_summary", "title": title, "total": total,
            "downloaded": downloaded, "skipped": skipped, "failed": failed,
        }));
    }

    /// 自建收藏夹列表（扫描结果）
    pub fn favorite_list(&self, items: &[FavoriteItem]) {
        let list: Vec<serde_json::Value> = items
            .iter()
            .map(|f| {
                json!({
                    "fid": f.id, "title": f.title, "mediaCount": f.media_count, "mid": f.mid,
                })
            })
            .collect();
        self.emit(json!({ "type": "favorite_list", "total": list.len(), "favorites": list }));
    }

    pub fn error(&self, bvid: Option<&str>, message: &str, fatal: bool) {
        self.had_error.store(true, Ordering::Relaxed);
        self.emit(json!({
            "type": "error", "bvid": bvid, "message": message, "fatal": fatal,
        }));
    }

    pub fn had_error(&self) -> bool {
        self.had_error.load(Ordering::Relaxed)
    }
}
