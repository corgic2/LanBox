//! LanDrop 工具：局域网文件传输（PRD 模块 1-4）。
//!
//! 职责划分：
//! - 服务发现由共享层 `discovery` 提供（广播中 `tools` 含 `landrop`）
//! - 本模块负责 HTTP 文件服务（`tree` / `file` / `stats`）与共享目录管理
//!
//! 后续迭代（PRD 3.1）：断点续传客户端、ZIP 流式打包、传输面板进度推送，
//! 均在此基础上扩展。

pub mod file_tree;
pub mod server;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde::Serialize;
use tokio::sync::{Mutex, RwLock};

use crate::discovery::DeviceAnnounce;
use crate::tools::Tool;
use server::{ServerHandle, SharedRoot};

/// LanDrop 工具实例。通过 `Arc` 共享给 Tauri State 与 ToolRegistry。
pub struct LandropTool {
    /// 本机设备信息（启动服务时更新 `http_port`）
    announce: Arc<RwLock<DeviceAnnounce>>,
    /// 共享根目录列表（支持多目录，每个有唯一根名）
    roots: Arc<RwLock<Vec<SharedRoot>>>,
    /// 传输统计
    stats: Arc<server::Stats>,
    /// 运行中的服务器句柄
    server: Mutex<Option<ServerHandle>>,
}

/// 暴露给前端的共享根信息。
#[derive(Debug, Clone, Serialize)]
pub struct SharedRootInfo {
    pub name: String,
    pub path: String,
}

/// 暴露给前端的工具状态。
#[derive(Debug, serde::Serialize)]
pub struct LandropStatus {
    pub running: bool,
    pub port: Option<u16>,
    pub shared_folders: Vec<SharedRootInfo>,
}

impl LandropTool {
    pub fn new(announce: Arc<RwLock<DeviceAnnounce>>, stats: Arc<server::Stats>) -> Self {
        Self {
            announce,
            roots: Arc::new(RwLock::new(Vec::new())),
            stats,
            server: Mutex::new(None),
        }
    }

    /// 添加一个共享根目录；已存在时幂等返回其根名。
    /// 根名取目录名，同名冲突时自动追加 `-2`、`-3`。
    pub fn add_root(&self, path: PathBuf) -> Result<String, String> {
        let mut roots = self.roots.blocking_write();
        if let Some(existing) = roots.iter().find(|r| r.path == path) {
            return Ok(existing.name.clone());
        }
        let base = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "root".to_string());
        let mut name = base.clone();
        let mut i = 2;
        while roots.iter().any(|r| r.name == name) {
            name = format!("{base}-{i}");
            i += 1;
        }
        roots.push(SharedRoot {
            name: name.clone(),
            path,
        });
        Ok(name)
    }

    /// 按根名移除一个共享目录。
    pub fn remove_root(&self, name: &str) -> Result<(), String> {
        let mut roots = self.roots.blocking_write();
        roots.retain(|r| r.name != name);
        Ok(())
    }

    /// 全部共享根列表。
    pub fn list_roots(&self) -> Vec<SharedRootInfo> {
        self.roots
            .blocking_read()
            .iter()
            .map(|r| SharedRootInfo {
                name: r.name.clone(),
                path: r.path.to_string_lossy().to_string(),
            })
            .collect()
    }

    /// 将 LanDrop 路径（`根名/相对路径`）解析为磁盘绝对路径（复用服务端安全校验）。
    /// 注意：必须在 async 上下文调用（内部 `await`，避免阻塞 runtime 线程）。
    pub async fn resolve_path(&self, rel: &str) -> Result<PathBuf, String> {
        let roots = self.roots.read().await;
        let (root_name, rest) = server::split_root(rel);
        let root = roots
            .iter()
            .find(|r| r.name == root_name)
            .ok_or_else(|| format!("共享目录不存在: {root_name}"))?;
        server::sanitize(&root.path, rest).map_err(|e| format!("路径无效: {e}"))
    }

    /// 查询工具状态（Tauri Command 返回值）。
    pub fn status(&self) -> LandropStatus {
        let (running, port) = match &*self.server.blocking_lock() {
            Some(h) => (true, Some(h.port)),
            None => (false, None),
        };
        let shared_folders = self.list_roots();
        LandropStatus {
            running,
            port,
            shared_folders,
        }
    }
}

impl LandropTool {
    /// 异步启动（Tauri async command 使用）。
    /// 全程使用 `await`，避免在 runtime 线程上 `blocking_*` 导致 panic。
    pub async fn start_async(&self) -> Result<()> {
        let mut guard = self.server.lock().await;
        if guard.is_some() {
            return Ok(()); // 已启动，幂等
        }
        if self.roots.read().await.is_empty() {
            return Err(anyhow!("尚未设置共享目录"));
        }
        // 传入共享的 roots（Arc<RwLock<Vec<SharedRoot>>>）：运行中添加/移除目录即时生效
        let (port, handle) =
            server::start_shared(self.roots.clone(), server::DEFAULT_PORT, self.stats.clone())?;
        // 更新广播中的 http_port，让对端能定位本机文件服务
        {
            let mut announce = self.announce.write().await;
            announce.http_port = port;
            if !announce.tools.iter().any(|t| t == "landrop") {
                announce.tools.push("landrop".to_string());
            }
        }
        *guard = Some(handle);
        Ok(())
    }

    /// 异步停止（Tauri async command 使用）。
    pub async fn stop_async(&self) -> Result<()> {
        let mut guard = self.server.lock().await;
        if let Some(mut handle) = guard.take() {
            handle.stop().await;
            // 广播中标记服务已停止
            self.announce.write().await.http_port = 0;
        }
        Ok(())
    }
}

impl Tool for LandropTool {
    fn id(&self) -> &'static str {
        "landrop"
    }

    fn name(&self) -> &'static str {
        "LanDrop 文件传输"
    }

    fn start(&self) -> Result<()> {
        // Tool trait 同步入口（当前未由命令调用；命令走 start_async）
        tauri::async_runtime::block_on(self.start_async())
    }

    fn stop(&self) -> Result<()> {
        tauri::async_runtime::block_on(self.stop_async())
    }
}
