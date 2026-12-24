//! 下载引擎端到端测试：用 std::net::TcpListener 起本地假 HTTP 服务器，全部离线（不访问外网）。

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pcl_warband::download::{
    DownloadState, DownloadTask, MAX_ATTEMPTS, MIN_SEGMENTED_BYTES, build_segments,
    cleanup_temp_files, load_meta, merging_path, meta_path, part_files, part_path, start_download,
};

// ---------------------------------------------------------------------------
// 测试基础设施：临时目录
// ---------------------------------------------------------------------------

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("pclwb_dl_it_{}_{}_{}", std::process::id(), tag, id));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 目录下的文件名（排序），用于确认没有 part/meta/merging 残留。
fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn make_body(len: usize, seed: u8) -> Vec<u8> {
    let mut body = vec![0u8; len];
    let mut x: u32 = 0x9E37_79B9 ^ (seed as u32).wrapping_mul(0x85EB_CA6B).wrapping_add(1);
    for (i, b) in body.iter_mut().enumerate() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = (x as u8).wrapping_add((i & 0xff) as u8);
    }
    body
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(3));
    }
}

// ---------------------------------------------------------------------------
// 测试基础设施：本地假 HTTP 服务器
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Request {
    method: String,
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }

    fn range(&self) -> Option<(u64, u64)> {
        self.header("range").and_then(parse_range_header)
    }
}

/// 解析 "bytes=a-b"；b 省略视为到末尾（u64::MAX）。
fn parse_range_header(value: &str) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start = a.trim().parse::<u64>().ok()?;
    let end = if b.trim().is_empty() {
        u64::MAX
    } else {
        b.trim().parse::<u64>().ok()?
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn parse_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let mut lines = head.split("\r\n");
            let first = lines.next()?;
            let mut parts = first.split_whitespace();
            let method = parts.next()?.to_ascii_uppercase();
            let _target = parts.next()?;
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            return Some(Request { method, headers });
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
}

