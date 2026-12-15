use std::borrow::Cow;
use std::sync::Arc;

pub use analyzer::{
    AudioQuality, BestStream, FilterOption, PageAnalyzer, Stream, TrackInfo, VideoCodecs, VideoQuality,
};
use anyhow::{Context, Result, bail, ensure};
use arc_swap::ArcSwapOption;
use chrono::serde::ts_seconds;
use chrono::{DateTime, Utc};
pub use client::{BiliClient, Client};
pub use credential::{Credential, PollStatus, Qrcode};
pub use danmaku::DanmakuOption;
pub use error::BiliError;
pub use favorite_list::FavoriteList;
pub use me::{FavoriteItem, Me};
use once_cell::sync::Lazy;
use reqwest::{RequestBuilder, StatusCode};
pub use video::{Dimension, PageInfo, Video};

mod analyzer;
mod client;
mod credential;
mod danmaku;
mod error;
mod favorite_list;
mod me;
mod subtitle;
mod video;

static MIXIN_KEY: Lazy<ArcSwapOption<String>> = Lazy::new(Default::default);

pub(crate) fn set_global_mixin_key(key: String) {
    MIXIN_KEY.store(Some(Arc::new(key)));
}

pub(crate) trait Validate {
    type Output;

    fn validate(self) -> Result<Self::Output>;
}

pub(crate) trait ErrorForStatusExt {
    type Output;

    fn error_for_status_ext(self) -> Result<Self::Output>;
}

impl Validate for serde_json::Value {
    type Output = serde_json::Value;

    fn validate(self) -> Result<Self::Output> {
        let code = self["code"]
            .as_i64()
            .with_context(|| BiliError::InvalidResponse(self.to_string()))?;
        let message = self["message"].as_str().map(ToOwned::to_owned);
        if code == -352 || !self["data"]["v_voucher"].is_null() {
            bail!(BiliError::RiskControlOccurred(self.to_string()));
        }
        ensure!(
            code == 0,
            BiliError::ErrorResponse {
                code,
                message,
                response: self.to_string(),
            }
        );
        Ok(self)
    }
}

impl ErrorForStatusExt for reqwest::Response {
    type Output = reqwest::Response;

    fn error_for_status_ext(self) -> Result<Self::Output> {
        let status = self.status();
        // 412 由请求频率过高触发，确定属于风控问题
        // 403 偶发出现在下载视频/音频流时，通常隔一段时间自行消失，同样按风控类错误处理
        if status == StatusCode::PRECONDITION_FAILED || status == StatusCode::FORBIDDEN {
            bail!(BiliError::InvalidStatusCode(
                status.as_u16(),
                status.canonical_reason().unwrap_or("Unknown")
            ));
        }
        Ok(self.error_for_status()?)
    }
}

pub(crate) trait WbiSign {
    type Output;

    fn wbi_sign(self, mixin_key: Option<impl AsRef<str>>) -> Result<Self::Output>;
}

impl WbiSign for RequestBuilder {
    type Output = RequestBuilder;

    fn wbi_sign(self, mixin_key: Option<impl AsRef<str>>) -> Result<Self::Output> {
        let Some(mixin_key) = mixin_key else {
            return Ok(self);
        };
        let (client, req) = self.build_split();
        let mut req = req?;
        sign_request(&mut req, mixin_key.as_ref(), chrono::Utc::now().timestamp())?;
        Ok(RequestBuilder::from_parts(client, req))
    }
}

fn sign_request(req: &mut reqwest::Request, mixin_key: &str, timestamp: i64) -> Result<()> {
    let mut query_pairs = req.url().query_pairs().collect::<Vec<_>>();
    let timestamp = timestamp.to_string();
    query_pairs.push(("wts".into(), Cow::Borrowed(timestamp.as_str())));
    query_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let query_str = serde_urlencoded::to_string(query_pairs)?.replace('+', "%20");
    let w_rid = format!("{:x}", md5::compute(query_str + mixin_key));
    req.url_mut()
        .query_pairs_mut()
        .extend_pairs([("w_rid", w_rid), ("wts", timestamp)]);
    Ok(())
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Stat {
    pub view: u64,
    pub danmaku: u64,
    pub reply: u64,
    pub favorite: u64,
    pub coin: u64,
    pub share: u64,
    pub like: u64,
}

#[derive(Debug, serde::Deserialize)]
pub struct Upper {
    pub mid: i64,
    pub name: String,
    pub face: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
/// 注意此处的顺序是有要求的：untagged enum 会依次尝试各变体，先反序列化成功者生效
pub enum VideoInfo {
    /// 从视频详情接口获取的视频信息
    Detail {
        title: String,
        bvid: String,
        #[serde(rename = "desc")]
        intro: String,
        #[serde(rename = "pic")]
        cover: String,
        #[serde(rename = "owner")]
        upper: Upper,
        #[serde(default)]
        staff: Option<Vec<Upper>>,
        #[serde(with = "ts_seconds")]
        ctime: DateTime<Utc>,
        #[serde(rename = "pubdate", with = "ts_seconds")]
        pubtime: DateTime<Utc>,
        #[serde(default)]
        stat: Option<Stat>,
        is_upower_exclusive: bool,
        is_upower_play: bool,
        redirect_url: Option<String>,
        pages: Vec<PageInfo>,
        state: i32,
    },
    /// 从收藏夹接口获取的视频信息
    Favorite {
        title: String,
        #[serde(rename = "type")]
        vtype: i32,
        bvid: String,
        intro: String,
        cover: String,
        upper: Upper,
        #[serde(with = "ts_seconds")]
        ctime: DateTime<Utc>,
        #[serde(with = "ts_seconds")]
        fav_time: DateTime<Utc>,
        #[serde(with = "ts_seconds")]
        pubtime: DateTime<Utc>,
        attr: i32,
    },
}

impl VideoInfo {
    /// 获取视频的发布时间，用于对时间做筛选检查新视频
    pub fn release_datetime(&self) -> &DateTime<Utc> {
        match self {
            VideoInfo::Favorite { fav_time: time, .. } => time,
            VideoInfo::Detail { .. } => unreachable!(),
        }
    }

    pub fn bvid_owned(self) -> String {
        match self {
            VideoInfo::Favorite { bvid, .. } | VideoInfo::Detail { bvid, .. } => bvid,
        }
    }
}
