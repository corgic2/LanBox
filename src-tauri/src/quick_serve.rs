//! HTTP 快传：临时把文件分享给浏览器，对方**零安装**（浏览器打开链接即下载）。
//!
//! - 随机端口启动轻量文件服务，只暴露本次添加的文件，不暴露目录结构
//! - 首页为简单 HTML 文件列表，点击即下载（`Content-Disposition: attachment`）
//! - 同一时间只运行一个快传服务（新启动会替换旧的）
//!
//! 典型场景：临时给不装 LanBox 的同事传文件，把链接发过去即可。

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use tokio::io::AsyncSeekExt;
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio_util::io::ReaderStream;

use crate::net::local_ipv4_addrs;

/// 一个快传文件条目：本地文件或远端代理 URL（二选一）。
#[derive(Debug, Clone)]
struct FileEntry {
    /// 下载链接中使用的文件名
    name: String,
    /// 本地磁盘路径（本机快传）
    local: Option<PathBuf>,
    /// 远端文件 URL（代理转发：快传服务实时从远端拉取）
    remote: Option<String>,
}

/// 快传服务共享状态：文件列表 + 访问 token。
#[derive(Debug, Clone)]
struct QuickServeState {
    entries: Vec<FileEntry>,
    /// 随机 token：链接中携带，防局域网内未授权访问
    token: String,
}

/// 前端传入的快传文件描述。
#[derive(Debug, Clone)]
pub struct QuickServeFile {
    pub name: String,
    pub local: Option<PathBuf>,
    pub remote: Option<String>,
}

/// 运行中的快传服务句柄。
struct QuickServeHandle {
    stop_tx: watch::Sender<bool>,
    task: tauri::async_runtime::JoinHandle<()>,
}

impl QuickServeHandle {
    fn stop(&mut self) {
        let _ = self.stop_tx.send(true);
        // 无 runtime context（IPC 线程）时等待退出，释放端口
        if tokio::runtime::Handle::try_current().is_err() {
            let task = &mut self.task;
            let _ = tauri::async_runtime::block_on(tokio::time::timeout(
                std::time::Duration::from_secs(2),
                async move { task.await },
            ));
        }
    }
}

/// 快传管理器：同一时间一个服务实例。
#[derive(Default)]
pub struct QuickServeManager {
    server: Mutex<Option<QuickServeHandle>>,
}

/// 暴露给前端的快传信息。
#[derive(Debug, serde::Serialize)]
pub struct QuickServeInfo {
    pub port: u16,
    pub url: String,
    /// 访问 token（链接中携带，用于校验）
    pub token: String,
}

impl QuickServeManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 启动快传服务（替换已有实例），返回访问链接。
    pub async fn start(&self, files: Vec<QuickServeFile>) -> Result<QuickServeInfo, String> {
        if files.is_empty() {
            return Err("未指定要分享的文件".to_string());
        }
        for f in &files {
            if f.local.is_none() && f.remote.is_none() {
                return Err(format!("文件「{}」缺少来源", f.name));
            }
        }
        // 停止旧实例
        let mut guard = self.server.lock().await;
        if let Some(mut old) = guard.take() {
            old.stop();
        }

        // 随机端口：先绑 0 由系统分配，再取出实际端口
        let std_listener =
            std::net::TcpListener::bind(("0.0.0.0", 0)).map_err(|e| e.to_string())?;
        let port = std_listener.local_addr().map_err(|e| e.to_string())?.port();
        std_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let listener = if tokio::runtime::Handle::try_current().is_ok() {
            TcpListener::from_std(std_listener).map_err(|e| e.to_string())?
        } else {
            tauri::async_runtime::block_on(async move { TcpListener::from_std(std_listener) })
                .map_err(|e| e.to_string())?
        };

        let entries: Vec<FileEntry> = files
            .into_iter()
            .map(|f| FileEntry {
                name: f.name,
                local: f.local,
                remote: f.remote,
            })
            .collect();
        // 随机访问 token：未授权者无法猜出链接
        let token = uuid::Uuid::new_v4().simple().to_string();
        let state = Arc::new(QuickServeState { entries, token: token.clone() });
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tauri::async_runtime::spawn(serve(listener, state, stop_rx));

        // 访问链接用第一个非回环 IP；链接带 token
        let ip = local_ipv4_addrs()
            .into_iter()
            .next()
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let url = format!("http://{ip}:{port}/q/{token}/");
        *guard = Some(QuickServeHandle { stop_tx, task });
        Ok(QuickServeInfo { port, url, token })
    }

    /// 停止快传服务。
    pub async fn stop(&self) {
        let mut guard = self.server.lock().await;
        if let Some(mut h) = guard.take() {
            h.stop();
        }
    }
}

