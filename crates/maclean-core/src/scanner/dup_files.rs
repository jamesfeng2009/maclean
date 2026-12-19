//! 重复文件扫描器（P3）
//!
//! 在用户主目录下查找内容相同的文件（大小 >= 1MB），每组保留一个，
//! 其余作为可清理副本进入废纸篓 —— 可恢复，与 maclean 的 soft-delete
//! 理念一致（MangoDisk 是永久删除，这是我们的差异优势）。
//!
//! 算法（借鉴 MangoDisk 但更省 IO）：
//! 1. walkdir 收集主目录下大小 >= 阈值的普通文件（跳过系统/应用目录与自身缓存）
//! 2. 按文件大小分组
//! 3. 组内 >1 个时，先哈希前 64KB 预筛（避免对大文件重复全量哈希）
//! 4. 预筛同组内再全量 SHA256 确认（杜绝哈希碰撞）
//!
//! 安全边界：
//! - 只扫描用户主目录，绝不扫描 /、/System、/Library、/Applications 等系统根
//! - 排除 symlink（防指向系统文件的链接被误算/误删）
//! - 排除应用包与已知缓存根，避免把"应用本体"当重复文件
//! - 每组保留一份：被删的都是副本，保留文件不动

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use sha2::{Digest, Sha256};

use super::{has_home, home_dir, Recommend, ScanItem, ScanResult, Scanner};
// 清单管理目录判定与删除阶段共用 safety 第 4.6 层，保证「扫不进/删不掉」一致
use crate::safety::is_manifest_managed_path;

/// 参与重复检测的最小文件大小（对齐 MangoDisk 的 ≥200KB）
const MIN_SIZE: u64 = 200 * 1024;
/// 预筛哈希只读前 64KB
const PREFIX_LEN: u64 = 64 * 1024;
/// 最多保留的重复组数（防内存/IO 失控；MangoDisk 同场景约 2.6k 组）
const MAX_GROUPS: usize = 2000;

/// 跳过的主目录子树（相对 home）
///
/// 历史事故复盘（9-30）：重复文件扫描把 ~/Downloads 用户文档（docx/pdf/
/// pptx）、OrbStack Docker 镜像内文件、各编辑器扩展组件（.vscode/.cursor/
/// .codebuddycn/.windsurf/.trae-cn/.net/.workbuddy/.lingma）当"副本"删除。
/// 这些位置都不是"可再生的缓存"：项目/文档/镜像/应用组件绝不参与重复判定。
const SKIP_REL: &[&str] = &[
    "Downloads",
    "OrbStack",
    // 注：Library/Caches 与 Library/Containers 不在整棵排除名单 ——
    // P0-1 起重复文件只处理缓存目录内的副本，由 is_repeat_cache_dir
    // 精确放行 Containers/*/Data/Library/Caches 等缓存子路径；若在此
    // 整棵排除，重复文件扫描会退化为空扫。其它 Containers/App Support
    // 路径仍由 P0-1 扫描过滤拦截（不进候选）。
    "Library/Application Support",
    "Library/Developer/CoreSimulator",
    "Library/Developer/Xcode/DerivedData",
    "Library/WebKit",
    "node_modules",
    ".Trash",
    ".git",
    "go/pkg/mod",
    ".rustup",
    ".cargo/registry",
    ".codebuddycn",
    ".vscode",
    ".cursor",
    ".windsurf",
    ".trae-cn",
    ".net",
    ".workbuddy",
    ".lingma",
    // ---- T-050：Windows 侧的大户/系统目录 ----
    // 这些不是"缓存"，进来只会产生两类结果：命中系统文件（不敢删）或
    // 把遍历的时间预算烧在几十万个临时文件上。整棵不进。
    "AppData/Local/Temp",
    "AppData/Local/Packages",
    "AppData/Local/Microsoft/Windows/INetCache",
    "AppData/Local/Microsoft/Edge/User Data",
    "AppData/Local/Google/Chrome/User Data",
    "$Recycle.Bin",
    "System Volume Information",
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
];

/// 跳过的主目录直接子项名（如应用包）
const SKIP_DIR_NAMES: &[&str] = &[
    "Applications",
    "Desktop",
    "Movies",
    "Pictures",
    "Music",
    // 注：Library 与 .cache 不在整棵排除名单 —— 缓存目录白名单
    // （~/Library/Caches、~/.cache）在它们之下，整棵剪掉会令重复扫描
    // 空转；进入遍历后由 SKIP_REL + is_repeat_cache_dir 文件级精确过滤。
    ".Trash",
    ".local",
    ".npm",
    ".cargo",
    ".gradle",
    ".rustup",
];

/// 重复文件扫描器
#[derive(Debug, Clone, Copy)]
pub struct DuplicateFileScanner {
    /// 参与重复检测的最小文件大小（字节），默认 200KB
    pub min_bytes: u64,
    /// 最多保留的重复组数，默认 2000
    pub max_groups: usize,
}

impl Default for DuplicateFileScanner {
    fn default() -> Self {
        Self {
            min_bytes: MIN_SIZE,
            max_groups: MAX_GROUPS,
        }
    }
}

impl DuplicateFileScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// 自定义最小文件大小（低于 1KB 会被抬到 1KB，避免把大量小文件拖进哈希）
    pub fn with_min_bytes(min_bytes: u64) -> Self {
        Self {
            min_bytes: min_bytes.max(1024),
            ..Self::default()
        }
    }
}

impl DuplicateFileScanner {
    /// 扫描指定根目录（T-058：`--volume` 走这里；Windows 上 home 就是用户目录）
    ///
    /// 抽出来的唯一理由是可注入根：`scan()` 恒扫家目录，卷扫描必须能换根，
    /// 而换了根之后的安全判定（select_duplicate_keep 的 home 分桶）也必须
    /// 跟着换 —— 所以 home 是参数，不是内部再读一次。
    pub fn scan_at(&self, home: &std::path::Path) -> ScanResult {
        let start = Instant::now();
        let home = home.to_path_buf();
        // 提质：用户配置的重复文件忽略名单（config.json -> dup_ignore_patterns）
        let ignore_patterns: Vec<String> = crate::config::load_config().dup_ignore_patterns;

        // 1. 收集候选文件（大小分组）
        // T-020：走可注入根目录 + 带时间预算的收集器（断网 SMB 下 60s 内必须返回），
        // 远程/ FUSE 挂载点与 TCC 容器在**目录级**剪枝，云端占位文件不进候选。
        crate::scanner::progress::report("准备收集重复文件候选", 2);
        let budget = DupScanBudget::default().with_min_bytes(self.min_bytes);
        let collected = collect_candidates(&home, &budget, &ignore_patterns);
        crate::logger::info(&collected.summary_line(&home));
        let by_size = collected.by_size;
        if collected.stats.truncated {
            crate::logger::warn(
                "重复文件扫描已达时间预算，本次结果可能不完整（下次扫描会重新完整遍历）",
            );
        }

        // 2. 大小组内预筛（前 64KB 哈希）→ 3. 全量哈希确认
        // A-01：每个尺寸桶独立产出多个全哈希组，绝不跨全哈希组合并。
        let candidate_buckets: Vec<Vec<PathBuf>> = by_size
            .into_iter()
            .filter(|(_, paths)| paths.len() > 1)
            .map(|(_, paths)| paths)
            .collect();
        let total_hash_files: usize = candidate_buckets.iter().map(Vec::len).sum();
        let mut groups: Vec<Vec<PathBuf>> = Vec::new();
        let mut processed_hash_files = 0usize;
        crate::scanner::progress::report("正在按大小分组并准备内容比对", 56);
        if total_hash_files == 0 {
            crate::scanner::progress::report("没有同尺寸候选，正在整理结果", 95);
        }
        for paths in candidate_buckets {
            let bucket_len = paths.len();
            let bucket_groups = find_duplicate_groups_with_progress(paths, processed_hash_files, total_hash_files);
            groups.extend(bucket_groups);
            processed_hash_files += bucket_len;
            let pct = if total_hash_files > 0 {
                (58.0 + (processed_hash_files as f64 / total_hash_files as f64) * 36.0) as u8
            } else {
                95
            };
            crate::scanner::progress::report(
                &format!(
                    "正在比对内容：已处理 {processed_hash_files}/{total_hash_files} 个候选"
                ),
                pct.min(95),
            );
        }
        crate::scanner::progress::report("内容比对完成，正在整理重复文件分组", 97);

        // 4. 组装 ScanItem（每个全哈希组单独选 keep，各出一个聚合项）
        let mut items: Vec<ScanItem> = Vec::new();
        // A-01：安全判定在 select_duplicate_keep 内（包根分桶 / git 项目边界 /
        // 保留者选择，返回 None = 整组不呈现）；每个全哈希组独立走一次。
        for (keep, batch_paths) in select_keep_per_group(groups, &home)
            .into_iter()
            .take(self.max_groups)
        {
            // CORE-09：metadata 失败即剔除该副本（fail-closed 少删）。旧实现
            // `.unwrap_or(0)` 把 IO 错误静默降级成「释放 0 B」，副本却仍
            // deletable: true，UI 显示 0 B 而实际删了文件。
            let verified = verified_duplicates(&batch_paths);
            if verified.is_empty() {
                // 整组都拿不到 metadata：不呈现、不删，也不造空壳条目
                continue;
            }
            let total_dup: u64 = verified.iter().map(|(_, size, _)| *size).sum();
            let batch: Vec<String> = verified
                .iter()
                .map(|(p, _, _)| p.to_string_lossy().into_owned())
                .collect();
            // 每个可删副本的修改时间（unix 秒），供 UI 逐行展示
            //（对标 MangoDisk 的 Last modified）。mtime 只影响展示，
            // 读不到按 0 标记未知，不影响体积判定的完整性。
            let batch_mtimes: Vec<i64> = verified.iter().map(|(_, _, m)| *m).collect();
            let keep_name = keep
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            // 对齐 + 提质：文案与行为一致（强制走废纸篓，可恢复），
            // 并完整写"保留了谁、删了谁"供用户核对。保留者选择：
            // 项目代码目录（.git 祖先）内文件优先保留；全项目外时保留
            // mtime 最新的一份。
            let mut git_cache2: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
            let keep_in_project = git_root_cached(&keep, &home, &mut git_cache2).is_some();
            let keep_brief = if keep_in_project {
                format!("{}（项目内，优先保留）", keep_name)
            } else {
                format!("{}（mtime 最新）", keep_name)
            };
            items.push(ScanItem {
                path: keep.to_string_lossy().into_owned(),
                size_bytes: total_dup,
                category: "重复文件".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                recommend: Recommend::Safe,
                description: format!(
                    "发现 {} 个相同文件，保留 {}，其余 {} 个副本移入{}（可恢复）：{}",
                    batch.len() + 1,
                    keep_brief,
                    batch.len(),
                    crate::backup::trash_label(),
                    batch.join(", ")
                ),
                batch_paths: batch,
                batch_mtimes,
                ..Default::default()
            });
        }

        items.sort_by_key(|a| std::cmp::Reverse(a.size_bytes));
        let total_size: u64 = items.iter().map(|i| i.size_bytes).sum();
        ScanResult {
            items,
            total_size,
            scan_time_ms: start.elapsed().as_millis() as u64,
        }
    }
}

