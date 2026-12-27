//! 开发者缓存扫描器
//!
//! 扫描各类开发者工具产生的缓存和构建产物，包括:
//! - Rust Cargo (target 目录、registry 缓存)
//! - Xcode (DerivedData、设备支持、归档、模拟器)
//! - Node.js (node_modules、pnpm/npm 缓存)
//! - Go (模块缓存)
//! - Homebrew (下载缓存)
//! - pip (包缓存)
//! - JetBrains IDE (旧版本配置、缓存)
//! - Java (Gradle 缓存/版本、Maven 仓库、build 目录)
//! - Python (pip/Conda/Poetry 缓存、__pycache__)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use walkdir::WalkDir;

use super::{dir_size, home_dir, Recommend, ScanItem, ScanResult, Scanner};
use crate::safety;

/// 开发者缓存扫描器
#[derive(Debug, Default)]
pub struct DevCacheScanner;

/// dev_cache 内部的子扫描数量（用于把「已完成段数」换算成模块内百分比）。
/// macOS 20 段；非 macOS 少 5 个 macOS 专属段（xcode/homebrew/docker/ds_store/launchd）。
#[cfg(target_os = "macos")]
const TOTAL_SUBSCANS: usize = 21;
/// 非 macOS 平台的子扫描数量（15 段）。
#[cfg(not(target_os = "macos"))]
const TOTAL_SUBSCANS: usize = 15;

impl DevCacheScanner {
    /// 创建新的开发者缓存扫描器实例
    pub fn new() -> Self {
        Self
    }
}

/// A-07b：声明本扫描器会枚举、但 `register_standard_scan_roots()` 未覆盖的
/// 准入根。这些子扫描产出的是可删缓存项，漏注册会让它们在删除阶段被第 8 层
/// fail-closed 拦下（按模型设计，漏注册只「少删」不会误删）。只登记下列窄的
/// 工具级目录，**绝不登记整个 `$HOME`** —— 那会把准入制退化回纯黑名单；
/// 标准根表已覆盖的（Library/Caches、.cache、.cargo、go、
/// /Library/Developer 等）不重复登记。
///
/// CORE-10：标准根表不再常驻登记用户数据目录。本扫描器确实会枚举
/// `~/Downloads`、`~/Desktop` 下的安装包与项目缓存（见 scan_installers /
/// scan_ai_models 等），按「谁枚举谁声明」自行登记这两个根；其余项目根
/// 由 `LargeFileScanner` 按需注册，不在本模块常驻。
fn register_dev_cache_roots() {
    let home = home_dir();
    for rel in [
        ".conda",                  // conda 包缓存（~/ .conda/pkgs）
        ".kube",                   // kubectl / helm 缓存
        ".docker",                 // buildx 缓存
        ".orbstack",               // OrbStack 数据
        ".ollama",                 // 本地模型缓存
        "Library/pnpm",            // macOS pnpm store
        "Library/LaunchAgents",    // 用户级孤儿 LaunchAgent（可删）
        ".local/share/pnpm/store", // Linux pnpm store（精确路径，不登记整个 .local）
    ] {
        crate::provenance::register_root(&home.join(rel));
    }
    // CORE-10：用户数据根由实际枚举它的扫描器声明，不再依赖常驻标准表。
    for rel in ["Downloads", "Desktop"] {
        crate::provenance::register_root(&home.join(rel));
    }
    // Homebrew Caskroom 旧版本缓存是绝对路径，不在 STANDARD_HOME_ROOTS 表内。
    for p in ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"] {
        crate::provenance::register_root(Path::new(p));
    }
}

impl Scanner for DevCacheScanner {
    fn scan(&self) -> ScanResult {
        // A-07b：枚举之前先声明标准根表外的准入根，否则产出项在删除阶段
        // 会被第 8 层拦下（见 register_dev_cache_roots 说明）。
        register_dev_cache_roots();
        let start = Instant::now();

        // 二轮真机复测结论（2026-11-10）：dev_cache 内部再并行，会和全量体检的
        // 模块级并行叠加——进程里同时枚举目录的线程从 3 个涨到 6 个，目录看门狗
        // 把 /Applications、/Applications/Xcode.app/… 这类根目录判成「枚举超时」后
        // 整段跳过，直接导致 apps「0 个应用」、large「0 个大文件」（日志见
        // [dir_watchdog] / 扫描器 large 超过 180s）。所以内部维持串行：先跑轻量
        // 语言/应用缓存让进度先动起来，把 25~70 s 的 rust 放到最后。
        // 真正的提速前提是**进程级 IO 并发上限**（见 scanner::io_gate 提案），
        // 在那之前单靠加线程只会让看门狗误杀。
        let mut timings: Vec<(&'static str, u128)> = Vec::new();
        // 子扫描级进度：每完成一段就把「dev_cache 内部百分比」上报壳层，
        // 避免前端在 40 秒里一直停在模块级 10% 的假死观感。
        let sub_done = std::sync::atomic::AtomicUsize::new(0);
        macro_rules! timed {
            ($t:expr, $name:expr, $label:expr, $e:expr) => {{
                let __t = Instant::now();
                let __v = $e;
                $t.push(($name, __t.elapsed().as_millis()));
                let __c = sub_done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                // 标签只给「子扫描中文名」，前缀（缓存与应用数据 · 开发者缓存 ·）由
                // 壳层统一拼接，避免两端各拼一次出现「开发者缓存 · dev_cache · …」。
                crate::scanner::progress::report(
                    $label,
                    ((__c * 100) / TOTAL_SUBSCANS).min(99) as u8,
                );
                __v
            }};
        }

        let mut items = Vec::new();
        items.extend(timed!(timings, "node", "Node 缓存", scan_node_caches()));
        items.extend(timed!(timings, "go", "Go 模块", scan_go_caches()));
        items.extend(timed!(timings, "pip", "pip 缓存", scan_pip_caches()));
        items.extend(timed!(
            timings,
            "jetbrains",
            "JetBrains",
            scan_jetbrains_caches()
        ));
        timed!(timings, "java", "Java/Gradle", scan_java_caches(&mut items));
        timed!(
            timings,
            "dev_tools",
            "开发工具缓存",
            scan_dev_tool_caches(&mut items)
        );
        timed!(
            timings,
            "python",
            "Python 缓存",
            scan_python_caches(&mut items)
        );
        let reg = timed!(
            timings,
            "registry",
            "工具链注册表",
            super::cache_registry::RegistryScanner::new().scan()
        );
        items.extend(reg.items);
        // Xcode / Homebrew 仅 macOS
        #[cfg(target_os = "macos")]
        items.extend(timed!(timings, "xcode", "Xcode", scan_xcode_caches()));
        // 补盲区：模拟器设备 / ~/tmp 临时构建 / CocoaPods 仓库 / Android AVD /
        // Spotlight 索引。默认均为 Caution 且不勾选；Spotlight 只读展示。
        #[cfg(target_os = "macos")]
        items.extend(timed!(
            timings,
            "macos_extra",
            "系统占用补漏",
            scan_macos_extra_caches()
        ));
        #[cfg(target_os = "macos")]
        items.extend(timed!(
            timings,
            "homebrew",
            "Homebrew",
            scan_homebrew_caches()
        ));
        items.extend(timed!(timings, "k8s", "K8s", scan_k8s_caches()));
        #[cfg(target_os = "macos")]
        items.extend(timed!(timings, "docker", "Docker", scan_docker_caches()));
        items.extend(timed!(
            timings,
            "ai_model",
            "AI 模型缓存",
            scan_ai_model_caches()
        ));
        // AI CLI 的会话历史属于用户数据：只展示，绝不参与清理
        items.extend(timed!(
            timings,
            "ai_history",
            "AI CLI 历史",
            scan_ai_cli_history_info()
        ));
        // 孤儿 LaunchAgent/LaunchDaemon 检测（仅 macOS）
        #[cfg(target_os = "macos")]
        items.extend(timed!(
            timings,
            "launchd",
            "孤儿启动项",
            scan_orphaned_launchd()
        ));
        // 安装包清理（跨平台，按平台扩展名过滤）
        timed!(
            timings,
            "installer",
            "安装包",
            scan_installer_files(&mut items)
        );
        #[cfg(target_os = "macos")]
        items.extend(timed!(
            timings,
            "ds_store",
            ".DS_Store",
            scan_ds_store_files()
        ));
        items.extend(timed!(
            timings,
            "monorepo",
            "Monorepo node_modules",
            scan_monorepo_caches()
        ));
        timed!(
            timings,
            "build_artifacts",
            "构建产物",
            scan_build_artifacts(&mut items)
        );
        // rust 最后跑：单个子扫描就可能 25~70 s，放末尾不阻塞前面十几段的上报。
        items.extend(timed!(timings, "rust", "Rust 编译产物", scan_rust_caches()));

        crate::logger::info(&format!(
            "[dev_cache] 子扫描耗时(ms): {}",
            timings
                .iter()
                .map(|(k, ms)| format!("{k}={ms}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));

        // Windows 专属扫描器
        #[cfg(target_os = "windows")]
        {
            items.extend(scan_wsl2_vhdx());
            // 精确、廉价的可删项先收集；只读系统目录的体积统计在后。
            items.extend(scan_windows_thumbnails());
            items.extend(scan_windows_temp());
            items.extend(scan_windows_user_diagnostic_caches());
            items.extend(scan_docker_windows());
        }

        // P0-1：所有开发者缓存候选统一补齐风险元数据与二次确认标记，
        // UI 只能按 key 取文案，不得自行猜测。
        super::dev_rules::annotate_dev_cache_items(&mut items);

        // C-02 / C-03：按路径去重 + 剔除父子嵌套项，必须在 total_size
        // 求和之前完成，否则 pip / Homebrew 的可释放空间翻倍。
        items = dedup_items_by_path(items);
        let total_size: u64 = items.iter().map(|i| i.size_bytes).sum();
        let scan_time_ms = start.elapsed().as_millis() as u64;

        ScanResult {
            items,
            total_size,
            scan_time_ms,
        }
    }
}

/// C-02 / C-03：按路径去重并剔除「被其它项包含的嵌套项」（保留父项）。
/// - C-02：pip 缓存被 `scan_pip_caches` 与 `scan_python_caches` 各 push 一次，
///   同路径只留一项，total_size 不翻倍；
/// - C-03：Homebrew 整目录与其 `downloads` 子目录同时入列，父项 `dir_size`
///   已含子项，按组件级前缀剔除子项，杜绝父子嵌套重复计体积。
///
/// 与 `app_cache.rs::dedup_by_path` 同口径；包含判定只对绝对路径生效，
/// 避免把 "Monorepo: ..." / "orbstack:system-clean" 这类描述文字误判。
fn dedup_items_by_path(items: Vec<ScanItem>) -> Vec<ScanItem> {
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<ScanItem> = items
        .into_iter()
        .filter(|item| seen.insert(item.path.clone()))
        .collect();

    // 用 owned 字符串快照，避免 `paths` 借用 `unique` 后又 move 它（E0505）。
    let paths: Vec<String> = unique.iter().map(|i| i.path.clone()).collect();
    unique
        .into_iter()
        .filter(|item| {
            let p = Path::new(item.path.as_str());
            !paths.iter().any(|other| {
                other.as_str() != item.path.as_str()
                    && Path::new(other.as_str()).is_absolute()
                    && p.starts_with(Path::new(other.as_str()))
            })
        })
        .collect()
}

// =========================================================================
//  Rust Cargo 缓存扫描
// =========================================================================

/// 扫描 Rust/Cargo 相关缓存
fn scan_rust_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // 1. 搜索工作区中的 target 目录（Rust 编译产物）
    // D-05 同款修复：旧实现用 search_dirs（PruneManaged），遇到有 Cargo.toml
    // 的项目整棵剪枝 → target 永远扫不到（40GB+ Cargo 产物成盲区）。
    // 改用 AllowTargetItself：target 本身登记为清理项，只剪其子树防嵌套。
    // max_depth=5：项目常见布局是 Downloads/myproject/workspace/<crate>/target
    // 从 Downloads 算起深度 4~5；max_depth=3 会把 target 刚好吃掉。
    for base in get_project_search_paths() {
        for target_dir in
            search_dirs_with_mode(&base, "target", 5, SearchDirsMode::AllowTargetItself)
        {
            let size = dir_size(&target_dir);
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: target_dir.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Rust编译".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Rust 编译产物，cargo build 会自动重新生成".to_string(),
                ..Default::default()
            });
        }
    }

    // 2. ~/.cargo/registry 与 ~/.cargo/git（Cargo 包下载缓存）
    for (rel, desc) in [
        (
            ".cargo/registry",
            "Cargo registry 包下载缓存，删除后编译时需重新下载",
        ),
        (
            ".cargo/git",
            "Cargo git 依赖缓存，删除后编译时需重新拉取依赖",
        ),
    ] {
        let cache = home.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&cache) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let size = dir_size(&cache);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: cache.to_string_lossy().to_string(),
            size_bytes: size,
            category: "Cargo缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: desc.to_string(),
            ..Default::default()
        });
    }

    items
}

// =========================================================================
//  Xcode 缓存扫描
// =========================================================================

/// 扫描 Xcode 相关缓存（参考 DevCleaner 细粒度拆分）
/// C-15：枚举 iOS DeviceSupport 下的**真实版本目录**（排除普通文件、
/// 符号链接、隐藏项），返回 `(版本名, 路径, 体积, mtime秒)` 并按版本号
/// + mtime 排序（版本号相等时 mtime 更新的排后面，作为最新版保留）。
///
/// 旧实现无 `is_dir` 守卫，一个同名文件/软链会被版本排序当成「最新版」，
/// 真实版本目录反被标成 `Recommend::Safe`（可删）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn collect_device_support_versions(device_support: &Path) -> Vec<(String, PathBuf, u64, i64)> {
    let mut versions: Vec<(String, PathBuf, u64, i64)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(device_support) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // 注意：这里要判断的是**文件名**是否以 . 开头。
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            // C-15：只有真实目录（非普通文件、非软链）才是版本目录。
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let size = dir_size(&path);
            versions.push((name.to_string(), path, size, mtime));
        }
    }
    // 按版本号排序；版本号相等时用 mtime 兜底（更新的排后面 = 最新版）。
    versions.sort_by(|a, b| version_compare(&a.0, &b.0).then_with(|| a.3.cmp(&b.3)));
    versions
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_xcode_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();
    let xcode_dir = home.join("Library/Developer/Xcode");

    // 1. DerivedData - 按项目拆分
    let derived_data = xcode_dir.join("DerivedData");
    if derived_data.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&derived_data) {
            for entry in entries.filter_map(|e| e.ok()) {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let size = dir_size(&path);
                if size > 1024 * 1024 {
                    // > 1MB 才展示
                    // 提取项目名（DerivedData 目录名格式：ProjectName-xxxxxxxx）
                    let project_name = name.split('-').next().unwrap_or(name);
                    items.push(ScanItem {
                        batch_mtimes: vec![],
                        path: path.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: format!("Xcode编译-{}", project_name),
                        selected: false,
                        deletable: true,
                        undeletable_reason: String::new(),
                        batch_paths: Vec::new(),
                        recommend: Recommend::Safe,
                        description: format!(
                            "项目 {} 的编译缓存，重新构建会自动恢复",
                            project_name
                        ),
                        ..Default::default()
                    });
                }
            }
        }
    }

    // 2. iOS DeviceSupport - 按版本拆分，保留最新版
    let device_support = xcode_dir.join("iOS DeviceSupport");
    if device_support.is_dir() {
        // C-15：只纳入真实版本目录（排除普通文件 / 软链），并按版本号
        // + mtime 排序（同版本时 mtime 兜底），见 collect_device_support_versions。
        let versions = collect_device_support_versions(&device_support);

        for (i, (version, path, size, _mtime)) in versions.iter().enumerate() {
            let is_latest = i == versions.len().saturating_sub(1);
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: *size,
                category: format!("iOS设备-{}", version),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: if is_latest {
                    Recommend::Advanced
                } else {
                    Recommend::Safe
                },
                description: if is_latest {
                    format!("iOS {} 设备调试符号（最新版，建议保留）", version)
                } else {
                    format!("iOS {} 旧版调试符号，可安全删除", version)
                },
                ..Default::default()
            });
        }
    }

    // 3. Archives - 按日期/项目拆分
    let archives = xcode_dir.join("Archives");
    if archives.is_dir() {
        // Archives 目录结构：Archives/YYYY-MM-DD/ProjectName.xcarchive
        if let Ok(date_dirs) = std::fs::read_dir(&archives) {
            for date_dir in date_dirs.filter_map(|e| e.ok()) {
                let date_path = date_dir.path();
                if !date_path.is_dir() {
                    continue;
                }
                let date_name = date_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if let Ok(archive_entries) = std::fs::read_dir(&date_path) {
                    for archive_entry in archive_entries.filter_map(|e| e.ok()) {
                        let archive_path = archive_entry.path();
                        let archive_name = archive_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let size = dir_size(&archive_path);
                        if size > 1024 * 1024 {
                            // > 1MB
                            items.push(ScanItem {
                                batch_mtimes: vec![],
                                path: archive_path.to_string_lossy().to_string(),
                                size_bytes: size,
                                category: format!("Xcode归档-{}", date_name),
                                selected: false,
                                deletable: true,
                                undeletable_reason: String::new(),
                                batch_paths: Vec::new(),
                                recommend: Recommend::Advanced,
                                description: format!(
                                    "归档 {} ({})，包含构建和调试信息",
                                    archive_name, date_name
                                ),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }
    }

    // 4. 模拟器镜像 (系统级目录，通过 xcrun simctl runtime delete 安全删除)
    // 如果模拟器相关服务（Xcode/Simulator/CoreSimulatorService/simdiskimaged）
    // 在运行，runtime 镜像会被锁定，直接不展示；如果大小为 0，也没有清理价值，不展示。
    // /Library/Developer/CoreSimulator 受系统保护：直接删除必然失败（SIP/
    // 权限），扫描时标记为不可删除，不进删除队列 —— 与结果弹窗文案
    // "此类路径已在扫描时标记为不可删除"保持一致。
    let sim_volumes = PathBuf::from("/Library/Developer/CoreSimulator/Volumes");
    if sim_volumes.is_dir() && !safety::is_simulator_running() {
        let size = get_simulator_runtime_size().unwrap_or(0);
        if size > 0 {
            items.push(ScanItem { batch_mtimes: vec![],
                path: sim_volumes.to_string_lossy().to_string(),
                size_bytes: size,
                category: "模拟器镜像".to_string(),
                selected: false,
                deletable: false,
                undeletable_reason: "受 macOS 系统保护（/Library/Developer/CoreSimulator），无法通过本应用删除；如需清理请使用 Xcode 的模拟器管理"
                    .to_string(),
                recommend: Recommend::Caution,
                description: "iOS 模拟器运行时镜像，受系统保护不可删除".to_string(),
                batch_paths: Vec::new(),
                ..Default::default()
            });
        }
    }

    // 5. 模拟器缓存（root 属主，sudo rm -rf 可删，内容为可重建的缓存）
    // 同上：受系统保护，扫描时标记为不可删除。
    let sim_caches = PathBuf::from("/Library/Developer/CoreSimulator/Caches");
    if sim_caches.is_dir() && !safety::is_simulator_running() {
        let size = dir_size(&sim_caches);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: sim_caches.to_string_lossy().to_string(),
                size_bytes: size,
                category: "模拟器缓存".to_string(),
                selected: false,
                deletable: false,
                undeletable_reason:
                    "受 macOS 系统保护（/Library/Developer/CoreSimulator），无法通过本应用删除"
                        .to_string(),
                recommend: Recommend::Caution,
                description: "模拟器系统缓存，受系统保护不可删除".to_string(),
                batch_paths: Vec::new(),
                ..Default::default()
            });
        }
    }

    // 6. 模拟器 Cryptex（系统级运行时扩展，与 Volumes 同级）
    // 同上：受系统保护，扫描时标记为不可删除。
    let sim_cryptex = PathBuf::from("/Library/Developer/CoreSimulator/Cryptex");
    if sim_cryptex.is_dir() && !safety::is_simulator_running() {
        // 优先使用 /usr/bin/du -sk 获取真实大小。普通 dir_size() 也能得到近似
        // 值，但部分子目录会触发 Permission denied，du 处理 mount point 更准确。
        let size = get_simulator_cryptex_size().unwrap_or(0);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: sim_cryptex.to_string_lossy().to_string(),
                size_bytes: size,
                category: "模拟器Cryptex".to_string(),
                selected: false,
                deletable: false,
                undeletable_reason:
                    "受 macOS 系统保护（/Library/Developer/CoreSimulator），无法通过本应用删除"
                        .to_string(),
                recommend: Recommend::Caution,
                description: "模拟器运行时 Cryptex 扩展，受系统保护不可删除".to_string(),
                batch_paths: Vec::new(),
                ..Default::default()
            });
        }
    }

    // 6. 文档缓存 (DevCleaner 特有)：
    // 不同 Xcode 版本目录名有 "DocumentationCache" 与 "Documentation Cache" 两种。
    for doc_name in ["DocumentationCache", "Documentation Cache"] {
        let doc_cache = xcode_dir.join(doc_name);
        let Ok(meta) = std::fs::symlink_metadata(&doc_cache) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let size = dir_size(&doc_cache);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: doc_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Xcode文档缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "Xcode 在线文档缓存；删除后首次查阅文档/自动补全需重新索引"
                    .to_string(),
                ..Default::default()
            });
        }
    }

    // 7. 设备日志 (DevCleaner 特有)
    let device_logs = xcode_dir.join("iOS Device Logs");
    if device_logs.is_dir() {
        let size = dir_size(&device_logs);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: device_logs.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Xcode设备日志".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "设备日志和崩溃报告，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // 8. Xcode 旧版离线文档
    let offline_docs = home.join("Library/Developer/Shared/Documentation/DocSets");
    if offline_docs.is_dir() {
        let size = dir_size(&offline_docs);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: offline_docs.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Xcode离线文档".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Advanced,
                description: "Xcode 旧版离线文档，可能不再需要".to_string(),
                ..Default::default()
            });
        }
    }

    // 9. watchOS DeviceSupport
    let watch_support = xcode_dir.join("watchOS DeviceSupport");
    if watch_support.is_dir() {
        let size = dir_size(&watch_support);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: watch_support.to_string_lossy().to_string(),
                size_bytes: size,
                category: "watchOS设备".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "watchOS 设备调试符号，连接手表时会重新生成".to_string(),
                ..Default::default()
            });
        }
    }

    // 10. AppleConnect 设备支持
    let connector_support = xcode_dir.join("AppleConnectLogs");
    if connector_support.is_dir() {
        let size = dir_size(&connector_support);
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: connector_support.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Xcode连接日志".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Apple Connect 日志，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    items
}

