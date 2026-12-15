use std::path::{Path, PathBuf};

use anyhow::Result;
use tokio::fs::{self, File};

use crate::bilibili::danmaku::canvas::CanvasConfig;
use crate::bilibili::danmaku::{AssWriter, Danmu, DanmuType};
use crate::bilibili::{DanmakuOption, PageInfo};

pub struct DanmakuWriter<'a> {
    page: &'a PageInfo,
    danmaku: Vec<Danmu>,
}

impl<'a> DanmakuWriter<'a> {
    pub fn new(page: &'a PageInfo, danmaku: Vec<Danmu>) -> Self {
        DanmakuWriter { page, danmaku }
    }

    /// 写 v1.0 弹幕 JSON。
    /// 必须在任何 ASS 画布转换之前调用：Canvas::draw 会把顶/底/逆向弹幕改成滚动，
    /// 这里保留原始模式。items 已按 timeSeconds 升序（上游按 progress ms 排序）。
    pub async fn write_json(&self, path: &Path) -> Result<()> {
        let items = self
            .danmaku
            .iter()
            .map(|d| {
                serde_json::json!({
                    "timeSeconds": d.timeline_s,
                    "mode": match d.r#type {
                        DanmuType::Float => "scroll",
                        DanmuType::Reverse => "reverse",
                        DanmuType::Top => "top",
                        DanmuType::Bottom => "bottom",
                    },
                    "color": format!("#{:02x}{:02x}{:02x}", d.rgb.0, d.rgb.1, d.rgb.2),
                    "text": d.content,
                })
            })
            .collect::<Vec<_>>();
        let value = serde_json::json!({
            "schemaVersion": 1,
            "kind": "danmaku",
            "page": self.page.page,
            "items": items,
        });
        crate::format::write_json_atomic(path, &value).await
    }

    /// 写 ASS 派生文件（derived/ 下，不属于真相层）
    pub async fn write_ass(&self, path: PathBuf, danmaku_option: &DanmakuOption) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let canvas_config = CanvasConfig::new(danmaku_option, self.page);
        let mut writer =
            AssWriter::construct(File::create(path).await?, self.page.name.clone(), canvas_config.clone()).await?;
        let mut canvas = canvas_config.canvas();
        for danmuku in &self.danmaku {
            if let Some(drawable) = canvas.draw(danmuku.clone())? {
                writer.write(drawable).await?;
            }
        }
        writer.flush().await?;
        Ok(())
    }
}
