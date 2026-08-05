/** 展示格式化工具 */

/** 字节数 → 人类可读（B/KB/MB/GB） */
export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "-";
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n;
  let i = -1;
  do {
    v /= 1024;
    i += 1;
  } while (v >= 1024 && i < units.length - 1);
  return `${v.toFixed(v >= 100 ? 0 : 1)} ${units[i]}`;
}

/** 字节/秒 → 人类可读速度 */
export function formatSpeed(bps: number): string {
  if (!bps || bps <= 0) return "-";
  return `${formatBytes(bps)}/s`;
}

/** Unix 秒 → 本地日期字符串 */
export function formatDate(ts: number): string {
  if (!ts) return "-";
  const d = new Date(ts * 1000);
  const pad = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** 剩余时间（秒）→ 人类可读 */
export function formatEta(remainingBytes: number, speedBps: number): string {
  if (remainingBytes <= 0 || speedBps <= 0) return "-";
  const secs = remainingBytes / speedBps;
  if (secs < 60) return `${Math.ceil(secs)}s`;
  const m = Math.floor(secs / 60);
  const s = Math.ceil(secs % 60);
  return `${m}m${s}s`;
}

/** 进度百分比（0-100，取整） */
export function progressPercent(downloaded: number, total: number): number {
  if (total <= 0) return 0;
  return Math.min(100, Math.round((downloaded / total) * 100));
}
