//! LanDrop HTTP 文件服务（PRD 模块 2）。
//!
//! 路由：
//! - `GET /api/tree?path=` 返回文件树 JSON（懒加载一层）
//! - `GET /api/file?path=` 下载文件，支持 `Range` 请求头（断点续传基础）
//! - `GET /api/stats` 返回传输统计
//!
//! 安全：`sanitize` 阻止 `../` 越界与绝对路径，只暴露共享根目录。
//! 并发：单文件单请求流式输出，不整文件载入内存。

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use axum::body::Body;
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::Router;
use futures_lite::io::AsyncWriteExt;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{watch, RwLock};
use tokio_util::io::ReaderStream;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::log_viewer::{self, LogCache, LogLine, LogOpenInfo, LogSearchResult};
use crate::tools::landrop::file_tree;

/// LanDrop 服务默认端口；被占用时自动 +1（最多尝试 20 次）。
pub const DEFAULT_PORT: u16 = 8765;

/// 一个共享根目录（支持多目录共享）。
#[derive(Debug, Clone)]
pub struct SharedRoot {
    /// 根名（路径参数首段，如 `path=docs/a.txt` 中的 `docs`），用于多根区分
    pub name: String,
    /// 磁盘绝对路径
    pub path: PathBuf,
}

/// 传输统计（供 `/api/stats` 与前端状态展示）。
#[derive(Debug, Default)]
pub struct Stats {
    pub total_downloads: AtomicU64,
    pub total_bytes_served: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            total_downloads: self.total_downloads.load(Ordering::Relaxed),
            total_bytes_served: self.total_bytes_served.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StatsSnapshot {
    pub total_downloads: u64,
    pub total_bytes_served: u64,
}

/// 运行中的服务器句柄。
pub struct ServerHandle {
    pub port: u16,
    stop_tx: watch::Sender<bool>,
    // tauri::async_runtime::spawn 返回其自有 JoinHandle（内部封装 tokio）
    task: tauri::async_runtime::JoinHandle<()>,
}

impl ServerHandle {
    /// 请求优雅停机，并等待服务退出（最多 2 秒），使端口尽快释放，
    /// 避免紧接着 `start()` 时端口被旧实例占用导致端口漂移。
    /// 请求优雅停机并等待服务退出（最多 2 秒），使端口尽快释放。
    /// 必须在 async 上下文调用（命令已为 async；不再使用 block_on 避免嵌套 runtime panic）。
    pub async fn stop(&mut self) {
        let _ = self.stop_tx.send(true);
        let task = &mut self.task;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            async move { task.await },
        )
        .await;
    }
}

/// 启动 LanDrop HTTP 服务：同步绑定端口（std API），异步运行 axum 服务。
///
/// 返回 `(实际端口, 服务器句柄)`。可在任意线程调用：
/// - 已有 tokio runtime context（async 上下文、测试）：直接转换，无需 block_on
/// - 无 runtime context（Tauri 同步 Command 的 IPC 线程）：用 tauri 全局 runtime 包装
/// 便捷入口：以一次性 roots 列表启动（内部创建私有 RwLock）。
///
/// 生产路径使用 [`start_shared`]（共享 roots 支持热更新）；此入口主要供测试使用。
#[cfg_attr(not(test), allow(dead_code))]
pub fn start(
    roots: Vec<SharedRoot>,
    base_port: u16,
    stats: Arc<Stats>,
) -> Result<(u16, ServerHandle)> {
    start_shared(Arc::new(RwLock::new(roots)), base_port, stats)
}

/// 以共享的 roots 列表启动服务（LanDrop 工具使用）。
///
/// 与 `start` 的区别：roots 通过 `Arc<RwLock<_>>` 与外部（`LandropTool`）共享，
/// 服务运行期间对共享目录的增删无需重启即可生效。
pub fn start_shared(
    roots: Arc<RwLock<Vec<SharedRoot>>>,
    base_port: u16,
    stats: Arc<Stats>,
) -> Result<(u16, ServerHandle)> {
    let (std_listener, port) = bind_available(base_port)?;
    std_listener.set_nonblocking(true)?;
    // `TcpListener::from_std` 内部调用 Handle::current()，需要 runtime context
    let listener = if tokio::runtime::Handle::try_current().is_ok() {
        TcpListener::from_std(std_listener)?
    } else {
        tauri::async_runtime::block_on(async move { TcpListener::from_std(std_listener) })?
    };
    let (stop_tx, stop_rx) = watch::channel(false);
    let task = tauri::async_runtime::spawn(serve(listener, roots, stats, stop_rx));
    Ok((port, ServerHandle { port, stop_tx, task }))
}

