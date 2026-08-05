import { useState } from "react";
import type { PeerInfo } from "../types";

interface Props {
  peers: PeerInfo[];
  selectedId: string | null;
  onSelect: (id: string) => void;
  /** 添加手动设备（跨网段兜底） */
  onAddManual: (ip: string, port: number) => void;
  /** 移除手动设备 */
  onRemoveManual: (id: string) => void;
  /** 设备备注名映射 { deviceId: note } */
  notes: Record<string, string>;
  /** 设置设备备注名（空字符串清除） */
  onSetNote: (id: string, note: string) => void;
}

/** 左侧设备列表：在线状态圆点、设备名（含备注/冲突后缀）、IP；支持手动添加设备。 */
export function DeviceList({
  peers,
  selectedId,
  onSelect,
  onAddManual,
  onRemoveManual,
  notes,
  onSetNote,
}: Props) {
  const [adding, setAdding] = useState(false);
  const [ip, setIp] = useState("");
  const [port, setPort] = useState("8765");

  // 本机置顶，其余按显示名排序
  const sorted = [...peers].sort((a, b) => {
    if (a.is_self !== b.is_self) return a.is_self ? -1 : 1;
    return a.display_name.localeCompare(b.display_name);
  });

  const displayName = (p: PeerInfo) => (p.is_self ? p.display_name : (notes[p.id] ?? p.display_name));

  const editNote = (p: PeerInfo) => {
    if (p.is_self) return;
    const note = window.prompt(
      `给「${p.display_name}」设置备注名（留空清除）`,
      notes[p.id] ?? "",
    );
    if (note !== null) onSetNote(p.id, note);
  };

  const submit = () => {
    const p = Number(port);
    if (!ip.trim() || !Number.isInteger(p) || p < 1 || p > 65535) return;
    onAddManual(ip.trim(), p);
    setIp("");
    setPort("8765");
    setAdding(false);
  };

  return (
    <>
      <ul className="device-list">
        {sorted.length === 0 && <li className="device-empty">正在搜索局域网设备…</li>}
        {sorted.map((p) => (
          <li key={p.id}>
            <button
              type="button"
              className={`device-item${p.id === selectedId ? " selected" : ""}`}
              onClick={() => onSelect(p.id)}
            >
              <span
                className={`status-dot ${p.online ? "online" : "offline"}${p.is_self ? " self" : ""}`}
                title={p.is_self ? "本机" : p.online ? "在线" : "离线"}
              />
              <span className="device-text">
                <span className="device-name">
                  {displayName(p)}
                  {p.is_self && <em className="self-tag">本机</em>}
                </span>
                <span className="device-ip">{p.ip}</span>
              </span>
              {!p.is_self && (
                <span
                  className="device-note-btn"
                  title="设置备注名"
                  onClick={(e) => {
                    e.stopPropagation();
                    editNote(p);
                  }}
                >
                  ✎
                </span>
              )}
              {p.id.startsWith("manual-") && (
                <span
                  className="device-remove"
                  title="移除手动设备"
                  onClick={(e) => {
                    e.stopPropagation();
                    onRemoveManual(p.id);
                  }}
                >
                  ✕
                </span>
              )}
            </button>
          </li>
        ))}
      </ul>

      <div className="manual-section">
        {adding ? (
          <div className="manual-form">
            <input
              className="text-input"
              placeholder="IP 地址（如 192.168.1.50）"
              value={ip}
              onChange={(e) => setIp(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && submit()}
            />
            <input
              className="text-input manual-port"
              placeholder="端口"
              value={port}
              onChange={(e) => setPort(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && submit()}
            />
            <div className="row">
              <button className="btn small-btn primary" onClick={submit} disabled={!ip.trim()}>
                添加
              </button>
              <button className="btn small-btn" onClick={() => setAdding(false)}>
                取消
              </button>
            </div>
          </div>
        ) : (
          <button className="btn small-btn add-manual" onClick={() => setAdding(true)}>
            ＋ 添加手动设备（跨网段）
          </button>
        )}
      </div>
    </>
  );
}

