//! 传输层：管理从远端 LanDrop 设备下载文件的并发任务。
//!
//! - 分片下载：每片 2MB，通过 `Range` 请求逐片拉取（PRD 模块 3）
//! - 断点续传：任务记录 `downloaded` 偏移，暂停/恢复从偏移继续
//!   （MVP 为内存级，进程重启后不保留）
//! - 进度推送：通过 Tauri event `transfer-progress` 实时通知前端
//! - 单文件单线程，避免打满对方带宽（PRD 非功能需求）

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};

/// 分片大小：2MB
pub const CHUNK_SIZE: u64 = 2 * 1024 * 1024;
/// 进度事件发射的最小间隔（节流）
const EMIT_INTERVAL: Duration = Duration::from_millis(100);
/// 速度计算滑动窗口：取最近 2s 的字节增量（瞬时/实时速度，暂停时长不计入）
const SPEED_WINDOW: Duration = Duration::from_secs(2);
/// 流读取空闲超时：连续 30s 无数据视为网络中断（大包传输持续有数据，不受影响）
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 传输状态（前端按小写字符串使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferStatus {
    Pending,
    Downloading,
    Paused,
    Completed,
    Cancelled,
    Error,
}

/// 暴露给前端的传输任务信息。
#[derive(Debug, Clone, Serialize)]
pub struct TransferInfo {
    pub id: String,
    pub device_name: String,
    /// 源设备 IP（供历史记录重传）
    pub device_ip: String,
    /// 源设备 HTTP 端口
    pub device_port: u16,
    pub file_name: String,
    /// 远端文件相对共享根的路径（显示用）
    pub file_path: String,
    pub total_size: u64,
    pub downloaded: u64,
    pub status: TransferStatus,
    /// 实时速度（字节/秒，最近 2s 滑动窗口，暂停时长不计入）
    pub speed_bps: u64,
    pub error: Option<String>,
    /// 保存到本机的完整路径
    pub dest_path: String,
}

/// 并发下载上限（避免同时多个任务打满对方带宽）
const MAX_CONCURRENT: usize = 4;
/// 任务列表中终态任务保留上限（防内存无限增长）
const MAX_FINISHED_TASKS: usize = 100;

/// 内部任务：控制标志 + 共享信息。
struct TransferTask {
    info: Mutex<TransferInfo>,
    /// true = 暂停中
    pause: AtomicBool,
    /// true = 请求取消
    cancel: AtomicBool,
    /// 暂停/恢复通知（恢复时唤醒下载循环）
    notify: Notify,
    /// 速度采样点（时间, 累计字节），滑动窗口计算实时速度
    speed_samples: Mutex<VecDeque<(Instant, u64)>>,
}

/// 传输管理器：持有全部任务 + 并发信号量。
pub struct TransferManager {
    tasks: Mutex<Vec<Arc<TransferTask>>>,
    /// 并发下载信号量（超出上限的任务保持 pending 排队）
    sem: Arc<tokio::sync::Semaphore>,
    /// 已占用的目标路径（防并发同名任务交错写入同一文件）
    dest_locks: Arc<Mutex<HashSet<PathBuf>>>,
}

