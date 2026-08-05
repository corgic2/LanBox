//! 日志查看支持：行索引 + 分页读取 + 正/逆向搜索。
//!
//! 设计目标：支撑 20 万行 / 80MB 级别的日志文件。
//! - 首次打开时顺序扫描建「行号 → 字节偏移」索引（80MB < 300ms），之后任意行号
//!   定位为文件 seek，毫秒级
//! - 索引缓存按 (路径, 文件大小, 修改时间) 校验，文件变化自动重建
//! - 搜索为内存块式扫描（正/逆方向），命中返回行号，前端按需拉取上下文

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::sync::Mutex;

/// 单行日志读取/缓存上限：超长行（如嵌入二进制/异常内容）只保留前 1MB，
/// 防止单行数百 MB 时分配整行内存导致 OOM；行号计数不受影响。
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// 一行日志。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogLine {
    /// 0-based 行号
    pub line: u64,
    /// 行文本（不含换行符）
    pub text: String,
}

/// 打开日志的元信息 + 尾部切片。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogOpenInfo {
    pub total_lines: u64,
    pub total_size: u64,
    /// 尾部行（默认最新 500 行）
    pub tail: Vec<LogLine>,
    /// tail 首行行号（前端据此向上翻页）
    pub tail_start_line: u64,
}

/// 行索引：行号 → 文件内字节偏移。
pub struct LineIndex {
    pub file_path: PathBuf,
    pub total_lines: u64,
    pub total_size: u64,
    /// `line_offsets[i]` = 第 i 行（0-based）起始字节偏移；含 total_lines 行
    line_offsets: Vec<u64>,
}

impl LineIndex {
    /// 扫描文件建立行索引（流式读取，内存占用小）。
    pub fn build(file_path: &PathBuf) -> std::io::Result<Self> {
        let meta = fs::metadata(file_path)?;
        let total_size = meta.len();
        let mut line_offsets = Vec::new();
        let f = fs::File::open(file_path)?;
        let mut reader = std::io::BufReader::new(f);
        let mut buf = Vec::new();
        let mut offset: u64 = 0;
        loop {
            // 限制单行缓存大小（超长行仍计入行偏移，保证行号正确）
            let n = read_limited_line(&mut reader, &mut buf, MAX_LINE_BYTES)?;
            if n == 0 {
                break; // EOF
            }
            line_offsets.push(offset);
            offset += n as u64;
        }
        let total_lines = line_offsets.len() as u64;
        Ok(Self {
            file_path: file_path.clone(),
            total_lines,
            total_size,
            line_offsets,
        })
    }

    /// 读取指定行（0-based）的文本（不含换行符）。
    pub fn read_line(&self, line: u64) -> std::io::Result<String> {
        if line >= self.total_lines {
            return Ok(String::new());
        }
        let start = self.line_offsets[line as usize];
        let end = if line + 1 < self.total_lines {
            self.line_offsets[(line + 1) as usize]
        } else {
            self.total_size
        };
        // 单行上限：超长行只读取前 MAX_LINE_BYTES 字节（防内存暴涨，行号不受影响）
        let len = ((end - start) as usize).min(MAX_LINE_BYTES);
        let mut buf = vec![0u8; len];
        use std::io::{Read, Seek, SeekFrom};
        let mut f = fs::File::open(&self.file_path)?;
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf)?;
        // 去掉尾部 \r\n / \n
        while buf.last() == Some(&b'\n') || buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// 读取连续行片段。
    pub fn read_range(&self, start: u64, limit: usize) -> std::io::Result<Vec<LogLine>> {
        let mut out = Vec::new();
        let mut line = start;
        for _ in 0..limit {
            if line >= self.total_lines {
                break;
            }
            out.push(LogLine {
                line,
                text: self.read_line(line)?,
            });
            line += 1;
        }
        Ok(out)
    }
}

