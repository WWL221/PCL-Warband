//! 断点续传 / 多线程下载引擎（重写自旧版 ModWarbandDownloader.vb）。
//!
//! 流程：探测（HEAD，失败或未声明 Range 支持时 GET Range: bytes=0-0）
//!   → 文件 >= 4 MiB 且支持 Range 时切片（每片一个 <save>.part{i}，元数据写入 <save>.pwl.json）
//!   → 每片独立线程断点续传（最多重试 5 次）
//!   → 合并到 <save>.merging 后替换目标（单流则 <save>.part0 直接改名）
//!   → 可选解压 zip 到 unzip_to。
//!
//! 相对旧版修复的明显问题：
//! * Range 请求返回 200（服务器忽略 Range）时绝不把整份响应追加进分片；
//! * 分片响应提前结束（没写满段长）按错误重试，合并前再核对每片长度与总大小；
//! * 任一分片失败不会继续合并成 Completed；暂停/取消后旧 worker 不会误写进度或覆盖状态；
//! * 续传时按 part 文件真实长度校正 Done（比 Done 大采用文件长度，比 Done 小回退，超出段长截断）；
//! * 元数据用临时文件 + 原子替换写盘；URL 变化或元数据损坏时清理旧分片并重新开始；
//! * 单流重跑时进度计数归零；完成时记录真实字节数；解压失败仍保持 Completed。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use serde::{Deserialize, Serialize};

/// 请求使用的 User-Agent（与旧版一致）。
pub const USER_AGENT: &str = "PCL-Warband/0.1";

/// 元数据文件后缀：<save>.pwl.json。
pub const META_SUFFIX: &str = ".pwl.json";
/// 合并临时文件后缀：<save>.merging。
pub const MERGING_SUFFIX: &str = ".merging";
/// 分片文件后缀前缀：<save>.part{i}。
pub const PART_SUFFIX: &str = ".part";
/// 达到该大小且服务器支持 Range 时才切片（4 MiB，与旧版一致）。
pub const MIN_SEGMENTED_BYTES: u64 = 4 * 1024 * 1024;
/// 每片最多尝试次数（含首次）。
pub const MAX_ATTEMPTS: u32 = 5;
/// 线程数上限（与旧版 clamp 1..=16 一致）。
pub const MAX_THREADS: usize = 16;

const META_TMP_SUFFIX: &str = ".pwl.json.tmp";
const SEGMENT_UNIT: u64 = 1024 * 1024;
const READ_BUF_SIZE: usize = 64 * 1024;
/// 重试基础间隔：第 n 次重试前等待 n-1 个基础间隔（旧版为 800ms * attempt，这里缩短以便快速失败/恢复）。
const RETRY_BASE_DELAY: Duration = Duration::from_millis(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 单次读写阻塞超时（不是整个请求的总时长，下载大文件不受影响）。
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// resume/start 遇到旧 worker 正在退出时，最多等待这么久再放弃（返回 false）。
const RESUME_WAIT_LIMIT: Duration = Duration::from_millis(300);
const MAX_SEGMENTS_IN_META: usize = 4096;

// ---------------------------------------------------------------------------
// 状态与快照
// ---------------------------------------------------------------------------

/// 下载任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadState {
    Waiting,
    Running,
    Paused,
    Merging,
    Completed,
    Failed,
    Canceled,
}

impl DownloadState {
    /// 简短中文状态名（旧版 StateText 的固定部分）。
    pub fn as_str(self) -> &'static str {
        match self {
            DownloadState::Waiting => "等待中",
            DownloadState::Running => "下载中",
            DownloadState::Paused => "已暂停",
            DownloadState::Merging => "合并分片…",
            DownloadState::Completed => "已完成",
            DownloadState::Failed => "失败",
            DownloadState::Canceled => "已取消",
        }
    }

    /// 是否已终结（已完成 / 失败 / 已取消）。终结状态不会再被后台 worker 改写。
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Canceled
        )
    }
}

impl std::fmt::Display for DownloadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 供 UI 轮询的不可变快照（加锁时间极短，不含 IO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSnapshot {
    pub state: DownloadState,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub error: String,
    pub message: String,
    /// worker 线程是否仍在运行（暂停后可能短暂为 true，直到旧 worker 真正退出）。
    pub active: bool,
}

// ---------------------------------------------------------------------------
// 分片元数据（兼容旧版 Newtonsoft 的 PascalCase 字段，也接受 snake_case）
// ---------------------------------------------------------------------------

/// 分片进度。序列化为 {"Start":..,"End":..,"Done":..}。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DownloadSegment {
    #[serde(alias = "start")]
    pub start: u64,
    /// 闭区间终点（含）。
    #[serde(alias = "end")]
    pub end: u64,
    #[serde(alias = "done")]
    pub done: u64,
}

impl DownloadSegment {
    /// 分片总字节数（闭区间）；end < start 时为 0。
    pub fn len(&self) -> u64 {
        if self.end >= self.start {
            self.end - self.start + 1
        } else {
            0
        }
    }

    pub fn is_empty(&self) -> bool {
        self.end < self.start
    }

    pub fn is_complete(&self) -> bool {
        self.len() > 0 && self.done >= self.len()
    }
}

/// <save>.pwl.json 的内容。序列化为 {"Url":..,"TotalBytes":..,"Segments":[...]}。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DownloadMeta {
    #[serde(alias = "url")]
    pub url: String,
    #[serde(alias = "total_bytes")]
    pub total_bytes: u64,
    #[serde(alias = "segments")]
    pub segments: Vec<DownloadSegment>,
}

impl DownloadMeta {
    /// 结构自洽性检查：分片从 0 开始连续、无重叠、无空洞，并恰好覆盖 0..TotalBytes。
    /// 不检查 Done 是否超过段长（续传时会按 part 文件真实长度校正）。
    pub fn is_valid(&self) -> bool {
        if self.total_bytes == 0
            || self.segments.is_empty()
            || self.segments.len() > MAX_SEGMENTS_IN_META
        {
            return false;
        }
        let mut expected_start: u64 = 0;
        for seg in &self.segments {
            if seg.start != expected_start || seg.end < seg.start {
                return false;
            }
            match seg.end.checked_add(1) {
                Some(next) => expected_start = next,
                None => return false,
            }
        }
        expected_start == self.total_bytes
    }

    /// 是否可用于该 URL 的断点续传。
    pub fn is_usable_for(&self, url: &str) -> bool {
        self.url == url && self.is_valid()
    }
}

/// 拼接后缀（直接追加到整个文件名之后，不替换扩展名）。
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// <save>.pwl.json
pub fn meta_path(save_path: &Path) -> PathBuf {
    append_suffix(save_path, META_SUFFIX)
}

/// <save>.pwl.json.tmp（元数据原子替换用的临时文件）
pub fn meta_tmp_path(save_path: &Path) -> PathBuf {
    append_suffix(save_path, META_TMP_SUFFIX)
}

/// <save>.merging
pub fn merging_path(save_path: &Path) -> PathBuf {
    append_suffix(save_path, MERGING_SUFFIX)
}

/// <save>.part{index}
pub fn part_path(save_path: &Path, index: usize) -> PathBuf {
    append_suffix(save_path, &format!("{PART_SUFFIX}{index}"))
}

