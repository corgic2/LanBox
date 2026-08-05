import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { TransferInfo } from "../types";

/**
 * 传输任务列表：监听 `transfer-progress` 事件实时更新，
 * 并以 1s 轮询 get_transfers 兜底（防事件丢失）。
 */
export function useTransfers(): TransferInfo[] {
  const [transfers, setTransfers] = useState<TransferInfo[]>([]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;

    const refresh = async () => {
      try {
        const list = await invoke<TransferInfo[]>("get_transfers");
        if (!disposed) setTransfers(list);
      } catch {
        /* 忽略 */
      }
    };

    void refresh();

    (async () => {
      try {
        unlisten = await listen<TransferInfo>("transfer-progress", (event) => {
          if (disposed) return;
          setTransfers((prev) => {
            const idx = prev.findIndex((t) => t.id === event.payload.id);
            if (idx >= 0) {
              const next = [...prev];
              next[idx] = event.payload;
              return next;
            }
            return [...prev, event.payload];
          });
        });
      } catch {
        /* 事件监听失败时轮询兜底 */
      }
    })();

    const timer = window.setInterval(refresh, 1000);
    return () => {
      disposed = true;
      if (unlisten) unlisten();
      window.clearInterval(timer);
    };
  }, []);

  return transfers;
}
