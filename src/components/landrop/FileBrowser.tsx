import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useVirtualizer } from "@tanstack/react-virtual";
import type { FileNode, PeerInfo } from "../../types";
import { DOWNLOAD_DIR_KEY } from "../../constants";
import { formatBytes, formatDate } from "../../utils/format";
import { LogViewer } from "./LogViewer";

interface Props {
  device: PeerInfo;
}

const ROW_HEIGHT = 36;
/** 超过该行数启用虚拟滚动（大目录场景） */
const VIRTUAL_THRESHOLD = 200;

/** 远端设备文件浏览器：懒加载目录、面包屑、多选打包下载、虚拟滚动。 */
export function FileBrowser({ device }: Props) {
  const base = `http://${device.ip}:${device.http_port}`;
  const [path, setPath] = useState("");
  const [items, setItems] = useState<FileNode[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [starting, setStarting] = useState<string | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  /** 正在查看的日志文件（非空时显示日志查看器） */
  const [logView, setLogView] = useState<FileNode | null>(null);

  const scrollRef = useRef<HTMLDivElement>(null);
  // 请求序号：防止快速切换目录时旧响应覆盖新数据（竞态）
  const reqSeq = useRef(0);
  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 8,
  });
  const useVirtual = items.length > VIRTUAL_THRESHOLD;

  const load = useCallback(
    async (rel: string) => {
      const seq = ++reqSeq.current;
      setLoading(true);
      setError(null);
      try {
        const res = await fetch(`${base}/api/tree?path=${encodeURIComponent(rel)}`);
        if (seq !== reqSeq.current) return; // 已过期请求，丢弃
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const data = (await res.json()) as FileNode[];
        if (seq !== reqSeq.current) return;
        setItems(data);
        setPath(rel);
        setSelected(new Set());
      } catch (e) {
        if (seq !== reqSeq.current) return;
        setError(`加载目录失败：${String(e)}`);
      } finally {
        if (seq === reqSeq.current) setLoading(false);
      }
    },
    [base],
  );

  // 切换设备时回到根目录重新加载
  useEffect(() => {
    void load("");
  }, [device.id, load]);

  const crumbs = path === "" ? [] : path.split("/");

  const goCrumb = (index: number) => {
    const target = crumbs.slice(0, index + 1).join("/");
    void load(target);
  };

  const enterDir = (node: FileNode) => {
    if (node.is_dir) void load(node.path);
  };

  const startDownload = async (node: FileNode) => {
    setStarting(node.path);
    try {
      await invoke("start_download", {
        ip: device.ip,
        httpPort: device.http_port,
        filePath: node.path,
        fileName: node.name,
        totalSize: node.size,
        destDir: localStorage.getItem(DOWNLOAD_DIR_KEY) ?? "",
      });
    } catch (e) {
      window.alert(`下载启动失败：${String(e)}`);
    } finally {
      setStarting(null);
    }
  };

  const toggleSelect = (p: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(p)) {
        next.delete(p);
      } else {
        next.add(p);
      }
      return next;
    });
  };

  const toggleAll = () => {
    setSelected((prev) =>
      prev.size === items.length ? new Set() : new Set(items.map((i) => i.path)),
    );
  };

  const packDownload = async () => {
    if (selected.size === 0) return;
    const zipName = `lanbox-pack-${new Date().toISOString().slice(0, 19).replace(/[:T]/g, "-")}.zip`;
    try {
      await invoke("start_zip_download", {
        ip: device.ip,
        httpPort: device.http_port,
        paths: [...selected],
        zipName,
        destDir: localStorage.getItem(DOWNLOAD_DIR_KEY) ?? "",
      });
      setSelected(new Set());
    } catch (e) {
      window.alert(`打包下载启动失败：${String(e)}`);
    }
  };

  // HTTP 快传入口已移至本机面板（快传 = 分享本机文件给未装 LanBox 的人）
  const allChecked = items.length > 0 && selected.size === items.length;

  const renderRowContent = (node: FileNode) => (
    <>
      <span className="col-check">
        <input
          type="checkbox"
          checked={selected.has(node.path)}
          onChange={() => toggleSelect(node.path)}
          onClick={(e) => e.stopPropagation()}
        />
      </span>
      <span className="col-name">
        <button
          className="file-name"
          onClick={() => (node.is_dir ? enterDir(node) : void startDownload(node))}
          title={node.is_dir ? "进入目录" : "点击下载"}
        >
          {node.is_dir ? "📁 " : "📄 "}
          {node.name}
        </button>
      </span>
      <span className="col-size">{node.is_dir ? "-" : formatBytes(node.size)}</span>
      <span className="col-date">{formatDate(node.modified)}</span>
      <span className="col-act">
        {!node.is_dir && (
          <>
            <button
              className="btn small-btn"
              title="查看文件内容（文本文件可直接浏览，支持查找/高亮/备份）"
              onClick={() => setLogView(node)}
            >
              查看
            </button>
            <button
              className="btn small-btn"
              onClick={() => void startDownload(node)}
              disabled={starting === node.path}
            >
              {starting === node.path ? "启动中…" : "下载"}
            </button>
          </>
        )}
      </span>
    </>
  );

  return (
    <div className={`file-browser${logView ? " log-mode" : ""}`}>
      <header className="panel-header">
        <h2>{device.display_name}</h2>
        <code className="panel-ip">
          {device.ip}:{device.http_port}
        </code>
      </header>

      {logView ? (
        <LogViewer
          device={device}
          filePath={logView.path}
          fileName={logView.name}
          onClose={() => setLogView(null)}
        />
      ) : (
        <>
      <nav className="crumbs">
        <button className="crumb" onClick={() => void load("")}>
          共享根
        </button>
        {crumbs.map((c, i) => (
          <span key={`${c}-${i}`}>
            <span className="crumb-sep">/</span>
            <button className="crumb" onClick={() => goCrumb(i)}>
              {c}
            </button>
          </span>
        ))}
        <span className="crumb-spacer" />
        <button
          className="btn small-btn"
          title="重新加载当前目录（共享方更新文件后点此刷新）"
          disabled={loading}
          onClick={() => void load(path)}
        >
          {loading ? "加载中…" : "🔄 刷新"}
        </button>
      </nav>

      {error && <p className="panel-error">{error}</p>}

      {loading ? (
        <p className="muted">加载中…</p>
      ) : items.length === 0 ? (
        <p className="muted">（空目录）</p>
      ) : (
        <>
          <div className="file-toolbar">
            <label className="check-all">
              <input type="checkbox" checked={allChecked} onChange={toggleAll} />
              全选
            </label>
            {selected.size > 0 && (
              <span className="muted small">
                已选 {selected.size} 项（含子目录将递归打包）
              </span>
            )}
            <button
              className="btn small-btn primary"
              disabled={selected.size === 0}
              onClick={() => void packDownload()}
            >
              打包下载
            </button>
          </div>

          <div className="file-head">
            <span className="col-check" />
            <span className="col-name">名称</span>
            <span className="col-size">大小</span>
            <span className="col-date">修改时间</span>
            <span className="col-act" />
          </div>

          <div ref={scrollRef} className={`file-scroll${useVirtual ? " virtual" : ""}`}>
            {useVirtual ? (
              <div style={{ height: virtualizer.getTotalSize(), position: "relative" }}>
                {virtualizer.getVirtualItems().map((vi) => (
                  <div
                    key={vi.key}
                    className="file-row virtual-row"
                    style={{
                      position: "absolute",
                      top: 0,
                      left: 0,
                      width: "100%",
                      height: ROW_HEIGHT,
                      transform: `translateY(${vi.start}px)`,
                    }}
                  >
                    {renderRowContent(items[vi.index])}
                  </div>
                ))}
              </div>
            ) : (
              items.map((node) => (
                <div className="file-row" key={node.path}>
                  {renderRowContent(node)}
                </div>
              ))
            )}
          </div>
        </>
      )}
        </>
      )}
    </div>
  );
}