/// save_path 所在目录；无目录部分（纯文件名）时视为当前目录 "."。
fn parent_dir(save_path: &Path) -> PathBuf {
    match save_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// 通配前缀 <filename>.part。
fn part_prefix(save_path: &Path) -> Option<String> {
    let name = save_path.file_name()?;
    Some(format!("{}{PART_SUFFIX}", name.to_string_lossy()))
}

/// 列出该保存路径对应的分片文件（只含数字后缀的 <save>.part{i}），按数字序号升序。
/// 目录不存在或没有分片时返回空 Vec。
pub fn part_files(save_path: &Path) -> Vec<PathBuf> {
    let Some(prefix) = part_prefix(save_path) else {
        return Vec::new();
    };
    let raw_parent = save_path.parent();
    let bare = raw_parent.map(|p| p.as_os_str().is_empty()).unwrap_or(true);
    let dir = if bare {
        Path::new(".")
    } else {
        raw_parent.unwrap_or(Path::new("."))
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(usize, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let Some(rest) = name_text.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(index) = rest.parse::<usize>() else {
            continue;
        };
        let path = if bare {
            PathBuf::from(name)
        } else {
            entry.path()
        };
        found.push((index, path));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, p)| p).collect()
}

/// 删除 <save>.part*（按旧版前缀语义，包含非数字后缀的残留），忽略失败。
fn cleanup_part_prefix(save_path: &Path) {
    let Some(prefix) = part_prefix(save_path) else {
        return;
    };
    let dir = parent_dir(save_path);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(prefix.as_str())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn remove_file_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

/// 清理 <save>.part*、<save>.pwl.json、<save>.pwl.json.tmp、<save>.merging（不碰目标文件本身）。
pub fn cleanup_temp_files(save_path: &Path) {
    cleanup_part_prefix(save_path);
    remove_file_if_exists(&meta_path(save_path));
    remove_file_if_exists(&meta_tmp_path(save_path));
    remove_file_if_exists(&merging_path(save_path));
}

/// 读取元数据；文件不存在、损坏或字段缺失时返回 None。
pub fn load_meta(save_path: &Path) -> Option<DownloadMeta> {
    let text = fs::read_to_string(meta_path(save_path)).ok()?;
    serde_json::from_str::<DownloadMeta>(&text).ok()
}

/// 序列化并原子写入元数据（先写 <save>.pwl.json.tmp 再替换）。
pub fn save_meta(save_path: &Path, meta: &DownloadMeta) -> io::Result<()> {
    let json = serde_json::to_string(meta).map_err(io::Error::other)?;
    let tmp = meta_tmp_path(save_path);
    if let Err(e) = fs::write(&tmp, json.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match crate::util::atomic_replace(&tmp, &meta_path(save_path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 按旧版算法切片：片数 = max(1, min(threads, ceil(total / 1 MiB)))，均分余数归最后一片。
pub fn build_segments(total_bytes: u64, threads: usize) -> Vec<DownloadSegment> {
    if total_bytes == 0 {
        return Vec::new();
    }
    let threads = threads.clamp(1, MAX_THREADS) as u64;
    let count = threads.min(total_bytes.div_ceil(SEGMENT_UNIT)).max(1);
    let size = total_bytes / count;
    let mut segments = Vec::with_capacity(count as usize);
    for i in 0..count {
        let start = i * size;
        let end = if i == count - 1 {
            total_bytes - 1
        } else {
            (i + 1) * size - 1
        };
        segments.push(DownloadSegment {
            start,
            end,
            done: 0,
        });
    }
    segments
}

// ---------------------------------------------------------------------------
// URL 工具
// ---------------------------------------------------------------------------

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 百分号解码（'+' 不转换为空格，与 .NET Uri.UnescapeDataString 一致）；非法 UTF-8 用替换字符兜底。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

/// 从 URL 猜文件名：先去掉 ? 和 # 之后的内容，取最后一段并百分号解码；
/// 含 '.' 且字符数不超过 120 才返回，否则返回空串（旧版语义）。
pub fn guess_file_name(url: &str) -> String {
    let clean = url.split(['?', '#']).next().unwrap_or("");
    let candidate = clean.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(candidate);
    if decoded.contains('.') && decoded.chars().count() <= 120 {
        decoded
    } else {
        String::new()
    }
}

/// 识别常见网盘分享页（提示用户需要直链）。未识别返回 None。
pub fn netdisk_name(url: &str) -> Option<&'static str> {
    if url.trim().is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("pan.baidu.com") {
        return Some("百度网盘");
    }
    if lower.contains("123pan.com") || lower.contains("123684.com") {
        return Some("123 网盘");
    }
    if lower.contains("pan.quark.cn") {
        return Some("夸克网盘");
    }
    if lower.contains("aliyundrive.com") || lower.contains("alipan.com") {
        return Some("阿里云盘");
    }
    if lower.contains("lanzou") {
        return Some("蓝奏云");
    }
    if lower.contains("cloud.189.cn") {
        return Some("天翼云盘");
    }
    if lower.contains("caiyun.139.com") {
        return Some("移动云盘");
    }
    None
}

// ---------------------------------------------------------------------------
// 下载任务
// ---------------------------------------------------------------------------

struct Inner {
    state: DownloadState,
    /// 当前（最近一次）run 的停止令牌。每次 start/resume 都换全新的 Arc，旧 token 永不复用。
    token: Arc<AtomicBool>,
    error: String,
    message: String,
}

fn lock_inner(mutex: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 一个下载任务。通过 Arc 共享；公开字段只读，状态通过 snapshot() 获取。
pub struct DownloadTask {
    pub id: u64,
    pub url: String,
    pub file_name: String,
    pub save_path: PathBuf,
    /// 已 clamp 到 1..=16。
    pub threads: usize,
    pub unzip: bool,
    pub unzip_to: Option<PathBuf>,
    inner: Mutex<Inner>,
    /// worker 是否在跑（由 worker 退出守卫最后清零）。
    active: AtomicBool,
    total_bytes: AtomicU64,
    downloaded_bytes: AtomicU64,
}

impl std::fmt::Debug for DownloadTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = lock_inner(&self.inner);
        f.debug_struct("DownloadTask")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("file_name", &self.file_name)
            .field("save_path", &self.save_path)
            .field("threads", &self.threads)
            .field("unzip", &self.unzip)
            .field("unzip_to", &self.unzip_to)
            .field("state", &inner.state)
            .field("total_bytes", &self.total_bytes.load(Ordering::SeqCst))
            .field(
                "downloaded_bytes",
                &self.downloaded_bytes.load(Ordering::SeqCst),
            )
            .field("error", &inner.error)
            .field("message", &inner.message)
            .field("active", &self.active.load(Ordering::SeqCst))
            .finish()
    }
}

impl DownloadTask {
    /// 创建任务（状态 Waiting，尚未启动）。threads 会被 clamp 到 1..=16。
    /// unzip_to 传空路径等价于 None。
    pub fn new(
        id: u64,
        url: String,
        file_name: String,
        save_path: PathBuf,
        threads: usize,
        unzip: bool,
        unzip_to: Option<PathBuf>,
    ) -> Arc<DownloadTask> {
        let unzip_to = unzip_to.filter(|p| !p.as_os_str().is_empty());
        Arc::new(DownloadTask {
            id,
            url: url.trim().to_string(),
            file_name,
            save_path,
            threads: threads.clamp(1, MAX_THREADS),
            unzip,
            unzip_to,
            inner: Mutex::new(Inner {
                state: DownloadState::Waiting,
                token: Arc::new(AtomicBool::new(false)),
                error: String::new(),
                message: String::new(),
            }),
            active: AtomicBool::new(false),
            total_bytes: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
        })
    }

    /// 开始下载（也接受 Paused / Failed 状态，等价于恢复）。返回是否成功启动 worker。
    /// 已有 worker 在跑时返回 false，绝不会并发两个 worker 写同一批分片。
    pub fn start(self: &Arc<Self>) -> bool {
        self.start_or_resume()
    }

    /// 继续已暂停 / 失败的任务。worker 仍在退出途中时最多安全等待 300ms；
    /// 仍未结束则返回 false（调用方可稍后重试，snapshot().active 会变 false）。
    pub fn resume(self: &Arc<Self>) -> bool {
        self.start_or_resume()
    }

    fn start_or_resume(self: &Arc<Self>) -> bool {
        if self.try_claim().is_ok() {
            return true;
        }
        // 刚暂停又立刻继续：旧 worker 可能还在退出（等待网络读返回/收尾清理）。
        // 短暂等待它结束再重试，避免并发 worker；超时返回 false。
        let wait_until = Instant::now() + RESUME_WAIT_LIMIT;
        loop {
            let (state, active) = {
                let inner = lock_inner(&self.inner);
                (inner.state, self.active.load(Ordering::SeqCst))
            };
            // 只有“旧 worker 正在退出、状态已落回 Paused/Failed”才值得等它收尾；
            // 新 worker 刚启动（Waiting）或正在跑（Running）时重复 start/resume 立即返回 false。
            let may_continue = matches!(state, DownloadState::Paused | DownloadState::Failed);
            if active && may_continue && Instant::now() < wait_until {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            break;
        }
        self.try_claim().is_ok()
    }

    /// 原子地认领 worker 槽位：仅在无 active worker 且状态允许时启动新线程。
    fn try_claim(self: &Arc<Self>) -> Result<(), ()> {
        let mut inner = lock_inner(&self.inner);
        if self.active.load(Ordering::SeqCst) {
            return Err(());
        }
        match inner.state {
            DownloadState::Waiting | DownloadState::Paused | DownloadState::Failed => {}
            _ => return Err(()),
        }
        let token = Arc::new(AtomicBool::new(false));
        inner.token = Arc::clone(&token);
        inner.error.clear();
        inner.message.clear();
        inner.state = DownloadState::Waiting;
        self.active.store(true, Ordering::SeqCst);
        let task = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("pwl-download-{}", self.id))
            .spawn(move || run_worker(task, token));
        match spawned {
            Ok(_handle) => Ok(()),
            Err(e) => {
                self.active.store(false, Ordering::SeqCst);
                inner.state = DownloadState::Failed;
                inner.error = format!("无法启动下载线程：{e}");
                inner.message.clear();
                Err(())
            }
        }
    }

    /// 请求暂停：状态立即变为 Paused，只置当前 run 的 stop token；分片与元数据保留以便续传。
    /// 对已完成 / 已取消 / 已失败的任务无效。
    pub fn pause(&self) {
        let mut inner = lock_inner(&self.inner);
        match inner.state {
            DownloadState::Waiting | DownloadState::Running | DownloadState::Merging => {
                inner.token.store(true, Ordering::SeqCst);
                inner.state = DownloadState::Paused;
            }
            _ => {}
        }
    }

    /// 取消任务：状态立即变为 Canceled，并清理 <save>.part*、<save>.pwl.json、<save>*.merging。
    /// 取消后不会再合并成 Completed；对已完成任务无效（不会删除已下载文件）。
    pub fn cancel(self: &Arc<Self>) {
        {
            let mut inner = lock_inner(&self.inner);
            match inner.state {
                DownloadState::Completed | DownloadState::Canceled => return,
                _ => {}
            }
            inner.token.store(true, Ordering::SeqCst);
            inner.state = DownloadState::Canceled;
            inner.message.clear();
        }
        cleanup_temp_files(&self.save_path);
    }

    /// 当前状态快照。
    pub fn snapshot(&self) -> DownloadSnapshot {
        let inner = lock_inner(&self.inner);
        DownloadSnapshot {
            state: inner.state,
            total_bytes: self.total_bytes.load(Ordering::SeqCst),
            downloaded_bytes: self.downloaded_bytes.load(Ordering::SeqCst),
            error: inner.error.clone(),
            message: inner.message.clone(),
            active: self.active.load(Ordering::SeqCst),
        }
    }

    /// 状态文案；Failed 返回 "失败：{error}"。
    pub fn state_text(&self) -> String {
        let inner = lock_inner(&self.inner);
        match inner.state {
            DownloadState::Failed => {
                if inner.error.is_empty() {
                    "失败：未知错误".to_string()
                } else {
                    format!("失败：{}", inner.error)
                }
            }
            other => other.as_str().to_string(),
        }
    }

    /// 是否仍在进行（未终结）。
    pub fn is_finished(&self) -> bool {
        lock_inner(&self.inner).state.is_finished()
    }

    /// worker 是否仍在运行。
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    /// 轮询等待任务终结且 worker 完全退出（含解压/清理收尾）；超时返回 false。
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = self.snapshot();
            if snap.state.is_finished() && !snap.active {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// 创建任务并立即开始下载（不阻塞），对应旧版 WarbandStartDownload。
pub fn start_download(
    id: u64,
    url: String,
    file_name: String,
    save_path: PathBuf,
    threads: usize,
    unzip: bool,
    unzip_to: Option<PathBuf>,
) -> Arc<DownloadTask> {
    let task = DownloadTask::new(id, url, file_name, save_path, threads, unzip, unzip_to);
    task.start();
    task
}

// ---------------------------------------------------------------------------
// Worker 生命周期
// ---------------------------------------------------------------------------

/// worker 退出守卫：兜底状态、取消后的最终清理，并最后把 active 置 false。
struct WorkerGuard {
    task: Arc<DownloadTask>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let (canceled, save_path) = {
            let mut inner = lock_inner(&self.task.inner);
            if matches!(
                inner.state,
                DownloadState::Waiting | DownloadState::Running | DownloadState::Merging
            ) {
                // 正常情况下不会走到这里（worker 返回前已落终态/暂停态）；仅 panic 等异常路径兜底
                inner.state = DownloadState::Failed;
                if inner.error.is_empty() {
                    inner.error = "下载线程异常退出".to_string();
                }
                inner.message.clear();
            }
            (
                inner.state == DownloadState::Canceled,
                self.task.save_path.clone(),
            )
        };
        if canceled {
            // cancel() 之后 worker 可能又创建了 part/merging/meta；退出前再清一次
            cleanup_temp_files(&save_path);
        }
        self.task.active.store(false, Ordering::SeqCst);
    }
}

fn run_worker(task: Arc<DownloadTask>, token: Arc<AtomicBool>) {
    let _guard = WorkerGuard {
        task: Arc::clone(&task),
    };
    run_worker_inner(&task, &token);
}

/// 仅当尚未被暂停/取消时切到 Running。
fn enter_running(task: &DownloadTask, token: &AtomicBool) -> bool {
    let mut inner = lock_inner(&task.inner);
    if token.load(Ordering::SeqCst) {
        return false;
    }
    inner.state = DownloadState::Running;
    true
}

fn mark_failed(task: &DownloadTask, token: &AtomicBool, message: String) {
    let mut inner = lock_inner(&task.inner);
    if token.load(Ordering::SeqCst)
        || matches!(
            inner.state,
            DownloadState::Paused | DownloadState::Canceled | DownloadState::Completed
        )
    {
        return;
    }
    inner.state = DownloadState::Failed;
    inner.error = if message.trim().is_empty() {
        "未知错误".to_string()
    } else {
        message
    };
    inner.message.clear();
}

fn set_message(task: &DownloadTask, message: &str) {
    lock_inner(&task.inner).message = message.to_string();
}

fn ends_with_zip(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase().ends_with(".zip"))
        .unwrap_or(false)
}

fn run_worker_inner(task: &Arc<DownloadTask>, token: &Arc<AtomicBool>) {
    if token.load(Ordering::SeqCst) {
        return;
    }
    if task.save_path.as_os_str().is_empty() {
        mark_failed(task, token, "保存路径为空".to_string());
        return;
    }
    if task.url.trim().is_empty() {
        mark_failed(task, token, "下载地址为空".to_string());
        return;
    }
    if task.save_path.is_dir() {
        mark_failed(
            task,
            token,
            format!("保存路径是一个目录：{}", task.save_path.display()),
        );
        return;
    }
    let save_path = task.save_path.clone();
    let parent = parent_dir(&save_path);
    if let Err(e) = fs::create_dir_all(&parent) {
        mark_failed(
            task,
            token,
            format!("无法创建保存目录 {}：{e}", parent.display()),
        );
        return;
    }
    if !enter_running(task, token) {
        return;
    }
    let client = match build_client() {
        Ok(c) => c,
        Err(e) => {
            mark_failed(task, token, format!("无法创建 HTTP 客户端：{e}"));
            return;
        }
    };

    // 1) 续传：存在同 URL 且结构自洽的元数据就直接沿用，不再探测
    let mut segmented_meta: Option<DownloadMeta> = None;
    if let Some(meta) = load_meta(&save_path) {
        if meta.is_usable_for(&task.url) {
            task.total_bytes.store(meta.total_bytes, Ordering::SeqCst);
            segmented_meta = Some(meta);
        }
    }

    // 2) 没有可用元数据：清理旧 URL / 损坏元数据留下的残留，重新探测
    if segmented_meta.is_none() {
        if token.load(Ordering::SeqCst) {
            return;
        }
        cleanup_temp_files(&save_path);
        if token.load(Ordering::SeqCst) {
            return;
        }
        let probe_result = match probe(&client, &task.url, token) {
            ProbeOutcome::Stopped => return,
            ProbeOutcome::Done(r) => r,
        };
        if token.load(Ordering::SeqCst) {
            return;
        }
        task.total_bytes
            .store(probe_result.total_bytes, Ordering::SeqCst);
        if probe_result.range_supported && probe_result.total_bytes >= MIN_SEGMENTED_BYTES {
            let meta = DownloadMeta {
                url: task.url.clone(),
                total_bytes: probe_result.total_bytes,
                segments: build_segments(probe_result.total_bytes, task.threads),
            };
            // 元数据写盘失败不立即判死：只要分片能写，下载仍可完成（只是本次无法跨进程续传）
            let _ = save_meta(&save_path, &meta);
            segmented_meta = Some(meta);
        }
    }

    match segmented_meta {
        Some(meta) => run_segmented(task, token, &client, &save_path, meta),
        None => run_single(task, token, &client, &save_path),
    }
}

fn build_client() -> Result<Client, String> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        // blocking Client 的 timeout 作用于连接与单次读写，不是整个请求的总时长
        .timeout(IO_TIMEOUT)
        .pool_max_idle_per_host(MAX_THREADS)
        .build()
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 探测
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct ProbeResult {
    total_bytes: u64,
    range_supported: bool,
}

enum ProbeOutcome {
    Done(ProbeResult),
    Stopped,
}

/// 从响应头读取 Content-Length（HEAD 响应不能依赖 reqwest 的 body 长度推断）。
fn header_content_length(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// 解析 Content-Range: bytes start-end/total（total 可为 *）。非法返回 None。
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let text = value.trim();
    let ws = text.find(char::is_whitespace)?;
    let (unit, rest) = text.split_at(ws);
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let rest = rest.trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_text, end_text) = range_part.trim().split_once('-')?;
    let start = start_text.trim().parse::<u64>().ok()?;
    let end = end_text.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total_text = total_part.trim();
    let total = if total_text == "*" {
        None
    } else {
        let t = total_text.parse::<u64>().ok()?;
        if t == 0 || end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

/// 探测文件大小与 Range 支持：
/// 先 HEAD（Content-Length 且 Accept-Ranges 含 bytes 即认为支持 Range）；
/// 否则 GET Range: bytes=0-0，只有 206 且 Content-Range 给出总大小才算支持 Range。
fn probe(client: &Client, url: &str, token: &AtomicBool) -> ProbeOutcome {
    let mut total: u64 = 0;

    if token.load(Ordering::SeqCst) {
        return ProbeOutcome::Stopped;
    }
    if let Ok(resp) = client
        .head(url)
        .timeout(PROBE_TIMEOUT)
        .header(ACCEPT_ENCODING, "identity")
        .send()
    {
        let status = resp.status();
        // 注意：HEAD 响应没有响应体，reqwest 的 content_length() 在 HEAD 上不可靠，
        // 必须直接读取 Content-Length 响应头。
        let len = header_content_length(resp.headers());
        let accept = resp
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        drop(resp);
        if status.is_success() {
            total = len;
            if total > 0 && accept.contains("bytes") {
                return ProbeOutcome::Done(ProbeResult {
                    total_bytes: total,
                    range_supported: true,
                });
            }
        }
    }

    if token.load(Ordering::SeqCst) {
        return ProbeOutcome::Stopped;
    }
    // 不读取响应体直接丢弃（服务器忽略 Range 时可能正在发送整个文件）
    if let Ok(resp) = client
        .get(url)
        .timeout(PROBE_TIMEOUT)
        .header(ACCEPT_ENCODING, "identity")
        .header(RANGE, "bytes=0-0")
        .send()
    {
        let status = resp.status();
        let headers = resp.headers().clone();
        let resp_len = header_content_length(&headers);
        drop(resp);
        if status == StatusCode::PARTIAL_CONTENT {
            if let Some((_, _, Some(cr_total))) = headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
            {
                if cr_total > 0 {
                    return ProbeOutcome::Done(ProbeResult {
                        total_bytes: cr_total,
                        range_supported: true,
                    });
                }
            }
        } else if status == StatusCode::OK && total == 0 && resp_len > 0 {
            total = resp_len;
        }
    }
    ProbeOutcome::Done(ProbeResult {
        total_bytes: total,
        range_supported: false,
    })
}

// ---------------------------------------------------------------------------
// 分片下载
// ---------------------------------------------------------------------------

struct RunCtx {
    task: Arc<DownloadTask>,
    token: Arc<AtomicBool>,
    /// 某个分片最终失败时置位，让其它分片尽快停止（不改变 Paused/Canceled 语义）。
    abort: Arc<AtomicBool>,
    client: Client,
    url: String,
    save_path: PathBuf,
}

impl RunCtx {
    fn is_stopped(&self) -> bool {
        self.token.load(Ordering::SeqCst) || self.abort.load(Ordering::SeqCst)
    }
}

fn lock_state(mutex: &Mutex<DownloadMeta>) -> MutexGuard<'_, DownloadMeta> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 把分片 index 的 Done 设为 new_done（自动 clamp 到段长），并同步调整 downloaded_bytes，返回生效值。
fn set_segment_done(
    ctx: &RunCtx,
    state: &Arc<Mutex<DownloadMeta>>,
    index: usize,
    new_done: u64,
) -> u64 {
    let (prev, effective) = {
        let mut guard = lock_state(state);
        match guard.segments.get_mut(index) {
            Some(seg) => {
                let len = seg.len();
                let prev = seg.done;
                let eff = new_done.min(len);
                seg.done = eff;
                (prev, eff)
            }
            None => return 0,
        }
    };
    if effective > prev {
        ctx.task
            .downloaded_bytes
            .fetch_add(effective - prev, Ordering::SeqCst);
    } else if effective < prev {
        ctx.task
            .downloaded_bytes
            .fetch_sub(prev - effective, Ordering::SeqCst);
    }
    effective
}

/// 写入 n 字节成功后调用：Done += n（不超过段长），downloaded_bytes += 实际增量。
fn add_segment_done(ctx: &RunCtx, state: &Arc<Mutex<DownloadMeta>>, index: usize, delta: u64) {
    let effective = {
        let mut guard = lock_state(state);
        match guard.segments.get_mut(index) {
            Some(seg) => {
                let len = seg.len();
                let before = seg.done;
                seg.done = before.saturating_add(delta).min(len);
                seg.done - before
            }
            None => 0,
        }
    };
    if effective > 0 {
        ctx.task
            .downloaded_bytes
            .fetch_add(effective, Ordering::SeqCst);
    }
}

/// 按 part 文件真实长度校正分片 Done：
/// 比 Done 大采用文件长度、比 Done 小回退；超出段长的部分截断到段长。
fn sync_segment_file(
    ctx: &RunCtx,
    state: &Arc<Mutex<DownloadMeta>>,
    index: usize,
    seg_len: u64,
) -> Result<u64, String> {
    let part = part_path(&ctx.save_path, index);
    let raw = match fs::metadata(&part) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(format!("无法读取分片文件 {} 的信息：{e}", part.display())),
    };
    let actual = if raw > seg_len {
        let file = OpenOptions::new()
            .write(true)
            .open(&part)
            .map_err(|e| format!("无法截断超长分片文件 {}：{e}", part.display()))?;
        file.set_len(seg_len)
            .map_err(|e| format!("无法截断超长分片文件 {}：{e}", part.display()))?;
        seg_len
    } else {
        raw
    };
    Ok(set_segment_done(ctx, state, index, actual))
}

fn sleep_interruptible(delay: Duration, token: &AtomicBool, abort: &AtomicBool) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if token.load(Ordering::SeqCst) || abort.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(STOP_POLL_INTERVAL));
    }
}

/// 把错误及其 source 链拼成可读文本。
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    let mut depth = 0usize;
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push_str("：");
            out.push_str(&text);
        }
        source = cause.source();
        depth += 1;
        if depth >= 4 {
            break;
        }
    }
    out
}