impl TransferManager {
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(Vec::new()),
            sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT)),
            dest_locks: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// 启动一个新的文件下载任务，返回任务 id（`/api/file` 专用）。
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        &self,
        device_name: String,
        device_ip: String,
        device_port: u16,
        base_url: String,
        file_path: String,
        file_name: String,
        total_size: u64,
        dest: PathBuf,
        emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync>,
    ) -> String {
        // path 作为 query 参数自动百分号编码（中文/空格文件名）
        let url = url::Url::parse_with_params(
            &format!("{base_url}/api/file"),
            &[("path", &file_path)],
        )
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("{base_url}/api/file?path={file_path}"));
        self.start_url(
            device_name, device_ip, device_port, url, file_name, file_path, total_size, dest,
            emitter,
        )
        .await
    }

    /// 以完整 URL 启动下载（file 版与 ZIP 打包版共用）。
    ///
    /// `total_size` 未知时传 0：单请求全量流，进度按已下载字节显示，
    /// 若响应带 `Content-Range` 则自动补全总大小。
    #[allow(clippy::too_many_arguments)]
    pub async fn start_url(
        &self,
        device_name: String,
        device_ip: String,
        device_port: u16,
        url: String,
        file_name: String,
        file_path: String,
        total_size: u64,
        dest: PathBuf,
        emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync>,
    ) -> String {
        // 目标文件已存在或已被其他任务占用时自动追加序号（`name (1).ext`），
        // 预占路径防止并发同名任务竞态（检查-创建非原子导致交错写同一文件）
        let dest = self.reserve_dest(dest).await;
        let id = uuid::Uuid::new_v4().to_string();
        let info = TransferInfo {
            id: id.clone(),
            device_name,
            device_ip,
            device_port,
            file_name,
            file_path,
            total_size,
            downloaded: 0,
            status: TransferStatus::Pending,
            speed_bps: 0,
            error: None,
            dest_path: dest.to_string_lossy().to_string(),
        };
        let task = Arc::new(TransferTask {
            info: Mutex::new(info),
            pause: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            notify: Notify::new(),
            speed_samples: Mutex::new(VecDeque::new()),
        });
        {
            let mut tasks = self.tasks.lock().await;
            tasks.push(task.clone());
            // 防内存无限增长：超过上限时清理终态任务（活跃任务全保留）
            if tasks.len() > MAX_FINISHED_TASKS {
                let mut kept = Vec::with_capacity(tasks.len());
                let mut kept_finished = 0usize;
                for t in tasks.drain(..) {
                    let status = t.info.lock().await.status;
                    let active = matches!(
                        status,
                        TransferStatus::Pending
                            | TransferStatus::Downloading
                            | TransferStatus::Paused
                    );
                    if active || kept_finished < MAX_FINISHED_TASKS {
                        if !active {
                            kept_finished += 1;
                        }
                        kept.push(t);
                    }
                }
                *tasks = kept;
            }
        }

        tauri::async_runtime::spawn(download_loop(
            self.sem.clone(),
            task,
            url,
            dest,
            emitter,
            self.dest_locks.clone(),
        ));
        id
    }

    /// 预占目标路径：已存在或已被占用时递增序号，返回可用路径并登记占用。
    /// 占用在任务终态时由 `download_loop` 释放。
    async fn reserve_dest(&self, dest: PathBuf) -> PathBuf {
        let mut locks = self.dest_locks.lock().await;
        let mut candidate = dest;
        let mut i = 1;
        loop {
            if !candidate.exists() && !locks.contains(&candidate) {
                locks.insert(candidate.clone());
                return candidate;
            }
            candidate = make_unique_name(&candidate, i);
            i += 1;
        }
    }

    /// 暂停任务：下载循环完成当前片后挂起。
    /// 打包下载（total_size = 0）不支持暂停（恢复会从头写导致数据损坏）。
    pub async fn pause(&self, id: &str) -> Result<(), String> {
        let task = self.find(id).await?;
        let total = task.info.lock().await.total_size;
        if total == 0 {
            return Err("打包下载不支持暂停".to_string());
        }
        task.pause.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// 恢复任务：从记录的偏移继续下载。
    pub async fn resume(&self, id: &str) -> Result<(), String> {
        let task = self.find(id).await?;
        task.pause.store(false, Ordering::SeqCst);
        task.notify.notify_one();
        Ok(())
    }

    /// 取消任务：停止下载并删除已写入的部分文件。
    pub async fn cancel(&self, id: &str) -> Result<(), String> {
        let task = self.find(id).await?;
        task.cancel.store(true, Ordering::SeqCst);
        task.notify.notify_waiters();
        Ok(())
    }

    /// 全部任务快照（含已完成/出错，前端自行过滤）。
    pub async fn snapshot(&self) -> Vec<TransferInfo> {
        let tasks = self.tasks.lock().await;
        let mut out = Vec::with_capacity(tasks.len());
        for t in tasks.iter() {
            out.push(t.info.lock().await.clone());
        }
        out
    }

    async fn find(&self, id: &str) -> Result<Arc<TransferTask>, String> {
        let tasks = self.tasks.lock().await;
        for t in tasks.iter() {
            if t.info.lock().await.id == id {
                return Ok(t.clone());
            }
        }
        Err(format!("任务不存在: {id}"))
    }
}