// =========================================================================
//  macOS 额外系统 / 开发占用（补盲区）
// =========================================================================

/// 从 device.plist 文本中提取模拟器设备名。
///
/// 只认第一个 `<key>name</key>` 紧邻的 `<string>` 值，避免误取其它字段。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn simulator_device_name(plist: &str) -> Option<String> {
    let mut lines = plist.lines();
    while let Some(line) = lines.next() {
        if line.trim() == "<key>name</key>" {
            if let Some(next) = lines.next() {
                let trimmed = next.trim();
                if let Some(rest) = trimmed.strip_prefix("<string>") {
                    let value = rest.strip_suffix("</string>").unwrap_or(rest).trim();
                    if !value.is_empty() {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    None
}

/// 是否有模拟器处于使用中：Xcode / Simulator 应用在运行，或存在已 Booted 的设备。
///
/// 不复用 `safety::is_simulator_running()`：它会命中常驻的系统守护进程
/// `simdiskimaged` / `CoreSimulatorService`，导致空闲设备也永远不可删。
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) fn simulator_devices_busy() -> bool {
    for app in ["Xcode", "Simulator"] {
        if Command::new("pgrep")
            .args(["-x", app])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return true;
        }
    }
    Command::new("xcrun")
        .args(["simctl", "list", "devices", "booted"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("(Booted)"))
        .unwrap_or(false)
}

/// `~/Library/Developer/CoreSimulator/Devices/<UUID>` 下每个模拟器设备一条。
///
/// 模拟器正在使用时（Xcode / Simulator 打开或设备已启动）标记为不可删除；
/// 空闲时可删（Caution、不默认勾选）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_simulator_devices() -> Vec<ScanItem> {
    let home = home_dir();
    let devices = home.join("Library/Developer/CoreSimulator/Devices");
    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(&devices) else {
        return items;
    };
    let busy = simulator_devices_busy();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let dir_name = entry.file_name().to_string_lossy().to_string();
        if dir_name.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let size = dir_size(&path);
        if size < 1024 * 1024 {
            continue;
        }
        let device_name = std::fs::read_to_string(path.join("device.plist"))
            .ok()
            .and_then(|text| simulator_device_name(&text))
            .unwrap_or_else(|| dir_name.clone());
        if !busy {
            crate::provenance::register_root(&path);
        }
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: "iOS模拟器设备".to_string(),
            selected: false,
            deletable: !busy,
            undeletable_reason: if busy {
                "Xcode / Simulator 正在运行或存在已启动的模拟器，设备暂不可删除；请先退出后重试"
                    .to_string()
            } else {
                String::new()
            },
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: format!(
                "iOS 模拟器设备「{}」的虚拟磁盘与数据；删除后该模拟器内的应用与数据将丢失，可在 Xcode 中重新创建",
                device_name
            ),
            ..Default::default()
        });
    }
    items
}

/// `~/tmp` 下临时构建目录的识别标记（深度 1~2 层内出现即命中）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const TMP_BUILD_ARTIFACT_DIRS: &[&str] = &[
    "dist",
    "build",
    "target",
    "node_modules",
    ".next",
    "out",
    ".output",
    ".nuxt",
    ".svelte-kit",
];

/// 临时构建归档扩展名（小写比较）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const TMP_ARCHIVE_EXTENSIONS: &[&str] = &["tar.zst", "tar.gz", "tgz", "zip", "dmg", "zst"];

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn tmp_entry_looks_like_build_dir(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if TMP_BUILD_ARTIFACT_DIRS.contains(&name.as_str()) {
            return true;
        }
        if let Ok(children) = std::fs::read_dir(entry.path()) {
            for child in children.filter_map(|c| c.ok()) {
                let child_is_dir = child
                    .file_type()
                    .map(|t| t.is_dir() && !t.is_symlink())
                    .unwrap_or(false);
                if child_is_dir {
                    let child_name = child.file_name().to_string_lossy().to_string();
                    if TMP_BUILD_ARTIFACT_DIRS.contains(&child_name.as_str()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
fn is_tmp_archive_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    TMP_ARCHIVE_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

/// `~/tmp` 下的临时构建目录与归档文件。
///
/// 只收录包含构建产物目录（dist/build/target/node_modules 等）的目录，以及
/// 常见压缩归档文件；普通文档目录不纳入，避免把用户临时资料当垃圾。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_tmp_build_temp(home: &Path) -> Vec<ScanItem> {
    let tmp = home.join("tmp");
    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(&tmp) else {
        return items;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if !tmp_entry_looks_like_build_dir(&path) {
                continue;
            }
            let size = dir_size(&path);
            if size == 0 {
                continue;
            }
            // 含 .git 说明是源码仓库/工作区（worktree 里也常有 dist、node_modules
            // 等构建产物，会命中上面的构建标记）：保留展示但标为受保护不可删，
            // 避免误删源码与未提交改动（实测 ~/tmp/os-a03-release-20261217）。
            let has_git = safety::dir_contains_git_root(&path);
            crate::provenance::register_root(&path);
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: size,
                category: "临时构建目录".to_string(),
                selected: false,
                deletable: !has_git,
                undeletable_reason: if has_git {
                    "git 仓库/工作区（含 .git），含源码与未提交改动，受保护不可删除".to_string()
                } else {
                    String::new()
                },
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: if has_git {
                    format!(
                        "~/tmp 下的 git 仓库/工作区「{}」（含 .git，可能含源码与未提交改动）；受保护，不参与清理",
                        name
                    )
                } else {
                    format!(
                        "~/tmp 下的临时构建目录「{}」（包含可重新生成的构建产物）；确认不再需要后删除",
                        name
                    )
                },
                ..Default::default()
            });
        } else if ft.is_file() && is_tmp_archive_name(&name) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if size < 50 * 1024 * 1024 {
                continue;
            }
            crate::provenance::register_root(&path);
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: size,
                category: "临时构建归档".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: format!("~/tmp 下的临时构建归档「{}」；确认不再需要后删除", name),
                ..Default::default()
            });
        }
    }
    items
}

/// `~/.cocoapods/repos`：CocoaPods Specs 仓库本地克隆。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_cocoapods_repos(home: &Path) -> Vec<ScanItem> {
    let path = home.join(".cocoapods/repos");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let size = dir_size(&path);
    if size == 0 {
        return Vec::new();
    }
    crate::provenance::register_root(&path);
    vec![ScanItem {
        batch_mtimes: vec![],
        path: path.to_string_lossy().to_string(),
        size_bytes: size,
        category: "CocoaPods仓库".to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: Vec::new(),
        recommend: Recommend::Caution,
        description: "CocoaPods Specs 仓库的本地克隆；删除后 pod install / pod repo update 会重新克隆（需要网络）"
            .to_string(),
        ..Default::default()
    }]
}

/// `~/.android/avd`：Android 模拟器虚拟磁盘与快照。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_android_avd(home: &Path) -> Vec<ScanItem> {
    let path = home.join(".android/avd");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let size = dir_size(&path);
    if size == 0 {
        return Vec::new();
    }
    crate::provenance::register_root(&path);
    vec![ScanItem {
        batch_mtimes: vec![],
        path: path.to_string_lossy().to_string(),
        size_bytes: size,
        category: "Android模拟器镜像".to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: Vec::new(),
        recommend: Recommend::Caution,
        description: "Android 模拟器（AVD）虚拟磁盘与快照；删除后模拟器内的应用与数据将丢失，可在 Android Studio 重新创建"
            .to_string(),
        ..Default::default()
    }]
}

/// `~/Library/Metadata/CoreSpotlight`：Spotlight 索引，只读展示。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_spotlight_index(home: &Path) -> Vec<ScanItem> {
    let path = home.join("Library/Metadata/CoreSpotlight");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let size = dir_size(&path);
    if size == 0 {
        return Vec::new();
    }
    vec![ScanItem {
        batch_mtimes: vec![],
        path: path.to_string_lossy().to_string(),
        size_bytes: size,
        category: "Spotlight索引".to_string(),
        selected: false,
        deletable: false,
        undeletable_reason: "macOS Spotlight 索引，受系统保护，不通过本工具删除；如需重建可在终端执行 sudo mdutil -E /"
            .to_string(),
        batch_paths: Vec::new(),
        recommend: Recommend::Caution,
        description: "Spotlight 全文索引缓存（只读占用展示）；系统会在需要时自动重建".to_string(),
        ..Default::default()
    }]
}

/// 聚合 macOS 额外系统 / 开发占用扫描。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_macos_extra_caches() -> Vec<ScanItem> {
    let home = home_dir();
    let mut items = Vec::new();
    items.extend(scan_simulator_devices());
    items.extend(scan_tmp_build_temp(&home));
    items.extend(scan_cocoapods_repos(&home));
    items.extend(scan_android_avd(&home));
    items.extend(scan_spotlight_index(&home));
    items
}

/// 简单的版本号比较（如 "17.4" vs "17.5"）
fn version_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let parse_ver = |s: &str| -> Vec<u32> {
        s.split(|c: char| !c.is_ascii_digit() && c != '.')
            .filter(|p| !p.is_empty())
            .flat_map(|p| p.split('.'))
            .filter_map(|n| n.parse::<u32>().ok())
            .collect()
    };
    let va = parse_ver(a);
    let vb = parse_ver(b);
    va.cmp(&vb)
}

// =========================================================================
//  Node.js 缓存扫描
// =========================================================================

/// 扫描 Node.js 相关缓存
fn scan_node_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // 1. 搜索工作区中的 node_modules 目录
    // max_depth=5 与 target 对齐：项目常嵌套在 Downloads/myproject/workspace/<pkg>/node_modules
    for base in get_project_search_paths() {
        for nm_dir in
            search_dirs_with_mode(&base, "node_modules", 5, SearchDirsMode::AllowTargetItself)
        {
            if !ancestor_has_manifest(&nm_dir, NODE_MANIFESTS) {
                continue;
            }
            let size = dir_size(&nm_dir);
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: nm_dir.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Node依赖".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Node.js 依赖包，npm install 可恢复".to_string(),
                ..Default::default()
            });
        }
    }

    // 2. pnpm 全局存储 (跨平台)
    // macOS: ~/Library/pnpm/store
    // Windows: %LOCALAPPDATA%\pnpm\store
    let pnpm_store = {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/pnpm/store")
        }
        #[cfg(target_os = "windows")]
        {
            std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Local"))
                .join("pnpm/store")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            home.join(".local/share/pnpm/store")
        }
    };
    if pnpm_store.is_dir() {
        let size = dir_size(&pnpm_store);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: pnpm_store.to_string_lossy().to_string(),
            size_bytes: size,
            category: "pnpm缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: "pnpm 全局存储，删除后需重新安装依赖".to_string(),
            ..Default::default()
        });
    }

    // 3. ~/.npm (npm 全局缓存)
    let npm_cache = home.join(".npm");
    if npm_cache.is_dir() {
        let size = dir_size(&npm_cache);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: npm_cache.to_string_lossy().to_string(),
            size_bytes: size,
            category: "npm缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Safe,
            description: "npm 下载缓存，可安全删除".to_string(),
            ..Default::default()
        });
    }

    items
}

/// Task 16 P1-2：项目构建产物必须同时具备 manifest 证据，避免把普通目录里的
/// 同名 `dist` / `node_modules` / `build` 误判为可删构建缓存。
fn ancestor_has_manifest(cache_dir: &Path, markers: &[&str]) -> bool {
    let mut current = Some(cache_dir);
    for _ in 0..4 {
        let Some(dir) = current else {
            return false;
        };
        if markers.iter().any(|marker| dir.join(marker).is_file()) {
            return true;
        }
        current = dir.parent();
    }
    false
}

const NODE_MANIFESTS: &[&str] = &["package.json"];
const PYTHON_MANIFESTS: &[&str] = &[
    "pyproject.toml",
    "requirements.txt",
    "setup.py",
    "setup.cfg",
    "Pipfile",
    "uv.lock",
];
const GRADLE_MANIFESTS: &[&str] = &[
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
];

// =========================================================================
//  Go 缓存扫描
// =========================================================================

/// 扫描 Go 模块缓存
fn scan_go_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // Task 16：只清理 Go 构建缓存与模块下载缓存，不动 go.mod / go.sum / ~/go/bin。
    for (rel, category, desc) in [
        (
            "Library/Caches/go-build",
            "Go构建缓存",
            "Go 构建缓存，重新编译变慢，删除后自动重建",
        ),
        (
            ".cache/go-build",
            "Go构建缓存",
            "Go 构建缓存，重新编译变慢，删除后自动重建",
        ),
        (
            "go/pkg/mod/cache/download",
            "Go模块",
            "Go 模块下载缓存，离线构建可能失败并需重新下载",
        ),
    ] {
        let cache = home.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&cache) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let size = dir_size(&cache);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: cache.to_string_lossy().to_string(),
            size_bytes: size,
            category: category.to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: desc.to_string(),
            ..Default::default()
        });
    }

    items
}

// =========================================================================
//  Homebrew 缓存扫描
// =========================================================================

/// 扫描 Homebrew 下载缓存
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_homebrew_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // ~/Library/Caches/Homebrew (Homebrew 下载的包缓存)
    let brew_cache = home.join("Library/Caches/Homebrew");
    if brew_cache.is_dir() {
        let size = dir_size(&brew_cache);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: brew_cache.to_string_lossy().to_string(),
            size_bytes: size,
            category: "Homebrew缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Safe,
            description: "Homebrew 下载缓存，可安全删除".to_string(),
            ..Default::default()
        });
    }

    // ~/Library/Caches/Homebrew/downloads (具体下载文件)
    let brew_downloads = home.join("Library/Caches/Homebrew/downloads");
    if brew_downloads.is_dir() {
        let size = dir_size(&brew_downloads);
        if size > 10 * 1024 * 1024 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: brew_downloads.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Homebrew下载".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Homebrew 已下载的安装包，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // Homebrew Caskroom 旧版本缓存（/opt/homebrew/Caskroom 或 /usr/local/Caskroom）
    for caskroom in ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"] {
        let cask_path = PathBuf::from(caskroom);
        if cask_path.is_dir() {
            // 检查每个 cask 是否有多个版本
            if let Ok(entries) = std::fs::read_dir(&cask_path) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let cask_dir = entry.path();
                    let cask_name = entry.file_name().to_string_lossy().to_string();
                    if let Ok(version_entries) = std::fs::read_dir(&cask_dir) {
                        // 只保留真正的版本目录：跳过 latest（软链/当前版）和隐藏目录
                        let mut versions: Vec<_> = version_entries
                            .filter_map(|e| e.ok())
                            .filter(|e| {
                                let name = e.file_name().to_string_lossy().to_string();
                                !name.starts_with('.') && name.to_lowercase() != "latest"
                            })
                            .collect();

                        if versions.len() > 1 {
                            // P2 修复：read_dir 的返回顺序是文件系统顺序，
                            // 直接与"最后一个"比较会把最新版当旧版删掉。
                            // 必须按版本号排序后再保留最大的一个。
                            versions.sort_by(|a, b| {
                                compare_versions(
                                    &a.file_name().to_string_lossy(),
                                    &b.file_name().to_string_lossy(),
                                )
                            });

                            // 有多个版本，除最新版本外都可清理
                            let mut total_old_size: u64 = 0;
                            let mut old_paths: Vec<String> = Vec::new();
                            for v in versions.iter().take(versions.len() - 1) {
                                let size = dir_size(&v.path());
                                total_old_size += size;
                                old_paths.push(v.path().to_string_lossy().to_string());
                            }
                            if total_old_size > 10 * 1024 * 1024 {
                                items.push(ScanItem {
                                    batch_mtimes: vec![],
                                    path: format!("{} ({}个旧版本)", cask_name, old_paths.len()),
                                    size_bytes: total_old_size,
                                    category: "Homebrew旧版".to_string(),
                                    selected: false,
                                    deletable: true,
                                    undeletable_reason: String::new(),
                                    batch_paths: old_paths,
                                    recommend: Recommend::Safe,
                                    description: format!("{} 的旧版本，最新版已保留", cask_name),
                                    ..Default::default()
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    items
}

// =========================================================================
//  pip 缓存扫描
// =========================================================================

/// 比较两个版本号字符串（自然版本序，而非字典序）
///
/// 用于 Homebrew Caskroom 的多版本目录排序：字典序下 "1.10" < "1.9"，
/// 会把新版本误判成旧版本删除。这里把每段拆成「数字 / 文本」再逐段比较。
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    fn parse(s: &str) -> Vec<(u64, String)> {
        let mut out: Vec<(u64, String)> = Vec::new();
        let mut num = String::new();
        for c in s.chars() {
            if c.is_ascii_digit() {
                num.push(c);
            } else {
                if !num.is_empty() {
                    out.push((num.parse::<u64>().unwrap_or(0), String::new()));
                    num.clear();
                }
                // 分隔符只作为段落边界，不参与比较
                if !matches!(c, '.' | '-' | '_' | '+') {
                    out.push((0, c.to_lowercase().to_string()));
                }
            }
        }
        if !num.is_empty() {
            out.push((num.parse::<u64>().unwrap_or(0), String::new()));
        }
        out
    }

    let pa = parse(a);
    let pb = parse(b);

    for i in 0..pa.len().max(pb.len()) {
        match (pa.get(i), pb.get(i)) {
            (Some(x), Some(y)) => match x.cmp(y) {
                std::cmp::Ordering::Equal => continue,
                non_eq => return non_eq,
            },
            // 一方已结束：多出来的若是字母段（预发布标识 beta/rc/alpha）则更小，
            // 若是数字段（1.0.0.1）则更大 —— 遵循 semver 的语义
            (Some(x), None) => {
                return if x.1.is_empty() {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                }
            }
            (None, Some(y)) => {
                return if y.1.is_empty() {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            }
            (None, None) => break,
        }
    }

    std::cmp::Ordering::Equal
}

/// 扫描 pip 包管理器缓存
fn scan_pip_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // pip 下载缓存 (跨平台)
    // macOS: ~/Library/Caches/pip
    // Windows: %LOCALAPPDATA%\pip\Cache
    let pip_cache = {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/pip")
        }
        #[cfg(target_os = "windows")]
        {
            std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Local"))
                .join("pip/Cache")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            home.join(".cache/pip")
        }
    };
    if pip_cache.is_dir() {
        let size = dir_size(&pip_cache);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: pip_cache.to_string_lossy().to_string(),
            size_bytes: size,
            category: "pip缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Safe,
            description: "pip 下载缓存，可安全删除".to_string(),
            ..Default::default()
        });
    }

    items
}

// =========================================================================
//  JetBrains IDE 缓存扫描
// =========================================================================

/// 扫描 JetBrains IDE 相关缓存和旧版本配置
/// JetBrains 的配置根目录与缓存根目录
///
/// macOS: ~/Library/Application Support/JetBrains、~/Library/Caches/JetBrains
/// Windows: %APPDATA%\JetBrains、%LOCALAPPDATA%\JetBrains
///
/// 环境变量从参数注入（而不是在函数里读）是为了可测：一旦写死读 env，
/// 就只能在某台装了 JetBrains 的真机上验证，写不出确定性的用例。
fn jetbrains_roots(
    windows: bool,
    home: &std::path::Path,
    appdata: Option<&str>,
    localappdata: Option<&str>,
) -> (PathBuf, PathBuf) {
    if windows {
        let config = appdata
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"));
        let cache = localappdata
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Local"));
        (config.join("JetBrains"), cache.join("JetBrains"))
    } else {
        (
            home.join("Library/Application Support/JetBrains"),
            home.join("Library/Caches/JetBrains"),
        )
    }
}

fn scan_jetbrains_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();
    let windows = cfg!(target_os = "windows");
    let (jb_support, jb_caches) = jetbrains_roots(
        windows,
        &home,
        std::env::var("APPDATA").ok().as_deref(),
        std::env::var("LOCALAPPDATA").ok().as_deref(),
    );

    // 1. 配置根目录 - 找出非最新版本的配置目录
    if jb_support.is_dir() {
        // 收集所有版本目录，按产品名分组
        // key: 产品名 (如 "IntelliJIdea"), value: (目录全名, 版本号字符串)
        let mut products: HashMap<String, Vec<(String, String)>> = HashMap::new();

        if let Ok(entries) = std::fs::read_dir(&jb_support) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                // 解析 JetBrains 目录名，提取产品名和版本号
                if let Some((product, version)) = parse_jetbrains_dir(&name) {
                    products.entry(product).or_default().push((name, version));
                }
            }
        }

        // 对每个产品，按版本降序排序，保留最新版本，其余标记为旧版
        for (_product, mut versions) in products {
            // 必须走 version_compare 的自然序：字符串比较会认为
            // "2024.10" < "2024.2"，于是把更新的版本当成旧版删掉。
            // 降序：排在最前的是最新版，会被 skip(1) 保留。
            versions.sort_by(|a, b| version_compare(&b.1, &a.1));

            // 跳过最新版本（第一个），其余作为旧版
            for (dir_name, _) in versions.iter().skip(1) {
                let dir_path = jb_support.join(dir_name);
                let size = dir_size(&dir_path);
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: dir_path.to_string_lossy().to_string(),
                    size_bytes: size,
                    category: "IDE旧版".to_string(),
                    selected: false,
                    deletable: !cfg!(target_os = "windows"),
                    undeletable_reason: if cfg!(target_os = "windows") {
                        "Windows 旧版本目录可能包含设置和插件，尚未完成安全边界验收；请使用 JetBrains 官方管理入口"
                            .to_string()
                    } else {
                        String::new()
                    },
                    batch_paths: Vec::new(),
                    recommend: if cfg!(target_os = "windows") {
                        Recommend::Advanced
                    } else {
                        Recommend::Safe
                    },
                    description: "JetBrains IDE 旧版本配置；Windows 仅展示，不直接删除"
                        .to_string(),
                    ..Default::default()
                });
            }
        }
    }

    // 2. 缓存根目录 - 重启 IDE 会自动重建，可安全删除
    if jb_caches.is_dir() {
        let size = dir_size(&jb_caches);
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: jb_caches.to_string_lossy().to_string(),
            size_bytes: size,
            category: "IDE缓存".to_string(),
            selected: false,
            deletable: !cfg!(target_os = "windows"),
            undeletable_reason: if cfg!(target_os = "windows") {
                "尚未验证整个 LOCALAPPDATA\\JetBrains 中各产品/版本目录的缓存与配置边界，暂不直接删除"
                    .to_string()
            } else {
                String::new()
            },
            batch_paths: Vec::new(),
            recommend: if cfg!(target_os = "windows") {
                Recommend::Advanced
            } else {
                Recommend::Safe
            },
            description: "JetBrains IDE 缓存；Windows 仅展示，待收窄到明确版本的安全缓存子目录"
                .to_string(),
            ..Default::default()
        });
    }

    items
}

