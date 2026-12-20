//! 磁盘分析器
//!
//! 产出两类结果，供磁盘分析页「大文件 / 大目录」两个视图使用：
//! - **大文件**（[`scan_large_files`]）：递归遍历用户主目录，收集单个体积
//!   ≥ [`LARGE_FILE_THRESHOLD`] 的常规文件（视频 / 磁盘镜像 / 压缩包 / AI 模型 /
//!   安装包等），按类型打 category。这是概览「磁盘大文件」入口的口径。
//! - **大目录**（[`scan_directory`]）：列出主目录直接子项（文件 + 目录）并按
//!   占用排序，Mole / DaisyDisk 式的顶层占用排行。
//!
//! 安全 / 性能：
//! - 大文件递归会尝试进入 Downloads / Documents / Desktop / Movies / Pictures /
//!   Music（个人大文件集中区）；无 TCC 权限时 `read_dir` 直接报错，静默剪枝，
//!   不触发崩溃；`Library` 等系统/应用数据目录整体跳过（归属缓存/应用扫描）。
//! - 一律跳过隐藏目录、包管理/构建/缓存依赖（node_modules / target / .git /
//!   site-packages / go pkg/mod 等），这些属于「智能清理」的范畴，避免淹没列表。
//! - 跳过 .app / .photoslibrary 等 bundle 目录（应用与资源库应走卸载/专门入口）。
//! - 大目录大小走磁盘分析专用的 [`super::dir_size_accurate`]：分层并行 BFS
//!   （rayon）、st_blocks×512 真实占用（APFS 稀疏镜像不虚高）、**不做深度截断**、
//!   单目录 20s 宽松超时 + 黑名单 7 天 TTL 自愈，尽量给出准确体量；个别磁盘忙 /
//!   被占用而无法访问的子树会以 incomplete 如实标注「至少占用」，不再像早期
//!   10s 看门狗实现那样一次偶发卡顿就把整棵大目录判小或永久记 0。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;
#[cfg(test)]
use walkdir::WalkDir;

use super::{
    format_size, has_home, home_dir, sizecache::dir_size_accurate_cached, Recommend, ScanItem,
    ScanResult, Scanner,
};

/// 大文件阈值：单个文件 ≥ 100MB 才计入「大文件」视图
const LARGE_FILE_THRESHOLD: u64 = 100 * 1024 * 1024;

/// 大文件最多保留多少项（IPC 体积与渲染上限，按大小降序截断）
const LARGE_FILE_LIMIT: usize = 200;

/// 最小展示大小（大目录视图）：1MB（小于此值的子项不展示，避免列表过长）
const MIN_DISPLAY_SIZE: u64 = 1024 * 1024;

/// 包管理 / 构建 / 缓存类依赖目录名：大文件视图跳过（归属「智能清理」）
pub(crate) const DEP_CACHE_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    ".cache",
    ".gradle",
    ".m2",
    ".ivy",
    ".nuget",
    "__pycache__",
    "site-packages",
    "venv",
    ".venv",
    "Pods",
    ".yarn",
    ".pnpm-store",
    ".npm",
];

/// 主目录第一层下整体跳过的目录：系统 / 应用数据与 TCC 保护、非个人大文件区。
///
/// 「大文件」递归与「大目录」顶层排行**必须共用这一份规则**。曾经大目录视图
/// 额外排除 Downloads / Documents / Desktop / Movies / Pictures / Music，结果
/// 132.9 GB 的 AI 模型文件（全在 `~/Downloads/...`）能在大文件视图里列出，
/// 其所在的 `~/Downloads`（实测 282G）却连大目录候选都进不去 —— 于是
/// 「大目录合计」比「大文件合计」还小，用户完全找不到占用最大的目录。
fn skip_top_level_dir(name: &str) -> bool {
    matches!(name, "Library" | "Public" | "Applications" | "Sites")
}

/// bundle / 资源库目录后缀：进入后会被拆散成内部文件，且应走卸载/专门入口
pub(crate) fn is_bundle_dir(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".photoslibrary")
        || lower.ends_with(".musiclibrary")
        || lower.ends_with(".tvlibrary")
        || lower.ends_with(".podcastlibrary")
        || lower.ends_with(".aplibrary")
        || lower.ends_with(".fcpbundle")
        || lower.ends_with(".logicx")
        || lower.ends_with(".band")
        || lower.ends_with(".app")
        || lower.ends_with(".xcworkspace")
        || lower.ends_with(".xcodeproj")
        || lower.ends_with(".bundle")
}