impl Scanner for DuplicateFileScanner {
    fn scan(&self) -> ScanResult {
        if !has_home() {
            return ScanResult {
                items: Vec::new(),
                total_size: 0,
                scan_time_ms: 0,
            };
        }
        self.scan_at(&home_dir())
    }
}

/// CORE-09：只保留 metadata 成功的**可删副本**。
///
/// 抽成函数是为了能在测试里直接构造「metadata 失败」的副本：拿不到体积就
/// 把副本剔除，绝不用 0 冒充真实体积还照样允许删除（宁可少删不可误报）。
/// 返回值 `(路径, 实际体积, mtime unix 秒)`；mtime 只影响展示，读不到按
/// 0 标记未知，不影响体积的完整性与可删性。
fn verified_duplicates(paths: &[PathBuf]) -> Vec<(PathBuf, u64, i64)> {
    paths
        .iter()
        .filter_map(|p| {
            let meta = p.metadata().ok()?;
            // 哈希完成后再次检查：扫描期间被云盘驱逐成 placeholder 的副本
            // 不得按逻辑大小计入，也不能进入删除批次。
            if crate::scanner::cloud_stub::is_cloud_stub_metadata(p, &meta) {
                return None;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            Some((p.clone(), meta.len(), mtime))
        })
        .collect()
}

/// 是否应跳过该目录子树（安全 + 效率）
/// SKIP_REL 组件级匹配（P1-1）：名单里的每一项按 `/` 拆段，与相对路径的
/// 前导组件**逐一相等**才算命中。
///
/// 旧实现 `rel_str.starts_with(s)` 是前缀匹配：`.git` 会误匹配 `.gitignore`、
/// `.net` 会误匹配 `.netsomething`。组件相等杜绝这类误伤 —— 只有完整的
/// `Library/Developer/Xcode/DerivedData` 组件序列才命中，`Library/Developer/
/// Xcode/DerivedDataExtra` 不会。
fn skip_rel_component_hit(rel: &Path, s: &str) -> bool {
    let mut comps = rel.components().filter_map(|c| match c {
        std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    });
    for part in s.split('/') {
        match comps.next() {
            Some(c) if c == part => continue,
            _ => return false,
        }
    }
    true
}

/// 重复文件扫描的时间 / 范围预算（T-020）。
///
/// 为什么要预算：旧实现是"无上限 WalkDir"，一旦遍历进到断网的 SMB / FUSE
/// 挂载点或 TCC 容器，`read_dir` 会卡在内核里，整个扫描没有上限地挂着 ——
/// 用户看到的是"按钮点下去没反应"，只能强杀进程。
///
/// 现在的三道闸：
/// 1. **目录级快跳**（[`super::fs_guard::should_skip_traversal`]）：远程卷、
///    FUSE、TCC 容器整棵子树不进去（不发起会卡住的系统调用）；
/// 2. **时间预算**：到 `max_duration` 立刻收尾，已收集的候选照常呈现；
/// 3. **深度上限**：防病态深目录把目录项说爆。
#[derive(Debug, Clone, Copy)]
pub struct DupScanBudget {
    /// 整次遍历的时间上限。
    pub max_duration: std::time::Duration,
    /// 最大下钻深度（相对 `root`）。
    pub max_depth: usize,
    /// 参与判重的最小文件大小（与扫描器的阈值保持一致）。
    pub min_bytes: u64,
}

impl Default for DupScanBudget {
    fn default() -> Self {
        Self {
            // 60s 是 T-020 的验收口径：断网 SMB 场景下必须在这之内返回。
            max_duration: std::time::Duration::from_secs(60),
            max_depth: 14,
            min_bytes: MIN_SIZE,
        }
    }
}

impl DupScanBudget {
    /// 与扫描器的 `min_bytes` 对齐（避免"扫器阈值"和"收集器阈值"两套口径）。
    pub fn with_min_bytes(mut self, min_bytes: u64) -> Self {
        self.min_bytes = min_bytes;
        self
    }

    /// 自定义时间预算（测试用：几毫秒即可验证"到点收尾"）。
    pub fn with_max_duration(mut self, d: std::time::Duration) -> Self {
        self.max_duration = d;
        self
    }
}

/// 一次候选收集的可观测统计（日志与测试共用）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DupCollectStats {
    /// 实际遍历过的目录数。
    pub dirs_visited: u64,
    /// 见过的普通文件数（含被各项规则排除的）。
    pub files_seen: u64,
    /// 最终进入大小分桶的候选数。
    pub candidates: u64,
    /// 因远程/FUSE/TCC 整棵跳过的目录数（日志里要能区分"跳过"与"统计不完整"）。
    pub skipped_remote_dirs: u64,
    /// 因是云端占位（iCloud 未下载 / OneDrive 按需）而跳过的文件数（T-021）。
    pub skipped_cloud_stubs: u64,
    /// 是否因时间预算提前收尾（true 表示本次结果可能不完整）。
    pub truncated: bool,
}

impl DupCollectStats {
    /// 一行可读摘要：验收要求"遍历目录数与候选数同量级（日志可证）"。
    pub fn summary_line(&self, root: &Path) -> String {
        format!(
            "[dup_files] 根目录 {}：遍历目录 {} 个，见文件 {} 个，候选 {} 个；跳过远程/TCC 目录 {} 个，跳过云端占位 {} 个{}",
            root.display(),
            self.dirs_visited,
            self.files_seen,
            self.candidates,
            self.skipped_remote_dirs,
            self.skipped_cloud_stubs,
            if self.truncated {
                "；⚠️ 已达时间预算，结果可能不完整"
            } else {
                ""
            }
        )
    }
}

