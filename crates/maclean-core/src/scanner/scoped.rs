//! 受限根扫描器（沙盒宿主 / MAS 复用）
//!
//! 与 GUI 的全盘扫描器不同，本模块**只遍历调用方显式传入的授权根**，从不
//! 读取 `home_dir()` 以外的路径，也不访问任何未授权目录。它复用 GUI 的
//! 开发者缓存路径分类规则（[`classify_dev_cache_path`]）、bundle / 依赖目录
//! 剪枝口径（[`large_files::is_dependency_or_bundle_dir`]）与大文件扩展名
//! 分类（[`large_files::file_kind`]），让 MAS 与 GUI 对「这是不是开发者缓存」
//! 「这个大文件是什么类型」「哪些目录不该进」给出完全相同的结论。
//!
//! 安全口径：
//! - 不跟随符号链接（目录与文件都按 `file_type` 判定）；
//! - 隐藏目录默认跳过；开启缓存扫描时只放行已知缓存白名单，并且
//!   `.claude/.codex/.grok/.vscode` 下只允许继续进入 `cache` / `logs`；
//! - 缓存聚合候选项枚举成员时同样检查取消与截止时间；成员路径继承自已规范化
//!   的授权根，不再对每个成员执行昂贵的 `realpath`。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use unicode_normalization::UnicodeNormalization;

use super::bulkdir;
use super::dev_rules::classify_dev_cache_path;
use super::fs_guard::should_skip_traversal;
use super::large_files::{
    file_kind, is_bundle_dir, is_dependency_or_bundle_dir, is_go_module_cache_path,
};

const MAX_DIRECTORIES: usize = 2_000_000;
const MAX_ISSUES: usize = 200;
/// 有界并行遍历的 worker 上限；2～4 个 worker 足够重叠目录枚举系统调用。
const MAX_PARALLEL_SCAN_WORKERS: usize = 4;

const STOP_NONE: u8 = 0;
const STOP_CANCELLED: u8 = 1;
const STOP_TIMED_OUT: u8 = 2;
const STOP_LIMIT: u8 = 3;

const HIDDEN_CACHE_WHITELIST: &[&str] = &[
    ".npm", ".bun", ".cargo", ".gradle", ".cache", ".codex", ".claude", ".vscode", ".grok",
    ".cocoapods", ".android",
];

/// 受限根扫描的细粒度进度快照。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopedScanProgress {
    /// 当前阶段：`scanning`（普通目录遍历）/ `cache`（缓存聚合成员统计）。
    pub stage: &'static str,
    /// 已访问文件数量（普通遍历 + 缓存聚合内部）。
    pub files_scanned: u64,
    /// 已访问文件物理字节数（口径与扫描结果一致）。
    pub bytes_scanned: u64,
}

/// 受限根扫描选项。
pub struct ScopedScanOptions<'a> {
    /// 大文件阈值（字节）。
    pub min_size_bytes: u64,
    /// 是否识别开发者缓存聚合项；关闭时只列出大文件。
    pub include_caches: bool,
    /// 可选截止时间；到期后停止并标记 `timed_out`。
    pub deadline: Option<Instant>,
    /// 可选取消回调；返回 true 时尽快停止。
    pub is_cancelled: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    /// 可选进度回调；由 core 在遍历与缓存成员统计阶段主动上报。
    pub progress: Option<&'a (dyn Fn(ScopedScanProgress) + Send + Sync)>,
}

/// 聚合缓存候选项中的一个成员（文件或目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedScanMember {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_secs: i64,
    pub device: u64,
    pub inode: u64,
    pub is_directory: bool,
}

/// 候选类型与规则来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedCandidateKind {
    /// `classify_dev_cache_path` 命中的开发者缓存聚合目录。
    DevCache {
        category: &'static str,
        reason_code: &'static str,
        rule_id: &'static str,
    },
    /// 相对授权根的窄缓存（yarn / go-build / pip 等旧口径补充）。
    NarrowCache {
        category: &'static str,
        reason_code: &'static str,
        rule_id: &'static str,
    },
    /// 超过阈值的大文件。
    LargeFile {
        category: &'static str,
        reason_code: &'static str,
    },
}

/// 受限根扫描产出的候选项。
#[derive(Debug, Clone)]
pub struct ScopedScanCandidate {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub kind: ScopedCandidateKind,
    pub modified_secs: i64,
    pub device: u64,
    pub inode: u64,
    pub members: Vec<ScopedScanMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedScanIssue {
    pub path: PathBuf,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct ScopedScanOutcome {
    pub candidates: Vec<ScopedScanCandidate>,
    pub files_scanned: u64,
    pub bytes_scanned: u64,
    pub issues: Vec<ScopedScanIssue>,
    pub partial: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

enum CacheAbort {
    TimedOut,
    Cancelled,
}

/// 仅扫描给定授权根。
pub fn scan_authorized_roots(
    roots: &[PathBuf],
    options: &ScopedScanOptions<'_>,
) -> ScopedScanOutcome {
    let mut outcome = ScopedScanOutcome::default();
    for root in roots {
        if cancelled(options) || deadline_reached(options) {
            if deadline_reached(options) {
                mark_timeout(&mut outcome, root);
            }
            if cancelled(options) {
                outcome.cancelled = true;
            }
            break;
        }
        let root_outcome = scan_root(root, options);
        merge_outcome(&mut outcome, root_outcome);
        if outcome.cancelled || outcome.timed_out {
            break;
        }
    }
    sort_and_cap_outcome(&mut outcome);
    outcome
}

fn merge_outcome(outcome: &mut ScopedScanOutcome, root: ScopedScanOutcome) {
    outcome.candidates.extend(root.candidates);
    outcome.files_scanned = outcome.files_scanned.saturating_add(root.files_scanned);
    outcome.bytes_scanned = outcome.bytes_scanned.saturating_add(root.bytes_scanned);
    for issue in root.issues {
        if outcome.issues.len() >= MAX_ISSUES {
            break;
        }
        outcome.issues.push(issue);
    }
    outcome.partial |= root.partial;
    outcome.timed_out |= root.timed_out;
    outcome.cancelled |= root.cancelled;
}

fn sort_and_cap_outcome(outcome: &mut ScopedScanOutcome) {
    outcome.candidates.sort_by(|a, b| a.path.cmp(&b.path));
    outcome.issues.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.code.cmp(b.code))
            .then_with(|| a.message.cmp(&b.message))
    });
    outcome.issues.truncate(MAX_ISSUES);
}

