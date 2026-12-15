use core::str;
use std::collections::VecDeque;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use async_tempfile::TempFile;
use futures::TryStreamExt;
use futures::future::join_all;
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::io::StreamReader;

use crate::bilibili::{BiliError, Client, ErrorForStatusExt};
use crate::options::ConcurrentDownloadLimit;

pub struct Downloader {
    client: Client,
    ffmpeg: String,
    /// 断点续传中间态根目录（data_root/tmp/resume），成功落盘后清理
    resume_root: PathBuf,
    /// 清洗/合并工作区根目录（data_root/tmp/work）；与最终文件同盘，
    /// 完成后同盘 rename 归位，避免系统 TEMP 跨盘拷贝
    work_root: PathBuf,
}

/// 单页下载的字节进度：视频、音频共用一份，回调方按 250ms 采样。
#[derive(Clone, Default)]
pub struct TransferProgress {
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
}

impl TransferProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_downloaded(&self, bytes: u64) {
        self.downloaded.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_total(&self, bytes: u64) {
        self.total.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

impl Downloader {
    // Downloader 使用带有默认 Header 的 Client 构建
    // 拿到 url 后下载文件不需要任何 cookie 作为身份凭证
    // 但如果不设置默认 Header，下载时会遇到 403 Forbidden 错误
    pub fn new(client: Client, ffmpeg: String, resume_root: PathBuf, work_root: PathBuf) -> Self {
        Self {
            client,
            ffmpeg,
            resume_root,
            work_root,
        }
    }

    /// 在 work_root 下建一个独立工作目录（随机子目录），失败回退系统 TEMP。
    async fn new_work_dir(&self) -> Result<PathBuf> {
        use rand::RngExt;
        let name: String = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(16)
            .map(char::from)
            .collect();
        let dir = self.work_root.join(name);
        match fs::create_dir_all(&dir).await {
            Ok(()) => Ok(dir),
            Err(e) => {
                tracing::warn!("工作目录创建失败（回退系统 TEMP）：{e:#}");
                Ok(TempFile::new().await?.file_path().parent().unwrap_or(Path::new(".")).to_path_buf())
            }
        }
    }

    /// 只探测流的精确总字节数（Range 0-0 + Content-Range），不下载响应体。
    /// 复用 probe_one 的探测语义；依次尝试主地址与备份地址。
    pub async fn probe_size(&self, urls: &[&str]) -> Option<u64> {
        for url in urls {
            if let Some(probe) = self.probe_one(url, true).await {
                return Some(probe.file_size);
            }
        }
        None
    }

    pub async fn fetch(&self, url: &str, path: &Path, concurrent_download: &ConcurrentDownloadLimit) -> Result<()> {
        let work_dir = self.new_work_dir().await?;
        let temp_file = self.work_file(&work_dir).await?;
        self.fetch_internal(&[url], temp_file.file_path(), false, concurrent_download, None, None)
            .await?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        self.place_file(temp_file.file_path(), path).await?;
        self.remove_work_dir(&work_dir).await;
        Ok(())
    }

    pub async fn multi_fetch(
        &self,
        urls: &[&str],
        path: &Path,
        concurrent_download: &ConcurrentDownloadLimit,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        let work_dir = self.new_work_dir().await?;
        let resume_dir = self.resume_dir_for(path, "stream");
        fs::create_dir_all(&resume_dir).await?;
        let data_path = resume_dir.join(DATA_FILE);
        // 失败时保留 resume_dir，下次运行从断点续传
        self.fetch_internal(urls, &data_path, true, concurrent_download, Some(&resume_dir), progress)
            .await?;
        self.place_file(&data_path, path).await?;
        let _ = fs::remove_dir_all(&resume_dir).await;
        self.remove_work_dir(&work_dir).await;
        Ok(())
    }

    pub async fn multi_fetch_and_merge(
        &self,
        video_urls: &[&str],
        audio_urls: &[&str],
        path: &Path,
        concurrent_download: &ConcurrentDownloadLimit,
        progress: Option<&TransferProgress>,
        on_merge: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<()> {
        let work_dir = self.new_work_dir().await?;
        let video_dir = self.resume_dir_for(path, "video");
        let audio_dir = self.resume_dir_for(path, "audio");
        fs::create_dir_all(&video_dir).await?;
        fs::create_dir_all(&audio_dir).await?;
        let video_data = video_dir.join(DATA_FILE);
        let audio_data = audio_dir.join(DATA_FILE);
        // 用 join! 而非 try_join!：一边失败时另一边仍把进度落盘，下次续传
        let (video_result, audio_result) = tokio::join!(
            self.fetch_internal(video_urls, &video_data, true, concurrent_download, Some(&video_dir), progress),
            self.fetch_internal(audio_urls, &audio_data, true, concurrent_download, Some(&audio_dir), progress)
        );
        video_result?;
        audio_result?;

        let normalized_video = normalize_m4s(&video_data, &work_dir).await?;
        let normalized_audio = normalize_m4s(&audio_data, &work_dir).await?;
        let video_path = normalized_video.as_ref().map(|f| f.file_path()).unwrap_or(&video_data);
        let audio_path = normalized_audio.as_ref().map(|f| f.file_path()).unwrap_or(&audio_data);
        if let Some(callback) = on_merge {
            callback();
        }
        let merged_path = work_dir.join(MERGED_FILE);
        let output = Command::new(&self.ffmpeg)
            .args([
                "-i",
                video_path.to_string_lossy().as_ref(),
                "-i",
                audio_path.to_string_lossy().as_ref(),
                "-c",
                "copy",
                "-strict",
                "unofficial",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
                "-y",
                merged_path.to_string_lossy().as_ref(),
            ])
            .output()
            .await
            .context("failed to run ffmpeg")?;
        if !output.status.success() {
            bail!("ffmpeg error: {}", str::from_utf8(&output.stderr).unwrap_or("unknown"));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        // 同盘 rename 归位（数据目录与工作区同盘时零拷贝）；跨盘才回退 copy
        place_file(&merged_path, path).await?;
        drop(normalized_video);
        drop(normalized_audio);
        let _ = fs::remove_dir_all(&video_dir).await;
        let _ = fs::remove_dir_all(&audio_dir).await;
        self.remove_work_dir(&work_dir).await;
        Ok(())
    }

    /// 工作区内的大文件直接建在目录下（不再用 async-tempfile 的系统 TEMP）。
    async fn work_file(&self, work_dir: &Path) -> Result<WorkFile> {
        let path = work_dir.join(DATA_FILE);
        fs::File::create(&path).await?;
        Ok(WorkFile { path })
    }

    /// 删除工作目录：刚退出的 ffmpeg / 杀毒扫描常短暂占用文件导致删除失败，
    /// 重试几次基本都能清掉；仍失败则留给下次启动的空目录/孤儿清理。
    async fn remove_work_dir(&self, work_dir: &Path) {
        for attempt in 0..3u32 {
            match fs::remove_dir_all(work_dir).await {
                Ok(()) => return,
                Err(e) if attempt == 2 => {
                    tracing::warn!("清理工作目录失败（留给孤儿清理）：{e:#}");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt + 1))).await,
            }
        }
    }

    /// 把完成的中间文件放到最终位置：优先同盘 rename（原子），失败则回退 copy。
    async fn place_file(&self, data_path: &Path, final_path: &Path) -> Result<()> {
        place_file(data_path, final_path).await
    }

    fn resume_dir_for(&self, final_path: &Path, role: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(final_path.to_string_lossy().as_bytes());
        hasher.update(b"|");
        hasher.update(role.as_bytes());
        let key = hex::encode(hasher.finalize());
        self.resume_root.join(&key[..32])
    }

    async fn fetch_internal(
        &self,
        urls: &[&str],
        data_path: &Path,
        is_stream: bool,
        concurrent_download: &ConcurrentDownloadLimit,
        resume_dir: Option<&Path>,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        if urls.is_empty() {
            bail!("no urls provided");
        }
        if concurrent_download.enable {
            self.fetch_parallel(urls, data_path, is_stream, concurrent_download, resume_dir, progress)
                .await
        } else {
            self.fetch_serial(urls, data_path, resume_dir, progress).await
        }
    }

    /// 串行下载：同一份内容按 URL 依次尝试，每个 URL 内部重试。
    /// 串行路径无法续传，先清掉旧 meta，避免下次并行误用与数据不一致的进度。
    async fn fetch_serial(
        &self,
        urls: &[&str],
        data_path: &Path,
        resume_dir: Option<&Path>,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        if let Some(dir) = resume_dir {
            let _ = fs::remove_file(dir.join(META_FILE)).await;
        }
        let mut last_err: Option<anyhow::Error> = None;
        for url in urls {
            for attempt in 0..RETRY_ATTEMPTS {
                match self.fetch_serial_once(url, data_path, progress).await {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        last_err = Some(e);
                        if attempt + 1 < RETRY_ATTEMPTS {
                            sleep_backoff(attempt).await;
                        }
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no urls provided")))
    }

    async fn fetch_serial_once(
        &self,
        url: &str,
        data_path: &Path,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        let resp = self
            .client
            .request(Method::GET, url, None)
            .send()
            .await?
            .error_for_status_ext()?;
        let expected = resp.header_content_length();
        if let (Some(progress), Some(expected)) = (progress, expected) {
            progress.add_total(expected);
        }
        let mut stream_reader = StreamReader::new(resp.bytes_stream().map_err(std::io::Error::other));
        let mut file = fs::File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(data_path)
            .await?;
        let mut file_writer = BufWriter::with_capacity(2 * 1024 * 1024, &mut file);
        let mut buffer = vec![0u8; 512 * 1024];
        let mut received = 0u64;
        loop {
            let n = stream_reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            file_writer.write_all(&buffer[..n]).await?;
            if let Some(progress) = progress {
                progress.add_downloaded(n as u64);
            }
            received += n as u64;
        }
        file_writer.flush().await?;
        drop(file_writer);
        if let Some(expected) = expected {
            ensure!(
                received == expected,
                "downloaded bytes mismatch: expected {}, got {}",
                expected,
                received
            );
        }
        Ok(())
    }

    async fn fetch_parallel(
        &self,
        urls: &[&str],
        data_path: &Path,
        is_stream: bool,
        concurrent_download: &ConcurrentDownloadLimit,
        resume_dir: Option<&Path>,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        // 镜像竞速探测：并发探测所有备份源，按首字节延迟排序，失败源排尾部；
        // 全部探测失败则按原顺序回退串行。
        let Some(report) = self.probe_sources(urls, is_stream).await else {
            return self.fetch_serial(urls, data_path, resume_dir, progress).await;
        };
        let Some(primary) = report.healthy.first() else {
            return self.fetch_serial(urls, data_path, resume_dir, progress).await;
        };
        let file_size = primary.file_size;
        if file_size == 0 || file_size < concurrent_download.threshold {
            let ordered = report.ordered_urls();
            return self.fetch_serial(&ordered, data_path, resume_dir, progress).await;
        }
        let etag = primary.etag.clone();
        let last_modified = primary.last_modified.clone();
        let chunk_size = RESUME_CHUNK_SIZE.min(file_size);
        let num_chunks = file_size.div_ceil(chunk_size) as usize;

        let mut meta =
            load_or_init_meta(resume_dir, file_size, chunk_size, etag.clone(), last_modified.clone()).await?;
        // 数据文件缺失或长度不符时元数据不可信（tmp 被手工清理过）
        if !meta.chunks.iter().all(Vec::is_empty) {
            let valid = fs::metadata(data_path)
                .await
                .map(|m| m.len() == file_size)
                .unwrap_or(false);
            if !valid {
                meta = ResumeMeta::new(file_size, chunk_size, num_chunks, etag, last_modified);
            }
        }
        if let Some(progress) = progress {
            progress.add_total(file_size);
            progress.add_downloaded(meta.downloaded_bytes());
        }
        {
            let file = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(data_path)
                .await?;
            file.set_len(file_size).await?;
        }
        let state = Arc::new(Mutex::new(meta));
        let meta_path = resume_dir.map(|dir| dir.join(META_FILE));
        let sources: Vec<String> = report.ordered_urls().iter().map(|s| s.to_string()).collect();
        let initial_failures: Vec<usize> = (0..sources.len())
            .map(|i| usize::from(i >= report.healthy.len()))
            .collect();
        self.run_chunk_scheduler(
            &sources,
            &initial_failures,
            data_path,
            &state,
            meta_path.as_deref(),
            concurrent_download.concurrency,
            num_chunks,
            progress,
        )
        .await?;
        {
            // 预分配使长度检查失去意义，必须校验每个块真实覆盖完整
            let meta = state.lock().await;
            for chunk in 0..num_chunks {
                ensure!(
                    meta.covered_from(chunk, 0) >= meta.chunk_len(chunk),
                    "chunk {chunk} incomplete after download"
                );
            }
        }
        let len = fs::metadata(data_path).await?.len();
        ensure!(
            len == file_size,
            "download size mismatch after chunks: expected {file_size}, got {len}"
        );
        Ok(())
    }

    /// 并发探测所有源：is_stream 用 GET Range 0-0（部分 B 站流 HEAD 为 404），
    /// 普通文件用 HEAD。返回 None 表示全部失败（调用方回退串行）。
    async fn probe_sources(&self, urls: &[&str], is_stream: bool) -> Option<ProbeReport> {
        let results = join_all(urls.iter().map(|url| self.probe_one(url, is_stream))).await;
        let mut healthy: Vec<ProbeOk> = results.into_iter().flatten().collect();
        if healthy.is_empty() {
            return None;
        }
        healthy.sort_by_key(|p| p.latency);
        let failed: Vec<String> = urls
            .iter()
            .filter(|url| !healthy.iter().any(|p| p.url == **url))
            .map(|url| url.to_string())
            .collect();
        Some(ProbeReport { healthy, failed })
    }

    async fn probe_one(&self, url: &str, is_stream: bool) -> Option<ProbeOk> {
        let started = std::time::Instant::now();
        let probe = async {
            if is_stream {
                let resp = self
                    .client
                    .request(Method::GET, url, None)
                    .header(header::RANGE, "bytes=0-0")
                    .send()
                    .await
                    .ok()?;
                if resp.status() != StatusCode::PARTIAL_CONTENT {
                    return None;
                }
                let file_size = resp.header_file_size()?;
                Some((file_size, resp))
            } else {
                let resp = self.client.request(Method::HEAD, url, None).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                if resp
                    .headers()
                    .get(header::ACCEPT_RANGES)
                    .is_none_or(|v| v.to_str().unwrap_or_default() == "none")
                {
                    return None;
                }
                let file_size = resp.header_content_length()?;
                Some((file_size, resp))
            }
        };
        let (file_size, resp) = tokio::time::timeout(PROBE_TIMEOUT, probe).await.ok()??;
        let etag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Some(ProbeOk {
            url: url.to_string(),
            latency: started.elapsed(),
            file_size,
            etag,
            last_modified,
        })
    }

    /// 调度器持有工作队列、同时最多跑 concurrency 个块任务（JoinSet），
    /// 无等待者、无丢失唤醒；块重试耗尽后对半拆分再入队，直到 64 KiB 单页粒度。
    #[allow(clippy::too_many_arguments)]
    async fn run_chunk_scheduler(
        &self,
        sources: &[String],
        initial_failures: &[usize],
        data_path: &Path,
        state: &Arc<Mutex<ResumeMeta>>,
        meta_path: Option<&Path>,
        concurrency: usize,
        num_chunks: usize,
        progress: Option<&TransferProgress>,
    ) -> Result<()> {
        let (file_size, chunk_size) = {
            let meta = state.lock().await;
            (meta.file_size, meta.chunk_size)
        };
        let make_item = |chunk: usize| {
            let start = chunk as u64 * chunk_size;
            WorkItem {
                chunk,
                chunk_start: start,
                start,
                end: (start + chunk_size).min(file_size) - 1,
            }
        };
        let mut queue: VecDeque<WorkItem> = {
            let meta = state.lock().await;
            (0..num_chunks)
                .filter(|&chunk| meta.covered_from(chunk, 0) < meta.chunk_len(chunk))
                .map(make_item)
                .collect()
        };
        let pool = Arc::new(Mutex::new(SourcePool::with_initial_failures(
            sources,
            initial_failures,
            SOURCE_COOLDOWN,
        )));
        let mut tasks = JoinSet::new();
        let mut invalidated_retried = false;
        let progress = progress.cloned();
        loop {
            while tasks.len() < concurrency
                && let Some(item) = queue.pop_front()
            {
                let client = self.client.clone();
                let pool = pool.clone();
                let state = state.clone();
                let data_path = data_path.to_path_buf();
                let progress = progress.clone();
                tasks.spawn(async move {
                    process_work_item(client, pool, &data_path, state, item, progress).await
                });
            }
            if tasks.is_empty() {
                return Ok(());
            }
            match tasks.join_next().await {
                Some(Ok(Ok((chunk, children)))) => {
                    if children.is_empty() {
                        save_completed_chunk(state, meta_path, chunk).await;
                    }
                    queue.extend(children);
                }
                Some(Ok(Err(e))) if is_resume_invalidated(&e) && !invalidated_retried => {
                    // 资源在续传途中变化：清空进度后整轮重试一次（此时不再带 If-Range）
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    invalidated_retried = true;
                    {
                        let mut meta = state.lock().await;
                        meta.reset_chunks();
                    }
                    if let Some(path) = meta_path {
                        save_meta(path, state).await;
                    }
                    queue = (0..num_chunks).map(make_item).collect();
                }
                Some(Ok(Err(e))) => {
                    // 任意块彻底失败：取消其余块，避免无意义地继续下载
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    return Err(e);
                }
                Some(Err(join_err)) => {
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    return Err(anyhow::Error::from(join_err));
                }
                None => return Ok(()),
            }
        }
    }
}

/// 中间数据文件名（resume 目录内）
const DATA_FILE: &str = "data";
/// 断点续传元数据文件名
const META_FILE: &str = "meta.json";
/// ffmpeg 合并产物文件名（work 目录内）
const MERGED_FILE: &str = "merged.mp4";
/// 单块重试次数上限
const RETRY_ATTEMPTS: u32 = 4;
/// 断点续传块大小（20 MiB）
const RESUME_CHUNK_SIZE: u64 = 20 * 1024 * 1024;
/// 竞速探测超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// work 目录内自管理生命周期的文件（Drop 不删文件，目录整体由 remove_work_dir 清理）
struct WorkFile {
    path: PathBuf,
}

impl WorkFile {
    fn file_path(&self) -> &Path {
        &self.path
    }
}

/// 把完成的中间文件放到最终位置：优先同盘 rename（原子、零拷贝），失败则回退 copy。
async fn place_file(data_path: &Path, final_path: &Path) -> Result<()> {
    if let Some(parent) = final_path.parent() {
        fs::create_dir_all(parent).await?;
    }
    if fs::rename(data_path, final_path).await.is_ok() {
        return Ok(());
    }
    fs::copy(data_path, final_path).await?;
    let _ = fs::remove_file(data_path).await;
    Ok(())
}

/// 空工作目录的最短保留时长：创建后马上被杀的进程、或搬完文件删除失败的壳，
/// 空置超过这个时间就是纯垃圾。设 10 分钟避免误删刚创建、还在解析阶段的活跃目录。
const EMPTY_WORK_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// 清理 work 根目录下的孤儿工作目录（进程被杀/断电时 Drop 不执行留下）。
/// 规则：超过 max_age 的一律清；空目录空置超过 10 分钟也清（活跃下载的目录非空）。
/// 启动下载命令时调用一次；删除失败忽略。
pub async fn cleanup_work_root(work_root: &Path, max_age: Duration) {
    let Ok(mut entries) = fs::read_dir(work_root).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(meta) = entry.metadata().await else { continue };
        let Ok(modified) = meta.modified() else { continue };
        let age = modified.elapsed().unwrap_or_default();
        let empty_stale = age > EMPTY_WORK_MAX_AGE
            && match fs::read_dir(&path).await {
                Ok(mut rd) => rd.next_entry().await.ok().flatten().is_none(),
                Err(_) => false,
            };
        if age > max_age || empty_stale {
            tracing::info!("清理孤儿工作目录：{}", path.display());
            let _ = fs::remove_dir_all(&path).await;
        }
    }
}

/// 竞速探测结果：成功源按延迟升序，失败源按原始顺序
struct ProbeReport {
    healthy: Vec<ProbeOk>,
    failed: Vec<String>,
}

struct ProbeOk {
    url: String,
    latency: Duration,
    file_size: u64,
    etag: Option<String>,
    last_modified: Option<String>,
}

impl ProbeReport {
    fn ordered_urls(&self) -> Vec<&str> {
        self.healthy
            .iter()
            .map(|p| p.url.as_str())
            .chain(self.failed.iter().map(|s| s.as_str()))
            .collect()
    }
}

/// 断点续传元数据：每块的已写区间（块内相对坐标，[start, end)）持久化到 resume 目录。
/// 先写数据后写 meta（原子），崩溃时 meta 只会落后于数据，重下少量区间，不会错位。
#[derive(Serialize, Deserialize)]
struct ResumeMeta {
    file_size: u64,
    chunk_size: u64,
    chunks: Vec<Vec<[u64; 2]>>,
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
}

impl ResumeMeta {
    fn new(
        file_size: u64,
        chunk_size: u64,
        num_chunks: usize,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Self {
        Self {
            file_size,
            chunk_size,
            chunks: vec![Vec::new(); num_chunks],
            etag,
            last_modified,
        }
    }

    /// If-Range 校验值：ETag 优先，B 站 CDN 多数不返回 ETag 时回退 Last-Modified
    fn validator(&self) -> Option<&str> {
        self.etag
            .as_deref()
            .or(self.last_modified.as_deref())
    }

    fn chunk_len(&self, chunk: usize) -> u64 {
        let start = chunk as u64 * self.chunk_size;
        (self.file_size - start).min(self.chunk_size)
    }

    /// 续传时已经落盘的字节数，用于进度条初始值。
    fn downloaded_bytes(&self) -> u64 {
        (0..self.chunks.len()).map(|chunk| self.covered_from(chunk, 0)).sum()
    }

    /// 块内从 offset 起连续已写字节数（offset 未覆盖时为 0）
    fn covered_from(&self, chunk: usize, offset: u64) -> u64 {
        for [start, end] in &self.chunks[chunk] {
            if *start <= offset && offset < *end {
                return *end - offset;
            }
            if *start > offset {
                break;
            }
        }
        0
    }

    fn add_range(&mut self, chunk: usize, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let ranges = &mut self.chunks[chunk];
        ranges.push([start, start + len]);
        ranges.sort_unstable();
        let mut merged: Vec<[u64; 2]> = Vec::with_capacity(ranges.len());
        for range in ranges.drain(..) {
            match merged.last_mut() {
                Some(last) if range[0] <= last[1] => last[1] = last[1].max(range[1]),
                _ => merged.push(range),
            }
        }
        *ranges = merged;
    }

    fn reset_chunks(&mut self) {
        for ranges in &mut self.chunks {
            ranges.clear();
        }
        self.etag = None;
        self.last_modified = None;
    }
}

/// 读取或初始化续传元数据；size/chunk 划分/校验值不一致时丢弃旧进度。
async fn load_or_init_meta(
    resume_dir: Option<&Path>,
    file_size: u64,
    chunk_size: u64,
    etag: Option<String>,
    last_modified: Option<String>,
) -> Result<ResumeMeta> {
    let num_chunks = file_size.div_ceil(chunk_size) as usize;
    if let Some(dir) = resume_dir
        && let Ok(bytes) = fs::read(dir.join(META_FILE)).await
        && let Ok(meta) = serde_json::from_slice::<ResumeMeta>(&bytes)
        && meta.file_size == file_size
        && meta.chunk_size == chunk_size
        && meta.chunks.len() == num_chunks
        && match (&meta.etag, &etag) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
        && match (&meta.last_modified, &last_modified) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    {
        return Ok(meta);
    }
    Ok(ResumeMeta::new(
        file_size,
        chunk_size,
        num_chunks,
        etag,
        last_modified,
    ))
}

async fn save_meta(path: &Path, state: &Arc<Mutex<ResumeMeta>>) {
    let bytes = {
        let meta = state.lock().await;
        match serde_json::to_vec(&*meta) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!("续传元数据序列化失败：{e:#}");
                return;
            }
        }
    };
    if let Err(e) = crate::format::write_json_atomic_bytes(path, &bytes).await {
        tracing::warn!("续传元数据写盘失败：{e:#}");
    }
}

/// 块整体完成后落盘进度
async fn save_completed_chunk(state: &Arc<Mutex<ResumeMeta>>, meta_path: Option<&Path>, chunk: usize) {
    let Some(path) = meta_path else {
        return;
    };
    let complete = {
        let meta = state.lock().await;
        meta.covered_from(chunk, 0) >= meta.chunk_len(chunk)
    };
    if complete {
        save_meta(path, state).await;
    }
}

/// 资源在续传途中变化（服务器无视 Range / Content-Range 不匹配）的专用错误
#[derive(Debug, thiserror::Error)]
#[error("resource changed while resuming: {0}")]
struct ResumeInvalidated(&'static str);

fn is_resume_invalidated(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<ResumeInvalidated>().is_some())
}

/// B 站部分 m4s 流开头带 9 字节 `0x30` 填充，直接丢给 ffmpeg 会解析失败。
/// 检测到则跳过前 9 字节另存一份。
/// 返回 None 表示无需处理（调用方用原路径）；Some 为剥离后的临时文件，调用方负责清理。
async fn normalize_m4s(path: &Path, work_dir: &Path) -> Result<Option<WorkFile>> {
    let mut reader = fs::File::open(path).await?;
    let mut magic = [0u8; 9];
    if reader.read_exact(&mut magic).await.is_err() || magic != [b'0'; 9] {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(9)).await?;
    let normalized_path = work_dir.join("normalized.m4s");
    let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, fs::File::create(&normalized_path).await?);
    tokio::io::copy(&mut reader, &mut writer).await?;
    writer.flush().await?;
    drop(writer);
    Ok(Some(WorkFile { path: normalized_path }))
}

async fn sleep_backoff(attempt: u32) {
    tokio::time::sleep(std::time::Duration::from_millis(300 * 2u64.pow(attempt))).await;
}

/// 源冷却基数（250ms，失败次数线性放大，上限 8 倍）
const SOURCE_COOLDOWN: Duration = Duration::from_millis(250);

/// 下载错误是否可重试：
/// - 403/412（BiliError::InvalidStatusCode）→ 源级不可用，禁用该源
/// - HTTP 5xx/408/429 → 可重试退避
/// - 其它 HTTP 4xx → 该源不可用
/// - 网络/超时/截断 → 可重试
fn classify_download_error(e: &anyhow::Error) -> bool {
    for b in e.chain().filter_map(|c| c.downcast_ref::<BiliError>()) {
        if matches!(b, BiliError::InvalidStatusCode(_, _)) {
            return false;
        }
    }
    for err in e.chain().filter_map(|c| c.downcast_ref::<reqwest::Error>()) {
        if let Some(status) = err.status() {
            return matches!(status.as_u16(), 408 | 429 | 500..=599);
        }
    }
    true
}

struct SourceHealth {
    failures: usize,
    in_flight: usize,
    disabled: bool,
    ready_at: tokio::time::Instant,
}

/// 多 URL 源池：按 (失败次数, 使用中, 下标) 选最优源
struct SourcePool {
    urls: Vec<String>,
    health: Vec<SourceHealth>,
    cooldown: Duration,
}

impl SourcePool {
    fn new(urls: &[&str], cooldown: Duration) -> Self {
        let owned: Vec<String> = urls.iter().map(|s| s.to_string()).collect();
        let failures = vec![0usize; owned.len()];
        Self::with_initial_failures(&owned, &failures, cooldown)
    }

    fn with_initial_failures(urls: &[String], initial_failures: &[usize], cooldown: Duration) -> Self {
        let now = tokio::time::Instant::now();
        Self {
            urls: urls.to_vec(),
            health: initial_failures
                .iter()
                .map(|&failures| SourceHealth {
                    failures,
                    in_flight: 0,
                    disabled: false,
                    ready_at: now,
                })
                .collect(),
            cooldown,
        }
    }

    fn select(&mut self) -> Option<usize> {
        let now = tokio::time::Instant::now();
        let id = (0..self.urls.len())
            .filter(|&i| !self.health[i].disabled && self.health[i].ready_at <= now)
            .min_by_key(|&i| (self.health[i].failures, self.health[i].in_flight, i))?;
        self.health[id].in_flight += 1;
        Some(id)
    }

    fn record_success(&mut self, id: usize) {
        let health = &mut self.health[id];
        health.in_flight = health.in_flight.saturating_sub(1);
        // 冷却已到期的源，成功后失败计数归零（未到期的不动，避免撤销冷却）
        if health.ready_at <= tokio::time::Instant::now() {
            health.failures = 0;
        }
    }

    fn record_failure(&mut self, id: usize, retryable: bool) {
        let health = &mut self.health[id];
        health.in_flight = health.in_flight.saturating_sub(1);
        health.failures += 1;
        if retryable {
            let multiplier = health.failures.min(8) as u32;
            health.ready_at = tokio::time::Instant::now() + self.cooldown * multiplier;
        } else {
            health.disabled = true;
        }
    }

    fn has_usable(&self) -> bool {
        self.health.iter().any(|h| !h.disabled)
    }

    fn next_ready_at(&self) -> Option<tokio::time::Instant> {
        self.health
            .iter()
            .filter(|h| !h.disabled)
            .map(|h| h.ready_at)
            .min()
    }
}

/// 一个待下载的字节区间（chunk 为初始块索引，start/end 为当前子区间，含端点）
#[derive(Clone, Copy)]
struct WorkItem {
    chunk: usize,
    chunk_start: u64,
    start: u64,
    end: u64,
}

impl WorkItem {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    /// 对半拆分：小于单页粒度则返回 None
    fn split(&self) -> Option<(WorkItem, WorkItem)> {
        if self.len() <= PAGE_GRANULARITY {
            return None;
        }
        let middle = self.start + self.len() / 2;
        Some((
            WorkItem {
                start: self.start,
                end: middle - 1,
                ..*self
            },
            WorkItem {
                start: middle,
                end: self.end,
                ..*self
            },
        ))
    }
}

/// 下载一个区间；块级重试耗尽则对半拆分返回子任务（由调度器重新入队）。
/// 尝试次数只统计真正发起的请求；源都在冷却时的等待不消耗次数。
async fn process_work_item(
    client: Client,
    pool: Arc<Mutex<SourcePool>>,
    data_path: &Path,
    state: Arc<Mutex<ResumeMeta>>,
    item: WorkItem,
    progress: Option<TransferProgress>,
) -> Result<(usize, Vec<WorkItem>)> {
    let mut last_err: Option<anyhow::Error> = None;
    let mut attempts = 0u32;
    while attempts < RETRY_ATTEMPTS {
        let source = {
            let mut guard = pool.lock().await;
            match guard.select() {
                Some(id) => id,
                None => {
                    let Some(ready_at) = guard.next_ready_at() else {
                        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("所有下载源均不可用")));
                    };
                    drop(guard);
                    tokio::time::sleep_until(ready_at).await;
                    continue;
                }
            }
        };
        let url = {
            let guard = pool.lock().await;
            guard.urls[source].clone()
        };
        attempts += 1;
        match fetch_chunk(&client, &url, data_path, &state, item, progress.as_ref()).await {
            Ok(()) => {
                pool.lock().await.record_success(source);
                return Ok((item.chunk, Vec::new()));
            }
            Err(e) => {
                if is_resume_invalidated(&e) {
                    // 数据已不可信：该源禁用，错误冒泡到调度器重置整轮流
                    pool.lock().await.record_failure(source, false);
                    return Err(e);
                }
                let retryable = classify_download_error(&e);
                pool.lock().await.record_failure(source, retryable);
                last_err = Some(e);
                if attempts < RETRY_ATTEMPTS {
                    sleep_backoff(attempts).await;
                }
            }
        }
    }
    if let Some((left, right)) = item.split() {
        return Ok((item.chunk, vec![left, right]));
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("下载失败但无错误记录")))
}

