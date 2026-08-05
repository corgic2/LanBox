import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { DeviceList } from "./components/DeviceList";
import { FileBrowser } from "./components/landrop/FileBrowser";
import { LocalPanel } from "./components/landrop/LocalPanel";
import { TransferPanel } from "./components/landrop/TransferPanel";
import { useDiscovery } from "./hooks/useDiscovery";
import { DEVICE_NOTES_KEY, SERVER_STOPPED_KEY, SHARED_FOLDER_KEY } from "./constants";
import type { LandropStatus, PeerInfo } from "./types";
import "./App.css";

/** 手动设备（跨网段兜底），localStorage 持久化 */
interface ManualDevice {
  ip: string;
  port: number;
}
const MANUAL_KEY = "lanbox.manualDevices";

function toPeer(m: ManualDevice): PeerInfo {
  return {
    id: `manual-${m.ip}`,
    name: m.ip,
    display_name: `手动·${m.ip}`,
    ip: m.ip,
    http_port: m.port,
    version: "-",
    tools: ["landrop"],
    is_self: false,
    online: true,
  };
}

function loadManual(): ManualDevice[] {
  try {
    const raw = localStorage.getItem(MANUAL_KEY);
    return raw ? (JSON.parse(raw) as ManualDevice[]) : [];
  } catch {
    return [];
  }
}

/**
 * LanBox 主 Shell：左侧设备列表 + 右侧工具面板区 + 底部传输面板。
 *
 * 面板分发：本机 → 共享设置；远端且启用 LanDrop → 文件浏览；
 * 工具箱扩展点：按所选设备的 tools 字段挂接更多工具面板。
 */
export default function App() {
  const { peers } = useDiscovery();
  const [manual, setManual] = useState<ManualDevice[]>(loadManual);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // 设备备注名映射（localStorage 持久化）
  const [notes, setNotes] = useState<Record<string, string>>(() => {
    try {
      return JSON.parse(localStorage.getItem(DEVICE_NOTES_KEY) ?? "{}") as Record<string, string>;
    } catch {
      return {};
    }
  });

  useEffect(() => {
    localStorage.setItem(MANUAL_KEY, JSON.stringify(manual));
  }, [manual]);

  useEffect(() => {
    localStorage.setItem(DEVICE_NOTES_KEY, JSON.stringify(notes));
  }, [notes]);

  const setNote = (id: string, note: string) => {
    setNotes((prev) => {
      const next = { ...prev };
      if (note.trim()) {
        next[id] = note.trim();
      } else {
        delete next[id];
      }
      return next;
    });
  };

  // 启动时恢复上次共享目录（数组）并自动启动服务（公司场景：设一次，开箱即用）
  useEffect(() => {
    const saved = localStorage.getItem(SHARED_FOLDER_KEY);
    if (!saved) return;
    (async () => {
      try {
        let paths: string[] = [];
        try {
          const parsed: unknown = JSON.parse(saved);
          paths = Array.isArray(parsed) ? (parsed as string[]) : [saved];
        } catch {
          paths = [saved]; // 兼容旧版单路径格式
        }
        for (const p of paths) {
          try {
            await invoke("set_shared_folder", { path: p });
          } catch {
            /* 单个目录不可访问则跳过 */
          }
        }
        const s = await invoke<LandropStatus>("get_landrop_status");
        // 用户上次主动停止过服务 → 不再自动共享（目录仍恢复，是否共享由用户决定）
        const userStopped = localStorage.getItem(SERVER_STOPPED_KEY) === "1";
        if (!s.running && !userStopped) await invoke("start_landrop");
      } catch {
        /* 忽略 */
      }
    })();
  }, []);

  const allPeers = useMemo(() => [...peers, ...manual.map(toPeer)], [peers, manual]);

  // 选中设备离线/消失时自动回落为空
  const selected: PeerInfo | null = useMemo(() => {
    if (!selectedId) return null;
    return allPeers.find((p) => p.id === selectedId) ?? null;
  }, [allPeers, selectedId]);

  const addManual = (ip: string, port: number) => {
    if (allPeers.some((p) => p.ip === ip)) return;
    setManual((prev) => [...prev, { ip, port }]);
    setSelectedId(`manual-${ip}`);
  };

  const removeManual = (id: string) => {
    const ip = id.replace(/^manual-/, "");
    setManual((prev) => prev.filter((m) => m.ip !== ip));
    if (selectedId === id) setSelectedId(null);
  };

  const renderPanel = () => {
    if (!selected) {
      return (
        <div className="placeholder">
          <h2>LanBox</h2>
          <p>从左侧选择设备：本机 = 设置共享，远端 = 浏览与下载。</p>
        </div>
      );
    }
    if (selected.is_self) return <LocalPanel />;
    if (selected.tools.includes("landrop") && selected.http_port > 0) {
      return <FileBrowser device={selected} />;
    }
    return (
      <div className="placeholder">
        <p className="muted">该设备未启用 LanDrop 服务。</p>
      </div>
    );
  };

  return (
    <div className="app">
      <header className="app-header">
        <h1 className="app-title">LanBox</h1>
        <span className="app-subtitle">局域网工具箱</span>
        <span className="app-badge">{__APP_VERSION__}</span>
      </header>
      <div className="app-body">
        <aside className="device-pane">
          <DeviceList
            peers={allPeers}
            selectedId={selected?.id ?? null}
            onSelect={setSelectedId}
            onAddManual={addManual}
            onRemoveManual={removeManual}
            notes={notes}
            onSetNote={setNote}
          />
        </aside>
        <main className="tool-pane">{renderPanel()}</main>
      </div>
      <TransferPanel />
    </div>
  );
}
