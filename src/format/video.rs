use std::path::Path;

use anyhow::Result;

use crate::bilibili::{PageInfo, Stat, Upper, VideoInfo};
use crate::format::{is_placeholder_url, to_local_rfc3339, write_json_atomic};

/// video.json 所需的数据（从 Detail 变体 + tags + cover 文件名拼出）
pub struct VideoJsonInput<'a> {
    pub view: &'a VideoInfo,
    pub tags: &'a [String],
    pub cover_file: Option<&'a str>,
    pub favorited_at: Option<&'a str>,
}

pub async fn write_video_json(dir: &Path, input: VideoJsonInput<'_>) -> Result<()> {
    let VideoInfo::Detail {
        title,
        bvid,
        intro,
        cover,
        upper,
        ctime,
        pubtime,
        stat,
        pages,
        ..
    } = input.view
    else {
        anyhow::bail!("video.json 只能从 Detail 变体生成");
    };
    let pages_json = pages.iter().map(page_json).collect::<Vec<_>>();
    let duration: u64 = pages.iter().map(|p| p.duration as u64).sum();
    let value = serde_json::json!({
        "schemaVersion": 1,
        "kind": "video",
        "bvid": bvid,
        "title": title,
        "description": intro,
        "publishedAt": to_local_rfc3339(pubtime),
        "createdAt": to_local_rfc3339(ctime),
        "durationSeconds": duration,
        "owner": owner_json(upper),
        "pages": pages_json,
        "tags": input.tags,
        "stats": stats_json(stat),
        "cover": {
            "file": input.cover_file,
            "sourceUrl": cover,
            "isPlaceholder": is_placeholder_url(cover),
        },
        "favoritedAt": input.favorited_at,
        "archivedAt": crate::format::now_rfc3339(),
    });
    write_json_atomic(&dir.join("video.json"), &value).await
}

fn owner_json(upper: &Upper) -> serde_json::Value {
    serde_json::json!({
        "mid": upper.mid,
        "name": upper.name,
        "avatarUrl": upper.face,
    })
}

fn page_json(page: &PageInfo) -> serde_json::Value {
    let (width, height) = page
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
    serde_json::json!({
        "cid": page.cid,
        "number": page.page,
        "title": page.name,
        "durationSeconds": page.duration,
        "width": width,
        "height": height,
    })
}

fn stats_json(stat: &Option<Stat>) -> Option<serde_json::Value> {
    stat.as_ref().map(|s| {
        serde_json::json!({
            "view": s.view,
            "danmaku": s.danmaku,
            "reply": s.reply,
            "favorite": s.favorite,
            "coin": s.coin,
            "share": s.share,
            "like": s.like,
            "collectedAt": crate::format::now_rfc3339(),
        })
    })
}