fn cancelled(options: &ScopedScanOptions<'_>) -> bool {
    options.is_cancelled.map(|f| f()).unwrap_or(false)
}

fn deadline_reached(options: &ScopedScanOptions<'_>) -> bool {
    options
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
}

fn mark_timeout(outcome: &mut ScopedScanOutcome, root: &Path) {
    outcome.timed_out = true;
    outcome.partial = true;
    push_issue(outcome, root, "timeout", "traversal deadline reached");
}

fn push_issue(
    outcome: &mut ScopedScanOutcome,
    path: &Path,
    code: &'static str,
    message: impl Into<String>,
) {
    if outcome.issues.len() < MAX_ISSUES {
        outcome.issues.push(ScopedScanIssue {
            path: path.to_path_buf(),
            code,
            message: message.into(),
        });
    }
}

fn push_issue_limited(
    issues: &mut Vec<ScopedScanIssue>,
    path: &Path,
    code: &'static str,
    message: impl Into<String>,
) {
    if issues.len() < MAX_ISSUES {
        issues.push(ScopedScanIssue {
            path: path.to_path_buf(),
            code,
            message: message.into(),
        });
    }
}

fn traversal_worker_count() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(2);
    cores.clamp(2, MAX_PARALLEL_SCAN_WORKERS)
}

/// 并行遍历共享的进度计数与串行化回调。
///
/// 计数用原子累加，回调在互斥区内读取快照后再调用，保证回调看到
/// `files_scanned` / `bytes_scanned` 单调递增，不因线程调度倒退。
struct TraversalProgress<'a> {
    callback: Option<&'a (dyn Fn(ScopedScanProgress) + Send + Sync)>,
    normal_files: AtomicU64,
    normal_bytes: AtomicU64,
    cache_files: AtomicU64,
    cache_bytes: AtomicU64,
    emit_lock: Mutex<()>,
}

impl<'a> TraversalProgress<'a> {
    fn new(options: &ScopedScanOptions<'a>) -> Self {
        Self {
            callback: options.progress,
            normal_files: AtomicU64::new(0),
            normal_bytes: AtomicU64::new(0),
            cache_files: AtomicU64::new(0),
            cache_bytes: AtomicU64::new(0),
            emit_lock: Mutex::new(()),
        }
    }

    fn add_normal_file(&self, size_bytes: u64) {
        self.normal_files.fetch_add(1, Ordering::SeqCst);
        self.normal_bytes.fetch_add(size_bytes, Ordering::SeqCst);
    }

    fn add_cache_file(&self, size_bytes: u64) {
        self.cache_files.fetch_add(1, Ordering::SeqCst);
        self.cache_bytes.fetch_add(size_bytes, Ordering::SeqCst);
    }

    fn outcome_files(&self) -> u64 {
        self.normal_files.load(Ordering::SeqCst)
    }

    fn outcome_bytes(&self) -> u64 {
        self.normal_bytes.load(Ordering::SeqCst)
    }

    fn emit(&self, stage: &'static str) {
        let Some(callback) = self.callback else {
            return;
        };
        let _guard = self
            .emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let files_scanned = self
            .normal_files
            .load(Ordering::SeqCst)
            .saturating_add(self.cache_files.load(Ordering::SeqCst));
        let bytes_scanned = self
            .normal_bytes
            .load(Ordering::SeqCst)
            .saturating_add(self.cache_bytes.load(Ordering::SeqCst));
        callback(ScopedScanProgress {
            stage,
            files_scanned,
            bytes_scanned,
        });
    }
}

struct TraversalQueue {
    tasks: VecDeque<Task>,
    remaining: usize,
}

/// 一个缓存聚合根的并行累计状态。
///
/// 此前命中缓存目录（如 pnpm store / go/pkg/mod，含几十万文件）时，
/// `collect_cache_candidate` 用单 worker 的本地 stack 串行深度遍历整棵子树，
/// 其余 worker 空闲在条件变量上等新任务 —— 大缓存把并行度退化成单线程。
/// 现在改为：把缓存根的子目录回灌到共享 worker 队列并行遍历，文件大小原子
/// 累加到 `size_bytes`，成员追加到 `members`。队列排空时（所有子目录任务完成）
/// 由 `traverse_root_parallel` 统一装配成候选。
struct CacheAccumulator {
    root: PathBuf,
    kind: ScopedCandidateKind,
    size_bytes: AtomicU64,
    file_count: AtomicU64,
    members: Mutex<Vec<ScopedScanMember>>,
}

/// 队列任务：目录路径 + 是否在隐藏子树内 + 所属缓存聚合根（None 为普通遍历）。
struct Task {
    dir: PathBuf,
    inside_hidden: bool,
    cache: Option<Arc<CacheAccumulator>>,
}

/// 并行遍历共享状态：动态任务队列、全局停止标志与目录数上限。
struct ParallelState {
    queue: Mutex<TraversalQueue>,
    cv: Condvar,
    stop: AtomicU8,
    visited_dirs: AtomicUsize,
    limit_reported: AtomicBool,
    /// 本次遍历注册的缓存聚合根；队列排空时统一装配为候选。
    cache_accums: Mutex<Vec<Arc<CacheAccumulator>>>,
}

impl ParallelState {
    fn new(root: &Path) -> Self {
        let mut tasks = VecDeque::new();
        tasks.push_back(Task {
            dir: root.to_path_buf(),
            inside_hidden: false,
            cache: None,
        });
        Self {
            queue: Mutex::new(TraversalQueue {
                tasks,
                remaining: 1,
            }),
            cv: Condvar::new(),
            stop: AtomicU8::new(STOP_NONE),
            visited_dirs: AtomicUsize::new(0),
            limit_reported: AtomicBool::new(false),
            cache_accums: Mutex::new(Vec::new()),
        }
    }

    /// 注册一个缓存聚合根，并把它的根目录作为任务入队（由共享 worker 池遍历）。
    fn enqueue_cache_root(&self, accum: Arc<CacheAccumulator>, inside_hidden: bool) -> bool {
        if self.stop.load(Ordering::SeqCst) != STOP_NONE {
            return false;
        }
        self.cache_accums
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(accum.clone());
        self.enqueue(Task {
            dir: accum.root.clone(),
            inside_hidden,
            cache: Some(accum),
        })
    }

    fn stop_reason(&self) -> u8 {
        self.stop.load(Ordering::SeqCst)
    }