fn write_head(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
) -> std::io::Result<()> {
    let mut text = format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\n");
    for (name, value) in headers {
        text.push_str(name);
        text.push_str(": ");
        text.push_str(value);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    stream.write_all(text.as_bytes())
}

struct TestServer {
    addr: String,
    stop: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(Request, TcpStream, Arc<AtomicBool>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("local addr").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let accept_thread = thread::spawn(move || {
            while !stop_accept.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let h = Arc::clone(&handler);
                        let stop_conn = Arc::clone(&stop_accept);
                        thread::spawn(move || {
                            if let Some(req) = parse_request(&mut stream) {
                                h(req, stream, stop_conn);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
        });
        TestServer {
            addr,
            stop,
            accept_thread: Some(accept_thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

/// 服务器行为配置。
#[derive(Clone)]
struct ServeOpts {
    /// 收到 Range 时是否按 206 返回分片。
    support_range: bool,
    /// HEAD/200 响应是否声明 Accept-Ranges: bytes。
    advertise_ranges: bool,
    chunk_size: usize,
    chunk_delay: Duration,
}

impl Default for ServeOpts {
    fn default() -> Self {
        ServeOpts {
            support_range: true,
            advertise_ranges: true,
            chunk_size: 64 * 1024,
            chunk_delay: Duration::ZERO,
        }
    }
}

impl ServeOpts {
    fn throttled(chunk_size: usize, delay_ms: u64) -> Self {
        ServeOpts {
            chunk_size,
            chunk_delay: Duration::from_millis(delay_ms),
            ..ServeOpts::default()
        }
    }
}

fn send_body(
    stream: &mut TcpStream,
    data: &[u8],
    opts: &ServeOpts,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let chunk = opts.chunk_size.max(1);
    for part in data.chunks(chunk) {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        stream.write_all(part)?;
        if !opts.chunk_delay.is_zero() {
            thread::sleep(opts.chunk_delay);
        }
    }
    stream.flush()
}

/// 标准文件服务：HEAD → 200（可选 Accept-Ranges）；GET 带 Range 且 support_range → 206；
/// 否则 200 返回全量（即“服务器忽略 Range”）。
fn serve_file(
    req: &Request,
    stream: &mut TcpStream,
    body: &[u8],
    opts: &ServeOpts,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    if req.method == "HEAD" {
        let mut headers: Vec<(&str, String)> = vec![("Content-Length", body.len().to_string())];
        if opts.advertise_ranges {
            headers.push(("Accept-Ranges", "bytes".to_string()));
        }
        return write_head(stream, 200, "OK", &headers);
    }
    if opts.support_range {
        if let Some((start, end)) = req.range() {
            let total = body.len() as u64;
            if start >= total {
                return write_head(
                    stream,
                    416,
                    "Range Not Satisfiable",
                    &[
                        ("Content-Length", "0".to_string()),
                        ("Content-Range", format!("bytes */{total}")),
                    ],
                );
            }
            let end = end.min(total - 1);
            let slice = &body[start as usize..=(end as usize)];
            let headers: Vec<(&str, String)> = vec![
                ("Content-Length", slice.len().to_string()),
                ("Content-Range", format!("bytes {start}-{end}/{total}")),
                ("Accept-Ranges", "bytes".to_string()),
            ];
            write_head(stream, 206, "Partial Content", &headers)?;
            return send_body(stream, slice, opts, stop);
        }
    }
    write_head(
        stream,
        200,
        "OK",
        &[("Content-Length", body.len().to_string())],
    )?;
    send_body(stream, body, opts, stop)
}

/// 忽略 Range：一律 200 + 全量 Content-Length，只发一小段响应体就断开，避免阻塞服务器线程。
fn serve_ignoring_range_200(
    req: &Request,
    stream: &mut TcpStream,
    body: &[u8],
) -> std::io::Result<()> {
    if req.method == "HEAD" {
        return write_head(
            stream,
            200,
            "OK",
            &[
                ("Content-Length", body.len().to_string()),
                ("Accept-Ranges", "bytes".to_string()),
            ],
        );
    }
    write_head(
        stream,
        200,
        "OK",
        &[
            ("Content-Length", body.len().to_string()),
            ("Accept-Ranges", "bytes".to_string()),
        ],
    )?;
    let _ = stream.write_all(&body[..body.len().min(4096)]);
    let _ = stream.flush();
    Ok(())
}

#[derive(Default)]
struct Stats {
    requests: Mutex<Vec<(String, Option<(u64, u64)>, Option<String>)>>,
    range_200_responses: AtomicUsize,
}

impl Stats {
    fn record(&self, req: &Request) {
        let mut guard = self.requests.lock().unwrap();
        guard.push((
            req.method.clone(),
            req.range(),
            req.header("range").map(|s| s.to_string()),
        ));
    }

    fn snapshot(&self) -> Vec<(String, Option<(u64, u64)>, Option<String>)> {
        self.requests.lock().unwrap().clone()
    }

    fn range_requests(&self) -> Vec<(u64, u64)> {
        self.snapshot()
            .into_iter()
            .filter_map(|(_, r, _)| r)
            .collect()
    }
}

/// 起一个标准文件服务器，返回 (server, stats)。
fn file_server(body: Vec<u8>, opts: ServeOpts) -> (TestServer, Arc<Stats>) {
    let stats = Arc::new(Stats::default());
    let stats_handler = Arc::clone(&stats);
    let body = Arc::new(body);
    let server = TestServer::start(move |req, mut stream, stop| {
        stats_handler.record(&req);
        let _ = serve_file(&req, &mut stream, &body, &opts, &stop);
    });
    (server, stats)
}

fn state_text_for(state: DownloadState) -> &'static str {
    state.as_str()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn small_file_without_range_support_downloads_single_stream() {
    let dir = TempDir::new("single_no_range");
    let body = make_body(150_000, 1);
    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    let (server, stats) = file_server(body.clone(), opts);
    let save = dir.join("small.bin");
    let url = server.url("/files/small.bin");

    let task = start_download(
        1,
        url.clone(),
        "small.bin".into(),
        save.clone(),
        3,
        false,
        None,
    );
    assert!(
        task.wait_finished(Duration::from_secs(15)),
        "单流下载未在超时内结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, body.len() as u64);
    assert_eq!(snap.downloaded_bytes, body.len() as u64);
    assert_eq!(snap.error, "");
    assert_eq!(snap.message, "已完成");
    assert!(!snap.active);
    assert_eq!(task.state_text(), "已完成");
    assert_eq!(state_text_for(DownloadState::Completed), "已完成");
    assert_eq!(fs::read(&save).unwrap(), body);

    // 没有分片 / 元数据 / 合并临时文件残留
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());
    assert!(!merging_path(&save).exists());
    assert_eq!(dir_names(dir.path()), vec!["small.bin".to_string()]);

    // 探测顺序：HEAD → GET Range: bytes=0-0（服务器回 200）→ 单流 GET（不带 Range）
    let reqs = stats.snapshot();
    let methods: Vec<&str> = reqs.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(
        methods.first().copied(),
        Some("HEAD"),
        "应先 HEAD 探测: {reqs:?}"
    );
    assert!(
        reqs.iter().any(|(m, r, raw)| m == "GET"
            && *r == Some((0, 0))
            && raw.as_deref() == Some("bytes=0-0")),
        "HEAD 未声明 Range 时应 GET Range: bytes=0-0 探测: {reqs:?}"
    );
    let plain_gets = reqs
        .iter()
        .filter(|(m, r, _)| m == "GET" && r.is_none())
        .count();
    assert_eq!(plain_gets, 1, "应只有一次不带 Range 的单流 GET: {reqs:?}");
}

#[test]
fn small_file_with_range_support_stays_single_stream() {
    let dir = TempDir::new("small_with_range");
    let body = make_body(200_000, 2);
    let (server, stats) = file_server(body.clone(), ServeOpts::default());
    let save = dir.join("small2.bin");
    let url = server.url("/small2.bin");

    let task = DownloadTask::new(2, url, "small2.bin".into(), save.clone(), 8, false, None);
    assert_eq!(task.snapshot().state, DownloadState::Waiting);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(15)),
        "下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, body.len() as u64);
    assert_eq!(snap.downloaded_bytes, body.len() as u64);
    assert_eq!(fs::read(&save).unwrap(), body);
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());
    assert_eq!(dir_names(dir.path()), vec!["small2.bin".to_string()]);

    // HEAD 已声明 Accept-Ranges: bytes 且 < 4MiB → 不做 Range 探测，直接单流（无 Range 的 GET）
    let reqs = stats.snapshot();
    assert_eq!(reqs.len(), 2, "应只有 HEAD + 单流 GET: {reqs:?}");
    assert_eq!(reqs[0].0, "HEAD");
    assert_eq!(reqs[1].0, "GET");
    assert!(
        reqs[1].1.is_none(),
        "小文件即使支持 Range 也不应切片: {reqs:?}"
    );
}

#[test]
fn exactly_4mib_with_range_is_segmented() {
    let dir = TempDir::new("boundary_4mib");
    let total = MIN_SEGMENTED_BYTES as usize; // 恰好 4 MiB
    let body = make_body(total, 3);
    let (server, stats) = file_server(body.clone(), ServeOpts::default());
    let save = dir.join("boundary.bin");
    let url = server.url("/boundary.bin");

    let task = DownloadTask::new(3, url, "boundary.bin".into(), save.clone(), 3, false, None);
    assert_eq!(task.threads, 3);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(30)),
        "下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(snap.message, "已完成");
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(dir_names(dir.path()), vec!["boundary.bin".to_string()]);
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());

    // 恰好 4 MiB：3 线程 → ceil(4MiB/1MiB)=4，片数 = min(3,4) = 3；应全部是带 Range 的 206 分片请求
    let mut ranges = stats.range_requests();
    assert_eq!(ranges.len(), 3, "应有 3 个分片 Range 请求: {ranges:?}");
    ranges.sort();
    let expected: Vec<(u64, u64)> = build_segments(total as u64, 3)
        .iter()
        .map(|s| (s.start, s.end))
        .collect();
    assert_eq!(ranges, expected);
    // 没有不带 Range 的 GET（未退化为单流）
    assert!(
        stats
            .snapshot()
            .iter()
            .all(|(m, r, _)| m == "HEAD" || r.is_some()),
        "不应出现非 Range 的 GET"
    );
}

#[test]
fn segmented_download_merges_in_order_and_cleans_up() {
    let dir = TempDir::new("segmented");
    let total = 4 * 1024 * 1024 + 12_345;
    let body = make_body(total, 7);
    let (server, stats) = file_server(body.clone(), ServeOpts::default());
    let save = dir.join("pack.bin");
    let url = server.url("/dl/pack.bin");

    let task = DownloadTask::new(
        11,
        url.clone(),
        "pack.bin".into(),
        save.clone(),
        4,
        false,
        None,
    );
    assert_eq!(task.threads, 4);

    // 记录状态序列，确认正常完成流程不回退
    let watcher_task = Arc::clone(&task);
    let watching = Arc::new(AtomicBool::new(true));
    let watching_thread = Arc::clone(&watching);
    let watcher = thread::spawn(move || {
        let mut seen: Vec<DownloadState> = Vec::new();
        while watching_thread.load(Ordering::SeqCst) {
            let s = watcher_task.snapshot().state;
            if seen.last() != Some(&s) {
                seen.push(s);
            }
            if s.is_finished() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        seen
    });

    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(30)),
        "分片下载未结束: {:?}",
        task.snapshot()
    );
    watching.store(false, Ordering::SeqCst);
    let seen = watcher.join().unwrap();

    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(snap.error, "");
    assert_eq!(snap.message, "已完成");
    assert!(!snap.active);
    assert_eq!(task.state_text(), "已完成");

    // 合并结果字节级一致（分片按 index 顺序拼接）
    assert_eq!(fs::read(&save).unwrap(), body);
    // 分片 / 元数据 / merging 均已清理，目录只剩目标文件
    assert!(
        part_files(&save).is_empty(),
        "残留分片: {:?}",
        part_files(&save)
    );
    assert!(!meta_path(&save).exists());
    assert!(!merging_path(&save).exists());
    assert_eq!(dir_names(dir.path()), vec!["pack.bin".to_string()]);

    // 4 个分片的 Range 恰好覆盖 build_segments 的结果（每片从段首到段尾，各一次）
    let mut ranges = stats.range_requests();
    ranges.sort();
    let mut expected: Vec<(u64, u64)> = build_segments(total as u64, 4)
        .iter()
        .map(|s| (s.start, s.end))
        .collect();
    expected.sort();
    assert_eq!(ranges, expected);
    for (start, end) in &ranges {
        assert!(*start <= *end);
        assert!(*end < total as u64);
    }
    // 确认没有退化成单流
    assert!(
        stats
            .snapshot()
            .iter()
            .all(|(m, r, _)| m == "HEAD" || r.is_some())
    );

    // 状态只可能是按序的 Waiting/Running/Merging/Completed，且最终为 Completed
    fn rank(s: DownloadState) -> Option<u8> {
        match s {
            DownloadState::Waiting => Some(0),
            DownloadState::Running => Some(1),
            DownloadState::Merging => Some(2),
            DownloadState::Completed => Some(3),
            _ => None,
        }
    }
    let mut last_rank = 0u8;
    for s in &seen {
        let r = rank(*s).unwrap_or_else(|| panic!("正常下载不应出现状态 {s:?}（序列 {seen:?}）"));
        assert!(r >= last_rank, "状态回退: {seen:?}");
        last_rank = r;
    }
    assert_eq!(
        seen.last().copied(),
        Some(DownloadState::Completed),
        "序列 {seen:?}"
    );
}

#[test]
fn range_ignored_200_is_not_appended_and_eventually_fails() {
    let dir = TempDir::new("range_200");
    let total = 4 * 1024 * 1024 + 999;
    let body = Arc::new(make_body(total, 9));
    let stats = Arc::new(Stats::default());
    let body_handler = Arc::clone(&body);
    let stats_handler = Arc::clone(&stats);
    let server = TestServer::start(move |req, mut stream, _stop| {
        stats_handler.record(&req);
        if req.method == "GET" && req.range().is_some() {
            // 服务器无视 Range：返回 200 + 全量 Content-Length
            stats_handler
                .range_200_responses
                .fetch_add(1, Ordering::SeqCst);
            let _ = serve_ignoring_range_200(&req, &mut stream, &body_handler);
        } else {
            let _ = serve_file(
                &req,
                &mut stream,
                &body_handler,
                &ServeOpts::default(),
                &AtomicBool::new(false),
            );
        }
    });
    let save = dir.join("ignored.bin");
    let url = server.url("/ignored.bin");

    let task = DownloadTask::new(21, url, "ignored.bin".into(), save.clone(), 1, false, None);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(25)),
        "Range 返回 200 时应失败而不是完成: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(
        snap.state,
        DownloadState::Failed,
        "200 响应被拒绝后重试耗尽应 Failed"
    );
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, 0, "200 的整包响应绝不能写入分片");
    assert!(
        snap.error.contains("206"),
        "错误应说明未返回 206: {}",
        snap.error
    );
    assert!(
        snap.error.contains("200"),
        "错误应包含实际状态码 200: {}",
        snap.error
    );
    assert_eq!(task.state_text(), format!("失败：{}", snap.error));
    assert!(task.state_text().starts_with("失败："));
    assert!(!snap.active);

    // 不能生成目标文件；分片不应有任何字节
    assert!(!save.exists(), "失败的下载不应生成目标文件");
    for part in part_files(&save) {
        assert_eq!(
            fs::metadata(&part).unwrap().len(),
            0,
            "分片 {part:?} 不应有数据"
        );
    }
    assert!(!merging_path(&save).exists());

    // 每个分片最多重试 5 次（共 5 次请求），每次都被 200 拒绝
    let count = stats.range_200_responses.load(Ordering::SeqCst);
    assert_eq!(count, MAX_ATTEMPTS as usize, "应按 MAX_ATTEMPTS 重试");
    let ranges = stats.range_requests();
    assert_eq!(ranges.len(), count);
    assert!(
        ranges
            .iter()
            .all(|(start, end)| *start == 0 && *end == total as u64 - 1),
        "重试应从同一偏移重新请求: {ranges:?}"
    );
}

