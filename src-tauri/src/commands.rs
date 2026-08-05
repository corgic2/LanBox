//! Tauri Command：前端通过 `invoke` 调用的后端接口。
//!
//! 注意：**async Command 运行在 tokio runtime 线程上，禁止在其中使用
//! blocking_*（`blocking_read`/`blocking_write`/`blocking_lock`），否则会 panic**。
//! 同步 Command 运行在 IPC 线程（无 runtime context），可安全使用 blocking_*。

use std::path::PathBuf;
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, State};

use crate::discovery::peer_manager::PeerInfo;
use crate::quick_serve::{QuickServeFile, QuickServeInfo};
use crate::tools::landrop::LandropStatus;
use crate::transfer::TransferInfo;
use crate::AppState;

/// 获取本机所有非回环 IPv4 地址（供「一键复制 IP」）。
#[tauri::command]
pub fn get_local_ips() -> Result<Vec<String>, String> {
    Ok(crate::net::local_ipv4_addrs())
}

/// 获取在线设备列表（含本机，`is_self` 标记）。
#[tauri::command]
pub fn get_peers(state: State<'_, AppState>) -> Result<Vec<PeerInfo>, String> {
    let peers = state.peers.blocking_read();
    Ok(peers.snapshot())
}

/// 添加一个共享目录（必须是存在的目录），返回生成的根名。
/// 支持多目录：可多次添加，根名取目录名，重名自动追加 `-2`。
#[tauri::command]
pub fn set_shared_folder(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let dir = PathBuf::from(&path);
    if !dir.is_dir() {
        return Err(format!("路径不是有效目录: {path}"));
    }
    state.landrop.add_root(dir)
}

/// 按根名移除一个共享目录。
#[tauri::command]
pub fn remove_shared_folder(state: State<'_, AppState>, name: String) -> Result<(), String> {
    state.landrop.remove_root(&name)
}

/// 全部共享目录列表由 `get_landrop_status` 携带（`shared_folders` 字段），无需单独命令。

/// 启动 LanDrop HTTP 文件服务（async：避免阻塞 runtime 线程导致 panic）。
#[tauri::command]
pub async fn start_landrop(state: State<'_, AppState>) -> Result<(), String> {
    state.landrop.start_async().await.map_err(|e| e.to_string())
}

/// 停止 LanDrop HTTP 文件服务（async：避免阻塞 runtime 线程导致 panic）。
#[tauri::command]
pub async fn stop_landrop(state: State<'_, AppState>) -> Result<(), String> {
    state.landrop.stop_async().await.map_err(|e| e.to_string())
}

/// 查询 LanDrop 工具状态（是否运行、端口、共享目录）。
#[tauri::command]
pub fn get_landrop_status(state: State<'_, AppState>) -> Result<LandropStatus, String> {
    Ok(state.landrop.status())
}

// ---------------------------------------------------------------------------
// 传输（下载）命令
// ---------------------------------------------------------------------------

/// 从指定设备下载文件到本机下载目录，返回任务 id。
/// `dest_dir` 为可选的自定义下载目录（默认系统下载目录）。
#[tauri::command]
pub async fn start_download(
    app: AppHandle,
    state: State<'_, AppState>,
    ip: String,
    http_port: u16,
    file_path: String,
    file_name: String,
    total_size: u64,
    dest_dir: Option<String>,
) -> Result<String, String> {
    let device_name = {
        let peers = state.peers.read().await;
        peers
            .snapshot()
            .into_iter()
            .find(|p| p.ip == ip)
            .map(|p| p.display_name)
            .unwrap_or_else(|| ip.clone())
    };
    let base_url = format!("http://{ip}:{http_port}");
    let dest_dir = match dest_dir {
        Some(d) if !d.trim().is_empty() => PathBuf::from(d),
        _ => app.path().download_dir().map_err(|e| e.to_string())?,
    };
    let dest = dest_dir.join(&file_name);
    // 进度事件：注入 Tauri emit 闭包，与传输层解耦（传输层不依赖运行时）
    let emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync> = {
        let app2 = app.clone();
        Arc::new(move |info: &TransferInfo| {
            let _ = app2.emit("transfer-progress", info);
        })
    };
    let id = state
        .transfers
        .start(
            device_name,
            ip.clone(),
            http_port,
            base_url,
            file_path,
            file_name,
            total_size,
            dest,
            emitter,
        )
        .await;
    Ok(id)
}

