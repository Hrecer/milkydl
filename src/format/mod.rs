pub mod cover;
pub mod download;
pub mod favorite;
pub mod status;
pub mod video;

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Local, SecondsFormat, Utc};

/// 本地时区 RFC3339（秒精度，如 2026-12-12T02:30:00+08:00）。
/// B 站时间源均为 Unix 秒，秒精度即可。
pub fn now_rfc3339() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn to_local_rfc3339(dt: &DateTime<Utc>) -> String {
    dt.with_timezone(&Local)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// 原子写 JSON：临时文件 + rename
pub async fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<()> {
    let mut body = serde_json::to_vec_pretty(value)?;
    body.push(b'\n');
    write_json_atomic_bytes(path, &body).await
}

/// 原子写任意字节（内部状态文件用，不属于归档产物）
pub async fn write_json_atomic_bytes(path: &Path, body: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, body).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// 按文件头魔数判定图片真实编码
pub fn sniff_image_ext(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 8 && head[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        return Some("jpg");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// B 站封面失效占位图的哈希（与 milkypuffie 前端判定一致）
pub const PLACEHOLDER_HASH: &str = "be27fd62c99036dce67efface486fb0a88ffed06";

pub fn is_placeholder_url(url: &str) -> bool {
    url.contains(PLACEHOLDER_HASH)
}