/// 通过 xcrun simctl runtime list 获取 iOS 模拟器运行时镜像总大小
///
/// 输出示例：
///   Total Disk Images: 3 (24.2G)
/// 解析最后一行的总大小（例如 24.2G），进制固定 1024（已实测，见
/// `parse_total_disk_image_size` 的注释）。
///
/// 注：普通 dir_size() 也能遍历该目录，但会跳过无权限子目录，结果可能
/// 偏大（包含 overlay 文件）或不准确。simctl 提供 Apple 官方的 runtime
/// 镜像大小统计，更适合展示给用户。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn get_simulator_runtime_size() -> Option<u64> {
    let output = std::process::Command::new("/usr/bin/xcrun")
        .args(["simctl", "runtime", "list"])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    parse_total_disk_image_size(&stdout)
}

/// 获取模拟器 Cryptex 目录大小
///
/// 优先使用 /usr/bin/du -sk 获取 Cryptex 真实大小。普通 dir_size() 递归
/// 遍历该目录也能得到近似值，但部分子目录会触发 Permission denied，
/// du 在处理 mount point 时更准确且性能更好。失败则返回 None。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn get_simulator_cryptex_size() -> Option<u64> {
    let path = PathBuf::from("/Library/Developer/CoreSimulator/Cryptex");
    let output = std::process::Command::new("/usr/bin/du")
        .args(["-sk", &path.to_string_lossy()])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = stdout.split_whitespace().collect();
    if let Some(first) = parts.first() {
        if let Ok(kb) = first.parse::<u64>() {
            return Some(kb * 1024);
        }
    }
    None
}

/// 解析 JetBrains 目录名，提取产品名和版本号
///
/// JetBrains 目录名格式如:
/// - "IntelliJIdea2024.2" -> ("IntelliJIdea", "2024.2")
/// - "RustRover2024.1"    -> ("RustRover", "2024.1")
/// - "PyCharmProfessional2023.3" -> ("PyCharmProfessional", "2023.3")
fn parse_jetbrains_dir(name: &str) -> Option<(String, String)> {
    // 找到第一个数字的位置（版本号开始处）
    let pos = name.find(|c: char| c.is_ascii_digit())?;
    let product = name[..pos].to_string();
    let version = name[pos..].to_string();

    if product.is_empty() || version.is_empty() {
        return None;
    }

    Some((product, version))
}

// =========================================================================
//  辅助函数
// =========================================================================

/// 获取项目搜索路径列表
///
/// 搜索用户明确的通用项目工作区（Downloads/Documents/Desktop 下的常见
/// `workspace/projects/source/repos` 等目录，或 `MACLEAN_PROJECT_ROOTS`）。
/// 不包含任何开发者个人目录名。
///
/// 注意: Downloads 受 TCC 保护，在没有完全磁盘访问权限时遍历会触发弹窗。
/// 这里仍然保留，因为开发者缓存扫描是核心功能。
/// 如果触发弹窗，用户需在系统设置中授予完全磁盘访问权限。
const MAX_PROJECT_SEARCH_ROOTS: usize = 32;
const MAX_EXPLICIT_PROJECT_ROOTS: usize = 8;

fn project_path_key(path: &Path, windows: bool) -> Vec<String> {
    crate::provenance::path_component_key_for(path, windows)
}

fn path_is_same_or_descendant(path: &[String], root: &[String]) -> bool {
    !root.is_empty()
        && path.len() >= root.len()
        && path.iter().zip(root.iter()).all(|(a, b)| a == b)
}

/// 显式工作区只是“去哪里找项目”的起点，不是删除授权。拒绝 home / 盘根 /
/// 系统目录 / 相对路径 / `..`，避免一个拼写错误把整个用户目录变成遍历根。
fn explicit_project_root_allowed(
    path: &Path,
    home: &Path,
    protected_roots: &[PathBuf],
    windows: bool,
) -> bool {
    let raw = path.to_string_lossy();
    // 不能只依赖宿主 Path::components：在 macOS 上构造 Windows 路径时，
    // `D:\workspace\..\Windows` 的反斜杠不是分隔符，`..` 会漏检。
    let has_parent_component = raw
        .replace('\\', "/")
        .split('/')
        .any(|component| component == "..");
    if raw.trim().is_empty()
        || raw.chars().any(|c| c.is_control())
        || has_parent_component
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }

    // 跨平台测试会传入 Windows 风格路径；在非 Windows 上 Path::is_absolute
    // 不认识 `D:\...`，因此显式识别盘符 / UNC，而不是按宿主平台误拒。
    let absolute = if windows {
        // `C:foo` 只是盘符相对路径；必须有盘根 `C:\` / `C:/`。
        let drive_rooted = raw.len() >= 3
            && raw.as_bytes()[1] == b':'
            && matches!(raw.as_bytes()[2], b'\\' | b'/');
        drive_rooted || raw.starts_with(r"\\") || raw.starts_with("//")
    } else {
        path.is_absolute()
    };
    if !absolute || crate::scanner::fs_guard::is_unc_path_str(&raw) {
        // 显式 UNC 工作区同样不主动遍历：网络共享可能离线/高延迟。
        return false;
    }

    let key = project_path_key(path, windows);
    let home_key = project_path_key(home, windows);
    if key.is_empty() || key == home_key || key.len() < 2 {
        return false;
    }
    if protected_roots.iter().any(|root| {
        let root_key = project_path_key(root, windows);
        key == root_key || path_is_same_or_descendant(&key, &root_key)
    }) {
        return false;
    }
    true
}

fn parse_explicit_project_roots_for(raw: &str, windows: bool) -> Vec<PathBuf> {
    // Windows 的路径列表分隔符为 `;`，类 Unix 为 `:`。逐字符处理，避免
    // 把 `C:\...` 的冒号误当成 Unix 分隔符。
    let separator = if windows { ';' } else { ':' };
    raw.split(separator)
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(PathBuf::from)
        .take(MAX_EXPLICIT_PROJECT_ROOTS)
        .collect()
}

fn parse_explicit_project_roots(raw: Option<&str>) -> Vec<PathBuf> {
    raw.map(|raw| parse_explicit_project_roots_for(raw, cfg!(target_os = "windows")))
        .unwrap_or_default()
}

/// 生成少量、固定的项目发现候选；纯函数便于在 macOS 上验证 Windows 矩阵。
/// 不枚举盘根、不做全盘 home 遍历，后续每个根仍有 WalkDir 深度上限。
fn project_candidates_for(
    home: &Path,
    documents: Option<&Path>,
    explicit: &[PathBuf],
    drives: &[String],
    protected_roots: &[PathBuf],
    windows: bool,
) -> Vec<PathBuf> {
    let mut raw = Vec::new();

    // 用户显式工作区优先；仅取前若干个，防止环境变量构造超长列表。
    for path in explicit.iter().take(MAX_EXPLICIT_PROJECT_ROOTS) {
        if explicit_project_root_allowed(path, home, protected_roots, windows) {
            raw.push(path.clone());
        }
    }

    if !home.as_os_str().is_empty() {
        if let Some(documents) = documents {
            if !documents.as_os_str().is_empty() {
                raw.push(documents.join("source/repos"));
                raw.push(documents.join("repos"));
                raw.push(documents.join("workspace"));
                raw.push(documents.join("projects"));
            }
        }
        for rel in [
            "source/repos",
            "repos",
            "workspace",
            "projects",
            "dev",
            "code",
            // 开发者常把代码工作区放在 Downloads（如 ~/Downloads/myproject/workspace），
            // 之前不覆盖导致 45GB+ 的 target/node_modules 全部成为扫描盲区。
            "Downloads",
            "Desktop",
        ] {
            raw.push(home.join(rel));
        }
    }

    // 其他盘只探测固定的常见开发目录，不枚举根目录，也不递归整盘。
    // A/B 常为软驱/读卡器，优先系统盘之后的固定盘候选。
    for drive in drives
        .iter()
        .filter(|drive| !matches!(crate::platform::drive_letter_of(drive), Some('A' | 'B')))
        .take(4)
    {
        let drive = drive.trim_end_matches(['\\', '/']);
        if drive.is_empty() {
            continue;
        }
        for rel in ["source/repos", "repos", "workspace", "projects"] {
            raw.push(PathBuf::from(format!("{drive}\\{rel}")));
        }
    }

    let home_key = project_path_key(home, windows);
    let mut result: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<Vec<String>> = Vec::new();
    for path in raw {
        let key = project_path_key(&path, windows);
        let protected = protected_roots.iter().any(|root| {
            let root_key = project_path_key(root, windows);
            !root_key.is_empty() && (key == root_key || path_is_same_or_descendant(&key, &root_key))
        });
        if key.is_empty()
            || key == home_key
            || key.len() < 2
            || protected
            || seen.iter().any(|k| k == &key)
        {
            continue;
        }
        seen.push(key);
        result.push(path);
        if result.len() >= MAX_PROJECT_SEARCH_ROOTS {
            break;
        }
    }
    result
}

fn get_project_search_paths() -> Vec<PathBuf> {
    let home = home_dir();
    if home.as_os_str().is_empty() {
        return Vec::new();
    }
    let explicit =
        parse_explicit_project_roots(std::env::var("MACLEAN_PROJECT_ROOTS").ok().as_deref());
    let windows = cfg!(target_os = "windows");
    let mut protected = vec![
        PathBuf::from("/System"),
        PathBuf::from("/Library"),
        PathBuf::from("/usr"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
    ];
    if windows {
        protected.push(crate::platform::windows_dir());
        let system_drive = crate::platform::system_drive();
        for rel in ["Program Files", "Program Files (x86)", "ProgramData"] {
            protected.push(PathBuf::from(format!("{system_drive}\\{rel}")));
        }
    }
    let candidates = project_candidates_for(
        &home,
        dirs::document_dir().as_deref(),
        &explicit,
        &crate::platform::logical_drives(),
        &protected,
        windows,
    );

    candidates
        .into_iter()
        .filter(|p| {
            // 不跟随工作区符号链接；网络盘 / TCC 容器在进入前快跳。
            p.symlink_metadata()
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
                && !crate::scanner::fs_guard::should_skip_traversal(p)
        })
        .collect()
}

/// 在指定目录下搜索特定名称的子目录
///
/// 使用 walkdir 递归搜索，限制最大深度，跳过 .git 等版本控制目录。
/// 搜索完成后过滤掉嵌套的匹配项（例如 node_modules 内部的 node_modules），
/// 避免重复计算大小。
///
/// # 参数
/// - `base`: 搜索起始目录
/// - `name`: 要搜索的目录名（如 "target"、"node_modules"）
/// - `max_depth`: 最大搜索深度
///
/// 遍历模式：命中清单管理目录时，是否允许「目标目录本身」进入结果。
#[derive(Clone, Copy)]
enum SearchDirsMode {
    /// 清单管理子树整棵剪掉（`scan_node_caches` 等清理项扫描的 DESIGN-INTENT）。
    PruneManaged,
    /// D-05：允许命中目标名本身被收集，只剪其子树（monorepo 聚合展示用）。
    AllowTargetItself,
}

fn search_dirs(base: &Path, name: &str, max_depth: usize) -> Vec<PathBuf> {
    search_dirs_with_mode(base, name, max_depth, SearchDirsMode::PruneManaged)
}

fn search_dirs_with_mode(
    base: &Path,
    name: &str,
    max_depth: usize,
    mode: SearchDirsMode,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if !base.is_dir() {
        return found;
    }

    // 使用 walkdir 遍历，跳过 .git/.svn/.hg 目录以提高性能
    for entry in WalkDir::new(base)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            // 跳过版本控制目录
            if e.depth() > 0 && e.file_type().is_dir() {
                // 网络/FUSE 挂载点、TCC 沙盒容器不深入（readdir/stat 可能永久卡在内核）
                if crate::scanner::fs_guard::should_skip_traversal(e.path()) {
                    return false;
                }
                // Windows junction / mount point 可能被 WalkDir 当作目录；
                // follow_links(false) 不一定覆盖所有 reparse point，只跳过
                // 链接本身，绝不进入其目标。
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                    if std::fs::symlink_metadata(e.path())
                        .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                        .unwrap_or(true)
                    {
                        return false;
                    }
                }
                let dir_name = e.file_name().to_string_lossy();
                if dir_name == ".git" || dir_name == ".svn" || dir_name == ".hg" {
                    return false;
                }
                // D-05：目标目录本身要允许被收集（monorepo 聚合项依赖它），
                // 即使它命中 manifest 剪枝也放行；其子树仍会在下一层被
                // is_manifest_managed_path 剪掉，不会嵌套重复。
                if matches!(mode, SearchDirsMode::AllowTargetItself) && dir_name == name {
                    return true;
                }
                // 清单管理子树（venv/site-packages/node_modules 等）整棵剪掉，
                // 与 safety 第 4.6 层共用同一判定：扫不进 = 删不掉。
                // node_modules 自身的清理条目也因此不再产生 —— 那些删除
                // 本来就会被 4.6 阻断，列出来只会误导用户。
                if crate::safety::is_manifest_managed_path(e.path()) {
                    return false;
                }
            }
            true
        })
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() && entry.file_name().to_string_lossy() == name {
            // 只登记实际确认的缓存/构建目录，不把项目工作区根加入准入表。
            // 这样 D 盘重定向 Documents / 显式工作区的产物也能通过第 8 层，
            // 而同级源码、锁文件和其他目录仍没有删除授权。
            crate::provenance::register_root(entry.path());
            found.push(entry.path().to_path_buf());
        }
    }

    // 过滤掉嵌套的匹配目录
    // 例如: 如果同时找到了 a/node_modules 和 a/node_modules/pkg/node_modules，
    // 后者是前者的子目录，应移除以避免重复计算大小
    // 先克隆一份用于比较，避免 retain 的可变借用与闭包中的不可变借用冲突
    let all_found = found.clone();
    found.retain(|path| {
        !all_found
            .iter()
            .any(|other| other != path && path.starts_with(other))
    });

    found
}