/// 大文件递归时，某个目录是否应被剪枝（不进入）。
///
/// - `depth` 为该目录相对扫描根的层级（根自身为 0，直接子项为 1）。
/// - 隐藏目录、依赖/缓存目录、bundle 目录一律跳过；
/// - 第一层额外跳过系统/应用数据目录；
/// - Go 模块缓存 `go/pkg/mod` 按路径跳过（`pkg` 单名太常见，不按名字误伤）。
fn skip_large_file_dir(path: &Path, name: &str, depth: usize, root: &Path) -> bool {
    if name.starts_with('.') {
        return true;
    }
    if depth == 1 && (skip_top_level_dir(name) || is_bundle_dir(name)) {
        return true;
    }
    if DEP_CACHE_DIRS.contains(&name) {
        return true;
    }
    if is_bundle_dir(name) {
        return true;
    }
    // Go 模块缓存：<root>/go/pkg/mod
    if is_go_module_cache_path(path, root) {
        return true;
    }
    false
}

/// `<root>/go/pkg/mod` 及其所有子路径（大文件扫描统一跳过）。
pub(crate) fn is_go_module_cache_path(path: &Path, root: &Path) -> bool {
    if let Ok(rel) = path.strip_prefix(root) {
        let parts: Vec<&str> = rel.iter().filter_map(|s| s.to_str()).collect();
        if parts.len() >= 3 && parts[0] == "go" && parts[1] == "pkg" && parts[2] == "mod" {
            return true;
        }
    }
    false
}

/// 大文件视图与受限根扫描共用的剪枝口径：依赖 / 缓存目录、bundle 目录、
/// Go 模块缓存。`skip_top_level_dir`（主目录第一层跳过 Library 等）是 GUI
/// 大文件专用的口径，不在这里。
pub(crate) fn is_dependency_or_bundle_dir(path: &Path, name: &str, root: &Path) -> bool {
    DEP_CACHE_DIRS.contains(&name) || is_bundle_dir(name) || is_go_module_cache_path(path, root)
}

/// 按扩展名给出大文件的（展示分类, 稳定原因码）。
///
/// GUI 大文件环形图使用展示分类；受限根扫描（MAS）使用同一张扩展名表并
/// 映射到 `large_file.<reason>` 稳定原因码，避免两端各维护一份规则。
pub(crate) fn file_kind(name: &str) -> (&'static str, &'static str) {
    let ext = match name.rsplit_once('.') {
        Some((_, e)) => e.to_lowercase(),
        None => return ("其它", "other"),
    };
    match ext.as_str() {
        // 视频
        "mp4" | "mov" | "mkv" | "avi" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "3gp"
        | "ts" | "rmvb" | "rm" => ("视频", "video"),
        // 音频（MAS 现有原因码集合没有 audio，归入 other 保持已本地化 key 稳定）
        "mp3" | "wav" | "flac" | "ape" | "aac" | "m4a" | "ogg" | "wma" => ("音频", "other"),
        // 磁盘镜像 / 虚拟机
        "dmg" | "iso" | "img" | "qcow2" | "qcow" | "vmdk" | "vdi" | "vhd" | "vhdx" | "raw"
        | "sparseimage" | "sparsebundle" => ("磁盘镜像", "disk_image"),
        // 压缩包
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "lz4" => {
            ("压缩包", "archive")
        }
        // AI / ML 模型权重
        "gguf" | "safetensors" | "onnx" | "pb" | "ckpt" | "pt" | "pth" | "h5" | "hdf5"
        | "tflite" | "ggml" => ("AI模型", "ai_model"),
        // 安装包
        "pkg" | "mpkg" => ("安装包", "installer"),
        // 数据集 / 数据库导出
        "sql" | "db" | "sqlite" | "dump" | "csv" | "parquet" | "arrow" => ("数据集", "data"),
        _ => ("其它", "other"),
    }
}

/// 按扩展名给大文件分类（决定环形图占比与 Badge 类别）
fn file_category(name: &str) -> &'static str {
    file_kind(name).0
}

/// C-06：文件物理占用 `st_blocks×512`。稀疏文件 / APFS 克隆按物理块计，
/// 不按 `md.len()` 逻辑长度虚高（OrbStack 镜像按 len 算 995G、du 实际 22G）。
/// 非 unix 无 `st_blocks`，退回逻辑长度。
#[cfg(test)]
pub(crate) fn physical_size(md: &std::fs::Metadata) -> u64 {
    // T-044：口径统一由 `scan_purpose` 给出（LargeFiles = 物理占用），
    // 这里不再自己写一份 st_blocks 计算，避免两处口径漂移。
    crate::scan_purpose::file_size(crate::scan_purpose::ScanPurpose::LargeFiles, md)
}

