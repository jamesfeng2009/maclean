//! 声明式清理规则子系统（P2）
//!
//! 借鉴 MangoDisk 的 declarative schema，但叠加 maclean 的安全层：
//! 每一条规则的根目录在加载时都必须通过 `safety::validate_rule_root`
//! （绝对路径、非受保护根、组件数 >= 3、无目录遍历/控制字符），
//! 扫描出的每个候选还会再过 `check_path_safety_with_category`，fail-closed。
//!
//! 规则来源：
//! 1. 内置规则（`builtin_rules.json`，随二进制嵌入，零运行时文件依赖）
//! 2. 用户自定义规则（`~/.config/maclean/rules/*.json`，可选覆盖/扩充）
//!
//! 一条规则 = 一组根目录 + 一组子目录名模式 + 最小体积阈值 + 风险等级。
//! patterns 必须非空，否则规则直接判无效（fail-closed：宁可漏扫，不可误删）。

use std::path::{Path, PathBuf};

use rayon::prelude::*;

use serde::Deserialize;

use crate::safety;
use crate::scanner::{
    dir_size, finalize_scan_result, has_home, home_dir, Recommend, ScanItem, ScanResult, Scanner,
};

const BUILTIN_RULES_JSON: &str = include_str!("builtin_rules.json");

/// 用户自定义规则目录（相对 $HOME）
const USER_RULES_REL: &str = ".config/maclean/rules";

/// 单条声明式规则
#[derive(Debug, Clone, Deserialize)]
pub struct CleanRule {
    pub id: String,
    /// 规则显示名 i18n key（当前 UI 经 description 展示，保留供后续使用）
    #[allow(dead_code)]
    pub name_key: String,
    pub desc_key: String,
    pub category: String,
    /// "macos" | "windows" | "all"
    #[serde(default = "default_platform")]
    pub platform: String,
    /// 规则根模板，支持 $HOME / %USERPROFILE% 变量
    pub roots: Vec<String>,
    /// 子目录名/文件模式（精确名、* 通配），必须非空
    pub patterns: Vec<String>,
    /// 候选最小体积（字节），小于该值的目录不列入
    #[serde(default = "default_min_size")]
    pub min_size: u64,
    /// "Safe" | "Advanced"
    #[serde(default = "default_risk")]
    pub risk: String,
    /// 删除前必须已退出的进程名列表（对标 MangoDisk required_stopped_processes）。
    /// 任一进程仍在运行 → 该项锁定为不可删除（fail-closed），提示用户先退出。
    #[serde(default)]
    pub required_stopped_processes: Vec<String>,
}

fn default_platform() -> String {
    "all".to_string()
}
fn default_min_size() -> u64 {
    50 * 1024 * 1024
}
fn default_risk() -> String {
    "Safe".to_string()
}

impl CleanRule {
    /// 该规则是否适用于给定 OS（H-01：纯逻辑，os 由入参传入，
    /// macos / windows / 其它 三个分支都能在开发机上真跑、真测）。
    fn matches_platform_for(&self, os: &str) -> bool {
        // "all" 是「跨平台」，不能塞进某个具体 OS 的守卫里：旧写法把 36 条
        // platform="all" 的内置规则在 Linux 上全部拒掉（加载数为 0）。
        self.platform == "all" || self.platform.as_str() == os
    }

    /// 该规则是否适用于当前平台（生产入口，委托给纯逻辑）。
    fn matches_platform(&self) -> bool {
        self.matches_platform_for(std::env::consts::OS)
    }

    /// 解析并校验规则根，返回已解析的绝对路径（P0 校验失败 → None，规则整体跳过）
    fn resolved_roots(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .filter_map(|root| safety::validate_rule_root(root).ok())
            .map(std::path::PathBuf::from)
            .collect()
    }

    /// 规则整体校验：平台匹配 + 至少一个可用根 + patterns 非空
    fn validate(&self) -> Result<(), String> {
        if !self.matches_platform() {
            return Err(format!("规则 {} 平台不匹配: {}", self.id, self.platform));
        }
        if self.resolved_roots().is_empty() {
            return Err(format!("规则 {} 无可用根目录", self.id));
        }
        if self.patterns.is_empty() {
            return Err(format!(
                "规则 {} patterns 为空（fail-closed 拒绝）",
                self.id
            ));
        }
        if !matches!(self.risk.as_str(), "Safe" | "Advanced") {
            return Err(format!("规则 {} risk 非法: {}", self.id, self.risk));
        }
        Ok(())
    }

    /// 目录名/文件名是否匹配任一模式
    fn pattern_matches(&self, name: &str) -> bool {
        // Windows WalkDir 的相对路径使用 `\`，规则统一写 `/`。不能只在
        // 测试里规范化，否则真实的多级规则（如 CacheStorage）会漏扫。
        let name = name.replace('\\', "/");
        self.patterns.iter().any(|pat| {
            let pat = pat.replace('\\', "/");
            if let Some(suffix) = pat.strip_prefix('*') {
                // "*suffix"：以 suffix 结尾
                name.ends_with(&suffix)
            } else {
                // 精确匹配（含嵌套路径如 "Service Worker/CacheStorage"）
                name == pat || name.starts_with(&format!("{pat}/"))
            }
        })
    }
}

/// 声明式规则扫描器
#[derive(Debug, Default)]
pub struct RuleScanner {
    rules: Vec<CleanRule>,
}

impl RuleScanner {
    pub fn new() -> Self {
        let mut rules = Self::load_builtin();
        rules.extend(Self::load_user_rules());
        Self { rules }
    }

    /// 内置规则（嵌入二进制）
    fn load_builtin() -> Vec<CleanRule> {
        Self::parse_rules(BUILTIN_RULES_JSON, "builtin")
    }

