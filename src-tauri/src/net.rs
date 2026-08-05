//! 网络辅助：枚举所有非回环 IPv4 网卡，计算各自的子网广播地址。

use std::net::Ipv4Addr;

/// 返回需要发送广播的目标地址集合（含全局广播 `255.255.255.255`）。
///
/// - 过滤回环接口与未配置地址（`0.0.0.0`）
/// - 优先使用网卡自带的 `broadcast` 字段，缺失时按 `ip | !netmask` 计算
pub fn broadcast_addrs() -> Vec<Ipv4Addr> {
    let mut addrs = vec![Ipv4Addr::BROADCAST];
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if ip.octets()[0] == 0 {
                    continue; // 未配置地址的虚拟接口
                }
                let broadcast = v4.broadcast.unwrap_or_else(|| {
                    let net = u32::from(v4.netmask);
                    Ipv4Addr::from(u32::from(ip) | !net)
                });
                if !addrs.contains(&broadcast) {
                    addrs.push(broadcast);
                }
            }
        }
    }
    addrs
}

/// 本机所有非回环 IPv4 地址（字符串形式，排序去重）。
pub fn local_ipv4_addrs() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                if ip.octets()[0] == 0 {
                    continue;
                }
                out.push(ip.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_contains_global_broadcast() {
        let addrs = broadcast_addrs();
        assert!(addrs.contains(&Ipv4Addr::BROADCAST));
        assert!(!addrs.is_empty());
    }
}