/// 递归收集 `root` 下单个文件物理占用 ≥ `threshold` 字节的常规文件（降序、截断）。
///
/// 阈值参数化以便单测用小值快速构造；生产用 [`LARGE_FILE_THRESHOLD`]。
/// C-06：默认走 [`physical_size`]（st_blocks×512）口径，阈值判定与
/// `size_bytes` 用同一个物理值，杜绝「按 len 判、按 blocks 记」的错位。
fn collect_large_files_under(root: &Path, threshold: u64) -> Vec<(PathBuf, u64)> {
    if crate::scanner::fs_guard::is_remote_path(root) {
        return Vec::new();
    }
    let found: std::sync::Mutex<Vec<(PathBuf, u64)>> = std::sync::Mutex::new(Vec::new());
    rayon::scope(|scope| {
        visit_large_dir(scope, root, root.to_path_buf(), 0, threshold, &found);
    });
    let mut out = found
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    out.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
    out.truncate(LARGE_FILE_LIMIT);
    out
}

/// 并行大文件遍历：工作窃取 + 批量目录枚举 + 逐目录看门狗。
///
/// 与旧 WalkDir 串行实现保持同一剪枝口径（隐藏目录、依赖缓存、bundle、go/pkg/mod、
/// 第一层系统目录），但目录枚举与元数据读取合并为一次批量调用，且不再逐文件 stat。
fn visit_large_dir<'scope>(
    scope: &rayon::Scope<'scope>,
    root: &'scope Path,
    dir: PathBuf,
    depth: usize,
    threshold: u64,
    found: &'scope std::sync::Mutex<Vec<(PathBuf, u64)>>,
) {
    let Some(listing) = super::list_dir_members_with_timeout(&dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for member in listing.members {
        if member.is_directory {
            let child_depth = depth + 1;
            let name = member
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if crate::scanner::fs_guard::should_skip_traversal(&member.path) {
                continue;
            }
            if skip_large_file_dir(&member.path, name, child_depth, root) {
                continue;
            }
            subdirs.push(member.path);
        } else if !member.cloud_stub && member.size_bytes >= threshold {
            found
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((member.path, member.size_bytes));
        }
    }
    let Some(inline) = subdirs.pop() else {
        return;
    };
    for child in subdirs {
        scope.spawn(move |inner| {
            visit_large_dir(inner, root, child, depth + 1, threshold, found);
        });
    }
    visit_large_dir(scope, root, inline, depth + 1, threshold, found);
}

/// 遍历核心；`size_fn` 注入大小口径，单测可注入逻辑长度保持确定性
/// （生产入口固定用物理占用，C-06）。
#[cfg(test)]
fn collect_large_files_under_with(
    root: &Path,
    threshold: u64,
    size_fn: fn(&std::fs::Metadata) -> u64,
) -> Vec<(PathBuf, u64)> {
    let mut out: Vec<(PathBuf, u64)> = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // 根自身放行；目录按剪枝规则过滤；文件一律放行（.dmg/.iso 等要保留）
            let depth = e.depth();
            if depth == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let p = e.path();
                // 网络/FUSE 挂载点（如 OrbStack 的 ~/OrbStack NFS）、TCC 容器：
                // 挂载点是真目录、follow_links(false) 挡不住，必须在此显式剪枝，
                // 否则 readdir/stat 全部走网络会把整个大文件扫描永久拖死。
                if crate::scanner::fs_guard::should_skip_traversal(p) {
                    return false;
                }
                let name = e.file_name().to_str().unwrap_or("");
                !skip_large_file_dir(p, name, depth, root)
            } else {
                true
            }
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| match e.metadata() {
            Ok(md) => {
                // 云占位的逻辑大小不代表本地可释放空间，且后续删除/预览可能
                // 触发下载。即使测试注入逻辑长度，也必须在入口排除。
                if super::cloud_stub::is_cloud_stub_metadata(e.path(), &md) {
                    return None;
                }
                let size = size_fn(&md);
                (size >= threshold).then(|| (e.path().to_path_buf(), size))
            }
            _ => None,
        })
        .collect();
    out.sort_by_key(|(_, s)| std::cmp::Reverse(*s));
    out.truncate(LARGE_FILE_LIMIT);
    out
}