    /// 用户自定义规则：~/.config/maclean/rules/*.json
    fn load_user_rules() -> Vec<CleanRule> {
        if !has_home() {
            return Vec::new();
        }
        let dir = home_dir().join(USER_RULES_REL);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().map(|e| e == "json").unwrap_or(false) {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    rules.extend(Self::parse_rules(&text, &p.to_string_lossy()));
                }
            }
        }
        rules
    }

    fn parse_rules(json: &str, source: &str) -> Vec<CleanRule> {
        let parsed: Result<Vec<CleanRule>, _> = serde_json::from_str(json);
        let parsed = match parsed {
            Ok(v) => v,
            Err(e) => {
                crate::logger::info(&format!("规则文件解析失败 {}: {}", source, e));
                return Vec::new();
            }
        };
        let mut ok = Vec::new();
        for rule in parsed {
            match rule.validate() {
                Ok(()) => ok.push(rule),
                // 被拒绝的规则逐条记录：数量少、且是用户需要知道的可行动信息
                // （自定义规则写错了要能定位到具体原因）。
                Err(reason) => {
                    crate::logger::info(&format!("规则被拒绝: {} ({})", reason, source));
                }
            }
        }
        // 加载成功只汇总一行：原来每条规则一行，内置 4 条 × 每次扫描 = 主日志
        // 第二大噪声源（2026-11-12 实测一天 1452 行）。
        if !ok.is_empty() {
            crate::logger::info(&format!("规则已加载 {} 条 ({})", ok.len(), source));
        }
        ok
    }
}

impl Scanner for RuleScanner {
    fn scan(&self) -> ScanResult {
        let start = std::time::Instant::now();
        let mut items = Vec::new();

        // 占用进程（删前要求停进程）：全扫描只取一次系统进程快照。
        // A-06：None = 快照未知（命令失败/非零退出/平台不支持），由
        // required_processes_decision 对声明了 required_stopped_processes 的项 fail-closed 锁定。
        let running = running_process_names();
        for rule in &self.rules {
            let mut roots = rule.resolved_roots();
            if rule.id == "uv-cache" {
                if let Some(custom) = uv_cache_dir_from_env() {
                    // 只有通过 uv 结构与安全位置检查的精确自定义根才登记；
                    // 绝不因为 UV_CACHE_DIR 指向某处就登记整个用户目录。
                    crate::provenance::register_root(&custom);
                    if !roots.iter().any(|r| {
                        crate::provenance::path_component_key(r)
                            == crate::provenance::path_component_key(&custom)
                    }) {
                        roots.push(custom);
                    }
                }
            }
            for root in roots {
                items.extend(scan_rule_root(&root, rule, running.as_deref()));
            }
        }

        // WIN-R19：多规则、多 root 可能同时命中父目录与后代。必须在汇总前
        // 按组件级祖先关系剔除后代并合并约束，否则 dir_size 会重复计体积。
        let items = dedup_rule_items(items);

        // C-17：去重 / 排序 / 汇总收敛到共享 helper（各 Scanner 同一口径）。
        finalize_scan_result(items, start.elapsed().as_millis() as u64)
    }
}

/// uv 官方缓存 bucket 前缀；版本后缀必须是纯数字，避免把同名普通目录当证据。
const UV_CACHE_BUCKET_PREFIXES: &[&str] = &[
    "wheels-v",
    "wheel-metadata-v",
    "sdists-v",
    "flat-index-v",
    "git-v",
    "interpreter-v",
    "simple-v",
    "archive-v",
    "files-v",
    "builds-v",
    "environments-v",
    "python-v",
    "binaries-v",
    "osv-v",
];

/// uv 自定义根不得是这些宽泛位置本身（相对 home，组件比较）。
/// 即使环境变量确实指向它们，也不能据此扫描整份 AppData / 通用缓存。
const UV_FORBIDDEN_HOME_REL: &[&str] = &[
    "AppData",
    "AppData/Local",
    "AppData/Local/uv",
    "AppData/LocalLow",
    "AppData/Roaming",
    ".cache",
    "Library/Caches",
];

const UV_USER_CONTENT_COMPONENTS: &[&str] = &[
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
];

fn uv_components(path: &Path, windows: bool) -> Vec<String> {
    crate::provenance::path_component_key_for(path, windows)
}

fn uv_is_under_components(path: &[String], root: &[String]) -> bool {
    !root.is_empty()
        && path.len() >= root.len()
        && root.iter().zip(path.iter()).all(|(a, b)| a == b)
}

/// 纯位置策略：home / 宽泛缓存根 / 用户内容目录不得作为 UV_CACHE_DIR。
/// `known_content_roots` 承接 Known Folder 重定向（例如 D:\Docs）；home 下
/// 即使 Documents 被 OneDrive 改名/重定向，也按保留组件名再拦一道。
fn uv_windows_system_path(key: &[String]) -> bool {
    // key 形如 ["c:", "windows", ...] / ["c:", "program files", ...]。
    // 只拒绝盘根下的系统目录，避免误伤 E:\dev\WindowsProjects 这类名称。
    key.len() >= 2
        && key[0].len() == 2
        && key[0].as_bytes()[0].is_ascii_alphabetic()
        && key[0].as_bytes()[1] == b':'
        && matches!(
            key[1].as_str(),
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "recovery"
                | "$recycle.bin"
                | "system volume information"
        )
}

fn uv_custom_location_allowed_for(
    path: &Path,
    home: &Path,
    known_content_roots: &[PathBuf],
    windows: bool,
) -> bool {
    let key = uv_components(path, windows);
    let home_key = uv_components(home, windows);
    if key == home_key || windows && uv_windows_system_path(&key) {
        return false;
    }
    for rel in UV_FORBIDDEN_HOME_REL {
        let rel_path: PathBuf = rel.split('/').collect();
        let forbidden = uv_components(&home.join(rel_path), windows);
        if key == forbidden {
            return false;
        }
    }
    if uv_is_under_components(&key, &home_key) {
        let rel = &key[home_key.len()..];
        if rel.iter().any(|c| {
            UV_USER_CONTENT_COMPONENTS
                .iter()
                .any(|name| c.eq_ignore_ascii_case(name))
        }) {
            return false;
        }
    }
    if known_content_roots.iter().any(|root| {
        let root_key = uv_components(root, windows);
        uv_is_under_components(&key, &root_key)
    }) {
        return false;
    }
    true
}