    fn is_stopped(&self) -> bool {
        self.stop_reason() != STOP_NONE
    }

    fn request_stop(&self, reason: u8) {
        // 持锁修改并通知，避免 worker 在检查 stop 与 cv.wait 之间丢失唤醒。
        let _guard = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self
            .stop
            .compare_exchange(STOP_NONE, reason, Ordering::SeqCst, Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn next_task(&self) -> Option<Task> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if self.stop.load(Ordering::SeqCst) != STOP_NONE {
                return None;
            }
            if let Some(task) = queue.tasks.pop_front() {
                return Some(task);
            }
            if queue.remaining == 0 {
                self.cv.notify_all();
                return None;
            }
            queue = self
                .cv
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn enqueue(&self, task: Task) -> bool {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.stop.load(Ordering::SeqCst) != STOP_NONE {
            return false;
        }
        queue.remaining += 1;
        queue.tasks.push_back(task);
        self.cv.notify_one();
        true
    }

    /// 把一个子目录作为任务入队；若父任务在缓存聚合根内，则子任务继承同一
    /// accumulator（文件大小/成员继续累计到该缓存根）。
    fn enqueue_child(&self, parent: &Task, dir: PathBuf, child_hidden: bool) -> bool {
        let cache = parent.cache.clone();
        self.enqueue(Task {
            dir,
            inside_hidden: child_hidden,
            cache,
        })
    }

    /// 遍历结束后取走所有注册的缓存聚合根（用于统一装配候选）。
    fn take_cache_accums(&self) -> Vec<Arc<CacheAccumulator>> {
        let mut guard = self
            .cache_accums
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    fn finish_task(&self) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.remaining = queue.remaining.saturating_sub(1);
        if queue.remaining == 0 {
            self.cv.notify_all();
        }
    }
}

#[derive(Default)]
struct WorkerResult {
    candidates: Vec<ScopedScanCandidate>,
    issues: Vec<ScopedScanIssue>,
    partial: bool,
}

fn scan_root(root: &Path, options: &ScopedScanOptions<'_>) -> ScopedScanOutcome {
    let progress = TraversalProgress::new(options);
    // 如果授权根本身就是一个明确识别出的开发者缓存目录（例如用户直接授权
    // ~/Library/Application Support/Trae CN/Cache），直接作为单个候选处理。
    if options.include_caches {
        if let Some(matched) = classify_dev_cache_path(root) {
            let kind = ScopedCandidateKind::DevCache {
                category: matched.category,
                reason_code: matched.reason_code,
                rule_id: matched.rule_id,
            };
            let mut outcome = ScopedScanOutcome::default();
            match collect_cache_candidate(root, kind, options, &progress) {
                Ok(Some(candidate)) => outcome.candidates.push(candidate),
                Ok(None) => {}
                Err(abort) => abort_scan(root, abort, &mut outcome),
            }
            return outcome;
        }
    }
    traverse_root_parallel(root, options, progress)
}

fn traverse_root_parallel(
    root: &Path,
    options: &ScopedScanOptions<'_>,
    progress: TraversalProgress<'_>,
) -> ScopedScanOutcome {
    let workers = traversal_worker_count();
    let state = ParallelState::new(root);
    let results: Vec<WorkerResult> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let state = &state;
            let progress = &progress;
            let handle = std::thread::Builder::new()
                .name(format!("maclean-scan-{index}"))
                .spawn_scoped(scope, move || {
                    run_parallel_worker(root, options, state, progress)
                })
                .expect("spawn scoped scan worker");
            handles.push(handle);
        }
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| panic!("scoped scan worker panicked"))
            })
            .collect()
    });

    let mut outcome = ScopedScanOutcome {
        files_scanned: progress.outcome_files(),
        bytes_scanned: progress.outcome_bytes(),
        ..Default::default()
    };
    let mut issues = Vec::new();
    let mut partial = false;
    for result in results {
        outcome.candidates.extend(result.candidates);
        issues.extend(result.issues);
        partial |= result.partial;
    }
    // 队列排空后统一装配缓存聚合候选：并行 worker 遍历时文件大小/成员已累计
    // 到 accumulator，这里只做身份元数据（dev/ino/mtime）读取与候选构造。
    for accum in state.take_cache_accums() {
        if let Some(candidate) = assemble_cache_candidate(&accum, &state) {
            outcome.candidates.push(candidate);
        }
    }
    outcome.partial = partial;
    match state.stop_reason() {
        STOP_CANCELLED => outcome.cancelled = true,
        STOP_TIMED_OUT => {
            outcome.timed_out = true;
            outcome.partial = true;
            if issues.len() < MAX_ISSUES {
                issues.push(ScopedScanIssue {
                    path: root.to_path_buf(),
                    code: "timeout",
                    message: "traversal deadline reached".into(),
                });
            }
        }
        STOP_LIMIT => outcome.partial = true,
        _ => {}
    }
    outcome.candidates.sort_by(|a, b| a.path.cmp(&b.path));
    issues.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.code.cmp(b.code))
            .then_with(|| a.message.cmp(&b.message))
    });
    issues.truncate(MAX_ISSUES);
    outcome.issues = issues;
    outcome
}

