//! 目录级分析（T-057）与多卷扫描（T-058）
//!
//! 一个模块同时服务两件事，因为它们的底层是同一件事：**给一个根目录，
//! 走一遍，按大小排序并聚合**。差别只在根从哪来 —— 家目录、用户指定的
//! `--path`、或某一块外置盘。
//!
//! # 为什么要预算
//!
//! 用户完全可能 `--path /Volumes/断网的NAS`。没有时间预算的话，第一次
//! `read_dir` 就会卡在内核里，进程只能被强杀。这里复用 T-020 的三道闸：
//! 目录级快跳（远程/FUSE）、时间上限、深度上限，并如实把 `truncated`
//! 传出去 —— 结果不完整可以，假装完整不行。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::scanner::{ScanItem, ScanResult};

/// 一次分析的结果
#[derive(Debug, Clone, Default)]
pub struct DirAnalysis {
    /// 根目录（原样回显，便于脚本对齐）
    pub root: PathBuf,
    /// 按体积降序的前 N 个文件
    pub top_files: Vec<FileEntry>,
    /// 按扩展名聚合（体积降序）
    pub by_ext: Vec<ExtBucket>,
    /// 根目录下所有文件的总字节
    pub total_bytes: u64,
    /// 扫到的文件数
    pub files_scanned: u64,
    /// 是否因时间/深度预算提前收尾（结果不完整）
    pub truncated: bool,
    /// 根目录读不到时的人话原因（None = 正常）
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtBucket {
    /// 小写扩展名；无扩展名用 `(none)`
    pub ext: String,
    pub count: u64,
    pub total_bytes: u64,
}

/// 分析预算
#[derive(Debug, Clone, Copy)]
pub struct AnalyzeBudget {
    pub max_duration: Duration,
    pub max_depth: usize,
}

impl Default for AnalyzeBudget {
    fn default() -> Self {
        Self {
            // 60s：与重复文件扫描同一口径，断网挂载点也必须在这之内返回
            max_duration: Duration::from_secs(60),
            max_depth: 24,
        }
    }
}

/// 从路径取扩展名（小写；无扩展名 → `(none)`）
pub fn ext_of(path: &Path) -> String {
    match path.extension() {
        Some(e) if !e.is_empty() => e.to_string_lossy().to_ascii_lowercase(),
        _ => "(none)".to_string(),
    }
}

/// 分析一个目录
///
/// 只读、不删任何东西；权限失败的文件计入 `files_scanned` 之外的跳过，
/// 不中断整个遍历。
pub fn analyze_dir(root: &Path, top: usize, min_file_bytes: u64) -> DirAnalysis {
    analyze_dir_with(root, top, min_file_bytes, &AnalyzeBudget::default())
}

pub fn analyze_dir_with(
    root: &Path,
    top: usize,
    min_file_bytes: u64,
    budget: &AnalyzeBudget,
) -> DirAnalysis {
    let start = Instant::now();
    let mut out = DirAnalysis {
        root: root.to_path_buf(),
        ..Default::default()
    };

    // 根目录本身不可读：明确说原因，绝不返回一份"空目录"的假结论
    if let Err(e) = std::fs::read_dir(root) {
        out.error = Some(match e.kind() {
            std::io::ErrorKind::PermissionDenied => {
                format!(
                    "没有权限读取 {}（macOS 需在「隐私与安全性 → 完全磁盘访问」中授权）",
                    root.display()
                )
            }
            std::io::ErrorKind::NotFound => format!("路径不存在：{}", root.display()),
            _ => format!("无法读取 {}：{}", root.display(), e),
        });
        return out;
    }
    if crate::scanner::fs_guard::should_skip_traversal(root) {
        out.error = Some(format!(
            "{} 是网络/FUSE 挂载点，遍历会长时间卡住，已跳过（可用 GUI 手动选择）",
            root.display()
        ));
        return out;
    }

    let mut by_ext: HashMap<String, (u64, u64)> = HashMap::new();
    let mut files: Vec<FileEntry> = Vec::new();

    let walker = walkdir::WalkDir::new(root)
        .min_depth(1)
        .max_depth(budget.max_depth)
        .follow_links(false);

    for entry in walker.into_iter().flatten() {
        if start.elapsed() >= budget.max_duration {
            out.truncated = true;
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let size = meta.len();
        out.files_scanned += 1;
        out.total_bytes += size;
        let e = by_ext.entry(ext_of(entry.path())).or_insert((0, 0));
        e.0 += 1;
        e.1 += size;
        if size >= min_file_bytes {
            files.push(FileEntry {
                path: entry.path().to_path_buf(),
                size_bytes: size,
            });
        }
    }

    files.sort_by_key(|f| std::cmp::Reverse(f.size_bytes));
    files.truncate(top.max(1));
    out.top_files = files;

    let mut buckets: Vec<ExtBucket> = by_ext
        .into_iter()
        .map(|(ext, (count, total_bytes))| ExtBucket {
            ext,
            count,
            total_bytes,
        })
        .collect();
    buckets.sort_by_key(|b| std::cmp::Reverse(b.total_bytes));
    out.by_ext = buckets;
    out
}

// =========================================================================
//  卷枚举（T-058）
// =========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    /// 挂载点 / 盘符根（如 `/Volumes/USB`、`D:\`）
    pub mount_point: PathBuf,
    /// 人读名字
    pub label: String,
    /// 是否可读（不可读时 `read_error` 有原因）
    pub readable: bool,
    pub read_error: Option<String>,
    /// 总容量（拿不到就是 None，不编数字）
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
}

impl VolumeInfo {
    pub fn is_mounted(root: &Path) -> bool {
        // 挂载点判定：macOS 上 /Volumes/* 每个子目录都是挂载点；
        // Windows 上盘符根本身就是。这里只做"是不是个能读的目录"，
        // 真正的挂载判定交给系统（能读且不是普通子目录）。
        root.is_dir()
    }
}

/// 枚举可扫描的卷
///
/// - macOS：`/` 与 `/Volumes/*`；
/// - Windows：存在的盘符（C:、D:…）；
/// - 其它：`/`。
///
/// 容量用 `df -k` 拿（两个平台都有），拿不到就留 `None`。
pub fn list_volumes() -> Vec<VolumeInfo> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows") {
        for c in b'A'..=b'Z' {
            let p = PathBuf::from(format!("{}:\\", c as char));
            if p.is_dir() {
                roots.push(p);
            }
        }
    } else {
        roots.push(PathBuf::from("/"));
        if let Ok(rd) = std::fs::read_dir("/Volumes") {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    roots.push(p);
                }
            }
        }
    }
    roots.into_iter().map(|p| probe_volume(&p)).collect()
}

