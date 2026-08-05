import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { LogLine, LogOpenInfo, LogSearchResult, PeerInfo } from "../../types";
import { formatBytes } from "../../utils/format";

interface Props {
  device: PeerInfo;
  /** LanDrop 路径（根名/相对路径） */
  filePath: string;
  fileName: string;
  onClose: () => void;
}

/** 每次向服务端拉取的行数 */
const PAGE = 500;
/** 行高（px） */
const ROW_H = 22;
/** 高亮色板 */
const COLORS = ["#ff6b6b", "#ffd93d", "#6bcb77", "#4d96ff", "#c084fc"];
/** 偏好存储键 */
const PREFS_KEY = "lanbox.logViewerPrefs";

interface Highlight {
  id: string;
  /** 选中区域坐标（0-based 行号 + 行内字符偏移） */
  startLine: number;
  startCol: number;
  endLine: number;
  endCol: number;
  color: string;
}
interface LogPrefs {
  position: number;
  highlights: Highlight[];
}
type PrefsMap = Record<string, LogPrefs>;

function loadPrefs(): PrefsMap {
  try {
    return JSON.parse(localStorage.getItem(PREFS_KEY) ?? "{}") as PrefsMap;
  } catch {
    return {};
  }
}

// 从 DOM 节点向上找日志行容器（带 data-line）
function findLogRow(node: Node): HTMLElement | null {
  let el = node instanceof Element ? node : node.parentElement;
  while (el && el !== document.body) {
    if (el.classList?.contains("log-row")) return el as HTMLElement;
    el = el.parentElement;
  }
  return null;
}

// 计算 DOM 节点在行内文本中的字符偏移（处理文本节点与元素节点两种起点）
function offsetInLogRow(row: HTMLElement, node: Node, offsetInNode: number): number {
  const textEl = row.querySelector<HTMLElement>(".log-text");
  if (!textEl) return 0;
  if (node === textEl) return offsetInNode; // 选中容器即文本区：偏移 = 子节点索引
  // 深度优先遍历 textEl 子树，累加文本长度，直到遇到 node
  let offset = 0;
  let found = false;
  const visit = (el: Node): boolean => {
    if (el === node) {
      found = true;
      return true;
    }
    if (el.nodeType === Node.TEXT_NODE) {
      offset += (el.textContent ?? "").length;
      return false;
    }
    for (const child of Array.from(el.childNodes)) {
      if (visit(child)) return true;
    }
    return false;
  };
  visit(textEl);
  // found 时 offset 为 node 之前所有文本长度；元素节点（如 mark）的
  // offsetInNode 是子节点索引，无法精确映射字符偏移，按 0 处理（边缘场景）
  return offset + (found ? (node.nodeType === Node.TEXT_NODE ? offsetInNode : 0) : 0);
}

// 高亮与选中区域是否相交（同行比较列，跨行比较行范围）
function highlightIntersects(
  a: Highlight,
  b: { startLine: number; startCol: number; endLine: number; endCol: number },
): boolean {
  if (a.startLine > b.endLine || b.startLine > a.endLine) return false;
  if (a.startLine === a.endLine && b.startLine === b.endLine && a.startLine === b.startLine) {
    return a.startCol < b.endCol && b.startCol < a.endCol;
  }
  return true;
}

/**
 * 远程日志查看器：分页 + 虚拟滚动（20 万行级）、正/逆搜索、
 * 手动高亮 + 字符串规则高亮、位置记忆、整文件备份。
 */
