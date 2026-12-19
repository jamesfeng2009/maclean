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
//! - 缓存聚合候选项枚举成员时同样检查取消与截止时间，成员路径规范化后返回。

use std::path::{Path, PathBuf};
use std::time::Instant;

use unicode_normalization::UnicodeNormalization;

use super::dev_rules::classify_dev_cache_path;
use super::fs_guard::should_skip_traversal;
use super::large_files::{
    file_kind, is_bundle_dir, is_dependency_or_bundle_dir, is_go_module_cache_path, physical_size,
};

const MAX_DIRECTORIES: usize = 2_000_000;
const MAX_ISSUES: usize = 200;

const HIDDEN_CACHE_WHITELIST: &[&str] = &[
    ".npm", ".bun", ".cargo", ".gradle", ".cache", ".codex", ".claude", ".vscode", ".grok",
];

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
        scan_root(root, options, &mut outcome);
        if outcome.cancelled || outcome.timed_out {
            break;
        }
    }
    outcome
}

fn cancelled(options: &ScopedScanOptions<'_>) -> bool {
    options.is_cancelled.map(|f| f()).unwrap_or(false)
}

fn deadline_reached(options: &ScopedScanOptions<'_>) -> bool {
    options.deadline.is_some_and(|deadline| Instant::now() >= deadline)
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

fn scan_root(root: &Path, options: &ScopedScanOptions<'_>, outcome: &mut ScopedScanOutcome) {
    // 如果授权根本身就是一个明确识别出的开发者缓存目录（例如用户直接授权
    // ~/Library/Application Support/Trae CN/Cache），直接作为单个候选处理。
    if options.include_caches {
        if let Some(matched) = classify_dev_cache_path(root) {
            let kind = ScopedCandidateKind::DevCache {
                category: matched.category,
                reason_code: matched.reason_code,
                rule_id: matched.rule_id,
            };
            match collect_cache_candidate(root, kind, options) {
                Ok(Some(candidate)) => outcome.candidates.push(candidate),
                Ok(None) => {}
                Err(abort) => abort_scan(root, abort, outcome),
            }
            return;
        }
    }

    let mut stack = vec![(root.to_path_buf(), false)];
    let mut visited_dirs = 0usize;
    while let Some((dir, inside_hidden)) = stack.pop() {
        if cancelled(options) {
            outcome.cancelled = true;
            return;
        }
        if deadline_reached(options) {
            mark_timeout(outcome, root);
            return;
        }
        // Never follow directory symlinks. Use symlink_metadata so a replaced
        // path cannot turn into a link between read_dir calls.
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(error) => {
                outcome.partial = true;
                push_issue(outcome, &dir, "unreadable", error.to_string());
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        visited_dirs += 1;
        if visited_dirs > MAX_DIRECTORIES {
            outcome.partial = true;
            push_issue(
                outcome,
                root,
                "limit",
                "directory traversal limit reached",
            );
            break;
        }
        let reader = match std::fs::read_dir(&dir) {
            Ok(reader) => reader,
            Err(error) => {
                outcome.partial = true;
                let code = if error.kind() == std::io::ErrorKind::PermissionDenied {
                    "permission_denied"
                } else {
                    "unreadable"
                };
                push_issue(outcome, &dir, code, error.to_string());
                continue;
            }
        };
        let mut entries_since_deadline_check = 0usize;
        for entry in reader {
            if cancelled(options) {
                outcome.cancelled = true;
                return;
            }
            entries_since_deadline_check += 1;
            if entries_since_deadline_check >= 512 {
                entries_since_deadline_check = 0;
                if deadline_reached(options) {
                    mark_timeout(outcome, root);
                    return;
                }
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    outcome.partial = true;
                    push_issue(outcome, &dir, "entry_error", error.to_string());
                    continue;
                }
            };
            let raw_name = entry.file_name();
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
            if inside_hidden && is_sensitive_hidden_dir(&dir) {
                let child = name.to_lowercase();
                if child != "cache" && child != "logs" {
                    continue;
                }
            }
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(error) => {
                    outcome.partial = true;
                    let path = dir.join(name.as_ref());
                    push_issue(outcome, &path, "metadata_failed", error.to_string());
                    continue;
                }
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let path = dir.join(name.as_ref());
                if options.include_caches {
                    // 统一使用 core 的纯缓存路径分类器；配置/会话/登录态/skills
                    // 目录不会命中。注意：Library/Caches/cn.trae.app 以 .app 结尾
                    // 但它是缓存 bundle 目录，必须在 app bundle 保护检查之前识别。
                    if let Some(matched) = classify_dev_cache_path(&path) {
                        let kind = ScopedCandidateKind::DevCache {
                            category: matched.category,
                            reason_code: matched.reason_code,
                            rule_id: matched.rule_id,
                        };
                        match collect_cache_candidate(&path, kind, options) {
                            Ok(Some(candidate)) => outcome.candidates.push(candidate),
                            Ok(None) => {}
                            Err(abort) => {
                                abort_scan(root, abort, outcome);
                                return;
                            }
                        }
                        // 聚合项拥有整棵子树，不再把内部文件当成独立大文件。
                        continue;
                    }
                }
                if is_bundle_or_protected(&name, &path) {
                    continue;
                }
                if options.include_caches {
                    if let Some((category, reason_code, rule_id)) = narrow_cache_kind(root, &path) {
                        let kind = ScopedCandidateKind::NarrowCache {
                            category,
                            reason_code,
                            rule_id,
                        };
                        match collect_cache_candidate(&path, kind, options) {
                            Ok(Some(candidate)) => outcome.candidates.push(candidate),
                            Ok(None) => {}
                            Err(abort) => {
                                abort_scan(root, abort, outcome);
                                return;
                            }
                        }
                        continue;
                    }
                }
                // 与 GUI 大文件扫描共用剪枝口径（依赖/缓存目录、bundle、go/pkg/mod）。
                // go/pkg/mod 需要放行到 cache/download 以命中分类规则，其余子树剪枝。
                if !hidden_entry && dependency_skip(&path, &name, root) {
                    continue;
                }
                if !hidden_entry && should_skip_traversal(&path) {
                    continue;
                }
                let child_hidden = inside_hidden || hidden_entry;
                stack.push((path, child_hidden));
            } else if file_type.is_file() {
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(error) => {
                        outcome.partial = true;
                        let path = dir.join(name.as_ref());
                        push_issue(outcome, &path, "metadata_failed", error.to_string());
                        continue;
                    }
                };
                outcome.files_scanned = outcome.files_scanned.saturating_add(1);
                let size = physical_size(&meta);
                outcome.bytes_scanned = outcome.bytes_scanned.saturating_add(size);
                // 隐藏白名单目录只用于发现缓存子目录，不把其中的文件
                // （扩展源码、skills、会话等）暴露为大文件候选。
                if inside_hidden || hidden_entry || size < options.min_size_bytes {
                    continue;
                }
                let path = dir.join(name.as_ref());
                if is_go_module_cache_path(&path, root) {
                    continue;
                }
                let (category, reason_code) = file_kind(&name);
                let (device, inode) = identity_ids(&meta);
                let modified_secs = modified_secs_of(&meta);
                outcome.candidates.push(ScopedScanCandidate {
                    path,
                    size_bytes: size,
                    kind: ScopedCandidateKind::LargeFile {
                        category,
                        reason_code,
                    },
                    modified_secs,
                    device,
                    inode,
                    members: Vec::new(),
                });
            }
        }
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

fn narrow_cache_kind(root: &Path, path: &Path) -> Option<(&'static str, &'static str, &'static str)> {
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
) -> Result<Option<ScopedScanCandidate>, CacheAbort> {
    let mut stack = vec![directory.to_path_buf()];
    let mut files: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
    let mut directories: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
    let mut size_bytes = 0u64;
    while let Some(dir) = stack.pop() {
        if cancelled(options) {
            return Err(CacheAbort::Cancelled);
        }
        if deadline_reached(options) {
            return Err(CacheAbort::TimedOut);
        }
        let Ok(reader) = std::fs::read_dir(&dir) else {
            return Ok(None);
        };
        for entry in reader.flatten() {
            if cancelled(options) {
                return Err(CacheAbort::Cancelled);
            }
            if deadline_reached(options) {
                return Err(CacheAbort::TimedOut);
            }
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                directories.push((path.clone(), meta.clone()));
                stack.push(path);
            } else if meta.is_file() {
                size_bytes = size_bytes.saturating_add(physical_size(&meta));
                files.push((path, meta));
            }
        }
    }
    if files.is_empty() {
        return Ok(None);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let Ok(identity_meta) = std::fs::symlink_metadata(directory) else {
        return Ok(None);
    };
    let (device, inode) = identity_ids(&identity_meta);
    let modified_secs = modified_secs_of(&identity_meta);
    let members = files
        .into_iter()
        .map(|(path, meta)| scanned_member(path, meta, false))
        .chain(
            directories
                .into_iter()
                .map(|(path, meta)| scanned_member(path, meta, true)),
        )
        .collect();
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

fn scanned_member(
    path: PathBuf,
    meta: std::fs::Metadata,
    is_directory: bool,
) -> ScopedScanMember {
    let modified_secs = modified_secs_of(&meta);
    let (device, inode) = identity_ids(&meta);
    ScopedScanMember {
        path: path.canonicalize().unwrap_or(path),
        size_bytes: physical_size(&meta),
        modified_secs,
        device,
        inode,
        is_directory,
    }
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

        let outcome = scan_authorized_roots(&[f.authorized.clone()], &options(true));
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
        write_file(&f.authorized.join("go/pkg/mod/example.com/dep/source.go"), 2048);
        write_file(
            &f.authorized.join("go/pkg/mod/cache/download/v1.zip"),
            2048,
        );
        write_file(&f.authorized.join(".git/objects/blob"), 2048);
        write_file(&f.authorized.join(".ssh/id_rsa"), 2048);
        #[cfg(unix)]
        {
            let outside = f.base.join("outside-cache");
            write_file(&outside.join("secret.bin"), 2048);
            let app = f.authorized.join("Library/Application Support/Trae Fixture");
            fs::create_dir_all(&app).unwrap();
            std::os::unix::fs::symlink(&outside, app.join("GPUCache")).unwrap();
        }

        let outcome = scan_authorized_roots(&[f.authorized.clone()], &options(true));
        let paths: Vec<String> = outcome
            .candidates
            .iter()
            .map(|c| c.path.to_string_lossy().into_owned())
            .collect();
        assert!(paths
            .iter()
            .any(|p| p.ends_with("Library/Application Support/Trae Fixture/Cache")));
        assert!(paths.iter().any(|p| p.ends_with(".codex/cache")));
        assert!(paths.iter().any(|p| p.ends_with("go/pkg/mod/cache/download")));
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
        write_file(&f.authorized.join("project/node_modules/big.bin"), 128 * 1024);
        write_file(&f.authorized.join("project/target/debug/big.bin"), 128 * 1024);
        write_file(&f.authorized.join("Library/Caches/OtherApp/random.bin"), 128 * 1024);

        let outcome = scan_authorized_roots(&[f.authorized.clone()], &options(false));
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

    #[test]
    fn deadline_and_cancel_are_reported_and_never_completed() {
        let f = Fixture::new();
        for index in 0..64 {
            write_file(
                &f.authorized.join(format!("bulk/{index:04}.bin")),
                4096,
            );
        }
        let cancel = || true;
        let cancelled = ScopedScanOptions {
            min_size_bytes: 1024 * 1024,
            include_caches: false,
            deadline: None,
            is_cancelled: Some(&cancel),
        };
        let outcome = scan_authorized_roots(&[f.authorized.clone()], &cancelled);
        assert!(outcome.cancelled);

        let timed = ScopedScanOptions {
            min_size_bytes: 1024 * 1024,
            include_caches: false,
            deadline: Some(Instant::now() - Duration::from_millis(1)),
            is_cancelled: None,
        };
        let outcome = scan_authorized_roots(&[f.authorized.clone()], &timed);
        assert!(outcome.timed_out);
        assert!(outcome.partial);
        assert!(outcome
            .issues
            .iter()
            .any(|issue| issue.code == "timeout"));
    }
}