/// 同步绑定可用端口：从 `base_port` 起依次尝试，最多 20 个。
fn bind_available(base_port: u16) -> Result<(std::net::TcpListener, u16)> {
    for port in base_port..base_port + 20 {
        match std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
            Ok(l) => {
                // 实际端口以 local_addr 为准（base_port=0 时由系统分配）
                let actual = l.local_addr()?.port();
                return Ok((l, actual));
            }
            Err(_) => continue,
        }
    }
    Err(anyhow!(
        "端口 {}..{} 均被占用，请释放端口或修改配置",
        base_port,
        base_port + 19
    ))
}

/// 异步服务主体：构造 axum Router 并监听，支持优雅停机。
async fn serve(
    listener: TcpListener,
    roots: Arc<RwLock<Vec<SharedRoot>>>,
    stats: Arc<Stats>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let state = AppCtx {
        roots,
        stats,
        logs: Arc::new(LogCache::new(16)),
    };
    // CORS 白名单：只放行 Tauri WebView 与开发页，阻止任意网页的 JS
    // 跨源读取局域网共享文件（浏览器代打攻击面）。
    // Windows WebView2 的 origin 是 http://tauri.localhost；macOS/Linux
    // WebKit 是 tauri://localhost；http://localhost:5173 供 vite dev 调试。
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(vec![
            HeaderValue::from_static("http://tauri.localhost"),
            HeaderValue::from_static("tauri://localhost"),
            HeaderValue::from_static("http://localhost:5173"),
        ]))
        .allow_methods([Method::GET])
        .allow_headers([header::RANGE, header::CONTENT_TYPE, header::ACCEPT]);
    let app = Router::new()
        .route("/api/tree", get(tree_handler))
        .route("/api/file", get(file_handler))
        .route("/api/zip", get(zip_handler))
        .route("/api/stats", get(stats_handler))
        .route("/api/log/open", get(log_open_handler))
        .route("/api/log/read", get(log_read_handler))
        .route("/api/log/search", get(log_search_handler))
        .with_state(state)
        .layer(cors);
    let shutdown = async move {
        let _ = stop_rx.changed().await;
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        eprintln!("[landrop] HTTP 服务异常退出: {e}");
    }
}

/// 共享请求上下文。
///
/// `roots` 为共享读写锁：服务运行期间添加/移除共享目录即时生效（无需重启服务）。
#[derive(Clone)]
struct AppCtx {
    roots: Arc<RwLock<Vec<SharedRoot>>>,
    stats: Arc<Stats>,
    /// 日志行索引缓存
    logs: Arc<LogCache>,
}

/// 将 LanDrop 路径解析为磁盘绝对路径（多根 + 安全校验）。
///
/// roots 是共享 RwLock，必须异步读锁（handler 运行在 tokio 线程，禁止 blocking_*）。
async fn resolve_path(ctx: &AppCtx, rel: &str) -> Result<PathBuf, AppError> {
    let (root_name, rest) = split_root(rel);
    let root_path = {
        let roots = ctx.roots.read().await;
        roots
            .iter()
            .find(|r| r.name == root_name)
            .ok_or_else(|| AppError::not_found("共享目录不存在"))?
            .path
            .clone()
    };
    sanitize(&root_path, rest)
}

/// 路径参数首段解析：`docs/a.txt` → (`docs`, `a.txt`)；`docs` → (`docs`, `""`)。
pub(crate) fn split_root(rel: &str) -> (&str, &str) {
    match rel.split_once('/') {
        Some((r, rest)) => (r, rest),
        None => (rel, ""),
    }
}

fn find_root<'a>(roots: &'a [SharedRoot], name: &str) -> Option<&'a SharedRoot> {
    roots.iter().find(|r| r.name == name)
}

// ---------------------------------------------------------------------------
// 路由处理器
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TreeQuery {
    path: Option<String>,
}

async fn tree_handler(
    State(ctx): State<AppCtx>,
    Query(q): Query<TreeQuery>,
) -> Result<Json<Vec<file_tree::FileNode>>, AppError> {
    let rel = q.path.unwrap_or_default();

    // 空路径 = 根列表层：每个共享根展示为一个目录节点（多目录区分入口）
    if rel.is_empty() {
        let roots = ctx.roots.read().await;
        let nodes: Vec<file_tree::FileNode> = roots
            .iter()
            .map(|r| file_tree::FileNode {
                name: r.name.clone(),
                path: r.name.clone(),
                size: 0,
                is_dir: true,
                modified: 0,
            })
            .collect();
        return Ok(Json(nodes));
    }

    let dir = resolve_path(&ctx, &rel).await?;
    // rel 完整传递（含根前缀），子节点路径自动带上根名
    let nodes = file_tree::scan_dir(&dir, &rel).map_err(AppError::io)?;
    Ok(Json(nodes))
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    path: String,
}