/// 目标文件已存在时自动追加序号（`name (i).ext`），在既有候选基础上继续递增。
fn make_unique_name(dest: &PathBuf, i: usize) -> PathBuf {
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = dest
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    let parent = dest
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    parent.join(format!("{stem} ({i}){ext}"))
}

/// 下载主循环：按 2MB 分片顺序拉取并写入目标文件。
///
/// 外层包一层「路径锁释放」：无论任务以何种状态结束（完成/取消/出错），
/// 都会移除 `dest_locks` 中的预占路径，保证并发同名任务的路径不泄漏。
async fn download_loop(
    sem: Arc<tokio::sync::Semaphore>,
    task: Arc<TransferTask>,
    url: String,
    dest: PathBuf,
    emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync>,
    dest_locks: Arc<Mutex<HashSet<PathBuf>>>,
) {
    download_inner(sem, task, url, dest.clone(), emitter).await;
    dest_locks.lock().await.remove(&dest);
}

/// 下载主循环内部实现（不含路径锁释放）。
async fn download_inner(
    sem: Arc<tokio::sync::Semaphore>,
    task: Arc<TransferTask>,
    url: String,
    dest: PathBuf,
    emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync>,
) {
    // 并发限流：排队任务保持 Pending，拿到 permit 才开始下载
    let _permit = match sem.acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            set_status(
                &task,
                TransferStatus::Error,
                Some("下载队列已关闭".to_string()),
            )
            .await;
            emit(&emitter, &task).await;
            return;
        }
    };

    if set_status(&task, TransferStatus::Downloading, None).await {
        emit(&emitter, &task).await;
    }

    let mut file = match tokio::fs::File::create(&dest).await {
        Ok(f) => f,
        Err(e) => {
            set_status(&task, TransferStatus::Error, Some(format!("创建文件失败: {e}"))).await;
            emit(&emitter, &task).await;
            return;
        }
    };

    // 网络超时：连接 5s；reqwest 总超时 3600s 仅为极端悬挂兜底（防永久挂起），
    // 正常卡死由下方流读取的 30s 空闲超时检出 —— 大体积 ZIP 打包下载（数 GB）
    // 只要持续有数据就不会被总超时切断。
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(3600))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - EMIT_INTERVAL;

    loop {
        // 取消检查（在任何等待点之前）
        if task.cancel.load(Ordering::SeqCst) {
            set_status(&task, TransferStatus::Cancelled, None).await;
            let _ = tokio::fs::remove_file(&dest).await;
            emit(&emitter, &task).await;
            return;
        }
        // 暂停挂起
        while task.pause.load(Ordering::SeqCst) {
            if set_status(&task, TransferStatus::Paused, None).await {
                emit(&emitter, &task).await;
            }
            task.notify.notified().await;
            if task.cancel.load(Ordering::SeqCst) {
                set_status(&task, TransferStatus::Cancelled, None).await;
                let _ = tokio::fs::remove_file(&dest).await;
                emit(&emitter, &task).await;
                return;
            }
        }

        let total = task.info.lock().await.total_size;
        if total > 0 && downloaded >= total {
            break;
        }
        let start = downloaded;
        let end = if total > 0 {
            (start + CHUNK_SIZE - 1).min(total - 1)
        } else {
            start + CHUNK_SIZE - 1
        };

        // 未知大小时不发 Range（期待 200 全量流），已知大小时按 2MB 分片
        let resp = if total > 0 {
            client
                .get(&url)
                .header("Range", format!("bytes={start}-{end}"))
                .send()
                .await
        } else {
            client.get(&url).send().await
        };
        let resp = match resp {
            Ok(r) if r.status().is_success() => r, // 200 / 206
            Ok(r) => {
                set_status(
                    &task,
                    TransferStatus::Error,
                    Some(format!("远端返回 HTTP {}", r.status())),
                )
                .await;
                // 失败清理：删除已写入的部分文件，避免下载目录残留残缺文件
                let _ = tokio::fs::remove_file(&dest).await;
                emit(&emitter, &task).await;
                return;
            }
            Err(e) => {
                set_status(&task, TransferStatus::Error, Some(format!("请求失败: {e}"))).await;
                let _ = tokio::fs::remove_file(&dest).await;
                emit(&emitter, &task).await;
                return;
            }
        };

        // 未知大小时尝试从 Content-Range 补全总大小（进度条从未知变已知）
        if total == 0 {
            if let Some(cr) = resp.headers().get(reqwest::header::CONTENT_RANGE) {
                if let Ok(s) = cr.to_str() {
                    if let Some((_, total_s)) = s.rsplit_once('/') {
                        if let Ok(t) = total_s.trim().parse::<u64>() {
                            let mut info = task.info.lock().await;
                            info.total_size = t.max(info.total_size);
                        }
                    }
                }
            }
        }

        let mut stream = resp.bytes_stream();
        // 空闲超时：流读取 30s 无数据判超时（大包传输持续有数据不受影响；
        // 对端半死/网络中断时及时报错），配合上方 reqwest 总超时兜底
        loop {
            let bytes = match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(b))) => b,
                Ok(Some(Err(e))) => {
                    set_status(&task, TransferStatus::Error, Some(format!("网络错误: {e}"))).await;
                    let _ = tokio::fs::remove_file(&dest).await;
                    emit(&emitter, &task).await;
                    return;
                }
                Ok(None) => break, // EOF
                Err(_) => {
                    set_status(
                        &task,
                        TransferStatus::Error,
                        Some("网络空闲超时（30 秒无数据）".to_string()),
                    )
                    .await;
                    let _ = tokio::fs::remove_file(&dest).await;
                    emit(&emitter, &task).await;
                    return;
                }
            };
            if let Err(e) = file.write_all(&bytes).await {
                set_status(&task, TransferStatus::Error, Some(format!("写入失败: {e}"))).await;
                let _ = tokio::fs::remove_file(&dest).await;
                emit(&emitter, &task).await;
                return;
            }
            downloaded += bytes.len() as u64;
            // 滑动窗口速度：记录采样点并只保留最近 SPEED_WINDOW 内的增量。
            // 暂停期间不产生采样点，恢复后窗口自然滑出旧样本，速度不会被暂停时长拉低。
            {
                let mut samples = task.speed_samples.lock().await;
                samples.push_back((Instant::now(), downloaded));
                while let Some(&(t, _)) = samples.front() {
                    if t.elapsed() > SPEED_WINDOW {
                        samples.pop_front();
                    } else {
                        break;
                    }
                }
                let speed = if samples.len() >= 2 {
                    let (t0, b0) = *samples.front().unwrap();
                    let (t1, b1) = *samples.back().unwrap();
                    let dt = t1.duration_since(t0).as_secs_f64();
                    if dt > 0.0 {
                        ((b1 - b0) as f64 / dt) as u64
                    } else {
                        0
                    }
                } else {
                    0
                };
                let mut info = task.info.lock().await;
                info.downloaded = downloaded;
                info.speed_bps = speed;
            }
            if last_emit.elapsed() >= EMIT_INTERVAL {
                last_emit = Instant::now();
                emit(&emitter, &task).await;
            }
        }

        if total == 0 {
            // 未知大小：服务端已返回全量（200），流结束即视为完成
            break;
        }
    }

    if let Err(e) = file.flush().await {
        set_status(&task, TransferStatus::Error, Some(format!("写入失败: {e}"))).await;
        // 失败清理：删除残缺文件
        let _ = tokio::fs::remove_file(&dest).await;
    } else if set_status(&task, TransferStatus::Completed, None).await {
        emit(&emitter, &task).await;
    }
}

/// 更新状态；返回是否发生变化（供调用方决定是否 emit）。
async fn set_status(task: &Arc<TransferTask>, status: TransferStatus, error: Option<String>) -> bool {
    let mut info = task.info.lock().await;
    if info.status == status && info.error == error {
        return false;
    }
    info.status = status;
    info.error = error;
    true
}

/// 调用注入的 emitter 发射进度（负载为 TransferInfo 快照）。
async fn emit(emitter: &Arc<dyn Fn(&TransferInfo) + Send + Sync>, task: &Arc<TransferTask>) {
    let info = task.info.lock().await;
    emitter(&info);
}