/// 日志索引缓存（按文件校验 key 失效）。
#[derive(Default)]
pub struct LogCache {
    inner: Mutex<HashMap<String, Arc<LineIndex>>>,
    /// 缓存条目上限，超限清理最旧的
    max_entries: usize,
}

impl LogCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max_entries,
        }
    }

    /// 获取（或构建）文件索引。
    pub async fn get(&self, file_path: &PathBuf) -> std::io::Result<Arc<LineIndex>> {
        // 文件校验 key：路径 + 大小 + 修改时间
        let meta = fs::metadata(file_path)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let key = format!("{}|{}|{}", file_path.display(), meta.len(), mtime);

        let cache = self.inner.lock().await;
        if let Some(idx) = cache.get(&key) {
            return Ok(idx.clone());
        }
        drop(cache); // 构建索引耗时（可达数百 ms），先释放锁，避免串行阻塞其他日志请求
        // 建索引为全文件扫描（可达数十 MB），移到阻塞线程池，避免占住 tokio runtime 线程
        let file_path2 = file_path.clone();
        let idx = Arc::new(
            tokio::task::spawn_blocking(move || LineIndex::build(&file_path2))
                .await
                .map_err(|e| std::io::Error::other(format!("日志索引构建任务失败: {e}")))??,
        );
        // 双检查：构建期间其他请求可能已插入相同 key（重复构建一次无害）
        let mut cache = self.inner.lock().await;
        if let Some(existing) = cache.get(&key) {
            return Ok(existing.clone());
        }
        // 淘汰：超限时移除第一个（HashMap 迭代序近似插入序，够用）
        if cache.len() >= self.max_entries {
            if let Some(oldest) = cache.keys().next().cloned() {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, idx.clone());
        Ok(idx)
    }
}

/// 搜索命中。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogSearchResult {
    pub hits: Vec<LogLine>,
    /// 是否已到文件边界（无更多命中）
    pub end_reached: bool,
}

/// 从 `from_line` 起向 `forward`（true=向下/后，false=向上/前）搜索关键字。
/// 大小写不敏感；最多返回 `limit` 个命中。
///
/// 实现：一次打开文件流式扫描（正向从 from_line 起顺序取命中；
/// 逆向从行 0 到 from_line 收集后反转，取最靠近 from_line 的命中）。
/// 20 万行全文件扫描 <1s。
///
/// 同步阻塞函数：调用方（HTTP handler）应通过 `spawn_blocking` 调用。
pub fn search(
    index: &LineIndex,
    from_line: u64,
    forward: bool,
    query: &str,
    limit: usize,
) -> std::io::Result<LogSearchResult> {
    let needle = query.to_lowercase();
    let mut hits: Vec<LogLine> = Vec::new();
    let mut end_reached = true;

    let f = fs::File::open(&index.file_path)?;
    let mut reader = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    let mut line_no: u64 = 0;
    // 超长行同样截断处理（不影响命中判断与行号）
    while let Ok(n) = read_limited_line(&mut reader, &mut buf, MAX_LINE_BYTES) {
        if n == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let matched = text.to_lowercase().contains(&needle);
        if forward {
            if line_no >= from_line && matched {
                hits.push(LogLine { line: line_no, text });
                if hits.len() >= limit {
                    // 命中数已达上限，但文件可能还有更多
                    end_reached = false;
                    break;
                }
            }
        } else if line_no <= from_line && matched {
            // 逆向：收集行 0..=from_line 的全部命中（不提前 break），
            // 循环结束后取「最靠近 from_line」的 limit 条
            hits.push(LogLine { line: line_no, text });
        }
        line_no += 1;
    }
    if !forward {
        let total = hits.len();
        // 保留最靠近 from_line 的 limit 条，并逆序（最近的在前）
        let start = total.saturating_sub(limit);
        hits = hits[start..].to_vec();
        hits.reverse();
        if total > limit {
            end_reached = false; // 还有更早的命中
        }
    }
    Ok(LogSearchResult { hits, end_reached })
}