/// 下载一个分片（在独立线程运行）。成功返回 Ok(())；被暂停/取消/其它分片失败中止返回 Err("")；最终失败返回可读原因。
fn download_segment(
    ctx: &RunCtx,
    state: &Arc<Mutex<DownloadMeta>>,
    index: usize,
) -> Result<(), String> {
    let (seg_start, seg_end) = {
        let guard = lock_state(state);
        match guard.segments.get(index) {
            Some(seg) => (seg.start, seg.end),
            None => return Err(format!("分片 {index} 不存在")),
        }
    };
    if seg_end < seg_start {
        return Ok(());
    }
    let seg_len = seg_end - seg_start + 1;
    let part_file = part_path(&ctx.save_path, index);

    let mut done = match sync_segment_file(ctx, state, index, seg_len) {
        Ok(v) => v,
        Err(e) => {
            ctx.abort.store(true, Ordering::SeqCst);
            return Err(e);
        }
    };
    if done >= seg_len {
        return Ok(());
    }

    let mut last_error = String::new();
    let mut buf = vec![0u8; READ_BUF_SIZE];

    for attempt in 1..=MAX_ATTEMPTS {
        if ctx.is_stopped() {
            return Err(String::new());
        }
        if attempt > 1 {
            if !sleep_interruptible(RETRY_BASE_DELAY * (attempt - 1), &ctx.token, &ctx.abort) {
                return Err(String::new());
            }
        }
        // 每次尝试前按真实文件长度再校正一次（上一轮可能只写了部分，或被外部改动）
        done = match sync_segment_file(ctx, state, index, seg_len) {
            Ok(v) => v,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        if done >= seg_len {
            return Ok(());
        }
        let from = seg_start + done;
        let remaining = seg_len - done;

        let sent = ctx
            .client
            .get(&ctx.url)
            .header(RANGE, format!("bytes={from}-{seg_end}"))
            .header(ACCEPT_ENCODING, "identity")
            .send();
        let mut response = match sent {
            Ok(r) => r,
            Err(e) => {
                last_error = format!("请求失败：{}", error_chain(&e));
                continue;
            }
        };

        // 只有 206 才允许写入分片；200（服务器忽略 Range）等绝对不能 append
        let status = response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            last_error = format!(
                "服务器未按 Range 返回 206（HTTP {}），已拒绝写入分片",
                status.as_u16()
            );
            continue;
        }
        if let Some(cr_text) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        {
            match parse_content_range(cr_text) {
                Some((cr_start, _cr_end, cr_total)) => {
                    if cr_start != from {
                        last_error = format!(
                            "Content-Range 起始位置不符：期望 {from}，服务器返回 {cr_start}"
                        );
                        continue;
                    }
                    let expected_total = ctx.task.total_bytes.load(Ordering::SeqCst);
                    if let Some(cr_total) = cr_total {
                        if expected_total > 0 && cr_total != expected_total {
                            last_error = format!(
                                "远程文件大小已变化：原 {expected_total} 字节，现 {cr_total} 字节"
                            );
                            continue;
                        }
                    }
                }
                None => {
                    last_error = format!("无法解析 Content-Range：{cr_text}");
                    continue;
                }
            }
        }

        // 追加写：Done 已按文件长度校正，from - seg_start 就是当前文件应有长度
        let mut file = match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_file)
        {
            Ok(f) => f,
            Err(e) => {
                last_error = format!("无法打开分片文件 {}：{e}", part_file.display());
                continue;
            }
        };
        let actual_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if actual_len != done {
            drop(file);
            last_error = format!("分片文件长度与进度不一致（期望 {done}，实际 {actual_len}）");
            continue;
        }

        let mut written: u64 = 0;
        let mut io_error: Option<String> = None;
        let mut stopped = false;
        {
            // 只读到段尾为止；服务器多发的字节直接丢弃
            let mut reader = response.by_ref().take(remaining);
            loop {
                if ctx.is_stopped() {
                    stopped = true;
                    break;
                }
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        io_error = Some(format!("读取响应失败：{}", error_chain(&e)));
                        break;
                    }
                };
                if n == 0 {
                    break;
                }
                if ctx.is_stopped() {
                    stopped = true;
                    break;
                }
                if let Err(e) = file.write_all(&buf[..n]) {
                    io_error = Some(format!("写入分片文件失败：{e}"));
                    break;
                }
                let n64 = n as u64;
                written += n64;
                add_segment_done(ctx, state, index, n64);
                if written >= remaining {
                    break;
                }
            }
        }
        let _ = file.flush();
        drop(file);
        drop(response);

        // 以真实文件长度校正 Done 与 downloaded_bytes
        done = match sync_segment_file(ctx, state, index, seg_len) {
            Ok(v) => v,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        if stopped || ctx.is_stopped() {
            return Err(String::new());
        }
        if let Some(e) = io_error {
            last_error = e;
            continue;
        }
        if done >= seg_len {
            return Ok(());
        }
        if written >= remaining {
            last_error = format!(
                "分片 {index} 已读到请求末尾但长度仍不足：期望 {seg_len} 字节，实际 {done} 字节"
            );
        } else {
            last_error = format!("响应提前结束：本次请求 {remaining} 字节，仅收到 {written} 字节");
        }
    }

    if ctx.is_stopped() {
        return Err(String::new());
    }
    ctx.abort.store(true, Ordering::SeqCst);
    Err(format!(
        "分片 {index} 重试 {MAX_ATTEMPTS} 次仍失败：{last_error}"
    ))
}

