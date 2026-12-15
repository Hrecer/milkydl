use anyhow::{Context, Result, anyhow};
use async_stream::try_stream;
use chrono::{DateTime, Utc};
use futures::Stream;
use serde_json::Value;

use crate::bilibili::{BiliClient, Credential, ErrorForStatusExt, Validate, VideoInfo};
use crate::format::to_local_rfc3339;
use crate::progress::Progress;

pub struct FavoriteList<'a> {
    client: &'a BiliClient,
    fid: String,
    credential: &'a Credential,
}

#[derive(Debug, serde::Deserialize)]
pub struct FavoriteListInfo {
    pub id: i64,
    pub title: String,
}

/// 收藏夹列表里的一条视频；字段直接来自 /x/v3/fav/resource/list 的 medias[]。
struct CloudVideo {
    bvid: String,
    aid: i64,
    title: String,
    upper_mid: i64,
    upper_name: String,
    duration: u32,
    cover: String,
    pub_time: Option<DateTime<Utc>>,
    fav_time: Option<DateTime<Utc>>,
    page_count: u32,
    attr: i64,
}

fn unix_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp(value.as_i64()?, 0)
}

impl CloudVideo {
    fn from_json(media: &Value) -> Self {
        let upper = media.get("upper");
        Self {
            bvid: media.get("bvid").and_then(Value::as_str).unwrap_or_default().to_string(),
            aid: media.get("id").and_then(Value::as_i64).unwrap_or_default(),
            title: media.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
            upper_mid: upper
                .and_then(|u| u.get("mid"))
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            upper_name: upper
                .and_then(|u| u.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            duration: media.get("duration").and_then(Value::as_u64).unwrap_or_default() as u32,
            cover: media.get("cover").and_then(Value::as_str).unwrap_or_default().to_string(),
            pub_time: media.get("pubtime").and_then(unix_time),
            fav_time: media.get("fav_time").and_then(unix_time),
            page_count: media
                .get("page")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as u32,
            attr: media.get("attr").and_then(Value::as_i64).unwrap_or_default(),
        }
    }
}

impl<'a> FavoriteList<'a> {
    pub fn new(client: &'a BiliClient, fid: String, credential: &'a Credential) -> Self {
        Self { client, fid, credential }
    }

    pub async fn get_info(&self) -> Result<FavoriteListInfo> {
        let mut res = self
            .client
            .request(
                reqwest::Method::GET,
                "https://api.bilibili.com/x/v3/fav/folder/info",
                self.credential,
            )
            .await
            .query(&[("media_id", &self.fid)])
            .send()
            .await?
            .error_for_status_ext()?
            .json::<serde_json::Value>()
            .await?
            .validate()?;
        Ok(serde_json::from_value(res["data"].take())?)
    }

    async fn get_videos(&self, page: u32) -> Result<Value> {
        self.get_videos_typed(page, "0").await
    }

    async fn get_videos_typed(&self, page: u32, type_: &str) -> Result<Value> {
        self.client
            .request(
                reqwest::Method::GET,
                "https://api.bilibili.com/x/v3/fav/resource/list",
                self.credential,
            )
            .await
            .query(&[
                ("media_id", self.fid.as_str()),
                ("pn", page.to_string().as_str()),
                ("ps", "20"),
                ("order", "mtime"),
                ("type", type_),
                ("tid", "0"),
                ("platform", "web"),
            ])
            .send()
            .await?
            .error_for_status_ext()?
            .json::<serde_json::Value>()
            .await?
            .validate()
    }

    /// 只读扫描收藏夹列表，不下载、不写归档。
    ///
    /// - 无 `since` 或 `full=true`：拉全量；
    /// - 有 `since`：按 `order=mtime` 从第一页开始，遇到 `fav_time < since` 即停；
    /// - `fav_time == since` 也会处理，避免同秒新增被漏掉；
    /// - 失效条目（attr 既不是 0 也不是 4、bvid 可能为空）照常输出，由 App 用 aid 兜底。
    pub async fn scan_videos(
        &self,
        progress: &Progress,
        since: Option<DateTime<Utc>>,
        full: bool,
    ) -> Result<()> {
        let fid = self.fid.parse::<i64>().unwrap_or_default();
        let mut page = 1u32;
        let mut emitted = 0usize;
        let mut cursor = since;
        let mut reached_end = false;
        let mut info_sent = false;

        loop {
            let mut payload = self
                .get_videos_typed(page, "2")
                .await
                .with_context(|| format!("获取收藏夹 {fid} 第 {page} 页失败"))?;
            let data = payload
                .get_mut("data")
                .context("收藏夹列表缺少 data")?;

            if !info_sent {
                let title = data
                    .pointer("/info/title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let media_count = data
                    .pointer("/info/media_count")
                    .and_then(Value::as_i64)
                    .unwrap_or_default();
                progress.cloud_favorite(fid, title, media_count);
                info_sent = true;
            }

            let medias = data
                .get("medias")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if medias.is_empty() {
                reached_end = true;
                break;
            }

            let mut stopped_by_cursor = false;
            for media in &medias {
                let video = CloudVideo::from_json(media);
                if !full
                    && let (Some(since), Some(fav_time)) = (&since, &video.fav_time)
                    && fav_time < since
                {
                    stopped_by_cursor = true;
                    break;
                }

                let pub_time = video.pub_time.as_ref().map(to_local_rfc3339);
                let fav_time = video.fav_time.as_ref().map(to_local_rfc3339);
                progress.cloud_video(
                    &video.bvid,
                    video.aid,
                    &video.title,
                    video.upper_mid,
                    &video.upper_name,
                    video.duration,
                    &video.cover,
                    pub_time.as_deref(),
                    fav_time.as_deref(),
                    video.page_count,
                    video.attr,
                );
                emitted += 1;
                if let Some(fav_time) = &video.fav_time
                    && cursor.as_ref().is_none_or(|current| fav_time > current)
                {
                    cursor = Some(*fav_time);
                }
            }

            if stopped_by_cursor {
                break;
            }

            let has_more = data
                .get("has_more")
                .and_then(Value::as_bool)
                .context("has_more 不是 bool")?;
            if !has_more {
                reached_end = true;
                break;
            }
            page += 1;
        }

        let cursor_iso = cursor.map(|time| to_local_rfc3339(&time));
        progress.cloud_scan_done(page, emitted, cursor_iso.as_deref(), reached_end, full);
        Ok(())
    }

    // 拿到收藏夹的所有权，返回一个收藏夹下的视频流
    pub fn into_video_stream(self) -> impl Stream<Item = Result<VideoInfo>> + 'a {
        try_stream! {
            let mut page = 1;
            loop {
                let mut videos = self
                    .get_videos(page)
                    .await
                    .with_context(|| format!("failed to get videos of favorite {} page {}", self.fid, page))?;
                let medias = &mut videos["data"]["medias"];
                if medias.as_array().is_none_or(|v| v.is_empty()) {
                    if page == 1 {
                        break;
                    }
                    Err(anyhow!("no medias found in favorite {} page {}", self.fid, page))?;
                }
                let videos_info: Vec<VideoInfo> = serde_json::from_value(medias.take())
                    .with_context(|| format!("failed to parse videos of favorite {} page {}", self.fid, page))?;
                for video_info in videos_info {
                    yield video_info;
                }
                let has_more = &videos["data"]["has_more"];
                if let Some(v) = has_more.as_bool() {
                    if v {
                        page += 1;
                        continue;
                    }
                } else {
                    Err(anyhow!("has_more is not a bool"))?;
                }
                break;
            }
        }
    }
}