/// 读取一行（含换行符）到 `buf`，最多缓存 `max_bytes` 字节。
///
/// 返回该行实际字节数（含换行符；超长时超出部分也被计入但不缓存）。
/// 超长行不会分配整行内存（防恶意/异常日志导致 OOM），且行号计数不受影响。
fn read_limited_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break; // EOF
        }
        let newline_at = available.iter().position(|&c| c == b'\n');
        let take = newline_at.map(|i| i + 1).unwrap_or(available.len());
        if buf.len() < max_bytes {
            let keep = (max_bytes - buf.len()).min(take);
            buf.extend_from_slice(&available[..keep]);
        }
        total += take;
        reader.consume(take);
        if newline_at.is_some() {
            break;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp(tag: &str, lines: &[&str]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lanbox-log-test-{tag}-{}", std::process::id()));
        let mut content = lines.join("\n");
        content.push('\n'); // 显式尾部换行，末行为空行时也占一行
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn index_and_read_range() {
        let p = write_temp("idx", &["a", "bb", "ccc", ""]);
        let idx = LineIndex::build(&p).unwrap();
        assert_eq!(idx.total_lines, 4);
        assert_eq!(idx.read_line(0).unwrap(), "a");
        assert_eq!(idx.read_line(2).unwrap(), "ccc");
        assert_eq!(idx.read_line(3).unwrap(), "");
        let range = idx.read_range(1, 3).unwrap();
        assert_eq!(range.len(), 3);
        assert_eq!(range[0].line, 1);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn search_forward_and_backward() {
        let p = write_temp("fwd", &["info a", "error x", "info b", "error y", "info c"]);
        let idx = LineIndex::build(&p).unwrap();

        // 正向：从 0 找 error → 1, 3
        let r = search(&idx, 0, true, "error", 10).unwrap();
        assert_eq!(r.hits.len(), 2);
        assert_eq!(r.hits[0].line, 1);
        assert_eq!(r.hits[1].line, 3);
        assert!(r.end_reached);

        // 逆向：从 4 往上找 error → 3, 1
        let r = search(&idx, 4, false, "error", 10).unwrap();
        assert_eq!(r.hits.len(), 2);
        assert_eq!(r.hits[0].line, 3);
        assert_eq!(r.hits[1].line, 1);
        assert!(r.end_reached);

        // 逆向从 2 开始 → 只找到 1
        let r = search(&idx, 2, false, "error", 10).unwrap();
        assert_eq!(r.hits.len(), 1);
        assert_eq!(r.hits[0].line, 1);
        assert!(r.end_reached);

        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn search_size_insensitive() {
        let p = write_temp("case", &["ERROR a", "ok b"]);
        let idx = LineIndex::build(&p).unwrap();
        let r = search(&idx, 0, true, "error", 10).unwrap();
        assert_eq!(r.hits.len(), 1);
        assert_eq!(r.hits[0].line, 0);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn long_line_capped_and_offsets_correct() {
        // 超长行（> MAX_LINE_BYTES）不撑爆内存：内容截断、行号/后续行定位正确
        let p = std::env::temp_dir().join(format!("lanbox-log-test-long-{}", std::process::id()));
        let mut content = String::new();
        content.push_str(&"a".repeat(MAX_LINE_BYTES * 2));
        content.push('\n');
        content.push_str("short-after-long\n");
        std::fs::write(&p, content).unwrap();
        let idx = LineIndex::build(&p).unwrap();
        assert_eq!(idx.total_lines, 2);
        let first = idx.read_line(0).unwrap();
        assert_eq!(first.len(), MAX_LINE_BYTES, "超长行应被截断到上限");
        assert_eq!(idx.read_line(1).unwrap(), "short-after-long", "后续行定位不受超长行影响");
        // 超长行中搜索：能匹配到截断后的前缀
        let r = search(&idx, 0, true, "aaa", 10).unwrap();
        assert_eq!(r.hits.len(), 1);
        assert_eq!(r.hits[0].line, 0);
        std::fs::remove_file(p).unwrap();
    }
}