/// 大文件视图：扫描用户主目录下的超大单文件
fn scan_large_files(threshold: u64) -> ScanResult {
    let start = Instant::now();
    if !has_home() {
        return ScanResult {
            items: Vec::new(),
            total_size: 0,
            scan_time_ms: 0,
        };
    }
    let home = home_dir();
    let extra_roots = crate::provenance::additional_large_file_scan_roots(&home);
    let res = catch_unwind(AssertUnwindSafe(|| {
        let mut found = collect_large_files_under(&home, threshold);
        for root in &extra_roots {
            // 重定向 Known Folder 可能位于其他盘；仍按同一阈值、剪枝和
            // 物理占用口径枚举，但绝不把整盘/整个 home 注册为删除根。
            found.extend(collect_large_files_under(root, threshold));
        }
        found.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
        found.truncate(LARGE_FILE_LIMIT);
        found
    }))
    .unwrap_or_default();

    crate::log_scan_step(&format!(
        "磁盘分析: 大文件扫描完成, {} 个 ≥{} 文件",
        res.len(),
        format_size(threshold)
    ));

    let mut total_size = 0u64;
    let items: Vec<ScanItem> = res
        .into_iter()
        .map(|(path, size)| {
            total_size += size;
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            let category = file_category(&name);
            let path_str = path.to_string_lossy().to_string();
            // L3 兜底：未登记的虚拟机 / 容器数据（如 ~/Nodes、*.pvm）不猜归属，
            // 也不剥夺删除资格，只把等级抬到 Caution 并写明风险，让用户自己决定。
            let vm_hint = crate::container_tools::vm_like_hint(&path_str);
            let recommend = if vm_hint.is_some() {
                Recommend::Caution
            } else {
                Recommend::Advanced
            };
            let description = match vm_hint {
                Some(hint) => format!("{hint} · {category}文件 · {}", format_size(size)),
                None => format!("{category}文件 · {}", format_size(size)),
            };
            ScanItem {
                batch_mtimes: vec![],
                path: path_str,
                size_bytes: size,
                category: category.to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend,
                description,
                ..Default::default()
            }
        })
        .collect();

    // 统一在结果构造处登记，覆盖 CLI 直接调用 scan_large_files 的路径。
    crate::provenance::register_scan_candidates(
        crate::provenance::ScanOperation::LargeFile,
        items.iter().map(|item| PathBuf::from(&item.path)),
    );

    ScanResult {
        items,
        total_size,
        scan_time_ms: start.elapsed().as_millis() as u64,
    }
}

/// 已知会导致崩溃、极慢或权限问题的目录/文件（大目录视图沿用的历史过滤）
fn is_problematic_path(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".photoslibrary")
        || lower.ends_with(".musiclibrary")
        || lower.ends_with(".tvlibrary")
        || lower.ends_with(".podcastlibrary")
        || lower.ends_with(".aplibrary")
        || lower.ends_with(".fcpbundle")
        || lower.ends_with(".logicx")
        || lower.ends_with(".band")
        || lower.ends_with(".app")
        || lower.ends_with(".xcworkspace")
        || lower.ends_with(".xcodeproj")
        || lower.ends_with(".bundle")
        || lower.ends_with(".pkg")
        || lower.ends_with(".dmg")
        || lower.ends_with(".iso")
}

/// 「大目录」顶层排行的剪枝规则，直接复用大文件递归那份（见
/// [`skip_top_level_dir`] 的注释）。个人数据目录是占用分析的主角，**只读统计**
/// 不触发 TCC 弹窗、也不删除任何东西，没有理由把它们从排行里踢掉。
fn should_skip_home_dir(name: &str) -> bool {
    skip_top_level_dir(name)
}

/// 磁盘分析器扫描器
#[derive(Debug, Clone, Copy)]
pub struct LargeFileScanner {
    /// 单文件阈值（字节）。默认 100MB；CLI 可用 `--large-min-mb` 覆盖。
    pub min_bytes: u64,
}

impl Default for LargeFileScanner {
    fn default() -> Self {
        Self {
            min_bytes: LARGE_FILE_THRESHOLD,
        }
    }
}

impl LargeFileScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// 自定义阈值（低于 1MB 会被抬到 1MB，避免把整棵主目录都扫成"大文件"）
    pub fn with_min_bytes(min_bytes: u64) -> Self {
        Self {
            min_bytes: min_bytes.max(1024 * 1024),
        }
    }
}

impl Scanner for LargeFileScanner {
    /// 扫描用户主目录：先递归收集超大单文件（大文件视图），再列出主目录直接
    /// 子项占用排行（大目录视图）。前端以 `category == "目录"` 区分两组。
    fn scan(&self) -> ScanResult {
        if !has_home() {
            return ScanResult {
                items: Vec::new(),
                total_size: 0,
                scan_time_ms: 0,
            };
        }
        let start = Instant::now();
        let home = home_dir();
        // CORE-10：用户数据目录（Downloads / Desktop / Documents / 项目根）
        // 不是常驻准入根，只有本类目扫描时才声明 —— 谁枚举谁声明，
        // 且删除仍要求用户在大文件视图里主动勾选。
        crate::provenance::register_large_file_roots(&home);

        // 大文件（递归单文件，按类型分类；放在前，默认视图）
        let mut result = scan_large_files(self.min_bytes);
        // 大目录（主目录直接子项占用排行，category 恒为「目录」/「文件」）
        let dirs = scan_directory(&home);

        let file_total = result.total_size;
        result.items.extend(dirs.items);
        // 注意：大文件已包含在某些大目录内，两组 total 不可相加展示；前端各视图
        // 分别按自身列表求和。这里 total_size 仅给可能的调试/日志使用。
        result.total_size = file_total;
        // D-06：磁盘分析收尾把 dir_size_accurate_cached 累积的 put 落盘，
        // 否则「持久化增量体积缓存」进程退出即丢，标题承诺的增量缓存从不写盘。
        crate::scanner::sizecache::flush();
        result.scan_time_ms = start.elapsed().as_millis() as u64;
        result
    }
}