/// 扫描 Java/Gradle/Maven 缓存
fn scan_java_caches(items: &mut Vec<ScanItem>) {
    let home = home_dir();

    // Gradle 缓存 (~/.gradle/caches)
    let gradle_caches = home.join(".gradle/caches");
    if let Ok(size) = dir_size_checked(&gradle_caches) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: gradle_caches.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Gradle缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "Gradle 构建缓存，删除后编译时需重新下载依赖".to_string(),
                ..Default::default()
            });
        }
    }

    // Gradle wrapper 发行版 (~/.gradle/wrapper/dists)
    let gradle_dists = home.join(".gradle/wrapper/dists");
    if let Ok(size) = dir_size_checked(&gradle_dists) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: gradle_dists.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Gradle版本".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Gradle Wrapper 下载的版本，可安全删除会自动重新下载".to_string(),
                ..Default::default()
            });
        }
    }

    // Maven 本地仓库 (~/.m2/repository)
    let m2_repo = home.join(".m2/repository");
    if let Ok(size) = dir_size_checked(&m2_repo) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: m2_repo.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Maven仓库".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "Maven 本地依赖仓库，删除后编译时需重新下载".to_string(),
                ..Default::default()
            });
        }
    }

    // Java 项目 build 目录
    for search_path in get_project_search_paths() {
        let build_dirs = search_dirs(&search_path, "build", 4);
        for dir in build_dirs {
            // 排除 node_modules 内的 build
            if dir.to_string_lossy().contains("node_modules") {
                continue;
            }
            if let Ok(size) = dir_size_checked(&dir) {
                if size > 10 * 1024 * 1024 {
                    // > 10MB
                    items.push(ScanItem {
                        batch_mtimes: vec![],
                        path: dir.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: "Java编译".to_string(),
                        selected: false,
                        deletable: true,
                        undeletable_reason: String::new(),
                        batch_paths: Vec::new(),
                        recommend: Recommend::Safe,
                        description: "Java/Gradle 项目编译产物，gradle build 会自动重新生成"
                            .to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }
}

/// 扫描 Python 缓存
fn scan_python_caches(items: &mut Vec<ScanItem>) {
    let home = home_dir();

    // pip 缓存 (跨平台)
    // macOS: ~/Library/Caches/pip
    // Windows: %LOCALAPPDATA%\pip\Cache
    let pip_cache = {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/pip")
        }
        #[cfg(target_os = "windows")]
        {
            std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Local"))
                .join("pip/Cache")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            home.join(".cache/pip")
        }
    };
    if let Ok(size) = dir_size_checked(&pip_cache) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: pip_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "pip缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "pip 下载缓存，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // Conda 缓存 (~/.conda) - 跨平台
    let conda_pkgs = home.join(".conda/pkgs");
    if let Ok(size) = dir_size_checked(&conda_pkgs) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: conda_pkgs.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Conda缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "Conda 包缓存，删除后安装时需重新下载".to_string(),
                ..Default::default()
            });
        }
    }

    // Poetry 缓存 (跨平台)
    // ⚠ 只收缓存子目录：Poetry 默认把**全部项目的虚拟环境**放在
    // <cache>/virtualenvs/ 下，整目录删除等于毁掉所有 Poetry 项目环境
    // （与 site-packages 误删事故同型）。子项逐个判定，virtualenvs 与
    // 任何清单管理/含清单后代的子目录一律不进候选。
    let poetry_cache = {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/pypoetry")
        }
        #[cfg(target_os = "windows")]
        {
            std::env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData/Roaming"))
                .join("pypoetry/Cache")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            home.join(".cache/pypoetry")
        }
    };
    if let Ok(rd) = std::fs::read_dir(&poetry_cache) {
        let mut safe_dirs: Vec<String> = Vec::new();
        let mut poetry_size: u64 = 0;
        for entry in rd.flatten() {
            let p = entry.path();
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name == "virtualenvs"
                || crate::safety::is_manifest_managed_path(&p)
                || crate::safety::contains_manifest_managed_descendant(&p)
            {
                continue;
            }
            if let Ok(size) = dir_size_checked(&p) {
                if size > 0 {
                    poetry_size += size;
                    safe_dirs.push(p.to_string_lossy().to_string());
                }
            }
        }
        if !safe_dirs.is_empty() {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: format!("{} 个 Poetry 缓存子目录", safe_dirs.len()),
                size_bytes: poetry_size,
                category: "Poetry缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: safe_dirs,
                recommend: Recommend::Safe,
                description: "Poetry 依赖缓存（不含 virtualenvs 项目环境），可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // Task 16：pip / uv 全局下载缓存
    for (rel, desc) in [
        (
            "Library/Caches/pip",
            "pip 下载缓存；删除后需重新下载依赖，离线环境可能失败",
        ),
        (
            ".cache/pip",
            "pip 下载缓存；删除后需重新下载依赖，离线环境可能失败",
        ),
        (
            ".cache/uv",
            "uv 下载缓存；删除后首次运行/安装变慢，离线环境可能失败",
        ),
    ] {
        let cache = home.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&cache) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Ok(size) = dir_size_checked(&cache) {
            if size > 0 {
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: cache.to_string_lossy().to_string(),
                    size_bytes: size,
                    category: "Python缓存".to_string(),
                    selected: false,
                    deletable: true,
                    undeletable_reason: String::new(),
                    batch_paths: Vec::new(),
                    recommend: Recommend::Caution,
                    description: desc.to_string(),
                    ..Default::default()
                });
            }
        }
    }

    // Task 16：项目内 pytest/mypy/ruff 缓存（仅明确缓存目录）
    let mut python_tool_paths: Vec<String> = Vec::new();
    let mut python_tool_size: u64 = 0;
    for search_path in get_project_search_paths() {
        for name in [".pytest_cache", ".mypy_cache", ".ruff_cache"] {
            for dir in search_dirs(&search_path, name, 5) {
                let Ok(meta) = std::fs::symlink_metadata(&dir) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if !ancestor_has_manifest(&dir, PYTHON_MANIFESTS) {
                    continue;
                }
                if let Ok(size) = dir_size_checked(&dir) {
                    if size > 0 {
                        python_tool_size += size;
                        python_tool_paths.push(dir.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    if !python_tool_paths.is_empty() {
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: format!("{} 个 Python 工具缓存目录", python_tool_paths.len()),
            size_bytes: python_tool_size,
            category: "Python缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: python_tool_paths,
            recommend: Recommend::Caution,
            description: "pytest/mypy/ruff 缓存；删除后首次运行/测试变慢，会自动重建".to_string(),
            ..Default::default()
        });
    }

    // Task 16：项目虚拟环境 .venv / venv（高级风险，需二次确认）
    let mut venv_paths: Vec<String> = Vec::new();
    let mut venv_size: u64 = 0;
    for search_path in get_project_search_paths() {
        for name in [".venv", "venv"] {
            for dir in
                search_dirs_with_mode(&search_path, name, 4, SearchDirsMode::AllowTargetItself)
            {
                let Ok(meta) = std::fs::symlink_metadata(&dir) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if !dir.join("pyvenv.cfg").is_file()
                    && !ancestor_has_manifest(dir.parent().unwrap_or(&dir), PYTHON_MANIFESTS)
                {
                    continue;
                }
                if let Ok(size) = dir_size_checked(&dir) {
                    if size > 0 {
                        venv_size += size;
                        venv_paths.push(dir.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    if !venv_paths.is_empty() {
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: format!("{} 个 Python 虚拟环境", venv_paths.len()),
            size_bytes: venv_size,
            category: "Python虚拟环境".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: venv_paths,
            recommend: Recommend::Advanced,
            description: "项目虚拟环境 .venv/venv；删除后需重新创建并安装依赖，离线环境可能失败"
                .to_string(),
            ..Default::default()
        });
    }

    // Python __pycache__ 目录 — 聚合为单个项，batch_paths 存储真实路径
    let mut all_pycache_paths: Vec<String> = Vec::new();
    let mut all_pycache_size: u64 = 0;
    for search_path in get_project_search_paths() {
        let pycache_dirs = search_dirs(&search_path, "__pycache__", 5);
        for dir in &pycache_dirs {
            if !ancestor_has_manifest(dir, PYTHON_MANIFESTS) {
                continue;
            }
            if let Ok(size) = dir_size_checked(dir) {
                all_pycache_size += size;
                all_pycache_paths.push(dir.to_string_lossy().to_string());
            }
        }
    }
    if all_pycache_size > 0 {
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: format!("{}个 __pycache__ 目录", all_pycache_paths.len()),
            size_bytes: all_pycache_size,
            category: "Python缓存".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            recommend: Recommend::Safe,
            description: "Python 字节码缓存，运行时自动重建".to_string(),
            batch_paths: all_pycache_paths,
            ..Default::default()
        });
    }
}

/// 安全的目录大小计算（带错误处理）
fn dir_size_checked(path: &Path) -> Result<u64, String> {
    if !path.is_dir() {
        return Ok(0);
    }
    // 统一走 dir_size_impl：并行 BFS（rayon）+ 黑名单 + 目录级超时 watchdog
    // + st_blocks×512 实际磁盘占用（稀疏文件——Docker/OrbStack VM 镜像——
    // 按 len() 逻辑大小会虚高：实测 OrbStack 容器目录按 len 算 995G，
    // 超过整机 926G；du 实际 22G）。与 UI 主扫描同源，数值一致。
    Ok(crate::scanner::dir_size_impl(path).0)
}

/// 扫描构建产物目录（dist/.next/.nuxt/.turbo/.svelte-kit/.astro/.remix/.gradle）
/// 固定路径缓存已迁移至 cache_registry 模块统一管理
fn scan_build_artifacts(items: &mut Vec<ScanItem>) {
    // 通用构建产物目录扫描（dist、build、.next、.nuxt、.turbo、.svelte-kit）
    for search_path in get_project_search_paths() {
        let build_dir_names = vec![
            (
                "dist",
                "构建产物",
                Recommend::Safe,
                "前端构建产物，npm run build 会重新生成",
            ),
            (
                ".next",
                "Next.js",
                Recommend::Safe,
                "Next.js 构建缓存，可安全删除",
            ),
            (
                ".nuxt",
                "Nuxt.js",
                Recommend::Safe,
                "Nuxt.js 构建缓存，可安全删除",
            ),
            (
                ".turbo",
                "Turborepo",
                Recommend::Safe,
                "Turborepo 缓存，可安全删除",
            ),
            (
                ".svelte-kit",
                "SvelteKit",
                Recommend::Safe,
                "SvelteKit 构建缓存，可安全删除",
            ),
            (
                ".astro",
                "Astro",
                Recommend::Safe,
                "Astro 构建缓存，可安全删除",
            ),
            (
                ".remix",
                "Remix",
                Recommend::Safe,
                "Remix 构建缓存，可安全删除",
            ),
            (
                ".gradle",
                "Gradle项目",
                Recommend::Caution,
                "Gradle 项目本地缓存，可安全删除",
            ),
            (
                "build",
                "Gradle项目",
                Recommend::Caution,
                "Gradle/Android 项目构建输出，重新执行 gradle build 会自动生成",
            ),
            (
                ".vite",
                "Vite",
                Recommend::Caution,
                "Vite 构建/依赖预编译缓存，重新构建会自动生成",
            ),
            (
                "coverage",
                "构建产物",
                Recommend::Caution,
                "测试覆盖率报告产物，重新运行测试会生成",
            ),
        ];

        for (dir_name, category, recommend, desc) in &build_dir_names {
            let found_dirs = search_dirs(&search_path, dir_name, 4);
            for dir in found_dirs {
                // 排除 node_modules 内的目录
                if dir.to_string_lossy().contains("node_modules") {
                    continue;
                }
                // Task 16：Next.js 仅清理 `.next/cache`，不删除整个 `.next` 构建输出。
                let target = if *dir_name == ".next" {
                    dir.join("cache")
                } else {
                    dir.clone()
                };
                let Ok(target_meta) = std::fs::symlink_metadata(&target) else {
                    continue;
                };
                if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
                    continue;
                }
                // Task 16 P1-2：按生态校验 manifest 证据。
                let manifest_ok = if matches!(*dir_name, ".gradle" | "build") {
                    ancestor_has_manifest(&dir, GRADLE_MANIFESTS)
                } else {
                    ancestor_has_manifest(&dir, NODE_MANIFESTS)
                };
                if !manifest_ok {
                    continue;
                }
                if let Ok(size) = dir_size_checked(&target) {
                    if size > 0 {
                        crate::provenance::register_root(&target);
                        items.push(ScanItem {
                            batch_mtimes: vec![],
                            path: target.to_string_lossy().to_string(),
                            size_bytes: size,
                            category: category.to_string(),
                            selected: false,
                            deletable: true,
                            undeletable_reason: String::new(),
                            batch_paths: Vec::new(),
                            recommend: *recommend,
                            description: desc.to_string(),
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }
}

// =========================================================================
//  Task 16：开发者工具纯缓存扫描（Electron 编辑器 / AI CLI）
// =========================================================================

fn push_dev_tool_cache_item(items: &mut Vec<ScanItem>, path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    let Some(matched) = super::dev_rules::classify_dev_cache_path(path) else {
        return;
    };
    let rule = matched.rule();
    if !rule.requires_second_confirmation {
        return;
    }
    let size = dir_size(path);
    if size == 0 {
        return;
    }
    crate::provenance::register_root(path);
    items.push(ScanItem {
        batch_mtimes: vec![],
        path: path.to_string_lossy().to_string(),
        size_bytes: size,
        category: matched.category.to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: Vec::new(),
        recommend: if rule.safety_level == "advanced" {
            Recommend::Advanced
        } else {
            Recommend::Caution
        },
        description: format!("{} {}", rule.zh_risk_summary, rule.zh_rebuild_hint),
        ..Default::default()
    });
}

/// 只枚举明确缓存叶子目录（Cache / Code Cache / GPUCache / CachedData /
/// CachedExtensionVSIXs / logs）；配置、登录态、会话、扩展源码、workspaceStorage
/// 等目录永远不进入候选。
fn scan_dev_tool_caches(items: &mut Vec<ScanItem>) {
    let home = home_dir();
    if home.as_os_str().is_empty() {
        return;
    }
    let cache_leaves = [
        "Cache",
        "Code Cache",
        "GPUCache",
        "CachedData",
        "CachedExtensionVSIXs",
        "logs",
    ];

    // 1. Electron 编辑器 / AI 工具的 Application Support 纯缓存叶子目录
    let app_support = home.join("Library/Application Support");
    if let Ok(reader) = std::fs::read_dir(&app_support) {
        for entry in reader.filter_map(|e| e.ok()) {
            let app_path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&app_path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let lower = entry.file_name().to_string_lossy().to_lowercase();
            let known_app = lower.starts_with("trae")
                || lower.starts_with("codebuddy")
                || lower == "workbuddy"
                || lower == "com.tencent.workbuddy.mac"
                || lower == "code";
            if !known_app {
                continue;
            }
            for leaf in cache_leaves {
                push_dev_tool_cache_item(items, &app_path.join(leaf));
            }
        }
    }

    // 2. Library/Caches：cn.trae.app* 与 Google/AndroidStudio*
    let caches = home.join("Library/Caches");
    if let Ok(reader) = std::fs::read_dir(&caches) {
        for entry in reader.filter_map(|e| e.ok()) {
            let path = entry.path();
            let lower = entry.file_name().to_string_lossy().to_lowercase();
            if lower.starts_with("cn.trae.app") {
                push_dev_tool_cache_item(items, &path);
            } else if lower == "google" {
                if let Ok(google_reader) = std::fs::read_dir(&path) {
                    for child in google_reader.filter_map(|e| e.ok()) {
                        let name = child.file_name().to_string_lossy().to_lowercase();
                        if name.starts_with("androidstudio") {
                            push_dev_tool_cache_item(items, &child.path());
                        }
                    }
                }
            }
        }
    }

    // 3. AI CLI：~/.codex / ~/.claude / ~/.grok 仅 cache 与 logs 子目录
    for tool_dir in [".codex", ".claude", ".grok"] {
        let root = home.join(tool_dir);
        let Ok(meta) = std::fs::symlink_metadata(&root) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        for leaf in ["cache", "logs"] {
            push_dev_tool_cache_item(items, &root.join(leaf));
        }
    }
}

// =========================================================================
//  安装包清理（Downloads / Desktop 下的 dmg/pkg/exe/msi 等）
// =========================================================================

/// 扫描安装包文件（Downloads、Desktop 等位置）
///
/// 智能检测安装包对应的应用是否已安装：
/// - 已安装 → 标记 Safe（安装包可安全删除）
/// - 未安装 → 标记 Caution（用户可能还需要安装）
fn scan_installer_files(items: &mut Vec<ScanItem>) {
    let home = home_dir();

    // 扫描多个常见位置
    let scan_dirs = [home.join("Downloads"), home.join("Desktop")];

    // 安装包扩展名（按平台区分）
    #[cfg(target_os = "macos")]
    let installer_exts = [".dmg", ".pkg", ".iso", ".zip", ".tar.gz", ".tgz", ".7z"];
    #[cfg(target_os = "windows")]
    let installer_exts = [".exe", ".msi", ".iso", ".zip", ".7z", ".msix"];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let installer_exts = [".iso", ".zip", ".tar.gz", ".tgz", ".7z"];

    let mut installers: Vec<(String, u64, String, bool)> = Vec::new();
    // (path, size, filename, is_installed)

    for dir in &scan_dirs {
        if !dir.is_dir() {
            continue;
        }

        for entry in walkdir::WalkDir::new(dir)
            .max_depth(2)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let filename_lower = entry.file_name().to_string_lossy().to_lowercase();
            let path_str = path.to_string_lossy().to_string();

            // 检查是否是安装包扩展名
            let is_installer = installer_exts
                .iter()
                .any(|ext| filename_lower.ends_with(ext));
            if !is_installer {
                continue;
            }

            // .zip 特殊处理：需要包含安装包特征，避免误删用户压缩包
            if filename_lower.ends_with(".zip") && !is_installer_zip(&filename_lower) {
                continue;
            }

            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if size < 50 * 1024 * 1024 {
                // 小于 50MB 的不展示
                continue;
            }

            let filename = entry.file_name().to_string_lossy().to_string();
            let installed = check_app_installed(&filename);

            installers.push((path_str, size, filename, installed));
        }
    }

    if installers.is_empty() {
        return;
    }

    // 按大小降序排序
    installers.sort_by_key(|a| std::cmp::Reverse(a.1));

    for (path, size, filename, installed) in installers {
        let (recommend, description) = if installed {
            (
                Recommend::Safe,
                format!("{} 已安装，安装包可安全删除", filename),
            )
        } else {
            (
                Recommend::Caution,
                format!("{} 的安装包，删除后需重新下载安装", filename),
            )
        };

        items.push(ScanItem {
            batch_mtimes: vec![],
            path,
            size_bytes: size,
            category: "安装包".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend,
            description,
            ..Default::default()
        });
    }
}

/// 检查 .zip 文件名是否像安装包（避免误删用户普通压缩包）
fn is_installer_zip(filename: &str) -> bool {
    let lower = filename.to_lowercase();
    lower.contains("setup")
        || lower.contains("install")
        || lower.contains("installer")
        || lower.contains("pkg")
        || lower.contains("download")
}

/// 检查安装包对应的应用是否已安装（跨平台入口）
fn check_app_installed(installer_filename: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        check_app_installed_macos(installer_filename)
    }
    #[cfg(target_os = "windows")]
    {
        check_app_installed_windows(installer_filename)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// macOS: 从安装包文件名提取应用名，检查 /Applications 和 ~/Applications
#[cfg(target_os = "macos")]
fn check_app_installed_macos(installer_filename: &str) -> bool {
    // 从文件名提取应用名（去掉扩展名）
    let stem = std::path::Path::new(installer_filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    if stem.is_empty() {
        return false;
    }

    // 移除常见平台/架构后缀，得到核心应用名
    let app_name = stem
        .replace("-darwin-universal", "")
        .replace("-darwin-arm64", "")
        .replace("-darwin-x64", "")
        .replace("-macos", "")
        .replace("-mac", "")
        .replace("-osx", "")
        .trim()
        .to_string();

    if app_name.is_empty() {
        return false;
    }

    // 精确匹配：/Applications/<AppName>.app
    let exact_path = format!("/Applications/{}.app", app_name);
    if std::path::Path::new(&exact_path).exists() {
        return true;
    }

    // 精确匹配：~/Applications/<AppName>.app
    let user_app = home_dir()
        .join("Applications")
        .join(format!("{}.app", app_name));
    if user_app.exists() {
        return true;
    }

    // 模糊匹配：/Applications 下是否有包含关键词的 .app
    let app_lower = app_name.to_lowercase();
    for search_dir in &[
        "/Applications",
        &home_dir().join("Applications").to_string_lossy(),
    ] {
        if let Ok(entries) = std::fs::read_dir(search_dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                if let Some(name) = entry.file_name().to_str() {
                    if name.ends_with(".app") {
                        let name_lower = name.to_lowercase().replace(".app", "");
                        // 双向包含匹配
                        if name_lower.contains(&app_lower) || app_lower.contains(&name_lower) {
                            return true;
                        }
                    }
                }
            }
        }
    }

    false
}

/// Windows: 从安装包文件名提取应用名，查注册表 Uninstall 键
#[cfg(target_os = "windows")]
fn check_app_installed_windows(installer_filename: &str) -> bool {
    // 从文件名提取应用名（去掉扩展名）
    let stem = std::path::Path::new(installer_filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    if stem.is_empty() {
        return false;
    }

    // 移除常见安装包后缀，得到核心应用名
    let app_name = stem
        .replace("Setup", "")
        .replace("setup", "")
        .replace("Installer", "")
        .replace("installer", "")
        .replace("Install", "")
        .replace("install", "")
        .replace("x64", "")
        .replace("x86", "")
        .replace("win64", "")
        .replace("win32", "")
        .replace("amd64", "")
        .replace("-", " ")
        .replace("_", " ")
        .trim()
        .to_string();

    if app_name.len() < 2 {
        return false;
    }

    // 通过注册表 Uninstall 键查找（64位 + 32位 + 用户级）
    let uninstall_keys = [
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        "SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    ];

    for key_path in &uninstall_keys {
        if let Ok(output) = std::process::Command::new("reg")
            .args([
                "query",
                &format!("HKLM\\{}", key_path),
                "/s",
                "/f",
                &app_name,
            ])
            .output()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.contains("DisplayName") {
                return true;
            }
        }
    }

    // 也查用户级注册表
    if let Ok(output) = std::process::Command::new("reg")
        .args([
            "query",
            "HKCU\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
            "/s",
            "/f",
            &app_name,
        ])
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.contains("DisplayName") {
            return true;
        }
    }

    false
}

// 2026-09-18 删除了本文件的 `format_size_local`：与 `scanner::uninstall`
// 里的同名函数重复，且只有 uninstall 那份在用。

// =========================================================================
//  K8s / Helm 配置缓存扫描
// =========================================================================

/// 扫描 Kubernetes / Helm 相关缓存
///
/// 只扫描缓存目录，绝不扫描 ~/.kube/config（重要配置文件）
fn scan_k8s_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // ~/.kube/cache (kubectl discovery/mapping 缓存)
    let kube_cache = home.join(".kube/cache");
    if let Ok(size) = dir_size_checked(&kube_cache) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: kube_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "K8s缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description:
                    "kubectl 缓存（discovery、mapping 等），删除后下次 kubectl 命令自动重建"
                        .to_string(),
                ..Default::default()
            });
        }
    }

    // ~/.kube/http-cache (HTTP 缓存)
    let kube_http = home.join(".kube/http-cache");
    if let Ok(size) = dir_size_checked(&kube_http) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: kube_http.to_string_lossy().to_string(),
                size_bytes: size,
                category: "K8sHTTP缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "kubectl HTTP 缓存，删除后自动重建".to_string(),
                ..Default::default()
            });
        }
    }

    // ~/.cache/helm/repository (Helm 仓库索引缓存)
    let helm_repo = home.join(".cache/helm/repository");
    if let Ok(size) = dir_size_checked(&helm_repo) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: helm_repo.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Helm缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "Helm 仓库索引缓存，删除后执行 helm repo update 恢复".to_string(),
                ..Default::default()
            });
        }
    }

    // ~/.cache/helm/plugins (Helm 插件缓存)
    let helm_plugins = home.join(".cache/helm/plugins");
    if let Ok(size) = dir_size_checked(&helm_plugins) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: helm_plugins.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Helm插件缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Helm 插件缓存，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    items
}

// =========================================================================
//  Docker 镜像/层缓存扫描
// =========================================================================

/// 检查 Docker 是否安装且 daemon 正在运行
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn is_docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// OrbStack CLI 是否可用（orbctl 存在且守护进程可达）
///
/// 注意：orbctl **没有 --version 标志**（实测 `orbctl --version` 直接报错），
/// 用 `orbctl status` 检测可用性。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn is_orbstack_available() -> bool {
    Command::new("orbctl")
        .arg("status")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// C-07：解析 `orbctl list` 单行，返回该行「可回收字节数」。
/// 尺寸字段是「数值 + 单位」两列（如 `800 MB`），必须拼接后再交给
/// [`parse_orb_size`]；旧实现只把 `cols[5]`（"800"）单独传入，
/// `parse_orb_size("800")` 因不含单位恒返回 0 → `orbstack:system-clean`
/// 永不出现。只统计 stopped 的 VM（running 删除会中断服务）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn orb_reclaimable_line_bytes(line: &str) -> u64 {
    let cols: Vec<&str> = line.split_whitespace().collect();
    // name status distro version arch SIZE UNIT ip
    if cols.len() < 7 || cols[1] != "stopped" {
        return 0;
    }
    parse_orb_size(&format!("{} {}", cols[5], cols[6]))
}

/// C-07：按可回收量构造 `orbstack:system-clean` 清理项（0 不产出）。
/// 抽成纯函数供 `scan_docker_caches` 与单测共用，便于用真实输出样例
/// 断言「cleanup 项生成」而无需 spawn orbctl。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn orb_cleanup_item(reclaimable: u64) -> Option<ScanItem> {
    if reclaimable == 0 {
        return None;
    }
    Some(ScanItem {
        batch_mtimes: vec![],
        path: "orbstack:system-clean".to_string(),
        size_bytes: reclaimable,
        category: "OrbStack清理".to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: Vec::new(),
        recommend: Recommend::Advanced,
        description: format!(
            "执行 orbctl 清理未使用的 OrbStack 虚拟机/镜像，可回收约 {}；清理后需重新创建/拉取镜像",
            crate::scanner::format_size(reclaimable)
        ),
        ..Default::default()
    })
}

/// 估算 OrbStack 可回收空间（字节）：只统计 **已停止** 的虚拟机。
///
/// `orbctl list` 输出示例（空格分隔；尺寸是「数值 + 单位」两列）:
/// ```text
/// ubuntu  running  ubuntu  noble  arm64  2.4 GB  192.168.139.195
/// debian  stopped  debian  bookworm  arm64  800 MB  -
/// ```
/// 只有 stopped 的 VM 才能被 `orbctl delete` 安全回收；running 的 VM
/// 删除会中断服务，绝不统计。拿不到时返回 0（不展示该项，避免虚标）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn get_orbstack_reclaimable_size() -> u64 {
    let out = Command::new("orbctl").arg("list").output();
    let Ok(out) = out else { return 0 };
    if !out.status.success() {
        return 0;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    // C-07：逐行交给纯解析器（生产与单测共用），拼接数值 + 单位。
    stdout.lines().map(orb_reclaimable_line_bytes).sum()
}

/// 解析 OrbStack size 字段（"2.4 GB" / "800 MB"）为字节（1000 进制）
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn parse_orb_size(s: &str) -> u64 {
    let s = s.trim();
    let (num, mult) = if s.ends_with("GB") {
        (s.trim_end_matches("GB").trim(), 1_000_000_000u64)
    } else if s.ends_with("MB") {
        (s.trim_end_matches("MB").trim(), 1_000_000u64)
    } else if s.ends_with("KB") {
        (s.trim_end_matches("KB").trim(), 1_000u64)
    } else if s.ends_with('B') {
        (s.trim_end_matches('B').trim(), 1u64)
    } else {
        return 0;
    };
    let v: f64 = num.parse().unwrap_or(0.0);
    (v * mult as f64) as u64
}

/// 解析 `docker system df` 输出，获取可回收空间（字节）
///
/// 输出格式示例:
/// ```text
/// TYPE            TOTAL   ACTIVE  SIZE      RECLAIMABLE
/// Images          5       2       1.2GB     800MB (66%)
/// Containers      3       1       50MB      30MB (60%)
/// Local Volumes   2       1       500MB     200MB (40%)
/// Build Cache     10      0       300MB     300MB
/// ```
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn get_docker_reclaimable_size() -> u64 {
    let output = Command::new("docker")
        .args([
            "system",
            "df",
            "--format",
            "{{.Type}}\t{{.Size}}\t{{.Reclaimable}}",
        ])
        .output();

    let Ok(out) = output else { return 0 };
    if !out.status.success() {
        return 0;
    }

    sum_docker_reclaimable(&String::from_utf8_lossy(&out.stdout))
}

/// 汇总 `docker system df` 输出里的可回收空间（跨平台纯函数）
///
/// 抽出来是因为这段有两个静默出错的点，且都不容易从 UI 表面看出来：
///
/// 1. **单位是 1000 进制**。`docker` 用 Go 的 humanize，`1.2GB` = 1.2e9 而非
///    1.2 * 1024³。按 1024 解析会把 1GB 高估 7.4%、1TB 高估 10%，
///    用户看到的"可回收空间"全是虚标的。底下 `parse_size_str` 的 `si` 参数
///    就是为这个留的，这里必须传 true。
/// 2. **Local Volumes 要排除**。`docker system prune` 默认**不清理**数据卷，
///    算进去同样虚高 —— 而 UI 描述里写的是"不会清理数据卷"，自相矛盾。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn sum_docker_reclaimable(stdout: &str) -> u64 {
    let mut total: u64 = 0;
    for line in stdout.lines() {
        // 每行: "Images\t1.2GB\t800MB (66%)"
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            if parts[0].trim() == "Local Volumes" {
                continue;
            }
            let reclaim_str = parts[2].split_whitespace().next().unwrap_or("0B");
            total += parse_size_str(reclaim_str, true);
        }
    }
    total
}