#[test]
fn truncated_segment_is_retried_from_offset() {
    let dir = TempDir::new("truncated");
    let total = 4 * 1024 * 1024 + 5_000;
    let body = make_body(total, 4);
    let cut = 512 * 1024usize;
    let body_handler = Arc::new(body.clone());
    let stats = Arc::new(Stats::default());
    let first_truncated = Arc::new(AtomicBool::new(false));
    let stats_handler = Arc::clone(&stats);
    let first_flag = Arc::clone(&first_truncated);
    let server = TestServer::start(move |req, mut stream, stop| {
        stats_handler.record(&req);
        if req.method == "GET" && req.range().is_some() && !first_flag.swap(true, Ordering::SeqCst)
        {
            // 第一次分片请求：声明完整 Content-Length / Content-Range，但只发前 cut 字节就断开
            let (start, end) = req.range().unwrap();
            let end = end.min(body_handler.len() as u64 - 1);
            let slice = &body_handler[start as usize..=(end as usize)];
            let headers: Vec<(&str, String)> = vec![
                ("Content-Length", slice.len().to_string()),
                (
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", body_handler.len()),
                ),
                ("Accept-Ranges", "bytes".to_string()),
            ];
            let _ = write_head(&mut stream, 206, "Partial Content", &headers);
            let _ = stream.write_all(&slice[..cut.min(slice.len())]);
            let _ = stream.flush();
            return;
        }
        let _ = serve_file(
            &req,
            &mut stream,
            &body_handler,
            &ServeOpts::default(),
            &stop,
        );
    });
    let save = dir.join("trunc.bin");
    let url = server.url("/trunc.bin");

    let task = DownloadTask::new(31, url, "trunc.bin".into(), save.clone(), 1, false, None);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "截断响应后应自动重试成功: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(dir_names(dir.path()), vec!["trunc.bin".to_string()]);

    // 第一次请求整段被截断 → 第二次必须从 cut 偏移续传（append 而不是从头写）
    let ranges = stats.range_requests();
    assert_eq!(ranges.len(), 2, "应恰好两次分片请求: {ranges:?}");
    assert_eq!(ranges[0], (0, total as u64 - 1));
    assert_eq!(ranges[1], (cut as u64, total as u64 - 1));
}

