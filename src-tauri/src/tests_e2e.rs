//! 端到端集成测试：本地启动真实 LanDrop HTTP 服务，验证文件树（多根）、
//! Range 语义、路径越界防护、ZIP 打包，以及 TransferManager 的真实下载/暂停/恢复链路。
//!
//! 多根语义：路径参数首段为共享根名，如 `path=docs/a.txt` 中 `docs` 为根名。
//!
//! 运行：cd src-tauri && cargo test

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::tools::landrop::server::{self, SharedRoot};
use crate::transfer::{TransferInfo, TransferManager, TransferStatus};

const TEST_FILE_SIZE: usize = 5 * 1024 * 1024; // 5MB
/// 暂停测试专用：需要足够大，确保暂停发生在完成前
const BIG_TEST_FILE_SIZE: usize = 64 * 1024 * 1024; // 64MB
/// 测试共享根名（路径参数首段）
const ROOT: &str = "share";

/// 测试用空 emitter（传输层事件注入点）。
fn noop_emitter() -> Arc<dyn Fn(&TransferInfo) + Send + Sync> {
    Arc::new(|_| {})
}

/// 单根服务（测试常用）。
fn one_root(dir: &PathBuf) -> Vec<SharedRoot> {
    vec![SharedRoot {
        name: ROOT.to_string(),
        path: dir.clone(),
    }]
}

/// 生成确定性内容的测试文件（内容模式 = i % 251）。
fn make_test_file(dir: &PathBuf, name: &str, size: usize) {
    let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join(name), bytes).unwrap();
}

