//! 工具箱架构：`Tool` trait 定义工具生命周期，`ToolRegistry` 管理内置工具。
//!
//! 新增工具的步骤：
//! 1. 在 `tools/` 下新建模块（如 `clipboard/`）
//! 2. 实现 `Tool` trait（id / name / start / stop）
//! 3. 在 `ToolRegistry::builtin()` 中注册
//! 4. 确保 `DeviceAnnounce.tools` 中包含工具 ID（Discovery 广播自动携带，
//!    对端据此决定展示哪些工具面板）

pub mod landrop;

use std::sync::Arc;

use anyhow::Result;

/// 每个工具必须实现的接口。
pub trait Tool: Send + Sync {
    /// 工具唯一 ID（同时出现在 Discovery 广播的 `tools` 字段中）
    fn id(&self) -> &'static str;
    /// 工具显示名（当前版本前端暂未展示，保留作为扩展点）
    #[allow(dead_code)]
    fn name(&self) -> &'static str;
    /// 启动工具（幂等）。同步绑定资源，异步任务内部 spawn。
    fn start(&self) -> Result<()>;
    /// 停止工具（幂等）
    fn stop(&self) -> Result<()>;
}

/// 工具注册表：LanBox 启动时注册所有内置工具。
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// 内置工具列表。新增工具时在此注册。
    pub fn builtin(landrop: Arc<landrop::LandropTool>) -> Self {
        Self {
            tools: vec![landrop],
        }
    }

    /// 注册一个工具（扩展点：供后续动态加载使用）。
    #[allow(dead_code)]
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.push(tool);
    }

    /// 已注册工具 ID 列表（用于组装 Discovery 广播）。
    pub fn ids(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.id().to_string()).collect()
    }

    /// 启动全部工具（预留：当前 LanDrop 由用户手动触发）。
    #[allow(dead_code)]
    pub fn start_all(&self) -> Vec<(String, Result<()>)> {
        self.tools
            .iter()
            .map(|t| (t.id().to_string(), t.start()))
            .collect()
    }

    /// 停止全部工具（应用退出时调用）。
    #[allow(dead_code)]
    pub fn stop_all(&self) {
        for t in &self.tools {
            let _ = t.stop();
        }
    }
}