#[test]
fn pause_and_resume_continues_download() {
    let dir = TempDir::new("pause_resume");
    let total = 5 * 1024 * 1024 + 4_321;
    let body = make_body(total, 5);
    let opts = ServeOpts::throttled(16 * 1024, 6);
    let (server, stats) = file_server(body.clone(), opts);
    let save = dir.join("resume.bin");
    let url = server.url("/resume.bin");

    let task = DownloadTask::new(
        41,
        url.clone(),
        "resume.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(task.start());
    assert!(
        wait_until(Duration::from_secs(10), || task.snapshot().downloaded_bytes
            >= 160 * 1024),
        "限速下载迟迟没有进度: {:?}",
        task.snapshot()
    );
    // 此时仍在下载中
    let before = task.snapshot();
    assert!(!before.state.is_finished(), "应在下载途中暂停: {before:?}");

    task.pause();
    // 状态立即变为 Paused
    let right_after = task.snapshot();
    assert_eq!(
        right_after.state,
        DownloadState::Paused,
        "pause() 后状态应立即显示已暂停"
    );
    assert_eq!(task.state_text(), "已暂停");
    // 等旧 worker 真正退出
    assert!(
        wait_until(Duration::from_secs(5), || !task.snapshot().active),
        "暂停后 worker 未在超时内退出: {:?}",
        task.snapshot()
    );
    let paused = task.snapshot();
    assert_eq!(paused.state, DownloadState::Paused);
    assert!(!paused.active);
    assert_eq!(paused.total_bytes, total as u64);
    assert!(paused.downloaded_bytes > 0, "暂停时应已写入部分数据");
    assert!(paused.downloaded_bytes < total as u64, "暂停时不应已下完");
    assert_eq!(paused.error, "");
    // 暂停保留分片与元数据，不生成目标文件
    assert!(!save.exists(), "暂停时不应生成目标文件");
    let parts = part_files(&save);
    assert_eq!(parts.len(), 2, "应保留 2 个分片文件: {parts:?}");
    let meta = load_meta(&save).expect("暂停后应保留 .pwl.json");
    assert_eq!(meta.url, url);
    assert_eq!(meta.total_bytes, total as u64);
    assert_eq!(meta.segments.len(), 2);
    assert!(meta.is_valid());
    let done_sum: u64 = meta.segments.iter().map(|s| s.done).sum();
    assert_eq!(
        done_sum, paused.downloaded_bytes,
        "meta 的 Done 总和应等于已下载字节"
    );
    assert_eq!(meta.segments[0].start, 0);
    assert_eq!(meta.segments[1].end, total as u64 - 1);
    for (index, seg) in meta.segments.iter().enumerate() {
        let on_disk = fs::metadata(part_path(&save, index)).unwrap().len();
        assert_eq!(on_disk, seg.done, "分片 {index} 文件长度应等于 Done");
        assert!(seg.done <= seg.len());
    }
    assert!(!merging_path(&save).exists());

    // 恢复：继续下剩余部分
    let requests_at_pause = stats.snapshot().len();
    assert!(task.resume(), "旧 worker 已退出，resume() 应成功");
    assert!(
        task.wait_finished(Duration::from_secs(30)),
        "恢复后下载未完成: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(snap.message, "已完成");
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(dir_names(dir.path()), vec!["resume.bin".to_string()]);

    // 恢复后的请求应从暂停时的偏移继续，而不是从段首重新下载
    let new_ranges: Vec<(u64, u64)> = stats.snapshot()[requests_at_pause..]
        .iter()
        .filter_map(|(_, r, _)| *r)
        .collect();
    let seg_size = total as u64 / 2;
    assert!(
        new_ranges
            .iter()
            .any(|(start, _)| *start > 0 && *start < seg_size),
        "恢复后应从段内偏移续传（seg0 偏移应在 0..{seg_size}），实际: {new_ranges:?}"
    );
}

#[test]
fn paused_download_is_resumed_by_new_task_with_same_path() {
    let dir = TempDir::new("resume_new_task");
    let total = 4 * 1024 * 1024 + 777;
    let body = make_body(total, 6);
    let opts = ServeOpts::throttled(16 * 1024, 6);
    let (server, stats) = file_server(body.clone(), opts);
    let save = dir.join("carry.bin");
    let url = server.url("/carry.bin");

    let first = DownloadTask::new(
        51,
        url.clone(),
        "carry.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(first.start());
    assert!(
        wait_until(Duration::from_secs(10), || first
            .snapshot()
            .downloaded_bytes
            >= 160 * 1024),
        "限速下载迟迟没有进度: {:?}",
        first.snapshot()
    );
    first.pause();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let s = first.snapshot();
            s.state == DownloadState::Paused && !s.active
        }),
        "暂停后 worker 未在超时内退出: {:?}",
        first.snapshot()
    );
    let paused = first.snapshot();
    assert!(paused.downloaded_bytes >= 160 * 1024);
    assert!(load_meta(&save).is_some(), "暂停后应保留元数据");
    let parts_before = part_files(&save);
    assert_eq!(parts_before.len(), 2);
    let requests_at_pause = stats.snapshot().len();
    drop(first); // 模拟退出后重新 new 同一路径

    let second = DownloadTask::new(
        52,
        url.clone(),
        "carry.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert_eq!(second.snapshot().state, DownloadState::Waiting);
    assert!(second.start(), "新任务应能启动并从元数据续传");
    assert!(
        second.wait_finished(Duration::from_secs(30)),
        "续传任务未完成: {:?}",
        second.snapshot()
    );
    let snap = second.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(dir_names(dir.path()), vec!["carry.bin".to_string()]);

    // 同 URL 的元数据应被直接沿用：恢复后不再 HEAD 探测，也没有从 0 重新请求整段
    let after = stats.snapshot();
    let new_reqs = &after[requests_at_pause..];
    assert!(
        new_reqs.iter().all(|(m, r, _)| m == "GET" && r.is_some()),
        "复用元数据续传时不应再探测（HEAD / bytes=0-0）: {new_reqs:?}"
    );
    let seg_size = total as u64 / 2;
    assert!(
        new_reqs
            .iter()
            .filter_map(|(_, r, _)| *r)
            .any(|(start, _)| start > 0 && start < seg_size),
        "新任务应从已有分片偏移继续: {new_reqs:?}"
    );
}

#[test]
fn resume_while_active_returns_false_and_does_not_duplicate_workers() {
    let dir = TempDir::new("resume_active");
    let total = 4 * 1024 * 1024 + 77;
    let body = make_body(total, 8);
    let opts = ServeOpts::throttled(32 * 1024, 8);
    let (server, stats) = file_server(body.clone(), opts);
    let save = dir.join("dup.bin");
    let url = server.url("/dup.bin");

    let task = DownloadTask::new(61, url, "dup.bin".into(), save.clone(), 2, false, None);
    assert!(task.start());
    // worker 正在跑：重复 start / resume 必须被拒绝（不并发第二个 worker）
    assert!(!task.resume(), "active=true 时 resume() 应返回 false");
    assert!(!task.start(), "active=true 时 start() 应返回 false");

    assert!(
        task.wait_finished(Duration::from_secs(30)),
        "下载未完成: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(fs::read(&save).unwrap(), body);

    // 只有一个 worker：只探测一次 HEAD，每个分片只请求一次
    let reqs = stats.snapshot();
    let heads = reqs.iter().filter(|(m, _, _)| m == "HEAD").count();
    assert_eq!(heads, 1, "不应有第二个 worker 探测: {reqs:?}");
    let ranges = stats.range_requests();
    assert_eq!(ranges.len(), 2, "两个分片各应只请求一次: {ranges:?}");
}

#[test]
fn cancel_cleans_parts_and_meta_and_stays_canceled() {
    let dir = TempDir::new("cancel");
    let total = 5 * 1024 * 1024 + 999;
    let body = make_body(total, 10);
    let opts = ServeOpts::throttled(16 * 1024, 6);
    let (server, _stats) = file_server(body, opts);
    let save = dir.join("cancel.bin");
    let url = server.url("/cancel.bin");

    let task = DownloadTask::new(71, url, "cancel.bin".into(), save.clone(), 3, false, None);
    assert!(task.start());
    assert!(
        wait_until(Duration::from_secs(10), || task.snapshot().downloaded_bytes
            >= 128 * 1024),
        "限速下载迟迟没有进度: {:?}",
        task.snapshot()
    );
    assert!(!task.snapshot().state.is_finished());

    task.cancel();
    // 状态立即变为 Canceled
    assert_eq!(task.snapshot().state, DownloadState::Canceled);
    assert_eq!(task.state_text(), "已取消");
    assert!(task.is_finished());
    // 等 worker 完全退出（退出守卫会再做一次清理）
    assert!(
        wait_until(Duration::from_secs(5), || !task.snapshot().active),
        "取消后 worker 未退出: {:?}",
        task.snapshot()
    );

    let check_clean = |when: &str| {
        let snap = task.snapshot();
        assert_eq!(
            snap.state,
            DownloadState::Canceled,
            "{when}: 不应被改成 {:?}",
            snap.state
        );
        assert!(!snap.active, "{when}: active 应为 false");
        assert!(!save.exists(), "{when}: 目标文件不应存在");
        assert!(
            part_files(&save).is_empty(),
            "{when}: 分片应全部清理，残留 {:?}",
            part_files(&save)
        );
        assert!(!meta_path(&save).exists(), "{when}: 元数据应已清理");
        assert!(!merging_path(&save).exists(), "{when}: 不应残留 .merging");
        assert!(
            dir_names(dir.path()).is_empty(),
            "{when}: 目录应干净，实际 {:?}",
            dir_names(dir.path())
        );
    };
    check_clean("取消刚结束");

    // 取消后不能再合并/完成，也不能被 start/resume 复活
    assert!(!task.resume(), "已取消任务 resume() 应返回 false");
    assert!(!task.start(), "已取消任务 start() 应返回 false");
    thread::sleep(Duration::from_millis(250));
    check_clean("等待 250ms 后");
    assert_eq!(task.state_text(), "已取消");
    assert!(task.wait_finished(Duration::from_millis(100)));
}

#[test]
fn cancel_after_pause_cleans_kept_files() {
    let dir = TempDir::new("cancel_paused");
    let total = 4 * 1024 * 1024 + 321;
    let body = make_body(total, 11);
    let opts = ServeOpts::throttled(16 * 1024, 6);
    let (server, _stats) = file_server(body, opts);
    let save = dir.join("pc.bin");
    let url = server.url("/pc.bin");

    let task = DownloadTask::new(81, url, "pc.bin".into(), save.clone(), 2, false, None);
    assert!(task.start());
    assert!(
        wait_until(Duration::from_secs(10), || task.snapshot().downloaded_bytes
            >= 128 * 1024),
        "限速下载迟迟没有进度: {:?}",
        task.snapshot()
    );
    task.pause();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let s = task.snapshot();
            s.state == DownloadState::Paused && !s.active
        }),
        "暂停后 worker 未在超时内退出: {:?}",
        task.snapshot()
    );
    // 暂停时保留
    assert!(part_files(&save).len() == 2);
    assert!(meta_path(&save).exists());

    // 再取消：保留的分片与 meta 必须清干净
    task.cancel();
    assert_eq!(task.snapshot().state, DownloadState::Canceled);
    assert!(!task.snapshot().active);
    assert!(!save.exists());
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());
    assert!(!merging_path(&save).exists());
    assert!(
        dir_names(dir.path()).is_empty(),
        "目录应干净，实际 {:?}",
        dir_names(dir.path())
    );
    thread::sleep(Duration::from_millis(100));
    assert_eq!(task.snapshot().state, DownloadState::Canceled);
}