fn uv_custom_location_allowed(path: &Path) -> bool {
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    // path 已 canonicalize；比较基准也尽量规范化，避免 home/Documents 是
    // 目录链接时组件前缀失真。规范化失败的 Known Folder 直接不纳入白名单
    // 式比较（下面仍有保留组件名与完整 safety 闸门）。
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    let mut content_roots = Vec::new();
    for known in [
        dirs::document_dir(),
        dirs::download_dir(),
        dirs::desktop_dir(),
        dirs::picture_dir(),
        dirs::video_dir(),
        dirs::audio_dir(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(canonical) = std::fs::canonicalize(&known) {
            content_roots.push(canonical);
        } else {
            content_roots.push(known);
        }
    }
    uv_custom_location_allowed_for(path, &home, &content_roots, cfg!(target_os = "windows"))
}

fn uv_is_versioned_bucket_name(name: &str) -> bool {
    UV_CACHE_BUCKET_PREFIXES.iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|version| {
            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

fn uv_has_cache_structure(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
            && uv_is_versioned_bucket_name(&name)
        {
            return true;
        }
    }

    // 新版 uv 初始化时会写标准 CACHEDIR.TAG 与 `.gitignore: *`；空缓存
    // 也可能尚未产生 bucket，这两个标记共同作为次级证据。
    let tag = std::fs::read_to_string(root.join("CACHEDIR.TAG")).unwrap_or_default();
    let tag_ok = tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55");
    let ignore = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    tag_ok && ignore.trim() == "*"
}

fn uv_safe_absolute_path_shape(raw: &str, windows: bool) -> bool {
    if raw.trim().is_empty()
        || raw.chars().any(|c| c.is_control())
        || raw
            .replace('\\', "/")
            .split('/')
            .any(|component| component == "..")
        || Path::new(raw)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || crate::scanner::fs_guard::is_unc_path_str(raw)
    {
        return false;
    }

    let bytes = raw.as_bytes();
    let drive_relative = bytes.get(1) == Some(&b':')
        && bytes.first().is_some_and(|b| b.is_ascii_alphabetic())
        && !matches!(bytes.get(2), Some(b'\\' | b'/'));
    let has_drive = crate::platform::drive_letter_of(raw).is_some();
    if windows {
        !drive_relative && (has_drive || raw.starts_with(r"\\"))
    } else {
        Path::new(raw).is_absolute()
    }
}

/// 读取并验证 `UV_CACHE_DIR`。任何不确定情况都返回 None（不扩大扫描面）。
fn uv_cache_dir_from_env() -> Option<PathBuf> {
    let raw = std::env::var("UV_CACHE_DIR").ok()?;
    if !uv_safe_absolute_path_shape(&raw, cfg!(target_os = "windows")) {
        return None;
    }
    let canonical = crate::provenance::strip_verbatim(std::fs::canonicalize(&raw).ok()?);
    if !canonical.is_dir()
        || !uv_custom_location_allowed(&canonical)
        || safety::is_manifest_managed_path(&canonical)
        || crate::scanner::fs_guard::should_skip_traversal(&canonical)
        || !uv_has_cache_structure(&canonical)
    {
        return None;
    }
    let canonical_str = canonical.to_string_lossy().to_string();
    // 复用声明式规则根的绝对路径 / 系统受保护子树 / 最浅组件数校验。
    safety::validate_rule_root(&canonical_str).ok()?;
    Some(canonical)
}

/// WIN-R19：多规则 / 多根扫描后的包含去重。
///
/// 按路径组件而不是字符串判断祖先，`Cache` 不会误伤 `CacheEvil`；排序保证
/// 祖先先于后代进入结果。父项的 `dir_size` 已包含所有后代，因此体积保留
/// 父项值，绝不相加。子项若来自更严格规则，其锁定原因与风险必须向上合并，
/// 不能因为保留了父项就把“需停止进程 / Advanced”丢掉。
fn dedup_rule_items(items: Vec<ScanItem>) -> Vec<ScanItem> {
    dedup_rule_items_for_os(items, cfg!(target_os = "windows"))
}

fn rule_path_key(path: &str, windows: bool) -> Vec<String> {
    crate::provenance::path_component_key_for(Path::new(path), windows)
}

fn rule_recommend_rank(recommend: Recommend) -> u8 {
    match recommend {
        Recommend::Safe => 0,
        Recommend::CacheOnly => 1,
        Recommend::Caution => 2,
        Recommend::Advanced => 3,
    }
}

fn merge_rule_item_constraints(parent: &mut ScanItem, child: &ScanItem) {
    parent.selected |= child.selected;
    if rule_recommend_rank(child.recommend) > rule_recommend_rank(parent.recommend) {
        parent.recommend = child.recommend;
    }
    if !child.deletable && parent.deletable {
        parent.deletable = false;
        parent.undeletable_reason = child.undeletable_reason.clone();
    } else if !child.deletable
        && !child.undeletable_reason.is_empty()
        && !parent
            .undeletable_reason
            .contains(&child.undeletable_reason)
    {
        if !parent.undeletable_reason.is_empty() {
            parent.undeletable_reason.push('；');
        }
        parent
            .undeletable_reason
            .push_str(&child.undeletable_reason);
    }
    for path in &child.batch_paths {
        if !parent.batch_paths.contains(path) {
            parent.batch_paths.push(path.clone());
        }
    }
}

fn dedup_rule_items_for_os(items: Vec<ScanItem>, windows: bool) -> Vec<ScanItem> {
    let mut annotated: Vec<(Vec<String>, ScanItem)> = items
        .into_iter()
        .map(|item| (rule_path_key(&item.path, windows), item))
        .collect();
    annotated.sort_by(|a, b| {
        a.0.len()
            .cmp(&b.0.len())
            .then_with(|| a.1.path.cmp(&b.1.path))
    });

    let mut retained: Vec<(Vec<String>, ScanItem)> = Vec::new();
    let mut index: std::collections::HashMap<Vec<String>, usize> = std::collections::HashMap::new();

    for (key, item) in annotated {
        let mut merge_at = index.get(&key).copied();
        if merge_at.is_none() {
            // 从最近祖先向更浅处查找；只需要检查已保留的父项键。
            for len in (1..key.len()).rev() {
                if let Some(parent) = index.get(&key[..len]) {
                    merge_at = Some(*parent);
                    break;
                }
            }
        }
        if let Some(idx) = merge_at {
            merge_rule_item_constraints(&mut retained[idx].1, &item);
            continue;
        }
        index.insert(key.clone(), retained.len());
        retained.push((key, item));
    }

    retained.into_iter().map(|(_, item)| item).collect()
}

/// 扫描单个规则根：walkdir 收集匹配子目录，过滤体积阈值与安全校验
fn scan_rule_root(root: &Path, rule: &CleanRule, snapshot: Option<&[String]>) -> Vec<ScanItem> {
    if !root.is_dir() {
        return Vec::new();
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .min_depth(1)
        .max_depth(3)
        .follow_links(false);
    for entry in walker.into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // 模式匹配整个相对路径（支持 "Service Worker/CacheStorage" 这类嵌套名）
        let rel = entry
            .path()
            .strip_prefix(root)
            .map(|r| r.to_string_lossy().to_string())
            .unwrap_or_default();
        if rule.pattern_matches(&name) || rule.pattern_matches(&rel) {
            candidates.push(entry.path().to_path_buf());
        }
    }

    candidates
        .par_iter()
        .filter_map(|p| {
            let p_str = p.to_string_lossy().to_string();
            // 安全层兜底：候选目录本身必须通过既有安全检查
            if !safety::gate_allows(&p_str, &rule.category) {
                return None;
            }
            let size = dir_size(p);
            if size < rule.min_size {
                return None;
            }
            // A-06：删前要求停进程走纯函数；快照未知（None）一律 fail-closed 锁定，
            // 绝不再把「空列表」当成「没有进程在跑」。
            let (deletable, undeletable_reason) =
                required_processes_decision(&rule.required_stopped_processes, snapshot);
            Some(ScanItem {
                batch_mtimes: vec![],
                path: p_str,
                size_bytes: size,
                category: rule.category.clone(),
                selected: false,
                deletable,
                undeletable_reason,
                recommend: if rule.risk == "Safe" {
                    Recommend::Safe
                } else {
                    Recommend::Advanced
                },
                description: rule.desc_key.clone(),
                batch_paths: Vec::new(),
                ..Default::default()
            })
        })
        .collect()
}

/// 当前运行进程名快照（小写）。
///
/// - macOS：`ps -axo comm=`；Windows：`tasklist /FO CSV /NH`。
/// - 命令成功且退出码 0 → `Some(names)`（哪怕为空也表示「确实没在跑」）；
/// - 命令启动失败 / 非零退出 / 平台不支持 → `None`（A-06「未知」态，
///   调用方对声明了 `required_stopped_processes` 的项 fail-closed 锁定，
///   绝不当成「没有进程在跑」）。
fn running_process_names() -> Option<Vec<String>> {
    let (text, mac_format) = capture_process_snapshot()?;
    Some(parse_process_snapshot(&text, mac_format))
}

/// A-06：平台相关的进程快照采集。成功返回 (原始输出, 是否 mac 的 ps 格式)；
/// 命令启动失败 / 非零退出 / 非 mac/win 平台一律 `None`（未知）。
/// 真正的命令执行是平台分支，解析逻辑抽到无 cfg 的纯函数，见 parse_process_snapshot。
#[cfg(target_os = "macos")]
fn capture_process_snapshot() -> Option<(String, bool)> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-axo", "comm="])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some((String::from_utf8_lossy(&out.stdout).into_owned(), true))
}

#[cfg(target_os = "windows")]
fn capture_process_snapshot() -> Option<(String, bool)> {
    let out = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some((String::from_utf8_lossy(&out.stdout).into_owned(), false))
}

/// 非 mac/win 平台没有可用的进程快照命令 → 未知（fail-closed 由调用方兜底）。
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn capture_process_snapshot() -> Option<(String, bool)> {
    None
}

/// A-06：解析进程快照文本为小写进程名列表（无 cfg 纯逻辑）。
/// 平台格式由 `mac_format` 入参区分：两个分支都能在开发机上真跑、真测。
/// - `true`：`ps -axo comm=`（路径取 basename）；
/// - `false`：`tasklist /FO CSV /NH`（取逗号首列、去引号）。
fn parse_process_snapshot(text: &str, mac_format: bool) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let name = if mac_format {
            line.trim()
                .rsplit('/')
                .next()
                .unwrap_or(line.trim())
                .to_lowercase()
        } else {
            line.split(',')
                .next()
                .unwrap_or("")
                .trim_matches('"')
                .to_lowercase()
        };
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

/// A-06：删前停进程判定（纯函数，生产 scan_rule_root 与测试共用，禁止另写一套）。
/// - required 为空 → 无此约束，正常可删；
/// - snapshot=None（快照未知）→ 无法确认要求的进程已退出 → fail-closed 强制锁定并给原因；
/// - snapshot=Some 且有要求进程仍在运行 → 锁定；快照成功且要求的进程已退出 → 可删。
fn required_processes_decision(required: &[String], snapshot: Option<&[String]>) -> (bool, String) {
    if required.is_empty() {
        return (true, String::new());
    }
    let Some(running) = snapshot else {
        return (
            false,
            "required_stopped_processes:进程快照未知（fail-closed 锁定）".to_string(),
        );
    };
    let still_running: Vec<String> = required
        .iter()
        .filter(|proc_name| {
            let wanted = proc_name.to_lowercase();
            running.iter().any(|n| n == &wanted)
        })
        .cloned()
        .collect();
    if still_running.is_empty() {
        (true, String::new())
    } else {
        (
            false,
            format!("required_stopped_processes:{}", still_running.join(", ")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_rules_load_and_validate() {
        let rules = RuleScanner::load_builtin();
        assert!(!rules.is_empty(), "内置规则不能为空");
        // 全部通过校验才进列表
        assert!(
            rules.len() >= 8,
            "内置规则应至少有 8 条，实际 {}",
            rules.len()
        );
        // 每个规则必须有可解析的根（P0 校验）
        for r in &rules {
            assert!(!r.resolved_roots().is_empty(), "规则 {} 无可用根", r.id);
        }
    }

    #[test]
    fn builtin_rules_full_coverage_2026_09() {
        // P0：开发者缓存/AI/容器全覆盖 —— 这是「内置规则文件」的属性，与当前
        // OS 无关。load_builtin() 会按平台过滤（Linux 天然少 8 条 macos 规则），
        // 拿它数总数会把「平台过滤正常」误判成「文件缺规则」。
        let rules: Vec<CleanRule> =
            serde_json::from_str(BUILTIN_RULES_JSON).expect("内置规则 JSON 必须可解析");
        let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
        assert!(rules.len() >= 40, "规则总数应 >= 40，实际 {}", rules.len());

        // 语言/工具链全覆盖：Rust/Node/Go/Python/Mobile/IDE 各至少 1 条
        for lang in [
            "pnpm-store",
            "yarn-cache",
            "bun-cache",
            "deno-cache",     // Node 生态
            "go-build-cache", // Go
            "uv-cache",
            "poetry-cache",
            "conda-pkgs",    // Python
            "sccache-cache", // Rust 工具链
            "cocoapods-cache",
            "swiftpm-cache",
            "flutter-cache", // Mobile
            "vscode-cache",
            "jetbrains-cache", // IDE
        ] {
            assert!(ids.contains(&lang), "缺少规则: {}", lang);
        }

        // AI 模型缓存 + 容器细分
        for ai in ["huggingface-cache", "ollama-models", "lm-studio-models"] {
            assert!(ids.contains(&ai), "缺少 AI 规则: {}", ai);
        }
        for ct in [
            "podman-data",
            "orbstack-data",
            "colima-data",
            "minikube-cache",
        ] {
            assert!(ids.contains(&ct), "缺少容器规则: {}", ct);
        }

        // 进程锁定规则必须带 required_stopped_processes
        let ollama = rules.iter().find(|r| r.id == "ollama-models").unwrap();
        assert!(
            !ollama.required_stopped_processes.is_empty(),
            "ollama 应锁定进程"
        );
        let vscode = rules.iter().find(|r| r.id == "vscode-cache").unwrap();
        assert!(
            !vscode.required_stopped_processes.is_empty(),
            "vscode 应锁定进程"
        );

        // 生产入口仍要按平台过滤：Linux 加载 36 条 all、macOS 加载全部，
        // 但绝不能因平台分支写错而一条都不加载（CI 首跑的真实回归）。
        let loaded = RuleScanner::load_builtin();
        assert!(
            loaded.len() >= 8,
            "当前平台加载的内置规则过少: {}",
            loaded.len()
        );
        assert!(
            loaded.iter().all(|r| r.matches_platform()),
            "加载了不属于当前平台的规则"
        );
    }

    #[test]
    fn invalid_rules_are_rejected_fail_closed() {
        // patterns 为空 → 拒绝
        let bad = CleanRule {
            id: "bad-empty-pattern".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "x".into(),
            platform: "all".into(),
            roots: vec!["$HOME/Library/Caches/Foo".to_string()],
            patterns: vec![],
            min_size: 0,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        };
        assert!(bad.validate().is_err(), "patterns 为空应拒绝");

        // 根是受保护根 → 无可用根 → 拒绝
        let bad_root = CleanRule {
            id: "bad-root".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "x".into(),
            platform: "all".into(),
            roots: vec!["/System/Library".to_string()],
            patterns: vec!["Cache".into()],
            min_size: 0,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        };
        assert!(bad_root.validate().is_err(), "受保护根应被拒绝");

        // risk 非法 → 拒绝
        let bad_risk = CleanRule {
            id: "bad-risk".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "x".into(),
            platform: "all".into(),
            roots: vec!["$HOME/Library/Caches/Foo".to_string()],
            patterns: vec!["Cache".into()],
            min_size: 0,
            risk: "Whatever".into(),
            required_stopped_processes: vec![],
        };
        assert!(bad_risk.validate().is_err(), "risk 非法应拒绝");
    }

    #[test]
    fn pattern_matching_supports_exact_and_wildcard() {
        let rule = CleanRule {
            id: "t".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "x".into(),
            platform: "all".into(),
            roots: vec![],
            patterns: vec!["Cache".into(), "*.log".into()],
            min_size: 0,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        };
        assert!(rule.pattern_matches("Cache"));
        assert!(rule.pattern_matches("abc.log"));
        assert!(!rule.pattern_matches("Caches"));
        assert!(!rule.pattern_matches("abc.txt"));
    }

    #[test]
    fn platform_filter_is_table_driven() {
        // H-01：平台过滤改表驱动具体输入，不再写
        // `matches_platform() == (OS == "windows")` 这种「改坏实现仍绿」的恒等式。
        // 反向验证：把 matches_platform_for 的 os 守卫去掉 / 改错，下面用例必红。
        // "all" 的语义是跨平台；旧表把 ("all","linux") 写成 false，等于把
        // 「Linux 加载不到内置规则」这个 bug 固化成期望 —— 已订正。
        let mk = |platform: &str| CleanRule {
            id: "t".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "x".into(),
            platform: platform.into(),
            roots: vec![],
            patterns: vec!["Cache".into()],
            min_size: 0,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        };
        // (platform, os, expected)
        let cases = [
            ("all", "macos", true),
            ("all", "windows", true),
            ("all", "linux", true),
            ("all", "freebsd", true),
            ("macos", "macos", true),
            ("macos", "windows", false),
            ("macos", "linux", false),
            ("windows", "macos", false),
            ("windows", "windows", true),
            ("windows", "linux", false),
        ];
        for (platform, os, expected) in cases {
            assert_eq!(
                mk(platform).matches_platform_for(os),
                expected,
                "platform={platform}, os={os}"
            );
        }
    }

    #[test]
    fn scan_rule_root_respects_min_size_and_safety() {
        // 临时目录造一个 1KB 缓存子目录 + 一个 2MB 缓存子目录
        let tmp = std::env::temp_dir().join(format!("maclean_rules_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        crate::provenance::register_root(&tmp); // A-07b：规则根需显式声明准入
        let small = tmp.join("tiny");
        let big = tmp.join("BigCache");
        std::fs::create_dir_all(&small).unwrap();
        std::fs::create_dir_all(&big).unwrap();
        std::fs::write(small.join("a"), vec![0u8; 1024]).unwrap();
        std::fs::write(big.join("b"), vec![0u8; 2 * 1024 * 1024]).unwrap();

        let rule = CleanRule {
            id: "t".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "测试缓存".into(),
            platform: "all".into(),
            roots: vec![tmp.to_string_lossy().into_owned()],
            patterns: vec!["BigCache".into(), "tiny".into()],
            min_size: 1024 * 1024,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        };
        let no_running: Vec<String> = Vec::new();
        let items = scan_rule_root(&tmp, &rule, Some(no_running.as_slice()));
        // 只应命中 BigCache（>=1MB），tiny 被体积阈值过滤
        assert_eq!(items.len(), 1, "应只有大目录命中: {:?}", items);
        assert_eq!(items[0].path, big.to_string_lossy());
        assert!(items[0].size_bytes >= 2 * 1024 * 1024);
        assert_eq!(items[0].recommend, Recommend::Safe);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn required_stopped_processes_locks_items_fail_closed() {
        // 规则声明需停止的进程：
        // - 快照含该进程 → 锁定不可删；
        // - 快照成功且为空（已确认进程退出）→ 可删；
        // - 快照未知（None）→ fail-closed 强制锁定（A-06：旧实现把空列表当
        //   「没进程在跑」是 fail-open，本用例不再把它写成期望）。
        let tmp = std::env::temp_dir().join(format!("maclean_proc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        crate::provenance::register_root(&tmp); // A-07b：规则根需显式声明准入
        let cache = tmp.join("ChromeCache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("a"), vec![0u8; 2 * 1024 * 1024]).unwrap();

        let rule = CleanRule {
            id: "t".into(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "浏览器缓存".into(),
            platform: "all".into(),
            roots: vec![tmp.to_string_lossy().into_owned()],
            patterns: vec!["ChromeCache".into()],
            min_size: 1024 * 1024,
            risk: "Safe".into(),
            required_stopped_processes: vec!["Google Chrome".into()],
        };
        let running_chrome = vec!["google chrome".to_string()];
        let no_running: Vec<String> = Vec::new();

        // 进程仍在运行 → deletable=false + 原因
        let locked = scan_rule_root(&tmp, &rule, Some(running_chrome.as_slice()));
        assert_eq!(locked.len(), 1);
        assert!(!locked[0].deletable, "进程运行时必须锁定不可删");
        assert!(
            locked[0]
                .undeletable_reason
                .starts_with("required_stopped_processes:"),
            "原因应标记需退出进程: {}",
            locked[0].undeletable_reason
        );

        // 进程已退出（快照成功、空列表）→ 正常可删
        let free = scan_rule_root(&tmp, &rule, Some(no_running.as_slice()));
        assert_eq!(free.len(), 1);
        assert!(free[0].deletable, "进程退出后应可删");
        assert!(free[0].undeletable_reason.is_empty());

        // A-06：快照未知 → fail-closed 锁定（不可把「未知」当成「没有进程在跑」）
        let unknown = scan_rule_root(&tmp, &rule, None);
        assert_eq!(unknown.len(), 1);
        assert!(!unknown[0].deletable, "进程快照未知必须 fail-closed 锁定");
        assert!(unknown[0]
            .undeletable_reason
            .starts_with("required_stopped_processes:"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn required_processes_decision_pure_function_is_fail_closed() {
        // A-06：删前停进程的纯逻辑（生产 scan_rule_root 与本用例共用，禁止另写一套）。
        // 反向验证：把 None 分支改成返回 (true, "")（退回 fail-open），下面断言必红。
        let req = vec!["Google Chrome".to_string()];
        let running = vec!["google chrome".to_string()];
        let none: Vec<String> = Vec::new();
        let no_req: Vec<String> = Vec::new();

        // 无 required 约束：快照已知/未知都不锁定
        assert_eq!(
            required_processes_decision(&no_req, None),
            (true, String::new())
        );
        assert_eq!(
            required_processes_decision(&no_req, Some(none.as_slice())),
            (true, String::new())
        );

        // 快照未知 → fail-closed 锁定并给原因
        let (d, r) = required_processes_decision(&req, None);
        assert!(!d, "进程快照未知必须锁定");
        assert!(r.starts_with("required_stopped_processes:"));

        // 快照成功但要求的进程仍在 → 锁定
        let (d, r) = required_processes_decision(&req, Some(running.as_slice()));
        assert!(!d);
        assert!(r.contains("Google Chrome"));

        // 快照成功且要求的进程已退出 → 可删
        assert_eq!(
            required_processes_decision(&req, Some(none.as_slice())),
            (true, String::new())
        );
    }

    #[test]
    fn parse_process_snapshot_runs_both_platform_formats() {
        // A-06 / H-01：解析逻辑无 cfg，两个平台格式由入参区分，
        // macOS 开发机上也能真跑 Windows 的 tasklist 分支。
        let mac = "/usr/bin/Google Chrome\n/sbin/Finder\n\n";
        assert_eq!(
            parse_process_snapshot(mac, true),
            vec!["google chrome".to_string(), "finder".to_string()]
        );
        let win = "\"chrome.exe\",\"1234\",\"Console\"\r\n\"Finder.EXE\",\"9\",\"Console\"\r\n";
        assert_eq!(
            parse_process_snapshot(win, false),
            vec!["chrome.exe".to_string(), "finder.exe".to_string()]
        );
    }

    fn isolated_cache_root(label: &str) -> PathBuf {
        let root = home_dir()
            .join(".cache/maclean-core-tests")
            .join(format!("{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn regression_rule(id: &str, root: &Path, patterns: &[&str]) -> CleanRule {
        CleanRule {
            id: id.to_string(),
            name_key: "x".into(),
            desc_key: "x".into(),
            category: "构建缓存".into(),
            platform: "all".into(),
            roots: vec![root.to_string_lossy().into_owned()],
            patterns: patterns.iter().map(|s| (*s).to_string()).collect(),
            min_size: 0,
            risk: "Safe".into(),
            required_stopped_processes: vec![],
        }
    }

    #[test]
    fn nested_and_sibling_rule_candidates_are_counted_once_and_delete_idempotently() {
        let tmp = isolated_cache_root("r19-nested");
        std::fs::create_dir_all(&tmp).unwrap();
        crate::provenance::register_root(&tmp);

        let outer_cache = tmp.join("Cache");
        let inner_cache = outer_cache.join("Cache");
        let team_a = tmp.join("team-a/Cache");
        let team_b = tmp.join("team-b/Cache");
        let cache_storage = tmp.join("Service Worker/CacheStorage");
        let cache_storage_child = cache_storage.join("Data");
        for dir in [&inner_cache, &team_a, &team_b, &cache_storage_child] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(outer_cache.join("outer.bin"), vec![1u8; 1000]).unwrap();
        std::fs::write(inner_cache.join("inner.bin"), vec![1u8; 2000]).unwrap();
        std::fs::write(team_a.join("a.bin"), vec![1u8; 3000]).unwrap();
        std::fs::write(team_b.join("b.bin"), vec![1u8; 4000]).unwrap();
        std::fs::write(cache_storage.join("storage.bin"), vec![1u8; 5000]).unwrap();
        std::fs::write(cache_storage_child.join("child.bin"), vec![1u8; 6000]).unwrap();

        let rule = regression_rule(
            "r19-nested",
            &tmp,
            &["Cache", "Service Worker/CacheStorage"],
        );
        let scanner = RuleScanner { rules: vec![rule] };
        let result = scanner.scan();

        let expected = [
            outer_cache.clone(),
            team_a.clone(),
            team_b.clone(),
            cache_storage.clone(),
        ];
        let actual: std::collections::HashSet<Vec<String>> = result
            .items
            .iter()
            .map(|i| rule_path_key(&i.path, cfg!(target_os = "windows")))
            .collect();
        let expected_set: std::collections::HashSet<Vec<String>> = expected
            .iter()
            .map(|p| rule_path_key(&p.to_string_lossy(), cfg!(target_os = "windows")))
            .collect();
        assert_eq!(
            actual, expected_set,
            "只保留合理父级单元，平级 Cache 不得漏扫；实际: {:#?}",
            result.items
        );
        let expected_total: u64 = expected.iter().map(|p| dir_size(p)).sum();
        assert_eq!(
            result.total_size, expected_total,
            "合计必须等于去重后父级单元体积，不能累加 Cache/Cache 与 Storage/Data"
        );

        // 全选删除后再对同一批路径执行一次：父项已覆盖子项，重复执行也必须
        // 把“目标已消失”视为成功，不能产生子项删除失败噪声。
        for item in &result.items {
            crate::ops::best_effort_delete_with_reason(Path::new(&item.path))
                .unwrap_or_else(|e| panic!("首次删除 {} 失败: {:?}", item.path, e));
        }
        for item in &result.items {
            crate::ops::best_effort_delete_with_reason(Path::new(&item.path))
                .unwrap_or_else(|e| panic!("重复删除 {} 不幂等: {:?}", item.path, e));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn item_for_path(path: &Path, size: u64, risk: Recommend, locked: bool) -> ScanItem {
        ScanItem {
            path: path.to_string_lossy().into_owned(),
            size_bytes: size,
            category: "构建缓存".into(),
            selected: false,
            deletable: !locked,
            undeletable_reason: if locked {
                "required_stopped_processes:uv".into()
            } else {
                String::new()
            },
            recommend: risk,
            description: "x".into(),
            batch_paths: vec![],
            batch_mtimes: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn rule_dedup_merges_same_path_and_descendants_without_losing_constraints() {
        let parent = Path::new(r"C:\Users\u\AppData\Local\uv\cache");
        let child = parent.join("archive-v0");
        let sibling = parent.with_file_name("cache-evil");
        let items = vec![
            item_for_path(parent, 10_000, Recommend::Safe, false),
            item_for_path(parent, 10_000, Recommend::Advanced, true),
            item_for_path(&child, 4_000, Recommend::Safe, false),
            item_for_path(&sibling, 9_000, Recommend::Safe, false),
        ];
        let deduped = dedup_rule_items_for_os(items, true);
        assert_eq!(deduped.len(), 2, "同路径与后代合并，兄弟目录保留");
        let parent_item = deduped
            .iter()
            .find(|i| {
                crate::provenance::path_component_key_for(Path::new(&i.path), true)
                    == crate::provenance::path_component_key_for(parent, true)
            })
            .unwrap();
        assert_eq!(
            parent_item.size_bytes, 10_000,
            "父项体积绝不与自身/子项相加"
        );
        assert_eq!(parent_item.recommend, Recommend::Advanced);
        assert!(!parent_item.deletable);
        assert!(parent_item
            .undeletable_reason
            .contains("required_stopped_processes"));
        assert!(deduped.iter().any(|i| Path::new(&i.path) == sibling));
    }

    #[test]
    fn uv_custom_location_rejects_home_content_and_broad_roots() {
        let home = PathBuf::from(r"C:\Users\tester");
        let docs = PathBuf::from(r"D:\Redirected\Documents");
        let content = vec![docs.clone()];
        for forbidden in [
            home.clone(),
            home.join(r"Documents\uv"),
            home.join(r"Downloads\cache\uv"),
            home.join(r"AppData\Local"),
            home.join(r"AppData\Local\uv"),
            docs.clone(),
            docs.join("uv-cache"),
            PathBuf::from(r"C:\Windows\Temp\uv"),
        ] {
            // C:\Windows\Temp 由 validate_rule_root 拦截；纯位置函数只负责
            // home/内容/宽泛缓存，因此这里只断言其自身职责内的反例。
            if forbidden == Path::new(r"C:\Windows\Temp\uv") {
                continue;
            }
            assert!(
                !uv_custom_location_allowed_for(&forbidden, &home, &content, true),
                "不得接受危险/宽泛 UV_CACHE_DIR: {}",
                forbidden.display()
            );
        }
        assert!(uv_custom_location_allowed_for(
            &home.join(r"AppData\Local\uv\custom-cache"),
            &home,
            &content,
            true
        ));
        assert!(uv_custom_location_allowed_for(
            &PathBuf::from(r"E:\DevCaches\uv"),
            &home,
            &content,
            true
        ));
    }

    #[test]
    fn uv_windows_path_shapes_and_system_locations_are_rejected() {
        let home = PathBuf::from(r"C:\Users\tester");
        for forbidden in [
            r"C:\Windows\Temp\uv",
            r"C:\ProgramData\uv\cache",
            r"C:\Program Files\uv\cache",
        ] {
            assert!(
                !uv_custom_location_allowed_for(Path::new(forbidden), &home, &[], true),
                "系统位置必须拒绝: {forbidden}"
            );
        }
        for relative in [
            "C:uv\\cache",
            "C:relative\\uv",
            r"C:\workspace\..\Windows\Temp\uv",
            r"\\server\share\uv-cache",
        ] {
            assert!(
                !uv_safe_absolute_path_shape(relative, true),
                "盘符相对/遍历/UNC 路径必须拒绝: {relative}"
            );
        }
        assert!(uv_safe_absolute_path_shape(r"D:\DevCaches\uv", true));
    }

    #[test]
    fn uv_cache_structure_requires_real_bucket_or_uv_markers() {
        let tmp = isolated_cache_root("r20-structure");
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(!uv_has_cache_structure(&tmp), "空目录不能凭名字放行");
        std::fs::create_dir_all(tmp.join("Documents")).unwrap();
        assert!(!uv_has_cache_structure(&tmp), "任意子目录不是 uv 证据");
        std::fs::create_dir_all(tmp.join("archive-v0")).unwrap();
        assert!(uv_has_cache_structure(&tmp), "真实版本化 bucket 应识别");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn uv_builtin_rule_contains_windows_localappdata_default() {
        let rules: Vec<CleanRule> =
            serde_json::from_str(BUILTIN_RULES_JSON).expect("内置规则 JSON 必须可解析");
        let uv = rules.iter().find(|r| r.id == "uv-cache").unwrap();
        let normalized: Vec<String> = uv
            .roots
            .iter()
            .map(|r| r.replace('\\', "/").to_ascii_lowercase())
            .collect();
        assert!(
            normalized.iter().any(|r| r == "%localappdata%/uv/cache"),
            "uv 必须声明 Windows 官方默认根 %LOCALAPPDATA%/uv/cache，实际: {:?}",
            uv.roots
        );
        for template in [
            "%LOCALAPPDATA%/uv/cache",
            "%USERPROFILE%/AppData/Local/uv/cache",
        ] {
            assert!(
                safety::validate_rule_root(template).is_ok(),
                "uv 模板必须被现有解析器识别且合法: {template}"
            );
        }
    }

    struct UvEnvRestore {
        old: Option<std::ffi::OsString>,
    }

    impl Drop for UvEnvRestore {
        fn drop(&mut self) {
            match self.old.take() {
                Some(v) => std::env::set_var("UV_CACHE_DIR", v),
                None => std::env::remove_var("UV_CACHE_DIR"),
            }
        }
    }

    #[test]
    fn uv_cache_dir_env_positive_only_uses_real_uv_cache_root() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = UvEnvRestore {
            old: std::env::var_os("UV_CACHE_DIR"),
        };

        let tmp = isolated_cache_root("r20-uv-env");
        let custom = tmp.join("custom-uv");
        // uv 官方缓存由带版本号的 bucket 组成；用稳定的 archive bucket 作为
        // 结构证据，避免把任意同名目录当作 UV_CACHE_DIR 放行。
        let bucket = custom.join("archive-v0");
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(bucket.join("wheel.bin"), vec![7u8; 4096]).unwrap();
        std::env::set_var("UV_CACHE_DIR", &custom);

        let mut uv: CleanRule = serde_json::from_str::<Vec<CleanRule>>(BUILTIN_RULES_JSON)
            .unwrap()
            .into_iter()
            .find(|r| r.id == "uv-cache")
            .unwrap();
        uv.roots = vec![tmp
            .join("default-does-not-exist")
            .to_string_lossy()
            .into_owned()];
        uv.min_size = 0;
        let result = RuleScanner { rules: vec![uv] }.scan();
        let matching: Vec<&ScanItem> = result
            .items
            .iter()
            .filter(|i| Path::new(&i.path).starts_with(&custom))
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "真实 UV_CACHE_DIR 下的 uv bucket 应被扫描且只出现一次: {:#?}",
            result.items
        );
        assert_eq!(Path::new(&matching[0].path), bucket);

        // 伪造 env 指向用户内容目录，即使其中放了 uv bucket 也不得扫描或
        // 登记为 vetted root。
        let documents = tmp.join("Documents");
        let fake = documents.join("uv");
        std::fs::create_dir_all(fake.join("archive-v0")).unwrap();
        std::env::set_var("UV_CACHE_DIR", &fake);
        let rejected = uv_cache_dir_from_env();
        assert!(
            rejected.is_none(),
            "UV_CACHE_DIR 指向 Documents 必须拒绝: {rejected:?}"
        );
        assert!(
            !crate::provenance::registered_roots()
                .iter()
                .any(|r| r == &fake),
            "拒绝后不得登记伪造根"
        );

        // 相对路径 / 空值同样 fail-closed。
        std::env::set_var("UV_CACHE_DIR", "relative/uv");
        assert!(uv_cache_dir_from_env().is_none());
        std::env::set_var("UV_CACHE_DIR", "");
        assert!(uv_cache_dir_from_env().is_none());

        drop(old);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn multiple_rules_same_path_produce_one_item_and_one_total() {
        let tmp = isolated_cache_root("r19-multi-rule");
        let cache = tmp.join("pnpm/store");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("store.bin"), vec![3u8; 3000]).unwrap();
        crate::provenance::register_root(&tmp);
        let mut a = regression_rule("r19-a", &tmp, &["store"]);
        let mut b = regression_rule("r19-b", &tmp, &["pnpm/store"]);
        a.min_size = 0;
        b.min_size = 0;
        let result = RuleScanner { rules: vec![a, b] }.scan();
        let matching: Vec<_> = result
            .items
            .iter()
            .filter(|i| Path::new(&i.path) == cache)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "跨 rule 同路径只能出现一次: {:#?}",
            result.items
        );
        assert_eq!(result.total_size, dir_size(&cache));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