/// 批量下载：将多个路径打包为 ZIP 后下载到本机下载目录。
/// `dest_dir` 为可选的自定义下载目录（默认系统下载目录）。
#[tauri::command]
pub async fn start_zip_download(
    app: AppHandle,
    state: State<'_, AppState>,
    ip: String,
    http_port: u16,
    paths: Vec<String>,
    zip_name: String,
    dest_dir: Option<String>,
) -> Result<String, String> {
    let device_name = {
        let peers = state.peers.read().await;
        peers
            .snapshot()
            .into_iter()
            .find(|p| p.ip == ip)
            .map(|p| p.display_name)
            .unwrap_or_else(|| ip.clone())
    };
    let base_url = format!("http://{ip}:{http_port}");
    let dest_dir = match dest_dir {
        Some(d) if !d.trim().is_empty() => PathBuf::from(d),
        _ => app.path().download_dir().map_err(|e| e.to_string())?,
    };
    let dest = dest_dir.join(&zip_name);
    // /api/zip?paths=a&paths=b（重复参数，服务端手动解析）
    // 注意：Serializer 借用局部 String，需在块内构造完 URL，避免跨 await 持有
    let url = {
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        for p in &paths {
            q.append_pair("paths", p);
        }
        format!("{base_url}/api/zip?{}", q.finish())
    };
    // 进度事件：注入 Tauri emit 闭包，与传输层解耦（传输层不依赖运行时）
    let emitter: Arc<dyn Fn(&TransferInfo) + Send + Sync> = {
        let app2 = app.clone();
        Arc::new(move |info: &TransferInfo| {
            let _ = app2.emit("transfer-progress", info);
        })
    };
    // 打包大小未知：total_size = 0，下载中从 Content-Range 自动补全
    let id = state
        .transfers
        .start_url(
            device_name,
            ip.clone(),
            http_port,
            url,
            zip_name,
            "打包下载".to_string(),
            0,
            dest,
            emitter,
        )
        .await;
    Ok(id)
}

/// 暂停传输任务。
#[tauri::command]
pub async fn pause_transfer(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.transfers.pause(&id).await
}

/// 恢复传输任务（断点续传）。
#[tauri::command]
pub async fn resume_transfer(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.transfers.resume(&id).await
}

/// 取消传输任务（删除已下载的部分文件）。
#[tauri::command]
pub async fn cancel_transfer(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.transfers.cancel(&id).await
}

/// 获取全部传输任务快照。
#[tauri::command]
pub async fn get_transfers(state: State<'_, AppState>) -> Result<Vec<TransferInfo>, String> {
    Ok(state.transfers.snapshot().await)
}

// ---------------------------------------------------------------------------
// HTTP 快传（零安装分享）
// ---------------------------------------------------------------------------

/// 启动快传：把文件临时分享为浏览器可下载链接（对方零安装）。
///
/// `paths` 支持三种来源，优先级从高到低：
/// 1. **本机绝对路径**（本机面板选择任意文件）——最常用
/// 2. 提供 `ip`/`http_port` 时：远端设备上的 LanDrop 路径（代理转发）
/// 3. 本机共享根下的 LanDrop 路径（根名/相对路径）
#[tauri::command]
pub async fn quick_serve_start(
    state: State<'_, AppState>,
    paths: Vec<String>,
    ip: Option<String>,
    http_port: Option<u16>,
) -> Result<QuickServeInfo, String> {
    let mut files = Vec::new();
    for p in &paths {
        // 1) 本机任意文件的绝对路径
        let p_path = PathBuf::from(p);
        if p_path.is_absolute() && p_path.is_file() {
            let name = p_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| p.clone());
            files.push(QuickServeFile {
                name,
                local: Some(p_path),
                remote: None,
            });
            continue;
        }
        // 2) 远端代理：快传服务实时从该设备拉取文件再转发
        let name = p.rsplit('/').next().unwrap_or(p).to_string();
        if let (Some(ip), Some(port)) = (ip.as_deref(), http_port) {
            let remote_url = url::Url::parse_with_params(
                &format!("http://{ip}:{port}/api/file"),
                &[("path", p)],
            )
            .map_err(|e| e.to_string())?
            .to_string();
            files.push(QuickServeFile {
                name,
                local: None,
                remote: Some(remote_url),
            });
            continue;
        }
        // 3) 本机共享根下的相对路径
        let abs = state.landrop.resolve_path(p).await?;
        files.push(QuickServeFile {
            name,
            local: Some(abs),
            remote: None,
        });
    }
    state.quick_serve.start(files).await
}

/// 停止快传服务（链接失效）。
#[tauri::command]
pub async fn quick_serve_stop(state: State<'_, AppState>) -> Result<(), String> {
    state.quick_serve.stop().await;
    Ok(())
}
