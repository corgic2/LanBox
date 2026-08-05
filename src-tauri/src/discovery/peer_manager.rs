//! 在线设备表：维护局域网内发现的设备，处理同名显示冲突。

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Instant;

use serde::Serialize;

use super::{DeviceAnnounce, PEER_TIMEOUT};

/// 暴露给前端（Tauri Command 返回值）的设备信息。
#[derive(Debug, Clone, Serialize)]
pub struct PeerInfo {
    /// 设备唯一 ID
    pub id: String,
    /// 设备原始名（广播中的 name）
    pub name: String,
    /// 显示名（同名冲突时自动追加 `-2`、`-3`）
    pub display_name: String,
    /// 设备 IP
    pub ip: String,
    /// LanDrop HTTP 端口
    pub http_port: u16,
    /// 协议版本
    pub version: String,
    /// 设备启用的工具 ID 列表
    pub tools: Vec<String>,
    /// 是否本机
    pub is_self: bool,
    /// 是否在线（超时时间内收到过广播）
    pub online: bool,
}

#[derive(Debug, Clone)]
struct Peer {
    announce: DeviceAnnounce,
    ip: IpAddr,
    last_seen: Instant,
    is_self: bool,
}

/// 设备表：`id -> Peer`。
#[derive(Debug, Default)]
pub struct PeerManager {
    peers: HashMap<String, Peer>,
}

impl PeerManager {
    /// 记录或更新一个设备。
    pub fn upsert(&mut self, announce: DeviceAnnounce, ip: IpAddr, is_self: bool) {
        let id = announce.id.clone();
        let peer = self
            .peers
            .entry(id)
            .or_insert_with(|| Peer {
                announce: announce.clone(),
                ip,
                last_seen: Instant::now(),
                is_self,
            });
        peer.announce = announce;
        peer.ip = ip;
        peer.is_self = is_self;
        peer.last_seen = Instant::now();
    }

    /// 生成设备列表快照，并解决同名显示冲突（第 2 个起追加 `-2`、`-3`）。
    ///
    /// 冲突解决放在展示层：底层数据保持原样，仅在快照中改写 `display_name`。
    /// 分组内按 `id` 稳定排序，保证多端看到的编号一致。
    pub fn snapshot(&self) -> Vec<PeerInfo> {
        let now = Instant::now();
        let mut list: Vec<PeerInfo> = self
            .peers
            .values()
            .map(|p| PeerInfo {
                id: p.announce.id.clone(),
                name: p.announce.name.clone(),
                display_name: p.announce.name.clone(),
                ip: p.ip.to_string(),
                http_port: p.announce.http_port,
                version: p.announce.version.clone(),
                tools: p.announce.tools.clone(),
                is_self: p.is_self,
                online: now.duration_since(p.last_seen) < PEER_TIMEOUT,
            })
            .collect();

        // 同名冲突解决
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, p) in list.iter().enumerate() {
            groups.entry(p.name.clone()).or_default().push(i);
        }
        for indices in groups.values_mut() {
            if indices.len() < 2 {
                continue;
            }
            indices.sort_by(|&a, &b| list[a].id.cmp(&list[b].id));
            for (k, &i) in indices.iter().enumerate().skip(1) {
                list[i].display_name = format!("{}-{}", list[i].name, k + 1);
            }
        }
        // 确定性排序：设备列表顺序稳定（不随 HashMap 迭代序跳动），
        // 本机置顶，其余按显示名（不区分大小写）+ id 排序。
        list.sort_by(|a, b| {
            b.is_self
                .cmp(&a.is_self) // true（本机）排前
                .then_with(|| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    /// 淘汰超过超时时间未更新的设备。
    pub fn retain_alive(&mut self) {
        let now = Instant::now();
        self.peers
            .retain(|_, p| now.duration_since(p.last_seen) < PEER_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announce(name: &str, id: &str) -> DeviceAnnounce {
        DeviceAnnounce {
            name: name.to_string(),
            id: id.to_string(),
            http_port: 8765,
            version: "0.1.0".to_string(),
            tools: vec!["landrop".to_string()],
        }
    }

    #[test]
    fn same_name_devices_get_suffix() {
        let mut mgr = PeerManager::default();
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        mgr.upsert(announce("Alice", "id-a"), ip, false);
        mgr.upsert(announce("Alice", "id-b"), ip, false);
        let mut names: Vec<String> = mgr.snapshot().into_iter().map(|p| p.display_name).collect();
        names.sort();
        assert_eq!(names, vec!["Alice", "Alice-2"]);
    }

    #[test]
    fn distinct_names_untouched() {
        let mut mgr = PeerManager::default();
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        mgr.upsert(announce("Alice", "id-a"), ip, false);
        mgr.upsert(announce("Bob", "id-b"), ip, false);
        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 2);
        assert!(snap.iter().all(|p| p.display_name == p.name));
    }

    #[test]
    fn self_device_marked() {
        let mut mgr = PeerManager::default();
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        mgr.upsert(announce("Alice", "id-a"), ip, true);
        let snap = mgr.snapshot();
        assert!(snap[0].is_self);
    }

    #[test]
    fn snapshot_order_is_deterministic() {
        let mut mgr = PeerManager::default();
        let ip: IpAddr = "192.168.1.10".parse().unwrap();
        // 本机 + 两个远端，两次快照顺序必须一致且本机置顶
        mgr.upsert(announce("Bob", "id-b"), ip, false);
        mgr.upsert(announce("Alice", "id-a"), ip, false);
        mgr.upsert(announce("Self", "id-self"), ip, true);
        let first: Vec<String> = mgr.snapshot().into_iter().map(|p| p.id).collect();
        let second: Vec<String> = mgr.snapshot().into_iter().map(|p| p.id).collect();
        assert_eq!(first, second);
        assert_eq!(first[0], "id-self");
    }
}
