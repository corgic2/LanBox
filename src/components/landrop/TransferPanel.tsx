import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTransfers } from "../../hooks/useTransfers";
import type { TransferInfo } from "../../types";
import { TRANSFER_HISTORY_KEY } from "../../constants";
import { formatBytes, formatDate, formatEta, formatSpeed, progressPercent } from "../../utils/format";

const ACTIVE = new Set(["pending", "downloading", "paused"]);
/** 历史保留条数 */
const HISTORY_LIMIT = 50;

/** 持久化历史条目（含完成时间戳） */
interface HistoryItem extends TransferInfo {
  time: number;
}

/** 底部传输面板：进行中 + 历史（持久化）两个页签。 */
export function TransferPanel() {
  const transfers = useTransfers();
  const [tab, setTab] = useState<"active" | "history">("active");
  const [history, setHistory] = useState<HistoryItem[]>(() => {
    try {
      const raw = localStorage.getItem(TRANSFER_HISTORY_KEY);
      return raw ? (JSON.parse(raw) as HistoryItem[]) : [];
    } catch {
      return [];
    }
  });

  // 终态任务（完成/取消/出错）写入持久化历史
  useEffect(() => {
    const finished = transfers.filter((t) => !ACTIVE.has(t.status));
    if (finished.length === 0) return;
    setHistory((prev) => {
      let next = [...prev];
      let changed = false;
      for (const t of finished) {
        if (!next.some((h) => h.id === t.id)) {
          next.push({ ...t, time: Date.now() });
          changed = true;
        }
      }
      if (!changed) return prev;
      next = next.slice(-HISTORY_LIMIT);
      try {
        localStorage.setItem(TRANSFER_HISTORY_KEY, JSON.stringify(next));
      } catch {
        /* 存储满等异常忽略 */
      }
      return next;
    });
  }, [transfers]);

  const active = transfers.filter((t) => ACTIVE.has(t.status));
  const items: (TransferInfo | HistoryItem)[] = tab === "active" ? active : history;

  return (
    <footer className="transfer-panel">
      <div className="transfer-tabs">
        <button
          className={`tab${tab === "active" ? " on" : ""}`}
          onClick={() => setTab("active")}
        >
          进行中{active.length > 0 ? `（${active.length}）` : ""}
        </button>
        <button
          className={`tab${tab === "history" ? " on" : ""}`}
          onClick={() => setTab("history")}
        >
          历史{history.length > 0 ? `（${history.length}）` : ""}
        </button>
      </div>
      <div className="transfer-list">
        {items.length === 0 ? (
          <p className="muted small pad">暂无传输任务</p>
        ) : (
          items
            .map((t) => (
              <TransferRow
                key={t.id}
                t={t}
                time={"time" in t ? t.time : undefined}
                onResend={"time" in t ? () => void resend(t as HistoryItem) : undefined}
              />
            ))
        )}
      </div>
    </footer>
  );
}

/** 重传历史任务（completed/error 且源信息完整） */
async function resend(h: HistoryItem) {
  if (!h.device_ip || !h.device_port) return;
  try {
    await invoke("start_download", {
      ip: h.device_ip,
      httpPort: h.device_port,
      filePath: h.file_path,
      fileName: h.file_name,
      totalSize: h.total_size,
    });
  } catch (e) {
    window.alert(`重新发送失败：${String(e)}`);
  }
}

function TransferRow({
  t,
  time,
  onResend,
}: {
  t: TransferInfo;
  time?: number;
  onResend?: () => void;
}) {
  const pct = progressPercent(t.downloaded, t.total_size);

  const pause = async () => {
    try {
      await invoke("pause_transfer", { id: t.id });
    } catch {
      /* ignore */
    }
  };
  const resume = async () => {
    try {
      await invoke("resume_transfer", { id: t.id });
    } catch {
      /* ignore */
    }
  };
  const cancel = async () => {
    try {
      await invoke("cancel_transfer", { id: t.id });
    } catch {
      /* ignore */
    }
  };

  const meta = (() => {
    switch (t.status) {
      case "downloading":
        return t.total_size > 0
          ? `${formatBytes(t.downloaded)} / ${formatBytes(t.total_size)} · ${formatSpeed(t.speed_bps)} · 剩余 ${formatEta(t.total_size - t.downloaded, t.speed_bps)}`
          : `已下载 ${formatBytes(t.downloaded)} · ${formatSpeed(t.speed_bps)}（打包中）`;
      case "paused":
        return t.total_size > 0
          ? `已暂停 · ${formatBytes(t.downloaded)} / ${formatBytes(t.total_size)}`
          : `已暂停 · ${formatBytes(t.downloaded)}`;
      case "pending":
        return "等待中…";
      case "completed":
        return `✅ 完成 → ${t.dest_path}`;
      case "cancelled":
        return "已取消";
      case "error":
        return `❌ ${t.error ?? "出错"}`;
      default:
        return "";
    }
  })();

  const canResend = !!onResend && (t.status === "completed" || t.status === "error");

  return (
    <div className="transfer-row">
      <div className="transfer-main">
        <span className="transfer-name" title={t.dest_path}>
          {t.file_name}
          <span className="transfer-from">{t.device_name}</span>
          {time !== undefined && <span className="transfer-from">{formatDate(Math.floor(time / 1000))}</span>}
        </span>
        <span className="transfer-meta">{meta}</span>
      </div>
      {(t.status === "downloading" || t.status === "paused") && t.total_size > 0 && (
        <div className="transfer-bar">
          <div className="bar-fill" style={{ width: `${pct}%` }} />
        </div>
      )}
      <div className="transfer-actions">
        {t.status === "downloading" && t.total_size > 0 && (
          <button className="mini-btn" onClick={() => void pause()}>暂停</button>
        )}
        {t.status === "paused" && (
          <button className="mini-btn" onClick={() => void resume()}>继续</button>
        )}
        {ACTIVE.has(t.status) && (
          <button className="mini-btn danger" onClick={() => void cancel()}>取消</button>
        )}
        {canResend && (
          <button className="mini-btn" onClick={() => onResend()}>重传</button>
        )}
      </div>
    </div>
  );
}