/// 候选收集结果：按大小分桶 + 统计。
pub struct DupCandidateSet {
    pub by_size: HashMap<u64, Vec<PathBuf>>,
    pub stats: DupCollectStats,
}

impl DupCandidateSet {
    /// 便于日志/测试直接取一行摘要。
    pub fn summary_line(&self, root: &Path) -> String {
        self.stats.summary_line(root)
    }
}

/// 用户内容目录名（重复最可能藏在这里，也最值得先扫）
///
/// M-F2：扫描根已经是整个 home，但 60s 预算一旦到点就收尾，而 walkdir 默认
/// 按目录项顺序遍历 —— 大量缓存目录排在前面时，`Documents` / `Movies` 里的
/// 重复根本轮不到，用户看到的是"重复文件只有缓存里的"。排序不给结果，但决定
/// 结果里有什么。
pub const CONTENT_DIR_NAMES: &[&str] = &[
    "Documents",
    "Desktop",
    "Downloads",
    "Movies",
    "Pictures",
    "Music",
];

/// 遍历顺序键：内容目录 0，其它 1；同档按名字保证可复现
fn content_first_rank(path: &Path, root: &Path) -> (u8, String) {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut comps = rel.components();
    let first = comps
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_top_level = comps.next().is_none();
    let rank = if is_top_level
        && CONTENT_DIR_NAMES
            .iter()
            .any(|d| first.eq_ignore_ascii_case(d))
    {
        0
    } else {
        1
    };
    (rank, first)
}

/// 收集重复文件候选（T-020：根目录可注入 + 时间预算 + 目录级快跳）。
///
/// 与旧实现的差别只有"进不进得去"和"能不能停"：
/// - 远程 / FUSE 挂载点、TCC 沙盒容器整棵跳过（目录枚举会卡在内核）；
/// - 云端占位文件不进候选（读它就是一次网络下载，T-021）；
/// - 到时间预算立即收尾，已收集的候选照常返回。
///
/// 其余口径（清单管理目录、`duplicate_candidate_allowed`、用户忽略名单、
/// 大小阈值）与 `scan()` 完全一致 —— 同一份代码，不复制两份。
pub fn collect_candidates(
    root: &Path,
    budget: &DupScanBudget,
    ignore_patterns: &[String],
) -> DupCandidateSet {
    let start = Instant::now();
    let mut stats = DupCollectStats::default();
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();

    // 根目录本身就是远程卷（例如用户把 home 放在 SMB 上）：一次都不进去。
    if super::fs_guard::should_skip_traversal(root) {
        stats.skipped_remote_dirs = 1;
        return DupCandidateSet { by_size, stats };
    }

    let skipped_remote = std::cell::Cell::new(0u64);
    // sort_by 要求 'static 闭包，排序键自己持有一份根路径
    let root_for_order = root.to_path_buf();
    let walker = walkdir::WalkDir::new(root)
        .min_depth(1)
        .max_depth(budget.max_depth)
        .follow_links(false)
        // M-F2：内容目录先走。预算到点即收尾时，"谁先被遍历"直接决定
        // 结果里有没有用户真正想清的那些重复 —— 让缓存去承担截断。
        .sort_by(move |a, b| {
            content_first_rank(a.path(), &root_for_order)
                .cmp(&content_first_rank(b.path(), &root_for_order))
        })
        .into_iter()
        .filter_entry(|e| {
            let skip = should_skip_dir(e, root);
            // 只统计"因为远程/TCC 被跳过的目录"，清单目录/固定跳过名不计。
            if skip && e.file_type().is_dir() && super::fs_guard::should_skip_traversal(e.path()) {
                skipped_remote.set(skipped_remote.get() + 1);
            }
            !skip
        });

    let mut last_progress_at = Instant::now() - Duration::from_secs(1);
    let mut last_progress_pct = 0u8;
    let mut report_collect_progress = |stats: &DupCollectStats, force: bool| {
        let now = Instant::now();
        if !force && now.duration_since(last_progress_at) < Duration::from_millis(250) {
            return;
        }
        let fraction = (now.duration_since(start).as_secs_f64()
            / budget.max_duration.as_secs_f64().max(0.001))
        .clamp(0.0, 1.0);
        let pct = (3.0 + fraction * 50.0) as u8;
        if !force && pct <= last_progress_pct {
            last_progress_at = now;
            return;
        }
        last_progress_at = now;
        last_progress_pct = last_progress_pct.max(pct);
        crate::scanner::progress::report(
            &format!(
                "收集候选文件：已遍历 {} 个目录、{} 个文件，候选 {} 个",
                stats.dirs_visited, stats.files_seen, stats.candidates
            ),
            pct.clamp(3, 53),
        );
    };

    for entry in walker {
        // 时间预算：到点即停，但保留已收集的候选。
        if start.elapsed() >= budget.max_duration {
            stats.truncated = true;
            report_collect_progress(&stats, true);
            break;
        }
        report_collect_progress(&stats, false);
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let ft = entry.file_type();
        if ft.is_dir() {
            stats.dirs_visited += 1;
            continue;
        }
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        // .framework / .xcframework 内部二进制（如 React.framework 的
        // React、Versions/A/React、Versions/Current/React）常因打包/解压被
        // 展开成多份独立文件，但它们是 SDK 框架结构的一部分：删掉顶层二进制
        // 会让整个 framework 失效。整棵框架内部不参与重复判定。
        if is_inside_framework_bundle(path) {
            continue;
        }
        stats.files_seen += 1;
        // T-021：先按**命名**排除云端占位（`.name.icloud`）——这一步不用任何
        // 系统调用，也必须在所有"需要读内容"的判定之前，避免任何路径下被 open。
        if super::cloud_stub::is_cloud_stub_name(path) {
            stats.skipped_cloud_stubs += 1;
            continue;
        }
        // 止血：清单管理的包目录（site-packages / dist-packages /
        // node_modules / .venv* / .terraform / go/pkg/mod / *.app/Contents）
        // 任意层级硬排除 —— 这些目录由 RECORD / package-lock.json /
        // go.sum 等清单管理，删任一份副本都会破坏完整性校验。
        if is_manifest_managed_path(path) {
            continue;
        }
        // P0-1：重复文件类目只处理"能删得掉"的候选 —— 与删除期第 4.8
        // 层共用 duplicate_candidate_allowed（缓存目录白名单 + 不可再生
        // 扩展名），扫描出的每一项删除期都放行；删不掉的一律不进列表。
        if !crate::safety::duplicate_candidate_allowed(path) {
            continue;
        }
        // 提质：用户可配置忽略名单（子串匹配路径，命中即跳过）
        if !ignore_patterns.is_empty()
            && ignore_patterns
                .iter()
                .any(|pat| path.to_string_lossy().contains(pat.as_str()))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        // T-021：再按**属性位**排除（macOS `SF_DATALESS` / Windows offline+recall）。
        // 同样在 open 之前判定 —— 读一次就是一次网络下载。
        if super::cloud_stub::is_cloud_stub_metadata(path, &meta) {
            stats.skipped_cloud_stubs += 1;
            continue;
        }
        // T-044：重复文件按**逻辑长度**计量（删掉一份能省的是内容大小）。
        // 口径集中在 `scan_purpose`，不再由各 call site 各自 `meta.len()`。
        let size =
            crate::scan_purpose::file_size(crate::scan_purpose::ScanPurpose::Duplicate, &meta);
        if size >= budget.min_bytes {
            stats.candidates += 1;
            by_size.entry(size).or_default().push(path.to_path_buf());
        }
    }

    stats.skipped_remote_dirs = skipped_remote.get();
    report_collect_progress(&stats, true);
    DupCandidateSet { by_size, stats }
}

/// 路径是否位于 `.framework` / `.xcframework` 内部（含框架目录本身）。
///
/// 框架 bundle 内部文件是结构性的（二进制 / 版本目录 / 资源），即使内容
/// 相同也不能按“普通重复文件”删除，否则会破坏缓存或项目中的 SDK 框架。
fn is_inside_framework_bundle(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        name.ends_with(".framework") || name.ends_with(".xcframework")
    })
}

