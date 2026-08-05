//! LanBox 桌面应用入口：装配 Tauri 状态、启动 Discovery、注册工具箱。

mod commands;
mod discovery;
mod log_viewer;
mod net;
mod quick_serve;
mod tools;
mod transfer;

#[cfg(test)]
mod tests_e2e;

use std::sync::Arc;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::Manager;
use tokio::sync::{watch, RwLock};

use crate::discovery::peer_manager::PeerManager;
use crate::discovery::{DeviceAnnounce, DiscoveryService};
use crate::quick_serve::QuickServeManager;
use crate::tools::landrop::LandropTool;
use crate::tools::ToolRegistry;
use crate::transfer::TransferManager;

/// 应用全局状态（通过 `tauri::State` 注入 Command）。
pub struct AppState {
    /// 在线设备表
    peers: Arc<RwLock<PeerManager>>,
    /// LanDrop 工具实例
    landrop: Arc<LandropTool>,
    /// 传输（下载）管理器
    transfers: Arc<TransferManager>,
    /// HTTP 快传管理器
    quick_serve: Arc<QuickServeManager>,
    /// 退出信号（保留引用以延长 Discovery 任务生命周期）
    _stop_tx: watch::Sender<bool>,
}

/// 默认设备名：优先取系统主机名。
fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "LanBox-Device".to_string())
}

/// 设备唯一 ID：首次启动生成并持久化到应用数据目录，之后复用。
///
/// 若不持久化（每次启动 `Uuid::new_v4()`），设备重启后 id 变化，
/// 前端按 id 存储的设备备注、位置记忆等跨会话数据会全部失配。
fn load_or_create_device_id(data_dir: &std::path::Path) -> String {
    let file = data_dir.join("device_id");
    if let Ok(s) = std::fs::read_to_string(&file) {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = std::fs::create_dir_all(data_dir).and_then(|_| std::fs::write(&file, &id)) {
        eprintln!("[lanbox] 持久化设备 id 失败（本次会话仍可用）: {e}");
    }
    id
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 单实例插件必须第一个注册：第二次启动时唤醒已有实例并弹出主窗口
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart".into()]), // 开机自启启动参数，供 setup 检测后隐藏窗口
        ))
        .setup(|app| {
            // ---- 初始化共享状态 ----
            // 设备 id 持久化：前端按 id 关联备注等跨会话数据，id 必须稳定（重启不变）
            let id = match app.path().app_data_dir() {
                Ok(dir) => load_or_create_device_id(&dir),
                Err(_) => uuid::Uuid::new_v4().to_string(),
            };
            let announce = Arc::new(RwLock::new(DeviceAnnounce {
                name: default_device_name(),
                id: id.clone(),
                http_port: 0, // landrop 未启动
                version: env!("CARGO_PKG_VERSION").to_string(),
                tools: Vec::new(), // 由 ToolRegistry 填充
            }));
            let peers: Arc<RwLock<PeerManager>> = Arc::new(RwLock::new(PeerManager::default()));
            let stats = Arc::new(crate::tools::landrop::server::Stats::default());
            let transfers: Arc<TransferManager> = Arc::new(TransferManager::new());
            let quick_serve: Arc<QuickServeManager> = Arc::new(QuickServeManager::new());

            // ---- 组装工具箱（广播 tools 列表来自注册表，保持单一数据源） ----
            let landrop = Arc::new(LandropTool::new(announce.clone(), stats));
            let registry = ToolRegistry::builtin(landrop.clone());
            {
                let mut a = announce.blocking_write();
                a.tools = registry.ids();
            }

            // ---- 启动服务发现 ----
            let (stop_tx, stop_rx) = watch::channel(false);
            let discovery = DiscoveryService::new(announce.clone(), peers.clone())
                .map_err(|e| {
                    std::io::Error::other(format!("绑定 UDP 发现端口 8766 失败: {e}"))
                })?;
            // 两个后台任务各持一份退出信号 receiver
            let stop_rx_broadcast = stop_rx.clone();
            let stop_rx_listen = stop_rx;
            let d = discovery.clone();
            tauri::async_runtime::spawn(async move { d.run(stop_rx_broadcast).await });
            let d2 = discovery.clone();
            tauri::async_runtime::spawn(async move { d2.listen(id, stop_rx_listen).await });

            // ---- 注入状态 ----
            app.manage(AppState {
                peers,
                landrop,
                transfers,
                quick_serve,
                _stop_tx: stop_tx,
            });

            // ---- 系统托盘（后台常驻） ----
            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 LanBox", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
            let mut tray = TrayIconBuilder::new()
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.unminimize();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray = tray.icon(icon);
            }
            tray.on_tray_icon_event(|tray, event| {
                // 左键单击托盘图标：显示主窗口
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let app = tray.app_handle();
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.unminimize();
                        let _ = w.set_focus();
                    }
                }
            })
            .build(app)?;

            // 开机自启时最小化到托盘（不弹出窗口，直接驻留后台）
            if std::env::args().any(|a| a == "--autostart") {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_peers,
            commands::get_local_ips,
            commands::set_shared_folder,
            commands::remove_shared_folder,
            commands::start_landrop,
            commands::stop_landrop,
            commands::get_landrop_status,
            commands::start_download,
            commands::start_zip_download,
            commands::pause_transfer,
            commands::resume_transfer,
            commands::cancel_transfer,
            commands::get_transfers,
            commands::quick_serve_start,
            commands::quick_serve_stop,
        ])
        .on_window_event(|window, event| {
            // 关闭窗口 → 驻留托盘（Discovery + 文件服务继续运行）
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