#[test]
fn zip_download_extracts_to_target_and_sets_message() {
    let dir = TempDir::new("unzip_task");
    // 内存里生成一个合法 zip
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts_zip =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("mod/readme.txt", opts_zip).unwrap();
    writer.write_all(b"hello warband mod").unwrap();
    writer.start_file("mod/data.bin", opts_zip).unwrap();
    let inner = make_body(3000, 13);
    writer.write_all(&inner).unwrap();
    writer.start_file("mod/sub/extra.txt", opts_zip).unwrap();
    writer.write_all(b"nested file").unwrap();
    let zip_bytes = writer.finish().unwrap().into_inner();
    assert!(zip_bytes.len() < 100_000);

    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    let (server, _stats) = file_server(zip_bytes.clone(), opts);
    let save = dir.join("cool-mod.zip");
    let out = dir.join("unzipped");
    let url = server.url("/cool-mod.zip");

    let task = DownloadTask::new(
        91,
        url,
        "cool-mod.zip".into(),
        save.clone(),
        2,
        true,
        Some(out.clone()),
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "zip 下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.error, "");
    assert_eq!(snap.message, format!("已完成并解压到 {}", out.display()));
    assert_eq!(snap.total_bytes, zip_bytes.len() as u64);
    assert_eq!(snap.downloaded_bytes, zip_bytes.len() as u64);
    assert!(!snap.active);
    // 压缩包本身保留，解压结果正确
    assert_eq!(fs::read(&save).unwrap(), zip_bytes);
    assert_eq!(
        fs::read(out.join("mod/readme.txt")).unwrap(),
        b"hello warband mod"
    );
    assert_eq!(fs::read(out.join("mod/data.bin")).unwrap(), inner);
    assert_eq!(
        fs::read(out.join("mod/sub/extra.txt")).unwrap(),
        b"nested file"
    );
    // 下载临时文件清理，目录里只剩目标 zip 与解压目录
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());
    let names = dir_names(dir.path());
    assert_eq!(
        names,
        vec!["cool-mod.zip".to_string(), "unzipped".to_string()]
    );
}