fn should_skip_dir(entry: &walkdir::DirEntry, home: &Path) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let path = entry.path();
    if path == home {
        return false;
    }
    if is_inside_framework_bundle(path) {
        return true;
    }
    // T-020：远程 / FUSE 挂载点与 TCC 沙盒容器整棵跳过。挂载点是真目录、
    // 不是符号链接，不在这里剪枝就会对其子项发起走网络、卡在内核的枚举。
    if super::fs_guard::should_skip_traversal(path) {
        return true;
    }
    // 止血：清单管理目录任意层级剪枝（提前整棵跳过，避免逐文件过滤）
    if is_manifest_managed_path(path) {
        return true;
    }
    let rel = path.strip_prefix(home).unwrap_or(path);
    if SKIP_REL.iter().any(|s| skip_rel_component_hit(rel, s)) {
        return true;
    }
    if rel.components().count() == 1 && SKIP_DIR_NAMES.iter().any(|d| rel_str_first_equals(rel, d))
    {
        return true;
    }
    false
}

/// 主目录直接子项名匹配（组件相等，杜绝 `.cache` 匹配 `.cacheextra`）
fn rel_str_first_equals(rel: &Path, d: &str) -> bool {
    let name = rel
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    name == d
}

/// 按大小分桶执行「前 64KB 预筛 → 全量 SHA256」并返回所有全哈希重复组。
///
/// GUI `DuplicateFileScanner::scan_at` 与 MAS 引擎共用同一套分组/哈希算法；
/// 调用方负责提供候选桶（通常来自 [`collect_candidates`]），并用
/// [`select_duplicate_keep`] 决定保留者与可删副本。
pub fn find_duplicate_groups_in_buckets(
    by_size: HashMap<u64, Vec<PathBuf>>,
) -> Vec<Vec<PathBuf>> {
    let candidate_buckets: Vec<Vec<PathBuf>> = by_size
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(_, paths)| paths)
        .collect();
    let total_hash_files: usize = candidate_buckets.iter().map(Vec::len).sum();
    let mut groups: Vec<Vec<PathBuf>> = Vec::new();
    let mut processed_hash_files = 0usize;
    for paths in candidate_buckets {
        let bucket_len = paths.len();
        groups.extend(find_duplicate_groups_with_progress(
            paths,
            processed_hash_files,
            total_hash_files,
        ));
        processed_hash_files += bucket_len;
    }
    groups
}

/// 组内找重复：先预筛（前 64KB），再全量哈希。
///
/// A-01：返回 `Vec<Vec<PathBuf>>` —— **每个全哈希组各自成一个 Vec**，绝不跨组
/// 扁平合并。旧实现 `result.extend(dup)` 把同一尺寸桶里所有全哈希组摊成一个 Vec，
/// scan() 再整个交给 `select_duplicate_keep` 只挑 1 个 keep：同尺寸但内容不同的
/// 组（A/B=X、C/D=Y）里 C/D 与 keep 内容不同仍进删除集 → 内容不同的文件被误删。
#[cfg(test)]
fn find_duplicate_groups(paths: Vec<PathBuf>) -> Vec<Vec<PathBuf>> {
    let total = paths.len();
    find_duplicate_groups_with_progress(paths, 0, total)
}