async fn file_handler(
    State(ctx): State<AppCtx>,
    Query(q): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let path = resolve_path(&ctx, &q.path).await?;
    let meta = tokio::fs::metadata(&path).await.map_err(AppError::io)?;
    if !meta.is_file() {
        return Err(AppError::not_found("目标不是文件"));
    }
    let size = meta.len();

    // 空文件：直接返回 200 空 body
    if size == 0 {
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .map_err(|e| AppError::internal(e.to_string()));
    }

    let (status, (start, end)) = match parse_range(headers.get(header::RANGE), size)? {
        Some((s, e)) => (StatusCode::PARTIAL_CONTENT, (s, e)),
        None => (StatusCode::OK, (0, size - 1)),
    };

    let mut file = tokio::fs::File::open(&path).await.map_err(AppError::io)?;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(AppError::io)?;
    let limited = file.take(end - start + 1);

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, end - start + 1);
    if status == StatusCode::PARTIAL_CONTENT {
        builder =
            builder.header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, size));
    }

    // 传输统计
    ctx.stats.total_downloads.fetch_add(1, Ordering::Relaxed);
    ctx.stats
        .total_bytes_served
        .fetch_add(end - start + 1, Ordering::Relaxed);

    let body = Body::from_stream(ReaderStream::new(limited));
    builder.body(body).map_err(|e| AppError::internal(e.to_string()))
}

async fn stats_handler(State(ctx): State<AppCtx>) -> Json<StatsSnapshot> {
    Json(ctx.stats.snapshot())
}

// ---------------------------------------------------------------------------
// 日志查看（行索引 + 分页 + 正/逆搜索）
// ---------------------------------------------------------------------------

/// 打开日志时返回的尾部行数
const LOG_TAIL_LINES: u64 = 500;

#[derive(Debug, Deserialize)]
struct LogPathQuery {
    path: String,
}

