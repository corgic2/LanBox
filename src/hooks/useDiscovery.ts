import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { PeerInfo } from "../types";

/**
 * 轮询后端获取在线设备列表。
 *
 * 注意：`invoke` 仅在 Tauri 环境中可用；纯浏览器打开时
 * 会报错并被捕获为 `error`（用于 vite dev 预览）。
 */
export function useDiscovery(intervalMs = 2000): {
  peers: PeerInfo[];
  error: string | null;
} {
  const [peers, setPeers] = useState<PeerInfo[]>([]);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let disposed = false;

    const tick = async () => {
      try {
        const list = await invoke<PeerInfo[]>("get_peers");
        if (!disposed) {
          setPeers(list);
          setError(null);
        }
      } catch (e) {
        if (!disposed) setError(String(e));
      }
    };

    void tick();
    const timer = window.setInterval(tick, intervalMs);
    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, [intervalMs]);

  return { peers, error };
}
