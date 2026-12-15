use std::path::Path;

use anyhow::Result;

use crate::format::{now_rfc3339, write_json_atomic};

/// 收藏夹级 favorite.json（夹目录下唯一一份）
pub async fn write_favorite_json(fav_dir: &Path, fid: i64, title: &str) -> Result<()> {
    let value = serde_json::json!({
        "schemaVersion": 1,
        "kind": "favorite",
        "fid": fid,
        "title": title,
        "resourceType": 2,
        "observedAt": now_rfc3339(),
    });
    write_json_atomic(&fav_dir.join("favorite.json"), &value).await
}