#[test]
fn bad_zip_stays_completed_with_unzip_failure_message() {
    let dir = TempDir::new("bad_zip");
    let body = b"this is definitely not a zip archive, just garbage bytes for the test".to_vec();
    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    let (server, _stats) = file_server(body.clone(), opts);
    let save = dir.join("broken.zip");
    let out = dir.join("out_broken");
    let url = server.url("/broken.zip");

    let task = DownloadTask::new(
        92,
        url,
        "broken.zip".into(),
        save.clone(),
        2,
        true,
        Some(out.clone()),
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(
        snap.state,
        DownloadState::Completed,
        "解压失败不应把任务改成 Failed"
    );
    assert_eq!(snap.error, "");
    assert!(
        snap.message.starts_with("已下载，但解压失败："),
        "message 应说明解压失败: {}",
        snap.message
    );
    assert_eq!(task.state_text(), "已完成");
    assert_eq!(fs::read(&save).unwrap(), body, "原文件应保留");
    assert!(part_files(&save).is_empty());
    assert!(!meta_path(&save).exists());
    // 未指定解压 / 非 zip / 未启用 unzip 时不应解压
    let _ = out;
}

#[test]
fn zip_slip_archive_downloaded_with_unzip_enabled_is_rejected_safely() {
    let dir = TempDir::new("slip_task");
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts_zip =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("good.txt", opts_zip).unwrap();
    writer.write_all(b"good").unwrap();
    writer.start_file("../escaped.txt", opts_zip).unwrap();
    writer.write_all(b"evil").unwrap();
    let zip_bytes = writer.finish().unwrap().into_inner();
    let (server, _stats) = file_server(
        zip_bytes,
        ServeOpts {
            support_range: false,
            advertise_ranges: false,
            ..ServeOpts::default()
        },
    );
    let save = dir.join("slip.zip");
    let out = dir.join("extract_here");
    let url = server.url("/slip.zip");

    let task = DownloadTask::new(
        93,
        url,
        "slip.zip".into(),
        save.clone(),
        2,
        true,
        Some(out.clone()),
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.error, "");
    assert!(
        snap.message.starts_with("已下载，但解压失败："),
        "message: {}",
        snap.message
    );
    assert!(
        snap.message.contains("非法路径") || snap.message.contains("目录穿越"),
        "message: {}",
        snap.message
    );
    // 不能有任何文件逃出解压目录
    assert!(!dir.join("escaped.txt").exists(), "zip slip 文件不应被写出");
    assert!(
        !out.join("good.txt").exists(),
        "检测到非法条目后整包不应写出任何文件"
    );
    assert!(save.exists(), "下载的 zip 本身应保留");
}

#[test]
fn not_a_zip_or_non_zip_target_does_not_trigger_unzip() {
    let dir = TempDir::new("no_unzip");
    let body = make_body(50_000, 14);
    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    // 1) 非 .zip 文件即使 unzip=true 也不解压
    let (server, _stats) = file_server(body.clone(), opts.clone());
    let save = dir.join("plain.bin");
    let out = dir.join("out_plain");
    let task = DownloadTask::new(
        94,
        server.url("/plain.bin"),
        "plain.bin".into(),
        save.clone(),
        2,
        true,
        Some(out.clone()),
    );
    assert!(task.start());
    assert!(task.wait_finished(Duration::from_secs(15)));
    assert_eq!(task.snapshot().state, DownloadState::Completed);
    assert_eq!(task.snapshot().message, "已完成");
    assert!(!out.exists(), "非 zip 不应创建解压目录");
    assert_eq!(fs::read(&save).unwrap(), body);

    // 2) .zip 文件但 unzip=false 也不解压
    let (server2, _stats2) = file_server(body.clone(), opts);
    let save2 = dir.join("keep.zip");
    let out2 = dir.join("out_keep");
    let task2 = DownloadTask::new(
        95,
        server2.url("/keep.zip"),
        "keep.zip".into(),
        save2.clone(),
        2,
        false,
        Some(out2.clone()),
    );
    assert!(task2.start());
    assert!(task2.wait_finished(Duration::from_secs(15)));
    assert_eq!(task2.snapshot().state, DownloadState::Completed);
    assert_eq!(task2.snapshot().message, "已完成");
    assert!(!out2.exists(), "unzip=false 不应创建解压目录");
    assert_eq!(fs::read(&save2).unwrap(), body);
}

#[test]
fn http_404_fails_with_readable_error_and_state_text() {
    let dir = TempDir::new("not_found");
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_handler = Arc::clone(&attempts);
    let server = TestServer::start(move |_req, mut stream, _stop| {
        attempts_handler.fetch_add(1, Ordering::SeqCst);
        let body = b"not found";
        let _ = write_head(
            &mut stream,
            404,
            "Not Found",
            &[
                ("Content-Length", body.len().to_string()),
                ("Content-Type", "text/plain".to_string()),
            ],
        );
        let _ = stream.write_all(body);
    });
    let save = dir.join("missing.bin");
    let url = server.url("/missing.bin");

    let task = DownloadTask::new(101, url, "missing.bin".into(), save.clone(), 2, false, None);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(25)),
        "404 应在重试后失败: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Failed);
    assert!(
        snap.error.contains("404"),
        "错误信息应包含 HTTP 状态: {}",
        snap.error
    );
    assert_eq!(snap.error, task.snapshot().error);
    assert_eq!(task.state_text(), format!("失败：{}", snap.error));
    assert!(task.state_text().starts_with("失败："));
    assert!(snap.state.is_finished());
    assert_eq!(snap.message, "");
    assert!(!snap.active);
    assert!(!save.exists(), "失败的下载不应生成目标文件");
    assert_eq!(snap.downloaded_bytes, 0);
    // HEAD + GET Range 探测 + 5 次单流 (或分片) 尝试；至少 5 次重试类请求
    assert!(
        attempts.load(Ordering::SeqCst) >= 1 + 1 + MAX_ATTEMPTS as usize,
        "attempts={}",
        attempts.load(Ordering::SeqCst)
    );
    // 重试耗尽后分片/临时文件可以留存（供 resume 重试），但不应有目标文件
    cleanup_temp_files(&save);
    assert!(dir_names(dir.path()).is_empty());
}