/// 对半拆分的最小粒度：64 KiB
const PAGE_GRANULARITY: u64 = 64 * 1024;

/// 下载 [start, end] 字节区间并写入文件对应偏移；块内从已写断点续传。
/// 403/412 → BiliError::InvalidStatusCode（源级禁用）；5xx/408/429/网络错误 → 可重试；
/// 服务器无视 Range / Content-Range 不匹配 → ResumeInvalidated（整流重置）。
async fn fetch_chunk(
    client: &Client,
    url: &str,
    data_path: &Path,
    state: &Arc<Mutex<ResumeMeta>>,
    item: WorkItem,
    progress: Option<&TransferProgress>,
) -> Result<()> {
    let (resume_at, validator, file_size) = {
        let meta = state.lock().await;
        let offset_in_chunk = item.start - item.chunk_start;
        (
            item.start + meta.covered_from(item.chunk, offset_in_chunk),
            meta.validator().map(str::to_string),
            meta.file_size,
        )
    };
    if resume_at > item.end {
        return Ok(());
    }
    let mut request = client
        .request(Method::GET, url, None)
        .header(header::RANGE, format!("bytes={}-{}", resume_at, item.end));
    if let Some(validator) = &validator
        && (resume_at > 0 || item.end + 1 < file_size)
    {
        request = request.header(header::IF_RANGE, validator.as_str());
    }
    let resp = request.send().await?.error_for_status_ext()?;
    match resp.status() {
        StatusCode::PARTIAL_CONTENT => {
            if let Some((range_start, total)) = parse_content_range(&resp) {
                if total != file_size {
                    bail!(ResumeInvalidated("content-range total size changed"));
                }
                if range_start != resume_at {
                    bail!(ResumeInvalidated("content-range start mismatch"));
                }
            }
        }
        StatusCode::OK => {
            if resume_at != 0 || item.end + 1 != file_size {
                bail!(ResumeInvalidated("server ignored range request"));
            }
        }
        status => bail!("unexpected status {status} for range request"),
    }
    let expected = item.end - resume_at + 1;
    if let Some(content_length) = resp.header_content_length() {
        ensure!(
            content_length == expected,
            "content length mismatch: expected {}, got {}",
            expected,
            content_length
        );
    }
    let mut file = fs::File::options().write(true).open(data_path).await?;
    file.seek(SeekFrom::Start(resume_at)).await?;
    let mut stream_reader = StreamReader::new(resp.bytes_stream().map_err(std::io::Error::other));
    let mut buffer = vec![0u8; 512 * 1024];
    let mut written = 0u64;
    loop {
        let n = stream_reader.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n]).await?;
        if let Some(progress) = progress {
            progress.add_downloaded(n as u64);
        }
        // 先写数据再记进度：崩溃时进度只会落后于数据
        state
            .lock()
            .await
            .add_range(item.chunk, resume_at - item.chunk_start + written, n as u64);
        written += n as u64;
    }
    file.flush().await?;
    ensure!(
        written == expected,
        "downloaded bytes mismatch: expected {}, got {}",
        expected,
        written,
    );
    Ok(())
}

