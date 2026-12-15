use std::path::Path;

use anyhow::Result;

use crate::bilibili::{BestStream, Stream};
use crate::format::write_json_atomic;

/// download.json 中单页记录的输入
pub struct PageRecord {
    pub page: i32,
    pub video: serde_json::Value,
    pub audio: Option<serde_json::Value>,
    pub merge: &'static str,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    pub downloaded_at: String,
    pub tool: String,
    pub ffmpeg: String,
}

impl PageRecord {
    pub fn from_streams(streams: &BestStream) -> (serde_json::Value, Option<serde_json::Value>, &'static str) {
        match streams {
            BestStream::Mixed(s) => (stream_summary(s), None, "none"),
            BestStream::VideoAudio { video, audio } => (
                stream_summary(video),
                audio.as_ref().map(stream_summary),
                "ffmpeg -c copy",
            ),
        }
    }

    fn to_json(&self, page: Option<i32>) -> serde_json::Value {
        let mut value = serde_json::json!({
            "videoStream": self.video,
            "audioStream": self.audio,
            "merge": self.merge,
            "sizeBytes": self.size_bytes,
            "sha256": self.sha256,
            "downloadedAt": self.downloaded_at,
            "tool": self.tool,
            "ffmpeg": self.ffmpeg,
        });
        if let Some(page) = page {
            value["page"] = serde_json::json!(page);
        }
        value
    }
}

/// 流摘要 → v1.0 字段（videoStream/audioStream）
fn stream_summary(stream: &Stream) -> serde_json::Value {
    match stream {
        Stream::DashVideo { quality, codecs, .. } => {
            let qn = quality.clone() as i32;
            serde_json::json!({
                "quality": qn,
                "qualityName": quality_label(qn),
                "codec": codec_label(codecs),
            })
        }
        Stream::DashAudio { quality, .. } => {
            let id = *quality as i32;            serde_json::json!({ "quality": id, "qualityName": quality_label(id) })
        }
        Stream::Flv(_) => serde_json::json!({ "quality": null, "qualityName": "FLV", "codec": null }),
        Stream::Html5Mp4(_) => serde_json::json!({ "quality": null, "qualityName": "MP4", "codec": null }),
        Stream::EpisodeTryMp4(_) => serde_json::json!({ "quality": null, "qualityName": "MP4", "codec": null }),
    }
}

/// 画质可读名
pub(crate) fn quality_label(id: i32) -> String {
    match id {
        16 => "360P", 32 => "480P", 64 => "720P", 80 => "1080P", 112 => "1080P+",
        116 => "1080P60", 120 => "4K", 125 => "HDR", 126 => "杜比视界", 127 => "8K",
        30216 => "64K", 30232 => "132K", 30250 => "杜比全景声", 30251 => "Hi-Res", 30280 => "192K",
        _ => "",
    }
    .to_string()
}

pub(crate) fn codec_label(codecs: &crate::bilibili::VideoCodecs) -> &'static str {
    use crate::bilibili::VideoCodecs;
    match codecs {
        VideoCodecs::AVC => "AVC",
        VideoCodecs::HEV => "HEVC",
        VideoCodecs::AV1 => "AV1",
    }
}

/// 把某页的记录并入 download.json：旧 pages[N] 压入 history（带 page 字段），
/// 新记录覆盖 pages[N]；history 上限 20，超出丢最旧。
pub async fn upsert_page_record(dir: &Path, record: PageRecord) -> Result<()> {
    let path = dir.join("download.json");
    let mut doc = match tokio::fs::read(&path).await {
        Ok(body) => serde_json::from_slice::<serde_json::Value>(&body)
            .unwrap_or_else(|_| empty_doc()),
        Err(_) => empty_doc(),
    };
    if doc.get("pages").is_none_or(|p| !p.is_object()) {
        doc["pages"] = serde_json::json!({});
    }
    if doc.get("history").is_none_or(|h| !h.is_array()) {
        doc["history"] = serde_json::json!([]);
    }
    let key = record.page.to_string();
    let old = doc["pages"].get(&key).filter(|v| v.is_object()).cloned();
    if let Some(mut old) = old {
        old["page"] = serde_json::json!(record.page);
        doc["history"].as_array_mut().expect("history array").push(old);
    }
    doc["pages"].as_object_mut().expect("pages object").insert(key, record.to_json(None));
    if let Some(history) = doc["history"].as_array_mut()
        && history.len() > 20
    {
        let overflow = history.len() - 20;
        history.drain(0..overflow);
    }
    doc["schemaVersion"] = serde_json::json!(1);
    doc["kind"] = serde_json::json!("download");
    write_json_atomic(&path, &doc).await
}

fn empty_doc() -> serde_json::Value {
    serde_json::json!({ "schemaVersion": 1, "kind": "download", "pages": {}, "history": [] })
}

/// 下载前先落一个空账本：中途被杀时文件存在但账本无该页，
/// 下次 page_complete 判否，不会把半截 mp4 当成完整文件。
pub async fn ensure_download_ledger(dir: &Path) -> Result<()> {
    let path = dir.join("download.json");
    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Ok(());
    }
    write_json_atomic(&path, &empty_doc()).await
}
