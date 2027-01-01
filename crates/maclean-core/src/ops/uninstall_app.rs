//! 应用一键卸载（M-3）
//!
//! 应用卸载页的「一键卸载」入口：给定一个已安装应用的 .app 路径，
//! 一次完成「应用本体 + 关联数据 + 关联缓存」的卸载，全部走与扫描器
//! 完全一致的安全闸门：
//!
//! - **路径白名单**：只接受 `/Applications/` 与 `~/Applications/`（含
//!   `Chrome Apps.localized/` 等一层子目录）下的 `.app` 包，其它路径
//!   一律拒绝 —— 防止这个入口变成"删除任意目录"的通用通道；
//! - **保护级别**：Critical 直接拒绝；RequiresOfficialUninstaller
//!   （安全/MDM 应用）要求用官方卸载工具；DataProtected 放行但提示数据丢失；
//! - **官方卸载器优先**：设置开启时，应用自带卸载器则先启动卸载器
//!   （GUI 可见），不再自行删文件 —— 与 `start_delete` 的 M-1 行为一致；
//! - **执行复用 `start_delete`**：删除条目按扫描器同款 category 组装
//!   （`<名> (卸载)` / `<名> 数据` / `<名> 缓存`），逐成员过
//!   `safety::check_path_safety_with_category`，**永久删除（不进入废纸篓）**，
//!   并落 M-2 删除清单 + 待删快照。
//!
//! Chrome/Edge/Brave 及其它 Chromium 内核浏览器（Arc/Opera/豆包等）安装的 PWA：
//! 本体是 `~/Applications/<浏览器> Apps.localized/<Name>.app` 的轻量 shim
//! （可执行固定为 `app_mode_loader`）。一键卸载只移除该 shim（永久删除，
//! 不进入废纸篓）。
//!
//! 刻意**不**手动删除 Chromium PWA 的浏览器侧数据：其内部注册（Preferences /
//! LevelDB 的 web_apps 注册表）与 `Web Applications/Manifest Resources/<资源id>`
//! 用的是与 shim 的 shortcut id 不同的独立标识，无法安全映射，且浏览器运行中
//! 改写会损坏配置。浏览器下次启动自检到 shim 缺失，会自行清除失效注册与资源。
//! 因此 Chromium PWA 条目的关联数据按 0 处理，UI 仅展示 shim 本体体积（通常数 MB）。
//!
//! Safari Web App（`~/Applications/Safari Web Apps.localized/<Name>.app`）则不同：
//! 其 bundle id 与 `LSTemplateApplicationParameters.TemplateAppUUID` 携带完整
//! 模板 UUID，数据目录可按精确 UUID 定点映射（Containers 下的专属容器与共享
//! 容器里的同名子目录）。卸载时一并移除 shim 与这些专属容器，不触碰 Safari
//! 主应用、书签/历史及共享模板容器本体。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::app_protection::{self, ProtectionLevel};
use crate::i18n::{self, tf_lang};
use crate::scanner::uninstall::{
    app_protection_level, associated_files_for_app, detect_pwa_kind, find_pkg_receipts,
    get_app_display_name, get_bundle_id, is_cache_like_path, path_size_fast,
};
use crate::{logger, scanner};

use super::{start_delete, DeleteMessage};

/// 一键卸载结果
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct UninstallAppReport {
    /// blocked（拒绝执行）/ delegated（已交官方卸载器）/ done（已卸载）
    pub status: String,
    /// 给用户看的结果文案（zh/en 已按 lang_en 选好）
    pub message: String,
    /// 成功删除的顶层条目数（卸载固定永久删除，不进入废纸篓）
    pub deleted: usize,
    /// 被安全闸门拦截的条目数
    pub intercepted: usize,
    /// 路径已不存在等跳过数
    pub skipped: usize,
    /// 走废纸篓的条目数；卸载恒走永久删除，因此本字段恒为 0（保留字段兼容）
    pub restorable: usize,
    /// 清单记录总条目数（M-2）
    pub total: usize,
    /// M-2 删除清单 id（审计/追溯用；卸载永久删除，不提供还原）
    pub backup_id: Option<String>,
    /// 本次卸载涉及的字节数（本体 + 关联数据 + 关联缓存；删除前非阻塞估算，
    /// 缓存未命中时偏小，仅用于展示，删除不依赖它）
    pub freed_bytes: u64,
    /// 有关联项因系统保护（TCC：完全磁盘访问）或应用仍在运行而删除失败，
    /// 需要前端引导用户授权 / 退出应用后重试。
    #[serde(default)]
    pub needs_full_disk_access: bool,
    /// 应用本体（`/Applications` 下 root 安装的 .app）删除失败，需要前端引导
    /// 用户在「系统设置 → 隐私与安全性 → App 管理」授权（或系统弹窗确认）。
    /// 若已通过提权永久删除兜底成功，本字段为 false。
    #[serde(default)]
    pub needs_app_management: bool,
    /// 应用本体还在运行、删不掉。此时**不能**引导用户去开「App 管理」——
    /// 那不是权限问题，用户开了开关照样删不掉。
    #[serde(default)]
    pub needs_running: bool,
    /// 应用本体 `.app` 是否已从原路径移除（即使仍有部分关联数据被 TCC 拦截）。
    /// 供前端在「本体已删、数据残留」时移除旧卡片，同时保留残留提示。
    #[serde(default)]
    pub app_removed: bool,
    /// T-041：卸载后仍会留在系统里的 `pkgutil` 收据 id。
    ///
    /// 收据不在"文件"语义里（要 `pkgutil --forget` 才能清），所以不能算进
    /// 删除清单；但**必须报出来** —— 否则重装器看到收据会以为已安装而跳过。
    #[serde(default)]
    pub leftover_receipts: Vec<String>,
    /// T-040：提权删除失败且回滚失败时，文件留在哪个 staging 目录。
    /// 必须如实告诉用户位置 —— 这类残留不写出来就等于"文件消失了"。
    #[serde(default)]
    pub left_in_staging: Option<String>,
}