/// 解析 Content-Range：`bytes 0-0/800946` → (起始偏移, 总大小)
fn parse_content_range(resp: &reqwest::Response) -> Option<(u64, u64)> {
    let value = resp.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    Some((start.parse().ok()?, total.parse().ok()?))
}

/// reqwest 的 content_length() 返回响应体长度而非 Content-Length 头原值，故在此自行读取原始头
trait ResponseExt {
    /// 获取 Content-Length 头的值
    fn header_content_length(&self) -> Option<u64>;
    /// 获取 Content-Range 头中的文件总大小部分
    fn header_file_size(&self) -> Option<u64>;
}

impl ResponseExt for reqwest::Response {
    fn header_content_length(&self) -> Option<u64> {
        self.headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
    }

    fn header_file_size(&self) -> Option<u64> {
        self.headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                // Content-Range: bytes 0-0/800946
                s.rsplit_once('/')
            })
            .and_then(|(_, size_str)| size_str.parse::<u64>().ok())
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn item(start: u64, end: u64) -> WorkItem {
        WorkItem {
            chunk: 0,
            chunk_start: 0,
            start,
            end,
        }
    }

    #[test]
    fn split_range_halves() {
        let work = item(0, 1024 * 1024 - 1);
        let (left, right) = work.split().expect("large range splits");
        assert_eq!(left.start, 0);
        assert_eq!(right.end, 1024 * 1024 - 1);
        assert_eq!(left.end + 1, right.start);
        assert_eq!(left.len() + right.len(), work.len());
        assert_eq!(left.chunk, work.chunk);
    }

    #[test]
    fn split_range_stops_at_granularity() {
        assert!(item(0, PAGE_GRANULARITY - 1).split().is_none());
    }

    #[test]
    fn split_range_odd_length_is_contiguous() {
        let work = item(5, 5 + 3 * PAGE_GRANULARITY); // 奇数长度，足够拆分
        let (left, right) = work.split().expect("splits");
        assert_eq!(left.start, 5);
        assert_eq!(left.end + 1, right.start);
        assert_eq!(right.end, work.end);
    }

    #[test]
    fn status_403_disables_source() {
        let e = anyhow::Error::new(BiliError::InvalidStatusCode(403, "Forbidden"));
        assert!(!classify_download_error(&e));
    }

    #[test]
    fn plain_network_error_is_retryable() {
        let e = anyhow::anyhow!("connection reset by peer");
        assert!(classify_download_error(&e));
    }

    #[test]
    fn resume_meta_tracks_covered_ranges() {
        let mut meta = ResumeMeta::new(100, 40, 3, None, None);
        assert_eq!(meta.chunk_len(0), 40);
        assert_eq!(meta.chunk_len(2), 20);
        meta.add_range(0, 0, 10);
        assert_eq!(meta.covered_from(0, 0), 10);
        assert_eq!(meta.covered_from(0, 10), 0);
        // 中间有洞：前缀只到 10
        meta.add_range(0, 20, 20);
        assert_eq!(meta.covered_from(0, 0), 10);
        assert_eq!(meta.covered_from(0, 20), 20);
        // 补上洞后合并为整块
        meta.add_range(0, 10, 10);
        assert_eq!(meta.covered_from(0, 0), 40);
        assert_eq!(meta.covered_from(0, 15), 25);
    }

    #[test]
    fn resume_meta_roundtrip_and_reset() {
        let mut meta = ResumeMeta::new(100, 40, 3, Some("\"abc\"".into()), None);
        meta.add_range(1, 0, 40);
        let bytes = serde_json::to_vec(&meta).unwrap();
        let mut decoded: ResumeMeta = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.covered_from(1, 0), 40);
        decoded.reset_chunks();
        assert_eq!(decoded.covered_from(1, 0), 0);
        assert!(decoded.etag.is_none());
    }

    #[test]
    fn validator_prefers_etag_then_last_modified() {
        let mut meta = ResumeMeta::new(10, 10, 1, Some("\"e\"".into()), Some("date".into()));
        assert_eq!(meta.validator(), Some("\"e\""));
        meta.etag = None;
        assert_eq!(meta.validator(), Some("date"));
        meta.last_modified = None;
        assert_eq!(meta.validator(), None);
    }

    #[test]
    fn parse_content_range_reads_start_and_total() {
        // 仅测解析函数的核心拆分逻辑，不构造 Response
        let value = "bytes 0-0/800946";
        let rest = value.strip_prefix("bytes").unwrap().trim_start();
        let (range, total) = rest.split_once('/').unwrap();
        let (start, _) = range.split_once('-').unwrap();
        assert_eq!(start.parse::<u64>().unwrap(), 0);
        assert_eq!(total.parse::<u64>().unwrap(), 800946);
    }
}

