import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { enable, disable, isEnabled } from "@tauri-apps/plugin-autostart";
import { useLandropStatus } from "../../hooks/useLandropStatus";
import { SHARED_FOLDER_KEY, SERVER_STOPPED_KEY } from "../../constants";
import { DOWNLOAD_DIR_KEY, LOG_BACKUP_DIR_KEY } from "../../constants";

/** 本机 LanDrop 面板：管理多个共享目录（添加/移除）、启停服务、查看状态。 */
export function LocalPanel() {
  const status = useLandropStatus();
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const [ips, setIps] = useState<string[]>([]);
  const [downloadDir, setDownloadDir] = useState<string>(() => {
    try {
      return localStorage.getItem(DOWNLOAD_DIR_KEY) ?? "";
    } catch {
      return "";
    }
  });
  const [backupDir, setBackupDir] = useState<string>(() => {
    try {
      return localStorage.getItem(LOG_BACKUP_DIR_KEY) ?? "";
    } catch {
      return "";
    }
  });
  const [quickUrl, setQuickUrl] = useState<string | null>(null);
  const [autostart, setAutostart] = useState(false);
  const folders = status?.shared_folders ?? [];

  // 获取本机 IP（一次性）
  useEffect(() => {
    invoke<string[]>("get_local_ips")
      .then(setIps)
      .catch(() => {});
  }, []);

  // 读取系统级开机自启状态（tauri-plugin-autostart 持久化在系统注册表/LaunchAgent）
  useEffect(() => {
    isEnabled()
      .then(setAutostart)
      .catch(() => {});
  }, []);

  const toggleAutostart = async () => {
    try {
      if (autostart) {
        await disable();
        setAutostart(false);
        setMsg("已关闭开机自动启动");
      } else {
        await enable();
        setAutostart(true);
        setMsg("✅ 已开启开机自动启动（随系统启动 LanBox）");
      }
    } catch (e) {
      setMsg(`❌ ${String(e)}`);
    }
  };

  const copyIp = async (ip: string) => {
    try {
      await navigator.clipboard.writeText(ip);
      setMsg(`✅ 已复制 IP：${ip}`);
    } catch {
      setMsg(`复制失败（${ip}），请手动复制`);
    }
  };

  const pickDownloadDir = async () => {
    try {
      const dir = await open({
        directory: true,
        title: "选择下载保存目录",
      });
      if (typeof dir !== "string" || !dir) return;
      localStorage.setItem(DOWNLOAD_DIR_KEY, dir);
      setDownloadDir(dir);
      setMsg(`✅ 下载目录已设置为：${dir}`);
    } catch {
      /* 取消 */
    }
  };

  const pickBackupDir = async () => {
    try {
      const dir = await open({
        directory: true,
        title: "选择日志备份目录",
      });
      if (typeof dir !== "string" || !dir) return;
      localStorage.setItem(LOG_BACKUP_DIR_KEY, dir);
      setBackupDir(dir);
      setMsg(`✅ 日志备份目录已设置为：${dir}`);
    } catch {
      /* 取消 */
    }
  };

  // 快传：选择本机任意文件，生成浏览器下载链接（对方无需安装 LanBox）
  const quickServe = async () => {
    try {
      const files = await open({
        multiple: true,
        title: "选择要分享的文件（可多选）",
      });
      if (!files || files.length === 0) return;
      const paths = Array.isArray(files) ? files : [files];
      const info = await invoke<{ url: string }>("quick_serve_start", {
        paths,
      });
      setQuickUrl(info.url);
      setMsg("✅ 快传已启动，链接可发给任何人");
    } catch (e) {
      setMsg(`❌ ${String(e)}`);
    }
  };

  const stopQuick = async () => {
    try {
      await invoke("quick_serve_stop");
    } catch {
      /* ignore */
    }
    setQuickUrl(null);
    setMsg("快传已停止");
  };

  const copyQuickUrl = async () => {
    if (!quickUrl) return;
    try {
      await navigator.clipboard.writeText(quickUrl);
      setMsg("✅ 快传链接已复制");
    } catch {
      setMsg(`请手动复制：${quickUrl}`);
    }
  };

  // 同步 localStorage（path 数组），供下次启动自动恢复
  useEffect(() => {
    if (!status) return;
    const paths = folders.map((f) => f.path);
    localStorage.setItem(SHARED_FOLDER_KEY, JSON.stringify(paths));
  }, [status, folders]);

  const addFolder = async () => {
    try {
      const dir = await open({
        directory: true,
        title: "选择要共享的文件夹",
      });
      if (typeof dir !== "string" || !dir) return; // 用户取消
      setBusy(true);
      setMsg(null);
      try {
        const name = await invoke<string>("set_shared_folder", { path: dir });
        // 服务未运行时自动启动，减少一步操作
        if (!status?.running) {
          try {
            await invoke("start_landrop");
            setMsg(`✅ 已添加「${name}」，服务已启动`);
          } catch (e) {
            setMsg(`已添加「${name}」，但服务启动失败：${String(e)}`);
          }
        } else {
          setMsg(`✅ 已添加「${name}」`);
        }
      } catch (e) {
        setMsg(`❌ ${String(e)}`);
      } finally {
        setBusy(false);
      }
    } catch {
      /* 对话框异常忽略 */
    }
  };

  const removeFolder = async (name: string) => {
    setBusy(true);
    setMsg(null);
    try {
      await invoke("remove_shared_folder", { name });
      setMsg(`已移除「${name}」`);
    } catch (e) {
      setMsg(`❌ ${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const toggleServer = async () => {
    setBusy(true);
    setMsg(null);
    try {
      if (status?.running) {
        await invoke("stop_landrop");
        // 记录用户主动停止：下次启动不再自动共享（直到再次手动启动）
        localStorage.setItem(SERVER_STOPPED_KEY, "1");
        setMsg("服务已停止（下次启动不会自动恢复共享，如需请手动启动）");
      } else {
        await invoke("start_landrop");
        localStorage.removeItem(SERVER_STOPPED_KEY);
        setMsg("✅ 服务已启动");
      }
    } catch (e) {
      setMsg(`❌ ${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="local-panel">
      <header className="panel-header">
        <h2>本机 LanDrop</h2>
        <span className={`status-dot ${status?.running ? "online" : "offline"}`} />
      </header>

      <section className="card">
        <h3>共享目录（可添加多个）</h3>
        {folders.length === 0 ? (
          <p className="muted small">尚未添加共享目录。对方设备将按目录名看到并选择下载。</p>
        ) : (
          <ul className="root-list">
            {folders.map((f) => (
              <li key={f.name} className="root-item">
                <span className="root-name" title={f.path}>
                  {f.name}
                </span>
                <code className="root-path" title={f.path}>
                  {f.path}
                </code>
                <button
                  className="mini-btn danger"
                  onClick={() => void removeFolder(f.name)}
                  disabled={busy}
                >
                  移除
                </button>
              </li>
            ))}
          </ul>
        )}
        <div className="row" style={{ marginTop: 10 }}>
          <button className="btn" onClick={() => void addFolder()} disabled={busy}>
            ＋ 添加目录…
          </button>
        </div>
        <p className="muted small">
          对方设备第一层会列出各目录（按目录名区分）。设置自动保存，下次启动自动生效。
        </p>
      </section>

      <section className="card">
        <h3>快传（发给未装 LanBox 的人）</h3>
        {quickUrl ? (
          <div className="quick-box">
            <code className="folder-path" title={quickUrl}>
              {quickUrl}
            </code>
            <div className="row">
              <button className="btn small-btn primary" onClick={() => void copyQuickUrl()}>
                复制链接
              </button>
              <button className="btn small-btn" onClick={() => void stopQuick()}>
                停止快传
              </button>
            </div>
          </div>
        ) : (
          <div className="row">
            <button className="btn" onClick={() => void quickServe()}>
              选择文件并生成链接…
            </button>
          </div>
        )}
        <p className="muted small">
          选择本机任意文件，生成浏览器下载链接；对方打开链接即可下载，无需安装
          LanBox。可多选，链接在停止前一直有效。
        </p>
      </section>

      <section className="card">
        <h3>日志备份目录</h3>
        <div className="row">
          <code className="folder-path" title={backupDir || undefined}>
            {backupDir || "（默认系统下载目录）"}
          </code>
          <button className="btn" onClick={() => void pickBackupDir()}>
            选择目录…
          </button>
        </div>
        <p className="muted small">日志查看器中「备份」按钮保存整文件的目录。</p>
      </section>

      <section className="card">
        <h3>下载保存目录</h3>
        <div className="row">
          <code className="folder-path" title={downloadDir || undefined}>
            {downloadDir || "（默认系统下载目录）"}
          </code>
          <button className="btn" onClick={() => void pickDownloadDir()}>
            选择目录…
          </button>
        </div>
        <p className="muted small">从其他设备下载的文件保存位置；留空使用系统下载目录。</p>
      </section>

      <section className="card">
        <h3>本机 IP（点击复制）</h3>        {ips.length === 0 ? (
          <p className="muted small">未检测到网卡 IP</p>
        ) : (
          <div className="ip-list">
            {ips.map((ip) => (
              <button
                key={ip}
                className="ip-chip"
                title="点击复制"
                onClick={() => void copyIp(ip)}
              >
                {ip}
              </button>
            ))}
          </div>
        )}
        <p className="muted small">对方设备列表会直接显示你的 IP，也可在此快速复制。</p>
      </section>

      <section className="card">
        <h3>文件服务</h3>
        <div className="row">
          <button className="btn primary" onClick={() => void toggleServer()} disabled={busy}>
            {status?.running ? "停止服务" : "启动服务"}
          </button>
          <span className="muted small">
            {status?.running ? `运行中 · 端口 ${status.port}` : "未运行"}
          </span>
        </div>
        <p className="muted small">关闭窗口后应用驻留托盘，服务持续可用。</p>
        <label className="row" style={{ marginTop: 10, cursor: "pointer", gap: 8 }}>
          <input
            type="checkbox"
            checked={autostart}
            onChange={() => void toggleAutostart()}
          />
          <span className="small">开机自动启动（随系统启动 LanBox）</span>
        </label>
      </section>

      {msg && <p className="panel-msg">{msg}</p>}
    </div>
  );
}