fn find_duplicate_groups_with_progress(
    paths: Vec<PathBuf>,
    processed_before: usize,
    total_hash_files: usize,
) -> Vec<Vec<PathBuf>> {
    let bucket_total = paths.len();
    let global_denominator = total_hash_files.max(bucket_total).max(1);
    let last_report_ms = AtomicU64::new(0);
    let tick = |done: usize, total: usize, phase: &str| {
        let finished = done >= total.max(1);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let previous = last_report_ms.load(Ordering::Relaxed);
        if !finished && now_ms.saturating_sub(previous) < 250 {
            return;
        }
        if !finished
            && last_report_ms
                .compare_exchange(previous, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        if finished {
            last_report_ms.store(now_ms, Ordering::Relaxed);
        }
        let completed_global = processed_before + done;
        let pct = (58.0
            + (completed_global.min(global_denominator) as f64
                / global_denominator as f64)
                * 36.0) as u8;
        crate::scanner::progress::report(
            &format!(
                "正在比对内容（{phase}）：{done}/{total}，累计 {completed_global}/{global_denominator}"
            ),
            pct.clamp(58, 94),
        );
    };

    // 预筛：前 64KB 哈希 → 只有预筛相同才全量哈希
    let prefix_done = AtomicUsize::new(0);
    let prefix_hashed: Vec<(PathBuf, String)> = paths
        .into_par_iter()
        .filter_map(|p| {
            let hash = partial_hash(&p);
            let done = prefix_done.fetch_add(1, Ordering::Relaxed) + 1;
            tick(done, bucket_total, "前缀哈希");
            hash.map(|h| (p, h))
        })
        .collect();

    let mut prefix_groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (p, h) in prefix_hashed {
        prefix_groups.entry(h).or_default().push(p);
    }

    let mut result: Vec<Vec<PathBuf>> = Vec::new();
    let mut full_candidates = 0usize;
    for (_, group) in &prefix_groups {
        if group.len() >= 2 {
            full_candidates += group.len();
        }
    }
    let full_done = AtomicUsize::new(0);
    for (_, group) in prefix_groups {
        if group.len() < 2 {
            continue;
        }
        // 全量哈希
        let mut full: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for p in group {
            if let Some(h) = full_hash(&p) {
                full.entry(h).or_default().push(p);
            }
            let done = full_done.fetch_add(1, Ordering::Relaxed) + 1;
            tick(done, full_candidates.max(1), "全量校验");
        }
        for (_, dup) in full {
            if dup.len() >= 2 {
                // A-01：每个全哈希组单独成组，供上层各自选 keep。
                result.push(dup);
            }
        }
    }
    result
}

/// A-01：对每个全哈希组**单独**选 keep，产出 `(保留者, 可删副本)` 列表。
///
/// 抽成纯函数供 `scan()` 与单测共用：测试调用被测逻辑本身，不重写分组算法。
/// 把这里改回「所有组合并后只选一次 keep」，下面的跨内容组用例必须变红。
fn select_keep_per_group(groups: Vec<Vec<PathBuf>>, home: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    groups
        .into_iter()
        .filter_map(|g| select_duplicate_keep(g, home))
        .collect()
}

/// 清单管理目录判定统一走 safety::is_manifest_managed_path（第 4.6 层）。
/// 命中即该路径（或该子树）不参与重复检测，也与删除阶段共用同一判定。
/// 提质：推断副本所属的"包根"（管理目录标记的完整前缀）
///
/// 与 is_manifest_managed_path 同源标记；此处用于组内分桶 ——
/// 同包根 ≥2 份副本时整组跳过，跨包根才进入保留者选择。
fn package_bucket(path: &Path) -> Option<PathBuf> {
    let comps: Vec<PathBuf> = path
        .components()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    for (i, c) in comps.iter().enumerate() {
        let name = c.to_string_lossy();
        if name == "site-packages"
            || name == "dist-packages"
            || name == "node_modules"
            || name == ".terraform"
        {
            return Some(comps[..=i].iter().collect());
        }
        if name.starts_with(".venv")
            && (name.len() == 5 || name[5..].chars().all(|ch| ch.is_ascii_digit()))
        {
            return Some(comps[..=i].iter().collect());
        }
        if name == "go"
            && comps
                .get(i + 1)
                .map(|s| s.to_string_lossy().as_ref() == "pkg")
                .unwrap_or(false)
            && comps
                .get(i + 2)
                .map(|s| s.to_string_lossy().as_ref() == "mod")
                .unwrap_or(false)
        {
            return Some(comps[..=i + 2].iter().collect());
        }
        if name.ends_with(".app")
            && comps
                .get(i + 1)
                .map(|s| s.to_string_lossy().as_ref() == "Contents")
                .unwrap_or(false)
        {
            return Some(comps[..=i + 1].iter().collect());
        }
    }
    None
}

/// 向上查找最近的 git 项目根（含 `.git` 的目录），以 home 为边界。
///
/// 用于重复文件分组的安全判定：**项目代码/数据文件（有 .git 祖先）绝不能
/// 当作"副本"被删除** —— 用户对跨项目误删零容忍（历史事故：onlineStudy
/// 项目 21 个数据文件被当重复副本删掉，全靠 git 恢复）。
/// 结果按路径缓存，避免对组内多文件重复 stat。
fn git_root_cached(
    path: &Path,
    home: &Path,
    cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Option<PathBuf> {
    if let Some(r) = cache.get(path) {
        return r.clone();
    }
    let mut cur = path.parent();
    let mut result = None;
    while let Some(dir) = cur {
        if dir == home || dir == Path::new("/") {
            break;
        }
        if dir.join(".git").exists() {
            result = Some(dir.to_path_buf());
            break;
        }
        cur = dir.parent();
    }
    cache.insert(path.to_path_buf(), result.clone());
    result
}

/// 从重复组中选择保留者，返回 (保留路径, 待删副本列表)。
///
/// 返回 `None` = 整组不呈现（安全判定为"不能安全删任何一份"）：
/// - 同包根 ≥2 份（node_modules/.venv 等包内镜像/硬链接，删任一份都可能
///   破坏包完整性校验）
/// - 跨 ≥2 个 git 项目（两个项目可能都在用各自的那份，无法判定谁是副本）
/// - 单一 git 项目内 ≥2 份（项目内自重复：生成物/迁移快照/脚本输出，
///   删任一份都可能破坏项目生成链路）
///
/// 保留者选择：项目代码目录（.git 祖先）内文件强制保留，项目外的才是
/// 可删副本；全项目外（缓存/下载/散落文件）时保留 mtime 最新的一份
/// （用户最近触碰的更可能是"正在用"的原始文件，平局按路径较短者优先）。
pub fn select_duplicate_keep(group: Vec<PathBuf>, home: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    if group.len() < 2 {
        return None;
    }
    // 包根分桶：同包根 ≥2 份 → 不呈现
    let mut buckets: HashMap<PathBuf, usize> = HashMap::new();
    for p in &group {
        if let Some(b) = package_bucket(p) {
            *buckets.entry(b).or_insert(0) += 1;
        }
    }
    if buckets.values().any(|&c| c >= 2) {
        return None;
    }
    // git 项目分桶（项目边界保护，历史事故：onlineStudy 项目 21 个数据文件
    // 被当副本删除）
    let mut git_cache: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut proj_buckets: HashMap<PathBuf, usize> = HashMap::new();
    for p in &group {
        if let Some(r) = git_root_cached(p, home, &mut git_cache) {
            *proj_buckets.entry(r).or_insert(0) += 1;
        }
    }
    if proj_buckets.len() >= 2 {
        // 跨项目重复：不删任何一份
        return None;
    }
    if proj_buckets.values().any(|&c| c >= 2) {
        // 项目内自重复：不删任何一份
        return None;
    }
    let project_keep = proj_buckets.keys().next().cloned();
    let mut group = group;
    let keep = match project_keep {
        // 唯一项目内文件强制保留：项目外的才是副本
        Some(proj_root) => group
            .iter()
            .position(|p| {
                git_root_cached(p, home, &mut git_cache).as_deref() == Some(proj_root.as_path())
            })
            .map(|idx| group.remove(idx))
            .unwrap_or_else(|| {
                group.sort_by(keep_order);
                group.remove(0)
            }),
        // 全项目外（缓存/下载/散落文件）：保留 mtime 最新的一份
        None => {
            group.sort_by(keep_order);
            group.remove(0)
        }
    };
    Some((keep, group))
}

/// 全项目外重复的保留者顺序：mtime 最新优先，平局路径较短者优先。
fn keep_order(a: &PathBuf, b: &PathBuf) -> std::cmp::Ordering {
    let mt_a = a
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mt_b = b
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    mt_b.cmp(&mt_a).then_with(|| {
        a.to_string_lossy()
            .len()
            .cmp(&b.to_string_lossy().len())
            .then(a.cmp(b))
    })
}

/// 前 N 字节哈希（预筛）
fn partial_hash(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; PREFIX_LEN as usize];
    let mut hasher = Sha256::new();
    let mut read = 0usize;
    loop {
        let n = f.read(&mut buf[..]).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read += n;
        if read as u64 >= PREFIX_LEN {
            break;
        }
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// 全量哈希
fn full_hash(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- CORE-09：IO 错误不得静默降级成 0 B ----------

    #[test]
    fn c09_metadata_failure_drops_copy_instead_of_reporting_zero_bytes() {
        let tmp = std::env::temp_dir().join(format!("maclean_c09_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let good = tmp.join("good.bin");
        std::fs::write(&good, b"1234567890").unwrap();
        // 扫描后已被移走 / 无法 stat 的副本：metadata() 返回 Err
        let missing = tmp.join("deleted_after_scan.bin");

        let got = verified_duplicates(&[good.clone(), missing.clone()]);
        assert_eq!(got.len(), 1, "metadata 失败的副本必须被剔除");
        assert_eq!(got[0].0, good);
        assert_eq!(got[0].1, 10, "体积必须来自真实 metadata，不能降级成 0");
        assert!(
            !got.iter().any(|(p, _, _)| p == &missing),
            "失败的副本不得出现在 batch_paths 里"
        );
        // 整组都失败 → 返回空，scan() 跳过整组，不产出 deletable 空壳条目
        assert!(verified_duplicates(&[missing]).is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn c09_scan_is_wired_to_verified_duplicates() {
        // 接线检查：纯函数再对，scan() 没调用就等于没修（clippy 的
        // dead_code 只会报「写了没接」，这里把接线本身钉住）。
        let src = include_str!("dup_files.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            prod.contains("let verified = verified_duplicates(&batch_paths);"),
            "scan() 没有走 fail-closed 的副本筛选"
        );
        assert!(
            !prod.contains(".metadata().map(|m| m.len()).unwrap_or(0)"),
            "体积静默降级为 0 的旧实现又回来了"
        );
    }

    #[test]
    fn partial_and_full_hash_agree_on_identical_files() {
        let tmp = std::env::temp_dir().join(format!("maclean_dup_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        let data = vec![0xABu8; 2 * 1024 * 1024];
        std::fs::write(&a, &data).unwrap();
        std::fs::write(&b, &data).unwrap();
        assert_eq!(partial_hash(&a), partial_hash(&b));
        assert_eq!(full_hash(&a), full_hash(&b));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn different_content_does_not_collide() {
        let tmp = std::env::temp_dir().join(format!("maclean_dup_test2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        std::fs::write(&a, vec![0xABu8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&b, vec![0xCDu8; 2 * 1024 * 1024]).unwrap();
        assert_ne!(full_hash(&a), full_hash(&b));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn manifest_managed_paths_are_excluded_any_depth() {
        // 止血：site-packages / node_modules / .venv* / .terraform /
        // go/pkg/mod / *.app/Contents 任意层级命中即排除，不依赖 home 前缀。
        for p in [
            "/Users/u/.venv/lib/python3.13/site-packages/pkg/a.bin",
            "/Users/u/proj/node_modules/pkg/b.bin",
            "/Users/u/a/b/c/dist-packages/pkg/c.bin",
            "/Users/u/tools/.venv2/bin/d.bin",
            "/Users/u/ops/.terraform/e.bin",
            "/Users/u/gopath/go/pkg/mod/f.bin",
            "/Users/u/App.app/Contents/Resources/g.bin",
        ] {
            assert!(is_manifest_managed_path(Path::new(p)), "应排除: {}", p);
        }
        for p in [
            "/Users/u/Downloads/a.bin",
            "/Users/u/proj/src/h.bin",
            "/Users/u/.venvista/i.bin", // 前缀 .venv 严格匹配：.venvista 不误伤
        ] {
            assert!(!is_manifest_managed_path(Path::new(p)), "不应误排除: {}", p);
        }
    }

    #[test]
    fn package_bucket_groups_same_package_root() {
        // 提质：同一包根应映射到同一桶；不同包根桶不同；普通文件无桶。
        let a = package_bucket(Path::new(
            "/Users/u/p1/.venv/lib/python3.13/site-packages/x/y.bin",
        ));
        let b = package_bucket(Path::new(
            "/Users/u/p1/.venv/lib/python3.13/site-packages/z/w.bin",
        ));
        assert_eq!(a, b, "同一 .venv 下两份副本应同桶");
        let c = package_bucket(Path::new(
            "/Users/u/p2/venv2/lib/python3.13/site-packages/q.bin",
        ));
        assert_ne!(a, c, "不同 .venv 应不同桶");
        assert!(a.is_some());
        assert_eq!(
            package_bucket(Path::new("/Users/u/Downloads/a.bin")),
            None,
            "普通文件无包根"
        );
    }

    #[test]
    fn find_duplicate_groups_returns_only_duplicates() {
        let tmp = std::env::temp_dir().join(format!("maclean_dup_test3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        let c = tmp.join("c.bin");
        std::fs::write(&a, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&b, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&c, vec![2u8; 2 * 1024 * 1024]).unwrap();
        // A-01：返回按全哈希组分组的 Vec<Vec<PathBuf>>；只有 a/b 成组，c 内容唯一不成组。
        let groups = find_duplicate_groups(vec![a.clone(), b.clone(), c.clone()]);
        let flat: Vec<PathBuf> = groups.into_iter().flatten().collect();
        assert!(flat.contains(&a));
        assert!(flat.contains(&b));
        assert!(!flat.contains(&c));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_duplicate_groups_keeps_hash_groups_separate() {
        // A-01 反向验证：同尺寸 A/B=内容 X、C/D=内容 Y（X≠Y），两个不同内容
        // 的全哈希组必须各自成组。把生产改回 `result.extend(dup)` 扁平化，
        // groups.len() 会变成 1 → 本用例必须变红。
        let tmp =
            std::env::temp_dir().join(format!("maclean_dup_crosshash_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        let c = tmp.join("c.bin");
        let d = tmp.join("d.bin");
        std::fs::write(&a, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&b, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&c, vec![2u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&d, vec![2u8; 2 * 1024 * 1024]).unwrap();

        let groups = find_duplicate_groups(vec![a.clone(), b.clone(), c.clone(), d.clone()]);
        assert_eq!(groups.len(), 2, "两个不同内容的全哈希组必须各自成组");
        for g in &groups {
            let has_x = g.contains(&a) || g.contains(&b);
            let has_y = g.contains(&c) || g.contains(&d);
            assert!(!(has_x && has_y), "不得把内容不同的组扁平合并: {g:?}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn two_different_content_groups_never_cross_contaminate_deletion_set() {
        // A-01 验收：同尺寸两个不同内容组。旧实现把 4 个文件合并成一个 group
        // 只选 1 个 keep，C/D 与 keep 内容不同仍进删除集 → 误删。修复后按组
        // 独立选 keep：C/D 一个都不进 A/B（内容 X）那组的删除集。
        // 反向验证：把 find_duplicate_groups 改回扁平 extend，或把
        // select_keep_per_group 改回「合并后只选一次」，本用例必须变红。
        let tmp = std::env::temp_dir().join(format!("maclean_dup_crossdel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        let c = tmp.join("c.bin");
        let d = tmp.join("d.bin");
        std::fs::write(&a, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&b, vec![1u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&c, vec![2u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&d, vec![2u8; 2 * 1024 * 1024]).unwrap();

        let groups = find_duplicate_groups(vec![a.clone(), b.clone(), c.clone(), d.clone()]);
        let decisions = select_keep_per_group(groups, &tmp);
        assert_eq!(decisions.len(), 2, "两个内容组各自独立选 keep");

        // 不变式：任一删除集成员的内容必须与本组 keep 相同（绝不跨哈希组）。
        for (keep, batch) in &decisions {
            let keep_hash = full_hash(keep).unwrap();
            for p in batch {
                assert_eq!(
                    full_hash(p).unwrap(),
                    keep_hash,
                    "删除集成员 {p:?} 与保留者 {keep:?} 内容不同 → 跨哈希组误合并"
                );
            }
        }

        // 验收字面：内容 X（A/B）那组的删除集里，C/D 一个都不能进。
        let x_hash = full_hash(&a).unwrap();
        let (_, batch_x) = decisions
            .iter()
            .find(|(keep, _)| full_hash(keep).as_deref() == Some(x_hash.as_str()))
            .expect("应存在内容 X 的重复组");
        assert!(!batch_x.contains(&c), "C 不得进 A/B 组删除集");
        assert!(!batch_x.contains(&d), "D 不得进 A/B 组删除集");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn duplicate_scan_skips_user_docs_docker_and_editor_dirs() {
        // 9-30 事故：~/Downloads 用户文档、OrbStack Docker 镜像、各编辑器
        // 扩展组件被当"重复副本"删除。这些位置必须整棵跳过，绝不参与重复判定。
        let tmp = std::env::temp_dir().join(format!("maclean_dup_skip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        for rel in [
            "Downloads",
            "Downloads/myproject/x",
            "OrbStack",
            "OrbStack/docker/images/img/app/src/a.ts",
            ".vscode",
            ".vscode/extensions/e/dist/x.js",
            ".cursor/extensions/e",
            ".codebuddycn/extensions/e",
            ".windsurf/extensions/e",
            ".trae-cn/extensions/e",
            ".workbuddy/blobs/e",
            ".net/CursorPro/e",
        ] {
            let p = tmp.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            let entry = walkdir::WalkDir::new(&p)
                .min_depth(0)
                .max_depth(0)
                .into_iter()
                .next()
                .unwrap()
                .unwrap();
            assert!(should_skip_dir(&entry, &tmp), "应整棵跳过: {}", rel);
        }
        // 普通目录仍参与扫描（回归：不能把正常位置误跳过）
        let keep = tmp.join("keep/x");
        std::fs::create_dir_all(&keep).unwrap();
        let entry = walkdir::WalkDir::new(&keep)
            .min_depth(0)
            .max_depth(0)
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        assert!(!should_skip_dir(&entry, &tmp), "缓存目录不应跳过");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn skip_rel_matches_full_components_only() {
        // P1-1：SKIP_REL 组件级匹配 —— 前缀匹配会误伤（.git 匹配 .gitignore、
        // .net 匹配 .netsomething），组件逐一相等才命中。
        let tmp = std::env::temp_dir().join(format!("maclean_dup_comp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        // 命中（完整组件序列）
        for rel in [
            "Downloads",
            "Downloads/x",
            ".git",
            ".git/config",
            ".net/CursorPro/e",
            "Library/Developer/Xcode/DerivedData",
            "Library/Developer/Xcode/DerivedData/x/y",
            "go/pkg/mod/github.com/x/y",
        ] {
            let p = tmp.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            let entry = walkdir::WalkDir::new(&p)
                .min_depth(0)
                .max_depth(0)
                .into_iter()
                .next()
                .unwrap()
                .unwrap();
            assert!(should_skip_dir(&entry, &tmp), "应命中: {}", rel);
        }
        // 不命中（相似但非相等组件 —— 旧前缀匹配会误伤）
        for rel in [
            ".gitignore",
            ".gitignored-dir",
            ".netsomething",
            ".netx",
            "Library/Developer/Xcode/DerivedDataExtra",
            "go/pkg/modx/y",
            "DownloadsExtra",
        ] {
            let p = tmp.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            let entry = walkdir::WalkDir::new(&p)
                .min_depth(0)
                .max_depth(0)
                .into_iter()
                .next()
                .unwrap()
                .unwrap();
            assert!(!should_skip_dir(&entry, &tmp), "不应命中: {}", rel);
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_root_finds_project_upward_and_stops_at_home() {
        let tmp = std::env::temp_dir().join(format!("maclean_dup_gitroot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("proj/src/data")).unwrap();
        std::fs::create_dir_all(tmp.join("other")).unwrap();
        std::fs::write(tmp.join("proj/.git"), b"").unwrap();
        let home = &tmp;
        let mut cache = HashMap::new();
        let p = tmp.join("proj/src/data/x.ts");
        assert_eq!(
            git_root_cached(&p, home, &mut cache),
            Some(tmp.join("proj")),
            "应向上找到 .git 项目根"
        );
        assert_eq!(
            git_root_cached(&tmp.join("other/y.bin"), home, &mut cache),
            None,
            "无 .git 祖先 → 非项目文件"
        );
        // home 自身边界：即使 home 下有 .git，home 不算项目根
        std::fs::write(tmp.join(".git"), b"").unwrap();
        assert_eq!(
            git_root_cached(&tmp.join("other/z.bin"), home, &mut cache),
            None,
            "home 是边界，不算项目根"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn project_file_is_always_kept_over_outside_copy() {
        // 项目内 1 份 + 项目外 1 份（内容相同）→ 保留项目内的，删项目外的。
        // 历史事故复盘：onlineStudy 21 个数据文件被当"副本"删除 ——
        // 此规则保证项目内文件永不成为被删方。
        let tmp = std::env::temp_dir().join(format!("maclean_dup_projkeep_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join("src/data")).unwrap();
        std::fs::create_dir_all(tmp.join("cache")).unwrap();
        std::fs::write(proj.join(".git"), b"").unwrap();
        let proj_file = proj.join("src/data/data.ts");
        let outside = tmp.join("cache/copy.ts");
        std::fs::write(&proj_file, vec![9u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&outside, vec![9u8; 2 * 1024 * 1024]).unwrap();
        let (keep, batch) =
            select_duplicate_keep(vec![proj_file.clone(), outside.clone()], &tmp).unwrap();
        assert_eq!(keep, proj_file, "项目内文件必须保留");
        assert_eq!(batch, vec![outside], "项目外副本才是可删项");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cross_project_group_is_never_presented() {
        // 两个不同 git 项目各有 1 份相同内容 → 无法判定谁是副本，整组不呈现
        let tmp =
            std::env::temp_dir().join(format!("maclean_dup_crossproj_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let p1 = tmp.join("p1");
        let p2 = tmp.join("p2");
        std::fs::create_dir_all(p1.join("src")).unwrap();
        std::fs::create_dir_all(p2.join("src")).unwrap();
        std::fs::write(p1.join(".git"), b"").unwrap();
        std::fs::write(p2.join(".git"), b"").unwrap();
        let f1 = p1.join("src/data.bin");
        let f2 = p2.join("src/data.bin");
        std::fs::write(&f1, vec![3u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&f2, vec![3u8; 2 * 1024 * 1024]).unwrap();
        assert!(
            select_duplicate_keep(vec![f1, f2], &tmp).is_none(),
            "跨项目重复必须整组不呈现"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn intra_project_duplicates_are_never_presented() {
        // 同一项目内 2 份相同内容（生成物/迁移快照）→ 删任一份都可能破坏
        // 生成链路，整组不呈现
        let tmp =
            std::env::temp_dir().join(format!("maclean_dup_intraproj_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join("a")).unwrap();
        std::fs::create_dir_all(proj.join("b")).unwrap();
        std::fs::write(proj.join(".git"), b"").unwrap();
        let f1 = proj.join("a/gen.sql");
        let f2 = proj.join("b/migration.sql");
        std::fs::write(&f1, vec![5u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&f2, vec![5u8; 2 * 1024 * 1024]).unwrap();
        assert!(
            select_duplicate_keep(vec![f1, f2], &tmp).is_none(),
            "项目内自重复必须整组不呈现"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn outside_only_duplicates_still_cleaned() {
        // 全项目外重复（缓存/下载散落文件）→ 仍正常清理（保留 mtime 最新）
        let tmp = std::env::temp_dir().join(format!("maclean_dup_outside_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("a")).unwrap();
        std::fs::create_dir_all(tmp.join("b")).unwrap();
        let f1 = tmp.join("a/dup.bin");
        let f2 = tmp.join("b/dup.bin");
        std::fs::write(&f1, vec![11u8; 2 * 1024 * 1024]).unwrap();
        std::fs::write(&f2, vec![11u8; 2 * 1024 * 1024]).unwrap();
        let r = select_duplicate_keep(vec![f1.clone(), f2.clone()], &tmp);
        assert!(r.is_some(), "项目外重复应正常清理");
        let (keep, batch) = r.unwrap();
        assert!(keep == f1 || keep == f2, "保留其中一份");
        assert_eq!(batch.len(), 1);
        assert_ne!(batch[0], keep);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// T-020 / T-021：候选收集的三道闸（时间预算、远程快跳、云端占位）。
#[cfg(test)]
mod w2_collect_tests {
    use super::*;
    use std::time::Duration;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "maclean_dup_{tag}_{}_{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 小文件（>= 1KB）能进候选；统计口径自洽（目录数 / 文件数 / 候选数）。
    #[test]
    fn collects_small_files_and_reports_stats() {
        let root = tmpdir("basic");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        for i in 0..5 {
            std::fs::write(root.join(format!("a/f{i}.bin")), vec![7u8; 4096]).unwrap();
        }
        std::fs::write(root.join("a/b/g.bin"), vec![9u8; 4096]).unwrap();

        let budget = DupScanBudget::default().with_min_bytes(1024);
        let got = collect_candidates(&root, &budget, &[]);
        // 除重复文件白名单外，普通 tmp 目录下的 .bin 是否被 safety 放行取决于环境，
        // 因此这里只断言"统计口径自洽"，不假定具体白名单结论。
        assert_eq!(got.stats.files_seen, 6, "6 个普通文件都要被看到");
        assert!(got.stats.dirs_visited >= 2, "至少要走过 a 与 a/b");
        assert_eq!(
            got.stats.candidates as usize,
            got.by_size.values().map(|v| v.len()).sum::<usize>()
        );
        assert!(!got.stats.truncated, "正常目录不该触发时间预算");
        assert_eq!(got.stats.skipped_cloud_stubs, 0);
        // T-020 反面用例：普通本地目录**不许**被当成远程/TCC 整棵剪掉
        assert_eq!(
            got.stats.skipped_remote_dirs,
            0,
            "本地临时目录不该被跳过：{}",
            got.summary_line(&root)
        );

        let line = got.summary_line(&root);
        assert!(line.contains("遍历目录"), "日志必须可读: {line}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 时间预算到点必须收尾（不是"跑完再说"）。
    #[test]
    fn time_budget_stops_the_walk() {
        let root = tmpdir("budget");
        for i in 0..300 {
            let d = root.join(format!("d{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("x.bin"), vec![1u8; 2048]).unwrap();
        }
        // 0 预算：第一次循环就应判定超时（首条 entry 之前）。
        let budget = DupScanBudget::default()
            .with_min_bytes(1024)
            .with_max_duration(Duration::from_millis(0));
        let got = collect_candidates(&root, &budget, &[]);
        assert!(got.stats.truncated, "0ms 预算必须立即收尾并标记不完整");

        // 足够长的预算：同一目录要能完整走完，且 truncated=false（反向验证，
        // 防止"永远 truncated"的假绿）。
        let full = DupScanBudget::default()
            .with_min_bytes(1024)
            .with_max_duration(Duration::from_secs(30));
        let all = collect_candidates(&root, &full, &[]);
        assert!(!all.stats.truncated, "30s 预算下不该截断");
        assert_eq!(all.stats.files_seen, 300);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 根目录是 UNC 路径（网络盘）→ 一次都不进，且计入 skipped_remote_dirs。
    #[test]
    fn unc_root_is_skipped_without_traversal() {
        let root = Path::new(r"\\nas\share\photos");
        let budget = DupScanBudget::default().with_min_bytes(1024);
        let got = collect_candidates(root, &budget, &[]);
        assert_eq!(got.stats.skipped_remote_dirs, 1, "网络盘根目录必须直接跳过");
        assert_eq!(got.stats.dirs_visited, 0, "不得发起任何枚举");
        assert!(got.by_size.is_empty());
        assert!(!got.stats.truncated, "跳过是明确结论，不是'不完整'");
    }

    /// 云端占位（`.name.icloud`）不进候选，也不触发 open。
    #[test]
    fn cloud_stub_files_never_become_candidates() {
        let root = tmpdir("cloudstub");
        // 两个同名占位壳：大小相同、内容相同，正常流程会成为一组重复文件。
        std::fs::write(root.join(".report.pdf.icloud"), vec![5u8; 8192]).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.report.pdf.icloud"), vec![5u8; 8192]).unwrap();

        let budget = DupScanBudget::default().with_min_bytes(1024);
        let got = collect_candidates(&root, &budget, &[]);
        assert_eq!(
            got.stats.skipped_cloud_stubs, 2,
            "两个 iCloud 占位壳都必须被识别为云端占位"
        );
        let total: usize = got.by_size.values().map(|v| v.len()).sum();
        assert_eq!(
            total, 0,
            "占位文件不能进任何大小桶（否则后续会被 open 哈希）"
        );
        assert!(got.summary_line(&root).contains("云端占位"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// .framework / .xcframework 内部文件不得进入重复候选（避免破坏 React
    /// 等 SDK 缓存框架结构），普通缓存重复文件仍正常收集。
    #[test]
    fn framework_bundle_internals_are_never_duplicate_candidates() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME for cache fixture"));
        let root = home.join("Library/Caches").join(format!(
            "maclean_dup_framework_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let framework = root.join("React.xcframework/ios-arm64/React.framework");
        std::fs::create_dir_all(framework.join("Versions/A")).unwrap();
        for path in [
            framework.join("React"),
            framework.join("Versions/A/React"),
        ] {
            std::fs::write(&path, vec![0xAB; 8192]).unwrap();
        }
        std::fs::write(root.join("plain-a.bin"), vec![0xCD; 8192]).unwrap();
        std::fs::write(root.join("plain-b.bin"), vec![0xCD; 8192]).unwrap();

        let budget = DupScanBudget::default().with_min_bytes(1024);
        let got = collect_candidates(&root, &budget, &[]);
        let paths: Vec<&PathBuf> = got.by_size.values().flatten().collect();
        assert_eq!(paths.len(), 2, "只应收集普通缓存文件: {paths:?}");
        assert!(
            paths
                .iter()
                .all(|path| !path.to_string_lossy().contains(".framework")),
            "framework 内部文件不得进入候选: {paths:?}"
        );
        assert!(paths.iter().any(|path| path.ends_with("plain-a.bin")));
        assert!(is_inside_framework_bundle(&framework.join("React")));
        assert!(is_inside_framework_bundle(&framework.join("Versions/A/React")));
        assert!(!is_inside_framework_bundle(&root.join("plain-a.bin")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// M-F2：排序键 —— 内容目录在前，且只认**顶层**同名目录
    ///
    /// 深度相同的 `Documents` 才该插队；某个缓存目录内部恰好也叫 `Documents`
    /// 的不该被当成用户文档。
    #[test]
    fn content_dirs_sort_before_caches() {
        let root = Path::new("/home/u");
        let doc = content_first_rank(Path::new("/home/u/Documents"), root);
        let dl = content_first_rank(Path::new("/home/u/downloads"), root);
        let cache = content_first_rank(Path::new("/home/u/Library"), root);
        assert_eq!(doc.0, 0, "Documents 应排第一档");
        assert_eq!(dl.0, 0, "大小写不敏感");
        assert_eq!(cache.0, 1);
        assert!(doc < cache, "内容目录必须排在 Library 之前");

        // 嵌套的 Documents 不算（只认顶层）
        let nested = content_first_rank(Path::new("/home/u/Library/Documents"), root);
        assert_eq!(nested.0, 1, "嵌套同名目录不该插队");

        // 排序必须可复现：同档按名字
        let a = content_first_rank(Path::new("/home/u/aaa"), root);
        let b = content_first_rank(Path::new("/home/u/zzz"), root);
        assert!(a < b);
    }

    /// M-F2 行为验证（默认口径）：内容目录里的重复**不会**被收上来
    ///
    /// 这是刻意的保守默认 —— 9-30 事故就是 Downloads 里的 docx/pdf/jpg
    /// 被当重复移进废纸篓。放开需要用户显式打开 `dup_scan_user_content`，
    /// 判定本身在 safety::duplicate_candidate_allowed_with 里单测。
    #[test]
    fn user_documents_are_not_scanned_by_default() {
        let root = tmpdir("content_gate");
        let docs = root.join("Documents").join("proj");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.bin"), vec![7u8; 8192]).unwrap();
        std::fs::write(docs.join("b.bin"), vec![7u8; 8192]).unwrap();

        let budget = DupScanBudget::default().with_min_bytes(1024);
        let got = collect_candidates(&root, &budget, &[]);
        let sized = got.by_size.get(&8192).cloned().unwrap_or_default();
        let docs_hits = sized
            .iter()
            .filter(|p| p.to_string_lossy().contains("/Documents/"))
            .count();
        assert_eq!(docs_hits, 0, "默认不得把内容目录纳入重复候选（9-30 事故）");
        assert!(
            got.stats.files_seen >= 2,
            "文件确实被遍历到了，只是被闸门挡在候选之外: {:?}",
            got.stats
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- T-050：真实目录上的判重（Windows CI 也会跑到）----

    /// 造一棵真实目录树：两份 64KB 同内容 + 一份不同内容 + 一份小到
    /// 不该参与的文件，验证"真实目录能出重复组，且组内只含真副本"。
    #[test]
    fn t050_real_directory_yields_duplicate_group() {
        let root = std::env::temp_dir().join(format!("maclean_t050_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("cacheA")).unwrap();
        std::fs::create_dir_all(root.join("cacheB/deep")).unwrap();

        // 64KB，内容可辨（不是全零，避免空文件被当成同内容）
        let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.join("cacheA/blob.bin"), &payload).unwrap();
        std::fs::write(root.join("cacheB/deep/copy.bin"), &payload).unwrap();
        std::fs::write(root.join("cacheB/other.bin"), vec![7u8; 64 * 1024]).unwrap();
        std::fs::write(root.join("cacheA/tiny.bin"), b"x").unwrap();

        // 1) 候选收集：按大小分组，min 抬到 1KB
        let budget = DupScanBudget::default().with_min_bytes(1024);
        let set = collect_candidates(&root, &budget, &[]);
        assert_eq!(set.stats.files_seen, 4, "四份文件都该被看见");
        // 临时目录不在缓存白名单里 → 候选为 0。这是**策略**（9-30 事故后只
        // 清缓存目录），不是判重坏了：下面直接拿真实路径喂哈希层验证判重。
        assert_eq!(
            set.stats.candidates, 0,
            "非缓存目录的文件不得进候选（策略闸门必须生效）"
        );
        let bucket: Vec<std::path::PathBuf> = vec![
            root.join("cacheA/blob.bin"),
            root.join("cacheB/deep/copy.bin"),
            root.join("cacheB/other.bin"),
        ];

        // 2) 全内容哈希：同内容的两个进一组，不同内容的不许混进来
        let groups = find_duplicate_groups(bucket);
        assert_eq!(groups.len(), 1, "只该有一组真重复：{:?}", groups);
        assert_eq!(groups[0].len(), 2);
        let names: Vec<String> = groups[0]
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"blob.bin".to_string()));
        assert!(names.contains(&"copy.bin".to_string()));
        assert!(!names.contains(&"other.bin".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 重复文件哈希阶段必须持续上报进度事件，且百分比位于 58-94 区间，
    /// 避免 GUI 长时间停留在“准备扫描 2%”。
    #[test]
    fn t_progress_reports_for_duplicate_hashing() {
        static CAPTURED: std::sync::Mutex<Vec<(String, u8)>> =
            std::sync::Mutex::new(Vec::new());
        let _ = crate::scanner::progress::set_hook(std::sync::Arc::new(|label: &str, pct: u8| {
            CAPTURED.lock().unwrap().push((label.to_string(), pct));
        }));
        let root = std::env::temp_dir().join(format!(
            "maclean-dup-progress-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let a = root.join("a.bin");
        let b = root.join("b.bin");
        let payload = vec![0x5A; 70 * 1024];
        std::fs::write(&a, &payload).unwrap();
        std::fs::write(&b, &payload).unwrap();
        CAPTURED.lock().unwrap().clear();
        let groups = find_duplicate_groups_with_progress(vec![a, b], 0, 2);
        assert_eq!(groups.len(), 1);
        let events = CAPTURED.lock().unwrap().clone();
        let hash_events: Vec<&(String, u8)> = events
            .iter()
            .filter(|(label, _)| label.contains("正在比对内容"))
            .collect();
        assert!(!hash_events.is_empty(), "哈希阶段必须上报进度: {events:?}");
        assert!(
            hash_events.iter().all(|(_, pct)| (58..=94).contains(pct)),
            "哈希进度应落在 58-94% 区间: {hash_events:?}"
        );
        assert!(
            hash_events
                .iter()
                .any(|(label, _)| label.contains("前缀哈希") || label.contains("全量校验")),
            "进度文案应体现当前阶段: {hash_events:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows 版跳过名单必须能命中家目录下的系统/大户目录，
    /// 且不能误伤普通工作目录（在 macOS 上也能跑，纯字符串判定）。
    #[test]
    fn t050_windows_skip_list_hits_system_dirs_only() {
        assert!(skip_rel_component_hit(
            Path::new("AppData/Local/Temp/a/b.bin"),
            "AppData/Local/Temp"
        ));
        assert!(skip_rel_component_hit(
            Path::new("AppData/Local/Packages/X/LocalCache/c"),
            "AppData/Local/Packages"
        ));
        assert!(!skip_rel_component_hit(
            Path::new("projects/myapp/src/main.rs"),
            "AppData/Local/Temp"
        ));
    }
}