#[cfg(test)]
mod normalize_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn strips_9_byte_zero_prefix() {
        let work = std::env::temp_dir().join("milkydl-normalize-strip");
        fs::create_dir_all(&work).await.unwrap();
        let source = work.join("source.m4s");
        fs::write(&source, b"000000000ftypisomPAYLOAD").await.unwrap();
        let normalized = normalize_m4s(&source, &work)
            .await
            .unwrap()
            .expect("prefix detected");
        let mut body = Vec::new();
        fs::File::open(normalized.file_path())
            .await
            .unwrap()
            .read_to_end(&mut body)
            .await
            .unwrap();
        assert_eq!(&body, b"ftypisomPAYLOAD");
        let _ = fs::remove_dir_all(&work).await;
    }

    #[tokio::test]
    async fn keeps_normal_file_untouched() {
        let work = std::env::temp_dir().join("milkydl-normalize-keep");
        fs::create_dir_all(&work).await.unwrap();
        let source = work.join("source.m4s");
        fs::write(&source, b"\x00\x00\x00\x20ftypisomPAYLOAD").await.unwrap();
        assert!(normalize_m4s(&source, &work).await.unwrap().is_none());
        let _ = fs::remove_dir_all(&work).await;
    }
}

#[cfg(test)]
mod source_pool_tests {
    use super::*;