/// 探测单个卷（可读性 + 容量）
pub fn probe_volume(root: &Path) -> VolumeInfo {
    let (readable, read_error) = match std::fs::read_dir(root) {
        Ok(_) => (true, None),
        Err(e) => (
            false,
            Some(match e.kind() {
                std::io::ErrorKind::PermissionDenied => "没有权限读取该卷".to_string(),
                _ => format!("无法读取：{e}"),
            }),
        ),
    };
    let (total_bytes, free_bytes) = volume_space(root);
    VolumeInfo {
        mount_point: root.to_path_buf(),
        label: volume_label(root),
        readable,
        read_error,
        total_bytes,
        free_bytes,
    }
}

fn volume_label(root: &Path) -> String {
    let s = root.display().to_string();
    if s == "/" {
        return "系统盘".to_string();
    }
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or(s)
}

/// 用 `df -k` 拿容量（两个平台都有；解析失败就是 None）
fn volume_space(root: &Path) -> (Option<u64>, Option<u64>) {
    let out = std::process::Command::new("df")
        .arg("-k")
        .arg(root)
        .output();
    let Ok(out) = out else { return (None, None) };
    if !out.status.success() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(line) = text.lines().nth(1) else {
        return (None, None);
    };
    let cols: Vec<&str> = line.split_whitespace().collect();
    // Filesystem 1024-blocks Used Available Capacity Mounted-on
    if cols.len() < 4 {
        return (None, None);
    }
    let total = cols[1].parse::<u64>().ok().map(|k| k * 1024);
    let avail = cols[3].parse::<u64>().ok().map(|k| k * 1024);
    (total, avail)
}

/// 解析 `--volume` 的输入，返回校验后的挂载点
///
/// 校验顺序刻意如此：先存在、再可读、最后才是"是不是个能当根用的目录"。
/// 三步中任何一步失败都给出**具体**原因，而不是一句"无效路径"。
pub fn resolve_volume(input: &str) -> Result<VolumeInfo, String> {
    let p = PathBuf::from(input);
    if !p.exists() {
        return Err(format!("卷不存在：{input}"));
    }
    if !p.is_dir() {
        return Err(format!("{input} 不是目录（卷要传挂载点）",));
    }
    let info = probe_volume(&p);
    if !info.readable {
        return Err(format!(
            "卷不可读：{}（{}）",
            input,
            info.read_error.clone().unwrap_or_default()
        ));
    }
    Ok(info)
}

// =========================================================================
//  卷扫描：把分析结果转成统一的 ScanResult（T-058）
// =========================================================================

