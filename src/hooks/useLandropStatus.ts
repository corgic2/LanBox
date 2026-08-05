import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { LandropStatus } from "../types";

/** 轮询本机 LanDrop 服务状态（运行中/端口/共享目录）。 */
export function useLandropStatus(intervalMs = 1500): LandropStatus | null {
  const [status, setStatus] = useState<LandropStatus | null>(null);

  useEffect(() => {
    let disposed = false;
    const tick = async () => {
      try {
        const s = await invoke<LandropStatus>("get_landrop_status");
        if (!disposed) setStatus(s);
      } catch {
        /* 应用启动瞬间可能未就绪，忽略 */
      }
    };
    void tick();
    const timer = window.setInterval(tick, intervalMs);
    return () => {
      disposed = true;
      window.clearInterval(timer);
    };
  }, [intervalMs]);

  return status;
}