#[test]
fn empty_url_or_save_path_fails_fast_without_network() {
    let dir = TempDir::new("validation");
    // 空 URL
    let save = dir.join("a.bin");
    let task = DownloadTask::new(
        111,
        "   ".into(),
        "a.bin".into(),
        save.clone(),
        4,
        false,
        None,
    );
    assert_eq!(task.snapshot().state, DownloadState::Waiting);
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(3)),
        "空 URL 应快速失败: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Failed);
    assert_eq!(snap.error, "下载地址为空");
    assert_eq!(task.state_text(), "失败：下载地址为空");
    assert!(!snap.active);
    assert!(!save.exists());

    // 空保存路径
    let task2 = DownloadTask::new(
        112,
        "http://127.0.0.1:1/never-used.bin".into(),
        "x.bin".into(),
        PathBuf::new(),
        4,
        false,
        None,
    );
    assert!(task2.start());
    assert!(
        task2.wait_finished(Duration::from_secs(3)),
        "空保存路径应快速失败: {:?}",
        task2.snapshot()
    );
    let snap2 = task2.snapshot();
    assert_eq!(snap2.state, DownloadState::Failed);
    assert_eq!(snap2.error, "保存路径为空");
    assert_eq!(task2.state_text(), "失败：保存路径为空");

    // 失败后允许 resume 重试（空 URL 仍会再次失败，但状态机允许进入 Waiting→Failed）
    assert!(task2.resume(), "Failed 状态允许 resume 重试");
    assert!(task2.wait_finished(Duration::from_secs(3)));
    assert_eq!(task2.snapshot().state, DownloadState::Failed);
}

#[test]
fn stale_meta_from_other_url_is_discarded_and_old_parts_cleaned() {
    let dir = TempDir::new("stale_meta");
    let old_body = make_body(120_000, 15);
    let new_body = make_body(130_000, 16);
    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    let (old_server, _old_stats) = file_server(old_body.clone(), opts.clone());
    let (new_server, _new_stats) = file_server(new_body.clone(), opts);
    let save = dir.join("switch.bin");

    // 先下一个旧 URL，把它的分片/元数据"伪造"成中断残留（模拟旧 URL 的断点文件）
    fs::write(part_path(&save, 0), b"garbage-from-old-url").unwrap();
    let old_meta = pcl_warband::download::DownloadMeta {
        url: old_server.url("/old.bin"),
        total_bytes: 4 * 1024 * 1024,
        segments: build_segments(4 * 1024 * 1024, 2),
    };
    pcl_warband::download::save_meta(&save, &old_meta).unwrap();

    // 新任务 URL 不同：不能沿用旧 meta，必须清理旧残留并从新 URL 完整下载
    let task = DownloadTask::new(
        121,
        new_server.url("/new.bin"),
        "switch.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(15)),
        "切换 URL 后下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(
        fs::read(&save).unwrap(),
        new_body,
        "不应把旧 URL 的分片混进新文件"
    );
    assert_eq!(dir_names(dir.path()), vec!["switch.bin".to_string()]);
}