/// 预扫描：按 part 文件真实长度校正所有分片的 Done（比 Done 大采用文件长度、小则回退、超出段长截断）。
fn rescan_segments(save_path: &Path, meta: &mut DownloadMeta) -> Result<(), String> {
    for (index, seg) in meta.segments.iter_mut().enumerate() {
        let seg_len = seg.len();
        let part = part_path(save_path, index);
        let raw = match fs::metadata(&part) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(format!("无法读取分片文件 {} 的信息：{e}", part.display())),
        };
        let actual = if raw > seg_len {
            let file = OpenOptions::new()
                .write(true)
                .open(&part)
                .map_err(|e| format!("无法截断超长分片文件 {}：{e}", part.display()))?;
            file.set_len(seg_len)
                .map_err(|e| format!("无法截断超长分片文件 {}：{e}", part.display()))?;
            seg_len
        } else {
            raw
        };
        seg.done = actual;
    }
    Ok(())
}

enum MergeError {
    Aborted,
    Failed(String),
}

/// 按 index 顺序把各分片写入 <save>.merging；失败或中止时删除 .merging。
fn merge_parts_to_file(
    save_path: &Path,
    part_count: usize,
    token: &AtomicBool,
    merging: &Path,
) -> Result<u64, MergeError> {
    let mut output = match File::create(merging) {
        Ok(f) => f,
        Err(e) => {
            return Err(MergeError::Failed(format!(
                "无法创建合并临时文件 {}：{e}",
                merging.display()
            )));
        }
    };
    let mut buf = vec![0u8; READ_BUF_SIZE];
    let mut total_written: u64 = 0;
    let mut error: Option<MergeError> = None;

    'parts: for index in 0..part_count {
        if token.load(Ordering::SeqCst) {
            error = Some(MergeError::Aborted);
            break;
        }
        let part = part_path(save_path, index);
        let mut input = match File::open(&part) {
            Ok(f) => f,
            Err(e) => {
                error = Some(MergeError::Failed(format!(
                    "无法打开分片 {}：{e}",
                    part.display()
                )));
                break;
            }
        };
        loop {
            if token.load(Ordering::SeqCst) {
                error = Some(MergeError::Aborted);
                break 'parts;
            }
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    error = Some(MergeError::Failed(format!(
                        "读取分片 {} 失败：{e}",
                        part.display()
                    )));
                    break 'parts;
                }
            };
            if let Err(e) = output.write_all(&buf[..n]) {
                error = Some(MergeError::Failed(format!("写入合并临时文件失败：{e}")));
                break 'parts;
            }
            total_written += n as u64;
        }
    }
    if error.is_none() {
        if let Err(e) = output.flush() {
            error = Some(MergeError::Failed(format!("刷新合并临时文件失败：{e}")));
        }
    }
    drop(output);
    if let Some(err) = error {
        let _ = fs::remove_file(merging);
        return Err(err);
    }
    Ok(total_written)
}