/// 解析人类可读的大小字符串为字节数
///
/// 支持: 1.2GB, 800MB, 50KB, 1024B, 0B, 24.2G, 100M, 10K
///
/// `si` = true 按 1000 进制，false 按 1024 进制。
/// Docker（`docker system df`）用的是 Go 的 humanize，是 **1000 进制**；
/// 之前统一按 1024 解析，1GB 会高估 7.4%、1TB 高估 10%，
/// 用户看到的"可回收空间"是虚高的。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn parse_size_str(s: &str, si: bool) -> u64 {
    let s = s.trim();
    if s.is_empty() || s == "0B" {
        return 0;
    }

    // 分离数字和单位
    let (num_part, unit) = s
        .find(|c: char| c.is_alphabetic())
        .map(|idx| (&s[..idx], &s[idx..]))
        .unwrap_or((s, "B"));

    // trim 是为了容忍 "1024 B" 这种数字与单位之间带空格的写法
    let num: f64 = num_part.trim().parse().unwrap_or(0.0);
    let base: f64 = if si { 1000.0 } else { 1024.0 };
    let multiplier: f64 = match unit.to_uppercase().as_str() {
        "GB" | "G" => base * base * base,
        "MB" | "M" => base * base,
        "KB" | "K" => base,
        "B" => 1.0,
        // 认不出的单位一律按"解析失败"处理，不要回落成 1 字节。
        // 早期这里写 `_ => 1.0`，于是 simctl 输出里的 build 号 "22F77"
        // 被当成 size 解析成 22 —— 24.6G 的镜像被报成 22 字节。
        _ => return 0,
    };

    (num * multiplier) as u64
}

/// 括号内容是否像一条合法的 size 串（数字 + K/M/G/B/T 单位）
///
/// `simctl runtime list` 的**每一行**都可能带括号：`iOS 18.5 (22F77) - ... (Ready)`。
/// 只取"第一个括号"而不校验内容，就会被 build 号和状态词骗掉。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn is_size_token(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let idx = match t.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => i,
        None => return false,
    };
    let (num, unit) = (t[..idx].trim(), t[idx..].trim());
    if num.is_empty() || num.parse::<f64>().is_err() {
        return false;
    }
    if !num.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    matches!(
        unit.to_uppercase().as_str(),
        "B" | "K" | "KB" | "M" | "MB" | "G" | "GB" | "T" | "TB"
    )
}

/// 从 `xcrun simctl runtime list` 的输出里解析镜像总大小
///
/// 只认 `Total Disk Images` 那一行，且括号内容必须通过 `is_size_token`。
///
/// 二进制进制是**实测**结论，不是猜的：本机三份 runtime 的 `sizeBytes`
/// 精确总和 26,371,017,423 B，对 `24.6G × 1024³` 偏差 -0.16%（四舍五入级），
/// 对 `24.6G × 1000³` 偏差 +7.2%。所以这里固定用 1024，`si = false`。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn parse_total_disk_image_size(stdout: &str) -> Option<u64> {
    for line in stdout.lines() {
        if !line.contains("Total Disk Images") {
            continue;
        }
        let (start, end) = match (line.find('('), line.find(')')) {
            (Some(s), Some(e)) if e > s => (s, e),
            _ => continue,
        };
        let token = &line[start + 1..end];
        if !is_size_token(token) {
            continue;
        }
        let bytes = parse_size_str(token.trim(), false);
        if bytes > 0 {
            return Some(bytes);
        }
    }
    None
}

/// 扫描 Docker 相关缓存
///
/// - 调用 `docker system df` 获取可回收空间（需要 Docker 运行）
/// - 扫描 ~/.docker/buildx/cache (构建缓存)
/// - 扫描 ~/Library/Containers/com.docker.docker/Data (Docker Desktop 数据)
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_docker_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // 1. Docker daemon 可回收空间（通过 docker system prune 清理）
    if is_docker_available() {
        let reclaimable = get_docker_reclaimable_size();
        if reclaimable > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                // 特殊路径标记，删除时走 docker prune 分支
                path: "docker:system-prune".to_string(),
                size_bytes: reclaimable,
                category: "Docker清理".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Advanced,
                description: format!(
                    "执行 docker system prune -a 清理未使用镜像/容器/网络与构建缓存\n\
                     可回收约 {} 空间，清理后需重新拉取镜像\n\
                     不会清理数据卷（卷可能含数据库等不可重建的数据）",
                    crate::scanner::format_size(reclaimable)
                ),
                ..Default::default()
            });
        }
    }

    // 2. ~/.docker/buildx/cache (BuildKit 构建缓存)
    let buildx_cache = home.join(".docker/buildx/cache");
    if let Ok(size) = dir_size_checked(&buildx_cache) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: buildx_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Docker构建缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "Docker BuildKit 构建缓存，删除后自动重建".to_string(),
                ..Default::default()
            });
        }
    }

    // 3~5. 容器 / 虚拟机数据目录（表驱动，见 container_tools）
    //      登记了 Docker / OrbStack / Parallels / VMware / VirtualBox / UTM /
    //      Rancher：App 仍安装 → 红线只读（删文件破坏镜像或虚拟机磁盘），
    //      App 已卸载 → 孤儿残留可清理（Caution）。
    //      未登记的目录不在这里猜，交给只读的占用分析区。
    let homes = crate::safety::protected_homes();
    let data_home = homes.first().cloned().unwrap_or_else(home_dir);
    for tool in crate::container_tools::active_tools() {
        let installed = crate::container_tools::tool_installed(tool, &homes);
        for root in tool.roots {
            let dir = data_home.join(root.path);
            if let Ok(size) = dir_size_checked(&dir) {
                if size > 0 {
                    let policy = crate::container_tools::root_policy(root, installed);
                    items.push(ScanItem {
                        batch_mtimes: vec![],
                        path: dir.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: root.category.to_string(),
                        selected: false,
                        deletable: policy.deletable,
                        undeletable_reason: policy.reason,
                        batch_paths: Vec::new(),
                        recommend: policy.recommend,
                        description: policy.description,
                        ..Default::default()
                    });
                }
            }
        }
    }

    // 6. OrbStack 镜像可回收量（orbctl 只读查询，命令删除通道可清）
    if is_orbstack_available() {
        let reclaimable = get_orbstack_reclaimable_size();
        // C-07：构造走纯函数，便于单测断言「真实输出 → cleanup 项生成」。
        if let Some(item) = orb_cleanup_item(reclaimable) {
            items.push(item);
        }
    }

    items
}

// =========================================================================
//  AI 模型缓存扫描
// =========================================================================

/// AI CLI 会话历史（Claude Code / Codex）：只展示，不可清理
///
/// 这些目录里是用户的对话记录和会话状态，不是可重建的缓存。
/// 之前完全没有出现在列表里，用户可能用别的清理工具误删；这里显式列出并
/// 标记 `deletable: false`，让清理工具和用户都知道"这是用户数据"。
fn scan_ai_cli_history_info() -> Vec<ScanItem> {
    let home = home_dir();
    let mut items = Vec::new();
    for (rel, name) in [
        (".claude/projects", "Claude Code 会话历史"),
        (".codex/sessions", "Codex 会话历史"),
    ] {
        let path = home.join(rel);
        if !path.is_dir() {
            continue;
        }
        let size = dir_size(&path);
        if size == 0 {
            continue;
        }
        items.push(ScanItem {
            batch_mtimes: vec![],
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: name.to_string(),
            selected: false,
            deletable: false,
            undeletable_reason: "用户数据（对话/会话记录），不参与清理；如需释放空间请手动归档"
                .to_string(),
            recommend: Recommend::Caution,
            description: format!("{}：用户数据，不可清理", name),
            batch_paths: Vec::new(),
            ..Default::default()
        });
    }
    items
}

/// 扫描 AI/ML 模型相关缓存
///
/// 分类展示:
/// - HuggingFace 模型（按 repo 拆分，Caution 级别）
/// - HuggingFace 临时缓存（Safe 级别）
/// - Ollama 模型（Advanced 级别）
/// - PyTorch 缓存（Caution 级别）
/// - llama.cpp 缓存（Safe 级别）
fn scan_ai_model_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // 1. HuggingFace 模型缓存 (~/.cache/huggingface/hub)
    // 目录结构: hub/models--<org>--<name>/snapshots/<hash>/
    let hf_hub = home.join(".cache/huggingface/hub");
    if hf_hub.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&hf_hub) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                let path = entry.path();

                // 只处理 models-- 前缀的目录
                if !name.starts_with("models--") {
                    continue;
                }

                // 解析 org/name: models--<org>--<name>
                let model_id = name.trim_start_matches("models--").replace("--", "/");
                let size = dir_size(&path);
                if size > 10 * 1024 * 1024 {
                    // > 10MB 才展示
                    items.push(ScanItem {
                        batch_mtimes: vec![],
                        path: path.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: "AI模型-HF".to_string(),
                        selected: false,
                        deletable: true,
                        undeletable_reason: String::new(),
                        batch_paths: Vec::new(),
                        recommend: Recommend::Caution,
                        description: format!("HuggingFace 模型 {}，删除后需重新下载", model_id),
                        ..Default::default()
                    });
                }
            }
        }
    }

    // 2. HuggingFace datasets 缓存 (~/.cache/huggingface/datasets)
    let hf_datasets = home.join(".cache/huggingface/datasets");
    if let Ok(size) = dir_size_checked(&hf_datasets) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: hf_datasets.to_string_lossy().to_string(),
                size_bytes: size,
                category: "AI缓存-HF".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "HuggingFace datasets 临时缓存，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // 3. HuggingFace transformers 缓存 (~/.cache/huggingface/transformers)
    let hf_transformers = home.join(".cache/huggingface/transformers");
    if let Ok(size) = dir_size_checked(&hf_transformers) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: hf_transformers.to_string_lossy().to_string(),
                size_bytes: size,
                category: "AI缓存-HF".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "HuggingFace transformers 临时缓存，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // 4. Ollama 模型 (~/.ollama/models)
    // P1-1 增强：按 manifests/<registry>/<library>/<model>:<tag> 逐个拆分，
    // 而不是整个 models 目录一坨。模型是用户主动 pull 的资产，标 Caution +
    // 默认不勾选，让用户能精确删单个旧模型而非全删。
    let ollama_models = home.join(".ollama/models");
    if ollama_models.is_dir() {
        let per_model = scan_ollama_per_model(&ollama_models);
        if !per_model.is_empty() {
            items.extend(per_model);
        } else {
            // manifests 解析不到（空目录/异常结构）时，退回聚合展示。
            if let Ok(size) = dir_size_checked(&ollama_models) {
                if size > 10 * 1024 * 1024 {
                    let model_count = count_ollama_models(&home);
                    let count_desc = if model_count > 0 {
                        format!(
                            "Ollama 本地模型（{} 个），删除后需 ollama pull 重新下载",
                            model_count
                        )
                    } else {
                        "Ollama 本地模型，删除后需 ollama pull 重新下载".to_string()
                    };
                    items.push(ScanItem {
                        batch_mtimes: vec![],
                        path: ollama_models.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: "Ollama模型".to_string(),
                        selected: false,
                        deletable: true,
                        undeletable_reason: String::new(),
                        batch_paths: Vec::new(),
                        recommend: Recommend::Advanced,
                        description: count_desc,
                        ..Default::default()
                    });
                }
            }
        }
    }

    // 5. PyTorch 缓存 (~/.cache/torch)
    let torch_cache = home.join(".cache/torch");
    if let Ok(size) = dir_size_checked(&torch_cache) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: torch_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "PyTorch缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: "PyTorch 缓存（含预训练权重），删除后需重新下载".to_string(),
                ..Default::default()
            });
        }
    }

    // 6. llama.cpp 缓存 (跨平台)
    // macOS: ~/Library/Caches/llama
    // Windows: %USERPROFILE%\.cache\llama
    let llama_cache = {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/llama")
        }
        #[cfg(target_os = "windows")]
        {
            home.join(".cache/llama")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            home.join(".cache/llama")
        }
    };
    if let Ok(size) = dir_size_checked(&llama_cache) {
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: llama_cache.to_string_lossy().to_string(),
                size_bytes: size,
                category: "llama缓存".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Safe,
                description: "llama.cpp 缓存，可安全删除".to_string(),
                ..Default::default()
            });
        }
    }

    // 7. ComfyUI 模型缓存
    // P1-1 增强：扫多个标准安装位置（不写死某个开发者目录），按模型类型
    // 子目录（checkpoints/loras/vae/controlnet/diffusion_models）拆分。
    // 模型是用户主动下载的资产：标 Caution + 默认不勾选，删除需二次确认，
    // 不递归删除整个 models 目录，只按类型子目录列出。
    items.extend(scan_comfyui_models(&home));

    items
}

/// P1-1：扫描 ComfyUI 模型目录。
///
/// 标准 models 子目录：checkpoints / loras / vae / controlnet / diffusion_models /
/// unet / embeddings。每个子目录单独计一项，>100MB 才展示。
/// 候选安装位置（按优先级，去重）：
/// - ~/ComfyUI/models
/// - ~/Downloads/ComfyUI/models
/// - ~/Library/Application Support/ComfyUI/models
fn scan_comfyui_models(home: &Path) -> Vec<ScanItem> {
    let mut candidates: Vec<PathBuf> = vec![
        home.join("ComfyUI/models"),
        home.join("Downloads/ComfyUI/models"),
        home.join("Library/Application Support/ComfyUI/models"),
    ];
    // 去重
    candidates.sort();
    candidates.dedup();

    let model_subdirs = [
        ("checkpoints", "ComfyUI大模型"),
        ("diffusion_models", "ComfyUI扩散模型"),
        ("unet", "ComfyUI UNet"),
        ("loras", "ComfyUI LoRA"),
        ("controlnet", "ComfyUI ControlNet"),
        ("vae", "ComfyUI VAE"),
        ("embeddings", "ComfyUI Embedding"),
    ];

    let mut items = Vec::new();
    for models_root in candidates {
        if !models_root.is_dir() {
            continue;
        }
        for (subdir, category) in model_subdirs {
            let dir = models_root.join(subdir);
            if !dir.is_dir() {
                continue;
            }
            let size = dir_size(&dir);
            if size < 100 * 1024 * 1024 {
                // < 100MB 不展示（单个小模型不值得列出）
                continue;
            }
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: dir.to_string_lossy().to_string(),
                size_bytes: size,
                category: category.to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: format!("ComfyUI {}，删除后需重新下载模型文件", category),
                ..Default::default()
            });
        }
    }
    items
}
///
/// 通过解析 ~/.ollama/models/manifests 目录结构获取
fn count_ollama_models(home: &Path) -> usize {
    let manifests = home.join(".ollama/models/manifests");
    if !manifests.is_dir() {
        return 0;
    }

    let mut count = 0;
    // manifests/<registry>/<library>/<model>:<tag>
    for entry in WalkDir::new(&manifests)
        .max_depth(4)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            count += 1;
        }
    }
    count
}

/// P1-1：按模型逐个拆分 Ollama 缓存。
///
/// manifests 结构：models/manifests/<registry>/<library>/<model>/<tag>
/// 每个 manifest 是一个 JSON，指向若干 blobs（config + layers）。
/// 逐个模型统计其引用的 blob 总大小，而不是把整个 models 目录当一项。
/// 模型是用户主动 pull 的资产：标 Caution + 默认不勾选，需二次确认。
fn scan_ollama_per_model(models_root: &Path) -> Vec<ScanItem> {
    let manifests = models_root.join("manifests");
    let blobs = models_root.join("blobs");
    if !manifests.is_dir() {
        return Vec::new();
    }

    let mut items = Vec::new();
    for entry in WalkDir::new(&manifests)
        .max_depth(4)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let manifest_path = entry.path();
        // 相对 manifests 的路径：<registry>/<library>/<model>/<tag>
        let rel = match manifest_path.strip_prefix(&manifests) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let mut parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if parts.len() < 4 {
            continue;
        }
        // parts: [registry, library, model, tag]
        let tag = parts.pop().unwrap();
        let model = parts.pop().unwrap();
        let library = parts.pop().unwrap();
        let display_name = format!("{}/{}:{}", library, model, tag);

        // 解析 manifest JSON，累加其引用的 blob 大小。
        let size = ollama_model_size(manifest_path, &blobs);
        if size < 10 * 1024 * 1024 {
            // < 10MB 不展示
            continue;
        }

        items.push(ScanItem {
            batch_mtimes: vec![],
            path: manifest_path.to_string_lossy().to_string(),
            size_bytes: size,
            category: "Ollama模型".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: format!(
                "Ollama 模型 {}，删除后需 ollama pull {} 重新下载",
                display_name, display_name
            ),
            ..Default::default()
        });
    }
    items
}

/// 解析单个 ollama manifest JSON，累加其引用的 blob 文件大小。
/// manifest 形如 {"config": {"digest": "sha256:..."}, "layers": [{"digest": "sha256:..."}, ...]}
/// blob 文件命名：blobs/sha256-<hash>
fn ollama_model_size(manifest_path: &Path, blobs_dir: &Path) -> u64 {
    let Ok(content) = std::fs::read_to_string(manifest_path) else {
        return 0;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return 0;
    };
    let mut total: u64 = 0;
    let mut add_digest = |digest: &str| {
        // "sha256:abc..." → blobs/sha256-abc...
        let file_name = digest.replace(':', "-");
        let blob_path = blobs_dir.join(&file_name);
        if let Ok(meta) = std::fs::metadata(&blob_path) {
            total += meta.len();
        }
    };
    if let Some(cfg) = json.get("config").and_then(|c| c.get("digest")) {
        if let Some(d) = cfg.as_str() {
            add_digest(d);
        }
    }
    if let Some(layers) = json.get("layers").and_then(|l| l.as_array()) {
        for layer in layers {
            if let Some(d) = layer.get("digest").and_then(|d| d.as_str()) {
                add_digest(d);
            }
        }
    }
    total
}

// =========================================================================
//  Monorepo 感知扫描
// =========================================================================

/// Monorepo 标记文件列表
const MONOREPO_MARKERS: &[&str] = &[
    "pnpm-workspace.yaml", // pnpm workspace
    "lerna.json",          // Lerna
    "nx.json",             // Nx
    "turbo.json",          // Turborepo
    "rush.json",           // Rush
];

/// 检测目录是否为 monorepo root
fn is_monorepo_root(dir: &Path) -> bool {
    MONOREPO_MARKERS
        .iter()
        .any(|marker| dir.join(marker).exists())
}

/// 识别 monorepo 类型
fn detect_monorepo_type(dir: &Path) -> &'static str {
    if dir.join("pnpm-workspace.yaml").exists() {
        "pnpm"
    } else if dir.join("lerna.json").exists() {
        "lerna"
    } else if dir.join("nx.json").exists() {
        "nx"
    } else if dir.join("turbo.json").exists() {
        "turbo"
    } else if dir.join("rush.json").exists() {
        "rush"
    } else {
        "unknown"
    }
}

/// 统计 monorepo 中包含 package.json 的子包数量
fn count_monorepo_packages(root: &Path) -> usize {
    WalkDir::new(root)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() > 0 && e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                // 跳过 node_modules / .git / dist / build
                if name == "node_modules" || name == ".git" || name == "dist" || name == "build" {
                    return false;
                }
            }
            true
        })
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir() && e.path().join("package.json").exists())
        .count()
}

/// 用 macOS Spotlight 索引（mdfind）全盘查找 monorepo 标记文件，
/// 返回所有 monorepo root（标记文件所在目录）。
///
/// 治本方案：不受 WalkDir max_depth 限制，无论项目藏得多深都能找到。
/// 兜底：Spotlight 未启用/未建索引时返回空，调用方退回 WalkDir 浅爬。
#[cfg(target_os = "macos")]
fn find_monorepo_roots_via_spotlight() -> Vec<PathBuf> {
    use std::os::macos::fs::MetadataExt;
    let mut roots = Vec::new();
    for marker in MONOREPO_MARKERS {
        // mdfind -name 按文件名查，毫秒级命中全盘索引。
        // 单个 marker 调用失败不影响其他 marker（例如 rush.json 在某些
        // Spotlight 配置下可能返回非零），跳过该 marker 继续即可。
        let output = match std::process::Command::new("/usr/bin/mdfind")
            .args(["-name", marker])
            .output()
        {
            Ok(o) if o.status.success() => o,
            // 单个 marker 调用失败不影响其他 marker，跳过该 marker 继续即可。
            _ => continue,
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let path = PathBuf::from(line.trim());
            // 必须是真实存在的标记文件
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() => m,
                _ => continue,
            };
            // 过滤噪音：路径含 node_modules 的（resolve 测试 fixture 等）
            // 不是真实 monorepo root
            if path.components().any(|c| c.as_os_str() == "node_modules") {
                continue;
            }
            // 过滤系统目录和不可访问路径
            let parent = match path.parent() {
                Some(p) => p,
                None => continue,
            };
            if parent
                .components()
                .any(|c| c.as_os_str() == "Library" || c.as_os_str() == "System")
            {
                continue;
            }
            // 确认父目录可读（避免登记后 scan 失败）
            if meta.st_dev() == 0 {
                continue;
            }
            roots.push(parent.to_path_buf());
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// 非 macOS 平台返回空（Windows/Linux 无 Spotlight，调用方走 WalkDir 兜底）
#[cfg(not(target_os = "macos"))]
fn find_monorepo_roots_via_spotlight() -> Vec<PathBuf> {
    Vec::new()
}

/// 扫描 Monorepo 的所有子包 node_modules
///
/// 在项目搜索路径下查找 monorepo root，聚合展示所有子包的 node_modules
/// D-05：把 monorepo 命中到的各子包 `node_modules` 聚合成单个展示项。
/// `min_size` 参数化便于单测用小阈值；生产传 50MB。抽成纯函数供
/// `scan_monorepo_caches` 与单测共用，测试调用被测逻辑本身。
fn build_monorepo_item(
    monorepo_root: &Path,
    nm_dirs: &[PathBuf],
    min_size: u64,
) -> Option<ScanItem> {
    let mut total_size: u64 = 0;
    let mut all_paths: Vec<String> = Vec::new();
    // 统计 root 属主（当前用户无法删除）的子包数量
    let mut root_owned_count: usize = 0;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid 是 POSIX 无副作用的纯查询。
        let current_uid = unsafe { libc::geteuid() };
        for nm in nm_dirs {
            // 只登记当前用户属主的 node_modules（能真正删除）
            let is_root_owned = std::fs::symlink_metadata(nm)
                .map(|m| m.uid() != current_uid)
                .unwrap_or(true); // stat 失败时保守视为不可删
            if is_root_owned {
                root_owned_count += 1;
                continue;
            }
            let size = dir_size(nm);
            if size > 0 {
                total_size += size;
                all_paths.push(nm.to_string_lossy().to_string());
            }
        }
    }
    #[cfg(not(unix))]
    {
        for nm in nm_dirs {
            let size = dir_size(nm);
            if size > 0 {
                total_size += size;
                all_paths.push(nm.to_string_lossy().to_string());
            }
        }
    }
    // 只展示 >= min_size 的 monorepo（生产 50MB）。
    // 例外：如果全是 root 属主子包（total_size=0 但 root_owned_count>0），
    // 也要显示这个 Monorepo 项，让用户知道「这里有东西需要管理员权限」，
    // 而不是直接消失让用户以为没扫描到。
    if total_size < min_size && root_owned_count == 0 {
        return None;
    }
    let mono_type = detect_monorepo_type(monorepo_root);
    let pkg_count = count_monorepo_packages(monorepo_root);
    let root_name = monorepo_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| monorepo_root.to_string_lossy().to_string());
    // 描述里明确告知用户哪些子包需要管理员权限
    let root_owned_note = if root_owned_count > 0 && all_paths.is_empty() {
        // 全 root 属主：当前用户完全无法清理
        format!(
            "\n⚠️ {} 个子包的 node_modules 全部为 root 属主，需管理员权限才能删除（当前无法清理）",
            root_owned_count
        )
    } else if root_owned_count > 0 {
        format!(
            "\n⚠️ {} 个子包的 node_modules 为 root 属主，需管理员权限才能删除（未包含在下方清理项中）",
            root_owned_count
        )
    } else {
        String::new()
    };
    Some(ScanItem {
        batch_mtimes: vec![],
        path: format!("Monorepo: {} ({} 个子包)", root_name, pkg_count),
        size_bytes: total_size,
        category: "Monorepo依赖".to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: all_paths,
        recommend: Recommend::Safe,
        description: format!(
            "{} monorepo，包含 {} 个子包的 node_modules\n\
             删除后需在 root 目录执行 {} install 恢复{}",
            mono_type,
            pkg_count,
            match mono_type {
                "pnpm" => "pnpm",
                "lerna" | "nx" | "turbo" | "rush" => "npm",
                _ => "npm/pnpm",
            },
            root_owned_note
        ),
        ..Default::default()
    })
}