fn run_parallel_worker(
    root: &Path,
    options: &ScopedScanOptions<'_>,
    state: &ParallelState,
    progress: &TraversalProgress<'_>,
) -> WorkerResult {
    let mut result = WorkerResult::default();
    while let Some(task) = state.next_task() {
        process_directory(root, &task, options, state, progress, &mut result);
        if state.is_stopped() {
            break;
        }
        state.finish_task();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn process_directory(
    root: &Path,
    task: &Task,
    options: &ScopedScanOptions<'_>,
    state: &ParallelState,
    progress: &TraversalProgress<'_>,
    result: &mut WorkerResult,
) {
    let dir = &task.dir;
    let inside_hidden = task.inside_hidden;
    if cancelled(options) {
        state.request_stop(STOP_CANCELLED);
        return;
    }
    if deadline_reached(options) {
        state.request_stop(STOP_TIMED_OUT);
        return;
    }
    if state.is_stopped() {
        return;
    }
    // Never follow directory symlinks. Use symlink_metadata so a replaced
    // path cannot turn into a link between read_dir calls.
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) => {
            result.partial = true;
            push_issue_limited(&mut result.issues, dir, "unreadable", error.to_string());
            return;
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let visited = state.visited_dirs.fetch_add(1, Ordering::SeqCst) + 1;
    if visited > MAX_DIRECTORIES {
        result.partial = true;
        if !state.limit_reported.swap(true, Ordering::SeqCst) {
            push_issue_limited(
                &mut result.issues,
                root,
                "limit",
                "directory traversal limit reached",
            );
        }
        state.request_stop(STOP_LIMIT);
        return;
    }
    // 普通目录遍历复用与缓存成员相同的批量枚举：文件大小/dev/ino/mtime
    // 直接来自 getattrlistbulk，避免对每个文件逐条 entry.metadata()。
    let listing = match bulkdir::list_dir_members(dir) {
        Ok(listing) => listing,
        Err(error) => {
            result.partial = true;
            let code = if error.kind() == std::io::ErrorKind::PermissionDenied {
                "permission_denied"
            } else {
                "unreadable"
            };
            push_issue_limited(&mut result.issues, dir, code, error.to_string());
            return;
        }
    };
    if listing.failed_entries > 0 {
        result.partial = true;
        push_issue_limited(
            &mut result.issues,
            dir,
            "metadata_failed",
            format!("{} entries could not be inspected", listing.failed_entries),
        );
    }
    // 缓存聚合根子树内的目录用 "cache" stage 心跳（与旧 collect_cache_candidate 一致），
    // 普通目录用 "scanning"。宿主据此区分「正在遍历授权根」与「正在统计缓存成员」。
    progress.emit(if task.cache.is_some() { "cache" } else { "scanning" });
    let mut entries_since_deadline_check = 0usize;
    for member in listing.members {
        if state.is_stopped() {
            return;
        }
        if cancelled(options) {
            state.request_stop(STOP_CANCELLED);
            return;
        }
        entries_since_deadline_check += 1;
        if entries_since_deadline_check >= 512 {
            entries_since_deadline_check = 0;
            if deadline_reached(options) {
                state.request_stop(STOP_TIMED_OUT);
                return;
            }
            progress.emit(if task.cache.is_some() { "cache" } else { "scanning" });
        }
        let raw_name = member.path.file_name().unwrap_or_default();
        let name = raw_name.to_string_lossy();
        let hidden_entry = name.starts_with('.');
        // 隐藏目录只对白名单放行（且仅缓存扫描开启时）。.git / .ssh 等
        // 敏感隐藏目录继续跳过。
        if hidden_entry {
            let whitelisted =
                options.include_caches && HIDDEN_CACHE_WHITELIST.contains(&name.as_ref());
            if !whitelisted {
                continue;
            }
        }
        // 敏感隐藏容器（.claude/.codex/.grok/.vscode）只允许继续进入
        // cache/logs 子目录，skills/projects/extensions/会话等永远不扫描。
        if inside_hidden && is_sensitive_hidden_dir(dir) {
            let child = name.to_lowercase();
            if child != "cache" && child != "logs" {
                continue;
            }
        }

        // 已在缓存聚合根子树内：该子树完全归当前 accumulator 所有，文件大小
        // 原子累计、成员追加；子目录回灌共享 worker 队列并行遍历（继承同一
        // accumulator）。不再做缓存二次分类，也不产出大文件候选。
        if let Some(accum) = &task.cache {
            progress.add_cache_file(member.size_bytes);
            accum
                .size_bytes
                .fetch_add(member.size_bytes, Ordering::SeqCst);
            if !member.is_directory {
                accum.file_count.fetch_add(1, Ordering::SeqCst);
            }
            let scanned = ScopedScanMember {
                path: member.path,
                size_bytes: member.size_bytes,
                modified_secs: member.modified_secs,
                device: member.device,
                inode: member.inode,
                is_directory: member.is_directory,
            };
            if scanned.is_directory {
                let child_hidden = inside_hidden || hidden_entry;
                if !state.enqueue_child(task, scanned.path.clone(), child_hidden) {
                    return;
                }
            }
            accum
                .members
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(scanned);
            continue;
        }

        if member.is_directory {
            if options.include_caches {
                // 统一使用 core 的纯缓存路径分类器；配置/会话/登录态/skills
                // 目录不会命中。注意：Library/Caches/cn.trae.app 以 .app 结尾
                // 但它是缓存 bundle 目录，必须在 app bundle 保护检查之前识别。
                if let Some(matched) = classify_dev_cache_path(&member.path) {
                    // 模拟器正在使用时不给出可删候选，避免删掉运行中的设备。
                    if matched.rule_id == "ios_simulator_device"
                        && super::dev_cache::simulator_devices_busy()
                    {
                        continue;
                    }
                    let kind = ScopedCandidateKind::DevCache {
                        category: matched.category,
                        reason_code: matched.reason_code,
                        rule_id: matched.rule_id,
                    };
                    register_cache_root(state, member.path, kind, inside_hidden || hidden_entry);
                    // 聚合项拥有整棵子树，不再把内部文件当成独立大文件。
                    continue;
                }
            }
            if is_bundle_or_protected(&name, &member.path) {
                continue;
            }
            if options.include_caches {
                if let Some((category, reason_code, rule_id)) =
                    narrow_cache_kind(root, &member.path)
                {
                    let kind = ScopedCandidateKind::NarrowCache {
                        category,
                        reason_code,
                        rule_id,
                    };
                    register_cache_root(
                        state,
                        member.path,
                        kind,
                        inside_hidden || hidden_entry,
                    );
                    continue;
                }
            }
            // 与 GUI 大文件扫描共用剪枝口径（依赖/缓存目录、bundle、go/pkg/mod）。
            // go/pkg/mod 需要放行到 cache/download 以命中分类规则，其余子树剪枝。
            if !hidden_entry && dependency_skip(&member.path, &name, root) {
                continue;
            }
            if !hidden_entry && should_skip_traversal(&member.path) {
                continue;
            }
            let child_hidden = inside_hidden || hidden_entry;
            if !state.enqueue_child(task, member.path, child_hidden) {
                return;
            }
        } else {
            let size = member.size_bytes;
            progress.add_normal_file(size);
            // 隐藏白名单目录只用于发现缓存子目录，不把其中的文件
            // （扩展源码、skills、会话等）暴露为大文件候选。
            if inside_hidden || hidden_entry || size < options.min_size_bytes {
                continue;
            }
            let (category, reason_code) = file_kind(&name);
            if is_go_module_cache_path(&member.path, root) {
                continue;
            }
            result.candidates.push(ScopedScanCandidate {
                path: member.path,
                size_bytes: size,
                kind: ScopedCandidateKind::LargeFile {
                    category,
                    reason_code,
                },
                modified_secs: member.modified_secs,
                device: member.device,
                inode: member.inode,
                members: Vec::new(),
            });
        }
    }
    progress.emit(if task.cache.is_some() { "cache" } else { "scanning" });
}

/// 注册一个缓存聚合根：建 accumulator 并入队其根目录，由共享 worker 池并行遍历。
/// 替代原 `collect_cache_candidate` 的单 worker 串行深度遍历（大缓存会把
/// 并行度退化成单线程，实测 pnpm store / go/pkg/mod 几十万文件拖慢数倍）。
fn register_cache_root(
    state: &ParallelState,
    path: PathBuf,
    kind: ScopedCandidateKind,
    inside_hidden: bool,
) {
    let accum = Arc::new(CacheAccumulator {
        root: path,
        kind,
        size_bytes: AtomicU64::new(0),
        file_count: AtomicU64::new(0),
        members: Mutex::new(Vec::new()),
    });
    state.enqueue_cache_root(accum, inside_hidden);
}

fn request_abort(state: &ParallelState, abort: CacheAbort) {
    match abort {
        CacheAbort::TimedOut => state.request_stop(STOP_TIMED_OUT),
        CacheAbort::Cancelled => state.request_stop(STOP_CANCELLED),
    }
}

fn abort_scan(root: &Path, abort: CacheAbort, outcome: &mut ScopedScanOutcome) {
    match abort {
        CacheAbort::TimedOut => mark_timeout(outcome, root),
        CacheAbort::Cancelled => outcome.cancelled = true,
    }
}

/// go/pkg/mod 只放行 `go/pkg/mod` 与 `go/pkg/mod/cache` 两层，确保
/// `go/pkg/mod/cache/download` 能被分类为模块下载缓存，其余源码子树剪枝。
fn dependency_skip(path: &Path, name: &str, root: &Path) -> bool {
    if is_go_module_cache_path(path, root) {
        let Ok(rel) = path.strip_prefix(root) else {
            return true;
        };
        let parts: Vec<&str> = rel.iter().filter_map(|s| s.to_str()).collect();
        return !matches!(
            parts.as_slice(),
            ["go", "pkg", "mod"] | ["go", "pkg", "mod", "cache"]
        );
    }
    is_dependency_or_bundle_dir(path, name, root)
}

fn is_sensitive_hidden_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            matches!(
                name.to_lowercase().as_str(),
                ".codex" | ".claude" | ".grok" | ".vscode"
            )
        })
        .unwrap_or(false)
}