/// 在锁内完成最终提交：仅当 token 未置位且状态仍为 required_state 时，
/// 把 merging 原子替换到 save_path，清理分片/元数据，并切换到 Completed。
/// 返回 true 表示已 Completed。失败时若原因是 token 置位（暂停/取消）则只删除 merging，
/// 状态保持 Paused/Canceled；否则置 Failed。
fn commit_file(
    task: &Arc<DownloadTask>,
    token: &AtomicBool,
    merging: &Path,
    required_state: DownloadState,
    written: u64,
) -> bool {
    let mut inner = lock_inner(&task.inner);
    if token.load(Ordering::SeqCst) || inner.state != required_state {
        drop(inner);
        let _ = fs::remove_file(merging);
        return false;
    }
    if let Err(e) = crate::util::atomic_replace(merging, &task.save_path) {
        let _ = fs::remove_file(merging);
        inner.state = DownloadState::Failed;
        inner.error = format!("无法写入目标文件 {}：{e}", task.save_path.display());
        inner.message.clear();
        return false;
    }
    cleanup_temp_files(&task.save_path);
    task.total_bytes.store(written, Ordering::SeqCst);
    task.downloaded_bytes.store(written, Ordering::SeqCst);
    inner.state = DownloadState::Completed;
    inner.error.clear();
    inner.message = "已完成".to_string();
    true
}

/// 可选解压：仅当 unzip && 文件名以 .zip 结尾 && unzip_to 非空。
/// 解压失败不改变 Completed 状态，只更新 message。
fn run_post_download(task: &Arc<DownloadTask>) {
    let Some(unzip_to) = task.unzip_to.as_ref() else {
        return;
    };
    if !task.unzip || !ends_with_zip(&task.save_path) || unzip_to.as_os_str().is_empty() {
        return;
    }
    set_message(task, "解压中…");
    match extract_zip(&task.save_path, unzip_to) {
        Ok(()) => set_message(task, &format!("已完成并解压到 {}", unzip_to.display())),
        Err(e) => set_message(task, &format!("已下载，但解压失败：{e}")),
    }
}