/// 扫描指定目录下的所有子项（文件 + 目录），按大小降序排列
///
/// 这是磁盘分析器的核心函数。对当前目录的每个子项：
/// - 文件：直接获取大小
/// - 目录：递归计算大小（带超时保护）
///
/// 结果按大小降序排列，便于用户快速定位占用空间的目录/文件。
pub fn scan_directory(path: &Path) -> ScanResult {
    catch_unwind(AssertUnwindSafe(|| scan_directory_impl(path))).unwrap_or_else(|_| ScanResult {
        items: Vec::new(),
        total_size: 0,
        scan_time_ms: 0,
    })
}

/// 大目录只读占用的结构化结果（供 MAS 等只需要体积/完整性、不需要文案的调用方）。
#[derive(Debug, Clone)]
pub struct DirectoryUsage {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub is_dir: bool,
    pub incomplete: bool,
}

/// 与 [`scan_directory`] 相同口径的结构化目录占用（不登记删除来源凭证）。
pub fn scan_directory_usage(path: &Path) -> Vec<DirectoryUsage> {
    catch_unwind(AssertUnwindSafe(|| {
        let mut entries: Vec<DirectoryUsage> = collect_directory_entries(path)
            .into_iter()
            .map(|(path, size, is_dir, incomplete)| DirectoryUsage {
                name: path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .to_string(),
                path,
                size_bytes: size,
                is_dir,
                incomplete,
            })
            .collect();
        entries.sort_by(|a, b| {
            b.size_bytes
                .cmp(&a.size_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        entries
    }))
    .unwrap_or_default()
}

/// 并行统计 `path` 的直接子项：(路径, 大小, 是否目录, 是否统计不完整)。
fn collect_directory_entries(path: &Path) -> Vec<(PathBuf, u64, bool, bool)> {
    crate::log_scan_step(&format!("磁盘分析: 扫描目录 {}", path.display()));

    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    // 收集所有子项路径
    let paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            // 跳过隐藏文件/目录（以 . 开头）
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if name.starts_with('.') {
                    return false;
                }
                // 如果是主目录的直接子项，跳过 TCC 保护目录
                if path == home_dir().as_path() && should_skip_home_dir(name) {
                    return false;
                }
                // 跳过问题 bundle
                if is_problematic_path(name) {
                    return false;
                }
            }
            true
        })
        .collect();

    crate::log_scan_step(&format!("磁盘分析: {} 个子项待计算", paths.len()));

    // 并行计算每个子项的大小。大目录走「尽力准确」统计（无深度截断 + 20s 宽松
    // 超时 + 黑名单兜底/自愈），返回 incomplete 标记部分未能访问的子树。
    paths
        .par_iter()
        .filter_map(|path| {
            let is_dir = path.is_dir();

            let (size, incomplete) = catch_unwind(AssertUnwindSafe(|| {
                if is_dir {
                    // 只读大目录占用：未变化目录命中持久化缓存秒回，变化子树才重算。
                    dir_size_accurate_cached(path)
                } else {
                    (path.symlink_metadata().map(|m| m.len()).unwrap_or(0), false)
                }
            }))
            // 统计过程 panic（极端 IO 异常）：当作不完整，避免给出误导性精确值
            .unwrap_or((0, true));

            Some((path.clone(), size, is_dir, incomplete))
        })
        .filter(|(_, size, _, _)| *size >= MIN_DISPLAY_SIZE)
        .collect()
}