#[test]
fn head_unsupported_falls_back_to_range_probe() {
    let dir = TempDir::new("head_405");
    let total = 4 * 1024 * 1024 + 1000;
    let body = make_body(total, 20);
    let stats = Arc::new(Stats::default());
    let body_handler = Arc::new(body.clone());
    let stats_handler = Arc::clone(&stats);
    let server = TestServer::start(move |req, mut stream, stop| {
        stats_handler.record(&req);
        if req.method == "HEAD" {
            let _ = write_head(
                &mut stream,
                405,
                "Method Not Allowed",
                &[
                    ("Content-Length", "0".to_string()),
                    ("Allow", "GET".to_string()),
                ],
            );
            return;
        }
        let _ = serve_file(
            &req,
            &mut stream,
            &body_handler,
            &ServeOpts::default(),
            &stop,
        );
    });
    let save = dir.join("headless.bin");
    let url = server.url("/headless.bin");

    let task = DownloadTask::new(
        131,
        url,
        "headless.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "HEAD 不支持时应回退到 GET Range 探测并完成: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, total as u64);
    assert_eq!(snap.downloaded_bytes, total as u64);
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(dir_names(dir.path()), vec!["headless.bin".to_string()]);

    // HEAD 405 → GET Range: bytes=0-0 探测（206 + Content-Range）→ 2 个分片 Range 请求
    let reqs = stats.snapshot();
    assert_eq!(reqs[0].0, "HEAD");
    assert_eq!(reqs[1].0, "GET");
    assert_eq!(reqs[1].1, Some((0, 0)));
    let mut ranges = stats.range_requests();
    assert_eq!(ranges.len(), 3, "探测 1 次 + 分片 2 次: {ranges:?}");
    ranges.sort();
    let segs = build_segments(total as u64, 2);
    assert_eq!(ranges[0], (0, 0));
    assert_eq!((ranges[1].0, ranges[1].1), (segs[0].start, segs[0].end));
    assert_eq!((ranges[2].0, ranges[2].1), (segs[1].start, segs[1].end));
}

#[test]
fn truncated_single_stream_retries_from_scratch() {
    let dir = TempDir::new("single_trunc");
    let body = make_body(180_000, 21);
    let plain_gets = Arc::new(AtomicUsize::new(0));
    let body_handler = Arc::new(body.clone());
    let counter = Arc::clone(&plain_gets);
    let server = TestServer::start(move |req, mut stream, _stop| {
        if req.method == "HEAD" {
            // 不支持 Range：HEAD 200 + Content-Length，无 Accept-Ranges
            let _ = write_head(
                &mut stream,
                200,
                "OK",
                &[("Content-Length", body_handler.len().to_string())],
            );
            return;
        }
        if req.range().is_some() {
            // 探测 GET bytes=0-0：忽略 Range 返回 200（客户端只看头就丢弃响应体）
            let _ = write_head(
                &mut stream,
                200,
                "OK",
                &[("Content-Length", body_handler.len().to_string())],
            );
            let _ = stream.write_all(&body_handler[..4096.min(body_handler.len())]);
            let _ = stream.flush();
            return;
        }
        // 真正的单流 GET：第一次只发一半就断开，第二次完整返回
        let attempt = counter.fetch_add(1, Ordering::SeqCst);
        let _ = write_head(
            &mut stream,
            200,
            "OK",
            &[("Content-Length", body_handler.len().to_string())],
        );
        if attempt == 0 {
            let cut = body_handler.len() / 2;
            let _ = stream.write_all(&body_handler[..cut]);
            let _ = stream.flush();
            return;
        }
        let _ = stream.write_all(&body_handler);
        let _ = stream.flush();
    });
    let save = dir.join("single-trunc.bin");
    let url = server.url("/single-trunc.bin");

    let task = DownloadTask::new(
        132,
        url,
        "single-trunc.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(20)),
        "单流截断后应重试成功（从头重下）: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(snap.total_bytes, body.len() as u64);
    assert_eq!(snap.downloaded_bytes, body.len() as u64);
    assert_eq!(snap.message, "已完成");
    assert_eq!(fs::read(&save).unwrap(), body);
    assert_eq!(
        plain_gets.load(Ordering::SeqCst),
        2,
        "单流截断后应从头重试一次"
    );
    assert_eq!(dir_names(dir.path()), vec!["single-trunc.bin".to_string()]);
}

#[test]
fn redownload_replaces_existing_target() {
    let dir = TempDir::new("overwrite_target");
    let body = make_body(90_000, 22);
    let opts = ServeOpts {
        support_range: false,
        advertise_ranges: false,
        ..ServeOpts::default()
    };
    let (server, _stats) = file_server(body.clone(), opts);
    let save = dir.join("existing.bin");
    fs::write(
        &save,
        b"old-target-content-much-longer-than-before-".repeat(100),
    )
    .unwrap();

    let task = DownloadTask::new(
        141,
        server.url("/existing.bin"),
        "existing.bin".into(),
        save.clone(),
        2,
        false,
        None,
    );
    assert!(task.start());
    assert!(
        task.wait_finished(Duration::from_secs(15)),
        "下载未结束: {:?}",
        task.snapshot()
    );
    let snap = task.snapshot();
    assert_eq!(snap.state, DownloadState::Completed);
    assert_eq!(
        fs::read(&save).unwrap(),
        body,
        "已有目标文件应被新下载内容替换"
    );
    assert_eq!(dir_names(dir.path()), vec!["existing.bin".to_string()]);
}
