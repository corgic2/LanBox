// 与 src-tauri 侧 serde 结构一一对应的共享类型。

/** 设备列表项（get_peers 返回值，对应 Rust PeerInfo） */
export interface PeerInfo {
  id: string;
  /** 设备原始名（广播中的 name） */
  name: string;
  /** 显示名（同名冲突时自动追加 -2、-3） */
  display_name: string;
  ip: string;
  /** LanDrop HTTP 端口，0 表示未启动 */
  http_port: number;
  version: string;
  /** 设备启用的工具 ID 列表 */
  tools: string[];
  /** 是否本机 */
  is_self: boolean;
  /** 是否在线（超时时间内收到过广播） */
  online: boolean;
}

/** 共享根目录信息（get_shared_folders / get_landrop_status 返回值） */
export interface SharedRootInfo {
  /** 根名（路径参数首段，用于多目录区分） */
  name: string;
  path: string;
}

/** LanDrop 工具状态（get_landrop_status 返回值） */
export interface LandropStatus {
  running: boolean;
  port: number | null;
  shared_folders: SharedRootInfo[];
}

/** 文件树节点（GET /api/tree 返回值） */
export interface FileNode {
  name: string;
  /** 相对共享根的路径（/ 分隔） */
  path: string;
  size: number;
  is_dir: boolean;
  /** Unix 秒 */
  modified: number;
}

/** 传输状态（与 Rust TransferStatus 对应） */
export type TransferStatus =
  | "pending"
  | "downloading"
  | "paused"
  | "completed"
  | "cancelled"
  | "error";

/** 日志行（/api/log 系列返回值） */
export interface LogLine {
  /** 0-based 行号 */
  line: number;
  text: string;
}

/** 打开日志返回（/api/log/open） */
export interface LogOpenInfo {
  total_lines: number;
  total_size: number;
  tail: LogLine[];
  tail_start_line: number;
}

/** 搜索命中（/api/log/search） */
export interface LogSearchResult {
  hits: LogLine[];
  end_reached: boolean;
}

/** 传输任务（get_transfers / transfer-progress 事件负载） */
export interface TransferInfo {
  id: string;
  device_name: string;
  /** 源设备 IP（供历史记录重传） */
  device_ip: string;
  /** 源设备 HTTP 端口 */
  device_port: number;
  file_name: string;
  file_path: string;
  total_size: number;
  downloaded: number;
  status: TransferStatus;
  speed_bps: number;
  error: string | null;
  dest_path: string;
}