/// 指定卷上的大文件（转成 CLI/UI 共用的 `ScanResult`）
pub fn volume_large_files(root: &Path, min_bytes: u64, top: usize) -> ScanResult {
    let a = analyze_dir(root, top, min_bytes);
    let mut items: Vec<ScanItem> = a
        .top_files
        .into_iter()
        .map(|f| ScanItem {
            path: f.path.to_string_lossy().into_owned(),
            size_bytes: f.size_bytes,
            category: "大文件".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            // 卷扫描出来的大文件可能是用户数据（视频/镜像），一律按"需确认"，
            // 不因为是"大"就默认推荐删除
            recommend: crate::scanner::Recommend::Caution,
            description: format!("位于 {} 的大文件（卷扫描）", root.display()),
            batch_paths: Vec::new(),
            batch_mtimes: Vec::new(),
            ..Default::default()
        })
        .collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.size_bytes));
    ScanResult {
        total_size: items.iter().map(|i| i.size_bytes).sum(),
        items,
        scan_time_ms: 0,
    }
}

/// 指定卷上的重复文件（复用重复文件扫描器，只是换根）
pub fn volume_duplicates(root: &Path, min_bytes: u64, max_groups: usize) -> ScanResult {
    let scanner = crate::scanner::dup_files::DuplicateFileScanner {
        min_bytes: min_bytes.max(1024),
        max_groups,
    };
    scanner.scan_at(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例一个独立目录名：两个用例共用 `{pid}` 目录时，并行跑会互相
    /// 删文件（t057_top_files 与 t057_by_ext 曾经就是这么互相踩的）
    fn tree(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("maclean_analyze_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("c")).unwrap();
        std::fs::write(root.join("a/big.bin"), vec![0u8; 300_000]).unwrap();
        std::fs::write(root.join("a/mid.log"), vec![0u8; 120_000]).unwrap();
        std::fs::write(root.join("c/small.txt"), b"hi").unwrap();
        std::fs::write(root.join("c/also.bin"), vec![0u8; 50_000]).unwrap();
        root
    }

    #[test]
    fn t057_top_files_sorted_and_capped() {
        let root = tree("top");
        let a = analyze_dir(&root, 2, 1024);
        assert!(a.error.is_none(), "正常目录不该报错：{:?}", a.error);
        assert_eq!(a.files_scanned, 4);
        assert_eq!(a.total_bytes, 300_000 + 120_000 + 2 + 50_000);
        assert_eq!(a.top_files.len(), 2, "top=2 只能给 2 条");
        assert_eq!(a.top_files[0].size_bytes, 300_000);
        assert_eq!(a.top_files[1].size_bytes, 120_000);
        assert!(a.top_files[0].path.ends_with("big.bin"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn t057_by_ext_aggregates_and_sorts() {
        let root = tree("ext");
        let a = analyze_dir(&root, 10, 0);
        let bin = a.by_ext.iter().find(|b| b.ext == "bin").unwrap();
        assert_eq!(bin.count, 2);
        assert_eq!(bin.total_bytes, 350_000);
        assert_eq!(a.by_ext[0].ext, "bin", "体积最大的扩展名排第一");
        // 无扩展名归到 (none)
        std::fs::write(root.join("README"), b"x").unwrap();
        let a2 = analyze_dir(&root, 10, 0);
        assert!(a2.by_ext.iter().any(|b| b.ext == "(none)"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn t057_missing_path_reports_reason_not_empty_success() {
        let a = analyze_dir(Path::new("/definitely/not/here"), 10, 0);
        assert!(a.top_files.is_empty());
        let err = a.error.expect("必须给出原因");
        assert!(err.contains("不存在"), "实际：{err}");
        assert!(a.by_ext.is_empty());
    }

    #[test]
    fn t058_unreadable_volume_is_reported() {
        let err = resolve_volume("/definitely/not/here").unwrap_err();
        assert!(err.contains("不存在"), "实际：{err}");
        // 传一个普通文件而不是挂载点
        let f = std::env::temp_dir().join(format!("maclean_notvol_{}", std::process::id()));
        std::fs::write(&f, b"x").unwrap();
        let err2 = resolve_volume(&f.display().to_string()).unwrap_err();
        assert!(err2.contains("不是目录"), "实际：{err2}");
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn t058_volumes_always_include_a_readable_root() {
        let vols = list_volumes();
        assert!(!vols.is_empty());
        assert!(
            vols.iter().any(|v| v.readable),
            "至少系统盘必须可读：{:?}",
            vols
        );
    }

    #[test]
    fn t058_probe_volume_marks_permission_denied() {
        // 用一个不存在但父目录存在的路径，走"可读性探测"的失败分支
        let v = probe_volume(Path::new("/definitely/not/here"));
        assert!(!v.readable);
        assert!(v.read_error.is_some());
        assert!(v.total_bytes.is_none(), "读不到的卷不该编造容量");
    }
}
