//! 服务发现模块：UDP 广播本机信息，同时监听其他设备的广播。
//!
//! 广播协议（与 PRD 模块 1 对齐）：
//! - 端口：`8766`
//! - 内容：JSON，`{ name, id, http_port, version, tools }`
//! - 频率：每 3 秒一次；设备 10 秒未更新即视为离线
//! - 多网卡：向所有非回环 IPv4 网段的广播地址发送
//!
//! 与 PRD 的关键差异：广播内容中携带 `tools` 字段，声明本设备启用了哪些
//! 工具 —— 这是 LanBox 工具箱架构的核心扩展点，后续新增工具时只需
//! 在该列表追加工具 ID，对端即可据此决定显示哪些面板。

pub mod peer_manager;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{watch, RwLock};
use tokio::time::interval;

use crate::net::broadcast_addrs;
use peer_manager::PeerManager;

/// UDP 服务发现端口
pub const DISCOVERY_PORT: u16 = 8766;
/// 广播间隔
pub const BROADCAST_INTERVAL: Duration = Duration::from_secs(3);
/// 设备超时（超过未收到广播即离线）
pub const PEER_TIMEOUT: Duration = Duration::from_secs(10);
/// 单包缓冲上限
const BUF_SIZE: usize = 4096;

/// 设备广播信息（同时用于 Discovery 广播与设备列表展示）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceAnnounce {
    /// 设备显示名（默认取主机名）
    pub name: String,
    /// 设备唯一 ID（UUID v4，每次启动生成）
    pub id: String,
    /// LanDrop HTTP 服务端口；0 表示未启动
    pub http_port: u16,
    /// 协议版本
    pub version: String,
    /// 本机启用的工具 ID 列表（工具箱扩展点）
    pub tools: Vec<String>,
}

/// 服务发现服务：持有 UDP socket，负责周期性广播与持续监听。
#[derive(Clone)]
pub struct DiscoveryService {
    socket: Arc<UdpSocket>,
    /// 本机设备信息（工具启动后可能更新 `http_port`）
    announce: Arc<RwLock<DeviceAnnounce>>,
    /// 在线设备表
    peers: Arc<RwLock<PeerManager>>,
}

impl DiscoveryService {
    /// 同步绑定 UDP `8766` 端口并开启广播模式（可在任意线程调用）。
    ///
    /// 注意：同一台机器上运行多个实例时，第二个实例会绑定失败（Windows
    /// 下 UDP 广播默认不会分发到多个绑定者）。本机联调请使用两台设备，
    /// 或通过单测覆盖核心逻辑。
    pub fn new(
        announce: Arc<RwLock<DeviceAnnounce>>,
        peers: Arc<RwLock<PeerManager>>,
    ) -> Result<Self> {
        let std_socket =
            std::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)))?;
        std_socket.set_broadcast(true)?;
        std_socket.set_nonblocking(true)?;
        // `UdpSocket::from_std` 需要 tokio runtime context（内部调用 Handle::current()）。
        // setup 回调运行在主线程，可能不在 runtime 上下文内；tauri::async_runtime::block_on
        // 通过全局 runtime handle 提供上下文，任何线程均可安全调用。
        let socket = Arc::new(
            tauri::async_runtime::block_on(async move { UdpSocket::from_std(std_socket) })?,
        );
        Ok(Self {
            socket,
            announce,
            peers,
        })
    }

    /// 周期性广播任务：每 3 秒向所有广播地址发送本机 JSON 信息，
    /// 并顺带淘汰超时设备。
    pub async fn run(&self, mut stop_rx: watch::Receiver<bool>) {
        let mut ticker = interval(BROADCAST_INTERVAL);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    self.broadcast_once().await;
                    self.peers.write().await.retain_alive();
                }
                _ = stop_rx.changed() => break,
            }
        }
    }

    async fn broadcast_once(&self) {
        let announce = self.announce.read().await.clone();
        let payload = match serde_json::to_vec(&announce) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[discovery] 序列化设备信息失败: {e}");
                return;
            }
        };
        for addr in broadcast_addrs() {
            let dest = SocketAddr::new(IpAddr::V4(addr), DISCOVERY_PORT);
            if let Err(e) = self.socket.send_to(&payload, dest).await {
                eprintln!("[discovery] 广播到 {dest} 失败: {e}");
            }
        }
    }

    /// 监听任务：持续接收广播并更新设备表。
    pub async fn listen(&self, self_id: String, mut stop_rx: watch::Receiver<bool>) {
        let mut buf = vec![0u8; BUF_SIZE];
        loop {
            tokio::select! {
                r = self.socket.recv_from(&mut buf) => match r {
                    Ok((n, src)) => {
                        if let Ok(announce) = serde_json::from_slice::<DeviceAnnounce>(&buf[..n]) {
                            let is_self = announce.id == self_id;
                            self.peers.write().await.upsert(announce, src.ip(), is_self);
                        }
                        // 解析失败（例如其他应用发往同一端口的包）直接忽略
                    }
                    Err(e) => {
                        eprintln!("[discovery] 接收失败: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                _ = stop_rx.changed() => break,
            }
        }
    }
}