fn scan_monorepo_caches() -> Vec<ScanItem> {
    let mut items = Vec::new();

    // 治本：优先用 Spotlight 索引（mdfind）全盘找 monorepo root，
    // 不受 WalkDir max_depth 限制。Spotlight 未启用时返回空。
    let spotlight_roots = find_monorepo_roots_via_spotlight();

    if !spotlight_roots.is_empty() {
        // Spotlight 命中：按搜索路径过滤（只保留在扫描范围内的 root）
        let search_paths = get_project_search_paths();
        for monorepo_root in spotlight_roots {
            // 只处理落在项目搜索路径下的 monorepo（避免扫到系统/无关目录）
            if !search_paths
                .iter()
                .any(|base| monorepo_root.starts_with(base))
            {
                continue;
            }
            let nm_dirs = search_dirs_with_mode(
                &monorepo_root,
                "node_modules",
                5,
                SearchDirsMode::AllowTargetItself,
            );
            if nm_dirs.is_empty() {
                continue;
            }
            crate::provenance::register_root(&monorepo_root);
            if let Some(item) = build_monorepo_item(&monorepo_root, &nm_dirs, 50 * 1024 * 1024) {
                items.push(item);
            }
        }
        return items;
    }

    // 兜底：Spotlight 不可用/未建索引时，退回 WalkDir 浅爬（max_depth=3）
    for base in get_project_search_paths() {
        // 在 base 下 3 层深度查找 monorepo root
        let mut monorepo_roots: Vec<PathBuf> = Vec::new();

        for entry in WalkDir::new(&base)
            .max_depth(3)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() > 0 && e.file_type().is_dir() {
                    if crate::scanner::fs_guard::should_skip_traversal(e.path()) {
                        return false;
                    }
                    #[cfg(target_os = "windows")]
                    {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                        if std::fs::symlink_metadata(e.path())
                            .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                            .unwrap_or(true)
                        {
                            return false;
                        }
                    }
                    let name = e.file_name().to_string_lossy();
                    if name == "node_modules" || name == ".git" || name == ".svn" || name == ".hg" {
                        return false;
                    }
                }
                true
            })
            .filter_map(|e| e.ok())
        {
            if entry.file_type().is_dir() && is_monorepo_root(entry.path()) {
                monorepo_roots.push(entry.path().to_path_buf());
            }
        }

        // 去重：移除嵌套的 monorepo root
        monorepo_roots.sort();
        monorepo_roots.dedup();
        // 先克隆一份用于比较，避免 retain 的可变借用与闭包内的不可变借用冲突
        let all_roots = monorepo_roots.clone();
        monorepo_roots.retain(|root| {
            !all_roots
                .iter()
                .any(|other| other != root && root.starts_with(other))
        });

        // 对每个 monorepo root，扫描所有子包的 node_modules
        for monorepo_root in monorepo_roots {
            let nm_dirs = search_dirs_with_mode(
                &monorepo_root,
                "node_modules",
                5,
                SearchDirsMode::AllowTargetItself,
            );
            if nm_dirs.is_empty() {
                continue;
            }
            crate::provenance::register_root(&monorepo_root);
            if let Some(item) = build_monorepo_item(&monorepo_root, &nm_dirs, 50 * 1024 * 1024) {
                items.push(item);
            }
        }
    }

    items
}

// =========================================================================
//  孤儿 LaunchAgent/LaunchDaemon 检测
// =========================================================================

/// 扫描指向已卸载应用的 LaunchAgent/LaunchDaemon plist 文件
///
/// 扫描以下目录中的 .plist 文件：
/// - ~/Library/LaunchAgents（用户级，可删除）
/// - /Library/LaunchAgents（系统级，仅展示不可删）
/// - /Library/LaunchDaemons（系统级，仅展示不可删）
///
/// 使用 `plutil -p` 解析 plist，提取 Program 或 ProgramArguments 中的可执行路径，
/// 若路径指向的程序不存在，则判定为孤儿项。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_orphaned_launchd() -> Vec<ScanItem> {
    let home = home_dir();
    let scan_dirs: Vec<(PathBuf, bool)> = vec![
        // (目录, 是否用户级可删除)
        (home.join("Library/LaunchAgents"), true),
        (PathBuf::from("/Library/LaunchAgents"), false),
        (PathBuf::from("/Library/LaunchDaemons"), false),
    ];

    let mut items = Vec::new();

    for (dir, is_user_level) in scan_dirs {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.is_empty() || !name.ends_with(".plist") {
                continue;
            }

            // 使用 plutil -p 解析 plist
            let program_path = match extract_program_from_plist(&path) {
                Some(p) => p,
                None => continue,
            };

            // 检查程序是否存在
            if std::path::Path::new(&program_path).exists() {
                continue;
            }

            // 程序不存在 → 孤儿项
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);

            let level_label = if is_user_level {
                "用户级"
            } else {
                "系统级"
            };
            let category = format!("孤儿服务-{}", level_label);

            let (deletable, reason, recommend) = if is_user_level {
                (true, String::new(), Recommend::Safe)
            } else {
                (
                    false,
                    "系统级 LaunchDaemon/Agent，需在终端用 sudo 手动删除".to_string(),
                    Recommend::Advanced,
                )
            };

            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: size,
                category,
                selected: false,
                deletable,
                undeletable_reason: reason,
                batch_paths: Vec::new(),
                recommend,
                description: format!(
                    "指向 {} 的服务已失效（程序已被卸载），{}",
                    program_path,
                    if is_user_level {
                        "可安全删除此 plist".to_string()
                    } else {
                        format!("需手动清理：sudo rm \"{}\"", path.display())
                    }
                ),
                ..Default::default()
            });
        }
    }

    items
}

/// 从 plist 文件中提取程序路径
///
/// 使用 `plutil -p` 输出人类可读格式，然后查找 Program 或 ProgramArguments 键。
/// plutil -p 输出格式示例：
///   "Program" => "/usr/bin/foo"
///   "ProgramArguments" => [
///     0 => "/usr/bin/foo"
///     1 => "-bar"
///   ]
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn extract_program_from_plist(plist_path: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/plutil")
        .arg("-p")
        .arg(plist_path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut in_program_args = false;

    for line in stdout.lines() {
        let trimmed = line.trim();

        // 优先匹配 "Program" => "/path"（单值键）
        if trimmed.contains("\"Program\"") && trimmed.contains("=>") {
            if let Some(p) = extract_quoted_value(trimmed) {
                return Some(p);
            }
        }

        // 跟踪 ProgramArguments 数组
        if trimmed.contains("\"ProgramArguments\"") {
            in_program_args = true;
            continue;
        }

        if in_program_args {
            // 数组结束
            if trimmed.starts_with(']') {
                in_program_args = false;
                continue;
            }
            // 数组第一个元素（索引 0）通常是可执行路径
            if trimmed.starts_with("0") || trimmed.contains("\"/") {
                if let Some(p) = extract_quoted_value(trimmed) {
                    // 只接受绝对路径
                    if p.starts_with('/') {
                        return Some(p);
                    }
                }
            }
        }
    }

    None
}

/// 从 plutil 输出行中提取引号包裹的路径值
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn extract_quoted_value(line: &str) -> Option<String> {
    // 查找 => 后面的引号字符串
    let after_arrow = line.split("=>").nth(1)?;
    let after_arrow = after_arrow.trim();

    // 匹配 "..." 格式
    if let Some(rest) = after_arrow.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_string());
        }
    }

    None
}

// =========================================================================
//  .DS_Store 文件清理
// =========================================================================

/// 扫描用户主目录下的 .DS_Store 文件
///
/// .DS_Store 是 Finder 自动生成的目录元数据文件（保存图标位置、排序方式等），
/// 可安全删除，Finder 会在下次访问目录时自动重建。
///
/// 目录遍历时是否应跳过该目录
///
/// 黑名单里混着两种形式：单个目录名（`node_modules`）和带斜杠的相对路径
/// （`Library/Caches`）。原来对后者也用 `name == skip` 比较，而 `name` 只是
/// 单个文件名 —— 那些带斜杠的项**永不生效**，遍历仍会深入
/// Caches / Application Support 这些动辄几十 GB 的目录。
///
/// 抽成自由函数是为了能单测：这条过滤规则错了不会报错，只会默默变慢。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn should_skip_dir_entry(name: &str, path: &std::path::Path, skip_dirs: &[&str]) -> bool {
    for skip in skip_dirs {
        if skip.contains('/') {
            // 按路径后缀匹配；要求前导分隔符，避免 "...FooLibrary/Caches" 误伤
            let p = path.to_string_lossy().replace('\\', "/");
            if p.ends_with(&format!("/{}", skip)) {
                return true;
            }
        } else if name == *skip {
            return true;
        }
    }
    false
}

/// 递归扫描主目录（最大深度 5），跳过系统保护目录和大型缓存目录，
/// 将所有 .DS_Store 路径聚合为单个 ScanItem，通过 batch_paths 批量删除。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn scan_ds_store_files() -> Vec<ScanItem> {
    let home = home_dir();
    let mut ds_store_paths: Vec<String> = Vec::new();
    let mut total_size: u64 = 0;

    // 跳过这些子目录（避免深入无意义的缓存/系统目录）
    let skip_dirs: &[&str] = &[
        ".Trash",
        ".git",
        "Library/Caches",
        "Library/Developer",
        "Library/Application Support",
        "Library/Containers",
        "Library/Group Containers",
        "Library/Mail",
        "Library/Messages",
        "Library/Metadata",
        "Library/Mobile Documents",
        "Library/Photos",
        "Library/Suggestions",
        "Library/VoiceTrigger",
        "node_modules",
        "target",
        ".npm",
        ".cargo",
        ".gradle",
        ".m2",
        "Movies",
        "Pictures",
        "Music",
    ];

    for entry in WalkDir::new(&home)
        .max_depth(5)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() > 0 && e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                // 跳过黑名单目录
                //
                // 黑名单里混有两种形式：单个目录名（"node_modules"）和带斜杠的
                // 相对路径（"Library/Caches"）。原实现对后者也用 `name == skip`
                // 比较，而 name 只是单个文件名 —— 这些项**永不生效**，
                // 遍历仍会深入 Caches / Application Support 等目录。
                if should_skip_dir_entry(&name, e.path(), skip_dirs) {
                    return false;
                }
                // 跳过隐藏目录（.开头），但允许 .DS_Store 所在的当前层
                if name.starts_with('.') && e.depth() > 0 {
                    return false;
                }
            }
            true
        })
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_string_lossy();
            if name == ".DS_Store" {
                let full = entry.path().to_string_lossy().to_string();
                // 安全闸门前移到扫描期：只纳入通过 safety 检查的成员。
                // 位于清单管理目录（go/pkg/mod、node_modules 等）内的 .DS_Store
                // 会被判 Danger，必须在这里就排除——否则它进入聚合项后，用户点
                // “安全清理”时仍会在删除阶段被拦（违背“安全项=必可删”的约定）。
                if !crate::safety::gate_allows(&full, "DS_Store") {
                    continue;
                }
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                total_size += size;
                ds_store_paths.push(full);
            }
        }
    }

    if ds_store_paths.is_empty() {
        return Vec::new();
    }

    let count = ds_store_paths.len();

    vec![ScanItem { batch_mtimes: vec![],
        path: format!("~/ 下的 .DS_Store 文件 ({} 个)", count),
        size_bytes: total_size,
        category: "DS_Store".to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths: ds_store_paths,
        recommend: Recommend::Safe,
        description: format!(
            "Finder 自动生成的目录元数据文件，共 {} 个。\n删除后 Finder 会在访问目录时自动重建，无任何风险。",
            count
        ),
        ..Default::default()
    }]
}

// =========================================================================
//  Windows 专属扫描器
// =========================================================================

/// 扫描 WSL2 vhdx 虚拟磁盘文件（Windows 独家卖点）
///
/// WSL2 发行版使用 vhdx 虚拟磁盘文件，删除文件后空间不会自动回收，
/// 需要 `wsl --shutdown` + `diskpart compact` 压缩。这是 maclean Windows 版的差异化功能。
#[cfg(target_os = "windows")]
fn scan_wsl2_vhdx() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let local_appdata = match std::env::var("LOCALAPPDATA") {
        Ok(v) => PathBuf::from(v),
        Err(_) => return items,
    };

    // WSL2 发行版 vhdx 路径: %LOCALAPPDATA%\Packages\{distro}\LocalState\
    let packages_dir = local_appdata.join("Packages");
    if !packages_dir.is_dir() {
        return items;
    }

    // 扫描所有 WSL 相关的包目录
    let wsl_patterns = ["CanonicalGroupLimited", "Microsoft.WSL"];
    for entry in std::fs::read_dir(&packages_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir_name = entry.file_name().to_string_lossy().to_string();
        if !wsl_patterns.iter().any(|p| dir_name.contains(p)) {
            continue;
        }

        let local_state = entry.path().join("LocalState");
        if !local_state.is_dir() {
            continue;
        }

        // 查找 vhdx 文件
        for vhdx_entry in std::fs::read_dir(&local_state)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = vhdx_entry.path();
            let filename = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !filename.ends_with(".vhdx") {
                continue;
            }

            if let Ok(meta) = vhdx_entry.metadata() {
                let size = meta.len();
                if size > 100 * 1024 * 1024 {
                    // > 100MB
                    items.push(ScanItem { batch_mtimes: vec![],
                        path: path.to_string_lossy().to_string(),
                        size_bytes: size,
                        category: "WSL2虚拟磁盘".to_string(),
                        selected: false,
                        deletable: false, // 不可直接删除，需要压缩
                        undeletable_reason: "需要先 wsl --shutdown，再用 diskpart compact 压缩".to_string(),
                        batch_paths: Vec::new(),
                        recommend: Recommend::Advanced,
                        description: format!(
                            "WSL2 发行版虚拟磁盘（{}）。\n删除文件后空间不会自动回收，需要压缩 vhdx 才能释放空间。",
                            filename
                        ),
                        ..Default::default()
                    });
                }
            }
        }
    }

    items
}

#[cfg(target_os = "windows")]
fn bounded_windows_display_size(path: &Path) -> Option<u64> {
    let path = path.to_path_buf();
    // TEMP/Windows Update 都是只读展示、不可直接删除的根。不能让它们的
    // 全递归统计拖住后面的精确可删缓存，更不能让整个 dev_cache 超时后
    // 把已经扫到的候选全部丢弃。超时仅省略该展示项，并由调用方记日志。
    crate::scanner::scan_with_timeout(std::time::Duration::from_secs(5), move || dir_size(&path))
}

#[cfg(target_os = "windows")]
fn scan_windows_thumbnails() -> Vec<ScanItem> {
    let mut items = Vec::new();
    // 缩略图缓存 (%LOCALAPPDATA%\Microsoft\Windows\Explorer)
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let thumb_cache = PathBuf::from(local_appdata).join("Microsoft/Windows/Explorer");
        if thumb_cache.is_dir() {
            let mut thumb_size: u64 = 0;
            let mut thumb_paths: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&thumb_cache) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let filename = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if filename.starts_with("thumbcache_") || filename.starts_with("iconcache_") {
                        if let Ok(meta) = entry.metadata() {
                            thumb_size += meta.len();
                            thumb_paths.push(path.to_string_lossy().to_string());
                        }
                    }
                }
            }
            if thumb_size > 0 {
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: thumb_cache.to_string_lossy().to_string(),
                    size_bytes: thumb_size,
                    category: "Windows缩略图".to_string(),
                    selected: false,
                    deletable: true,
                    undeletable_reason: String::new(),
                    batch_paths: thumb_paths,
                    recommend: Recommend::Safe,
                    description: "Windows 资源管理器缩略图缓存，删除后自动重建".to_string(),
                    ..Default::default()
                });
            }
        }
    }
    items
}

/// 扫描 Windows 临时文件和只读系统缓存占用。
#[cfg(target_os = "windows")]
fn scan_windows_temp() -> Vec<ScanItem> {
    let mut items = Vec::new();
    let home = home_dir();

    // %TEMP% 目录
    let temp_dir = std::env::var("TEMP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Local/Temp"));
    if temp_dir.is_dir() {
        let size = bounded_windows_display_size(&temp_dir).unwrap_or_else(|| {
            crate::logger::warn("Windows TEMP 体积统计超时；仅省略不可删的整根展示项");
            0
        });
        if size > 0 {
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: temp_dir.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Windows临时文件".to_string(),
                selected: false,
                // 整个 TEMP 根包含安装器/运行中进程的临时状态，且尚未完成
                // 逐文件、reparse 与占用边界验收。保留占用展示，但不把整根
                // 作为可递归删除候选；应使用系统存储清理或后续精确枚举。
                deletable: false,
                undeletable_reason:
                    "暂不支持直接递归删除整个 TEMP；请退出安装程序和运行中的应用，并使用 Windows 存储清理"
                        .to_string(),
                batch_paths: Vec::new(),
                recommend: Recommend::Advanced,
                description: "Windows 用户临时目录；整根直接删除尚未通过安全边界验收"
                    .to_string(),
                ..Default::default()
            });
        }
    }

    // Windows 更新缓存 (%WINDIR%\SoftwareDistribution\Download)
    if let Ok(windir) = std::env::var("WINDIR") {
        let win_update = PathBuf::from(windir).join("SoftwareDistribution/Download");
        if win_update.is_dir() {
            let size = bounded_windows_display_size(&win_update).unwrap_or_else(|| {
                crate::logger::warn("Windows Update 体积统计超时；仅省略不可删的展示项");
                0
            });
            if size > 0 {
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: win_update.to_string_lossy().to_string(),
                    size_bytes: size,
                    category: "Windows更新缓存".to_string(),
                    selected: false,
                    deletable: false,
                    undeletable_reason:
                        "不直接清理 Windows Update 目录；请使用 Windows 存储设置或磁盘清理"
                            .to_string(),
                    batch_paths: Vec::new(),
                    recommend: Recommend::Advanced,
                    description: "Windows Update 下载缓存；仅展示占用，不直接删除".to_string(),
                    ..Default::default()
                });
            }
        }
    }

    items
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsDiagnosticCacheKind {
    CrashDumps,
    WindowsErrorReports,
    DirectXShaderCache,
}

#[cfg(any(target_os = "windows", test))]
impl WindowsDiagnosticCacheKind {
    fn category(self) -> &'static str {
        match self {
            Self::CrashDumps => "Windows崩溃转储",
            Self::WindowsErrorReports => "Windows错误报告",
            Self::DirectXShaderCache => "DirectX着色器缓存",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::CrashDumps => {
                "应用程序崩溃转储（.dmp），仅用于调试；正在写入或被占用的文件会保留"
            }
            Self::WindowsErrorReports => {
                "当前用户的 Windows 错误报告队列与归档文件；不包含系统级 WER 或注册表配置"
            }
            Self::DirectXShaderCache => {
                "DirectX 着色器缓存，系统和应用会自动重建；占用中的文件会跳过"
            }
        }
    }

    fn matches_file(self, path: &Path) -> bool {
        match self {
            Self::CrashDumps => path
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("dmp")),
            // WER 报告目录通常含 Report.wer、WERxxx.tmp 与转储；只收报告/归档
            // 中明确的文件类型，绝不把整个 ReportArchive 或 WER 根交给删除器。
            Self::WindowsErrorReports => path.extension().is_some_and(|ext| {
                ["wer", "dmp", "tmp"]
                    .iter()
                    .any(|allowed| ext.to_string_lossy().eq_ignore_ascii_case(allowed))
            }),
            Self::DirectXShaderCache => path.is_file(),
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn push_diagnostic_file(
    files: &mut Vec<(PathBuf, u64)>,
    path: &Path,
    metadata: &std::fs::Metadata,
) {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return;
        }
    }
    files.push((path.to_path_buf(), metadata.len()));
}

#[cfg(any(target_os = "windows", test))]
fn collect_diagnostic_files(root: &Path, kind: WindowsDiagnosticCacheKind) -> Vec<(PathBuf, u64)> {
    let mut files = Vec::new();
    if !root.is_dir() {
        return files;
    }
    let mut walker = WalkDir::new(root)
        .follow_links(false)
        .same_file_system(true)
        .max_depth(match kind {
            WindowsDiagnosticCacheKind::CrashDumps => 1,
            WindowsDiagnosticCacheKind::WindowsErrorReports => 5,
            WindowsDiagnosticCacheKind::DirectXShaderCache => 4,
        })
        .into_iter();
    while let Some(entry) = walker.next() {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if entry.file_type().is_symlink() {
            if entry.file_type().is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if entry.file_type().is_dir()
                && entry
                    .metadata()
                    .map(|m| m.file_attributes() & 0x400 != 0)
                    .unwrap_or(false)
            {
                walker.skip_current_dir();
                continue;
            }
        }
        if !path.is_file() || !kind.matches_file(path) {
            continue;
        }
        if let Ok(metadata) = entry.metadata() {
            push_diagnostic_file(&mut files, path, &metadata);
        }
    }
    files
}

