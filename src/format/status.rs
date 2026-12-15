use std::path::Path;

use anyhow::Result;

use crate::format::{now_rfc3339, write_json_atomic};

/// status.json：state 四态 ok/invalid/frozen/unknown
pub async fn write_status_json(dir: &Path, state: &str, code: Option<i64>, message: &str) -> Result<()> {
    let value = serde_json::json!({
        "schemaVersion": 1,
        "kind": "status",
        "state": state,
        "code": code,
        "message": message,
        "checkedAt": now_rfc3339(),
    });
    write_json_atomic(&dir.join("status.json"), &value).await
}