fn scan_directory_impl(path: &Path) -> ScanResult {
    let start = Instant::now();
    let sized = collect_directory_entries(path);
    let total_size: u64 = sized.iter().map(|(_, s, _, _)| *s).sum();
    let mut items = Vec::new();

    for (path, size, is_dir, incomplete) in sized {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();

        let category = if is_dir { "目录" } else { "文件" };

        // 只登记大文件分析范围内、本次实际进入结果列表的顶层对象；子内容
        // 不是独立删除候选。任意 CLI 目录/系统目录不会因调用 scan_directory
        // 而获得来源凭证，仍由安全闸按原策略拒绝。
        let home = home_dir();
        let is_home_top_level = path.parent() == Some(home.as_path());
        let in_known_folder = crate::provenance::additional_large_file_scan_roots(&home)
            .iter()
            .any(|root| path.starts_with(root));
        if is_home_top_level
            || crate::provenance::is_within_large_file_scan_root(&path)
            || in_known_folder
        {
            crate::provenance::register_scan_candidates(
                crate::provenance::ScanOperation::LargeDirectory,
                [&path],
            );
        }

        let description = if is_dir {
            if incomplete {
                format!(
                    "📁 {} — 至少 {}（部分内容磁盘忙或被占用、暂时无法访问，真实占用可能更大）",
                    name,
                    format_size(size)
                )
            } else {
                format!("📁 {} — {}（展开可查看下级占用）", name, format_size(size))
            }
        } else {
            format!("📄 {} — {}", name, format_size(size))
        };

        items.push(ScanItem {
            batch_mtimes: vec![],
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: category.to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Advanced,
            description,
            ..Default::default()
        });
    }

    // 按大小降序排列
    items.sort_by_key(|a| std::cmp::Reverse(a.size_bytes));

    crate::log_scan_step(&format!(
        "磁盘分析: 完成, {} 项, 总计 {}",
        items.len(),
        super::format_size(total_size)
    ));

    let scan_time_ms = start.elapsed().as_millis() as u64;

    ScanResult {
        items,
        total_size,
        scan_time_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 单测注入的逻辑长度口径（生产入口用 `physical_size`，C-06）。
    fn logical_size(md: &std::fs::Metadata) -> u64 {
        md.len()
    }

    /// 临时目录 guard：drop 时递归清理，避免污染
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p =
                std::env::temp_dir().join(format!("maclean_large_test_{}_{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            TmpDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
        /// 相对 root 写入指定字节数的文件
        fn put(&self, rel: &str, bytes: usize) {
            let f = self.0.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, vec![b'x'; bytes]).unwrap();
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_file_category() {
        assert_eq!(file_category("movie.MKV"), "视频");
        assert_eq!(file_category("a.mp4"), "视频");
        assert_eq!(file_category("disk.dmg"), "磁盘镜像");
        assert_eq!(file_category("vm.qcow2"), "磁盘镜像");
        assert_eq!(file_category("bundle.zip"), "压缩包");
        assert_eq!(file_category("model.gguf"), "AI模型");
        assert_eq!(file_category("weights.safetensors"), "AI模型");
        assert_eq!(file_category("setup.pkg"), "安装包");
        assert_eq!(file_category("dump.sql"), "数据集");
        assert_eq!(file_category("weird"), "其它");
        assert_eq!(file_category("noext"), "其它");
    }

    #[test]
    fn test_skip_dir_rules() {
        let root = PathBuf::from("/home/tester");
        // 第一层系统/应用数据目录
        assert!(skip_large_file_dir(
            &root.join("Library"),
            "Library",
            1,
            &root
        ));
        assert!(skip_large_file_dir(
            &root.join("Applications"),
            "Applications",
            1,
            &root
        ));
        // 非保护的第一层普通目录进入
        assert!(!skip_large_file_dir(
            &root.join("Projects"),
            "Projects",
            1,
            &root
        ));
        // 任意深度隐藏目录
        assert!(skip_large_file_dir(
            &root.join("a/.cache"),
            ".cache",
            2,
            &root
        ));
        // 依赖/缓存目录
        assert!(skip_large_file_dir(
            &root.join("p/node_modules"),
            "node_modules",
            2,
            &root
        ));
        assert!(skip_large_file_dir(&root.join("p/.git"), ".git", 3, &root));
        // bundle 目录
        assert!(skip_large_file_dir(&root.join("X.app"), "X.app", 1, &root));
        // Go 模块缓存按路径剪枝，普通名为 pkg 的目录不误伤
        assert!(skip_large_file_dir(
            &root.join("go/pkg/mod"),
            "mod",
            3,
            &root
        ));
        assert!(!skip_large_file_dir(
            &root.join("Projects/pkg"),
            "pkg",
            2,
            &root
        ));
    }

    #[test]
    fn test_collect_large_files_threshold_and_prune() {
        let tmp = TmpDir::new();
        let root = tmp.path();
        // 达标文件（threshold=5，下面用字节数精确控制）
        tmp.put("a/big.mkv", 10);
        tmp.put("sub/deep/model.gguf", 8);
        tmp.put("installer.dmg", 9); // 磁盘镜像文件必须保留
                                     // 低于阈值
        tmp.put("small.txt", 2);
        // 应被剪枝的目录内，即使有大文件也不出现
        tmp.put("node_modules/pkg/big.mkv", 10);
        tmp.put(".hidden/big.mkv", 10);
        tmp.put("Foo.app/Contents/MacOS/big.mkv", 10);
        tmp.put("go/pkg/mod/cache/x.zip", 10);
        tmp.put("Library/Caches/big.mkv", 10);

        // 注入逻辑长度口径保持小文件用例确定性；生产入口用物理占用（C-06）。
        let got = collect_large_files_under_with(root, 5, logical_size);
        // 相对路径统一成 POSIX 分隔符：Windows 的 `strip_prefix` 结果用 `\`，
        // 断言里写 "a/big.mkv" 会因为平台分隔符不同而假红。
        let names: Vec<String> = got
            .iter()
            .map(|(p, _)| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        assert!(
            names.contains(&"a/big.mkv".to_string()),
            "应包含深层视频: {names:?}"
        );
        assert!(names.contains(&"sub/deep/model.gguf".to_string()));
        assert!(
            names.contains(&"installer.dmg".to_string()),
            ".dmg 是文件应保留: {names:?}"
        );
        assert!(!names.iter().any(|n| n.contains("small.txt")));
        assert!(
            !names.iter().any(|n| n.contains("node_modules")),
            "依赖目录应剪枝: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with(".hidden")),
            "隐藏目录应剪枝: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("Foo.app")),
            "bundle 应剪枝: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("go/pkg/mod")),
            "go mod 缓存应剪枝: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("Library")),
            "Library 应剪枝: {names:?}"
        );

        // 按大小降序
        let sizes: Vec<u64> = got.iter().map(|(_, s)| *s).collect();
        let mut sorted = sizes.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(sizes, sorted, "应按大小降序: {sizes:?}");
        assert_eq!(got.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn sparse_file_is_judged_by_physical_blocks_not_logical_length() {
        // C-06：稀疏文件逻辑长度 1GB、物理只占 1 个块。生产入口必须按
        // st_blocks×512 判定，不能按 md.len() 把它虚高成"大文件"。
        // 反向验证：把 collect_large_files_under 的 size_fn 从 physical_size
        // 改回 |md| md.len()，稀疏文件会被计入 → 本用例变红。
        use std::io::{Seek, SeekFrom, Write};
        let tmp = TmpDir::new();
        let root = tmp.path();
        let sparse = root.join("sparse.img");
        let mut f = fs::File::create(&sparse).unwrap();
        f.seek(SeekFrom::Start((1 << 30) - 1)).unwrap();
        f.write_all(&[1u8]).unwrap();
        drop(f);

        let md = fs::metadata(&sparse).unwrap();
        assert_eq!(md.len(), 1 << 30, "构造的应是逻辑 1GB 的稀疏文件");
        assert!(
            physical_size(&md) < 16 * 1024 * 1024,
            "稀疏文件物理占用应远小于逻辑长度，实际 {}",
            physical_size(&md)
        );

        let got = collect_large_files_under(root, 16 * 1024 * 1024);
        assert!(
            !got.iter().any(|(p, _)| p == &sparse),
            "稀疏文件不得按逻辑长度计入大文件: {got:?}"
        );
    }

    #[test]
    fn icloud_named_placeholders_never_become_large_file_candidates() {
        let tmp = TmpDir::new();
        fs::write(tmp.path().join(".large-backup.zip.icloud"), vec![7u8; 8192]).unwrap();
        fs::write(tmp.path().join("ordinary.zip"), vec![7u8; 8192]).unwrap();
        let got = collect_large_files_under_with(tmp.path(), 1024, logical_size);
        assert_eq!(got.len(), 1, "只有普通文件可进入大文件候选: {got:?}");
        assert!(got[0].0.ends_with("ordinary.zip"));
    }

    #[test]
    fn production_fast_path_collects_large_files_and_prunes_dependencies() {
        let tmp = TmpDir::new();
        let root = tmp.path();
        tmp.put("workspace/medium.bin", 2 * 1024 * 1024);
        tmp.put("workspace/large.bin", 3 * 1024 * 1024);
        tmp.put("workspace/node_modules/pkg/large.bin", 2 * 1024 * 1024);
        tmp.put("workspace/target/debug/large.bin", 2 * 1024 * 1024);
        tmp.put("Library/Caches/large.bin", 2 * 1024 * 1024);

        let got = collect_large_files_under(root, 1024 * 1024);
        let names: Vec<String> = got
            .iter()
            .map(|(path, _)| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "workspace/large.bin".to_string(),
                "workspace/medium.bin".to_string()
            ],
            "应按物理占用降序收集并剪掉依赖/缓存目录"
        );
    }

    #[test]
    fn disk_scan_finalizer_wires_sizecache_flush() {
        // D-06：钉住 LargeFileScanner::scan 收尾确实调用 sizecache::flush()。
        // 按 `\nmod tests` 切出生产段再断言调用表达式，避免整文件字符串被
        // 测试模块里的同名字符串蒙混（H-02 的正确切法）。
        let src = include_str!("large_files.rs");
        let production = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            production.contains("crate::scanner::sizecache::flush()"),
            "磁盘分析 scan 收尾必须调用 flush()，否则持久化增量缓存从不落盘"
        );
    }

    #[test]
    fn c10_registered_large_file_root_passes_delete_gate_and_really_deletes() {
        // 验收「修口径没把功能改死」：模拟 scan() 声明根之后的完整删除链，
        // 走真实的删除前闸门，并真的删掉一个临时文件。
        //
        // 这里刻意不碰 NSFileManager 废纸篓：macOS 的 large-files 删除恒走
        // 系统回收 API，会把文件写进**用户真实** ~/.Trash 且可能弹授权窗，
        // 不适合在测试里制造副作用。闸门放行后用 remove_file 验证可删性。
        let home = std::env::temp_dir().join(format!("maclean_c10_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dl = home.join("Downloads");
        std::fs::create_dir_all(&dl).unwrap();
        let big = dl.join("big.bin");
        std::fs::write(&big, vec![0xABu8; 4096]).unwrap();

        crate::provenance::register_large_file_roots(&home);
        assert!(
            crate::provenance::is_vetted(&big),
            "按需注册后大文件路径应通过来源准入"
        );
        let request = || {
            crate::ops::sanitize_before_delete(
                vec![(big.to_string_lossy().into_owned(), "大文件".to_string())],
                false,
            )
        };
        let (root_only_allowed, root_only_rejected) = request();
        assert!(
            root_only_allowed.is_empty() && root_only_rejected.len() == 1,
            "扫描根只描述枚举范围，不能单独授权任意子文件: {root_only_allowed:?}"
        );

        // 模拟 LargeFileScanner 对实际进入结果列表的对象登记精确候选。
        assert_eq!(
            crate::provenance::register_scan_candidates(
                crate::provenance::ScanOperation::LargeFile,
                [&big],
            ),
            1
        );
        let (allowed, rejected) = request();
        assert!(
            rejected.is_empty(),
            "实际扫描产出的大文件不该被删除前闸门拦下: {rejected:?}"
        );
        assert_eq!(allowed.len(), 1, "删除清单必须包含这个大文件");
        std::fs::remove_file(&big).unwrap();
        assert!(!big.exists(), "闸门放行后文件应可被真实删除");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn c10_large_file_scan_declares_its_own_roots() {
        // CORE-10：用户数据根已从常驻标准表移出，必须由本扫描器按需声明。
        // 反向验证：删掉这行调用，clean --tab large-files 会在第 8 层被
        // fail-closed 全拦下，这条断言必须变红。
        let src = include_str!("large_files.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            prod.contains("crate::provenance::register_large_file_roots(&home)"),
            "LargeFileScanner::scan 没有按需声明用户数据准入根"
        );
    }

    #[test]
    fn both_views_share_the_same_top_level_pruning() {
        // 回归：大目录视图曾额外排除 Downloads / Documents / Desktop /
        // Movies / Pictures / Music，与大文件递归的剪枝规则漂移 —— 于是
        // ~/Downloads 下 132.9 GB 的 AI 模型在大文件视图可见，其所在的
        // ~/Downloads（实测 282G）却连大目录候选都进不去。
        // 反向 mutation：把 "Downloads" 加回 should_skip_home_dir 的
        // matches! 列表，本用例必须变红。
        for name in [
            "Downloads",
            "Documents",
            "Desktop",
            "Movies",
            "Pictures",
            "Music",
            "Library",
            "Public",
            "Applications",
            "Sites",
            "Projects",
            "go",
            "tmp",
        ] {
            assert_eq!(
                should_skip_home_dir(name),
                skip_top_level_dir(name),
                "两个视图对顶层目录 {name} 的剪枝必须一致"
            );
        }
        assert!(
            !should_skip_home_dir("Downloads"),
            "Downloads 必须参与占用排行"
        );
        assert!(should_skip_home_dir("Library"), "系统/应用数据仍归智能清理");
    }

    #[test]
    fn large_files_parent_directory_is_in_ranking_and_not_smaller() {
        // 行为级不变量：同一棵树下，大文件所在的顶层目录必须出现在大目录
        // 排行里，且目录占用不小于其中任何一个大文件。
        let tmp = TmpDir::new();
        tmp.put("Downloads/models/big.bin", 3 * 1024 * 1024);
        tmp.put("Downloads/small.txt", 16);
        let files = collect_large_files_under_with(tmp.path(), 1024 * 1024, logical_size);
        assert_eq!(files.len(), 1, "应只收集到 1 个大文件: {files:?}");
        let dirs = scan_directory(tmp.path());
        let parent = dirs
            .items
            .iter()
            .find(|i| i.path.ends_with("Downloads"))
            .unwrap_or_else(|| panic!("大文件所在目录必须出现在排行里: {:?}", dirs.items));
        assert!(
            parent.size_bytes >= files[0].1,
            "目录占用 {} 不应小于其中的大文件 {}",
            parent.size_bytes,
            files[0].1
        );
    }
}