export function LogViewer({ device, filePath, fileName, onClose }: Props) {
  const base = `http://${device.ip}:${device.http_port}`;
  const fileKey = `${device.ip}:${filePath}`;

  const [meta, setMeta] = useState<LogOpenInfo | null>(null);
  /** 已加载的连续行（rows[0] 对应 startLine） */
  const [rows, setRows] = useState<LogLine[]>([]);
  const [startLine, setStartLine] = useState(0);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [highlights, setHighlights] = useState<Highlight[]>([]);
  const [query, setQuery] = useState("");
  const [direction, setDirection] = useState<"forward" | "backward">("forward");
  const [searchState, setSearchState] = useState<{ hits: LogLine[]; idx: number } | null>(null);
  const [searching, setSearching] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const [gotoLine, setGotoLine] = useState("");
  const queryRef = useRef<HTMLInputElement>(null);
  const gotoRef = useRef<HTMLInputElement>(null);

  const scrollRef = useRef<HTMLDivElement>(null);
  const prefsRef = useRef<PrefsMap>(loadPrefs());
  /** 已跳转的最近命中行（用于「下一个」定位） */
  const lastAnchorRef = useRef<number>(0);
  const savingTimer = useRef<number | undefined>(undefined);
  /** 跳转请求序号：过期跳转/加载结果丢弃 */
  const jumpSeqRef = useRef(0);
  /** 滚动加载请求序号：防并发竞态 */
  const loadSeqRef = useRef(0);
  /** 跳转进行中：抑制滚动加载 effect */
  const jumpingRef = useRef(false);

  // ---- 受控虚拟滚动：视图由 anchor（视口首行）驱动，跳转 setAnchor 同步生效 ----
  const totalLines = meta?.total_lines ?? 0;
  const [anchor, setAnchor] = useState(0);
  const [viewH, setViewH] = useState(600);
  // 容器高度观察（用于计算可见行数）
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const update = () => setViewH(el.clientHeight || 600);
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const visibleCount = Math.max(20, Math.ceil(viewH / ROW_H) + 12);
  const firstVisible = Math.max(0, anchor);
  const lastVisible = Math.min(totalLines - 1, anchor + visibleCount);

  // 搜索命中行集合（全部命中弱标记，当前命中强标记）
  const hitLines = useMemo(
    () => new Set(searchState?.hits.map((h) => h.line) ?? []),
    [searchState],
  );

  // ---------- 打开与定位 ----------
  useEffect(() => {
    let cancelled = false;
    (async () => {
      setLoading(true);
      try {
        const res = await fetch(`${base}/api/log/open?path=${encodeURIComponent(filePath)}`);
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const info = (await res.json()) as LogOpenInfo;
        if (cancelled) return;
        setMeta(info);
        const prefs = prefsRef.current[fileKey];
        const target =
          prefs && prefs.position >= 0 && prefs.position < info.total_lines
            ? prefs.position
            : info.tail_start_line;
        // 兼容旧格式：仅保留坐标型高亮（旧 {text,color} 无法定位，丢弃）
        const savedHl = (prefs?.highlights ?? []).filter(
          (h) => typeof (h as Highlight).startLine === "number",
        );
        setHighlights(savedHl);
        lastAnchorRef.current = target;
        // 数据窗口以目标行为中心加载上下文；视口锚点 = 目标行（顶部可见），
        // scrollTop 由下方 effect 在 DOM 提交后同步（此时 scrollHeight 已就绪）
        await fetchRange(info, Math.max(0, target - Math.floor(PAGE / 2)), target);
        setAnchor(target);
      } catch (e) {
        if (!cancelled) setError(`打开日志失败：${String(e)}`);
      } finally {
        if (!cancelled) setLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [base, filePath, fileKey]);

  const fetchRange = useCallback(
    async (info: LogOpenInfo, from: number, anchorLine: number) => {
      const start = Math.max(0, from);
      const res = await fetch(
        `${base}/api/log/read?path=${encodeURIComponent(filePath)}&offset=${start}&limit=${PAGE}`,
      );
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const lines = (await res.json()) as LogLine[];
      setStartLine(start);
      setRows(lines);
      setMeta(info);
      lastAnchorRef.current = anchorLine;
    },
    [base, filePath],
  );

  // 滚动到指定行：setAnchor 驱动视图（同步），scrollTop 由下方 useEffect 在
  // DOM 提交后同步（保证 scrollHeight 就绪时设置必然生效）
  const jumpTo = useCallback(
    (line: number) => {
      const seq = ++jumpSeqRef.current;
      // 使 in-flight 滚动加载请求过期：否则跳转前的加载响应（loadSeq 未变）会
      // 在跳转落地后覆盖 rows/startLine，导致视口短暂显示旧窗口。
      // 同时清掉被打断请求遗留的 loading（其 .finally 因 seq 不匹配不再执行，
      // 否则滚动分页加载会被永久禁用）。
      ++loadSeqRef.current;
      setLoading(false);
      jumpingRef.current = true;
      // 数据窗口以命中行为中心加载上下文（fetchRange 用）；
      // 视口锚点 = 命中行本身，确保跳转后命中行立即在视口顶部可见
      // （旧实现 anchor = line - PAGE/2，命中行落在视口下方 250 行处，导致「跳了却看不见」）
      const dataFrom = Math.max(0, line - Math.floor(PAGE / 2));
      setAnchor(line); // 视图立即同步到目标行
      // 同步设置 scrollTop（行高固定、总行数已知，跳转时 scrollHeight 必然就绪），
      // 不依赖 effect 时序 —— 「下一处」等同步调用路径下 effect 可能不触发/被覆盖，
      // 直接设置保证跳转在任何路径都立即生效（下方 useEffect 仅作 DOM 就绪兜底）。
      if (scrollRef.current) {
        scrollRef.current.scrollTop = line * ROW_H;
      }
      void (async () => {
        if (!meta) {
          jumpingRef.current = false; // 无元信息时释放跳转锁，避免滚动被永久忽略
          return;
        }
        try {
          await fetchRange(meta, dataFrom, line);
          if (seq !== jumpSeqRef.current) return; // 已被更新的跳转取代
          setAnchor(line);
        } catch (e) {
          if (seq === jumpSeqRef.current) {
            setError(`跳转失败：${String(e)}`);
          }
        } finally {
          if (seq === jumpSeqRef.current) {
            jumpingRef.current = false;
          }
        }
      })();
    },
    [meta, fetchRange],
  );

  // anchor → scrollTop 同步（React 提交后执行，此时 scrollHeight 已就绪）
  useEffect(() => {
    const el = scrollRef.current;
    if (!el || totalLines === 0) return;
    el.scrollTop = anchor * ROW_H;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [anchor, totalLines]);

  // ---------- 滚动边界自动加载（防竞态：跳转期间跳过 + 请求序号丢弃过期结果） ----------
  useEffect(() => {
    if (!meta || loading || jumpingRef.current) return;
    const first = firstVisible;
    const last = lastVisible;
    const seq = ++loadSeqRef.current;
    // 向上接近已加载区上沿 → 加载更早
    if (first < startLine + 50 && startLine > 0) {
      setLoading(true);
      const newStart = Math.max(0, startLine - PAGE);
      void fetch(`${base}/api/log/read?path=${encodeURIComponent(filePath)}&offset=${newStart}&limit=${startLine - newStart}`)
        .then((r) => r.json() as Promise<LogLine[]>)
        .then((lines) => {
          if (seq !== loadSeqRef.current) return; // 过期结果丢弃
          setRows((prev) => [...lines, ...prev]);
          setStartLine(newStart);
        })
        .catch((e) => {
          if (seq === loadSeqRef.current) setError(`加载失败：${String(e)}`);
        })
        .finally(() => {
          if (seq === loadSeqRef.current) setLoading(false);
        });
    } else if (last > startLine + rows.length - 50 && startLine + rows.length < totalLines) {
      setLoading(true);
      const offset = startLine + rows.length;
      void fetch(`${base}/api/log/read?path=${encodeURIComponent(filePath)}&offset=${offset}&limit=${PAGE}`)
        .then((r) => r.json() as Promise<LogLine[]>)
        .then((lines) => {
          if (seq !== loadSeqRef.current) return;
          setRows((prev) => [...prev, ...lines]);
        })
        .catch((e) => {
          if (seq === loadSeqRef.current) setError(`加载失败：${String(e)}`);
        })
        .finally(() => {
          if (seq === loadSeqRef.current) setLoading(false);
        });
    }
    // 位置记忆（节流保存）
    if (savingTimer.current !== undefined) window.clearTimeout(savingTimer.current);
    savingTimer.current = window.setTimeout(() => {
      const prefs = prefsRef.current;
      prefs[fileKey] = { position: first, highlights };
      try {
        localStorage.setItem(PREFS_KEY, JSON.stringify(prefs));
      } catch {
        /* ignore */
      }
    }, 800);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [firstVisible, lastVisible, startLine, rows.length, totalLines, meta, loading]);

  // ---------- 高亮（荧光笔坐标模型） ----------
  const saveHighlights = (next: Highlight[]) => {
    setHighlights(next);
    const prefs = prefsRef.current;
    prefs[fileKey] = { ...(prefs[fileKey] ?? { position: 0 }), highlights: next };
    try {
      localStorage.setItem(PREFS_KEY, JSON.stringify(prefs));
    } catch {
      /* ignore */
    }
  };

  // 计算当前选中的行号+列坐标（跨行支持）
  const getSelectionRange = useCallback((): {
    startLine: number;
    startCol: number;
    endLine: number;
    endCol: number;
  } | null => {
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0 || sel.isCollapsed) return null;
    const range = sel.getRangeAt(0);
    const startRow = findLogRow(range.startContainer);
    const endRow = findLogRow(range.endContainer);
    if (!startRow || !endRow) return null;
    const startLine = Number(startRow.dataset.line);
    const endLine = Number(endRow.dataset.line);
    if (Number.isNaN(startLine) || Number.isNaN(endLine)) return null;
    const startCol = offsetInLogRow(startRow, range.startContainer, range.startOffset);
    const endCol = offsetInLogRow(endRow, range.endContainer, range.endOffset);
    return { startLine, startCol, endLine, endCol };
  }, []);

  // 手动选中 → 着色
  const paintSelection = (color: string) => {
    const sel = window.getSelection();
    const text = sel?.toString().trim();
    const r = getSelectionRange();
    if (!r) {
      setMsg("请先选中要高亮的文字");
      return;
    }
    if (!text || text.length > 2000) {
      setMsg("选中内容过长或为空");
      return;
    }
    const id = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    saveHighlights([...highlights, { id, ...r, color }]);
    setMsg(`✅ 已高亮 ${r.endLine - r.startLine + 1} 行（${text.slice(0, 20)}…）`);
    sel?.removeAllRanges();
  };

  // 选中 → 还原（删除与选中区域相交的高亮）
  const unpaintSelection = () => {
    const r = getSelectionRange();
    if (!r) {
      setMsg("请先选中要高亮的文字");
      return;
    }
    const before = highlights.length;
    const next = highlights.filter((h) => !highlightIntersects(h, r));
    saveHighlights(next);
    setMsg(before === next.length ? "选中区域没有高亮" : `已还原 ${before - next.length} 处高亮`);
    window.getSelection()?.removeAllRanges();
  };

  // 清除全部高亮
  const clearAllHighlights = () => {
    saveHighlights([]);
    setMsg("已清除全部高亮");
  };

  // 渲染单行：按高亮区间着色（支持跨行覆盖与区间叠加）
  const renderLine = useCallback(
    (lineNo: number, text: string): React.ReactNode => {
      const covering = highlights.filter((h) => h.startLine <= lineNo && h.endLine >= lineNo);
      if (covering.length === 0) return text;
      const ranges: { start: number; end: number; color: string }[] = [];
      for (const h of covering) {
        let start = 0;
        let end = text.length;
        if (h.startLine === lineNo) start = Math.min(h.startCol, text.length);
        if (h.endLine === lineNo) end = Math.min(h.endCol, text.length);
        if (start >= end) continue;
        ranges.push({ start, end, color: h.color });
      }
      if (ranges.length === 0) return text;
      ranges.sort((a, b) => a.start - b.start);
      const nodes: React.ReactNode[] = [];
      let pos = 0;
      ranges.forEach((r, i) => {
        if (r.start > pos) nodes.push(text.slice(pos, r.start));
        nodes.push(
          <mark key={i} className="log-hl" style={{ backgroundColor: r.color }}>
            {text.slice(r.start, r.end)}
          </mark>,
        );
        pos = Math.max(pos, r.end);
      });
      if (pos < text.length) nodes.push(text.slice(pos));
      return nodes;
    },
    [highlights],
  );

  // ---------- 搜索 ----------
  const doSearch = async (dir: "forward" | "backward", fromOverride?: number) => {
    if (!query.trim() || !meta) return;
    setSearching(true);
    setMsg(null);
    try {
      const fromLine = fromOverride ?? Math.max(0, lastAnchorRef.current);
      const res = await fetch(
        `${base}/api/log/search?path=${encodeURIComponent(filePath)}&query=${encodeURIComponent(query.trim())}&from_line=${fromLine}&direction=${dir}&limit=200`,
      );
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const r = (await res.json()) as LogSearchResult;
      if (r.hits.length === 0) {
        setSearchState(null);
        setMsg(r.end_reached ? "未找到更多匹配" : "未找到匹配");
      } else {
        setSearchState({ hits: r.hits, idx: 0 });
        lastAnchorRef.current = r.hits[0].line;
        jumpTo(r.hits[0].line);
        setMsg(`找到 ${r.hits.length} 处，已跳转到第 ${r.hits[0].line + 1} 行`);
      }
    } catch (e) {
      setMsg(`搜索失败：${String(e)}`);
    } finally {
      setSearching(false);
    }
  };

  const nextHit = () => {
    if (!searchState) return;
    const idx = searchState.idx + 1;
    if (idx < searchState.hits.length) {
      const hit = searchState.hits[idx];
      setSearchState({ ...searchState, idx });
      lastAnchorRef.current = hit.line;
      jumpTo(hit.line);
      setMsg(`已跳转到第 ${hit.line + 1} 行（${idx + 1}/${searchState.hits.length}）`);
    } else {
      // 本批已到末尾：从最后命中行之后/之前自动继续搜索
      setMsg("已到本批末尾，继续搜索…");
      const from =
        direction === "forward"
          ? lastAnchorRef.current + 1
          : Math.max(0, lastAnchorRef.current - 1);
      void doSearch(direction, from);
    }
  };

  // ---------- 跳转 / 刷新 / 复制 ----------
  const doGoto = () => {
    const n = Number(gotoLine);
    if (!Number.isInteger(n) || n < 1 || n > totalLines) {
      setMsg(`行号超出范围（1-${totalLines.toLocaleString()}）`);
      return;
    }
    jumpTo(n - 1);
    setMsg(`已跳转到第 ${n} 行`);
  };

  // 重新加载文件（日志追加后刷新），保持当前视口
  const reload = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await fetch(`${base}/api/log/open?path=${encodeURIComponent(filePath)}`);
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const info = (await res.json()) as LogOpenInfo;
      setMeta(info);
      await fetchRange(info, startLine, lastAnchorRef.current);
      setMsg("已刷新");
    } catch (e) {
      setError(`刷新失败：${String(e)}`);
    } finally {
      setLoading(false);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [base, filePath, startLine]);

  const copySelection = async () => {
    const text = window.getSelection()?.toString();
    if (!text) {
      setMsg("请先选中要复制的内容");
      return;
    }
    try {
      await navigator.clipboard.writeText(text);
      setMsg(`✅ 已复制 ${text.length} 字符`);
    } catch {
      setMsg("复制失败");
    }
  };

  // ---------- 键盘快捷键：Ctrl+F 搜索、Ctrl+G 跳行、F5 刷新 ----------
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey && e.key.toLowerCase() === "f") {
        e.preventDefault();
        queryRef.current?.focus();
      } else if (e.ctrlKey && e.key.toLowerCase() === "g") {
        e.preventDefault();
        gotoRef.current?.focus();
        gotoRef.current?.select();
      } else if (e.key === "F5") {
        e.preventDefault();
        void reload();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [reload]);

  // ---------- 备份（整文件到备份目录） ----------
  const backup = async () => {
    if (!meta) return;
    try {
      const destDir = localStorage.getItem("lanbox.logBackupDir") ?? "";
      await invoke("start_download", {
        ip: device.ip,
        httpPort: device.http_port,
        filePath,
        fileName,
        totalSize: meta.total_size,
        destDir,
      });
      setMsg("✅ 已加入备份队列（完整文件），完成后在传输面板查看");
    } catch (e) {
      setMsg(`备份失败：${String(e)}`);
    }
  };

  return (
    <div className="log-viewer">
      <header className="panel-header">
        <button className="btn small-btn" onClick={onClose}>← 返回</button>
        <h2 title={`${device.display_name} · ${filePath}`}>{fileName}</h2>
        <code className="panel-ip">
          {meta ? `${meta.total_lines.toLocaleString()} 行 · ${formatBytes(meta.total_size)}` : "加载中…"}
        </code>
        <span className="crumb-spacer" />
        <button className="btn small-btn" onClick={() => void backup()} title="整文件备份到备份目录">
          备份
        </button>
      </header>

      {/* 工具栏：搜索 + 高亮 */}
      <div className="log-toolbar">
        <div className="row">
          <input
            ref={queryRef}
            className="text-input log-query"
            placeholder="搜索关键字（大小写不敏感）"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && void doSearch(direction)}
          />
          <button
            className={`mini-btn${direction === "forward" ? " on" : ""}`}
            title="正向查找（向下）"
            onClick={() => { setDirection("forward"); void doSearch("forward"); }}
            disabled={searching}
          >
            ↓ 向下
          </button>
          <button
            className={`mini-btn${direction === "backward" ? " on" : ""}`}
            title="逆向查找（向上）"
            onClick={() => { setDirection("backward"); void doSearch("backward"); }}
            disabled={searching}
          >
            ↑ 向上
          </button>
          <button className="mini-btn" onClick={nextHit} disabled={!searchState || searching}>
            下一处
          </button>
          {searchState && (
            <span className="muted small">
              {searchState.idx + 1}/{searchState.hits.length}
            </span>
          )}
        </div>
        <div className="row">
          <span className="muted small">高亮：选中文字后点颜色</span>
          {COLORS.map((c) => (
            <button
              key={c}
              className="hl-color"
              style={{ backgroundColor: c }}
              onMouseDown={(e) => e.preventDefault()} // 防止点击清除文本选区
              onClick={() => paintSelection(c)}
              title={`高亮选中文字为 ${c}`}
            />
          ))}
          <button
            className="mini-btn"
            onMouseDown={(e) => e.preventDefault()}
            onClick={unpaintSelection}
            title="选中已高亮的文字，点击还原为普通文字"
          >
            还原选中
          </button>
          <button
            className="mini-btn"
            onClick={clearAllHighlights}
            disabled={highlights.length === 0}
            title="清除本文件全部高亮"
          >
            清除全部
          </button>
          <button
            className="mini-btn"
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => void copySelection()}
            title="复制选中内容"
          >
            复制选中
          </button>
          {highlights.length > 0 && (
            <span className="muted small">已设 {highlights.length} 条高亮</span>
          )}
        </div>
        <div className="row">
          <span className="muted small">跳转行号</span>
          <input
            ref={gotoRef}
            className="text-input goto-input"
            value={gotoLine}
            onChange={(e) => setGotoLine(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && doGoto()}
            placeholder={`1-${totalLines.toLocaleString()}`}
          />
          <button className="mini-btn" onClick={doGoto}>跳转</button>
          <button className="mini-btn" onClick={() => void reload()} disabled={loading}>
            {loading ? "加载中…" : "🔄 刷新"}
          </button>
          <span className="muted small">Ctrl+F 搜索 · Ctrl+G 跳转 · F5 刷新</span>
        </div>
      </div>

      {error && <p className="panel-error">{error}</p>}
      {msg && <p className="panel-msg">{msg}</p>}

      {/* 虚拟滚动日志区（anchor 驱动：跳转 setAnchor 同步生效，onScroll 反向同步） */}
      <div
        ref={scrollRef}
        className="log-scroll"
        onScroll={() => {
          const el = scrollRef.current;
          if (!el) return;
          if (jumpingRef.current) return; // 跳转期间忽略 scroll 事件，防止覆盖 anchor
          const newAnchor = Math.max(0, Math.floor(el.scrollTop / ROW_H));
          setAnchor((prev) => {
            // 防御：滚动条异常归零（scrollTop=0 但视图远离顶部）时保持 anchor
            if (newAnchor === 0 && prev > 5) return prev;
            return newAnchor;
          });
        }}
      >
        <div style={{ height: totalLines * ROW_H, position: "relative" }}>
          {Array.from({ length: lastVisible - firstVisible + 1 }, (_, i) => firstVisible + i).map(
            (lineNo) => {
              const row =
                lineNo >= startLine && lineNo < startLine + rows.length
                  ? rows[lineNo - startLine]
                  : null;
              const isHit = searchState?.hits[searchState.idx]?.line === lineNo;
              const isSearchHit = hitLines.has(lineNo);
              return (
                <div
                  key={lineNo}
                  className={`log-row${isHit ? " hit" : ""}${isSearchHit ? " search-hit" : ""}`}
                  data-line={lineNo}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    height: ROW_H,
                    transform: `translateY(${lineNo * ROW_H}px)`,
                  }}
                >
                  <span className="log-line-no">{lineNo + 1}</span>
                  <span className="log-text">{row ? renderLine(lineNo, row.text) : "…"}</span>
                </div>
              );
            },
          )}
        </div>
      </div>

      {/* 状态栏 */}
      <footer className="log-status">
        <span>
          {firstVisible + 1}-{lastVisible + 1} / {totalLines.toLocaleString()} 行
        </span>
        <span>{formatBytes(meta?.total_size ?? 0)}</span>
        {searchState && (
          <span>
            命中 {searchState.idx + 1} / {searchState.hits.length}
          </span>
        )}
        {loading && <span className="muted">加载中…</span>}
      </footer>
    </div>
  );
}