#[derive(Debug, Deserialize)]
struct LogReadQuery {
    path: String,
    offset: u64,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct LogSearchQuery {
    path: String,
    query: String,
    from_line: u64,
    /// `forward`（默认）或 `backward`
    direction: Option<String>,
    limit: Option<usize>,
}

/// 解析路径并返回日志行索引（自动构建/缓存）。
async fn get_log_index(ctx: &AppCtx, rel: &str) -> Result<Arc<log_viewer::LineIndex>, AppError> {
    let path = resolve_path(ctx, rel).await?;
    let meta = tokio::fs::metadata(&path).await.map_err(AppError::io)?;
    if !meta.is_file() {
        return Err(AppError::not_found("目标不是文件"));
    }
    ctx.logs.get(&path).await.map_err(AppError::io)
}

/// 打开日志：返回总行数/大小 + 尾部行（先看最新）。
async fn log_open_handler(
    State(ctx): State<AppCtx>,
    Query(q): Query<LogPathQuery>,
) -> Result<Json<LogOpenInfo>, AppError> {
    let idx = get_log_index(&ctx, &q.path).await?;
    let tail_start = idx.total_lines.saturating_sub(LOG_TAIL_LINES);
    let tail = idx
        .read_range(tail_start, LOG_TAIL_LINES as usize)
        .map_err(AppError::io)?;
    Ok(Json(LogOpenInfo {
        total_lines: idx.total_lines,
        total_size: idx.total_size,
        tail,
        tail_start_line: tail_start,
    }))
}

/// 分页读取：按行号取片段。
async fn log_read_handler(
    State(ctx): State<AppCtx>,
    Query(q): Query<LogReadQuery>,
) -> Result<Json<Vec<LogLine>>, AppError> {
    let idx = get_log_index(&ctx, &q.path).await?;
    let limit = q.limit.unwrap_or(500).clamp(1, 1000);
    let lines = idx.read_range(q.offset, limit).map_err(AppError::io)?;
    Ok(Json(lines))
}

/// 正/逆向搜索关键字（大小写不敏感），返回命中行。
async fn log_search_handler(
    State(ctx): State<AppCtx>,
    Query(q): Query<LogSearchQuery>,
) -> Result<Json<LogSearchResult>, AppError> {
    if q.query.trim().is_empty() {
        return Err(AppError::bad_request("搜索关键字不能为空"));
    }
    let idx = get_log_index(&ctx, &q.path).await?;
    let forward = q.direction.as_deref() != Some("backward");
    let limit = q.limit.unwrap_or(200).clamp(1, 500);
    // 全文件扫描移到阻塞线程池，避免占住 tokio runtime 线程
    let idx2 = idx.clone();
    let query = q.query.clone();
    let res = tokio::task::spawn_blocking(move || {
        log_viewer::search(&idx2, q.from_line, forward, &query, limit)
    })
    .await
    .map_err(|e| AppError::internal(format!("搜索任务失败: {e}")))?
    .map_err(AppError::io)?;
    Ok(Json(res))
}

// ---------------------------------------------------------------------------
// ZIP 流式打包（多文件批量下载）
// ---------------------------------------------------------------------------

/// 将多个路径打包为 ZIP 流式输出（不落地服务端磁盘）。
///
/// 实现：`tokio::io::duplex` 管道 —— async_zip 向 write 端写入，
/// axum body 从 read 端读取；duplex 缓冲提供背压，大文件也不会
/// 一次性载入内存。
async fn zip_handler(
    State(ctx): State<AppCtx>,
    RawQuery(raw): RawQuery,
) -> Result<Response, AppError> {
    // serde_urlencoded 对重复 key/数组语法支持不一致，这里手动解析，
    // 兼容 `paths=a&paths=b` 与 `paths[]=a&paths[]=b` 两种写法
    let raw = raw.unwrap_or_default();
    let mut rel_paths: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        if k == "paths" || k == "paths[]" {
            rel_paths.push(v.into_owned());
        }
    }
    if rel_paths.is_empty() {
        return Err(AppError::bad_request("未指定打包路径"));
    }
    // 快照 roots（克隆）后释放读锁；目录递归扫描移到阻塞线程池（大目录可达数十万文件）
    let roots = ctx.roots.read().await.clone();
    let paths = rel_paths.clone();
    let entries = tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
        collect_zip_entries(&roots, &refs)
    })
    .await
    .map_err(|e| AppError::internal(format!("打包目录扫描失败: {e}")))??;

    // 缓冲加大到 512KB：减少背压唤醒频率，提升大包吞吐
    let (reader, writer) = tokio::io::duplex(512 * 1024);
    // 与 handler 同 runtime 执行（生产=tauri 的 tokio；测试=tokio::test）
    // 流式写入（write_entry_stream + 分块循环）：单文件不整读入内存，
    // 避免大文件（GB 级）打包时 OOM 导致后台 task panic、流被截断
    // （客户端会报 error decoding response body）。内存占用与文件大小无关。
    tokio::spawn(async move {
        let mut zw = ZipFileWriter::with_tokio(writer);
        'file: for (name, path) in entries {
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("[landrop] 打开 {} 失败: {e}", path.display());
                    continue;
                }
            };
            let builder =
                ZipEntryBuilder::new(name.replace('\\', "/").into(), Compression::Deflate);
            let mut entry_writer = match zw.write_entry_stream(builder).await {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("[landrop] zip 条目创建失败: {e}");
                    return;
                }
            };
            // 分块边读边压缩边写入（背压由 duplex 缓冲提供），内存占用与文件大小无关。
            // EntryStreamWriter 实现的是 futures-lite 的 AsyncWrite，故读用 tokio、写用 futures-lite。
            let mut buf = vec![0u8; 512 * 1024];
            loop {
                let n = match file.read(&mut buf).await {
                    Ok(0) => break, // EOF
                    Ok(n) => n,
                    Err(e) => {
                        eprintln!("[landrop] 读取 {} 失败: {e}", path.display());
                        // 条目内容不完整：仍 close 使 zip 结构完整（仅该文件损坏），
                        // 跳过该条目继续打包其余文件，而非放弃整个 zip
                        if let Err(e2) = entry_writer.close().await {
                            eprintln!("[landrop] zip 条目关闭失败: {e2}");
                            return;
                        }
                        continue 'file;
                    }
                };
                if let Err(e) = entry_writer.write_all(&buf[..n]).await {
                    eprintln!("[landrop] zip 流写入 {} 失败: {e}", path.display());
                    return;
                }
            }
            if let Err(e) = entry_writer.close().await {
                eprintln!("[landrop] zip 条目关闭失败: {e}");
                return;
            }
        }
        if let Err(e) = zw.close().await {
            eprintln!("[landrop] zip 关闭失败: {e}");
        }
    });

    // 读端 chunk 与写端缓冲对齐（512KB），减少不必要的读唤醒
    let stream = ReaderStream::with_capacity(reader, 512 * 1024);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"lanbox-pack.zip\"",
        )
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::internal(e.to_string()))
}