fn narrow_cache_kind(
    root: &Path,
    path: &Path,
) -> Option<(&'static str, &'static str, &'static str)> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(
                value
                    .to_string_lossy()
                    .nfc()
                    .flat_map(char::to_lowercase)
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect();
    let tail = parts.iter().map(String::as_str).collect::<Vec<_>>();
    match tail.as_slice() {
        ["library", "caches", "pip"] | [".cache", "pip"] => {
            Some(("pip 下载缓存", "cache.pip", "python_cache"))
        }
        ["library", "caches", "yarn"] | [".cache", "yarn"] => {
            Some(("Yarn 缓存", "cache.yarn", "node_pkg_cache"))
        }
        ["library", "caches", "go-build"] | [".cache", "go-build"] => {
            Some(("Go 构建缓存", "cache.go_build", "go_cache"))
        }
        _ => None,
    }
}

fn is_bundle_or_protected(name: &str, path: &Path) -> bool {
    if is_bundle_dir(name) {
        return true;
    }
    // Never traverse real app-container data as a generic user directory,
    // without rejecting an ordinary source checkout merely named Containers.
    let components: Vec<String> = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    components.iter().enumerate().any(|(index, name)| {
        if name == "group containers" && index + 1 < components.len() {
            return true;
        }
        name == "containers"
            && index >= 1
            && components[index - 1] == "library"
            && index + 2 < components.len()
            && components[index + 2] == "data"
    })
}