/// 分片模式主流程：校正进度 → 并发下各片 → 校验 → 合并 → 提交 → 可选解压。
fn run_segmented(
    task: &Arc<DownloadTask>,
    token: &Arc<AtomicBool>,
    client: &Client,
    save_path: &Path,
    mut meta: DownloadMeta,
) {
    // 1) 预扫描：按 part 文件真实长度校正 Done
    if let Err(err) = rescan_segments(save_path, &mut meta) {
        mark_failed(task, token, err);
        return;
    }
    let done_sum: u64 = meta
        .segments
        .iter()
        .map(|s| s.done)
        .sum::<u64>()
        .min(meta.total_bytes);
    task.downloaded_bytes.store(done_sum, Ordering::SeqCst);
    if token.load(Ordering::SeqCst) {
        return;
    }
    let _ = save_meta(save_path, &meta);

    let state = Arc::new(Mutex::new(meta));
    let abort = Arc::new(AtomicBool::new(false));
    let ctx = RunCtx {
        task: Arc::clone(task),
        token: Arc::clone(token),
        abort: Arc::clone(&abort),
        client: client.clone(),
        url: task.url.clone(),
        save_path: save_path.to_path_buf(),
    };
    let seg_count = lock_state(&state).segments.len();

    // 2) 每片一个线程并发下载
    let results: Vec<Result<(), String>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(seg_count);
        for index in 0..seg_count {
            let ctx_ref = &ctx;
            let state_ref = &state;
            handles.push(scope.spawn(move || download_segment(ctx_ref, state_ref, index)));
        }
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(res) => res,
                Err(_) => {
                    abort.store(true, Ordering::SeqCst);
                    Err("分片下载线程异常退出".to_string())
                }
            })
            .collect()
    });

    if token.load(Ordering::SeqCst) {
        // 暂停：保存各线程校正后的 Done 供恢复；取消：元数据/分片由 cancel() 与退出守卫清理
        if lock_inner(&task.inner).state == DownloadState::Paused {
            let snapshot = lock_state(&state).clone();
            let _ = save_meta(save_path, &snapshot);
        }
        return;
    }
    let first_error = results
        .into_iter()
        .filter_map(|r| r.err())
        .find(|e| !e.is_empty());
    if let Some(err) = first_error {
        mark_failed(task, token, format!("分片下载失败：{err}"));
        return;
    }

    // 3) 完成前校验每片长度
    {
        let snapshot = lock_state(&state);
        for (index, seg) in snapshot.segments.iter().enumerate() {
            let seg_len = seg.len();
            let part = part_path(save_path, index);
            let actual = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            if seg.done != seg_len || actual != seg_len {
                mark_failed(
                    task,
                    token,
                    format!("分片 {index} 长度校验失败：期望 {seg_len} 字节，实际 {actual} 字节"),
                );
                return;
            }
        }
    }
    if token.load(Ordering::SeqCst) {
        return;
    }
    let final_meta = lock_state(&state).clone();
    let total = final_meta.total_bytes;
    let _ = save_meta(save_path, &final_meta);

    // 4) 切到 Merging（若此刻被暂停/取消则直接退出）
    {
        let mut inner = lock_inner(&task.inner);
        if token.load(Ordering::SeqCst) || inner.state != DownloadState::Running {
            return;
        }
        inner.state = DownloadState::Merging;
        inner.message = "合并分片…".to_string();
    }

    // 5) 合并写 <save>.merging
    let merging = merging_path(save_path);
    match merge_parts_to_file(save_path, seg_count, token, &merging) {
        Err(MergeError::Aborted) => return,
        Err(MergeError::Failed(msg)) => {
            mark_failed(task, token, msg);
            return;
        }
        Ok(merged_bytes) => {
            if merged_bytes != total {
                let _ = fs::remove_file(&merging);
                mark_failed(
                    task,
                    token,
                    format!("合并后大小不符：期望 {total} 字节，实际 {merged_bytes} 字节"),
                );
                return;
            }
            if commit_file(task, token, &merging, DownloadState::Merging, merged_bytes) {
                run_post_download(task);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 单流下载（不支持 Range 或文件小于 4 MiB）
// ---------------------------------------------------------------------------

enum SingleOutcome {
    Done(u64),
    Stopped,
    Failed(String),
}

/// 单流下载一次尝试：总是从 0 开始（File::create 截断 <save>.part0），进度计数归零。
fn single_stream_attempt(
    task: &Arc<DownloadTask>,
    token: &AtomicBool,
    client: &Client,
    part_file: &Path,
) -> SingleOutcome {
    task.downloaded_bytes.store(0, Ordering::SeqCst);
    let mut file = match File::create(part_file) {
        Ok(f) => f,
        Err(e) => {
            return SingleOutcome::Failed(format!("无法创建临时文件 {}：{e}", part_file.display()));
        }
    };
    let mut response = match client
        .get(&task.url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
    {
        Ok(r) => r,
        Err(e) => return SingleOutcome::Failed(format!("请求失败：{}", error_chain(&e))),
    };
    let status = response.status();
    if !status.is_success() {
        return SingleOutcome::Failed(format!("服务器返回 HTTP {}", status.as_u16()));
    }
    // 正常不带 Range 的 GET 应返回 200：以 GET 的 Content-Length 为准（HEAD 的长度可能已过期）。
    // 个别服务端仍回 206 时只信 Content-Range 的总长，绝不拿分片长度当总长。
    let mut total = task.total_bytes.load(Ordering::SeqCst);
    if status == StatusCode::OK {
        let len = header_content_length(response.headers());
        if len > 0 {
            total = len;
            task.total_bytes.store(total, Ordering::SeqCst);
        }
    } else if status == StatusCode::PARTIAL_CONTENT {
        if let Some(cr_total) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .and_then(|(_, _, total)| total)
        {
            if cr_total > 0 {
                total = cr_total;
                task.total_bytes.store(total, Ordering::SeqCst);
            }
        }
    }

    let mut written: u64 = 0;
    let mut buf = vec![0u8; READ_BUF_SIZE];
    loop {
        if token.load(Ordering::SeqCst) {
            let _ = file.flush();
            return SingleOutcome::Stopped;
        }
        let n = match response.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = file.flush();
                return SingleOutcome::Failed(format!("读取响应失败：{}", error_chain(&e)));
            }
        };
        if token.load(Ordering::SeqCst) {
            let _ = file.flush();
            return SingleOutcome::Stopped;
        }
        if let Err(e) = file.write_all(&buf[..n]) {
            return SingleOutcome::Failed(format!("写入临时文件失败：{e}"));
        }
        written += n as u64;
        task.downloaded_bytes.fetch_add(n as u64, Ordering::SeqCst);
    }
    if let Err(e) = file.flush() {
        return SingleOutcome::Failed(format!("刷新临时文件失败：{e}"));
    }
    drop(file);
    if token.load(Ordering::SeqCst) {
        return SingleOutcome::Stopped;
    }
    if total > 0 && written != total {
        return SingleOutcome::Failed(format!(
            "响应提前结束：期望 {total} 字节，实际收到 {written} 字节"
        ));
    }
    SingleOutcome::Done(written)
}

fn run_single(
    task: &Arc<DownloadTask>,
    token: &Arc<AtomicBool>,
    client: &Client,
    save_path: &Path,
) {
    let part0 = part_path(save_path, 0);
    let mut last_error = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        if token.load(Ordering::SeqCst) {
            return;
        }
        if attempt > 1 {
            if !sleep_interruptible(
                RETRY_BASE_DELAY * (attempt - 1),
                token,
                &AtomicBool::new(false),
            ) {
                return;
            }
        }
        match single_stream_attempt(task, token, client, &part0) {
            SingleOutcome::Done(written) => {
                if commit_file(task, token, &part0, DownloadState::Running, written) {
                    run_post_download(task);
                }
                return;
            }
            SingleOutcome::Stopped => return,
            SingleOutcome::Failed(err) => {
                last_error = err;
            }
        }
    }
    if token.load(Ordering::SeqCst) {
        return;
    }
    mark_failed(task, token, format!("单流下载失败：{last_error}"));
}

// ---------------------------------------------------------------------------
// 解压 zip（带 zip slip 防护）
// ---------------------------------------------------------------------------

/// 解压 zip 到 target_dir：覆盖已有文件；阻挡 zip slip（.. / 符号链接 / 经已有链接越界）。
/// 先整体校验所有条目再创建目录/写文件，发现非法条目直接返回 Err（不写任何文件、不创建目标目录）。
pub fn extract_zip(zip_path: &Path, target_dir: &Path) -> Result<(), String> {
    let file =
        File::open(zip_path).map_err(|e| format!("无法打开压缩包 {}：{e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("无法读取压缩包：{e}"))?;

    // 注意：target_dir 在第一遍校验通过后才创建；非法压缩包不产生任何文件系统副作用。

    struct EntryInfo {
        index: usize,
        rel: PathBuf,
        is_dir: bool,
    }

    // 第一遍：只校验所有条目（不写任何文件）
    let mut entries: Vec<EntryInfo> = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("无法读取压缩包条目 #{index}：{e}"))?;
        let raw_name = entry
            .name()
            .map(|s| s.to_string())
            .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw()).into_owned());
        if entry.is_symlink() {
            return Err(format!("压缩包包含符号链接条目，已拒绝：{raw_name}"));
        }
        // 绝对路径 / 盘符路径（如 /evil.txt、C:\evil.txt、C:evil.txt、\\server\share\x）直接拒绝
        let raw_path = Path::new(raw_name.as_str());
        if raw_path.has_root()
            || raw_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::Prefix(_) | std::path::Component::RootDir
                )
            })
        {
            return Err(format!(
                "压缩包包含绝对路径条目（可能的目录穿越），已拒绝：{raw_name}"
            ));
        }
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!(
                "压缩包包含非法路径（可能的目录穿越），已拒绝：{raw_name}"
            ));
        };
        // 二次核验：只允许普通路径组件（不绝对、不带 .. 或盘符）
        if rel.as_os_str().is_empty()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "压缩包包含非法路径（可能的目录穿越），已拒绝：{raw_name}"
            ));
        }
        entries.push(EntryInfo {
            index,
            rel,
            is_dir: entry.is_dir(),
        });
    }

    // 条目全部合法后才创建目标目录
    fs::create_dir_all(target_dir)
        .map_err(|e| format!("无法创建解压目录 {}：{e}", target_dir.display()))?;
    let canonical_target = fs::canonicalize(target_dir)
        .map_err(|e| format!("无法解析解压目录 {}：{e}", target_dir.display()))?;

    // 第二遍：逐个解压
    for EntryInfo { index, rel, is_dir } in entries {
        let dest = canonical_target.join(&rel);
        if is_dir {
            fs::create_dir_all(&dest)
                .map_err(|e| format!("无法创建目录 {}：{e}", dest.display()))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建目录 {}：{e}", parent.display()))?;
            // 目标目录内若已有符号链接/junction，不能让文件被写到 target 之外
            let canonical_parent = fs::canonicalize(parent)
                .map_err(|e| format!("无法解析目录 {}：{e}", parent.display()))?;
            if !canonical_parent.starts_with(&canonical_target) {
                return Err(format!(
                    "压缩包条目路径越出目标目录，已拒绝：{}",
                    rel.display()
                ));
            }
        }
        // 已存在的符号链接/目录不能当作普通文件覆盖（避免顺着链接写到别处）
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "目标路径是符号链接，已拒绝覆盖：{}",
                    dest.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "目标路径是目录，无法覆盖为文件：{}",
                    dest.display()
                ));
            }
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|e| format!("无法读取压缩包条目 #{index}：{e}"))?;
        let mut out =
            File::create(&dest).map_err(|e| format!("无法创建文件 {}：{e}", dest.display()))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| format!("解压文件 {} 失败：{e}", rel.display()))?;
        out.flush()
            .map_err(|e| format!("写入文件 {} 失败：{e}", dest.display()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 单元测试（全部离线；HTTP 端到端测试见 tests/download_engine.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "pclwb_dl_unit_{}_{}_{}",
                std::process::id(),
                tag,
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create zip file");
        let mut writer = zip::ZipWriter::new(file);
        for (name, data) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }

    #[test]
    fn state_names_and_finish_flags() {
        assert_eq!(DownloadState::Waiting.as_str(), "等待中");
        assert_eq!(DownloadState::Running.as_str(), "下载中");
        assert_eq!(DownloadState::Paused.as_str(), "已暂停");
        assert_eq!(DownloadState::Merging.as_str(), "合并分片…");
        assert_eq!(DownloadState::Completed.as_str(), "已完成");
        assert_eq!(DownloadState::Failed.as_str(), "失败");
        assert_eq!(DownloadState::Canceled.as_str(), "已取消");

        for s in [
            DownloadState::Waiting,
            DownloadState::Running,
            DownloadState::Paused,
            DownloadState::Merging,
        ] {
            assert!(!s.is_finished(), "{s:?} 不应是终结状态");
        }
        for s in [
            DownloadState::Completed,
            DownloadState::Failed,
            DownloadState::Canceled,
        ] {
            assert!(s.is_finished(), "{s:?} 应是终结状态");
        }
        assert_eq!(format!("{}", DownloadState::Merging), "合并分片…");
    }

    #[test]
    fn new_task_snapshot_and_thread_clamp() {
        let dir = TempDir::new("fresh");
        let save = dir.path().join("a.bin");
        let task = DownloadTask::new(
            7,
            "  https://example.com/a.bin  ".to_string(),
            "a.bin".to_string(),
            save.clone(),
            100,
            false,
            Some(PathBuf::new()),
        );
        assert_eq!(task.id, 7);
        assert_eq!(task.url, "https://example.com/a.bin");
        assert_eq!(task.file_name, "a.bin");
        assert_eq!(task.save_path, save);
        assert_eq!(task.threads, 16);
        assert_eq!(task.unzip_to, None);
        let snap = task.snapshot();
        assert_eq!(snap.state, DownloadState::Waiting);
        assert_eq!(snap.total_bytes, 0);
        assert_eq!(snap.downloaded_bytes, 0);
        assert_eq!(snap.error, "");
        assert_eq!(snap.message, "");
        assert!(!snap.active);
        assert_eq!(task.state_text(), "等待中");
        assert!(!task.is_finished());
        assert!(!task.is_active());

        let zero = DownloadTask::new(8, "u".into(), "f".into(), save, 0, false, None);
        assert_eq!(zero.threads, 1);
        assert_eq!(zero.unzip_to, None);

        let target = dir.path().join("out");
        let keep = DownloadTask::new(
            9,
            "u".into(),
            "f".into(),
            dir.path().join("f"),
            4,
            true,
            Some(target.clone()),
        );
        assert_eq!(keep.unzip_to, Some(target));
    }

    #[test]
    fn guess_file_name_cases() {
        assert_eq!(
            guess_file_name("https://example.com/files/pack.zip"),
            "pack.zip"
        );
        assert_eq!(
            guess_file_name("https://example.com/a/b/c.7z?token=1&x=2"),
            "c.7z"
        );
        assert_eq!(
            guess_file_name("https://example.com/files/%E4%B8%AD%E6%96%87%20mod.zip?x=1"),
            "中文 mod.zip"
        );
        assert_eq!(
            guess_file_name("https://example.com/a.zip?next=/b/c.txt"),
            "a.zip"
        );
        assert_eq!(guess_file_name("https://example.com/a.zip#frag"), "a.zip");
        assert_eq!(
            guess_file_name("https://example.com/download?file=a.zip"),
            ""
        );
        assert_eq!(guess_file_name("https://example.com/file#frag.zip"), "");
        assert_eq!(guess_file_name("https://example.com/a/b/"), "");
        assert_eq!(guess_file_name("https://example.com/README"), "");
        assert_eq!(guess_file_name(""), "");
        // 百分号编码的 '.' 在解码后才参与判断
        assert_eq!(
            guess_file_name("https://example.com/file%2Ezip"),
            "file.zip"
        );
        // 恰好 120 字符通过，121 字符不通过
        let name_120 = format!("{}.zip", "a".repeat(116));
        assert_eq!(name_120.chars().count(), 120);
        assert_eq!(
            guess_file_name(&format!("https://example.com/{name_120}")),
            name_120
        );
        let name_121 = format!("{}.zip", "a".repeat(117));
        assert_eq!(name_121.chars().count(), 121);
        assert_eq!(
            guess_file_name(&format!("https://example.com/{name_121}")),
            ""
        );
    }

    #[test]
    fn netdisk_name_cases() {
        assert_eq!(
            netdisk_name("https://pan.baidu.com/s/1abc"),
            Some("百度网盘")
        );
        assert_eq!(
            netdisk_name("https://www.123pan.com/s/abc"),
            Some("123 网盘")
        );
        assert_eq!(
            netdisk_name("https://www.123684.com/s/abc"),
            Some("123 网盘")
        );
        assert_eq!(netdisk_name("https://pan.quark.cn/s/abc"), Some("夸克网盘"));
        assert_eq!(
            netdisk_name("https://www.aliyundrive.com/s/abc"),
            Some("阿里云盘")
        );
        assert_eq!(
            netdisk_name("https://www.alipan.com/s/abc"),
            Some("阿里云盘")
        );
        assert_eq!(
            netdisk_name("https://example.lanzoui.com/i123"),
            Some("蓝奏云")
        );
        assert_eq!(netdisk_name("https://cloud.189.cn/t/abc"), Some("天翼云盘"));
        assert_eq!(
            netdisk_name("https://caiyun.139.com/m/i?abc"),
            Some("移动云盘")
        );
        assert_eq!(
            netdisk_name("https://PAN.BAIDU.COM/s/xyz"),
            Some("百度网盘")
        );
        assert_eq!(
            netdisk_name("https://github.com/a/b/releases/download/v1/mod.zip"),
            None
        );
        assert_eq!(netdisk_name(""), None);
        assert_eq!(netdisk_name("   "), None);
    }

    #[test]
    fn meta_uses_pascal_case_and_accepts_snake_case() {
        let meta = DownloadMeta {
            url: "https://example.com/a.zip".into(),
            total_bytes: 10,
            segments: vec![
                DownloadSegment {
                    start: 0,
                    end: 4,
                    done: 2,
                },
                DownloadSegment {
                    start: 5,
                    end: 9,
                    done: 0,
                },
            ],
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert!(json.contains("\"Url\""), "{json}");
        assert!(json.contains("\"TotalBytes\""), "{json}");
        assert!(json.contains("\"Segments\""), "{json}");
        assert!(json.contains("\"Start\""), "{json}");
        assert!(json.contains("\"End\""), "{json}");
        assert!(json.contains("\"Done\""), "{json}");
        let back: DownloadMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back, meta);

        // 旧版 Newtonsoft 风格（PascalCase）
        let legacy = r#"{"Url":"https://example.com/a.zip","TotalBytes":10,"Segments":[{"Start":0,"End":4,"Done":2},{"Start":5,"End":9,"Done":0}]}"#;
        assert_eq!(serde_json::from_str::<DownloadMeta>(legacy).unwrap(), meta);
        // snake_case 也接受
        let snake = r#"{"url":"https://example.com/a.zip","total_bytes":10,"segments":[{"start":0,"end":4,"done":2},{"start":5,"end":9,"done":0}]}"#;
        assert_eq!(serde_json::from_str::<DownloadMeta>(snake).unwrap(), meta);

        assert!(meta.is_valid());
        assert!(meta.is_usable_for("https://example.com/a.zip"));
        assert!(!meta.is_usable_for("https://example.com/b.zip"));
    }

    #[test]
    fn meta_file_roundtrip_and_validation() {
        let dir = TempDir::new("meta");
        let save = dir.path().join("pack.bin");
        assert!(load_meta(&save).is_none());

        let total = 4 * 1024 * 1024 + 5;
        let meta = DownloadMeta {
            url: "https://example.com/pack.bin".into(),
            total_bytes: total,
            segments: build_segments(total, 4),
        };
        save_meta(&save, &meta).unwrap();
        assert!(meta_path(&save).exists());
        assert_eq!(meta_path(&save), dir.path().join("pack.bin.pwl.json"));
        assert!(!meta_tmp_path(&save).exists());
        assert_eq!(load_meta(&save).unwrap(), meta);
        // 旧版程序可直接读取这份 JSON（PascalCase 键）
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(meta_path(&save)).unwrap()).unwrap();
        assert_eq!(raw["Url"], "https://example.com/pack.bin");
        assert_eq!(raw["TotalBytes"], total);
        assert_eq!(raw["Segments"].as_array().unwrap().len(), 4);
        assert!(raw["Segments"][0].get("Start").is_some());
        assert!(raw["Segments"][0].get("End").is_some());
        assert!(raw["Segments"][0].get("Done").is_some());

        // 覆盖写入
        let mut changed = meta.clone();
        changed.segments[0].done = 123;
        save_meta(&save, &changed).unwrap();
        assert_eq!(load_meta(&save).unwrap(), changed);

        // 损坏的元数据被忽略
        fs::write(meta_path(&save), "{not json").unwrap();
        assert!(load_meta(&save).is_none());

        // 结构不自洽
        let gap = DownloadMeta {
            url: "u".into(),
            total_bytes: 10,
            segments: vec![
                DownloadSegment {
                    start: 0,
                    end: 3,
                    done: 0,
                },
                DownloadSegment {
                    start: 5,
                    end: 9,
                    done: 0,
                },
            ],
        };
        assert!(!gap.is_valid());
        let short_tail = DownloadMeta {
            url: "u".into(),
            total_bytes: 12,
            segments: vec![DownloadSegment {
                start: 0,
                end: 9,
                done: 0,
            }],
        };
        assert!(!short_tail.is_valid());
        let overlap = DownloadMeta {
            url: "u".into(),
            total_bytes: 10,
            segments: vec![
                DownloadSegment {
                    start: 0,
                    end: 5,
                    done: 0,
                },
                DownloadSegment {
                    start: 5,
                    end: 9,
                    done: 0,
                },
            ],
        };
        assert!(!overlap.is_valid());
        let not_from_zero = DownloadMeta {
            url: "u".into(),
            total_bytes: 10,
            segments: vec![DownloadSegment {
                start: 1,
                end: 9,
                done: 0,
            }],
        };
        assert!(!not_from_zero.is_valid());
        let empty = DownloadMeta {
            url: "u".into(),
            total_bytes: 10,
            segments: vec![],
        };
        assert!(!empty.is_valid());
        let zero = DownloadMeta {
            url: "u".into(),
            total_bytes: 0,
            segments: vec![],
        };
        assert!(!zero.is_valid());
    }

    #[test]
    fn segment_plan_matches_old_formula() {
        let mib = 1024 * 1024;
        // 4 MiB 整：ceil(4MiB/1MiB)=4，16 线程也只切 4 片
        let s = build_segments(4 * mib, 16);
        assert_eq!(s.len(), 4);
        assert_eq!(
            s[0],
            DownloadSegment {
                start: 0,
                end: mib - 1,
                done: 0
            }
        );
        assert_eq!(
            s[3],
            DownloadSegment {
                start: 3 * mib,
                end: 4 * mib - 1,
                done: 0
            }
        );
        // 4 MiB + 1：ceil=5，threads=8 取 5 片
        let s = build_segments(4 * mib + 1, 8);
        assert_eq!(s.len(), 5);
        assert_eq!(s[0].start, 0);
        assert_eq!(s[4].end, 4 * mib);
        // 大文件：片数 = threads（clamp 后）
        let total = 100 * mib + 7;
        let s = build_segments(total, 8);
        assert_eq!(s.len(), 8);
        assert_eq!(s[0].start, 0);
        assert_eq!(s[7].end, total - 1);
        for pair in s.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
            assert!(pair[0].len() > 0);
        }
        let meta = DownloadMeta {
            url: "u".into(),
            total_bytes: total,
            segments: s,
        };
        assert!(meta.is_valid());

        // threads clamp 1..=16
        assert_eq!(build_segments(total, 1).len(), 1);
        assert_eq!(build_segments(total, 0).len(), 1);
        assert_eq!(build_segments(total, 99).len(), 16);
        assert!(build_segments(0, 8).is_empty());
        for seg in build_segments(4 * mib + 12345, 4) {
            assert!(seg.len() > 0);
        }
    }

    #[test]
    fn part_files_sorted_numerically_and_cancel_cleanup() {
        let dir = TempDir::new("parts");
        let save = dir.path().join("mod.bin");
        for name in [
            "mod.bin.part0",
            "mod.bin.part2",
            "mod.bin.part10",
            "mod.bin.part1",
            "mod.bin.pwl.json",
            "mod.bin.merging",
            "mod.bin.partial",
            "other.part0",
            "mod.bin.partx",
        ] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        let names: Vec<String> = part_files(&save)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "mod.bin.part0",
                "mod.bin.part1",
                "mod.bin.part2",
                "mod.bin.part10"
            ]
        );
        assert!(part_files(&dir.path().join("missing.bin")).is_empty());
        assert!(part_files(dir.path()).is_empty());

        // 取消未开始的任务：清理 <save>.part*、meta、merging；不碰目标文件与别的文件
        fs::write(&save, b"keep-target").unwrap();
        let task = DownloadTask::new(
            1,
            "https://example.com/mod.bin".into(),
            "mod.bin".into(),
            save.clone(),
            4,
            false,
            None,
        );
        task.cancel();
        let snap = task.snapshot();
        assert_eq!(snap.state, DownloadState::Canceled);
        assert!(snap.state.is_finished());
        assert_eq!(task.state_text(), "已取消");
        assert!(!snap.active);
        for name in [
            "mod.bin.part0",
            "mod.bin.part1",
            "mod.bin.part2",
            "mod.bin.part10",
            "mod.bin.partx",
            "mod.bin.partial",
            "mod.bin.pwl.json",
            "mod.bin.merging",
        ] {
            assert!(!dir.path().join(name).exists(), "{name} 应已清理");
        }
        assert!(dir.path().join("other.part0").exists());
        assert_eq!(fs::read(&save).unwrap(), b"keep-target");

        // 已取消的任务不能被 start/resume 复活
        assert!(!task.start());
        assert!(!task.resume());
        assert_eq!(task.snapshot().state, DownloadState::Canceled);
        assert!(task.wait_finished(Duration::from_millis(50)));
    }

    #[test]
    fn pause_before_start_keeps_files_then_cancel_cleans() {
        let dir = TempDir::new("pause_before_start");
        let save = dir.path().join("x.bin");
        fs::write(part_path(&save, 0), b"0123").unwrap();
        fs::write(part_path(&save, 1), b"4567").unwrap();
        fs::write(meta_path(&save), b"{}").unwrap();
        fs::write(merging_path(&save), b"merge").unwrap();
        let task = DownloadTask::new(
            2,
            "https://example.com/x.bin".into(),
            "x.bin".into(),
            save.clone(),
            2,
            false,
            None,
        );
        task.pause();
        let snap = task.snapshot();
        assert_eq!(snap.state, DownloadState::Paused);
        assert_eq!(task.state_text(), "已暂停");
        // 暂停保留分片与 meta
        assert!(part_path(&save, 0).exists());
        assert!(part_path(&save, 1).exists());
        assert!(meta_path(&save).exists());
        // 取消后清理全部临时文件
        task.cancel();
        assert_eq!(task.snapshot().state, DownloadState::Canceled);
        assert!(part_files(&save).is_empty());
        assert!(!meta_path(&save).exists());
        assert!(!merging_path(&save).exists());
    }

    #[test]
    fn extract_zip_overwrites_and_creates_nested() {
        let dir = TempDir::new("unzip_ok");
        let zip_path = dir.path().join("pack.zip");
        make_zip(
            &zip_path,
            &[
                ("a.txt", b"hello"),
                ("sub/b.txt", b"world"),
                ("中文/说明.txt", "内容".as_bytes()),
            ],
        );
        let out = dir.path().join("out");
        fs::create_dir_all(out.join("sub")).unwrap();
        fs::write(out.join("a.txt"), b"old-content-longer").unwrap();
        extract_zip(&zip_path, &out).unwrap();
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("sub/b.txt")).unwrap(), b"world");
        assert_eq!(
            fs::read(out.join("中文/说明.txt")).unwrap(),
            "内容".as_bytes()
        );
        // 再次解压仍覆盖成功
        fs::write(out.join("a.txt"), b"changed").unwrap();
        extract_zip(&zip_path, &out).unwrap();
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"hello");
    }

    #[test]
    fn extract_zip_blocks_zip_slip() {
        let dir = TempDir::new("unzip_slip");
        let cases: [&str; 6] = [
            "../evil.txt",
            "..\\evil2.txt",
            "sub/../../evil3.txt",
            "/abs-evil.txt",
            "C:/abs-evil2.txt",
            "C:drive-relative-evil.txt",
        ];
        for (i, evil) in cases.iter().enumerate() {
            let zip_path = dir.path().join(format!("evil{i}.zip"));
            make_zip(&zip_path, &[("good.txt", b"good"), (evil, b"evil")]);
            let out = dir.path().join(format!("out{i}"));
            let result = extract_zip(&zip_path, &out);
            assert!(result.is_err(), "条目 {evil} 应被拒绝");
            let msg = result.unwrap_err();
            assert!(
                msg.contains("非法路径")
                    || msg.contains("绝对路径")
                    || msg.contains("越出")
                    || msg.contains("符号链接"),
                "{msg}"
            );
            // 校验先行：同包的合法条目也不应被写出
            assert!(!out.exists(), "非法包不应写出任何文件（条目 {evil}）");
            assert!(!dir.path().join("evil.txt").exists());
            assert!(!dir.path().join("evil2.txt").exists());
            assert!(!dir.path().join("evil3.txt").exists());
            assert!(!dir.path().join("abs-evil.txt").exists());
            assert!(!dir.path().join("abs-evil2.txt").exists());
            assert!(!dir.path().join("drive-relative-evil.txt").exists());
        }
    }

    #[test]
    fn extract_zip_rejects_invalid_archives() {
        let dir = TempDir::new("unzip_bad");
        let not_zip = dir.path().join("not.zip");
        fs::write(&not_zip, b"this is not a zip archive").unwrap();
        let out = dir.path().join("out");
        let result = extract_zip(&not_zip, &out);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("无法读取压缩包"));
        assert!(extract_zip(&dir.path().join("missing.zip"), &out).is_err());
    }
}