#[cfg(any(target_os = "windows", test))]
fn diagnostic_scan_item(
    local_app_data: &Path,
    kind: WindowsDiagnosticCacheKind,
) -> Option<ScanItem> {
    let roots: Vec<PathBuf> = match kind {
        WindowsDiagnosticCacheKind::CrashDumps => {
            vec![local_app_data.join("CrashDumps")]
        }
        WindowsDiagnosticCacheKind::WindowsErrorReports => {
            let wer = local_app_data.join("Microsoft").join("Windows").join("WER");
            ["ReportQueue", "ReportArchive", "Temp"]
                .into_iter()
                .map(|name| wer.join(name))
                .collect()
        }
        WindowsDiagnosticCacheKind::DirectXShaderCache => {
            vec![local_app_data.join("D3DSCache")]
        }
    };
    let files: Vec<(PathBuf, u64)> = roots
        .iter()
        .flat_map(|root| collect_diagnostic_files(root, kind))
        .collect();
    if files.is_empty() {
        return None;
    }
    let size_bytes = files.iter().map(|(_, size)| *size).sum();
    let batch_paths: Vec<String> = files
        .into_iter()
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect();
    Some(ScanItem {
        batch_mtimes: vec![],
        // 描述路径不是删除目标；真正执行只使用 batch_paths 中的具体文件。
        path: format!("{} ({} 个文件)", kind.category(), batch_paths.len()),
        size_bytes,
        category: kind.category().to_string(),
        selected: false,
        deletable: true,
        undeletable_reason: String::new(),
        batch_paths,
        recommend: Recommend::Safe,
        description: kind.description().to_string(),
        ..Default::default()
    })
}

/// 当前用户的诊断/着色器缓存。系统级更新缓存、WinSxS、Prefetch 和整个
/// SoftwareDistribution 不在此开放：它们需要服务状态、管理员或官方通道。
#[cfg(target_os = "windows")]
fn scan_windows_user_diagnostic_caches() -> Vec<ScanItem> {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return Vec::new();
    };
    [
        WindowsDiagnosticCacheKind::CrashDumps,
        WindowsDiagnosticCacheKind::WindowsErrorReports,
        WindowsDiagnosticCacheKind::DirectXShaderCache,
    ]
    .into_iter()
    .filter_map(|kind| diagnostic_scan_item(&local_app_data, kind))
    .collect()
}

/// T-037（W-13）：Docker Desktop for Windows 的镜像盘目录。
///
/// 4.30 起镜像盘从 `%APPDATA%\Docker\wsl\data\ext4.vhdx` 搬到了
/// `%LOCALAPPDATA%\Docker\wsl\disk\docker_data.vhdx`。旧实现只认前者，
/// 升级过的机器上"开发者缓存"里永远看不到 Docker 那几十 GB —— 不报错、也没提示。
///
/// 两个位置都给出来（存量机器仍可能用旧路径），由调用方逐个探测存在性。
/// 纯函数，开发机（macOS）上可直接测。
pub fn docker_windows_vhdx_dirs(
    appdata: Option<&std::path::Path>,
    localappdata: Option<&std::path::Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = localappdata {
        // 新版：diskWSL 镜像盘
        dirs.push(local.join("Docker").join("wsl").join("disk"));
    }
    if let Some(roaming) = appdata {
        // 旧版：dataWSL 镜像盘
        dirs.push(roaming.join("Docker").join("wsl").join("data"));
    }
    dirs
}

