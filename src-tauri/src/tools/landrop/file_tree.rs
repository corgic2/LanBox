//! 文件树扫描：读取共享目录的直接子项（懒加载，不递归）。
//!
//! 大目录策略：每次只返回一层，前端通过 `path` 参数按需深入，
//! 避免一次性扫描上万文件的性能问题（PRD 4.3 建议）。

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::Serialize;

/// 文件树节点（对应 PRD 数据模型 `FileNode`）。
#[derive(Debug, Clone, Serialize)]
pub struct FileNode {
    pub name: String,
    /// 相对共享根的路径（以 `/` 分隔）
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    /// 修改时间（Unix 秒）
    pub modified: u64,
}

/// 扫描目录的直接子项。
///
/// - 目录排前，再按名称不区分大小写排序
/// - 单个条目读取失败（权限/符号链接）时跳过，不使整个请求失败
pub fn scan_dir(dir: &Path, rel: &str) -> std::io::Result<Vec<FileNode>> {
    let mut nodes = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = match entry.file_name().to_str() {
            Some(n) => n.to_string(),
            // 非 UTF-8 文件名：跳过，避免生成的 path 无法回指原文件（下载必 404）
            None => continue,
        };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel.trim_end_matches('/'), name)
        };
        nodes.push(FileNode {
            name,
            path: child_rel,
            size: if meta.is_dir() { 0 } else { meta.len() },
            is_dir: meta.is_dir(),
            modified: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        });
    }
    nodes.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(nodes)
}