impl UninstallAppReport {
    fn blocked(message: String) -> Self {
        UninstallAppReport {
            status: "blocked".to_string(),
            message,
            ..Default::default()
        }
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn delegated(message: String) -> Self {
        UninstallAppReport {
            status: "delegated".to_string(),
            message,
            ..Default::default()
        }
    }
}

/// 一键卸载的路径白名单校验
///
/// 删除前先温和退出目标应用（best-effort）。
///
/// 不是"强制 kill"：优先 `osascript ... to quit` 走应用自己的退出流程，
/// 该存盘的能存盘。App Sandbox 未授权 Automation 时 AppleScript 会被拒绝，
/// 改为 `NSRunningApplication.terminate()`（不依赖 AppleEvent）；普通应用
/// 不做强杀，PWA shim 无未保存文档才允许 `forceTerminate`。退不掉也不阻塞
/// 卸载，最后由安全层给出明确原因。
#[cfg(target_os = "macos")]
fn quit_app_before_uninstall(app_path: &str, bundle_id: &str, is_pwa: bool) {
    use std::time::Duration;

    // 沙盒构建不发送 AppleEvent，bundle_id 不参与进程级退出。
    #[cfg(feature = "sandbox-only")]
    let _ = bundle_id;

    if !crate::safety::app_bundle_running(app_path) {
        return;
    }
    // 1) AppleScript 温和退出。PWA shim 收到 quit 后可能 2~4 秒才真正退出，
    //    原实现只等 2.5s 且检测有 2s 缓存，会在应用刚要退出时误拦截。
    //    App Sandbox 构建不发送 AppleEvent（无 Automation 授权），直接走进程级退出。
    #[cfg(not(feature = "sandbox-only"))]
    {
        let script = format!("tell application id \"{}\" to quit", bundle_id);
        let accepted = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if accepted && wait_until_quit(app_path, Duration::from_millis(5000)) {
            logger::info(&format!("[uninstall] 已先退出应用: {}", app_path));
            return;
        }
    }

    // 2) 进程级温和退出（NSRunningApplication.terminate，不经 AppleEvent）。
    if terminate_bundle(app_path, false, Duration::from_millis(1500)) {
        logger::info(&format!("[uninstall] 已退出应用进程: {}", app_path));
        return;
    }

    // 3) 仅 PWA shim（app_mode_loader 等）允许强制结束：不承载未保存文档，
    //    关闭后 shim 本体才能安全移除。
    if is_pwa && terminate_bundle(app_path, true, Duration::from_millis(1500)) {
        logger::info(&format!("[uninstall] 已强制退出网页应用进程: {}", app_path));
        return;
    }
    logger::warn(&format!(
        "[uninstall] 应用仍在运行，删除前需要用户先退出: {}",
        app_path
    ));
}

/// 轮询直到该 `.app` 不再运行或超时；每次查询前清掉运行检测缓存。
#[cfg(target_os = "macos")]
fn wait_until_quit(app_path: &str, timeout: std::time::Duration) -> bool {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + timeout;
    loop {
        crate::safety::invalidate_running_app_cache();
        if !crate::safety::app_bundle_running(app_path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// 通过 NSRunningApplication 请求终止该 `.app` 的进程并等待退出。
#[cfg(target_os = "macos")]
fn terminate_bundle(app_path: &str, force: bool, timeout: std::time::Duration) -> bool {
    let requested = crate::platform::ns_apps::terminate_running_bundle(app_path, force);
    if requested == 0 {
        // 进程可能刚好在两次检测之间退出；以实际状态为准。
        crate::safety::invalidate_running_app_cache();
        return !crate::safety::app_bundle_running(app_path);
    }
    wait_until_quit(app_path, timeout)
}

#[cfg(not(target_os = "macos"))]
fn quit_app_before_uninstall(_app_path: &str, _bundle_id: &str, _is_pwa: bool) {}

/// 只允许 `.app` 包、且位于 `/Applications/` 或 `~/Applications/`（含一层
/// 子目录，PWA 快捷方式所在）之下。用规范化后的真实路径比对，杜绝符号
/// 链接穿越；显式 `..` 组件直接拒绝。
pub fn is_uninstallable_app_path(path: &str) -> bool {
    is_uninstallable_app_path_with_home(path, &scanner::home_dir())
}

/// 指定 home 的白名单校验（MAS 沙盒用真实用户 home 识别 `~/Applications`）。
pub fn is_uninstallable_app_path_with_home(path: &str, home: &Path) -> bool {
    let p = Path::new(path);

    // 必须是 .app 包（目录）
    if p.extension().and_then(|e| e.to_str()) != Some("app") {
        return false;
    }
    // 显式 `..` 组件直接拒绝（无需 stat）
    if p.components().any(|c| c == std::path::Component::ParentDir) {
        return false;
    }
    if !p.is_dir() {
        return false;
    }

    let raw_roots: [PathBuf; 2] = [PathBuf::from("/Applications"), home.join("Applications")];
    let roots: Vec<PathBuf> = raw_roots
        .iter()
        .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
        .collect();
    let target = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    roots.iter().any(|r| target.starts_with(r))
}

/// 应用一键卸载（阻塞执行；UI 应放后台线程调用）
///
/// `prefer_official_uninstaller`：应用自带官方卸载器时优先启动卸载器并
/// 返回 `delegated`，不自行删文件（卸载器通常连 launchd / pkgutil 收据
/// 一并处理，删文件会与它抢数据）。关闭时走完整删除。
pub fn uninstall_app(
    app_path: &str,
    lang_en: bool,
    prefer_official_uninstaller: bool,
) -> UninstallAppReport {
    uninstall_app_with_home(
        app_path,
        &scanner::home_dir(),
        lang_en,
        prefer_official_uninstaller,
    )
}

/// 指定 home 的一键卸载：关联数据/缓存发现与 `~/Applications` 白名单都基于
/// 传入的 `home`，供 MAS 沙盒传入真实用户 home（容器 home 下会漏掉全部关联数据）。
pub fn uninstall_app_with_home(
    app_path: &str,
    home: &Path,
    lang_en: bool,
    prefer_official_uninstaller: bool,
) -> UninstallAppReport {
    // 1) 路径白名单（安全边界，前端传来的路径不被信任）
    if !is_uninstallable_app_path_with_home(app_path, home) {
        logger::warn(&format!("[uninstall] 拒绝非白名单路径: {}", app_path));
        return UninstallAppReport::blocked(
            i18n::t_lang(lang_en, "uninstall_invalid_path").to_string(),
        );
    }

    // 2) 读取 bundle id / 展示名
    let Some(bundle_id) = get_bundle_id(Path::new(app_path)) else {
        return UninstallAppReport::blocked(
            i18n::t_lang(lang_en, "uninstall_no_bundle").to_string(),
        );
    };
    let name = get_app_display_name(Path::new(app_path)).unwrap_or_else(|| {
        Path::new(app_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "未知应用".to_string())
    });

    // 3) 保护级别（与清单同一套判定；PWA 只处理 shim 本体与其规则）
    let pwa_kind = detect_pwa_kind(Path::new(app_path), &bundle_id, app_path);
    let is_pwa = pwa_kind.is_some();
    let protection = app_protection_level(&bundle_id, pwa_kind);
    if matches!(protection, ProtectionLevel::Critical) {
        return UninstallAppReport::blocked(
            i18n::t_lang(lang_en, "uninstall_blocked_critical").to_string(),
        );
    }
    if matches!(protection, ProtectionLevel::RequiresOfficialUninstaller) {
        let vendor = app_protection::get_security_vendor(&bundle_id).unwrap_or("官方");
        return UninstallAppReport::blocked(tf_lang(
            lang_en,
            "uninstall_blocked_official",
            &[vendor],
        ));
    }

    // 4) 官方卸载器优先（设置开启时；与 start_delete 的 M-1 同款判定）
    //    PWA 的 shim 不是独立应用，不能把它交给同名/同级卸载器。
    if !is_pwa && prefer_official_uninstaller {
        if let Some(u) =
            crate::scanner::official_uninstaller::find_official_uninstaller(app_path, &name)
        {
            #[cfg(target_os = "macos")]
            {
                match crate::scanner::official_uninstaller::launch(&u) {
                    Ok(_) => {
                        logger::info(&format!(
                            "[uninstall] 交由官方卸载器处理: {} -> {}",
                            app_path, u.path
                        ));
                        return UninstallAppReport::delegated(tf_lang(
                            lang_en,
                            "uninstall_delegated",
                            &[&u.path],
                        ));
                    }
                    Err(e) => {
                        logger::warn(&format!(
                            "[uninstall] 官方卸载器启动失败，回落到删除: {} ({})",
                            app_path, e
                        ));
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = &u;
            }
        }
    }

    // 4.5) 删除前先温和退出：正在运行的应用删不掉，而用户往往不知道该退
    //      什么（PWA 就是浏览器里的一个窗口）。先 quit 并等待退出（含清缓存
    //      与 AppleEvent 不可用时的进程级兜底）；退不掉就照常尝试，失败时
    //      会给出「请先退出应用」的明确提示。
    quit_app_before_uninstall(app_path, &bundle_id, is_pwa);

    // 5) 组装删除条目（category 与扫描器同款，安全闸门口径一致）
    //
    // - Chromium PWA 刻意只移除 shim `.app` 本体：浏览器侧注册表与 Manifest
    //   Resources 使用独立标识，无法从 shim 安全映射；按应用名盲找关联数据还可能
    //   误伤同名原生应用的数据目录。浏览器下次启动会自行清理失效注册。
    // - Safari Web App 有严格的模板 UUID 签名，可精确枚举其专属容器（见
    //   `associated_files_for_app`）；不触碰 Safari 主应用与共享模板容器。
    let associated =
        associated_files_for_app(home, Path::new(app_path), &bundle_id, &name, pwa_kind);
    let (cache_paths, data_paths): (Vec<String>, Vec<String>) =
        associated.into_iter().partition(|p| is_cache_like_path(p));

    // T-041：收据只做"发现并报告"，最多等 300ms（不拖住卸载主流程）。
    // PWA shim 不是 pkg 安装的独立应用，跳过收据查找。
    let leftover_receipts = if is_pwa {
        Vec::new()
    } else {
        find_pkg_receipts(&bundle_id, std::time::Duration::from_millis(300))
    };

    let mut entries: Vec<(String, String, Vec<String>, bool, u64)> = Vec::new();
    let mut freed_bytes: u64 = 0;

    // 本体体积仅用于报告展示（M-2 快照），删除不依赖它：只读持久缓存，未命中
    // 给 0，绝不为算大小遍历本体而拖住卸载（见 path_size_fast）。
    // 注意：加入删除条目的判据是「路径存在/合法」（上方已校验），绝不能用
    // size>0 判定——缓存未命中时体积为 0，但本体必须照常删除。
    let app_size = path_size_fast(app_path);
    freed_bytes += app_size;
    entries.push((
        app_path.to_string(),
        format!("{} (卸载)", name),
        vec![app_path.to_string()],
        false,
        app_size,
    ));

    if !data_paths.is_empty() {
        // 非阻塞估算：命中缓存给值，未命中记 0，不影响删除。
        let data_size: u64 = data_paths.iter().map(|p| path_size_fast(p)).sum();
        freed_bytes += data_size;
        entries.push((
            data_paths[0].clone(),
            format!("{} 数据", name),
            data_paths,
            false,
            data_size,
        ));
    }

    if !cache_paths.is_empty() {
        let cache_size: u64 = cache_paths.iter().map(|p| path_size_fast(p)).sum();
        freed_bytes += cache_size;
        entries.push((
            cache_paths[0].clone(),
            format!("{} 缓存", name),
            cache_paths,
            false,
            cache_size,
        ));
    }

    if entries.is_empty() {
        return UninstallAppReport::blocked(i18n::t_lang(lang_en, "uninstall_nothing").to_string());
    }

    // 5.5) 卸载条目由 core 在本轮校验后即时计算（.app 本体 + 关联数据/缓存），
    //      不属于扫描候选列表；登记为本轮卸载候选，使 start_delete 的来源准入
    //      闸门能验证这些精确路径（后续仍逐项复核对象身份）。
    let uninstall_candidates: Vec<String> = entries
        .iter()
        .flat_map(|(_, _, paths, _, _)| paths.iter().cloned())
        .collect();
    crate::provenance::register_scan_item_paths(&uninstall_candidates);

    // 6) 执行：同一套 start_delete（安全闸门 + 永久删除 + M-2 清单 + 待删快照）。
    //    卸载条目的 use_trash 均为 false（永久删除，不进入废纸篓）。
    //    官方卸载器已在上一步处理过，这里传 false 避免二次触发。
    let cancel = Arc::new(AtomicBool::new(false));
    let mut delete_rx: Option<mpsc::Receiver<DeleteMessage>> = None;
    start_delete(entries, lang_en, &mut delete_rx, false, false, cancel);

    let mut report = UninstallAppReport {
        status: "done".to_string(),
        freed_bytes,
        leftover_receipts: leftover_receipts.clone(),
        ..Default::default()
    };

    // 收集普通删除失败的路径：循环结束后统一归因 + 对 root 属主 .app 做提权兜底
    let mut failed_paths: Vec<String> = Vec::new();
    if let Some(rx) = delete_rx {
        while let Ok(msg) = rx.recv() {
            match msg {
                DeleteMessage::Log(_text, failed_path, _category, ok) => {
                    if ok {
                        report.deleted += 1;
                    } else {
                        report.intercepted += 1;
                        failed_paths.push(failed_path);
                    }
                }
                DeleteMessage::Skip(..) => report.skipped += 1,
                DeleteMessage::BackupRecorded {
                    id,
                    restorable,
                    total,
                } => {
                    report.backup_id = Some(id);
                    report.restorable = restorable;
                    report.total = total;
                }
                // CORE-U04：ResidualCleaned 是 cfg(windows) 变体，显式 arm 输出
                // 可读信息（复用 ops 的生产摘要），不再被 `_ => {}` 静默吞掉。
                #[cfg(target_os = "windows")]
                DeleteMessage::ResidualCleaned(reg, env, files) => {
                    logger::info(&crate::ops::residual_cleaned_summary(reg, env, files));
                }
                DeleteMessage::Done => break,
                _ => {}
            }
        }
    }

    // 失败归因 + 提权兜底：
    // - 沙盒容器 / 共享容器 / HTTPStorages 等 → 需「完全磁盘访问」，只能去设置开；
    // - `/Applications` 下 root 安装的 .app 本体 → 用 sudo 提权**永久删除**
    //   （卸载就是要腾空间，不移废纸篓）；提权不可用（Touch ID 未启用/用户
    //   取消/没有 Touch ID 且密码框被拒）时才引导「App 管理」授权。
    let mut needs_fda = false;
    let mut needs_am = false;
    let mut needs_running = false;
    for fp in &failed_paths {
        match tcc_domain_of_path(fp) {
            TccDomain::FullDiskAccess => needs_fda = true,
            TccDomain::AppManagement => {
                // 还在跑就没必要提权、更不该让用户去开「App 管理」：
                // 先如实告诉用户把应用退出。
                if crate::safety::app_bundle_running(fp) {
                    needs_running = true;
                    continue;
                }
                #[cfg(target_os = "macos")]
                let (removed, leftover_staging) = {
                    // T-040：拿类型化结果，不再只看 bool —— "文件停在 staging"
                    // 与"没删掉"是两种完全不同的用户处境，必须分别说明。
                    let outcome = super::sudo_remove_app_typed(fp, lang_en);
                    let staging = std::path::Path::new(fp)
                        .parent()
                        .map(|d| crate::elevated_delete::staging_dir_for(&d.to_string_lossy()))
                        .unwrap_or_default();
                    if outcome.left_in_staging() {
                        logger::warn(&format!(
                            "[uninstall] 提权删除未完成，文件可能仍在 {}（{}）: {}",
                            staging,
                            outcome.code(),
                            fp
                        ));
                        (false, Some(staging))
                    } else {
                        if !outcome.target_gone() {
                            logger::info(&format!(
                                "[uninstall] 提权删除未成功（{}）: {}",
                                outcome.code(),
                                fp
                            ));
                        }
                        (outcome.is_ok(), None)
                    }
                };
                #[cfg(not(target_os = "macos"))]
                let (removed, leftover_staging): (bool, Option<String>) = (false, None);
                if let Some(dir) = leftover_staging {
                    report.left_in_staging = Some(dir);
                }
                if removed || !std::path::Path::new(fp).exists() {
                    // 提权结果码异常但目标已不在磁盘上，按已删除处理，避免误报
                    // “需要管理员授权”把真正剩下的 TCC 数据权限提示淹没。
                    report.deleted += 1;
                    report.intercepted = report.intercepted.saturating_sub(1);
                } else {
                    needs_am = true;
                }
            }
            TccDomain::Other => {}
        }
    }
    report.needs_full_disk_access = needs_fda;
    report.needs_app_management = needs_am;
    report.needs_running = needs_running;
    report.app_removed = !Path::new(app_path).exists();

    // 卸载改变了大目录占用：丢弃只读体积缓存（与 clean_execute 一致）
    scanner::sizecache::invalidate_all();

    let mut message = if report.intercepted == 0 {
        tf_lang(
            lang_en,
            "uninstall_done",
            &[&name, &report.deleted.to_string()],
        )
    } else if report.app_removed {
        tf_lang(
            lang_en,
            "uninstall_partial_app_removed",
            &[&name, &report.intercepted.to_string()],
        )
    } else {
        tf_lang(
            lang_en,
            "uninstall_partial",
            &[&name, &report.intercepted.to_string()],
        )
    };
    // 把「为什么被拦」直接写进提示：只报数字，用户只能看到
    //「1 项被拦截或删除失败」却不知道下一步该做什么。
    if report.needs_app_management {
        message.push_str(i18n::t_lang(lang_en, "uninstall_hint_app_management"));
    }
    if report.needs_running {
        message.push_str(i18n::t_lang(lang_en, "uninstall_hint_running"));
    }
    if report.needs_full_disk_access {
        message.push_str(i18n::t_lang(lang_en, "uninstall_hint_fda"));
    }
    report.message = message;

    logger::info(&format!(
        "[uninstall] {} 一键卸载完成: {} 项, {} 项被拦截, 涉及 {} 字节 (fda={}, am={})",
        name,
        report.deleted,
        report.intercepted,
        freed_bytes,
        report.needs_full_disk_access,
        report.needs_app_management
    ));

    report
}

/// 删除失败路径的 TCC 保护域分类，用于前端引导与提权兜底决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TccDomain {
    /// 沙盒容器 / 共享容器 / HTTPStorages / Cookies / WebKit / Application Scripts：
    /// 只能由用户在「系统设置 → 隐私与安全性 → 完全磁盘访问」手动授权。
    FullDiskAccess,
    /// `/Applications` 下的 .app 本体：删除受「App 管理」管控或系统授权弹窗确认；
    /// root 安装（root:wheel）的还可走 sudo 提权永久删除兜底。
    AppManagement,
    /// 非 TCC 保护域（普通用户缓存等），无需引导授权。
    Other,
}

/// 判断删除失败路径属于哪个 TCC 保护域。
///
/// 这些位置的删除失败在普通用户机上绝大多数不是"文件坏了"，而是：
/// - `~/Library/Containers`、`Group Containers`、`HTTPStorages`、`Cookies`、
///   `WebKit`、`Application Scripts` 等受 TCC 沙盒 / 完全磁盘访问保护；
/// - `/Applications/*.app` 本体删除受「App 管理」权限管控，或应用仍在运行被占用。
pub(crate) fn tcc_domain_of_path(path: &str) -> TccDomain {
    let l = path.to_lowercase();
    let protected_data = l.contains("/library/containers/")
        || l.contains("/library/group containers/")
        || l.contains("/library/httpstorages/")
        || l.contains("/library/cookies/")
        || l.contains("/library/webkit/")
        || l.contains("/library/application scripts/");
    if protected_data {
        return TccDomain::FullDiskAccess;
    }
    let app_bundle =
        l.ends_with(".app") && (l.starts_with("/applications/") || l.contains("/applications/"));
    if app_bundle {
        return TccDomain::AppManagement;
    }
    TccDomain::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_u04_residual_cleaned_has_explicit_match_arm() {
        // CORE-U04：ResidualCleaned 是 cfg(windows) 变体，本机（macOS）无法
        // 构造该枚举值，故用源码级断言钉住「生产 match 有显式 arm」。
        // 反向验证：删掉 / 注释掉该 arm，下面两条断言立刻红。
        let src = include_str!("uninstall_app.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        let has_arm = prod.lines().any(|l| {
            let t = l.trim();
            !t.starts_with("//")
                && !t.starts_with("/*")
                && !t.starts_with('*')
                && t.contains("DeleteMessage::ResidualCleaned")
        });
        assert!(
            has_arm,
            "消费端缺少 DeleteMessage::ResidualCleaned 显式 arm"
        );
        assert!(
            prod.lines().any(|l| {
                let t = l.trim();
                !t.starts_with("//") && t.contains("residual_cleaned_summary")
            }),
            "ResidualCleaned arm 没有输出可读摘要"
        );
    }

    #[test]
    fn core_u04_residual_cleaned_summary_is_readable() {
        // 行为测试：摘要把三个计数都渲染出来，不是空串。
        let s = crate::ops::residual_cleaned_summary(1, 2, 3);
        assert!(s.contains("残留清理完成"), "摘要不可读: {s}");
        assert!(s.contains('1') && s.contains('2') && s.contains('3'));
    }

    #[test]
    fn invalid_paths_are_rejected_without_touching_fs() {
        // 白名单边界：这些路径必须在触碰文件系统之前就被拒绝
        assert!(!is_uninstallable_app_path("/etc/passwd"));
        assert!(!is_uninstallable_app_path("/Users/Shared/Evil.app"));
        assert!(!is_uninstallable_app_path("/tmp/foo.app"));
        assert!(!is_uninstallable_app_path("/Applications/Foo"));
        assert!(!is_uninstallable_app_path(
            "/Applications/../../etc/Foo.app"
        ));
        assert!(!is_uninstallable_app_path(""));
        assert!(!is_uninstallable_app_path("~/Applications/Foo.app"));
    }

    /// MAS 沙盒：`~/Applications` 白名单必须基于显式传入的真实 home。
    #[test]
    fn home_scoped_whitelist_uses_supplied_home() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let home = std::env::temp_dir().join(format!(
            "maclean-uninstall-home-{}-{nanos}",
            std::process::id()
        ));
        let app = home.join("Applications/Foo.app");
        std::fs::create_dir_all(app.join("Contents")).unwrap();

        assert!(is_uninstallable_app_path_with_home(
            &app.to_string_lossy(),
            &home
        ));
        let other_home = home.join("other-home");
        assert!(!is_uninstallable_app_path_with_home(
            &app.to_string_lossy(),
            &other_home
        ));
        // 非 .app / 非 Applications 路径仍拒绝
        assert!(!is_uninstallable_app_path_with_home(
            &home.join("Applications/Foo").to_string_lossy(),
            &home
        ));
        assert!(!is_uninstallable_app_path_with_home(
            &home.join("Elsewhere/Evil.app").to_string_lossy(),
            &home
        ));

        // 缺少 bundle id 时 core 必须返回 blocked，且绝不能删除目录
        let report = uninstall_app_with_home(&app.to_string_lossy(), &home, false, false);
        assert_eq!(report.status, "blocked");
        assert!(app.is_dir(), "被拒绝的卸载不得删除应用目录");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn uninstall_app_rejects_non_whitelist_path() {
        // 不存在的越界路径：必须返回 blocked，绝不能尝试删除
        let r = uninstall_app("/tmp/maclean-nonexistent-xyz.app", false, false);
        assert_eq!(r.status, "blocked");
        assert!(r.deleted == 0 && r.intercepted == 0);
        assert!(!r.message.is_empty());
    }

    #[test]
    fn system_applications_paths_are_not_uninstallable() {
        // /System 路径不在白名单内，即使看起来像 .app 也必须拒绝
        assert!(!is_uninstallable_app_path(
            "/System/Applications/Safari.app"
        ));
        assert!(!is_uninstallable_app_path(
            "/System/Applications/Utilities/Terminal.app"
        ));
    }

    #[test]
    fn protected_or_running_path_detection() {
        // 沙盒容器 / 共享容器 / HTTPStorages → 需完全磁盘访问
        assert_eq!(
            tcc_domain_of_path(
                "/Users/x/Library/Containers/com.tencent.xinWeChat/Data/Library/Caches/a"
            ),
            TccDomain::FullDiskAccess
        );
        assert_eq!(
            tcc_domain_of_path("/Users/x/Library/Group Containers/group.com.x/a"),
            TccDomain::FullDiskAccess
        );
        assert_eq!(
            tcc_domain_of_path("/Users/x/Library/HTTPStorages/com.example.app"),
            TccDomain::FullDiskAccess
        );
        // /Applications 下的 .app 本体 → 需 App 管理或应用正在运行
        assert_eq!(
            tcc_domain_of_path("/Applications/Xmind.app"),
            TccDomain::AppManagement
        );
        // 普通用户缓存 / 下载项不是 TCC 保护域，不应误报
        assert_eq!(
            tcc_domain_of_path("/Users/x/Library/Caches/com.example.app"),
            TccDomain::Other
        );
        assert_eq!(
            tcc_domain_of_path("/Users/x/Downloads/a.txt"),
            TccDomain::Other
        );
    }

    #[test]
    fn sudo_remove_app_rejects_unsafe_inputs_without_touching_fs() {
        // 形态不符 / 非 /Applications / 含危险字符的路径必须在提权前被拒绝
        // （这些分支不触碰文件系统，任何机器上都能测）
        #[cfg(target_os = "macos")]
        {
            assert!(!crate::ops::sudo_remove_app("/Users/x/foo.app", false));
            assert!(!crate::ops::sudo_remove_app("/tmp/foo.app", false));
            assert!(!crate::ops::sudo_remove_app(
                "/Applications/evil$(rm -rf /).app",
                false
            ));
            assert!(!crate::ops::sudo_remove_app(
                "/Applications/evil'.app",
                false
            ));
            assert!(!crate::ops::sudo_remove_app(
                "/Applications/notanapp",
                false
            ));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pwa_uninstall_only_targets_shim_not_same_named_native_data() {
        use std::fs;
        let root = std::env::temp_dir().join(format!(
            "maclean_pwa_uninstall_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = root.join("home");
        let shim = home.join("Applications/Chrome Apps.localized/Notion.app");
        fs::create_dir_all(shim.join("Contents")).unwrap();
        fs::write(
            shim.join("Contents/Info.plist"),
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
              <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
              \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
              <plist version=\"1.0\"><dict>\
              <key>CFBundleIdentifier</key><string>com.google.Chrome.app.pwanotion</string>\
              <key>CFBundleExecutable</key><string>app_mode_loader</string>\
              <key>CFBundleName</key><string>Notion</string>\
              <key>CFBundleShortVersionString</key><string>1.0</string>\
              <key>CrAppModeShortcutID</key><string>pwanotion</string>\
              <key>CrBundleIdentifier</key><string>com.google.Chrome</string>\
              </dict></plist>",
        )
        .unwrap();
        fs::write(shim.join("Contents/payload.bin"), vec![0u8; 2048]).unwrap();

        // 同名原生应用数据：PWA 卸载绝不能按应用名把它一并删除
        let native_data = home.join("Library/Application Support/Notion");
        fs::create_dir_all(&native_data).unwrap();
        fs::write(native_data.join("data.bin"), b"keep-me").unwrap();

        let report = uninstall_app_with_home(
            &shim.to_string_lossy(),
            &home,
            false,
            true, // 打开官方卸载器优先也不应委派 PWA
        );
        assert_ne!(
            report.status, "blocked",
            "PWA 应通过白名单与保护判定: {}",
            report.message
        );
        assert_ne!(report.status, "delegated", "PWA 不应被交给官方卸载器");
        assert!(
            native_data.join("data.bin").is_file(),
            "PWA 卸载不得误删同名原生应用的数据"
        );
        assert!(
            report.total <= 1,
            "只应准备 shim 本体一个删除条目，实际 {}",
            report.total
        );
        assert!(report.deleted <= 1);

        fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn safari_web_app_uninstall_includes_exclusive_uuid_containers() {
        use std::fs;
        let root = std::env::temp_dir().join(format!(
            "maclean_safari_uninstall_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let home = root.join("home");
        let uuid = "29428BA0-1365-4D14-80B3-3011401EA222";
        let other_uuid = "11111111-2222-3333-4444-555555555555";
        let bundle_id = format!("com.apple.Safari.WebApp.{uuid}");
        let webapp = home.join("Applications/Safari Web Apps.localized/YouTube.app");
        fs::create_dir_all(webapp.join("Contents")).unwrap();
        fs::write(
            webapp.join("Contents/Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                 <plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{bundle_id}</string>\
                 <key>CFBundleExecutable</key><string>YouTube</string>\
                 <key>CFBundleName</key><string>YouTube</string>\
                 <key>CFBundleShortVersionString</key><string>1.0</string>\
                 <key>LSTemplateApplication</key><true/>\
                 <key>LSTemplateApplicationParameters</key><dict>\
                 <key>CFBundleIdentifier</key><string>com.apple.Safari.WebApp</string>\
                 <key>TemplateAppUUID</key><string>{uuid}</string>\
                 </dict></dict></plist>"
            ),
        )
        .unwrap();
        fs::write(webapp.join("Contents/payload.bin"), vec![0u8; 2048]).unwrap();

        let shared = home.join("Library/Containers/com.apple.Safari.WebApp/Data");
        let direct = home.join("Library/Containers").join(&bundle_id);
        let nested = shared.join("Library/Containers").join(&bundle_id);
        let tmp = shared.join("tmp/WebApp").join(uuid);
        let other = home
            .join("Library/Containers")
            .join(format!("com.apple.Safari.WebApp.{other_uuid}"));
        let safari_data = home.join("Library/Safari/Bookmarks.plist");
        let native_data = home.join("Library/Application Support/YouTube");
        for dir in [&direct, &nested, &tmp, &other, &native_data] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("data.bin"), vec![0u8; 1024]).unwrap();
        }
        fs::create_dir_all(safari_data.parent().unwrap()).unwrap();
        fs::write(&safari_data, b"safari-bookmarks").unwrap();

        let associated =
            associated_files_for_app(&home, &webapp, &bundle_id, "YouTube", Some("safari"));
        assert_eq!(associated.len(), 3);
        assert!(associated
            .iter()
            .all(|p| p.contains(uuid) && !p.contains(other_uuid)));

        let report = uninstall_app_with_home(&webapp.to_string_lossy(), &home, false, true);
        assert_ne!(
            report.status, "blocked",
            "Safari Web App 应可卸载: {}",
            report.message
        );
        assert_ne!(
            report.status, "delegated",
            "Safari Web App 不应被交给官方卸载器"
        );
        // 卸载条目在 core 内登记为精确候选后应通过来源准入，实际删除
        // shim 本体 + 3 个专属容器（不能包含其它 Web App、Safari 书签
        // 或同名原生应用数据）。
        assert_eq!(
            report.intercepted, 0,
            "卸载条目不应被安全闸门拦截: {}",
            report.message
        );
        assert_eq!(
            report.deleted, 4,
            "应删除 shim + 3 个专属容器（4 项），实际 deleted={}",
            report.deleted
        );
        assert!(!webapp.exists());
        assert!(!direct.exists() && !nested.exists() && !tmp.exists());
        assert!(other.join("data.bin").is_file());
        assert!(native_data.join("data.bin").is_file());
        assert!(safari_data.is_file());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn path_size_fast_never_recurses_and_uses_file_len() {
        let d = std::env::temp_dir().join(format!("maclean_psf_{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/f.bin"), vec![0u8; 1234]).unwrap();
        // 目录未命中缓存：必须返回 0，而不是去递归算出 1234（删除不能被统计阻塞）
        assert_eq!(
            crate::scanner::uninstall::path_size_fast(&d.to_string_lossy()),
            0
        );
        // 普通文件取元数据长度（一次 stat，廉价）
        let f = d.join("one.bin");
        std::fs::write(&f, vec![0u8; 77]).unwrap();
        assert_eq!(
            crate::scanner::uninstall::path_size_fast(&f.to_string_lossy()),
            77
        );
        // 不存在的路径返回 0
        assert_eq!(
            crate::scanner::uninstall::path_size_fast("/tmp/no-such-maclean-xyz-psf"),
            0
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
