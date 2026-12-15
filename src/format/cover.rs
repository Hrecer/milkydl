use std::path::Path;

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;

use crate::downloader::Downloader;
use crate::format::sniff_image_ext;
use crate::options::ConcurrentDownloadLimit;

/// 下载封面并按真实编码落盘为 cover.<ext>，返回文件名。
/// 先落到临时路径，读头 16 字节嗅探扩展名，再改名。
pub async fn download_cover(
    downloader: &Downloader,
    url: &str,
    dir: &Path,
    concurrent: &ConcurrentDownloadLimit,
) -> Result<String> {
    let tmp = dir.join("cover.tmp");
    downloader.fetch(url, &tmp, concurrent).await?;
    let mut file = tokio::fs::File::open(&tmp)
        .await
        .context("封面临时文件读取失败")?;
    let mut head = [0u8; 16];
    let n = file.read(&mut head).await?;
    let ext = sniff_image_ext(&head[..n]).context("无法识别的封面图片格式")?;
    let name = format!("cover.{ext}");
    let final_path = dir.join(&name);
    tokio::fs::rename(&tmp, &final_path)
        .await
        .context("封面重命名失败")?;
    Ok(name)
}