fn collect_cache_candidate(
    directory: &Path,
    kind: ScopedCandidateKind,
    options: &ScopedScanOptions<'_>,
    progress: &TraversalProgress<'_>,
) -> Result<Option<ScopedScanCandidate>, CacheAbort> {
    let mut stack = vec![directory.to_path_buf()];
    let mut files: Vec<ScopedScanMember> = Vec::new();
    let mut directories: Vec<ScopedScanMember> = Vec::new();
    let mut size_bytes = 0u64;
    let mut entries_since_progress = 0usize;
    while let Some(dir) = stack.pop() {
        if cancelled(options) {
            return Err(CacheAbort::Cancelled);
        }
        if deadline_reached(options) {
            return Err(CacheAbort::TimedOut);
        }
        progress.emit("cache");
        // 缓存目录逐成员枚举走批量路径（macOS getattrlistbulk），避免逐文件 stat；
        // 路径直接由已规范化的授权根拼接，不再对每个成员执行 realpath。
        let listing = match bulkdir::list_dir_members(&dir) {
            Ok(listing) => listing,
            Err(_) => return Ok(None),
        };
        for member in listing.members {
            entries_since_progress += 1;
            if entries_since_progress >= 256 {
                entries_since_progress = 0;
                if cancelled(options) {
                    return Err(CacheAbort::Cancelled);
                }
                if deadline_reached(options) {
                    return Err(CacheAbort::TimedOut);
                }
                progress.emit("cache");
            }
            let scanned = ScopedScanMember {
                path: member.path,
                size_bytes: member.size_bytes,
                modified_secs: member.modified_secs,
                device: member.device,
                inode: member.inode,
                is_directory: member.is_directory,
            };
            if member.is_directory {
                directories.push(ScopedScanMember {
                    path: scanned.path.clone(),
                    ..scanned
                });
                stack.push(scanned.path);
            } else {
                size_bytes = size_bytes.saturating_add(scanned.size_bytes);
                progress.add_cache_file(scanned.size_bytes);
                files.push(scanned);
            }
        }
    }
    if cancelled(options) {
        return Err(CacheAbort::Cancelled);
    }
    if deadline_reached(options) {
        return Err(CacheAbort::TimedOut);
    }
    if files.is_empty() {
        return Ok(None);
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if cancelled(options) {
        return Err(CacheAbort::Cancelled);
    }
    if deadline_reached(options) {
        return Err(CacheAbort::TimedOut);
    }
    progress.emit("cache");
    let Ok(identity_meta) = std::fs::symlink_metadata(directory) else {
        return Ok(None);
    };
    let (device, inode) = identity_ids(&identity_meta);
    let modified_secs = modified_secs_of(&identity_meta);
    let members = files.into_iter().chain(directories).collect();
    Ok(Some(ScopedScanCandidate {
        path: directory.to_path_buf(),
        size_bytes,
        kind,
        modified_secs,
        device,
        inode,
        members,
    }))
}

fn identity_ids(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

fn modified_secs_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// 把并行遍历累计的缓存聚合根装配成候选。
///
/// 与旧 `collect_cache_candidate` 的输出口径对齐：
/// - 成员列表按路径排序；
/// - 空文件（file_count == 0）不产出候选（与旧 `files.is_empty()` 一致）；
/// - 身份元数据（dev/ino/mtime）在装配时一次性读取。
fn assemble_cache_candidate(
    accum: &CacheAccumulator,
    state: &ParallelState,
) -> Option<ScopedScanCandidate> {
    // 遍历时若被取消/超时/目录上限中止，已入队的子任务可能未完全跑完，
    // 此时不产出候选——与旧 `collect_cache_candidate` 在 cancel/timeout 时返回
    // Err 中止整轮的口径不同，但更安全：半截累计的大小会误导删除。
    if state.stop_reason() != STOP_NONE {
        return None;
    }
    if accum.file_count.load(Ordering::SeqCst) == 0 {
        return None;
    }
    let Ok(identity_meta) = std::fs::symlink_metadata(&accum.root) else {
        return None;
    };
    let (device, inode) = identity_ids(&identity_meta);
    let modified_secs = modified_secs_of(&identity_meta);
    let mut members = accum
        .members
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    members.sort_by(|a, b| a.path.cmp(&b.path));
    Some(ScopedScanCandidate {
        path: accum.root.clone(),
        size_bytes: accum.size_bytes.load(Ordering::SeqCst),
        kind: accum.kind.clone(),
        modified_secs,
        device,
        inode,
        members,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    static NEXT_FIXTURE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct Fixture {
        base: PathBuf,
        authorized: PathBuf,
        unauthorized: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let sequence = NEXT_FIXTURE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let base = std::env::temp_dir().join(format!(
                "maclean-scoped-{}-{sequence}-{nanos}",
                std::process::id()
            ));
            let authorized = base.join("authorized");
            let unauthorized = base.join("unauthorized");
            fs::create_dir_all(&authorized).unwrap();
            fs::create_dir_all(&unauthorized).unwrap();
            Self {
                base,
                authorized: authorized.canonicalize().unwrap(),
                unauthorized: unauthorized.canonicalize().unwrap(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![0x5A; bytes]).unwrap();
    }

    fn options(include_caches: bool) -> ScopedScanOptions<'static> {
        ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches,
            deadline: None,
            is_cancelled: None,
            progress: None,
        }
    }

    #[test]
    fn scans_only_authorized_roots_and_ignores_sibling_roots() {
        let f = Fixture::new();
        write_file(
            &f.authorized
                .join("Library/Application Support/Trae Fixture/Cache/cache.bin"),
            2048,
        );
        write_file(&f.authorized.join("Downloads/big.bin"), 128 * 1024);
        write_file(
            &f.unauthorized
                .join("Library/Application Support/Trae Fixture/Cache/secret.bin"),
            2048,
        );
        write_file(&f.unauthorized.join("Downloads/secret-big.bin"), 256 * 1024);

        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options(true));
        assert!(!outcome.partial, "{:?}", outcome.issues);
        assert!(!outcome.timed_out);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.candidates.len(), 2, "{:#?}", outcome.candidates);
        for candidate in &outcome.candidates {
            assert!(
                candidate.path.starts_with(&f.authorized),
                "unauthorized path leaked: {:#?}",
                candidate.path
            );
            assert!(!candidate.path.to_string_lossy().contains("secret"));
            for member in &candidate.members {
                assert!(member.path.starts_with(&f.authorized));
            }
        }
        let cache = outcome
            .candidates
            .iter()
            .find(|c| matches!(c.kind, ScopedCandidateKind::DevCache { .. }))
            .unwrap();
        assert!(matches!(
            &cache.kind,
            ScopedCandidateKind::DevCache {
                rule_id: "trae",
                ..
            }
        ));
        assert_eq!(cache.members.len(), 1);
        let large = outcome
            .candidates
            .iter()
            .find(|c| matches!(c.kind, ScopedCandidateKind::LargeFile { .. }))
            .unwrap();
        assert!(large.path.ends_with("big.bin"));
        let ScopedCandidateKind::LargeFile { reason_code, .. } = &large.kind else {
            unreachable!()
        };
        assert_eq!(*reason_code, "other");
    }

    #[test]
    fn cache_rules_skip_configs_containers_and_symlinks() {
        let f = Fixture::new();
        write_file(
            &f.authorized
                .join("Library/Application Support/Trae Fixture/User/settings.json"),
            2048,
        );
        write_file(
            &f.authorized
                .join("Library/Application Support/Trae Fixture/Cache/cache.bin"),
            2048,
        );
        write_file(&f.authorized.join(".codex/sessions/s.jsonl"), 2048);
        write_file(&f.authorized.join(".codex/cache/x"), 2048);
        write_file(
            &f.authorized.join("go/pkg/mod/example.com/dep/source.go"),
            2048,
        );
        write_file(&f.authorized.join("go/pkg/mod/cache/download/v1.zip"), 2048);
        write_file(&f.authorized.join(".git/objects/blob"), 2048);
        write_file(&f.authorized.join(".ssh/id_rsa"), 2048);
        #[cfg(unix)]
        {
            let outside = f.base.join("outside-cache");
            write_file(&outside.join("secret.bin"), 2048);
            let app = f
                .authorized
                .join("Library/Application Support/Trae Fixture");
            fs::create_dir_all(&app).unwrap();
            std::os::unix::fs::symlink(&outside, app.join("GPUCache")).unwrap();
        }

        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options(true));
        let paths: Vec<String> = outcome
            .candidates
            .iter()
            .map(|c| c.path.to_string_lossy().into_owned())
            .collect();
        assert!(paths
            .iter()
            .any(|p| p.ends_with("Library/Application Support/Trae Fixture/Cache")));
        assert!(paths.iter().any(|p| p.ends_with(".codex/cache")));
        assert!(paths
            .iter()
            .any(|p| p.ends_with("go/pkg/mod/cache/download")));
        assert!(paths
            .iter()
            .all(|p| !p.contains("User") && !p.contains("sessions") && !p.contains(".git")));
        assert!(paths.iter().all(|p| !p.contains(".ssh")));
        assert!(paths.iter().all(|p| !p.ends_with("GPUCache")));
        for candidate in &outcome.candidates {
            for member in &candidate.members {
                let p = member.path.to_string_lossy();
                assert!(!p.contains("settings.json"), "{p}");
                assert!(!p.contains("sessions"), "{p}");
                assert!(!p.contains("id_rsa"), "{p}");
                assert!(!p.contains("source.go"), "{p}");
                assert!(!p.contains("outside-cache"), "{p}");
            }
        }
    }

    #[test]
    fn large_file_skip_rules_match_gui_and_apply_threshold() {
        let f = Fixture::new();
        write_file(&f.authorized.join("Downloads/model.gguf"), 128 * 1024);
        write_file(&f.authorized.join("Downloads/small.gguf"), 1024);
        write_file(
            &f.authorized.join("project/node_modules/big.bin"),
            128 * 1024,
        );
        write_file(
            &f.authorized.join("project/target/debug/big.bin"),
            128 * 1024,
        );
        write_file(
            &f.authorized.join("Library/Caches/OtherApp/random.bin"),
            128 * 1024,
        );

        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options(false));
        let paths: Vec<String> = outcome
            .candidates
            .iter()
            .map(|c| c.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths.len(), 2, "{paths:#?}");
        assert!(paths.iter().any(|p| p.ends_with("Downloads/model.gguf")));
        assert!(paths.iter().any(|p| p.ends_with("random.bin")));
        assert!(paths.iter().all(|p| !p.contains("node_modules")));
        assert!(paths.iter().all(|p| !p.contains("/target/")));
        let model = outcome
            .candidates
            .iter()
            .find(|c| c.path.ends_with("model.gguf"))
            .unwrap();
        let ScopedCandidateKind::LargeFile {
            category,
            reason_code,
        } = &model.kind
        else {
            unreachable!()
        };
        assert_eq!((*category, *reason_code), ("AI模型", "ai_model"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_entry_marks_scan_partial_with_metadata_issue() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let f = Fixture::new();
        let denied = f.authorized.join("denied-dir");
        write_file(&denied.join("secret.bin"), 128 * 1024);
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o400)).unwrap();
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options(false));
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(outcome.partial);
        assert!(
            outcome.issues.iter().any(|issue| {
                issue.code == "metadata_failed"
                    && issue.path.to_string_lossy().contains("denied-dir")
            }),
            "{:?}",
            outcome.issues
        );
    }

    #[test]
    fn reports_progress_and_cancel_during_cache_member_collection() {
        let f = Fixture::new();
        let cache = f
            .authorized
            .join("Library/Application Support/Trae Fixture/Cache");
        for index in 0..40 {
            write_file(&cache.join(format!("part-{index:02}.bin")), 2048);
        }

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let progress = {
            let events = events.clone();
            move |update: ScopedScanProgress| {
                events.lock().unwrap().push(update);
            }
        };
        let options = ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches: true,
            deadline: None,
            is_cancelled: None,
            progress: Some(&progress),
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
        assert!(!outcome.cancelled);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.candidates.len(), 1);
        assert_eq!(outcome.candidates[0].members.len(), 40);
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| {
            event.stage == "cache" && event.files_scanned >= 40 && event.bytes_scanned > 0
        }));

        // 缓存成员统计阶段也必须响应取消，而不是等到整棵目录处理完。
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_progress = {
            let cancelled = cancelled.clone();
            move |update: ScopedScanProgress| {
                if update.stage == "cache" {
                    cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        };
        let is_cancelled = {
            let cancelled = cancelled.clone();
            move || cancelled.load(std::sync::atomic::Ordering::SeqCst)
        };
        let cancel_options = ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches: true,
            deadline: None,
            is_cancelled: Some(&is_cancelled),
            progress: Some(&cancel_progress),
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &cancel_options);
        assert!(outcome.cancelled);
        assert!(outcome.candidates.is_empty());
    }

    #[test]
    fn deadline_and_cancel_are_reported_and_never_completed() {
        let f = Fixture::new();
        for index in 0..64 {
            write_file(&f.authorized.join(format!("bulk/{index:04}.bin")), 4096);
        }
        let cancel = || true;
        let cancelled = ScopedScanOptions {
            min_size_bytes: 1024 * 1024,
            include_caches: false,
            deadline: None,
            is_cancelled: Some(&cancel),
            progress: None,
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &cancelled);
        assert!(outcome.cancelled);

        let timed = ScopedScanOptions {
            min_size_bytes: 1024 * 1024,
            include_caches: false,
            deadline: Some(Instant::now() - Duration::from_millis(1)),
            is_cancelled: None,
            progress: None,
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &timed);
        assert!(outcome.timed_out);
        assert!(outcome.partial);
        assert!(outcome.issues.iter().any(|issue| issue.code == "timeout"));
    }

    #[test]
    fn parallel_traversal_is_deterministic_and_keeps_progress_monotonic() {
        let f = Fixture::new();
        for branch in 0..8 {
            for nested in 0..3 {
                write_file(
                    &f.authorized.join(format!(
                        "branch-{branch}/nested-{nested}/large-{branch}-{nested}.bin"
                    )),
                    128 * 1024,
                );
                write_file(
                    &f.authorized.join(format!(
                        "branch-{branch}/nested-{nested}/small-{branch}-{nested}.txt"
                    )),
                    512,
                );
            }
        }
        let cache = f
            .authorized
            .join("Library/Application Support/Trae Fixture/Cache");
        for index in 0..12 {
            write_file(&cache.join(format!("part-{index:02}.bin")), 2048);
        }
        write_file(&cache.join("nested/extra.bin"), 2048);

        let run = || {
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let progress = {
                let events = events.clone();
                move |update: ScopedScanProgress| {
                    events.lock().unwrap().push(update);
                }
            };
            let options = ScopedScanOptions {
                min_size_bytes: 64 * 1024,
                include_caches: true,
                deadline: None,
                is_cancelled: None,
                progress: Some(&progress),
            };
            let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
            let events = events.lock().unwrap().clone();
            (outcome, events)
        };

        let (first, first_events) = run();
        let (second, _) = run();
        assert!(!first.partial, "{:?}", first.issues);
        assert!(!first.timed_out);
        assert!(!first.cancelled);
        assert_eq!(first.issues.len(), 0);
        // 8 * 3 个大文件 + 1 个缓存聚合目录；普通文件共 48 个。
        assert_eq!(first.candidates.len(), 25);
        assert_eq!(first.files_scanned, 48);
        assert_eq!(
            first
                .candidates
                .iter()
                .filter(|candidate| matches!(candidate.kind, ScopedCandidateKind::DevCache { .. }))
                .count(),
            1
        );
        let cache_candidate = first
            .candidates
            .iter()
            .find(|candidate| matches!(candidate.kind, ScopedCandidateKind::DevCache { .. }))
            .unwrap();
        assert_eq!(cache_candidate.members.len(), 14);
        assert!(first
            .candidates
            .windows(2)
            .all(|pair| pair[0].path <= pair[1].path));

        let signature = |outcome: &ScopedScanOutcome| {
            outcome
                .candidates
                .iter()
                .map(|candidate| {
                    (
                        candidate.path.clone(),
                        candidate.size_bytes,
                        format!("{:?}", candidate.kind),
                        candidate
                            .members
                            .iter()
                            .map(|member| member.path.clone())
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(signature(&first), signature(&second));
        assert_eq!(first.files_scanned, second.files_scanned);
        assert_eq!(first.bytes_scanned, second.bytes_scanned);

        assert!(!first_events.is_empty());
        for pair in first_events.windows(2) {
            assert!(
                pair[1].files_scanned >= pair[0].files_scanned,
                "progress files regressed: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
            assert!(
                pair[1].bytes_scanned >= pair[0].bytes_scanned,
                "progress bytes regressed: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn parallel_traversal_cancels_from_progress_before_full_completion() {
        let f = Fixture::new();
        for directory in 0..96 {
            for index in 0..16 {
                write_file(
                    &f.authorized
                        .join(format!("many-{directory:03}/file-{index:02}.bin")),
                    4096,
                );
            }
        }
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_progress = {
            let cancelled = cancelled.clone();
            move |update: ScopedScanProgress| {
                if update.stage == "scanning" && update.files_scanned >= 64 {
                    cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        };
        let is_cancelled = {
            let cancelled = cancelled.clone();
            move || cancelled.load(std::sync::atomic::Ordering::SeqCst)
        };
        let options = ScopedScanOptions {
            min_size_bytes: 1024 * 1024,
            include_caches: false,
            deadline: None,
            is_cancelled: Some(&is_cancelled),
            progress: Some(&cancel_progress),
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
        assert!(outcome.cancelled);
        assert!(!outcome.timed_out);
        assert!(
            outcome.files_scanned < 96 * 16,
            "cancel did not stop parallel workers: {} files",
            outcome.files_scanned
        );
    }

    /// 嵌套缓存根：缓存子树内部再命中一个缓存目录时，内层必须并入外层
    /// accumulator，而不是另起一个候选 / 重复累计大小。
    #[test]
    fn nested_cache_root_merges_into_parent_accumulator() {
        let f = Fixture::new();
        // 外层缓存根
        let outer = f
            .authorized
            .join("Library/Application Support/Trae Fixture/Cache");
        for index in 0..10 {
            write_file(&outer.join(format!("outer-{index:02}.bin")), 2048);
        }
        // 内层（嵌套）缓存目录：模拟 pnpm store 内含 .caches 之类二级缓存
        let inner = outer.join("nested");
        for index in 0..6 {
            write_file(&inner.join(format!("inner-{index:02}.bin")), 2048);
        }
        let options = ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches: true,
            deadline: None,
            is_cancelled: None,
            progress: None,
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
        assert!(!outcome.cancelled && !outcome.timed_out, "{:?}", outcome.issues);
        // 只有外层一个缓存候选（内层并入，不单独产出）
        let caches: Vec<_> = outcome
            .candidates
            .iter()
            .filter(|c| matches!(c.kind, ScopedCandidateKind::DevCache { .. }))
            .collect();
        assert_eq!(caches.len(), 1, "嵌套缓存必须并入外层，不得产出第二个候选");
        // 成员 = 外层 10 + 内层 6 + 内层目录本身 = 全部累计到外层
        assert_eq!(
            caches[0].members.len(),
            17,
            "成员应包含外层文件+内层文件+内层目录: {:?}",
            caches[0].members.len()
        );
    }

    /// 空缓存根（目录存在但无任何文件）：不产出候选，也不 panic。
    #[test]
    fn empty_cache_root_produces_no_candidate() {
        let f = Fixture::new();
        let cache = f
            .authorized
            .join("Library/Application Support/Trae Fixture/Cache");
        fs::create_dir_all(&cache).unwrap();
        let options = ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches: true,
            deadline: None,
            is_cancelled: None,
            progress: None,
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
        let caches: Vec<_> = outcome
            .candidates
            .iter()
            .filter(|c| matches!(c.kind, ScopedCandidateKind::DevCache { .. }))
            .collect();
        assert!(caches.is_empty(), "空缓存根不得产出候选: {:?}", outcome.candidates);
    }

    /// 缓存子树内的文件不得被重复计为大文件候选。
    #[test]
    fn cache_members_are_not_double_counted_as_large_files() {
        let f = Fixture::new();
        let cache = f
            .authorized
            .join("Library/Application Support/Trae Fixture/Cache");
        // 远大于 min_size_bytes 的文件，但它在缓存根内 —— 只能作为缓存成员，
        // 不得额外产出 LargeFile 候选。
        write_file(&cache.join("huge.bin"), 2 * 1024 * 1024);
        let options = ScopedScanOptions {
            min_size_bytes: 64 * 1024,
            include_caches: true,
            deadline: None,
            is_cancelled: None,
            progress: None,
        };
        let outcome = scan_authorized_roots(std::slice::from_ref(&f.authorized), &options);
        let large: Vec<_> = outcome
            .candidates
            .iter()
            .filter(|c| matches!(c.kind, ScopedCandidateKind::LargeFile { .. }))
            .collect();
        assert!(
            large.is_empty(),
            "缓存根内大文件不得重复产出大文件候选"
        );
        let caches: Vec<_> = outcome
            .candidates
            .iter()
            .filter(|c| matches!(c.kind, ScopedCandidateKind::DevCache { .. }))
            .collect();
        assert_eq!(caches.len(), 1);
        assert!(caches[0].size_bytes >= 2 * 1024 * 1024);
    }
}