    #[test]
    fn spreads_across_sources_by_in_flight() {
        let mut pool = SourcePool::new(&["a", "b"], SOURCE_COOLDOWN);
        let first = pool.select().unwrap();
        let second = pool.select().unwrap();
        assert_ne!(first, second, "第二个请求应选空闲源");
    }

    #[test]
    fn retryable_failure_cools_down_then_recovers() {
        let mut pool = SourcePool::new(&["only"], Duration::from_millis(1));
        let id = pool.select().unwrap();
        pool.record_failure(id, true);
        // 冷却期内选不到
        assert!(pool.select().is_none());
        // 冷却期后恢复
        std::thread::sleep(Duration::from_millis(10));
        assert!(pool.select().is_some());
    }

    #[test]
    fn fatal_failure_disables_source() {
        let mut pool = SourcePool::new(&["only"], SOURCE_COOLDOWN);
        let id = pool.select().unwrap();
        pool.record_failure(id, false);
        assert!(!pool.has_usable());
        assert!(pool.select().is_none());
    }

    #[test]
    fn probe_failed_sources_rank_last() {
        let urls = vec!["fast".to_string(), "probe-failed".to_string()];
        let mut pool = SourcePool::with_initial_failures(&urls, &[0, 1], SOURCE_COOLDOWN);
        // 健康源始终优先，即使它已有一个请求在飞
        assert_eq!(pool.select(), Some(0));
        assert_eq!(pool.select(), Some(0));
        // 健康源被禁用后，探测失败源仍可兜底（不饿死）
        pool.record_failure(0, false);
        pool.record_failure(0, false);
        assert_eq!(pool.select(), Some(1));
    }
}