async fn serve(
    listener: TcpListener,
    state: Arc<QuickServeState>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let app = Router::new()
        .route("/q/{token}", get(index_handler))
        .route("/q/{token}/", get(index_handler))
        .route("/q/{token}/f/{name}", get(file_handler))
        .with_state(state);
    let shutdown = async move {
        let _ = stop_rx.changed().await;
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        eprintln!("[quick-serve] 服务退出: {e}");
    }
}

/// 校验访问 token：不匹配视为不存在（404），不泄露服务信息。
fn check_token(state: &QuickServeState, token: &str) -> bool {
    state.token == token
}

/// 首页：文件列表（文件名做 URL 编码 + HTML 转义防注入）。
async fn index_handler(
    Path(token): Path<String>,
    State(state): State<Arc<QuickServeState>>,
) -> Result<impl IntoResponse, StatusCode> {
    if !check_token(&state, &token) {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut html = String::from(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
         <title>LanBox 快传</title>\
         <style>body{font-family:system-ui;max-width:640px;margin:40px auto;padding:0 16px;color:#222}\
         a{color:#1a6bff;text-decoration:none;font-size:16px}li{margin:10px 0}small{color:#888}</style>\
         </head><body><h2>LanBox 快传</h2><p>点击文件开始下载：</p><ul>",
    );
    for e in state.entries.iter() {
        let encoded = url_encode(&e.name);
        let safe = escape_html(&e.name);
        html.push_str(&format!(
            "<li><a href=\"/q/{}/f/{}\">{}</a></li>",
            state.token, encoded, safe
        ));
    }
    html.push_str("</ul><small>此页面由 LanBox 临时提供，停止快传后链接失效。</small></body></html>");
    Ok(Html(html))
}

async fn file_handler(
    Path((token, name)): Path<(String, String)>,
    State(state): State<Arc<QuickServeState>>,
) -> Result<Response, StatusCode> {
    if !check_token(&state, &token) {
        return Err(StatusCode::NOT_FOUND);
    }
    let entry = state
        .entries
        .iter()
        .find(|e| e.name == name)
        .ok_or(StatusCode::NOT_FOUND)?;

    // 远端代理：实时从远端设备拉取并转发（不落盘）
    if let Some(remote_url) = &entry.remote {
        // 带超时（连接 5s / 整体 600s），避免对端半死时快传连接永久挂起
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let resp = client
            .get(remote_url)
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if !resp.status().is_success() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let len = resp.content_length().unwrap_or(0);
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", escape_html(&entry.name)),
            );
        if len > 0 {
            builder = builder.header(header::CONTENT_LENGTH, len);
        }
        return builder
            .body(Body::from_stream(resp.bytes_stream()))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }

    // 本地文件
    let local_path = entry.local.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let meta = tokio::fs::metadata(local_path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mut file = tokio::fs::File::open(local_path)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    file.seek(std::io::SeekFrom::Start(0))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let body = Body::from_stream(ReaderStream::new(file));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, meta.len())
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", escape_html(&entry.name)),
        )
        .body(body)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// 简单 HTML 转义（文件名可能含特殊字符）。
fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// URL 编码（文件名嵌入链接路径段）。
fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