/// 扫描 Docker Desktop for Windows 数据
#[cfg(target_os = "windows")]
fn scan_docker_windows() -> Vec<ScanItem> {
    let mut items = Vec::new();

    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let localappdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    for docker_data in docker_windows_vhdx_dirs(appdata.as_deref(), localappdata.as_deref()) {
        let Ok(entries) = std::fs::read_dir(&docker_data) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let filename = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !filename.ends_with(".vhdx") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let size = meta.len();
            if size == 0 {
                continue;
            }
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: size,
                category: "Docker虚拟机".to_string(),
                selected: false,
                deletable: false,
                undeletable_reason:
                    "需要先退出 Docker Desktop 并运行 docker system prune -a".to_string(),
                batch_paths: Vec::new(),
                recommend: Recommend::Advanced,
                description: format!(
                    "Docker Desktop WSL2 虚拟磁盘（{}）。\n建议: docker system prune -a 清理后压缩 vhdx",
                    filename
                ),
                ..Default::default()
            });
        }
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_dev_item(path: &str, size: u64) -> ScanItem {
        ScanItem {
            batch_mtimes: vec![],
            path: path.to_string(),
            size_bytes: size,
            category: "test".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Safe,
            description: String::new(),
            ..Default::default()
        }
    }

    struct DiagnosticFixture(PathBuf);

    impl DiagnosticFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "maclean-diagnostic-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for DiagnosticFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn windows_diagnostic_scan_only_emits_precise_cache_files() {
        let f = DiagnosticFixture::new();
        let dump = f.write("CrashDumps/app.exe.123.dmp", b"dump");
        let kept = f.write("CrashDumps/settings.ini", b"keep");
        let wer = f.write(
            "Microsoft/Windows/WER/ReportQueue/AppCrash_test/Report.wer",
            b"report",
        );
        let shader = f.write("D3DSCache/abc/def.bin", b"shader");
        let outside = f.write("Microsoft/Windows/WEROther/outside.wer", b"outside");

        let crash = diagnostic_scan_item(&f.0, WindowsDiagnosticCacheKind::CrashDumps)
            .expect("崩溃转储应生成聚合项");
        assert_eq!(
            crash
                .batch_paths
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            vec![dump]
        );
        assert_eq!(crash.size_bytes, 4);
        assert!(crash.deletable && crash.batch_paths.len() == 1);

        let reports = diagnostic_scan_item(&f.0, WindowsDiagnosticCacheKind::WindowsErrorReports)
            .expect("WER 报告应生成聚合项");
        assert_eq!(
            reports
                .batch_paths
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            vec![wer]
        );
        assert!(!reports
            .batch_paths
            .iter()
            .any(|p| p == &kept.to_string_lossy().to_string()));

        let graphics = diagnostic_scan_item(&f.0, WindowsDiagnosticCacheKind::DirectXShaderCache)
            .expect("着色器缓存应生成聚合项");
        assert_eq!(
            graphics
                .batch_paths
                .iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            vec![shader]
        );
        assert!(!graphics
            .batch_paths
            .iter()
            .any(|p| p == &outside.to_string_lossy().to_string()));

        // 空目录/不存在目录不是“可安全清空整个系统根”的授权。
        let empty =
            diagnostic_scan_item(&f.0.join("missing"), WindowsDiagnosticCacheKind::CrashDumps);
        assert!(empty.is_none());
    }

    #[test]
    fn dev_cache_dedup_removes_repeated_pip_path_and_keeps_total() {
        // C-02：同一次 scan 里 pip 缓存路径被 scan_pip_caches 与
        // scan_python_caches 各 push 一次，收尾去重后只留一项、
        // total_size 不翻倍。反向验证：把 dedup_items_by_path 改成恒真
        // （不去重），下面断言会变红。
        let pip = "/Users/u/Library/Caches/pip";
        let items = vec![
            mk_dev_item(pip, 100),
            mk_dev_item("/Users/u/.cache/conda", 200),
            mk_dev_item(pip, 100),
        ];
        let out = dedup_items_by_path(items);
        assert_eq!(out.len(), 2, "重复路径必须只留一项");
        let total: u64 = out.iter().map(|i| i.size_bytes).sum();
        assert_eq!(total, 300, "total_size 不得因重复项翻倍");
        assert_eq!(out.iter().filter(|i| i.path == pip).count(), 1);
    }

    #[test]
    fn dev_cache_dedup_drops_nested_homebrew_child() {
        // C-03：Homebrew 整目录与其 downloads 子目录同时入列，父项
        // dir_size 已含子项，必须只保留父项，杜绝父子嵌套重复计体积。
        // 反向验证：把 dedup_items_by_path 的包含剔除去掉，子项会留下 → 红。
        // 用真实 home 构造绝对路径：`/Users/u/...` 在 Windows 上只是
        // rooted 而非 absolute，生产去重里的 `is_absolute()` 守卫会直接跳过。
        let base = home_dir().join("Library/Caches/Homebrew");
        let parent = base.to_string_lossy().into_owned();
        let child = base.join("downloads").to_string_lossy().into_owned();
        let items = vec![mk_dev_item(&parent, 1000), mk_dev_item(&child, 400)];
        let out = dedup_items_by_path(items);
        assert_eq!(out.len(), 1, "被父项包含的子项必须剔除");
        assert_eq!(out[0].path, parent);
        assert_eq!(out[0].size_bytes, 1000, "父项体积已含子项，不得再叠加");
    }

    #[test]
    fn orbstack_real_output_produces_cleanup_item() {
        // C-07：用 orbctl list 真实输出样例，断言 stopped 行尺寸被
        // 正确解析（数值+单位拼接）并生成 orbstack:system-clean 项。
        // 反向验证：把生产改回「只传 cols[5]」或解析函数恒 0，
        // reclaimable==0 → 不生成项 → 断言变红。
        let running = "ubuntu  running  ubuntu  noble  arm64  2.4 GB  192.168.139.195";
        let stopped = "debian  stopped  debian  bookworm  arm64  800 MB  -";
        let stopped2 = "alpine  stopped  alpine  edge  arm64  1.5 GB  -";
        assert_eq!(orb_reclaimable_line_bytes(running), 0, "running 不计入");
        let reclaimable =
            orb_reclaimable_line_bytes(stopped) + orb_reclaimable_line_bytes(stopped2);
        assert_eq!(
            reclaimable,
            800 * 1_000_000 + 1_500_000_000,
            "stopped 行尺寸应解析为字节"
        );
        let item = orb_cleanup_item(reclaimable).expect("有可回收量应生成清理项");
        assert_eq!(item.path, "orbstack:system-clean");
        assert_eq!(item.size_bytes, reclaimable);
        assert!(orb_cleanup_item(0).is_none(), "0 可回收量不生成项");
    }

    #[test]
    fn device_support_versions_ignore_plain_files_and_symlinks() {
        // C-15：普通文件 / 软链不得挤进版本排序成为「最新版」。
        // 反向验证：去掉 collect_device_support_versions 的 is_dir /
        // !is_symlink 守卫，文件或软链会进 versions → 断言变红。
        let tmp = std::env::temp_dir().join(format!("maclean_devsupport_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::create_dir_all(tmp.join("16.0")).unwrap();
        std::fs::create_dir_all(tmp.join("17.0")).unwrap();
        // 名字像更高版本的普通文件与软链（旧实现会把它们排成 latest）
        std::fs::write(tmp.join("99.0"), b"not a dir").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.join("16.0"), tmp.join("18.0")).unwrap();

        let versions = collect_device_support_versions(&tmp);
        assert_eq!(versions.len(), 2, "只应有 2 个真实版本目录");
        assert!(versions
            .iter()
            .all(|(n, _, _, _)| n == "16.0" || n == "17.0"));
        assert_eq!(versions.last().unwrap().0, "17.0", "最新版必须是真实目录");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn monorepo_with_multiple_packages_produces_aggregate_item() {
        // D-05：monorepo 下多个子包各有 node_modules。旧实现 search_dirs
        // 对 is_manifest_managed_path 命中的 node_modules 整棵剪枝 → found
        // 恒空 → scan_monorepo_caches 恒返回空（死代码）。
        // 反向验证：把 monorepo 段改回 search_dirs（PruneManaged），
        // nm_dirs 为空 → 断言变红。
        let tmp = std::env::temp_dir().join(format!("maclean_monorepo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        // monorepo 标记
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            b"packages:\n  - packages/*",
        )
        .unwrap();
        // 两个子包，各含 node_modules + 一个文件 + package.json
        for pkg in ["packages/a", "packages/b"] {
            let nm = root.join(pkg).join("node_modules");
            std::fs::create_dir_all(&nm).unwrap();
            std::fs::write(nm.join("mod.bin"), vec![1u8; 4096]).unwrap();
            std::fs::write(root.join(pkg).join("package.json"), b"{}").unwrap();
        }

        let nm_dirs =
            search_dirs_with_mode(&root, "node_modules", 5, SearchDirsMode::AllowTargetItself);
        assert_eq!(nm_dirs.len(), 2, "应找到两个子包的 node_modules");
        assert!(
            search_dirs(&root, "node_modules", 5).is_empty(),
            "旧模式（清理项扫描）仍按 DESIGN-INTENT 整棵剪枝"
        );

        let item = build_monorepo_item(&root, &nm_dirs, 1).expect("应产出 monorepo 聚合项");
        assert_eq!(item.batch_paths.len(), 2);
        assert!(item.size_bytes > 0);
        assert!(
            item.description.contains("pnpm"),
            "detect_monorepo_type 结果应进入文案"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---------- 版本号自然序（防止误删最新版 IDE 配置） ----------

    #[test]
    fn jetbrains_version_sort_must_not_be_lexical() {
        // JetBrains 目录名形如 IntelliJIdea2024.10 / IntelliJIdea2024.2。
        // 按字符串排会把 2024.10 判成更旧而删掉它 —— 那正是用户正在用的版本。
        assert_eq!(
            version_compare("2024.10", "2024.2"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            version_compare("2025.1", "2024.10"),
            std::cmp::Ordering::Greater
        );
        // 冒烟：字符串比较确实是错的，用来证明这条断言有约束力
        assert!(
            "2024.10" < "2024.2",
            "字符串比较本应判反，否则这条测试失去意义"
        );
    }

    #[test]
    fn parse_jetbrains_dir_splits_product_and_version() {
        assert_eq!(
            parse_jetbrains_dir("IntelliJIdea2024.2"),
            Some(("IntelliJIdea".to_string(), "2024.2".to_string()))
        );
        assert_eq!(
            parse_jetbrains_dir("PyCharm2024.10"),
            Some(("PyCharm".to_string(), "2024.10".to_string()))
        );
        // 无版本的目录（如 "JetBrains" 本身）不应被当成旧版本
        assert_eq!(parse_jetbrains_dir("JetBrains"), None);
    }

    // ---------- X-4: Docker 可回收空间（说法修复后必须有测试兜住） ----------

    #[test]
    fn docker_reclaimable_uses_si_units() {
        // docker 用 Go humanize，是 1000 进制：1GB = 1e9，不是 2^30。
        // 按 1024 解析会把 1GB 算成 1073741824，虚高 7.4%。
        assert_eq!(parse_size_str("1GB", true), 1_000_000_000);
        assert_eq!(parse_size_str("1GB", false), 1_073_741_824);
        assert_eq!(
            sum_docker_reclaimable("Images\t1.2GB\t1.2GB (100%)\n"),
            1_200_000_000
        );
        // 若有人把 si 改回 false，这条必然差出 7% 以上
        let si = parse_size_str("1.2GB", true);
        let binary = parse_size_str("1.2GB", false);
        assert!(si < binary, "SI 结果应当小于 1024 进制结果");
    }

    #[test]
    fn docker_local_volumes_are_excluded() {
        // UI 描述写死了"不会清理数据卷"，但 docker prune 默认也不清理卷，
        // 把 RECLAIMABLE 算进去就是纯虚高 200MB。
        // 注意列数：`--format "{{.Type}}\t{{.Size}}\t{{.Reclaimable}}"` 是 **3 列**。
        // 照文档开头那张可读表格（TYPE TOTAL ACTIVE SIZE RECLAIMABLE）写测试
        // 数据会多出一列，取到的就变成 SIZE 而不是 RECLAIMABLE —— 我自己
        // 第一版就是这么写错的，留在这提醒后来人。
        let df = concat!(
            "Images\t1.2GB\t800MB (66%)\n",
            "Containers\t50MB\t30MB (60%)\n",
            "Local Volumes\t500MB\t200MB (40%)\n",
            "Build Cache\t300MB\t300MB\n",
        );
        let expected = 800_000_000 + 30_000_000 + 300_000_000;
        assert_eq!(sum_docker_reclaimable(df), expected);
    }

    #[test]
    fn docker_local_volumes_excluded_wherever_they_appear() {
        // 排除逻辑不能依赖"卷在第几行" —— docker 调整输出顺序就会漏
        let reordered = concat!(
            "Local Volumes\t500MB\t200MB (40%)\n",
            "Images\t1.2GB\t800MB (66%)\n",
        );
        assert_eq!(sum_docker_reclaimable(reordered), 800_000_000);
    }

    #[test]
    fn docker_df_malformed_output_never_panics() {
        assert_eq!(sum_docker_reclaimable(""), 0);
        assert_eq!(sum_docker_reclaimable("garbage\nno tabs here\n"), 0);
        assert_eq!(sum_docker_reclaimable("Only\tone\n"), 0);
        assert_eq!(sum_docker_reclaimable("A\tB\t10MB (5%)\n"), 10_000_000);
        assert_eq!(sum_docker_reclaimable("A\tB\tnotasize (10%)\n"), 0);
        assert_eq!(sum_docker_reclaimable("A\tB\t0B\n"), 0);
    }

    // -----------------------------------------------------------------
    //  #37 · simctl runtime 大小解析
    //
    //  测试数据取自本机 `xcrun simctl runtime list` 的真实输出，不是编的。
    // -----------------------------------------------------------------

    /// 本机真实输出（三份 runtime）
    const REAL_SIMCTL_OUTPUT: &str = concat!(
        "== Disk Images ==\n",
        "-- iOS --\n",
        "iOS 18.5 (22F77) - 6A2AE2AB-F08D-4390-BB6B-AC43B4F2A470 (Ready)\n",
        "iOS 18.3.1 (22D8075) - 4083C6AC-D29B-4518-A3C0-27239613FE2E (Ready)\n",
        "iOS 18.4 (22E238) - 37237C0E-5FD8-4BDC-806F-C1D127365729 (Ready)\n",
        "\n",
        "Total Disk Images: 3 (24.6G)\n",
    );

    #[test]
    fn simctl_total_is_read_from_the_total_line_not_the_first_paren() {
        // 原始缺陷：循环取"第一个含括号的行"，拿到的是 build 号 "22F77"，
        // parse_size_str 对未知单位回落成 1.0 → 整个 24.6G 被算成 **22 字节**。
        assert_eq!(
            parse_total_disk_image_size(REAL_SIMCTL_OUTPUT),
            Some(26_414_048_870)
        );
        // 明确钉住那个错误答案不会回来
        assert_ne!(parse_total_disk_image_size(REAL_SIMCTL_OUTPUT), Some(22));
    }

    #[test]
    fn simctl_size_uses_binary_units_verified_against_real_bytes() {
        // 进制是实测结论：三份 runtime 的 sizeBytes 精确总和 26,371,017,423 B。
        // 24.6G 按 1024³ = 26,414,048,870（偏差 -0.16%，四舍五入级）；
        // 按 1000³ = 24,600,000,000（偏差 +7.2%）。所以必须是 1024。
        let parsed = parse_total_disk_image_size(REAL_SIMCTL_OUTPUT).unwrap();
        let binary = 24.6f64 * 1024.0 * 1024.0 * 1024.0;
        let decimal = 24.6f64 * 1000.0 * 1000.0 * 1000.0;
        assert!(
            (parsed as f64 - binary).abs() / binary < 0.01,
            "simctl 应按 1024 进制解析，实际 {} vs 1024³ {}",
            parsed,
            binary
        );
        assert!(
            (parsed as f64 - decimal).abs() / decimal > 0.05,
            "若按 1000 进制解析会差 7% 以上，说明进制被改错了"
        );
    }

    #[test]
    fn simctl_junk_parens_are_never_treated_as_sizes() {
        assert!(!is_size_token("22F77"));
        assert!(!is_size_token("Ready"));
        assert!(!is_size_token(""));
        assert!(!is_size_token("G"));
        assert!(!is_size_token("abc"));
        assert!(is_size_token("24.6G"));
        assert!(is_size_token("800MB"));
        assert!(is_size_token("512K"));
        assert!(is_size_token("1024 B"));
    }

    #[test]
    fn unparseable_size_units_return_zero_instead_of_one_byte() {
        // `_ => 1.0` 的旧兜底会把任何垃圾变成"N 字节"并当作有效结果
        assert_eq!(parse_size_str("22F77", false), 0);
        assert_eq!(parse_size_str("Ready", true), 0);
        // 合法输入不受影响
        assert_eq!(parse_size_str("1GB", false), 1_073_741_824);
        assert_eq!(parse_size_str("0B", false), 0);
    }

    #[test]
    fn simctl_output_without_total_line_yields_none() {
        assert_eq!(parse_total_disk_image_size("== Disk Images ==\n"), None);
        assert_eq!(parse_total_disk_image_size(""), None);
        // 只有 Total 行但括号内不是 size
        assert_eq!(
            parse_total_disk_image_size("Total Disk Images: 3 (Ready)\n"),
            None
        );
    }

    #[test]
    fn docker_reclaimable_call_site_uses_the_pure_parser() {
        // 纯函数再对，没人调用等于没修。上一次是有人顺手改好的，
        // 但没有任何测试盯着，随时可能被改回去。
        let src = include_str!("dev_cache.rs");
        let f = src[src
            .find("fn get_docker_reclaimable_size")
            .expect("get_docker_reclaimable_size 不见了")..]
            .split("\nfn ")
            .next()
            .unwrap();
        assert!(
            f.contains("sum_docker_reclaimable("),
            "get_docker_reclaimable_size 没有调用纯解析函数"
        );
        // 并且必须显式传 si=true
        let parser_call = src[src.find("fn sum_docker_reclaimable").unwrap()..]
            .split("\nfn ")
            .next()
            .unwrap();
        assert!(
            parser_call.contains("parse_size_str(reclaim_str, true)"),
            "sum_docker_reclaimable 丢失了 si=true"
        );
    }

    // ---------- W-9: JetBrains 跨平台路径 ----------

    #[test]
    fn jetbrains_roots_on_macos() {
        let home = PathBuf::from("/Users/bob");
        let (config, cache) = jetbrains_roots(false, &home, None, None);
        assert_eq!(config, home.join("Library/Application Support/JetBrains"));
        assert_eq!(cache, home.join("Library/Caches/JetBrains"));
    }

    #[test]
    fn jetbrains_roots_on_windows_use_appdata() {
        let home = PathBuf::from("C:/Users/Bob");
        let (config, cache) = jetbrains_roots(
            true,
            &home,
            Some("C:/Users/Bob/AppData/Roaming"),
            Some("C:/Users/Bob/AppData/Local"),
        );
        assert_eq!(
            config,
            PathBuf::from("C:/Users/Bob/AppData/Roaming/JetBrains")
        );
        assert_eq!(cache, PathBuf::from("C:/Users/Bob/AppData/Local/JetBrains"));
    }

    #[test]
    fn jetbrains_roots_on_windows_fall_back_when_env_missing() {
        // 环境变量取不到时也要落在合理位置，而不是退回 macOS 路径
        let home = PathBuf::from("C:/Users/Bob");
        let (config, cache) = jetbrains_roots(true, &home, None, None);
        assert_eq!(config, home.join("AppData/Roaming/JetBrains"));
        assert_eq!(cache, home.join("AppData/Local/JetBrains"));
    }

    #[test]
    fn windows_home_dir_never_yields_macos_layout() {
        // 反向验证：Windows 分支绝不能产出 macOS 的 Library 路径
        let home = PathBuf::from("C:/Users/Bob");
        let (config, cache) = jetbrains_roots(
            true,
            &home,
            Some("C:/Users/Bob/AppData/Roaming"),
            Some("C:/Users/Bob/AppData/Local"),
        );
        assert!(!config.to_string_lossy().contains("Library"));
        assert!(!cache.to_string_lossy().contains("Library"));
    }

    #[test]
    fn version_compare_is_numeric_not_lexical() {
        // 字典序下 "1.10" < "1.9"，会把新版本误判成旧版本删掉
        assert_eq!(compare_versions("1.9", "1.10"), std::cmp::Ordering::Less);
        assert_eq!(compare_versions("1.10", "1.9"), std::cmp::Ordering::Greater);
        assert_eq!(compare_versions("2.0", "1.99"), std::cmp::Ordering::Greater);
        assert_eq!(
            compare_versions("1.0.0", "1.0.0"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn version_compare_handles_prerelease() {
        // 预发布版本应低于正式版：1.0.0-beta < 1.0.0
        assert_eq!(
            compare_versions("1.0.0-beta", "1.0.0"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-beta"),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn version_sort_keeps_newest_last() {
        let mut versions = ["1.9", "1.10", "2.0", "1.2"];
        versions.sort_by(|a, b| compare_versions(a, b));
        assert_eq!(versions.last().copied(), Some("2.0"));
        assert_eq!(versions.first().copied(), Some("1.2"));
    }

    // ---------- P1-9: 黑名单里带斜杠的项必须真的生效 ----------
    //
    // 修复前这些项和 `name`（单个文件名）做全等比较，永远不匹配，
    // 遍历会深入 Caches / Application Support 这些动辄几十 GB 的目录。
    // 这条规则错了不会报错，只会默默变慢 —— 所以必须有单测锁住。
    #[test]
    fn skip_dirs_with_slash_actually_match() {
        let skips: &[&str] = &[
            "Library/Caches",
            "Library/Application Support",
            ".git",
            "node_modules",
        ];
        assert!(
            should_skip_dir_entry("Caches", Path::new("/Users/jeff/Library/Caches"), skips),
            "~/Library/Caches 必须被跳过"
        );
        assert!(
            should_skip_dir_entry(
                "Application Support",
                Path::new("/Users/jeff/Library/Application Support"),
                skips
            ),
            "~/Library/Application Support 必须被跳过"
        );
        assert!(should_skip_dir_entry(
            "Containers",
            Path::new("/Users/jeff/Library/Containers"),
            &["Library/Containers"]
        ));
    }

    #[test]
    fn skip_dirs_suffix_match_requires_separator() {
        let skips: &[&str] = &["Library/Caches"];
        assert!(
            !should_skip_dir_entry("Caches", Path::new("/Users/jeff/MyLibrary/Caches"), skips),
            "MyLibrary/Caches 不应命中 Library/Caches（缺少前导分隔符）"
        );
        assert!(should_skip_dir_entry(
            "Caches",
            Path::new("/Users/jeff/Library/Caches"),
            skips
        ));
    }

    #[test]
    fn skip_dirs_plain_names_match_by_name() {
        let skips: &[&str] = &["node_modules", ".git", "target"];
        assert!(should_skip_dir_entry(
            "node_modules",
            Path::new("/Users/jeff/proj/node_modules"),
            skips
        ));
        assert!(should_skip_dir_entry(
            ".git",
            Path::new("/Users/jeff/proj/.git"),
            skips
        ));
        assert!(!should_skip_dir_entry(
            "src",
            Path::new("/Users/jeff/proj/src"),
            skips
        ));
        // 路径里含目标名但目录名不同 —— 不能误伤
        assert!(!should_skip_dir_entry(
            "targets-of-opportunity",
            Path::new("/Users/jeff/targets-of-opportunity"),
            skips
        ));
    }

    /// P1-10：隐藏目录判断应看**文件名**，而不是对完整路径调 Path::starts_with
    ///
    /// `Path::starts_with` 按路径**组件**匹配，对绝对路径
    /// （"/Users/jeff/.cache"）恒为 false —— 原实现的隐藏目录过滤完全失效。
    #[test]
    fn hidden_dir_detection_uses_file_name() {
        let hidden = Path::new("/Users/jeff/.cache");
        assert!(
            !hidden.starts_with("."),
            "锁住修复前的错误行为：绝对路径做组件匹配恒为 false"
        );
        let name = hidden.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with('.'), "正确做法是判断文件名");

        let normal = Path::new("/Users/jeff/Library");
        assert!(!normal
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with('.'));
    }

    #[test]
    fn dev_cache_scan_wires_provenance_root_registration() {
        // A-07b 接线断言：scan() 入口必须调用 register_dev_cache_roots()，
        // 否则下列窄根下的产出项在删除阶段会被第 8 层 fail-closed 拦下。
        // 按 `\nmod tests` 切出生产段，避免把本测试里的同名字符串算进去。
        // 反向验证：删掉 scan() 里那一行调用，本用例必须变红。
        let src = include_str!("dev_cache.rs");
        let production = src.split("\nmod tests").next().unwrap();
        assert!(
            production.contains("register_dev_cache_roots();"),
            "scan() 必须声明标准根表外的准入根"
        );
    }

    #[test]
    fn dev_cache_roots_are_vetted_but_unknown_root_stays_fail_closed() {
        // A-07b：注册后，本扫描器枚举的窄根路径应通过来源准入；未声明的根
        // 仍一律拒绝（fail-closed 不变量，漏注册只少删不误删）。
        register_dev_cache_roots();
        let home = home_dir();
        assert!(crate::provenance::is_vetted(&home.join(".conda/pkgs/pkg")));
        assert!(crate::provenance::is_vetted(
            &home.join(".ollama/models/blob")
        ));
        assert!(crate::provenance::is_vetted(Path::new(
            "/opt/homebrew/Caskroom/Google Chrome/1.0"
        )));
        assert!(
            !crate::provenance::is_vetted(Path::new("/__maclean_devcache_unregistered_root__/x")),
            "未声明的根必须仍被拒绝"
        );
    }

    #[test]
    fn project_candidate_matrix_supports_windows_redirected_documents_and_d_drive() {
        let home = PathBuf::from(r"C:\Users\tester");
        let documents = PathBuf::from(r"D:\Redir\Documents");
        let explicit = vec![PathBuf::from(r"D:\CustomDev\my-workspace")];
        let protected = vec![PathBuf::from(r"C:\Windows")];
        let paths = project_candidates_for(
            &home,
            Some(&documents),
            &explicit,
            &["C:".to_string(), "D:".to_string()],
            &protected,
            true,
        );
        let rendered: Vec<String> = paths
            .iter()
            .map(|p| crate::provenance::path_component_key_for(p, true).join("/"))
            .collect();

        for expected in [
            "d:/redir/documents/source/repos",
            "c:/users/tester/source/repos",
            "d:/customdev/my-workspace",
            "d:/source/repos",
            "d:/repos",
            "d:/workspace",
            "d:/projects",
        ] {
            assert!(
                rendered.iter().any(|p| p == expected),
                "缺少通用项目候选 {expected}: {rendered:#?}"
            );
        }
        assert!(rendered.len() <= MAX_PROJECT_SEARCH_ROOTS);
        assert_eq!(
            rendered.len(),
            rendered
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "同一目录不能因 Known Folder / 盘符重复加入"
        );
        assert!(!rendered.iter().any(|p| p.contains("myproject/workspace")));
    }

    #[test]
    fn project_candidate_matrix_supports_unix_documents_and_common_dirs() {
        // 这是纯 Unix 路径矩阵，必须显式传入 unix 语义；在 Windows 测试
        // 进程中不能用 cfg!(target_os) 把 `/` 当成 C: 盘根保护起来。
        let home = PathBuf::from("/Users/tester");
        let documents = PathBuf::from("/Users/tester/Documents");
        let paths = project_candidates_for(&home, Some(&documents), &[], &[], &[], false);
        let rendered = paths
            .iter()
            .map(|p| {
                p.to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches('/')
                    .to_ascii_lowercase()
            })
            .collect::<Vec<_>>();
        for expected in [
            "users/tester/documents/source/repos",
            "users/tester/source/repos",
            "users/tester/repos",
            "users/tester/workspace",
            "users/tester/projects",
        ] {
            assert!(
                rendered.contains(&expected.to_string()),
                "缺少 {expected}: {rendered:?}"
            );
        }
    }

    #[test]
    fn explicit_project_roots_reject_unsafe_unbounded_values() {
        let home = PathBuf::from(r"C:\Users\tester");
        let windows = PathBuf::from(r"C:\Windows");
        assert!(!explicit_project_root_allowed(
            Path::new(r"C:\"),
            &home,
            std::slice::from_ref(&windows),
            true
        ));
        assert!(!explicit_project_root_allowed(
            &home,
            &home,
            std::slice::from_ref(&windows),
            true
        ));
        assert!(!explicit_project_root_allowed(
            &windows,
            &home,
            std::slice::from_ref(&windows),
            true
        ));
        assert!(!explicit_project_root_allowed(
            Path::new(r"D:\workspace\..\Windows"),
            &home,
            std::slice::from_ref(&windows),
            true
        ));
        assert!(!explicit_project_root_allowed(
            Path::new(r"relative\workspace"),
            &home,
            std::slice::from_ref(&windows),
            true
        ));
        assert!(explicit_project_root_allowed(
            Path::new(r"D:\CustomDev\workspace"),
            &home,
            &[windows],
            true
        ));
    }

    #[test]
    fn explicit_project_roots_parse_windows_semicolon_without_splitting_drive_colon() {
        let parsed = parse_explicit_project_roots_for(r"D:\work;E:\dev\projects;C:\code", true);
        assert_eq!(
            parsed,
            vec![
                PathBuf::from(r"D:\work"),
                PathBuf::from(r"E:\dev\projects"),
                PathBuf::from(r"C:\code"),
            ]
        );
        let unix = parse_explicit_project_roots_for("/Users/u/work:/srv/repos", false);
        assert_eq!(
            unix,
            vec![PathBuf::from("/Users/u/work"), PathBuf::from("/srv/repos")]
        );
        assert_eq!(parse_explicit_project_roots_for(";;;;;;;;", true).len(), 0);
    }

    #[test]
    fn explicit_project_root_list_is_deduped_and_capped() {
        // 使用 Windows 绝对路径并显式 windows=true，才能在 macOS 与
        // Windows runner 上走同一套路径语义；`/srv` 在 Windows 上不是
        // 绝对路径，不能用来模拟合法的显式工作区。
        let home = PathBuf::from(r"C:\Users\tester");
        let protected = vec![PathBuf::from(r"C:\Windows")];
        let explicit: Vec<PathBuf> = (0..100)
            .map(|i| PathBuf::from(format!(r"D:\srv\projects\{i}")))
            .collect();
        let paths = project_candidates_for(&home, None, &explicit, &[], &protected, true);
        assert!(paths.len() <= MAX_PROJECT_SEARCH_ROOTS);
        assert!(paths.len() >= 8, "合法的显式工作区应优先保留");

        // 反向：盘根、home、相对路径与系统目录不能借
        // MACLEAN_PROJECT_ROOTS 扩大遍历范围。
        let unsafe_explicit = [
            PathBuf::from(r"D:\"),
            home.clone(),
            PathBuf::from(r"relative\workspace"),
            PathBuf::from(r"C:\Windows\System32"),
        ];
        let safe = PathBuf::from(r"D:\srv\projects\allowed");
        let mixed = [unsafe_explicit.as_slice(), std::slice::from_ref(&safe)].concat();
        let filtered = project_candidates_for(&home, None, &mixed, &[], &protected, true);
        assert!(filtered.iter().any(|p| p == &safe));
        assert!(!filtered.iter().any(|p| p == &home));
        assert!(!filtered.iter().any(|p| p == Path::new(r"D:\")));
        assert!(!filtered.iter().any(|p| p.starts_with(r"C:\Windows")));
    }

    #[test]
    fn project_discovery_has_no_personal_author_paths() {
        // WIN-R21：旧实现硬编码原作者的 Downloads/myproject/workspace、
        // Downloads/myStudy/project 与 FrontProject。此断言只检查当前真实
        // home 的解析结果；在存在这些旧目录的开发机上，旧实现会直接变红。
        let paths = get_project_search_paths();
        let rendered: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase())
            .collect();
        for forbidden in ["myproject/workspace", "mystudy/project", "frontproject"] {
            assert!(
                !rendered.iter().any(|p| p.contains(forbidden)),
                "项目发现不得依赖原作者个人目录 {forbidden}: {rendered:?}"
            );
        }
    }

    /// T-037（W-13）：新版 Docker 镜像盘必须被找到，旧版路径也不能丢。
    #[test]
    fn docker_windows_dirs_cover_new_and_legacy_locations() {
        let local = std::path::Path::new(r"C:\Users\u\AppData\Local");
        let roaming = std::path::Path::new(r"C:\Users\u\AppData\Roaming");
        let dirs = docker_windows_vhdx_dirs(Some(roaming), Some(local));
        assert_eq!(dirs.len(), 2);
        // 新版排前面：LOCALAPPDATA\Docker\wsl\disk（4.30+）
        // 用组件比较，避免「测试机是 macOS 所以分隔符是 /」这种假失败
        assert!(dirs[0].ends_with("Docker/wsl/disk"), "{:?}", dirs[0]);
        assert!(
            dirs[0].to_string_lossy().contains("AppData"),
            "{:?}",
            dirs[0]
        );
        assert!(dirs[0].to_string_lossy().contains("Local"), "{:?}", dirs[0]);
        // 旧版：APPDATA\Docker\wsl\data
        assert!(dirs[1].ends_with("Docker/wsl/data"), "{:?}", dirs[1]);
        assert!(
            dirs[1].to_string_lossy().contains("Roaming"),
            "{:?}",
            dirs[1]
        );

        // 环境变量缺失时不要凭空造路径（W-13 的"恒扫不到"就是拼了个不存在的前缀）
        assert!(docker_windows_vhdx_dirs(None, None).is_empty());
        assert_eq!(docker_windows_vhdx_dirs(None, Some(local)).len(), 1);
    }

    /// P1-1：ollama 按模型拆分扫描——构造假 manifests+blobs，验证逐个模型
    /// 独立成项且大小等于其引用的 blob 总和。
    #[test]
    fn scan_ollama_per_model_splits_by_manifest() {
        let root = std::env::temp_dir().join(format!("maclean_ollama_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let models = root.join("models");
        let blobs = models.join("blobs");
        let manifests = models.join("manifests/registry.ollama.ai/library/qwen2.5");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(&manifests).unwrap();

        // 两个假 blob：config(20MB) + layer(10MB)
        std::fs::write(blobs.join("sha256-abc"), vec![0u8; 20 * 1024 * 1024]).unwrap();
        std::fs::write(blobs.join("sha256-def"), vec![0u8; 10 * 1024 * 1024]).unwrap();

        // 一个 manifest 指向这两个 blob
        std::fs::write(
            manifests.join("7b"),
            r#"{"config":{"digest":"sha256:abc"},"layers":[{"digest":"sha256:def"}]}"#,
        )
        .unwrap();

        let items = scan_ollama_per_model(&models);
        assert_eq!(items.len(), 1, "应拆出 1 个模型项");
        // 大小 = 20MB config + 10MB layer
        assert_eq!(items[0].size_bytes, 30 * 1024 * 1024);
        assert_eq!(items[0].recommend, Recommend::Caution);
        assert!(items[0].description.contains("library/qwen2.5:7b"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// P1-1：ollama 拆分——空目录/manifests 不存在时返回空（退回聚合逻辑处理）。
    #[test]
    fn scan_ollama_per_model_empty_when_no_manifests() {
        let root =
            std::env::temp_dir().join(format!("maclean_ollama_empty_{}", std::process::id()));
        let models = root.join("models");
        std::fs::create_dir_all(&models).unwrap();
        let items = scan_ollama_per_model(&models);
        assert!(items.is_empty(), "无 manifests 时应返回空，走聚合兜底");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn simulator_device_name_reads_first_name_key_only() {
        let plist = r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
    <key>UDID</key><string>ABC-123</string>
    <key>name</key>
    <string>iPhone 16 Pro</string>
    <key>other</key>
    <string>ignored</string>
    <key>name</key>
    <string>Should Not Win</string>
</dict></plist>"#;
        assert_eq!(
            simulator_device_name(plist).as_deref(),
            Some("iPhone 16 Pro")
        );
        assert_eq!(simulator_device_name("<plist/>"), None);
    }

    #[test]
    fn tmp_build_dir_detection_requires_build_marker() {
        let root = std::env::temp_dir().join(format!("maclean_tmp_marker_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let build = root.join("os-a03-prodline");
        std::fs::create_dir_all(build.join("dist/assets")).unwrap();
        std::fs::write(build.join("dist/assets/app.js"), b"x").unwrap();
        let docs = root.join("notes");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("readme.md"), b"x").unwrap();

        assert!(tmp_entry_looks_like_build_dir(&build));
        assert!(!tmp_entry_looks_like_build_dir(&docs));
        assert!(is_tmp_archive_name("os-dist-20261004-merged.tar.zst"));
        assert!(!is_tmp_archive_name("os-a03-prodline"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tmp_build_dir_with_git_is_marked_protected() {
        let root = std::env::temp_dir().join(format!("maclean_tmp_git_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // 源码 worktree：根含 .git（worktree/submodule 下是文件），内部又有 dist 构建产物
        let worktree = root.join("tmp/os-a03-release-20261217");
        std::fs::create_dir_all(worktree.join("dist/assets")).unwrap();
        std::fs::write(worktree.join("dist/assets/app.js"), b"x").unwrap();
        std::fs::write(
            worktree.join(".git"),
            b"gitdir: /repo/.git/worktrees/os-a03-release-20261217\n",
        )
        .unwrap();
        // 一层子目录里是 git 仓库，同样视为源码目录
        let nested = root.join("tmp/workspace");
        std::fs::create_dir_all(nested.join("proj/.git")).unwrap();
        std::fs::create_dir_all(nested.join("node_modules/pkg")).unwrap();
        std::fs::write(nested.join("node_modules/pkg/index.js"), b"x").unwrap();
        // 普通构建目录（无 .git）仍可删除
        let build = root.join("tmp/os-growth-release-20261216");
        std::fs::create_dir_all(build.join("dist")).unwrap();
        std::fs::write(build.join("dist/index.js"), b"x").unwrap();

        let items = scan_tmp_build_temp(&root);
        assert_eq!(items.len(), 3);
        for name in ["os-a03-release-20261217", "workspace"] {
            let it = items.iter().find(|i| i.path.ends_with(name)).unwrap();
            assert!(!it.deletable, "{name} 含 .git 应标为受保护");
            assert!(
                it.undeletable_reason.contains(".git"),
                "{name} 应给出受保护原因: {}",
                it.undeletable_reason
            );
            assert!(it.description.contains("受保护"));
        }
        let build_item = items
            .iter()
            .find(|i| i.path.ends_with("os-growth-release-20261216"))
            .unwrap();
        assert!(build_item.deletable, "无 .git 的构建目录仍可删除");
        assert!(build_item.undeletable_reason.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macos_extra_blind_spot_scanners_emit_caution_and_correct_mutability() {
        let root = std::env::temp_dir().join(format!("maclean_extra_scan_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // ~/tmp: 一个构建目录 + 一个普通文档目录（后者不应入选）
        let build = root.join("tmp/os-a03-prodline");
        std::fs::create_dir_all(build.join("dist")).unwrap();
        std::fs::write(build.join("dist/app.js"), vec![1u8; 2048]).unwrap();
        let docs = root.join("tmp/notes");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("readme.md"), vec![1u8; 1024]).unwrap();

        // ~/.cocoapods/repos 与 ~/.android/avd
        std::fs::create_dir_all(root.join(".cocoapods/repos/specs")).unwrap();
        std::fs::write(root.join(".cocoapods/repos/specs/a.json"), vec![2u8; 512]).unwrap();
        std::fs::create_dir_all(root.join(".android/avd/Pixel.avd")).unwrap();
        std::fs::write(
            root.join(".android/avd/Pixel.avd/userdata.img"),
            vec![3u8; 512],
        )
        .unwrap();

        // Spotlight 索引：只读展示
        std::fs::create_dir_all(root.join("Library/Metadata/CoreSpotlight")).unwrap();
        std::fs::write(
            root.join("Library/Metadata/CoreSpotlight/store.db"),
            vec![4u8; 512],
        )
        .unwrap();

        let tmp_items = scan_tmp_build_temp(&root);
        assert_eq!(tmp_items.len(), 1, "仅构建目录入选，普通文档目录不入选");
        assert_eq!(tmp_items[0].category, "临时构建目录");
        assert_eq!(tmp_items[0].recommend, Recommend::Caution);
        assert!(!tmp_items[0].selected);
        assert!(tmp_items[0].deletable);
        assert!(tmp_items[0].path.ends_with("os-a03-prodline"));

        let pod = scan_cocoapods_repos(&root);
        assert_eq!(pod.len(), 1);
        assert_eq!(pod[0].category, "CocoaPods仓库");
        assert_eq!(pod[0].recommend, Recommend::Caution);
        assert!(!pod[0].selected && pod[0].deletable);

        let avd = scan_android_avd(&root);
        assert_eq!(avd.len(), 1);
        assert_eq!(avd[0].category, "Android模拟器镜像");
        assert_eq!(avd[0].recommend, Recommend::Caution);
        assert!(!avd[0].selected && avd[0].deletable);

        let spotlight = scan_spotlight_index(&root);
        assert_eq!(spotlight.len(), 1);
        assert_eq!(spotlight[0].category, "Spotlight索引");
        assert_eq!(spotlight[0].recommend, Recommend::Caution);
        assert!(!spotlight[0].selected);
        assert!(!spotlight[0].deletable, "Spotlight 索引只读展示");
        assert!(!spotlight[0].undeletable_reason.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