/// 临时共享目录（每次测试独立，结束清理）。
fn temp_share(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lanbox-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 等待任务进入指定状态（超时 10s）。
async fn wait_status(mgr: &TransferManager, id: &str, status: TransferStatus) {
    for _ in 0..100 {
        let snap = mgr.snapshot().await;
        if let Some(t) = snap.iter().find(|t| t.id == id) {
            if t.status == status {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("等待任务 {id} 进入 {status:?} 超时");
}

#[tokio::test]
async fn server_tree_range_and_traversal() {
    let dir = temp_share("server");
    make_test_file(&dir, "report.pdf", TEST_FILE_SIZE);
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    make_test_file(&dir.join("docs"), "note.txt", 100);

    let (_, mut handle) = server::start(
        one_root(&dir),
        8875,
        Arc::new(server::Stats::default()),
    )
    .unwrap();
    let base = format!("http://127.0.0.1:{}", handle.port);
    let client = reqwest::Client::new();

    // /api/tree 空路径：根列表层，应包含共享根
    let resp = client
        .get(format!("{base}/api/tree?path="))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    let roots: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(roots, vec![ROOT], "根列表应只有 {ROOT}: {roots:?}");

    // 进入根：文件树
    let resp = client
        .get(format!("{base}/api/tree?path={ROOT}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    let names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"report.pdf"), "根内应含 report.pdf: {names:?}");
    assert!(names.contains(&"docs"), "根内应含 docs: {names:?}");

    // 子目录懒加载
    let resp = client
        .get(format!("{base}/api/tree?path={ROOT}/docs"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json.as_array().unwrap()[0]["name"], "note.txt");

    // /api/file 全量（200）
    let resp = client
        .get(format!("{base}/api/file?path={ROOT}/report.pdf"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.len(), TEST_FILE_SIZE);
    assert_eq!(body[0], 0);
    assert_eq!(body[TEST_FILE_SIZE - 1], ((TEST_FILE_SIZE - 1) % 251) as u8);

    // Range：前 100 字节（206 + Content-Range）
    let resp = client
        .get(format!("{base}/api/file?path={ROOT}/report.pdf"))
        .header("Range", "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(
        resp.headers()["content-range"],
        format!("bytes 0-99/{TEST_FILE_SIZE}")
    );
    assert_eq!(resp.bytes().await.unwrap().len(), 100);

    // Range：从 2MB 到结尾（断点续传语义）
    let resp = client
        .get(format!("{base}/api/file?path={ROOT}/report.pdf"))
        .header("Range", "bytes=2097152-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 206);
    assert_eq!(resp.bytes().await.unwrap().len(), TEST_FILE_SIZE - 2097152);

    // 路径越界：根内 ../ 拒绝（403）；未知根 / 绝对路径（404）
    let resp = client
        .get(format!("{base}/api/file?path={ROOT}/../secret.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let resp = client
        .get(format!("{base}/api/file?path=noexist/a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未知根应 404");
    let resp = client
        .get(format!("{base}/api/file?path=%2Fetc%2Fpasswd"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "绝对路径无根名应 404");

    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn server_multiple_roots() {
    let dir_a = temp_share("multi-a");
    make_test_file(&dir_a, "a.txt", 1000);
    let dir_b = temp_share("multi-b");
    make_test_file(&dir_b, "b.txt", 2000);

    let roots = vec![
        SharedRoot {
            name: "a".to_string(),
            path: dir_a.clone(),
        },
        SharedRoot {
            name: "b".to_string(),
            path: dir_b.clone(),
        },
    ];
    let (_, mut handle) = server::start(roots, 8879, Arc::new(server::Stats::default())).unwrap();
    let base = format!("http://127.0.0.1:{}", handle.port);
    let client = reqwest::Client::new();

    // 根列表层：两个根
    let resp = client.get(format!("{base}/api/tree?path=")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.unwrap();
    let names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["a", "b"], "根列表应含 a、b: {names:?}");

    // 各自的内容互不干扰
    for (root, expect) in [("a", "a.txt"), ("b", "b.txt")] {
        let resp = client
            .get(format!("{base}/api/tree?path={root}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let json: serde_json::Value = resp.json().await.unwrap();
        let got: Vec<&str> = json
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap())
            .collect();
        assert_eq!(got, vec![expect], "根 {root} 内容应为 {expect}");
    }

    // 各自文件可下载
    let resp = client
        .get(format!("{base}/api/file?path=a/a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), 1000);
    let resp = client
        .get(format!("{base}/api/file?path=b/b.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), 2000);

    // 跨根打包：两个根的文件打成一个 zip
    let resp = client
        .get(format!("{base}/api/zip?paths=a/a.txt&paths=b/b.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(&bytes[..2], b"PK", "跨根 zip 魔数");
    assert!(bytes.len() > 100);

    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn transfer_manager_full_download() {
    let dir = temp_share("transfer");
    make_test_file(&dir, "report.pdf", TEST_FILE_SIZE);
    let (_, mut handle) = server::start(
        one_root(&dir),
        8876,
        Arc::new(server::Stats::default()),
    )
    .unwrap();

    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-out-{}.pdf", std::process::id()));

    let id = mgr
        .start(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            format!("http://127.0.0.1:{}", handle.port),
            format!("{ROOT}/report.pdf"),
            "report.pdf".to_string(),
            TEST_FILE_SIZE as u64,
            dest.clone(),
            noop_emitter(),
        )
        .await;

    wait_status(&mgr, &id, TransferStatus::Completed).await;
    let t = mgr
        .snapshot()
        .await
        .into_iter()
        .find(|t| t.id == id)
        .unwrap();
    assert_eq!(t.status, TransferStatus::Completed);
    assert_eq!(t.downloaded, TEST_FILE_SIZE as u64);

    // 落盘内容与源一致（分片拼接正确）
    let bytes = std::fs::read(&dest).unwrap();
    assert_eq!(bytes.len(), TEST_FILE_SIZE);
    assert_eq!(bytes[0], 0);
    assert_eq!(bytes[TEST_FILE_SIZE - 1], ((TEST_FILE_SIZE - 1) % 251) as u8);

    let _ = std::fs::remove_file(&dest);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn server_zip_pack_and_download() {
    let dir = temp_share("zip");
    make_test_file(&dir, "a.txt", 1000);
    make_test_file(&dir, "b.txt", 2000);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    make_test_file(&dir.join("sub"), "c.txt", 3000);
    let (_, mut handle) = server::start(
        one_root(&dir),
        8878,
        Arc::new(server::Stats::default()),
    )
    .unwrap();
    let client = reqwest::Client::new();

    // 1) 直接请求 /api/zip：200 + application/zip + PK 魔数（含目录递归）
    let resp = client
        .get(format!(
            "http://127.0.0.1:{}/api/zip?paths={ROOT}/a.txt&paths={ROOT}/sub",
            handle.port
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "zip 打包应成功");
    assert_eq!(resp.headers()["content-type"], "application/zip");
    let bytes = resp.bytes().await.unwrap();
    assert!(bytes.len() > 100, "zip 应包含内容（测试数据可压缩性高，仅校验最小开销）");
    assert_eq!(&bytes[..2], b"PK", "zip 魔数");
    let direct_len = bytes.len();

    // 2) 通过 TransferManager 以未知大小（total=0）下载 zip 落盘
    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-pack-{}.zip", std::process::id()));
    let url = format!(
        "http://127.0.0.1:{}/api/zip?paths={ROOT}/a.txt&paths={ROOT}/sub",
        handle.port
    );
    let id = mgr
        .start_url(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            url,
            "pack.zip".to_string(),
            "打包下载".to_string(),
            0, // 未知大小
            dest.clone(),
            noop_emitter(),
        )
        .await;
    wait_status(&mgr, &id, TransferStatus::Completed).await;

    let bytes = std::fs::read(&dest).unwrap();
    assert_eq!(&bytes[..2], b"PK", "下载的 zip 魔数");
    // 两次请求（直接 + 传输层下载）应生成完全一致的 zip —— 证明下载未截断
    assert_eq!(
        bytes.len(),
        direct_len,
        "传输层下载的 zip 与直接请求大小应一致（{} vs {}）",
        bytes.len(),
        direct_len
    );

    let _ = std::fs::remove_file(&dest);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quick_serve_serves_files() {
    let dir = temp_share("qs");
    make_test_file(&dir, "hello.txt", 5000);
    let mgr = crate::quick_serve::QuickServeManager::new();
    let info = mgr
        .start(vec![crate::quick_serve::QuickServeFile {
            name: "hello.txt".to_string(),
            local: Some(dir.join("hello.txt")),
            remote: None,
        }])
        .await
        .unwrap();

    // 首页：文件列表 HTML（带 token 路径）
    let base = format!("http://127.0.0.1:{}/q/{}", info.port, info.token);
    let resp = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let html = resp.text().await.unwrap();
    assert!(html.contains("hello.txt"), "首页应列出文件名: {html}");

    // 下载文件
    let resp = reqwest::get(format!("{base}/f/hello.txt")).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), 5000);

    // 未添加的文件 404
    let resp = reqwest::get(format!("{base}/f/nope.txt")).await.unwrap();
    assert_eq!(resp.status(), 404);

    // 错误 token 拒绝访问
    let resp = reqwest::get(format!("http://127.0.0.1:{}/q/wrong-token/f/hello.txt", info.port))
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "错误 token 应拒绝");

    mgr.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quick_serve_proxies_remote_file() {
    // 模拟「远端设备」：本地起一个 LanDrop server 作为文件源
    let dir = temp_share("qs-proxy");
    make_test_file(&dir, "remote.pdf", 8000);
    let (_, mut src_handle) = server::start(
        one_root(&dir),
        8890,
        Arc::new(server::Stats::default()),
    )
    .unwrap();

    // 快传以「远端代理模式」分享该文件（不落盘，实时转发）
    let mgr = crate::quick_serve::QuickServeManager::new();
    let remote_url = format!(
        "http://127.0.0.1:{}/api/file?path={ROOT}/remote.pdf",
        src_handle.port
    );
    let info = mgr
        .start(vec![crate::quick_serve::QuickServeFile {
            name: "remote.pdf".to_string(),
            local: None,
            remote: Some(remote_url),
        }])
        .await
        .unwrap();

    // 通过快传链接下载（带 token）
    let base = format!("http://127.0.0.1:{}/q/{}", info.port, info.token);
    let resp = reqwest::get(format!("{base}/f/remote.pdf")).await.unwrap();
    assert_eq!(resp.status(), 200, "代理下载应成功");
    assert_eq!(resp.bytes().await.unwrap().len(), 8000, "内容应与远端一致");

    mgr.stop().await;
    src_handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transfer_download_does_not_overwrite() {
    let dir = temp_share("dup");
    make_test_file(&dir, "a.txt", 1000);
    let (_, mut handle) = server::start(
        one_root(&dir),
        8891,
        Arc::new(server::Stats::default()),
    )
    .unwrap();
    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-dup-{}.txt", std::process::id()));
    // 预创建同名文件，模拟目标已存在
    std::fs::write(&dest, b"existing").unwrap();

    let id = mgr
        .start(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            format!("http://127.0.0.1:{}", handle.port),
            format!("{ROOT}/a.txt"),
            "a.txt".to_string(),
            1000,
            dest.clone(),
            noop_emitter(),
        )
        .await;
    wait_status(&mgr, &id, TransferStatus::Completed).await;

    // 已有文件不被覆盖，新文件落到 `name (1).ext`
    assert_eq!(
        std::fs::read_to_string(&dest).unwrap(),
        "existing",
        "同名文件不应被覆盖"
    );
    let dest2 = std::env::temp_dir().join(format!("lanbox-e2e-dup-{} (1).txt", std::process::id()));
    assert!(dest2.exists(), "应生成序号文件: {}", dest2.display());

    let _ = std::fs::remove_file(&dest);
    let _ = std::fs::remove_file(&dest2);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn log_api_large_file_performance() {
    // 生成 20 万行 / ~80MB 测试日志
    let dir = temp_share("log");
    let log_path = dir.join("app.log");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&log_path).unwrap();
        let mut line = String::with_capacity(420);
        for i in 0..200_000u32 {
            line.clear();
            // 每行 ~400 字节；每 1000 行埋一条 ERROR
            if i % 1000 == 0 {
                line.push_str(&format!(
                    "2026-07-31 10:00:00.000 ERROR [thread-{}] task {} FAILED reason=timeout payload={}\n",
                    i % 64,
                    i,
                    "x".repeat(300)
                ));
            } else {
                line.push_str(&format!(
                    "2026-07-31 10:00:00.000 INFO  [thread-{}] task {} status=ok payload={}\n",
                    i % 64,
                    i,
                    "x".repeat(300)
                ));
            }
            f.write_all(line.as_bytes()).unwrap();
        }
    }
    let size = std::fs::metadata(&log_path).unwrap().len();
    assert!(size > 50 * 1024 * 1024, "测试日志应 >50MB，实际 {size}");

    let (_, mut handle) = server::start(
        one_root(&dir),
        8892,
        Arc::new(server::Stats::default()),
    )
    .unwrap();
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", handle.port);
    let path = format!("{ROOT}/app.log");

    // open：建索引 + 返回元信息（性能断言 <1.5s）
    let start = std::time::Instant::now();
    let resp = client
        .get(format!("{base}/api/log/open?path={path}"))
        .send()
        .await
        .unwrap();
    let info: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(info["total_lines"], 200_000);
    assert!(start.elapsed().as_millis() < 1500, "建索引耗时 {}ms", start.elapsed().as_millis());

    // 分页读取：任意行号定位（毫秒级）
    let start = std::time::Instant::now();
    let resp = client
        .get(format!("{base}/api/log/read?path={path}&offset=100000&limit=10"))
        .send()
        .await
        .unwrap();
    let lines: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(lines.as_array().unwrap().len(), 10);
    assert_eq!(lines[0]["line"], 100000);
    assert!(lines[0]["text"].as_str().unwrap().contains("task 100000"));
    assert!(start.elapsed().as_millis() < 200, "分页读取耗时 {}ms", start.elapsed().as_millis());

    // 正向搜索 ERROR（命中 200 条中的前 5 条）
    let resp = client
        .get(format!("{base}/api/log/search?path={path}&query=ERROR&from_line=0&direction=forward&limit=5"))
        .send()
        .await
        .unwrap();
    let r: serde_json::Value = resp.json().await.unwrap();
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 5);
    assert_eq!(hits[0]["line"], 0);
    assert_eq!(hits[1]["line"], 1000);

    // 逆向搜索：从尾部往上找最近的一条 ERROR（应命中 199000）
    let resp = client
        .get(format!("{base}/api/log/search?path={path}&query=ERROR&from_line=199999&direction=backward&limit=3"))
        .send()
        .await
        .unwrap();
    let r: serde_json::Value = resp.json().await.unwrap();
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "逆向应从 199999 往上找到 199000 附近的 ERROR");
    assert_eq!(hits[0]["line"], 199000, "最近的 ERROR 应在 199000");
    assert_eq!(hits[1]["line"], 198000);

    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transfer_pause_resume_keeps_offset() {
    let dir = temp_share("pause");
    make_test_file(&dir, "big.bin", BIG_TEST_FILE_SIZE);
    let (_, mut handle) = server::start(
        one_root(&dir),
        8877,
        Arc::new(server::Stats::default()),
    )
    .unwrap();

    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-pause-{}.bin", std::process::id()));

    let id = mgr
        .start(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            format!("http://127.0.0.1:{}", handle.port),
            format!("{ROOT}/big.bin"),
            "big.bin".to_string(),
            BIG_TEST_FILE_SIZE as u64,
            dest.clone(),
            noop_emitter(),
        )
        .await;

    // 下载开始后立即暂停
    tokio::time::sleep(Duration::from_millis(30)).await;
    mgr.pause(&id).await.unwrap();
    wait_status(&mgr, &id, TransferStatus::Paused).await;

    let d1 = mgr
        .snapshot()
        .await
        .into_iter()
        .find(|t| t.id == id)
        .unwrap()
        .downloaded;
    assert!(d1 > 0, "暂停前应有部分下载量");
    assert!(d1 < BIG_TEST_FILE_SIZE as u64, "暂停应在完成前发生");

    // 暂停中下载量不再增长
    tokio::time::sleep(Duration::from_millis(200)).await;
    let d2 = mgr
        .snapshot()
        .await
        .into_iter()
        .find(|t| t.id == id)
        .unwrap()
        .downloaded;
    assert_eq!(d1, d2, "暂停期间下载量不应变化");

    // 恢复 → 完成，且最终字节一致
    mgr.resume(&id).await.unwrap();
    wait_status(&mgr, &id, TransferStatus::Completed).await;

    let bytes = std::fs::read(&dest).unwrap();
    assert_eq!(bytes.len(), BIG_TEST_FILE_SIZE);
    assert_eq!(
        bytes[BIG_TEST_FILE_SIZE - 1],
        ((BIG_TEST_FILE_SIZE - 1) % 251) as u8
    );

    let _ = std::fs::remove_file(&dest);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn server_roots_hot_update_without_restart() {
    // H1：服务运行中添加共享目录应立即生效（roots 为共享 RwLock，无需重启服务）
    let dir_a = temp_share("hot-a");
    make_test_file(&dir_a, "a.txt", 100);
    let dir_b = temp_share("hot-b");
    make_test_file(&dir_b, "b.txt", 200);

    let roots = Arc::new(tokio::sync::RwLock::new(vec![SharedRoot {
        name: "a".to_string(),
        path: dir_a.clone(),
    }]));
    let (_, mut handle) =
        server::start_shared(roots.clone(), 8893, Arc::new(server::Stats::default())).unwrap();
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}", handle.port);

    // 初始只有根 a
    let resp = client.get(format!("{base}/api/tree?path=")).send().await.unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["a"]);

    // 运行中新增根 b：无需重启服务即可见
    roots
        .write()
        .await
        .push(SharedRoot { name: "b".to_string(), path: dir_b.clone() });
    let resp = client.get(format!("{base}/api/tree?path=")).send().await.unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["a", "b"], "运行中新增目录应立即生效");

    // 新根的树/文件可访问
    let resp = client.get(format!("{base}/api/tree?path=b")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client.get(format!("{base}/api/file?path=b/b.txt")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().len(), 200);

    // 运行中移除目录同样即时生效
    roots.write().await.retain(|r| r.name != "a");
    let resp = client.get(format!("{base}/api/tree?path=")).send().await.unwrap();
    let json: serde_json::Value = resp.json().await.unwrap();
    let names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["b"], "运行中移除目录应立即生效");

    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn transfer_failure_cleans_partial_file_and_releases_lock() {
    // M2/M4：失败任务清理残留文件，且目标路径预占锁在终态释放
    let dir = temp_share("fail");
    make_test_file(&dir, "ok.txt", 1000);
    let (_, mut handle) =
        server::start(one_root(&dir), 8894, Arc::new(server::Stats::default())).unwrap();

    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-fail-{}.txt", std::process::id()));

    // 请求不存在的文件 → 404 → 任务 Error
    let id = mgr
        .start(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            format!("http://127.0.0.1:{}", handle.port),
            format!("{ROOT}/nope.txt"),
            "nope.txt".to_string(),
            1000,
            dest.clone(),
            noop_emitter(),
        )
        .await;
    wait_status(&mgr, &id, TransferStatus::Error).await;
    // 失败后不应残留部分文件
    assert!(!dest.exists(), "失败任务应清理残留文件: {}", dest.display());

    // 路径锁已释放：后续同名下载直接复用原路径（不追加序号）
    let id2 = mgr
        .start(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            format!("http://127.0.0.1:{}", handle.port),
            format!("{ROOT}/ok.txt"),
            "ok.txt".to_string(),
            1000,
            dest.clone(),
            noop_emitter(),
        )
        .await;
    wait_status(&mgr, &id2, TransferStatus::Completed).await;
    assert!(dest.exists(), "后续下载应复用原路径");
    let dest2 = std::env::temp_dir().join(format!("lanbox-e2e-fail-{} (1).txt", std::process::id()));
    assert!(!dest2.exists(), "路径锁未泄漏，不应生成序号文件");

    let _ = std::fs::remove_file(&dest);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn concurrent_same_name_downloads_get_distinct_files() {
    // M4：并发同名下载各落独立文件（避免交错写入同一路径损坏）
    let dir = temp_share("conc");
    make_test_file(&dir, "same.txt", 1024 * 1024);
    let (_, mut handle) =
        server::start(one_root(&dir), 8895, Arc::new(server::Stats::default())).unwrap();

    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-conc-{}.txt", std::process::id()));

    let f1 = mgr.start(
        "test-dev".to_string(),
        "127.0.0.1".to_string(),
        handle.port,
        format!("http://127.0.0.1:{}", handle.port),
        format!("{ROOT}/same.txt"),
        "same.txt".to_string(),
        1024 * 1024,
        dest.clone(),
        noop_emitter(),
    );
    let f2 = mgr.start(
        "test-dev".to_string(),
        "127.0.0.1".to_string(),
        handle.port,
        format!("http://127.0.0.1:{}", handle.port),
        format!("{ROOT}/same.txt"),
        "same.txt".to_string(),
        1024 * 1024,
        dest.clone(),
        noop_emitter(),
    );
    let (id1, id2) = tokio::join!(f1, f2);
    wait_status(&mgr, &id1, TransferStatus::Completed).await;
    wait_status(&mgr, &id2, TransferStatus::Completed).await;

    let dest2 = std::env::temp_dir().join(format!("lanbox-e2e-conc-{} (1).txt", std::process::id()));
    assert!(dest.exists(), "第一个任务应写到原路径");
    assert!(dest2.exists(), "并发同名任务应落到序号文件，避免交错写同一文件");
    assert_eq!(std::fs::metadata(&dest).unwrap().len(), 1024 * 1024);
    assert_eq!(std::fs::metadata(&dest2).unwrap().len(), 1024 * 1024);

    let _ = std::fs::remove_file(&dest);
    let _ = std::fs::remove_file(&dest2);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn server_zip_streams_large_file_without_truncation() {
    // 回归：大文件打包必须流式输出（write_entry_stream + copy），不能整读入内存，
    // 否则后台 task OOM panic → duplex 流被截断 → 客户端 error decoding response body
    let dir = temp_share("zip-big");
    // 伪随机内容（xorshift，确定性）：deflate 几乎无法压缩 → zip 大小 ≈ 原文件 + 开销，
    // 用「zip 字节数 ≥ 原文件大小」来证明流式输出未被截断
    let mut x: u64 = 0x9E3779B97F4A7C15;
    let mut data = Vec::with_capacity(8 * 1024 * 1024);
    for _ in 0..8 * 1024 * 1024 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        data.push((x & 0xFF) as u8);
    }
    std::fs::write(dir.join("big.bin"), &data).unwrap();
    let (_, mut handle) =
        server::start(one_root(&dir), 8896, Arc::new(server::Stats::default())).unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/api/zip?paths={ROOT}/big.bin", handle.port);

    // 1) 直接请求：完整 ZIP（PK 魔数 + 大小 ≥ 文件大小，证明未截断）
    let resp = client.get(&url).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(&bytes[..2], b"PK");
    assert!(
        bytes.len() >= 8 * 1024 * 1024,
        "zip 应完整包含 8MB 文件，实际 {}",
        bytes.len()
    );
    let direct_len = bytes.len();

    // 2) 传输层全量流下载（total=0），落盘与直接请求字节一致（全链路无截断）
    let mgr = TransferManager::new();
    let dest = std::env::temp_dir().join(format!("lanbox-e2e-zip-big-{}.zip", std::process::id()));
    let id = mgr
        .start_url(
            "test-dev".to_string(),
            "127.0.0.1".to_string(),
            handle.port,
            url,
            "big.zip".to_string(),
            "打包下载".to_string(),
            0,
            dest.clone(),
            noop_emitter(),
        )
        .await;
    wait_status(&mgr, &id, TransferStatus::Completed).await;
    let saved = std::fs::read(&dest).unwrap();
    assert_eq!(saved.len(), direct_len, "传输层下载的 zip 应与直接请求一致");
    assert_eq!(&saved[..2], b"PK");

    let _ = std::fs::remove_file(&dest);
    handle.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}