/// 收集待打包条目：每个路径先按根名解析，目录递归展开为文件列表。
/// 返回 `(zip 内相对路径（含根前缀）, 磁盘绝对路径)`。
fn collect_zip_entries(
    roots: &[SharedRoot],
    rel_paths: &[&str],
) -> Result<Vec<(String, PathBuf)>, AppError> {
    let mut entries = Vec::new();
    for rel in rel_paths {
        let (root_name, rest) = split_root(rel);
        let root = find_root(roots, root_name)
            .ok_or_else(|| AppError::not_found("共享目录不存在"))?;
        let path = sanitize(&root.path, rest)?;
        if path.is_dir() {
            collect_dir_entries(&path, rel, &mut entries)?;
        } else if path.is_file() {
            entries.push((rel.trim_start_matches('/').to_string(), path));
        }
    }
    Ok(entries)
}

fn collect_dir_entries(
    dir: &Path,
    rel: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), AppError> {
    for entry in fs::read_dir(dir).map_err(AppError::io)? {
        let entry = entry.map_err(AppError::io)?;
        let name = entry.file_name().to_string_lossy().to_string();
        let child_rel = format!("{}/{}", rel.trim_end_matches('/'), name);
        let path = entry.path();
        if path.is_dir() {
            // 目录条目（zip 内以 / 结尾的空条目），保留空目录结构
            out.push((format!("{}/", child_rel), path.clone()));
            collect_dir_entries(&path, &child_rel, out)?;
        } else if path.is_file() {
            out.push((child_rel, path));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 路径安全与 Range 解析
// ---------------------------------------------------------------------------

/// 将相对路径安全地解析到共享根目录之下。
///
/// 规则：
/// - 空路径表示根目录本身
/// - 拒绝任何 `..` 段（403）、绝对路径与盘符（403）
/// - 解析后以 `canonicalize` 二次校验，防止符号链接/别名越界
pub(crate) fn sanitize(root: &Path, rel: &str) -> Result<PathBuf, AppError> {
    if rel.is_empty() {
        return Ok(root.to_path_buf());
    }
    let rel = rel.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if Path::new(rel).is_absolute() {
        return Err(AppError::forbidden("不允许绝对路径"));
    }
    let mut parts = Vec::new();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(AppError::forbidden("路径越界：不允许 ..")),
            p => {
                if p.contains(':') {
                    return Err(AppError::forbidden("不允许盘符路径"));
                }
                parts.push(p);
            }
        }
    }
    let mut path = root.to_path_buf();
    for p in parts {
        path.push(p);
    }
    // 二次校验：canonicalize 后必须位于 canonical 根目录之下
    let canonical_root = fs::canonicalize(root).map_err(AppError::io)?;
    let canonical = fs::canonicalize(&path).map_err(AppError::io)?;
    if !canonical.starts_with(&canonical_root) {
        return Err(AppError::forbidden("路径越界"));
    }
    Ok(path)
}

/// 解析 `Range: bytes=start-end` 请求头（仅支持单段）。
/// 返回 `(start, end_inclusive)`；无 Range 头时返回 `None`（整文件）。
fn parse_range(
    value: Option<&HeaderValue>,
    size: u64,
) -> Result<Option<(u64, u64)>, AppError> {
    let Some(v) = value else {
        return Ok(None);
    };
    let raw = v
        .to_str()
        .map_err(|_| AppError::bad_request("无效 Range 头"))?;
    let spec = raw.trim();
    if spec.is_empty() {
        return Ok(None);
    }
    let body = spec
        .strip_prefix("bytes=")
        .ok_or_else(|| AppError::bad_request("仅支持 bytes 单位"))?;
    if body.contains(',') {
        return Err(AppError::bad_request("暂不支持多段 Range"));
    }
    let (start_s, end_s) = body
        .split_once('-')
        .ok_or_else(|| AppError::bad_request("Range 格式错误"))?;
    if start_s.is_empty() {
        // 后缀形式：bytes=-500 表示最后 500 字节。
        // 注：RFC 7233 对 bytes=-0 建议返回 416；此处按整文件返回 200，
        // 行为无害且实现简单（对端通常不会发送 -0）。
        let n: u64 = end_s
            .parse()
            .map_err(|_| AppError::bad_request("Range 数字无效"))?;
        if n == 0 {
            return Ok(None);
        }
        let start = size.saturating_sub(n);
        return Ok(Some((start, size - 1)));
    }
    let start: u64 = start_s
        .parse()
        .map_err(|_| AppError::bad_request("Range 数字无效"))?;
    if start >= size {
        return Err(AppError::RangeNotSatisfiable);
    }
    let end = if end_s.is_empty() {
        size - 1
    } else {
        end_s.parse::<u64>()
            .map_err(|_| AppError::bad_request("Range 数字无效"))?
            .min(size - 1)
    };
    if end < start {
        return Err(AppError::bad_request("Range 区间无效"));
    }
    Ok(Some((start, end)))
}

// ---------------------------------------------------------------------------
// 统一错误类型
// ---------------------------------------------------------------------------

/// 统一错误类型：转换为 HTTP 状态码 + JSON 错误信息。
#[derive(Debug)]
pub enum AppError {
    Io(std::io::Error),
    Forbidden(String),
    NotFound(String),
    BadRequest(String),
    /// Range 起始超出文件大小（RFC 7233 → 416）
    RangeNotSatisfiable,
    Internal(String),
}

impl AppError {
    fn io(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound("文件不存在".to_string()),
            std::io::ErrorKind::PermissionDenied => Self::Forbidden("无权限访问".to_string()),
            _ => Self::Io(e),
        }
    }
    fn forbidden(msg: &str) -> Self {
        Self::Forbidden(msg.to_string())
    }
    fn not_found(msg: &str) -> Self {
        Self::NotFound(msg.to_string())
    }
    fn bad_request(msg: &str) -> Self {
        Self::BadRequest(msg.to_string())
    }
    fn internal(msg: String) -> Self {
        Self::Internal(msg)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::Io(e) => format!("IO 错误: {e}"),
            Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::BadRequest(m)
            | Self::Internal(m) => m.clone(),
            Self::RangeNotSatisfiable => "Range 超出文件大小".to_string(),
        };
        write!(f, "{msg}")
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            Self::Io(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("IO 错误: {e}")),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m),
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            Self::RangeNotSatisfiable => {
                // RFC 7233：416 + Content-Range: bytes */size
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, "bytes */".to_string())],
                    Json(serde_json::json!({ "error": "Range 超出文件大小" })),
                )
                    .into_response();
            }
            Self::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        (status, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hv(s: &'static str) -> HeaderValue {
        HeaderValue::from_static(s)
    }

    #[test]
    fn range_full_file_without_header() {
        assert!(parse_range(None, 100).unwrap().is_none());
    }

    #[test]
    fn range_partial() {
        assert_eq!(parse_range(Some(&hv("bytes=0-2097151")), 10_485_760).unwrap(), Some((0, 2097151)));
        assert_eq!(parse_range(Some(&hv("bytes=100-")), 1000).unwrap(), Some((100, 999)));
        assert_eq!(parse_range(Some(&hv("bytes=-500")), 1000).unwrap(), Some((500, 999)));
    }

    #[test]
    fn range_invalid_rejected() {
        assert!(parse_range(Some(&hv("bytes=5000-6000")), 100).is_err()); // 起始越界
        assert!(parse_range(Some(&hv("items=0-1")), 100).is_err()); // 非 bytes 单位
        assert!(parse_range(Some(&hv("bytes=10-5")), 100).is_err()); // 区间无效
        assert!(parse_range(Some(&hv("bytes=0-1,3-4")), 100).is_err()); // 多段
    }

    #[test]
    fn sanitize_rejects_traversal() {
        // 用临时目录，保证在 Windows/macOS/Linux 上 canonicalize 行为一致
        let dir = std::env::temp_dir().join(format!("lanbox-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs").join("report.pdf"), b"x").unwrap();
        let root = dir.as_path();

        assert!(sanitize(root, "../etc/passwd").is_err());
        assert!(sanitize(root, "a/../../b").is_err());
        assert!(sanitize(root, "/etc/passwd").is_err()); // 绝对路径：解析后不存在/越界
        assert!(sanitize(root, "C:\\Windows\\x").is_err()); // 盘符拒绝
        assert!(sanitize(root, "docs/report.pdf").is_ok());
        assert_eq!(sanitize(root, "").unwrap(), root.to_path_buf());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
