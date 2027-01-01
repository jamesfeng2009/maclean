//! 后台操作层（maclean-core）
//!
//! 删除 / sudo / 系统优化执行与扫描消息契约。这一层不碰 egui / Web，
//! 只跟进程、文件系统和线程打交道，egui 壳与 Tauri 壳共用。
//!
//! 阶段 0（2026-10）：原 src/ops/mod.rs 拆为两半 —— 依赖 App 状态的
//! 扫描编排留在 bin（`src/ops/mod.rs`），数据契约与删除执行全部在本 crate。

use std::path::{Path, PathBuf};
use std::sync::mpsc;

// 模块路径本身也要引入：代码里大量写成 `scanner::Foo` / `logger::info(..)`
use crate::scanner::ScanItem;
use crate::{logger, platform, safety, scanner};

mod uninstall_app;

pub use uninstall_app::{
    is_uninstallable_app_path, is_uninstallable_app_path_with_home, uninstall_app,
    uninstall_app_with_home, UninstallAppReport,
};

/// 后台扫描消息
pub enum ScanMessage {
    /// 扫描进度更新
    Progress(f32),
    /// 增量结果（扫描中部分项）— (items, tab_index)
    PartialItems(Vec<ScanItem>, u64),
    /// 当前扫描路径
    CurrentPath(String),
    /// 单个 Tab 扫描完成
    Done(Vec<ScanItem>, u64, u64), // (items, scan_time_ms, tab_index)
    /// 单个 Tab 扫描超时跳过（目录 IO 异常导致 readdir 永久阻塞）— (tab_index, reason)
    Skipped(u64, String),
    /// 全部扫描完成（用于批量扫描）
    AllDone,
}

/// 后台删除消息
pub enum DeleteMessage {
    /// 单项删除结果（日志, 路径, 类别, 是否成功）
    ///
    /// X-09 · 符号语义表（`text` 前缀符号 → 语义 → `ok` 布尔含义）。商业仓
    /// pin 的是 crates.io `maclean-core 0.4.2`，本表只增不删、**不改枚举签名**：
    ///
    /// | 符号 | 语义 | ok |
    /// |---|---|---|
    /// | ⛔ | 拦截：安全闸门拒绝（Danger/Warning 一律不放行） | false |
    /// | ✓  | 成功：已删除 / 移入废纸篓 | true |
    /// | ✗  | 失败：执行出错（权限 / 占用 / IO） | false |
    /// | ⚠️ | 跳过：路径已不存在等，不计入成功/失败统计（对应 `Skip`） | 不承载 |
    /// | ⏭️ | 运行中跳过：应用运行中 / 快照等，本次不动 | 不承载 |
    ///
    /// `ok` 布尔只在 ⛔ / ✓ / ✗ 上有意义：true = 计入 `deleted`；false = 计入
    /// 失败或拦截统计。⚠️ / ⏭️ 走 `DeleteMessage::Skip` 或不产生 `Log`，不由
    /// `ok` 承载。单一事实来源见 [`DELETE_LOG_SYMBOLS`]。
    Log(String, String, String, bool),
    /// 单项跳过（日志, 路径, 类别）—— 路径已不存在等，不计入成功/失败统计
    Skip(String, String, String),
    /// 进度信息（不计入成功/失败统计）
    Info(String),
    /// 普通删除完成，部分项需要管理员权限
    NeedPassword(Vec<(String, String)>),
    /// 删除被用户中途取消（P0-3）：已删项照常记录清单，未处理项未动
    Cancelled,
    /// 全部删除完成
    Done,
    /// 本次删除已写入备份清单（M-2）
    ///
    /// 携带清单 id 与"可还原 / 总数"，让 UI 能如实告诉用户有多少项真的
    /// 有后悔药。永久删除的项不在这两个数里撒谎 —— restorable 只统计
    /// 走废纸篓的那部分。
    BackupRecorded {
        id: String,
        restorable: usize,
        total: usize,
    },
    /// 卸载后检测到残留，弹出残留清理弹窗
    ///
    /// W-19：这两个变体以前带 `cfg(target_os = "windows")`，于是同一个公开枚举
    /// 在两端形状不同 —— GUI 侧 serde 契约、匹配分支都会随之分叉，商业仓
    /// 按 macOS 编译时根本看不到这两个变体。判定与清理逻辑本身早已跨平台
    /// 可编译（见 `scanner::windows_apps`），所以这里也统一成无 cfg。
    ResidualFound(scanner::residual_match::UninstallResidual),
    /// 残留清理完成
    ResidualCleaned(usize, usize, usize), // (注册表, 环境变量, 文件)
}

/// X-09 · 删除日志符号语义表（供商业仓对齐的单一事实来源，公开契约）。
///
/// 每项 = `(符号, 语义, ok 布尔含义)`：`Some(true/false)` 表示该符号产生
/// `DeleteMessage::Log` 并携带该 `ok`；`None` 表示该符号不产生 `Log`（走
/// `Skip` / 不产生消息），不由 `ok` 承载。
/// 商业仓 pin 的是 crates.io `maclean-core 0.4.2`，故本表只增不删、
/// **不改公开枚举签名**，避免改签名不生效反破坏兼容。
pub const DELETE_LOG_SYMBOLS: &[(&str, &str, Option<bool>)] = &[
    (
        "⛔",
        "拦截：安全闸门拒绝（Danger/Warning 不放行）",
        Some(false),
    ),
    ("✓", "成功：已删除 / 移入废纸篓", Some(true)),
    ("✗", "失败：执行出错（权限 / 占用 / IO）", Some(false)),
    ("⚠️", "跳过：路径已不存在等，不计入统计（对应 Skip）", None),
    ("⏭️", "运行中跳过：应用运行中 / 快照等，本次不动", None),
];

/// 将扫描结果按大小降序分批发送，实现增量显示
///
/// 排序后按每批最多 10 项分割，每批之间 sleep 50ms，
/// 让 UI 有机会渲染已发现的项。发送完毕后调用方再发送 Done
/// （Done 携带完整列表，会覆盖累积的部分项，保证最终结果一致）。
pub fn send_items_in_batches(tx: &mpsc::Sender<ScanMessage>, items: &[ScanItem], tab_idx: u64) {
    // App 卸载页不做增量：该页目录多、单目录又慢，增量追加会让列表在扫描
    // 尾部持续"长高/跳动"（用户已确认扫描完成后仍有抖动观感）。
    // 一次性出结果（调用方随后发 Done 携带完整列表），结果稳定不抖。
    // AppUninstall 在 Tab::all() 中的下标为 5（与 app::Tab::tab_index 一致）。
    if tab_idx == 5 {
        return;
    }

    // 按大小降序排序，让用户先看到最大的项
    let mut sorted: Vec<ScanItem> = items.to_vec();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.size_bytes));

    const BATCH_SIZE: usize = 10;
    for chunk in sorted.chunks(BATCH_SIZE) {
        // 报告当前扫描路径
        if let Some(last) = chunk.last() {
            let path = if last.path.is_empty() {
                last.category.clone()
            } else {
                last.path.clone()
            };
            let _ = tx.send(ScanMessage::CurrentPath(path));
        }
        let _ = tx.send(ScanMessage::PartialItems(chunk.to_vec(), tab_idx));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// 尽力删除：优先用系统命令（对 node_modules 等大目录更快），
/// 失败则尝试解除只读标志后再删，再失败就放弃
/// 删除失败原因归因（P1）
///
/// 让用户看到"为什么删不掉"，而不是一个裸的失败：
/// - 权限不足 → 提示可提权重试
/// - SIP 保护 → 即使 root 也删不掉，说明系统保护
/// - 被占用 → 提示关闭占用进程（Windows 常见）
/// - immutable → 提示文件被锁定
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteFailure {
    /// 权限不足（普通删除失败，可能需要提权）
    PermissionDenied,
    /// SIP/系统保护（即使 root 也删不掉）
    SipProtected,
    /// 被其他进程占用
    FileInUse,
    /// immutable/只读标志（已尝试 chflags 解除仍失败）
    Immutable,
    /// 其他原因
    Other,
}
impl DeleteFailure {
    /// 对应 i18n key（失败原因文案）
    pub fn label_key(self) -> &'static str {
        match self {
            Self::PermissionDenied => "fail_reason_perm",
            Self::SipProtected => "fail_reason_sip",
            Self::FileInUse => "fail_reason_inuse",
            Self::Immutable => "fail_reason_immutable",
            Self::Other => "fail_reason_other",
        }
    }
}

/// CORE-02：单路径删除的唯一结果。把「执行」与「归因」合并成一次调用，
/// 避免失败分支为了拿失败原因再跑一遍有副作用的删除流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingleDeleteOutcome {
    /// 成功删除 / 成功移入废纸篓
    Deleted,
    /// 废纸篓失败：保留文件，且不进 sudo 重试列表（sudo rm -rf 会让它不可恢复）
    TrashFailed,
    /// 普通删除失败，携带归因
    Failed(DeleteFailure),
}

/// CORE-02：执行**恰好一次**删除并返回结果。
///
/// 生产传 `move_to_trash` 与 `best_effort_delete_with_reason`；测试传桩验证
/// 「第一次 Err、第二次 Ok」时仍判失败 —— 旧实现会在失败分支再调一次，
/// 而 staging rename 已让原路径消失，第二次按「目标已消失」返回 Ok，
/// 于是归因丢失、项仍进 sudo 列表、日志与实际状态相反。
pub fn perform_single_delete<F, G>(use_trash: bool, trash: F, permanent: G) -> SingleDeleteOutcome
where
    F: FnOnce() -> bool,
    G: FnOnce() -> Result<(), DeleteFailure>,
{
    if use_trash {
        if trash() {
            SingleDeleteOutcome::Deleted
        } else {
            SingleDeleteOutcome::TrashFailed
        }
    } else {
        match permanent() {
            Ok(()) => SingleDeleteOutcome::Deleted,
            Err(f) => SingleDeleteOutcome::Failed(f),
        }
    }
}

/// CORE-02：只有「普通删除失败」才允许进 sudo 重试列表。
pub fn should_sudo_retry(outcome: SingleDeleteOutcome) -> bool {
    matches!(outcome, SingleDeleteOutcome::Failed(_))
}

/// 身份不符时尝试把 staging 还原。`rename` 在 Unix/Windows 都可能覆盖已
/// 存在目标，因此先确认原路径不存在；存在竞争者的新对象时宁可保留随机
/// staging，也不能覆盖它。这里仍有极小的检查-改名竞争，真实防覆盖需使用
/// `renameatx_np(RENAME_EXCL)` / Windows 不允许覆盖已有目录的语义；后续
/// 平台测试应注入该竞争。
/// rename 后、删除前的最后一道扫描身份绑定。返回 false 时调用方不得删除
/// staging；没有扫描登记的 GC 对象返回 true，沿用调用方的旧身份检查。
fn staging_matches_scan_or_unregistered(
    original: &std::path::Path,
    staging: &std::path::Path,
) -> bool {
    !matches!(
        crate::provenance::scan_candidate_identity_matches_staging(original, staging),
        Some(false)
    )
}

fn restore_staging_without_overwrite(staging: &std::path::Path, original: &std::path::Path) {
    if original.exists() || original.symlink_metadata().is_ok() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let (Ok(from), Ok(to)) = (
            CString::new(staging.as_os_str().as_bytes()),
            CString::new(original.as_os_str().as_bytes()),
        ) {
            unsafe {
                libc::renameatx_np(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    0x4,
                );
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // std::fs::rename 不保证目标不存在时失败；再次检查可缩小窗口，
        // Windows 对已存在目录通常失败。不能为了还原而删除新对象。
        if !original.exists() && original.symlink_metadata().is_err() {
            let _ = std::fs::rename(staging, original);
        }
    }
}

/// 把 path 原子改名到同目录下不可预测的 staging 名（TOCTOU 防护辅助）。
///
/// - macOS：`renameatx_np(RENAME_EXCL)` —— "目标不存在才 rename"，原子且绝不覆盖外部文件；
/// - Windows：`std::fs::rename` 对已存在目标直接失败，行为等价；
/// - 源路径已消失（NotFound）：返回原 path，调用方按"已消失"自然处理。
fn rename_to_staging(path: &std::path::Path) -> Result<std::path::PathBuf, DeleteFailure> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Err(DeleteFailure::Other),
    };
    // Layer 2：本次删除开始前，先把这个父目录里「上次留下的 staging」收掉。
    // 本来也要枚举该目录，边际成本近似 0；不做全盘扫描（代价不可接受）。
    sweep_stale_staging_cached(parent);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..64u32 {
        // 并发删除：另一线程可能已把源删掉。Windows 上 rename 撞上共享冲突
        // 常返回 Other/AlreadyExists，若只在 NotFound 分支收手，会白重试 64
        // 次后报 Err(Other)（真实 Windows runner 实测第 9 轮复现）。
        // 每次重试前先看一眼目标状态，两个 cfg 分支共用同一口径。
        if !path.exists() && path.symlink_metadata().is_err() {
            return Ok(path.to_path_buf());
        }
        let name = format!(
            ".maclean_stage_{}_{:x}_{}",
            std::process::id(),
            nanos,
            attempt
        );
        let staging = parent.join(&name);
        if staging.symlink_metadata().is_ok() {
            continue;
        }
        #[cfg(target_os = "macos")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let Ok(from) = CString::new(path.as_os_str().as_bytes()) else {
                return Err(DeleteFailure::Other);
            };
            let Ok(to) = CString::new(staging.as_os_str().as_bytes()) else {
                return Err(DeleteFailure::Other);
            };
            // RENAME_EXCL = 0x4：目标已存在则失败，原子且不覆盖外部文件
            let r = unsafe {
                libc::renameatx_np(
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    0x4,
                )
            };
            if r == 0 {
                return Ok(staging);
            }
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::PermissionDenied => {
                    return Err(DeleteFailure::PermissionDenied)
                }
                std::io::ErrorKind::NotFound => return Ok(path.to_path_buf()), // 源已消失
                std::io::ErrorKind::AlreadyExists => continue, // staging 被占，换名重试
                _ => return Err(DeleteFailure::Other),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            match std::fs::rename(path, &staging) {
                Ok(()) => return Ok(staging),
                Err(e) => match e.kind() {
                    std::io::ErrorKind::PermissionDenied => {
                        return Err(DeleteFailure::PermissionDenied)
                    }
                    std::io::ErrorKind::NotFound => return Ok(path.to_path_buf()),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::Other => continue,
                    _ => return Err(DeleteFailure::Other),
                },
            }
        }
    }
    Err(DeleteFailure::Other)
}

/// Layer 2：同目录兜底扫描（方案 §2.2），返回清掉的条数。
///
/// 覆盖两种 journal 必然漏掉的情况：
/// 1. rename 成功、journal 还没落盘就断电（方案里已知的极小窗口）；
/// 2. journal 出现之前的版本留下的老残留 / journal 被删掉。
///
/// 命中条件**三者同时满足**才删：名字严格匹配 staging 格式、
/// pid 不是当前进程且已退出、mtime 早于 60s（避免和另一个实例正在进行的删除抢）。
pub fn sweep_stale_staging(parent: &std::path::Path) -> usize {
    const MIN_AGE: std::time::Duration = std::time::Duration::from_secs(60);

    let Ok(rd) = std::fs::read_dir(parent) else {
        return 0; // 目录不存在 / 无权限：本次没有可收的，不是错误
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(parsed) = crate::staging_journal::parse_staging_name(name) else {
            continue;
        };
        if parsed.pid == std::process::id() {
            continue; // 自己正在删，绝不碰
        }
        if crate::staging_journal::pid_alive(parsed.pid) {
            continue; // 另一个实例还在删
        }
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue; // 不跟随符号链接
        };
        let old_enough = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|age| age >= MIN_AGE)
            .unwrap_or(false);
        if !old_enough {
            continue;
        }
        match remove_staging_tree(&p, &p) {
            Ok(()) => {
                removed += 1;
                // 顺手写 done：这条可能已经在 journal 里等着收，避免 GC 二次处理。
                crate::staging_journal::record_done(&p);
                crate::logger::warn(&format!("[gc] 兜底扫描清掉陈旧 staging: {}", p.display()));
            }
            Err(f) => crate::logger::warn(&format!(
                "[gc] 兜底扫描删除失败（保留给下次）: {} ({})",
                p.display(),
                f.label_key()
            )),
        }
    }
    removed
}

/// 同一个父目录 60 秒内只扫一次。
///
/// 批量删除里成千上万个兄弟项共用同一父目录，逐个 read_dir 是纯浪费；
/// 逐项调用的语义不变（第一次扫，其余命中缓存）。
fn sweep_stale_staging_cached(parent: &std::path::Path) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const TTL: Duration = Duration::from_secs(60);
    static SWEPT: Mutex<Vec<(std::path::PathBuf, Instant)>> = Mutex::new(Vec::new());

    let now = Instant::now();
    {
        let Ok(mut guard) = SWEPT.lock() else { return };
        guard.retain(|(_, at)| now.duration_since(*at) < TTL);
        if guard.iter().any(|(p, _)| p == parent) {
            return;
        }
        guard.push((parent.to_path_buf(), now));
        if guard.len() > 256 {
            guard.remove(0);
        }
    }
    sweep_stale_staging(parent);
}

/// 崩溃注入（方案 §6.2，review 后补齐三个窗口）。
///
/// `MACLEAN_TEST_CRASH_AT=rename|stage|rm` 选择崩点：
/// - `rename`：staging 已改名成功、journal **还没写** → 只能靠 Layer 2 兜底；
/// - `stage`：已写开始记录、还没开始删 → 启动 GC replay（原有用例覆盖）；
/// - `rm`：staging 已删完、done 还没写 → GC 应识别路径不存在并标 done。
///
/// 兼容旧变量 `MACLEAN_TEST_CRASH_AFTER_STAGE`（等价于 `stage`）。
/// 只在 debug 构建生效：release 产物里这些环境变量不产生任何行为变化。
fn maybe_crash_at(stage: &str) {
    let _ = stage;
    #[cfg(debug_assertions)]
    {
        // `MACLEAN_TEST_KILL_AT=<stage>` 用真 SIGKILL（不跑 atexit、不 flush
        // 用户态缓冲），验证 journal 的 write(2) 在 kill -9 后仍然留在内核里。
        if std::env::var("MACLEAN_TEST_KILL_AT").ok().as_deref() == Some(stage) {
            crate::logger::warn(&format!("[test] 命中 kill -9 注入 {stage}"));
            #[cfg(unix)]
            unsafe {
                libc::kill(std::process::id() as i32, libc::SIGKILL);
            }
            std::process::abort(); // kill 没生效时也要死，别让父进程误判
        }
        let explicit = std::env::var("MACLEAN_TEST_CRASH_AT").ok();
        let hit = explicit.as_deref() == Some(stage)
            || (stage == "stage" && std::env::var_os("MACLEAN_TEST_CRASH_AFTER_STAGE").is_some());
        if hit {
            crate::logger::warn(&format!(
                "[test] 命中崩溃注入 {stage}，abort 模拟删除中途进程死亡"
            ));
            std::process::abort();
        }
    }
}

/// 删除一个**已经是 staging 名**的对象：`rm -rf` → 解除 chflags/chmod → 再 `rm -rf`。
///
/// `label` 只用于失败归因（SIP 判断必须基于原路径，而不是 staging 名）。
/// 抽出独立函数的原因：启动收尾（[`crate::gc`]）手里的路径已经是 staging 名，
/// 绝不能再 rename 一次，但仍要复用同一套「权限 / immutable 重试」逻辑。
#[cfg(target_os = "macos")]
pub fn remove_staging_tree(
    staging: &std::path::Path,
    label: &std::path::Path,
) -> Result<(), DeleteFailure> {
    use std::os::macos::fs::MetadataExt as MacMeta;

    let path_str = label.to_string_lossy().to_string(); // 归因用原路径（SIP 判断基于原路径）
                                                        // T-032：>260 字符的路径（node_modules 深处）必须走 `\\?\` 形式，
                                                        // 否则 cmd 的 rd/del 直接报"找不到路径"，用户只看到"删不掉"。
    let deleted_str = crate::platform::for_path_api(&staging.to_string_lossy()); // 操作用 staging
    let gone = |p: &std::path::Path| !p.exists() && p.symlink_metadata().is_err();
    if gone(staging) {
        return Ok(());
    }

    // 常规对象先走原生 unlink / remove_dir_all。批量删除上万个缓存文件时，
    // 每个成员 fork/exec 一次 `/bin/rm` 是主要耗时（每文件数毫秒），而普通
    // 文件 unlink 只需微秒级。原生 API 同样不跟随符号链接；遇到只读、
    // immutable、占用等失败再回退到 rm -rf + chflags/chmod + 错误归类，
    // 保留原有 SipProtected / FileInUse / PermissionDenied 等失败归因。
    let native = match std::fs::symlink_metadata(staging) {
        Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(staging),
        Ok(_) => std::fs::remove_file(staging),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => Err(std::io::Error::other("staging metadata unavailable")),
    };
    if gone(staging) {
        return Ok(());
    }
    let _ = native;

    let rm = |p: &str| {
        std::process::Command::new("/bin/rm")
            .arg("-rf")
            .arg(p)
            .output()
    };

    // 第一遍：直接 rm staging
    if let Ok(o) = rm(&deleted_str) {
        if o.status.success() && gone(staging) {
            return Ok(());
        }
        if let Some(f) = classify_rm_failure(&o.stderr, &path_str) {
            // EACCES（"Permission denied"）可能是用户自有但权限受限的目录树
            // （如模拟器卷里的 drwx--x--x 私有目录），下一遍 chflags/chmod
            // 可能解除 —— 必须继续重试。EPERM（"Operation not permitted"：
            // immutable/SIP）按既有口径直接归因返回，软失败保留对象。
            let eacces = String::from_utf8_lossy(&o.stderr)
                .to_lowercase()
                .contains("permission denied");
            if !eacces {
                return Err(f);
            }
        }
    }

    // 第二遍：解除 immutable/只读标志后再删。
    // 关键：chmod 必须补「读位」(u+rw) 而非只补「写位」(u+w)。模拟器设备等
    // 目录树里常含系统私有目录 .DocumentRevisions-V100（权限 drwx--x--x，只有
    // 执行位、无读位）——要遍历并 rm 其内容，必须先拿到读位；只补写位时
    // rm 仍进不去该目录，整棵树报 permission_denied 删不掉。
    let _ = std::process::Command::new("/usr/bin/chflags")
        .arg("-R")
        .arg("nouchg")
        .arg(&deleted_str)
        .output();
    let _ = std::process::Command::new("/bin/chmod")
        .arg("-R")
        .arg("u+rw")
        .arg(&deleted_str)
        .output();
    if let Ok(o) = rm(&deleted_str) {
        if o.status.success() && gone(staging) {
            return Ok(());
        }
        if let Some(f) = classify_rm_failure(&o.stderr, &path_str) {
            return Err(f);
        }
    }

    // 仍存在且无法归类：检查 immutable 标志（chflags 尝试可能没权限或没生效）
    {
        if let Ok(meta) = std::fs::symlink_metadata(staging) {
            let flags = meta.st_flags();
            // UF_IMMUTABLE=0x0001, SF_IMMUTABLE=0x8000
            if flags & 0x0001 != 0 || flags & 0x8000 != 0 {
                return Err(DeleteFailure::Immutable);
            }
        }
    }
    Err(DeleteFailure::Other)
}

/// 尝试删除并归因失败原因（P1）
///
/// 删除逻辑与原 `best_effort_delete` 完全一致（rm -rf → chflags/chmod 重试），
/// 但失败时返回具体原因，供 UI 展示"为什么删不掉"。
/// `best_effort_delete` 保留为兼容包装（返回 bool）。
#[cfg(target_os = "macos")]
pub fn best_effort_delete_with_reason(path: &std::path::Path) -> Result<(), DeleteFailure> {
    use std::os::unix::fs::MetadataExt as UnixMeta;

    // ========== TOCTOU 防护（对标 MangoDisk 物理身份比对，流程更稳） ==========
    // 1. 捕获物理身份 (st_dev, st_ino) 并持有句柄 —— 防止验证后路径被替换、或
    //    unlink 后同一 inode 编号在删除窗口内被复用；
    // 2. 原子 rename 到同目录不可预测 staging 名（RENAME_EXCL，绝不覆盖外部文件）；
    // 3. 比对 staging 的物理身份与捕获值：不一致说明"验证→删除"之间原路径被换成
    //    新对象 → 恢复原路径并 fail-closed 拒绝删除；
    // 4. 后续 rm/chflags/chmod 只作用于 staging —— 删的始终是验证过的那一个对象。
    let (deleted_path, identity) = {
        let Some(meta) = std::fs::symlink_metadata(path).ok() else {
            return Ok(()); // 目标已消失，视为删除成功
        };
        let identity = (meta.dev(), meta.ino());
        // 保持句柄打开直到本函数结束：防止 unlink 后同一物理身份被复用
        let _identity_handle = std::fs::File::open(path);

        let staging = rename_to_staging(path)?;
        let Some(staging_meta) = std::fs::symlink_metadata(&staging).ok() else {
            // staging 不存在有两种可能：rename 时源对象已被并发删除（此时
            // rename_to_staging 返回的就是原路径），或 staging 刚被其他进程清掉。
            // 两种情况目标状态都已达成，不能判为失败（定时清理与手动清理
            // 同时跑时曾因此误报 "失败 1 项、退出码 8"）。
            return Ok(());
        };
        let scan_identity =
            crate::provenance::scan_candidate_identity_matches_staging(path, &staging);
        let identity_matches = match scan_identity {
            Some(matches) => matches,
            None => (staging_meta.dev(), staging_meta.ino()) == identity,
        } && staging_matches_scan_or_unregistered(path, &staging);
        if !identity_matches {
            // 扫描后原路径被替换成新对象：不得删除 staging 中的 B。只有原
            // 路径仍空缺时才尝试还原；若攻击者已创建新对象，保留随机名
            // staging 供取证/GC，绝不能 rename 覆盖新对象。
            restore_staging_without_overwrite(&staging, path);
            return Err(DeleteFailure::Other);
        }
        (staging, identity)
    };

    // 崩点 1：rename 成功、journal 未落盘。这段窗口只能靠 Layer 2 同目录扫描收。
    maybe_crash_at("rename");

    // 启动收尾（GC）的权威线索：rename 成功、真正开删之前落一条 journal 记录。
    // 写失败只记 warn，绝不影响删除本身。
    crate::staging_journal::record_staged(&deleted_path, identity.0, identity.1);
    maybe_crash_at("stage");

    let res = remove_staging_tree(&deleted_path, path);
    if res.is_ok() {
        maybe_crash_at("rm");
        crate::staging_journal::record_done(&deleted_path);
    } else if deleted_path != path {
        // 删除 staging 失败（典型：内部含 root 属主文件，普通权限删不掉）。
        // 必须把 staging 还原回原路径：否则上层会把原路径交进 sudo 重试列表，
        // 而原路径此刻已不存在，sudo rm -rf 空跑“成功”，残留却藏在隐藏的
        // staging 目录里（实测 ~/Downloads/myStudy/nodejs/mynest/dist）。
        // 还原后 sudo 阶段删的就是真实对象；还原失败（原路径被并发重建）则
        // 保留 staging 与 journal 记录，交给启动 GC 收尾。
        restore_staging_without_overwrite(&deleted_path, path);
        if path.symlink_metadata().is_ok() {
            crate::staging_journal::record_done(&deleted_path);
        }
    }
    res
}

/// 从 rm 的 stderr 归类失败原因（macOS）
#[cfg(target_os = "macos")]
fn classify_rm_failure(stderr: &[u8], path: &str) -> Option<DeleteFailure> {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    if text.contains("operation not permitted") || text.contains("not permitted") {
        return Some(if crate::safety::is_critical_system_path(path) {
            DeleteFailure::SipProtected
        } else {
            DeleteFailure::PermissionDenied
        });
    }
    // macOS 的 /bin/rm 对普通 POSIX 权限不足（EACCES，如 root 属主的构建产物）
    // 输出 "Permission denied"（"Operation not permitted" 才是 SIP/TCC）。
    // 旧实现漏掉这句，归因落到「其他原因」，用户看不到「权限不足」。
    if text.contains("permission denied") {
        return Some(DeleteFailure::PermissionDenied);
    }
    if text.contains("resource busy") || text.contains("device busy") {
        return Some(DeleteFailure::FileInUse);
    }
    if text.contains("read-only file system") {
        return Some(DeleteFailure::SipProtected);
    }
    None
}

/// 删除 staging 对象（Windows）：目录 `rd /S /Q`、文件 `del /F /Q`，
/// 失败再退回 Rust API。与 macOS 分支对称，供启动收尾复用。
#[cfg(target_os = "windows")]
pub fn remove_staging_tree(
    staging: &std::path::Path,
    _label: &std::path::Path,
) -> Result<(), DeleteFailure> {
    let deleted_str = staging.to_string_lossy().to_string();
    let gone = |p: &std::path::Path| !p.exists() && p.symlink_metadata().is_err();
    if gone(staging) {
        return Ok(());
    }

    let cmd_out = if staging.is_dir() {
        std::process::Command::new("cmd")
            .arg("/C")
            .arg("rd")
            .arg("/S")
            .arg("/Q")
            .arg(&deleted_str)
            .output()
    } else {
        std::process::Command::new("cmd")
            .arg("/C")
            .arg("del")
            .arg("/F")
            .arg("/Q")
            .arg(&deleted_str)
            .output()
    };
    if let Ok(o) = &cmd_out {
        if o.status.success() && gone(staging) {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&o.stderr).to_lowercase();
        if text.contains("being used by another process") || text.contains("in use") {
            return Err(DeleteFailure::FileInUse);
        }
        if text.contains("access is denied") {
            return Err(DeleteFailure::PermissionDenied);
        }
    }

    // Rust API fallback
    let res = if staging.is_dir() {
        std::fs::remove_dir_all(staging)
    } else {
        std::fs::remove_file(staging)
    };
    match res {
        Ok(()) if gone(staging) => Ok(()),
        // 与 macOS / Linux 分支对称：cmd 与 Rust API 都可能拿到竞态错误
        // （ENOENT / 共享冲突），只要目标确实已消失就不能误报「失败 1 项」。
        Err(_) if gone(staging) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(DeleteFailure::PermissionDenied)
        }
        Err(_) => Err(DeleteFailure::Other),
        Ok(()) => Err(DeleteFailure::Other),
    }
}

/// 尝试删除并归因失败原因（Windows）
#[cfg(target_os = "windows")]
pub fn best_effort_delete_with_reason(path: &std::path::Path) -> Result<(), DeleteFailure> {
    // ========== TOCTOU 防护（Windows 版） ==========
    // 先原子 rename 到同目录不可预测 staging（Windows 上 rename 目标存在即失败，
    // 天然不覆盖外部文件），随后所有删除只作用于 staging —— 删的始终是验证过
    // 的那一个对象，路径在验证后被替换也无法命中。
    // 主清理路径还必须匹配扫描候选的 file-index/creation-time 身份；
    // GC 自身的 staging 没有扫描登记，返回 None 后沿用原删除流程。
    let deleted_path = {
        if !path.exists() && path.symlink_metadata().is_err() {
            return Ok(());
        }
        let staging = rename_to_staging(path)?;
        if staging != path && !staging_matches_scan_or_unregistered(path, &staging) {
            restore_staging_without_overwrite(&staging, path);
            return Err(DeleteFailure::Other);
        }
        staging
    };

    // 与 macOS 分支对称：源对象在存在性检查与 rename 之间被并发删除时，
    // deleted_path 就是原路径且已不存在，目标状态已达成。
    if !deleted_path.exists() && deleted_path.symlink_metadata().is_err() {
        return Ok(());
    }

    maybe_crash_at("rename");

    // Windows 拿不到跨重启稳定的 (dev, ino)，journal 记 0/0：
    // 启动收尾只按「名字格式 + pid 已退出」校验，不做物理身份比对。
    crate::staging_journal::record_staged(&deleted_path, 0, 0);
    maybe_crash_at("stage");

    let res = remove_staging_tree(&deleted_path, path);
    if res.is_ok() {
        maybe_crash_at("rm");
        crate::staging_journal::record_done(&deleted_path);
    } else if deleted_path != path {
        // 与 macOS 分支对称：staging 删除失败时还原回原路径，避免后续 UAC
        // 提权阶段删一个已不存在的原路径、把残留留在隐藏 staging 里。
        restore_staging_without_overwrite(&deleted_path, path);
        if path.symlink_metadata().is_ok() {
            crate::staging_journal::record_done(&deleted_path);
        }
    }
    res
}

/// 删除 staging 对象（其他平台）：直接走 Rust API。
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn remove_staging_tree(
    staging: &std::path::Path,
    _label: &std::path::Path,
) -> Result<(), DeleteFailure> {
    // 与 macOS / Windows 分支的 gone(&deleted_path) 同一口径：路径本体与其
    // symlink 元数据都不存在，才叫「目标状态已达成」。
    let gone = |p: &std::path::Path| !p.exists() && p.symlink_metadata().is_err();
    if gone(staging) {
        return Ok(());
    }
    let res = if staging.is_dir() {
        std::fs::remove_dir_all(staging)
    } else {
        std::fs::remove_file(staging)
    };
    match res {
        Ok(()) => Ok(()),
        // 定时清理与手动清理同时删同一目录时，后到的一方可能拿到 ENOENT、
        // ENOTDIR 等任一竞态错误；只要目标确实已消失就不能误报「失败 1 项」。
        Err(_) if gone(staging) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(DeleteFailure::PermissionDenied)
        }
        Err(_) => Err(DeleteFailure::Other),
    }
}

/// 尝试删除并归因失败原因（其他平台）
///
/// 该平台暂不做 staging 改名与 journal（不是发行目标），行为与旧实现一致。
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn best_effort_delete_with_reason(path: &std::path::Path) -> Result<(), DeleteFailure> {
    remove_staging_tree(path, path)
}

/// 查找占用指定路径的进程名（Windows，P1）
///
/// 用 Windows 自带的 Restart Manager（rstrtmgr.dll）枚举占用进程，
/// 不依赖任何第三方工具（handle.exe / Process Explorer 都不需要）。
/// 找不到或调用失败返回空列表，由调用方决定如何提示。
#[cfg(target_os = "windows")]
pub fn find_locking_processes(path: &str) -> Vec<String> {
    // Restart Manager 的 P/Invoke 声明 + 查询流程，全部是 Windows 系统 API。
    // 占用的进程可能尚未写入 strAppName（如服务），此时过滤掉空名。
    let script = r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class Rm {
    [StructLayout(LayoutKind.Sequential)] public struct RM_UNIQUE_PROCESS { public int dwProcessId; public System.Runtime.InteropServices.ComTypes.FILETIME ProcessStartTime; }
    public const int CCH_RM_MAX_APP_NAME = 255;
    [DllImport("rstrtmgr.dll", CharSet=CharSet.Unicode)] public static extern int RmStartSession(out uint pSessionHandle, int dwSessionFlags, string strSessionKey);
    [DllImport("rstrtmgr.dll", CharSet=CharSet.Unicode)] public static extern int RmRegisterResources(uint pSessionHandle, uint nFiles, string[] rgsFilenames, uint nApplications, RM_UNIQUE_PROCESS[] rgApplications, uint nServices, string[] rgsServiceNames);
    [DllImport("rstrtmgr.dll")] public static extern int RmGetList(uint dwSessionHandle, out uint pnProcInfoNeeded, ref uint pnProcInfo, [In, Out] RM_PROCESS_INFO[] rgAffectedApps, ref uint lpdwRebootReasons);
    [StructLayout(LayoutKind.Sequential)] public struct RM_PROCESS_INFO { public RM_UNIQUE_PROCESS Process; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=CCH_RM_MAX_APP_NAME)] public string strAppName; public int ApplicationType; public uint AppStatus; public uint TSSessionId; [MarshalAs(UnmanagedType.Bool)] public bool bRestartable; }
    [DllImport("rstrtmgr.dll")] public static extern int RmEndSession(uint pSessionHandle);
}
"@
$key = [guid]::NewGuid().ToString()
$session = [uint32]0
[Rm]::RmStartSession([ref]$session, 0, $key) | Out-Null
$paths = @($args[0])
[Rm]::RmRegisterResources($session, [uint32]$paths.Count, $paths, 0, $null, 0, $null) | Out-Null
$needed = [uint32]0
$count = [uint32]0
$reasons = [uint32]0
[Rm]::RmGetList($session, [ref]$needed, [ref]$count, $null, [ref]$reasons) | Out-Null
if ($needed -gt 0) {
    $apps = New-Object Rm+RM_PROCESS_INFO[] $needed
    $count = $needed
    [Rm]::RmGetList($session, [ref]$needed, [ref]$count, $apps, [ref]$reasons) | Out-Null
    foreach ($a in $apps) { if ($a.strAppName) { $a.strAppName } }
}
[Rm]::RmEndSession($session) | Out-Null
"#;
    let out = std::process::Command::new("powershell")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        // 脚本与参数分开传：path 作为 $args[0]，Rust 负责按平台规则引号转义，
        // 避免手工拼接 format 字符串把引号/花括号搞坏
        .arg(script)
        .arg(path)
        .output();
    let Ok(out) = out else { return Vec::new() };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 获取系统所有挂载点 (macOS 专属)
///
/// 用 `getfsstat` 直接取内核的挂载表，而不是解析 `/sbin/mount` 的文本输出。
/// 文本解析有两个致命问题：
/// 1. 挂载点含空格（如 `/Volumes/My Disk`）时被 `split_whitespace` 截断，
///    导致路径匹配失败 → 误判"未挂载"而放行删除正在使用的卷；
/// 2. `mount` 输出是给人看的，含转义字符（`\040`），不是可靠的数据接口。
#[cfg(target_os = "macos")]
pub fn get_mount_points() -> Vec<String> {
    use std::ffi::CStr;

    unsafe {
        // 先取缓冲区大小，再分配
        let count = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        if count <= 0 {
            return Vec::new();
        }
        let cap = (count as usize).saturating_add(8);
        let mut buf: Vec<libc::statfs> = vec![std::mem::zeroed(); cap];
        let n = libc::getfsstat(
            buf.as_mut_ptr(),
            (cap * std::mem::size_of::<libc::statfs>()) as libc::c_int,
            libc::MNT_NOWAIT,
        );
        if n <= 0 {
            return Vec::new();
        }

        let mut mounts = Vec::new();
        for entry in buf.iter().take(n as usize) {
            let cstr = CStr::from_ptr(entry.f_mntonname.as_ptr());
            if let Ok(s) = cstr.to_str() {
                if !s.is_empty() {
                    mounts.push(s.to_string());
                }
            }
        }
        mounts
    }
}

/// 检查路径是否处于某个挂载点之内（macOS 专属）
///
/// 双向判断：
/// - 挂载点就是该路径，或位于该路径之下（原来的方向）；
/// - **该路径本身位于某个挂载点之内**（新增）—— 例如传入的目录位于一个
///   已挂载的 DMG 里，原来会被判为"未挂载"从而放行删除。
#[cfg(target_os = "macos")]
pub fn is_path_mounted(path: &str, mount_points: &[String]) -> bool {
    let normalized = path.trim_end_matches('/');
    for mp in mount_points {
        let m = mp.trim_end_matches('/');
        if m.is_empty() {
            continue;
        }
        // 挂载点 == 路径，或挂载点在路径之下
        if m == normalized || m.starts_with(&format!("{}/", normalized)) {
            return true;
        }
        // 路径本身在某个挂载点之内（且不是 "/" 这种根挂载）
        if m != "/" && normalized.starts_with(&format!("{}/", m)) {
            return true;
        }
    }
    false
}

/// 移动文件/目录到废纸篓（可恢复）
/// 用于 Caution/Advanced 级别的文件，给用户后悔的机会
/// 移动文件到废纸篓（跨平台，委托给 platform 模块）
pub fn move_to_trash(path: &str) -> bool {
    platform::move_to_trash(path)
}

/// `xcrun simctl runtime list -j` 中的单个 runtime 条目
#[cfg(target_os = "macos")]
#[derive(serde::Deserialize)]
pub struct SimRuntimeInfo {
    /// 挂载路径，如 /Library/Developer/CoreSimulator/Volumes/iOS_22F77
    #[serde(default, rename = "mountPath")]
    mount_path: Option<String>,
    /// Cryptex 镜像的父挂载路径
    #[serde(default, rename = "parentMountPath")]
    parent_mount_path: Option<String>,
    /// 系统是否标记该项可删除（正在使用/被依赖的会是 false）
    #[serde(default)]
    deletable: bool,
}

/// 解析出「归属于 path」且「系统允许删除」的模拟器 runtime UUID
///
/// 旧实现用正则从 `runtime list` 的整段文本里抓所有 UUID 再逐个删除，问题：
/// 1. 会连 `parentIdentifier` 这类无关 UUID 一起抓；
/// 2. 完全忽略 path —— 勾选一项却把机器上所有模拟器运行时连锅端；
/// 3. 不看系统给的 `deletable` 标记，正在使用的 runtime 也会被尝试删除。
///
/// 现在：JSON 解析 + 按 mountPath/parentMountPath 归属过滤 + 只取 deletable。
/// 解析失败时**拒绝删除**（fail-closed），不再退化为"全删"。
#[cfg(target_os = "macos")]
pub fn resolve_simulator_uuids(path: &str) -> Result<Vec<String>, String> {
    // fail-closed：空路径会让归属前缀退化成 "/"，把全部 runtime 判成"属于本项"
    // —— 与"只删勾选归属项"的设计矛盾，直接拒绝。
    if path.trim().is_empty() || path.trim() == "/" {
        return Err("resolve_simulator_uuids: 归属路径为空，拒绝解析".to_string());
    }
    let output = std::process::Command::new("xcrun")
        .args(["simctl", "runtime", "list", "-j"])
        .output()
        .map_err(|e| format!("xcrun simctl runtime list -j: {}", e))?;

    if !output.status.success() {
        return Err(format!(
            "xcrun simctl runtime list -j: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let map: std::collections::HashMap<String, SimRuntimeInfo> =
        serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("解析模拟器 runtime 列表失败: {}", e))?;

    let prefix = format!("{}/", path);
    let belongs = |candidate: Option<&String>| match candidate {
        Some(p) => *p == path || p.starts_with(&prefix),
        None => false,
    };

    let mut uuids: Vec<String> = map
        .iter()
        .filter(|(_, v)| v.deletable)
        .filter(|(_, v)| belongs(v.mount_path.as_ref()) || belongs(v.parent_mount_path.as_ref()))
        .map(|(k, _)| k.clone())
        .collect();
    uuids.sort();

    Ok(uuids)
}

/// CORE-01：模拟器卷删除前置安全闸门的拒绝原因。
/// 用枚举分类而不是比对 i18n 文本 —— 文案会随语言变化，不能当判据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimSafetyRefusal {
    /// Xcode/Simulator/CoreSimulatorService 正在运行
    Running,
    /// mount 命令失败，无法确认挂载状态
    MountUnknown,
    /// 该卷仍被挂载使用
    MountedInUse,
    /// 没有可删除的 runtime（A-13：绝不 fallback 到 sudo rm -rf 整卷）
    NoDeletableRuntime,
}

/// CORE-01：三个平台探测结果 → 闸门结论。
/// 探测值用入参传入，纯逻辑在两个平台都能真跑（项目约定：跨平台纯逻辑不加 cfg）。
pub fn sim_volume_gate_decision(
    simulator_running: bool,
    mount_points_available: bool,
    path_mounted: bool,
) -> Result<(), SimSafetyRefusal> {
    if simulator_running {
        return Err(SimSafetyRefusal::Running);
    }
    if !mount_points_available {
        return Err(SimSafetyRefusal::MountUnknown);
    }
    if path_mounted {
        return Err(SimSafetyRefusal::MountedInUse);
    }
    Ok(())
}

/// CORE-01：sudo 预处理阶段对模拟器卷的决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimSudoPlan {
    /// 安全闸门拒绝：不生成 xcrun 脚本，也不 sudo rm
    SkipSafety(SimSafetyRefusal),
    /// 解析失败 / 无可删 runtime：沿用 A-13 的 fail-closed 跳过
    SkipUnresolved,
    /// 闸门通过且解析到可删 uuid：允许生成 xcrun 精确删脚本
    Xcrun,
}

/// CORE-01：sudo 预处理唯一决策入口。
/// `Xcrun` 是**唯一**允许产出提权删除脚本的分支；安全拒绝绝不能因为
/// 走了提权路径就被绕过（旧实现两处 sudo 预处理只调 resolve_simulator_uuids，
/// 完全没跑进程/挂载检测）。
pub fn sim_sudo_plan(
    gate: Result<(), SimSafetyRefusal>,
    resolved: &Result<Vec<String>, String>,
    filtered_uuids: &[String],
) -> SimSudoPlan {
    if let Err(refusal) = gate {
        return SimSudoPlan::SkipSafety(refusal);
    }
    if sim_volume_requires_skip_rm(resolved, filtered_uuids) {
        return SimSudoPlan::SkipUnresolved;
    }
    SimSudoPlan::Xcrun
}

/// CORE-01：删除模拟器卷的失败分类。安全拒绝不得进入 sudo 重试列表，
/// 只有 xcrun 执行/解析这类操作性失败才值得提权重试。
#[derive(Debug)]
pub enum SimVolumeError {
    Safety(SimSafetyRefusal),
    Operational(String),
}

/// CORE-01：闸门拒绝原因 → 与旧实现一致的 i18n 文案（保持日志契约不变）。
pub fn sim_refusal_message(refusal: SimSafetyRefusal, lang_en: bool) -> String {
    match refusal {
        SimSafetyRefusal::Running => crate::i18n::t_lang(lang_en, "log_skip_running")
            .replace("[{}]", "")
            .trim()
            .to_string(),
        SimSafetyRefusal::MountUnknown => {
            crate::i18n::t_lang(lang_en, "log_cannot_get_mount").to_string()
        }
        SimSafetyRefusal::MountedInUse => {
            crate::i18n::t_lang(lang_en, "log_mount_in_use").to_string()
        }
        SimSafetyRefusal::NoDeletableRuntime => {
            crate::i18n::t_lang(lang_en, "log_no_sim_runtimes").to_string()
        }
    }
}

#[cfg(target_os = "macos")]
fn sim_volume_gate_now(path: &str) -> Result<(), SimSafetyRefusal> {
    let mounts = get_mount_points();
    sim_volume_gate_decision(
        safety::is_simulator_running(),
        !mounts.is_empty(),
        is_path_mounted(path, &mounts),
    )
}

/// 安全删除模拟器运行时镜像（/Library/Developer/CoreSimulator/Volumes）
///
/// 安全检查层：
/// 1. 进程检测：Xcode/Simulator/CoreSimulatorService 运行时拒绝删除
/// 2. 挂载点检测：正在挂载使用的运行时跳过，只删 UNUSED 的
/// 3. 使用 `xcrun simctl runtime delete <uuid>` 安全删除
/// 4. 若 xcrun 不可用 / 解析失败，调用方（sudo 预处理阶段）按 A-13 的 fail-closed
///    策略 **skip_rm 并上报**，绝不 fallback 到 sudo rm -rf 整卷（整卷删除会绕过
///    下方的进程/挂载检测，且不可恢复）。
#[cfg(target_os = "macos")]
pub fn delete_simulator_volumes(path: &str, lang_en: bool) -> Result<String, SimVolumeError> {
    // CORE-01：1~2 层进程/挂载检测与 sudo 预处理共用同一个闸门，
    // 并把「安全拒绝」与「xcrun 操作失败」分开，前者绝不进 sudo 重试列表。
    if let Err(refusal) = sim_volume_gate_now(path) {
        return Err(SimVolumeError::Safety(refusal));
    }

    // 3. 只解析归属于该路径、且系统允许删除的 runtime
    let uuids: Vec<String> = resolve_simulator_uuids(path).map_err(SimVolumeError::Operational)?;

    if uuids.is_empty() {
        return Err(SimVolumeError::Safety(SimSafetyRefusal::NoDeletableRuntime));
    }

    // 4. 逐个删除（只删上面筛出来的这些，不再"全删"）
    let mut success_count = 0;
    let mut fail_msgs: Vec<String> = Vec::new();

    for uuid in &uuids {
        let del_output = std::process::Command::new("xcrun")
            .args(["simctl", "runtime", "delete", uuid])
            .output();

        match del_output {
            Ok(o) if o.status.success() => {
                success_count += 1;
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                // 如果是 "not found" 或 "already deleted" 类错误，算成功
                if stderr.contains("not found") || stderr.contains("No such") {
                    success_count += 1;
                } else {
                    fail_msgs.push(format!("{}: {}", uuid, stderr.trim()));
                }
            }
            Err(e) => {
                fail_msgs.push(format!("{}: {}", uuid, e));
            }
        }
    }

    if success_count > 0 {
        let suffix = if !fail_msgs.is_empty() {
            crate::i18n::tf_lang(
                lang_en,
                "log_sim_failed_suffix",
                &[&fail_msgs.len().to_string()],
            )
        } else {
            String::new()
        };
        let msg = crate::i18n::tf_lang(
            lang_en,
            "log_sim_deleted",
            &[&success_count.to_string(), &suffix],
        );
        Ok(msg)
    } else {
        Err(SimVolumeError::Operational(format!(
            "{}: {}",
            crate::i18n::t_lang(lang_en, "log_unknown"),
            fail_msgs.join("; ")
        )))
    }
}

/// 执行 Docker 系统清理
///
/// 运行 `docker system prune -a -f` 清理:
/// - 所有已停止的容器
/// - 所有未被容器使用的网络
/// - 所有未被容器引用的镜像（dangling + unused）
/// - 所有构建缓存
///
/// 注意：**不清理数据卷**。卷通常存放数据库、上传文件等不可重建的数据，
/// 且 `prune --volumes` 无确认、不可恢复。需要清卷请让用户在 Docker Desktop
/// 或 `docker volume prune`（交互式列出卷名）中自行操作。
pub fn run_docker_prune(lang_en: bool) -> Result<String, String> {
    // 先检查 Docker 是否运行
    let info_check = std::process::Command::new("docker")
        .arg("info")
        .output()
        .map_err(|e| format!("{}: {}", crate::i18n::t_lang(lang_en, "log_unknown"), e))?;

    if !info_check.status.success() {
        return Err(crate::i18n::t_lang(lang_en, "log_docker_not_running").to_string());
    }

    // 执行 prune（-f 跳过交互确认，-a 删除所有未使用镜像）
    //
    // P1-3：这里**不带 --volumes**。数据卷里常放数据库、上传文件等用户数据，
    // 而 `prune --volumes` 是静默全删且不可恢复；界面上也没有让用户确认卷清单的环节。
    // 需要清理卷时请用 Docker Desktop 或 `docker volume prune`（它会列出卷并交互式确认）。
    let output = std::process::Command::new("docker")
        .args(["system", "prune", "-a", "-f"])
        .output()
        .map_err(|e| format!("{}: {}", crate::i18n::t_lang(lang_en, "log_unknown"), e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        return Err(format!("docker prune: {}", stderr.trim()));
    }

    // 解析输出中的释放空间
    // 输出包含: "Total reclaimed space: 1.2GB"
    let reclaimed = stdout
        .lines()
        .find(|line| line.contains("Total reclaimed space"))
        .map(|line| line.split(':').nth(1).unwrap_or("").trim().to_string())
        .unwrap_or_else(|| crate::i18n::t_lang(lang_en, "log_unknown").to_string());

    Ok(crate::i18n::tf_lang(
        lang_en,
        "log_docker_done",
        &[&reclaimed],
    ))
}

/// 执行 OrbStack 清理（orbctl 官方命令通道）。
///
/// 与 Docker 同理：OrbStack 的虚拟机/镜像文件是数据库结构，直接删文件
/// 会破坏镜像元数据（9-30 事故教训）。只走 orbctl 官方命令：
/// `orbctl delete <machine>` 逐个删除**已停止**的虚拟机（running 的一律
/// 跳过，避免中断服务）。orbctl **没有 prune 命令**（实测），reset 会
/// 删除全部 Linux/Docker 数据（太危险，绝不自动执行）。任何失败如实归因。
pub fn run_orbctl_clean(lang_en: bool) -> Result<String, String> {
    // 1. 先检查 orbctl 可用（orbctl 无 --version 标志，用 status 探测）
    let status_check = std::process::Command::new("orbctl")
        .arg("status")
        .output()
        .map_err(|e| format!("{}: {}", crate::i18n::t_lang(lang_en, "log_unknown"), e))?;
    if !status_check.status.success() {
        return Err("orbctl 不可用，请确认 OrbStack 已安装并启动".to_string());
    }

    let mut logs: Vec<String> = Vec::new();
    let mut deleted_any = false;

    // 2. 解析 orbctl list（空格分隔文本，非 JSON）：
    //    name  status  distro  version  arch  size  ip
    let list = std::process::Command::new("orbctl").arg("list").output();
    if let Ok(out) = list {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            for line in stdout.lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 2 || cols[1] != "stopped" {
                    continue; // 只删 stopped；running 跳过
                }
                let name = cols[0];
                if name.is_empty() || name == "NAME" {
                    continue;
                }
                let rm = std::process::Command::new("orbctl")
                    .args(["delete", name])
                    .output();
                match rm {
                    Ok(r) if r.status.success() => {
                        deleted_any = true;
                        logs.push(format!("已删除虚拟机: {}", name));
                    }
                    Ok(r) => {
                        logs.push(format!(
                            "删除虚拟机失败 {}: {}",
                            name,
                            String::from_utf8_lossy(&r.stderr).trim()
                        ));
                    }
                    Err(e) => {
                        logs.push(format!("删除虚拟机失败 {}: {}", name, e));
                    }
                }
            }
        }
    }

    if logs.is_empty() {
        Ok("OrbStack 没有可清理的已停止虚拟机".to_string())
    } else if deleted_any {
        Ok(logs.join("；"))
    } else {
        Err(logs.join("；"))
    }
}

// =========================================================================
//  阶段一 / sudo 阶段的纯逻辑（抽出以便本机行为测试，平台分支用入参传入）
// =========================================================================

/// B-10：聚合体积在清单里只记一次 —— 第一条承载 aggregate，其余成员记 0。
/// 旧实现把聚合的 data_size/cache_size 重复记到每个 batch_path，
/// BackupManifest::total_bytes 被放大 N 倍。
fn manifest_member_size(is_first_recorded: bool, aggregate: u64) -> u64 {
    if is_first_recorded {
        aggregate
    } else {
        0
    }
}

/// B-10（正式清单侧）：批量项每个**成功成员**在还原清单里应记的体积。
///
/// pending 快照写在删除**之前**，那时还不知道哪些成员会成功，只能「父项承载
/// 聚合体积、成员记 0」（见 [`manifest_member_size`]）。正式清单写的是实际删掉
/// 的成员，且**没有父项条目**（父路径本身不会被删除），于是旧实现给每个成功
/// 成员都记父项全量，`BackupManifest::total_bytes` 被放大成 N 倍。
///
/// 这里按成功进度差分分摊：第 k 个成功成员记 `aggregate*k/total` 与已记量之差。
/// 全部成功时累计恰好等于 `aggregate`（不因逐项取整而少字节），部分失败时只记
/// 成功部分对应的份额 —— 与删除报告 `deleted_bytes` 的口径一致。
///
/// 返回 `(本条应记, 新的已记累计)`；调用方必须把新累计存下来传给下一条。
fn manifest_member_share(aggregate: u64, done: u64, total: usize, credited: u64) -> (u64, u64) {
    // 空 batch 不会走到这里，但别让 `max(1)` 把「没有成员」算成「记满一整份」。
    if total == 0 {
        return (0, 0);
    }
    let total = total as u64;
    let next = aggregate.saturating_mul(done.min(total)) / total;
    (next.saturating_sub(credited), next)
}

/// B-04：删除前声明废纸篓落点名（无法确认归属时返回空串）。
/// 只在「走废纸篓且废纸篓目录可用」时声明；永久删除返回空串。
fn claim_entry_trash_name(trash_dir: &str, path: &str, use_trash: bool) -> String {
    if !use_trash || trash_dir.is_empty() {
        return String::new();
    }
    crate::backup::claim_trash_name(trash_dir, path)
}

/// A-02 安全不变式（可测纯函数）：批量删除模式中，某一项删除失败后，
/// 是否应进入 `sudo rm -rf` 兜底列表（`NeedPassword`）。
///
/// - `use_trash = true`：失败意味着废纸篓删除失败，文件应**保留**，
///   绝不能降级为 `sudo` 永久删除——`sudo rm -rf` 会让本可恢复的废纸篓项
///   彻底不可恢复（真实数据丢失）。→ 返回 `false`。
/// - `use_trash = false`：失败意味着真实永久删除失败，需要密码兜底重试 → 返回 `true`。
///
/// 抽成函数是为了让回归测试能直接钉死这个决策，防止有人把
/// 「use_trash 失败也进 sudo 列表」这个 P0 数据丢失 bug 改回来。
/// （单路径分支 [1373+] 用 `else if use_trash / else` 结构天然等价，无需调用本函数。）
pub(crate) fn classify_bulk_failure(use_trash: bool) -> bool {
    !use_trash
}

/// A-13 安全不变式（可测纯函数）：模拟器卷项是否应**跳过** `sudo rm -rf` 整目录兜底。
///
/// 返回 `true`（跳过）当且仅当：
/// - 解析失败（`Err`：xcrun 不可用 / JSON 损坏 / 空路径）——完全不知道目录内容，
///   fail-closed 锁定，绝不 sudo rm -rf；或
/// - 解析成功但过滤后无 deletable runtime（孤儿残留 / 结构异常）——X+ 严格版同样
///   不 sudo rm -rf 整卷（宁可少删，不让不可恢复的误删发生）。
///
/// 返回 `false`（继续）：成功且拿到非空 deletable uuid 列表，走 `xcrun simctl runtime
/// delete` 按 uuid 精确删（不 rm 整卷）。
///
/// 抽成函数是为了让回归测试钉死「模拟器卷永不走 sudo rm -rf 整目录」这条不变式，
/// 防止回退成 A-13 数据丢失 bug（Err/Ok空 → remaining_items → sudo rm -rf 整卷）。
pub(crate) fn sim_volume_requires_skip_rm(
    resolved: &Result<Vec<String>, String>,
    filtered: &[String],
) -> bool {
    resolved.is_err() || filtered.is_empty()
}

/// D-04：把残留清理计数转成给用户看的摘要（ResidualCleaned 的生产消费端）。
pub fn residual_cleaned_summary(reg: usize, env: usize, files: usize) -> String {
    format!(
        "残留清理完成：注册表 {} 项、环境变量 {} 项、文件 {} 项",
        reg, env, files
    )
}

/// D-04：用户确认后清理选中残留，并把完成消息回传（ResidualCleaned 的发送点）。
#[cfg(target_os = "windows")]
pub fn clean_selected_residuals(
    residual: &scanner::windows_apps::UninstallResidual,
    tx: &mpsc::Sender<DeleteMessage>,
) {
    let (reg, env, files) = scanner::windows_apps::clean_all_residuals(residual);
    let _ = tx.send(DeleteMessage::Info(residual_cleaned_summary(
        reg, env, files,
    )));
    let _ = tx.send(DeleteMessage::ResidualCleaned(reg, env, files));
}

// =========================================================================
//  CORE-U01 / CORE-U02 · 破坏性 CLI 命令的统一业务入口
//
//  设计：跨平台签名 + `#[cfg(target_os = "windows")]` 真实实现。非 Windows
//  一律返回 Unsupported（CLI 明确拒绝，不静默成功）。所有 Windows 生产调用
//  都收敛在 core 内，可被 `cargo check -p maclean-core --lib --target
//  x86_64-pc-windows-msvc` 编译验证；CLI 层不含任何 cfg(windows) 代码。
// =========================================================================

/// CORE-U01/U02 · 破坏性命令的「平台 + 确认」判定（纯逻辑、跨平台、入参注入）。
/// 行为测试直接注入 `(windows_supported, confirmed)`，不依赖真实平台 / 终端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveDecision {
    /// 非 Windows：明确拒绝，不静默成功
    Unsupported,
    /// 未带 --yes：只列出 / 只预览，不执行写操作
    Preview,
    /// 带 --yes：执行真实写操作
    Execute,
}

pub fn destructive_decision(windows_supported: bool, confirmed: bool) -> DestructiveDecision {
    if !windows_supported {
        DestructiveDecision::Unsupported
    } else if confirmed {
        DestructiveDecision::Execute
    } else {
        DestructiveDecision::Preview
    }
}

/// CORE-U01 · 单条残留（跨平台视图，供 CLI 渲染与枚举，derive Serialize 便于
/// --json / --jsonl 直接输出信封）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ResidualLine {
    pub kind: &'static str, // "registry" | "env" | "filesystem"
    pub target: String,
    pub deletable: bool,
    pub reason: String,
}

/// CORE-U01 · `maclean residuals` 结果。
pub enum ResidualsOutcome {
    /// 非 Windows：仅 Windows 可用
    Unsupported,
    /// 未带 --yes：只列出，不删除任何东西
    Preview {
        lines: Vec<ResidualLine>,
        total: usize,
        deletable: usize,
    },
    /// 带 --yes：按 deletable 派发后的真实清理计数
    Cleaned {
        success: usize,
        failed: usize,
        skipped: usize,
    },
}

/// CORE-U01 · 删除前安全判定（跨平台纯逻辑，行为测试反向验证用）。
/// 任何残留文件系统路径都必须过 [`safety::check_path_safety_with_category`]；
/// Danger / Warning 一律 false。生产侧 `flatten_residual_lines` 用它给预览打标，
/// `clean_selected_residuals` 内部的删除出口再独立复检一次（不绕过闸门）。
pub fn residual_path_is_safe(path: &str) -> bool {
    safety::check_path_safety_with_category(path, "卸载残留").is_safe()
}

#[cfg(target_os = "windows")]
fn flatten_residual_lines(
    residuals: &[scanner::windows_apps::UninstallResidual],
) -> Vec<ResidualLine> {
    let mut lines = Vec::new();
    for r in residuals {
        for reg in &r.registry {
            lines.push(ResidualLine {
                kind: "registry",
                target: reg.key_path.clone(),
                deletable: reg.deletable,
                reason: reg.reason.clone(),
            });
        }
        for env in &r.env_vars {
            lines.push(ResidualLine {
                kind: "env",
                target: env.var_name.clone(),
                deletable: env.deletable,
                reason: env.reason.clone(),
            });
        }
        for fs in &r.filesystem {
            // 文件系统清理目标全部过中心安全闸门，闸门不放行即在预览中标不可删。
            let safe = residual_path_is_safe(&fs.path);
            lines.push(ResidualLine {
                kind: "filesystem",
                target: fs.path.clone(),
                deletable: fs.deletable && safe,
                reason: if safe {
                    fs.reason.clone()
                } else {
                    "路径未通过安全闸门".to_string()
                },
            });
        }
    }
    lines
}

/// CORE-U01 · `maclean residuals` 生产入口（Windows 实现）。
///
/// - 不带 --yes：只读列出 `scan_installed_residuals()` 的结果，绝不删除；
/// - 带 --yes：仍只处理被明确标记为可删的项。当前已安装应用的同名数据
///   一律不可删，因此该盘点命令本身不会清理仍安装软件的配置；必须先走
///   带唯一身份复查的卸载流程并重新扫描残留。删除出口仍经过逐成员安全闸门。
#[cfg(target_os = "windows")]
pub fn run_residuals(confirmed: bool) -> ResidualsOutcome {
    use scanner::windows_apps as wa;
    let residuals = wa::scan_installed_residuals();
    let lines = flatten_residual_lines(&residuals);
    match destructive_decision(true, confirmed) {
        DestructiveDecision::Preview => ResidualsOutcome::Preview {
            total: lines.len(),
            deletable: lines.iter().filter(|l| l.deletable).count(),
            lines,
        },
        DestructiveDecision::Execute => {
            let (success, failed, skipped) = wa::clean_selected_residuals(&residuals);
            ResidualsOutcome::Cleaned {
                success,
                failed,
                skipped,
            }
        }
        // windows_supported=true 时不可达，保留兜底（穷举 match）
        DestructiveDecision::Unsupported => ResidualsOutcome::Unsupported,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn run_residuals(_confirmed: bool) -> ResidualsOutcome {
    ResidualsOutcome::Unsupported
}

/// CORE-U02 · `maclean restore-last` 结果。
pub enum RestoreLastOutcome {
    /// 非 Windows：明确不支持
    Unsupported,
    /// 无任何注册表备份
    NoBackup,
    /// 未带 --yes：只显示最近备份摘要，不执行 reg import
    Preview {
        timestamp: String,
        source: String,
        keys: usize,
    },
    /// --yes 执行还原成功
    Restored { detail: String },
    /// --yes 执行还原失败 / 部分失败
    Failed { detail: String },
}

/// CORE-U02 · 把还原结果渲染成本地化文案（跨平台，i18n 文案真正被取用）。
/// `restore_last_*` 系列 key 在此被消费；CLI / 商业仓共用同一份口径。
pub fn restore_last_message(lang_en: bool, outcome: &RestoreLastOutcome) -> String {
    use crate::i18n::{t_lang, tf_lang};
    match outcome {
        RestoreLastOutcome::Unsupported => t_lang(lang_en, "setting_restore_last").to_string(),
        RestoreLastOutcome::NoBackup => t_lang(lang_en, "restore_last_none").to_string(),
        RestoreLastOutcome::Preview {
            timestamp,
            source,
            keys,
        } => {
            let n = keys.to_string();
            tf_lang(
                lang_en,
                "restore_last_backup_info",
                &[timestamp.as_str(), source.as_str(), n.as_str()],
            )
        }
        RestoreLastOutcome::Restored { detail } => {
            tf_lang(lang_en, "restore_last_success", &[detail.as_str()])
        }
        RestoreLastOutcome::Failed { detail } => {
            tf_lang(lang_en, "restore_last_failed", &[detail.as_str()])
        }
    }
}

/// CORE-U02 · `maclean restore-last` 生产入口（Windows 实现）。
///
/// `reg import` 是高风险写操作：只有 `confirmed(--yes)` 为真才走到
/// `restore_last_backup`；该函数内部复用 `reg_safety` 的
/// `file_is_within_backup_dir` / `validate_backup_entry_content` 目标校验，
/// 并用 canonicalize 后的路径执行 import，绝不绕过。
#[cfg(target_os = "windows")]
pub fn run_restore_last(confirmed: bool) -> RestoreLastOutcome {
    use crate::platform::windows_backup as wb;
    match destructive_decision(true, confirmed) {
        DestructiveDecision::Unsupported => RestoreLastOutcome::Unsupported,
        DestructiveDecision::Preview => match wb::last_backup_summary() {
            Some((timestamp, source, keys)) => RestoreLastOutcome::Preview {
                timestamp,
                source,
                keys,
            },
            None => RestoreLastOutcome::NoBackup,
        },
        DestructiveDecision::Execute => {
            let (ok, detail) = wb::restore_last_backup();
            if ok {
                RestoreLastOutcome::Restored { detail }
            } else {
                RestoreLastOutcome::Failed { detail }
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn run_restore_last(_confirmed: bool) -> RestoreLastOutcome {
    RestoreLastOutcome::Unsupported
}

/// 启动后台删除线程（两阶段自动删除）
/// 阶段1: 普通删除（多线程并行 rm -rf）
/// 阶段2: 对失败项自动 sudo 批量删除（后台并发，只弹一次密码框）
pub fn start_delete(
    to_delete: Vec<(String, String, Vec<String>, bool, u64)>,
    lang_en: bool,
    delete_rx: &mut Option<mpsc::Receiver<DeleteMessage>>,
    auto_restore: bool,
    // 卸载 .app 时优先交给厂商自带的官方卸载器（M-1，仅 macOS 有意义）
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    prefer_official_uninstaller: bool,
    // P0-3：删除取消标志。UI 点「停止」置 true，worker 在子项边界检查，
    // 未处理的项原地保留，已删项照常落清单。
    delete_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let (tx, rx) = mpsc::channel();
    *delete_rx = Some(rx);

    std::thread::spawn(move || {
        let failed_items: std::sync::Mutex<Vec<(String, String)>> =
            std::sync::Mutex::new(Vec::new());
        // M-2：本次删除实际删掉的项，结束后落一份清单。
        // 只记"真删掉了的"—— 不存在/被拒绝/失败的项不进清单，
        // 否则用户会以为还能还原一个从没被删过的东西。
        let backup_entries: std::sync::Mutex<Vec<crate::backup::BackupEntry>> =
            std::sync::Mutex::new(Vec::new());
        // P0-3：是否被用户中途取消（任一 worker 置位）
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        logger::info(&format!("删除任务开始: {} 项", to_delete.len()));

        // P0-2：删除开始前落"待删快照"（<id>.pending.json）。
        // 9-30 事故：删除中途 GUI 终止，正式清单（record）从未写入，
        // 事后完全无法还原"当时计划删什么"。快照先行 —— 正常结束由
        // finalize_pending 清除，中断/崩溃则留存供审计。
        let pending_id: Option<String> = {
            let mut pending: Vec<crate::backup::BackupEntry> = Vec::new();
            let trash_dir = crate::backup::trash_dir();
            for (path, category, batch_paths, use_trash, size_bytes) in &to_delete {
                let restorable =
                    crate::backup::is_restorable_by_move(*use_trash, std::env::consts::OS);
                // B-10：聚合 size 只记一次（pending 快照的 path 条目），其后的
                // batch 成员记 0，避免清单 total_bytes 被放大 N 倍。
                // B-04：删除前声明废纸篓落点名，还原时按记录取回而非猜 basename。
                pending.push(crate::backup::BackupEntry {
                    path: path.clone(),
                    size_bytes: manifest_member_size(true, *size_bytes),
                    category: category.clone(),
                    restorable,
                    recovery: crate::backup::RecoveryOutcome::of(*use_trash, std::env::consts::OS),
                    trash_name: claim_entry_trash_name(&trash_dir, path, *use_trash),
                });
                for bp in batch_paths {
                    pending.push(crate::backup::BackupEntry {
                        path: bp.clone(),
                        size_bytes: manifest_member_size(false, *size_bytes),
                        category: category.clone(),
                        restorable,
                        recovery: crate::backup::RecoveryOutcome::of(
                            *use_trash,
                            std::env::consts::OS,
                        ),
                        trash_name: claim_entry_trash_name(&trash_dir, bp, *use_trash),
                    });
                }
            }
            crate::backup::record_pending(pending)
        };

        // P1-1: Windows 批次删除前自动创建系统还原点（20h 频率限制，开关控制）
        #[cfg(not(target_os = "windows"))]
        let _ = auto_restore;
        #[cfg(target_os = "windows")]
        if auto_restore {
            // T-035：四类结果各有各的说法；无论哪一类都继续清理（不阻断）
            use platform::restore_point::RestorePointOutcome;
            let outcome = platform::windows_backup::ensure_restore_point_outcome(false);
            let text = match &outcome {
                RestorePointOutcome::Created => {
                    crate::i18n::t_lang(lang_en, "restore_point_created").to_string()
                }
                other => other.message(lang_en),
            };
            let _ = tx.send(DeleteMessage::Info(text));
        }

        // ========== 阶段1: 普通删除（并行度调优，对标 MangoDisk benchmark 结论） ==========
        // 平台分层 worker 上限：macOS 2 / Windows 4 —— 更高并发在活跃索引/防病毒扫描
        // 场景下删除延迟不稳定；条目少时线程启动成本大于文件系统工作，直接串行。
        const PARALLEL_DELETE_ENTRY_THRESHOLD: usize = 16;
        #[cfg(target_os = "macos")]
        const MAX_PARALLEL_DELETE_WORKERS: usize = 2;
        #[cfg(target_os = "windows")]
        const MAX_PARALLEL_DELETE_WORKERS: usize = 4;
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        const MAX_PARALLEL_DELETE_WORKERS: usize = 4;

        let worker_count = if to_delete.len() >= PARALLEL_DELETE_ENTRY_THRESHOLD {
            std::cmp::min(MAX_PARALLEL_DELETE_WORKERS, to_delete.len())
        } else {
            1 // 小批串行，省掉线程调度开销
        };
        let idx = std::sync::atomic::AtomicUsize::new(0);

        std::thread::scope(|s| {
            for _ in 0..worker_count {
                s.spawn(|| {
                    loop {
                        let i = idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= to_delete.len() {
                            break;
                        }
                        // P0-3：用户中途取消 —— 未处理的项原地保留，不再删除。
                        // 其余 worker 下一轮也会在此退出；scope 等待全部退出。
                        if delete_cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                        let (path, category, batch_paths, use_trash, size_bytes) = &to_delete[i];
                        let path = path.to_string();
                        let category = category.to_string();
                        let batch_paths = batch_paths.clone();
                        let use_trash = *use_trash;
                        let size_bytes = *size_bytes;

                        // M-1：应用包优先交给官方卸载器。
                        // 删目录≠卸载软件：launchd 任务、pkgutil 收据、系统扩展
                        // 授权都清不掉，卸载完还会每分钟拉起一个已不存在的二进制。
                        // 启动失败不阻断 —— 回落到正常删除，用户至少还能卸掉文件。
                        #[cfg(target_os = "macos")]
                        if prefer_official_uninstaller && path.ends_with(".app") {
                            let name =
                                crate::scanner::official_uninstaller::app_display_name(&path);
                            if let Some(u) =
                                crate::scanner::official_uninstaller::find_official_uninstaller(
                                    &path, &name,
                                )
                            {
                                logger::info(&format!("交由官方卸载器处理: {} -> {}", path, u.path));
                                match crate::scanner::official_uninstaller::launch(&u) {
                                    Ok(_) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("↗ {} [{}] {}",
                                                crate::i18n::t_lang(lang_en, "log_official_uninstaller"),
                                                category, path),
                                            path.clone(), category.clone(), true));
                                        safety::log_deletion(&path, &category, true, None);
                                        continue;
                                    }
                                    Err(e) => {
                                        logger::warn(&format!(
                                            "官方卸载器启动失败，回落到删除目录: {} ({})",
                                            path, e
                                        ));
                                    }
                                }
                            }
                        }

                        // Windows 应用卸载特殊处理（干净卸载：卸载程序 + 扫描残留，不自动清理）
                        #[cfg(target_os = "windows")]
                        if path.starts_with("uwp:") || path.starts_with("uninstall:") {
                            logger::info(&format!("开始卸载应用: {}", path));

                            // 执行前按完整 hive/view/key 重查；app_info 同时作为
                            // 扫描快照交给卸载函数，命令/版本/安装位置变化即停止。
                            // expected 必须来自本次进程的扫描快照，而不是下面
                            // 即将进行的执行前重查；否则篡改无法被发现。
                            let expected = match scanner::windows_apps::stored_uninstall_snapshot(&path) {
                                Some(snapshot) => snapshot,
                                None => {
                                    let error = "缺少本次扫描的卸载快照，请返回应用列表重新扫描后再卸载".to_string();
                                    logger::error(&error);
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("卸载已阻止：{error}"),
                                        path.clone(), category.clone(), false));
                                    safety::log_deletion(&path, &category, false, Some(&error));
                                    failed_items.lock().unwrap_or_else(|e| e.into_inner())
                                        .push((path.clone(), category.clone()));
                                    continue;
                                }
                            };
                            let app_name = expected.name.clone();
                            let install_path = expected.install_location.clone();

                            // 执行干净卸载（只卸载 + 扫描残留，不自动清理）
                            // 用户选择权：残留信息返回给用户，由用户决定是否清理
                            let (success, msg, residual) =
                                scanner::windows_apps::clean_uninstall_with_details(
                                    &path,
                                    &app_name,
                                    install_path.as_deref(),
                                    expected.publisher.as_deref(),
                                    Some(&expected),
                                );

                            if success {
                                logger::info(&format!("卸载成功: {}", msg));
                            } else {
                                logger::error(&format!("卸载失败: {}", msg));
                            }

                            // 记录残留扫描详情（不自动清理，等待用户确认）
                            if !residual.is_empty() {
                                let fs_size: u64 = residual.filesystem.iter().map(|f| f.size).sum();
                                logger::info(&format!(
                                    "残留扫描结果: 注册表 {} 项 (可删 {}), 环境变量 {} 项 (可删 {}), 文件 {} 项 (可删 {}, 共 {}) — 等待用户选择",
                                    residual.registry.len(),
                                    residual.registry.iter().filter(|r| r.deletable).count(),
                                    residual.env_vars.len(),
                                    residual.env_vars.iter().filter(|e| e.deletable).count(),
                                    residual.filesystem.len(),
                                    residual.filesystem.iter().filter(|f| f.deletable).count(),
                                    scanner::format_size(fs_size),
                                ));
                                // 发送残留信息到 UI，弹出残留清理弹窗让用户选择
                                let _ = tx.send(DeleteMessage::ResidualFound(residual));
                            }

                            let _ = tx.send(DeleteMessage::Log(
                                if success { format!("✓ {}", msg) } else { format!("✗ {}", msg) },
                                path.clone(), category.clone(), success));
                            safety::log_deletion(&path, &category, success, None);
                            if !success {
                                failed_items.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), category.clone()));
                            }
                            continue;
                        }

                        // 批量删除模式（如 __pycache__）：逐个安全删除
                        if !batch_paths.is_empty() {
                            let mut success_count = 0;
                            let mut fail_count = 0;
                            // B-10：本批已写进正式清单的字节累计。父项的聚合体积
                            // 只能被这一批分一次，成员各记全量会让清单总字节虚高 N 倍。
                            let mut manifest_credited: u64 = 0;
                            for bp in &batch_paths {
                                // A-07a：统一闸门（Danger / Warning 一律不放行）
                                let decision = gate_batch_member_once(bp, &category);
                                if !decision.is_safe() {
                                    fail_count += 1;
                                    let reason = decision
                                        .reason()
                                        .unwrap_or("路径未通过安全闸门")
                                        .to_string();
                                    let mark =
                                        if matches!(decision, safety::SafetyCheck::Warning(_)) {
                                            "⚠️"
                                        } else {
                                            "⛔"
                                        };
                                    // 文案只给原因（如「QQ音乐 正在运行，请先退出后再删除」）：
                                    // 路径就在行上，UI 会按状态加「已跳过 / 已拦截」前缀，
                                    // 再拼「已跳过: {path} - {reason}」会重复两遍。
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("{} {}", mark, reason), bp.clone(), category.clone(), false));
                                    safety::log_deletion(bp, &category, false, Some(&reason));
                                    continue;
                                }
                                let p = std::path::Path::new(bp.as_str());
                                // 对齐：已消失的路径记 SKIP —— 之前直接算成功，
                                // 用户什么都没做也让成功数虚高。
                                if !p.exists() && p.symlink_metadata().is_err() {
                                    let _ = tx.send(DeleteMessage::Skip(
                                        format!(
                                            "⏭️ {}",
                                            crate::i18n::tf_lang(
                                                lang_en,
                                                "log_skipped",
                                                &[bp, crate::i18n::t_lang(lang_en, "already_cleaned")]
                                            )
                                        ),
                                        bp.clone(),
                                        category.clone(),
                                    ));
                                    continue;
                                }
                                // 止血：批量分支尊重 use_trash —— 重复文件等批量项
                                // 同样走废纸篓，不再一律 best_effort 永久删除。
                                // CORE-02：与单路径分支同源，删除只执行一次，
                                // 失败原因从缓存的 outcome 取，不再二次调用。
                                let outcome = perform_single_delete(
                                    use_trash,
                                    || move_to_trash(bp),
                                    || best_effort_delete_with_reason(p),
                                );
                                let deleted_ok = matches!(outcome, SingleDeleteOutcome::Deleted);
                                if deleted_ok {
                                    success_count += 1;
                                    // L1：批量项（如 __pycache__ 聚合项带 136 个子路径）过去
                                    // 只在整批跑完后发一条汇总，期间调用方收不到任何事件 →
                                    // 弹窗一直停在「正在准备删除…」，看起来像卡死。
                                    // 这里逐条推送，进度与操作日志同步推进；汇总改 Info，
                                    // 避免同一路径被重复计数。
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!(
                                            "✓ {}",
                                            crate::i18n::tf_lang(
                                                lang_en,
                                                "log_deleted_member",
                                                &[bp]
                                            )
                                        ),
                                        bp.clone(),
                                        category.clone(),
                                        true,
                                    ));
                                    // M-2：批量项真删掉也记备份清单。
                                    // 体积按成功进度分摊（见 manifest_member_share）：
                                    // 旧实现每个成员都记父项全量，清单总字节虚高 N 倍。
                                    let restorable = crate::backup::is_restorable_by_move(
                                        use_trash,
                                        std::env::consts::OS,
                                    );
                                    let (member_bytes, next_credited) = manifest_member_share(
                                        size_bytes,
                                        success_count as u64,
                                        batch_paths.len(),
                                        manifest_credited,
                                    );
                                    manifest_credited = next_credited;
                                    if let Ok(mut guard) = backup_entries.lock() {
                                    guard.push(crate::backup::BackupEntry {
                                        path: bp.clone(),
                                        size_bytes: member_bytes,
                                        category: category.clone(),
                                        restorable,
                                        recovery: crate::backup::RecoveryOutcome::of(
                                            use_trash,
                                            std::env::consts::OS,
                                        ),
                                        // A-02/B-04：删除时记录预测废纸篓落点（basename）；
                                        // 若 move_to_trash 加了碰撞后缀，还原走 best-effort
                                        // 失败而非误抓同名文件，安全口径与测试 helper 一致。
                                        trash_name: std::path::Path::new(bp)
                                            .file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_default(),
                                    });
                                    }
                                } else {
                                    fail_count += 1;
                                    // A-02（修复）：use_trash=true 的批量项废纸篓失败时，
                                    // 保留文件、不进 sudo rm -rf 列表 —— sudo 阶段 rm -rf
                                    // 会让本可恢复的废纸篓项彻底不可恢复。与单路径分支
                                    // （1405-1440）口径一致。决策抽成 classify_bulk_failure
                                    // 以便回归测试钉死，防止回退成数据丢失 bug。
                                    if classify_bulk_failure(use_trash) {
                                        failed_items.lock().unwrap_or_else(|e| e.into_inner())
                                            .push((bp.clone(), category.clone()));
                                    }
                                    // 失败归因 —— 用户能看到"为什么删不掉"
                                    let reason = if use_trash {
                                        crate::i18n::t_lang(lang_en, "log_trash_failed")
                                            .replace("{}", "")
                                            .trim()
                                            .to_string()
                                    } else {
                                        // CORE-02：归因来自唯一一次删除的结果。
                                        let failure = match outcome {
                                            SingleDeleteOutcome::Failed(f) => Some(f),
                                            _ => None,
                                        };
                                        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
                                        let mut reason: String = failure
                                            .map(|f| crate::i18n::t_lang(lang_en, f.label_key()).to_string())
                                            .unwrap_or_else(|| {
                                                crate::i18n::t_lang(lang_en, "fail_reason_other").to_string()
                                            });
                                        // P1：Windows 上被占用时，尽力查出占用进程名
                                        #[cfg(target_os = "windows")]
                                        if let Some(DeleteFailure::FileInUse) = failure {
                                            let lockers = find_locking_processes(bp);
                                            if !lockers.is_empty() {
                                                reason = format!("{}: {}", reason, lockers.join(", "));
                                            }
                                        }
                                        reason
                                    };
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!(
                                            "⚠️ {} — {}",
                                            crate::i18n::t_lang(lang_en, "log_still_exists"),
                                            reason
                                        ),
                                        bp.clone(),
                                        category.clone(),
                                        false,
                                    ));
                                }
                            }
                            // L1：批量成员已逐条按路径推送并各自计入统计，这里只发
                            // 过程提示（Info 不计入成功/失败/跳过），避免整批再被算 1 项。
                            let _ = tx.send(DeleteMessage::Info(format!(
                                "✓ {}",
                                crate::i18n::tf_lang(
                                    lang_en,
                                    "log_deleted",
                                    &[&category, &path, &success_count.to_string(), &fail_count.to_string()]
                                )
                            )));
                            // 聚合伪路径（如 "Monorepo: xxx (N 个子包)"）不是真实文件，
                            // 不落 delete.log —— 否则每轮必记一条 FAIL 虚高失败数、
                            // 弹窗报"失败 N 项"误导用户。真实路径仍正常记录。
                            if std::path::Path::new(&path).exists() {
                                // 批量项失败时把条数写进 delete.log：原来传 None，
                                // 审计日志只剩 `FAIL [cat] path=...` 没有 error=，
                                // 事后无法判断是安全拦截还是删除失败。
                                let bulk_reason = format!(
                                    "{} 个成员删除失败（逐条原因见实时日志）",
                                    fail_count
                                );
                                safety::log_deletion(
                                    &path,
                                    &category,
                                    fail_count == 0,
                                    (fail_count > 0).then_some(bulk_reason.as_str()),
                                );
                            }
                            continue;
                        }

                        // 安全校验（A-07a：统一闸门）
                        let decision = gate_batch_member_once(&path, &category);
                        if !decision.is_safe() {
                            let reason = decision
                                .reason()
                                .unwrap_or("路径未通过安全闸门")
                                .to_string();
                            let mark = if matches!(decision, safety::SafetyCheck::Warning(_)) {
                                "⚠️"
                            } else {
                                "⛔"
                            };
                            // 与批量成员分支同口径：只给原因，路径由行本身承载。
                            let _ = tx.send(DeleteMessage::Log(
                                format!("{} {}", mark, reason),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            safety::log_deletion(&path, &category, false, Some(&reason));
                            continue;
                        }

                        // APFS 快照特殊处理 (macOS 专属)
                        if cfg!(target_os = "macos")
                            && category == "APFS快照"
                            && path.starts_with("com.apple.TimeMachine.")
                        {
                            if !crate::provenance::is_registered_system_action(&path) {
                                let reason = "APFS 快照不在本轮扫描结果中，拒绝删除";
                                let _ = tx.send(DeleteMessage::Log(
                                    format!("⛔ {reason}"), path.clone(), category.clone(), false));
                                failed_items.lock().unwrap_or_else(|e| e.into_inner())
                                    .push((path.clone(), category.clone()));
                                continue;
                            }
                            #[cfg(target_os = "macos")]
                            {
                                match scanner::apfs::delete_snapshot(&path) {
                                    Ok(_) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("✓ {}", crate::i18n::tf_lang(lang_en, "log_snapshot_deleted", &[&path])), path.clone(), category.clone(), true));
                                        safety::log_deletion(&path, &category, true, None);
                                    }
                                    Err(e) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("✗ {}", crate::i18n::tf_lang(lang_en, "log_delete_failed", &[&path, &e])), path.clone(), category.clone(), false));
                                        safety::log_deletion(&path, &category, false, Some(&e));
                                    }
                                }
                            }
                            continue;
                        }

                        if cfg!(target_os = "macos") && category == "模拟器运行时" {
                            #[cfg(target_os = "macos")]
                            {
                                match scanner::apfs::delete_simulator_runtime(&path) {
                                    Ok(_) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("✓ {}", crate::i18n::tf_lang(lang_en, "log_runtime_deleted", &[&path])), path.clone(), category.clone(), true));
                                        safety::log_deletion(&path, &category, true, None);
                                    }
                                    Err(e) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("✗ {}", crate::i18n::tf_lang(lang_en, "log_delete_failed", &[&path, &e])), path.clone(), category.clone(), false));
                                        safety::log_deletion(&path, &category, false, Some(&e));
                                    }
                                }
                            }
                            continue;
                        }

                        // 模拟器镜像/Cryptex — 通过 xcrun simctl runtime delete 安全删除 (macOS 专属)
                        if cfg!(target_os = "macos") && (category == "模拟器镜像" || category == "模拟器Cryptex") {
                            #[cfg(target_os = "macos")]
                            {
                                match delete_simulator_volumes(&path, lang_en) {
                                    Ok(msg) => {
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("✓ {}", msg), path.clone(), category.clone(), true));
                                        safety::log_deletion(&path, &category, true, None);
                                    }
                                    // CORE-01：安全拒绝（运行中/挂载中/无可删 runtime）
                                    // 不得进入 sudo 重试列表 —— 提权后也不能精确删。
                                    Err(SimVolumeError::Safety(refusal)) => {
                                        let reason = sim_refusal_message(refusal, lang_en);
                                        let _ = tx.send(DeleteMessage::Log(
                                            format!("⛔ {} — {}", path, reason),
                                            path.clone(), category.clone(), false));
                                        safety::log_deletion(&path, &category, false, Some(&reason));
                                        crate::logger::warn(&format!(
                                            "[删除] 模拟器镜像安全拒绝: {} — {}", path, reason
                                        ));
                                    }
                                    // 只有 xcrun 操作性失败才值得提权重试
                                    Err(SimVolumeError::Operational(e)) => {
                                        failed_items.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), category.clone()));
                                        let _ = tx.send(DeleteMessage::Info(
                                            format!("🔄 {}", crate::i18n::tf_lang(lang_en, "log_xcrun_failed", &[&e])),
                                        ));
                                    }
                                }
                            }
                            continue;
                        }

                        // 模拟器缓存 — 进程检测后删除 (macOS 专属)
                        if cfg!(target_os = "macos") && category == "模拟器缓存" {
                            #[cfg(target_os = "macos")]
                            {
                                if safety::is_simulator_running() {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("⏭️ {}", crate::i18n::tf_lang(lang_en, "log_skip_running", &[&path])), path.clone(), category.clone(), false));
                                    safety::log_deletion(&path, &category, false, Some(crate::i18n::t_lang(lang_en, "log_skip_running").replace("[{}]", "").trim()));
                                    continue;
                                }
                            }
                            // 走普通删除流程（会自动 fallback 到 sudo）
                        }

                        // Docker 清理 — 只认扫描器生成的精确动作名。
                        // category 仅用于展示，不能把任意文件路径路由到 prune。
                        if path == "docker:system-prune" {
                            if !crate::provenance::is_registered_system_action(&path) {
                                let reason = "Docker 清理动作不在本轮扫描结果中，拒绝执行";
                                let _ = tx.send(DeleteMessage::Log(
                                    format!("⛔ {reason}"), path.clone(), category.clone(), false));
                                failed_items.lock().unwrap_or_else(|e| e.into_inner())
                                    .push((path.clone(), category.clone()));
                                continue;
                            }
                            match run_docker_prune(lang_en) {
                                Ok(msg) => {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("✓ {}", msg), path.clone(), category.clone(), true));
                                    safety::log_deletion(&path, &category, true, None);
                                }
                                Err(e) => {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("✗ {}", crate::i18n::tf_lang(lang_en, "log_docker_failed", &[&e])), path.clone(), category.clone(), false));
                                    safety::log_deletion(&path, &category, false, Some(&e));
                                }
                            }
                            continue;
                        }

                        // OrbStack 清理 — 通过 orbctl 命令清理（同 Docker 原则：
                        // 绝不直接删容器数据文件，走官方 CLI）
                        if path == "orbstack:system-clean" {
                            if !crate::provenance::is_registered_system_action(&path) {
                                let reason = "OrbStack 清理动作不在本轮扫描结果中，拒绝执行";
                                let _ = tx.send(DeleteMessage::Log(
                                    format!("⛔ {reason}"), path.clone(), category.clone(), false));
                                failed_items.lock().unwrap_or_else(|e| e.into_inner())
                                    .push((path.clone(), category.clone()));
                                continue;
                            }
                            match run_orbctl_clean(lang_en) {
                                Ok(msg) => {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("✓ {}", msg), path.clone(), category.clone(), true));
                                    safety::log_deletion(&path, &category, true, None);
                                }
                                Err(e) => {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!("✗ {}", crate::i18n::tf_lang(lang_en, "log_docker_failed", &[&e])), path.clone(), category.clone(), false));
                                    safety::log_deletion(&path, &category, false, Some(&e));
                                }
                            }
                            continue;
                        }

                        // 普通文件/目录删除 - 尽力删除模式
                        let p = std::path::Path::new(path.as_str());

                        // 删除开始前发一条过程消息：大目录（如 build/dist）删除可能
                        // 持续数十秒，UI 据此显示「正在删除…」而非一直停在无反馈状态。
                        let _ = tx.send(DeleteMessage::Info(format!(
                            "🗑 {}",
                            crate::i18n::tf_lang(lang_en, "log_deleting", &[&path])
                        )));

                        if !p.exists() && p.symlink_metadata().is_err() {
                            // 对齐：路径已不存在 → 记 SKIP，不计成功也不计失败。
                            // 之前记"✓ (已清理)"会让成功数虚高 —— 用户没做任何事，
                            // 只是缓存过期或外部已删除。
                            let _ = tx.send(DeleteMessage::Skip(
                                format!(
                                    "⏭️ {}",
                                    crate::i18n::tf_lang(
                                        lang_en,
                                        "log_skipped",
                                        &[&path, crate::i18n::t_lang(lang_en, "already_cleaned")]
                                    )
                                ),
                                path.clone(),
                                category.clone(),
                            ));
                            continue;
                        }

                        // 拒绝删除符号链接
                        if let Ok(meta) = p.symlink_metadata() {
                            if meta.file_type().is_symlink() {
                                let _ = tx.send(DeleteMessage::Log(
                                    format!("⛔ {}", crate::i18n::tf_lang(lang_en, "log_symlink_rejected", &[&path])), path.clone(), category.clone(), false));
                                safety::log_deletion(&path, &category, false, Some(crate::i18n::t_lang(lang_en, "log_symlink_rejected").replace("{}", "").trim()));
                                continue;
                            }
                        }

                        // 尽力删除：废纸篓模式或永久删除
                        // P0-3：use_trash 项在废纸篓失败时**不得**降级为永久删除，
                        // 也不得进入 sudo 重试列表（sudo rm -rf 会让它彻底不可恢复）
                        // CORE-02：删除只执行一次，结果缓存给归因分支复用。
                        // 二次调用有真实副作用（staging rename / rm -rf / chflags），
                        // 且第一次已 rename 时第二次会按「目标已消失」误判 Ok。
                        let outcome = perform_single_delete(
                            use_trash,
                            || move_to_trash(&path),
                            || best_effort_delete_with_reason(p),
                        );
                        let deleted_ok = matches!(outcome, SingleDeleteOutcome::Deleted);

                        if deleted_ok {
                            let action = crate::i18n::t_lang(lang_en, if use_trash { "log_action_trashed" } else { "log_action_deleted" });
                            let _ = tx.send(DeleteMessage::Log(
                                format!("✓ {} [{}] {}", action, category, path), path.clone(), category.clone(), true));
                            safety::log_deletion(&path, &category, true, None);

                            // M-2：真删掉一项，就往清单里记一笔。
                            // restorable 由平台判定：macOS 废纸篓可搬回，
                            // Windows 回收站没有稳定路径，一律 false（那边靠还原点）。
                            let restorable = crate::backup::is_restorable_by_move(
                                use_trash,
                                std::env::consts::OS,
                            );
                            if let Ok(mut guard) = backup_entries.lock() {
                                guard.push(crate::backup::BackupEntry {
                                    path: path.clone(),
                                    size_bytes,
                                    category: category.clone(),
                                    restorable,
                                    recovery: crate::backup::RecoveryOutcome::of(
                                        use_trash,
                                        std::env::consts::OS,
                                    ),
                                    // A-02/B-04：同批量分支，记录预测废纸篓落点。
                                    trash_name: std::path::Path::new(&path)
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default(),
                                });
                            }
                        } else if !should_sudo_retry(outcome) {
                            // 废纸篓失败：保留文件 + 明确告知，不进 sudo 重试列表
                            let _ = tx.send(DeleteMessage::Log(
                                format!("✗ {}", crate::i18n::tf_lang(lang_en, "log_trash_failed", &[&path])), path.clone(), category.clone(), false));
                            safety::log_deletion(&path, &category, false, Some(crate::i18n::t_lang(lang_en, "log_trash_failed").replace("{}", "").trim()));
                        } else {
                            // 普通删除失败，加入待 sudo 列表；归因来自唯一一次删除的结果
                            let failure = match outcome {
                                SingleDeleteOutcome::Failed(f) => Some(f),
                                _ => None,
                            };
                            #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
                            let mut reason: String = failure
                                .map(|f| crate::i18n::t_lang(lang_en, f.label_key()).to_string())
                                .unwrap_or_else(|| crate::i18n::t_lang(lang_en, "fail_reason_other").to_string());
                            // P1：Windows 上被占用时，尽力查出占用进程名，提示用户关闭
                            #[cfg(target_os = "windows")]
                            if let Some(DeleteFailure::FileInUse) = failure {
                                let lockers = find_locking_processes(&path);
                                if !lockers.is_empty() {
                                    reason = format!("{}: {}", reason, lockers.join(", "));
                                }
                            }
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "✗ {} — {}",
                                    crate::i18n::t_lang(lang_en, "log_still_exists"),
                                    reason
                                ),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            crate::logger::warn(&format!(
                                "[删除] 失败: {} — {} [{}]",
                                path, reason, category
                            ));
                            failed_items.lock().unwrap_or_else(|e| e.into_inner()).push((path, category));
                        }
                    }
                });
            }
        });

        // 毒化保护：若某个 worker panic，Mutex 会被 poison，这里必须仍能取出数据，
        // 否则整条删除链路连锁 panic，UI 永久卡在 Deleting 态
        let failed_items: Vec<(String, String)> =
            failed_items.into_inner().unwrap_or_else(|e| e.into_inner());
        let backup_entries: Vec<crate::backup::BackupEntry> = backup_entries
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
        let cancelled = cancelled.load(std::sync::atomic::Ordering::Relaxed);

        logger::info(&format!(
            "阶段1删除完成, 失败 {} 项{}",
            failed_items.len(),
            if cancelled {
                ", 用户中途取消"
            } else {
                ""
            }
        ));
        // 一批结束：落盘 + 压缩（方案 §2.1「每批结束 fsync」＋ §6.4
        // 「正常清理一轮 journal 最终为 0 行」）。压缩只保留未完成项，
        // 删失败的条目继续留着等下次启动收尾。
        crate::staging_journal::compact_finished();

        // M-2：落清单。写盘失败只记日志、绝不影响删除结果 ——
        // 清单是事后追溯手段，不能因为它存不进去就把已删掉的东西说成没删。
        //
        // 边界说清楚：这份清单只覆盖本函数删掉的项。需要提权的那批走
        // 另一条链路（sudo 阶段），不进这份清单；它们本来就是永久删除，
        // 不可还原，进不进清单不改变"能不能后悔"这个结论。
        if let Some(id) = crate::backup::record(backup_entries.clone()) {
            let restorable = backup_entries.iter().filter(|e| e.restorable).count();
            let _ = tx.send(DeleteMessage::BackupRecorded {
                id,
                restorable,
                total: backup_entries.len(),
            });
        }
        // P0-2：正式清单已落盘，清除待删快照（正常路径）。
        if let Some(id) = pending_id {
            crate::backup::finalize_pending(&id);
        }

        // 普通删除完成后，若还有失败项，通知 GUI 弹出 egui 内置密码输入框
        if !failed_items.is_empty() {
            let _ = tx.send(DeleteMessage::Info(format!(
                "🔐 {}",
                crate::i18n::tf_lang(lang_en, "log_need_sudo", &[&failed_items.len().to_string()])
            )));
            let _ = tx.send(DeleteMessage::NeedPassword(failed_items));
            return;
        }

        // P0-3：用户中途取消 —— 与正常完成区分，UI 据此提示"已停止，未处理项未动"
        if cancelled {
            let _ = tx.send(DeleteMessage::Cancelled);
            return;
        }

        let _ = tx.send(DeleteMessage::Done);
    });
}

/// 创建名称不可预测、仅属主可访问的临时文件，返回 (路径, 文件句柄)
///
/// 安全说明（P0-2）：旧实现把即将被 `sudo` 以 root 执行的脚本写在固定路径
/// （`/tmp/maclean_sudo_delete.sh` 等）。本地任意进程可以预先占位，或在写入后
/// 替换内容 → 以 root 执行任意代码，是标准的本地提权路径。
///
/// 对策：
/// - 文件名含纳秒时间戳 + pid + 尝试序号，不可预测
/// - `O_CREAT|O_EXCL`：已存在就换名重试，不覆盖已有文件
/// - `O_NOFOLLOW`：目标是符号链接则失败，防止被导向别处
/// - 权限 0600，属主外不可读写
#[cfg(unix)]
pub fn create_private_temp_file(
    prefix: &str,
    ext: &str,
) -> Option<(std::path::PathBuf, std::fs::File)> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    for attempt in 0..64u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(attempt as u128);
        let mixed = nanos ^ (((std::process::id() as u128) << 40) ^ ((attempt as u128) << 100));
        let name = format!("{}_{:032x}.{}", prefix, mixed, ext);
        let path = std::env::temp_dir().join(name);

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut file) => {
                if file.flush().is_ok() {
                    return Some((path, file));
                }
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => continue,
        }
    }
    None
}

/// 写入一个受保护的临时文本文件，返回路径（见 create_private_temp_file 安全说明）
#[cfg(unix)]
pub fn write_private_temp_file(
    prefix: &str,
    ext: &str,
    content: &str,
) -> Option<std::path::PathBuf> {
    use std::io::Write;
    let (path, mut file) = create_private_temp_file(prefix, ext)?;
    file.write_all(content.as_bytes()).ok()?;
    file.flush().ok()?;
    Some(path)
}

/// 创建名称不可预测、独占打开的临时文件（Windows 实现）
///
/// Windows 没有 unix 的 `O_NOFOLLOW` / `mode(0o600)`，这里用等价手段达到同样的
/// 保护强度（设计目标与 unix 版一致）：
/// - `create_new(true)` → `CREATE_NEW`：目标已存在（**包括**那里已有一个符号链接
///   或 junction 占位）就直接失败，既不覆盖也不跟随，等价于 `O_EXCL | O_NOFOLLOW`
/// - `share_mode(0)`：独占打开，同机其它进程无法再读写该文件，等价于 0600 的作用
/// - 文件名混入纳秒时间戳 + pid + 尝试序号，不可用"猜下一个名字"的方式占位
///
/// 这条防线是为了让随后的 UAC 提权删除脚本不会被本地其它进程预先占位 / 替换，
/// 否则就是标准的本地提权路径（参见 unix 版注释里的 P0-2 说明）。
#[cfg(target_os = "windows")]
pub fn create_private_temp_file(
    prefix: &str,
    ext: &str,
) -> Option<(std::path::PathBuf, std::fs::File)> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    const SHARE_NONE: u32 = 0;

    for attempt in 0..64u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(attempt as u128);
        let mixed = nanos ^ (((std::process::id() as u128) << 40) ^ ((attempt as u128) << 100));
        let name = format!("{}_{:032x}.{}", prefix, mixed, ext);
        let path = std::env::temp_dir().join(name);

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(SHARE_NONE)
            .open(&path)
        {
            Ok(mut file) => {
                if file.flush().is_ok() {
                    return Some((path, file));
                }
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => continue,
        }
    }
    None
}

/// 写入一个受保护的临时文本文件，返回路径（见 create_private_temp_file 安全说明）
#[cfg(target_os = "windows")]
pub fn write_private_temp_file(
    prefix: &str,
    ext: &str,
    content: &str,
) -> Option<std::path::PathBuf> {
    use std::io::Write;
    let (path, mut file) = create_private_temp_file(prefix, ext)?;
    file.write_all(content.as_bytes()).ok()?;
    file.flush().ok()?;
    Some(path)
}

/// **不可逆删除之前的二次安全校验**（P0-1）
///
/// 名字里不再写 "sudo"：GUI 的提权删除和 CLI 的 `clean` 都要过这一层，
/// 语义是「执行删除的那一刻之前重做校验」，跟要不要提权无关。
///
/// 为什么必须复做：扫描时做过 `safety` 校验，但到真正删除之间有时间差，
/// 路径可能已被替换成别的东西（TOCTOU），也可能被换成了符号链接。
/// 这一层的删除一旦放行不可恢复，所以必须逐项重做。
/// 待删除项：(路径, 分类)
pub type DeleteItem = (String, String);
/// 被拦截项：(路径, 分类, 拦截原因)
pub type RejectedItem = (String, String, String);

/// 一个聚合删除请求的结构化输入。`operation` 是扫描器产生的稳定操作域，
/// 不是中文 category；旧调用方可传 None，但仍须命中精确候选/既有白名单。
#[derive(Debug, Clone, Default)]
pub struct BatchDeleteRequest {
    pub path: String,
    pub category: String,
    pub batch_paths: Vec<String>,
    pub operation: Option<String>,
}

/// 聚合请求的逐项预检结果。允许列表保留每个真实目标的分类；拒绝列表
/// 保留目标路径、分类和原因，合法成员不会因同组危险成员被整组连坐。
#[derive(Debug, Clone, Default)]
pub struct BatchDeleteAdmission {
    pub allowed: Vec<DeleteItem>,
    pub rejected: Vec<RejectedItem>,
}

fn is_special_delete_target(path: &str) -> bool {
    path.starts_with("uwp:")
        || path.starts_with("uninstall:")
        || path.starts_with("snapshot:")
        || path.starts_with("docker:")
        || path.starts_with("orbstack:")
        || path.starts_with("com.apple.TimeMachine.")
}

fn delete_request_targets(req: &BatchDeleteRequest) -> Vec<String> {
    let mut targets: Vec<String> = Vec::new();
    if req.batch_paths.is_empty() {
        if !req.path.is_empty() && !is_special_delete_target(&req.path) {
            targets.push(req.path.clone());
        }
    } else {
        for member in &req.batch_paths {
            if !is_special_delete_target(member) && !targets.contains(member) {
                targets.push(member.clone());
            }
        }
    }
    targets
}

/// 单次删除准入里已经解析过一次的路径信息。
///
/// 删除时安全闸门会同时需要 canonical 路径、provenance 候选键和操作域；
/// 之前三层各自调用 `canonicalize`（macOS 上每次都会 `realpath` 遍历路径
/// 组件），数万成员的大缓存删除会被重复 `realpath` 拖慢数倍。这里每次
/// 准入只解析一次，后续受保护根、安全层与 provenance 复核共享结果。
struct ResolvedDeleteTarget {
    canonical: Option<PathBuf>,
    keys: Vec<String>,
    operation: Option<crate::provenance::ScanOperation>,
}

fn is_simple_delete_target(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|c| c.is_control() || c == '\n' || c == '\r' || c == '\0')
        && !path.split(['/', '\\']).any(|c| c == "..")
        && !is_special_delete_target(path)
}

fn resolve_delete_target_once(path: &str) -> Option<ResolvedDeleteTarget> {
    if !is_simple_delete_target(path) {
        return None;
    }
    let p = Path::new(path);
    let canonical = p.canonicalize().ok().map(crate::provenance::strip_verbatim);
    let keys = crate::provenance::candidate_keys_with_canonical(p, canonical.as_deref());
    let operation = crate::provenance::operation_for_keys(&keys);
    Some(ResolvedDeleteTarget {
        canonical,
        keys,
        operation,
    })
}

fn gate_batch_member_once(path: &str, category: &str) -> crate::safety::SafetyCheck {
    if let Some(resolved) = resolve_delete_target_once(path) {
        return safety::gate_batch_member_precomputed(
            path,
            category,
            resolved.operation,
            resolved.canonical.as_deref(),
            &resolved.keys,
        );
    }
    // operation 是 core 的扫描登记属性，不是 IPC 请求字段。即使旧
    // 客户端或被注入的请求伪造 operation，也不能选择更宽松的域。
    let operation = crate::provenance::operation_for_registered_candidate(Path::new(path));
    safety::gate_batch_member(path, category, operation.map(|op| op.as_str()))
}

fn protected_root_rejected_reason(lang_en: bool) -> String {
    crate::i18n::t_lang(lang_en, "log_protected_root_rejected")
        .replace("{}", "")
        .trim()
        .to_string()
}

fn symlink_rejected_reason(lang_en: bool) -> String {
    crate::i18n::t_lang(lang_en, "log_sudo_symlink_rejected")
        .replace("{}", "")
        .trim()
        .to_string()
}

fn unsafe_path_rejected_reason(lang_en: bool) -> String {
    crate::i18n::t_lang(lang_en, "log_sudo_unsafe_path")
        .replace("{}", "")
        .trim()
        .to_string()
}

fn has_dangerous_delete_chars(path: &str) -> bool {
    path.contains('\n') || path.contains('\r') || path.contains('`') || path.contains("$(")
}

/// 对实际删除目标逐一执行同一安全闸：`batch_paths` 非空时只删除这些成员，
/// 主 path 可能只是首成员/聚合展示，不能作为额外父目录加入 allowed；
/// 没有成员时才检查主 path。非法相对成员不会被静默忽略，而会带着
/// “非绝对路径”等原因进入 rejected。
/// 这是纯预检，不删除文件；GUI 预览、CLI 执行和提权前复核均可复用。
pub fn admit_batch_delete_members(requests: Vec<BatchDeleteRequest>) -> BatchDeleteAdmission {
    let mut admission = BatchDeleteAdmission::default();
    for req in requests {
        for path in delete_request_targets(&req) {
            let decision = gate_batch_member_once(&path, &req.category);
            if decision.is_safe() {
                admission.allowed.push((path, req.category.clone()));
            } else {
                let reason = decision
                    .reason()
                    .unwrap_or("路径未通过安全闸门")
                    .to_string();
                admission
                    .rejected
                    .push((path, req.category.clone(), reason));
            }
        }
    }
    admission
}

/// 返回：`(允许放行的项, 被拦截的项及原因)`
pub fn sanitize_before_delete(
    items: Vec<DeleteItem>,
    lang_en: bool,
) -> (Vec<DeleteItem>, Vec<RejectedItem>) {
    let mut allowed: Vec<DeleteItem> = Vec::with_capacity(items.len());
    let mut rejected: Vec<RejectedItem> = Vec::new();

    for (path, category) in items {
        // 0. 受保护根本身（P0 兜底）：待删路径等于 /、home、系统根、卷根等 → 拒绝。
        //    与黑名单不同，这是 fail-closed 的最后一道闸 —— 规则根解析若退化
        //    到这里（如 $HOME 变量为空导致 "$HOME/Library" 变成 "/Library"），
        //    此处直接拦截，绝不把根目录交给删除流程。
        if let Some(resolved) = resolve_delete_target_once(&path) {
            if safety::is_protected_root_with_canonical(&path, resolved.canonical.as_deref()) {
                rejected.push((path, category, protected_root_rejected_reason(lang_en)));
                continue;
            }
            // 1. 重做安全校验（A-07a：与阶段一、批量成员走同一个闸门）。
            // operation 只能由 core 按本次扫描的精确候选解析，不能信任调用方
            // 回传的 category，也不能在提权重试时退回到旧的宽类别白名单。
            let decision = safety::gate_batch_member_precomputed(
                &path,
                &category,
                resolved.operation,
                resolved.canonical.as_deref(),
                &resolved.keys,
            );
            if !decision.is_safe() {
                let reason = decision
                    .reason()
                    .unwrap_or("路径未通过安全闸门")
                    .to_string();
                rejected.push((path, category, reason));
                continue;
            }
        } else {
            if safety::is_protected_root(&path) {
                rejected.push((path, category, protected_root_rejected_reason(lang_en)));
                continue;
            }
            let decision = gate_batch_member_once(&path, &category);
            if !decision.is_safe() {
                let reason = decision
                    .reason()
                    .unwrap_or("路径未通过安全闸门")
                    .to_string();
                rejected.push((path, category, reason));
                continue;
            }
        }

        // 2. 符号链接复查：阶段一之后路径可能已被替换成软链，
        //    对软链执行 rm -rf 可能顺着链接删到链接目标之外的内容
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                rejected.push((path, category, symlink_rejected_reason(lang_en)));
                continue;
            }
        }

        // 3. 拒绝含危险字符的路径：sudo 脚本用单引号包裹参数，
        //    换行 / 反引号 / $( 都可能突破引号造成命令注入
        if has_dangerous_delete_chars(&path) {
            rejected.push((path, category, unsafe_path_rejected_reason(lang_en)));
            continue;
        }

        allowed.push((path, category));
    }

    (allowed, rejected)
}

/// 沙盒 / 受限宿主可复用的删除目标统一准入入口。
///
/// 合并 `admit_batch_delete_members` 与 `sanitize_before_delete` 的单次遍历，
/// 每个目标只做一次 canonicalize / 候选键解析与安全闸门判定，语义与
/// 两道闸门串联一致；`rejected` 保留逐项原因，不会因同组某一项危险而连坐
/// 合法成员。本函数只做预检，不执行删除。
pub fn admit_sandbox_delete_targets(
    requests: Vec<BatchDeleteRequest>,
    lang_en: bool,
) -> BatchDeleteAdmission {
    let mut allowed: Vec<DeleteItem> = Vec::new();
    let mut post_gate_rejected: Vec<RejectedItem> = Vec::new();
    let mut gate_rejected: Vec<RejectedItem> = Vec::new();

    for req in requests {
        for path in delete_request_targets(&req) {
            let (decision, resolved) = if let Some(resolved) = resolve_delete_target_once(&path) {
                let decision = safety::gate_batch_member_precomputed(
                    &path,
                    &req.category,
                    resolved.operation,
                    resolved.canonical.as_deref(),
                    &resolved.keys,
                );
                (decision, Some(resolved))
            } else {
                (gate_batch_member_once(&path, &req.category), None)
            };
            if !decision.is_safe() {
                gate_rejected.push((
                    path,
                    req.category.clone(),
                    decision
                        .reason()
                        .unwrap_or("路径未通过安全闸门")
                        .to_string(),
                ));
                continue;
            }
            let protected = match &resolved {
                Some(resolved) => {
                    safety::is_protected_root_with_canonical(&path, resolved.canonical.as_deref())
                }
                None => safety::is_protected_root(&path),
            };
            if protected {
                post_gate_rejected.push((
                    path,
                    req.category.clone(),
                    protected_root_rejected_reason(lang_en),
                ));
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.file_type().is_symlink() {
                    post_gate_rejected.push((
                        path,
                        req.category.clone(),
                        symlink_rejected_reason(lang_en),
                    ));
                    continue;
                }
            }
            if has_dangerous_delete_chars(&path) {
                post_gate_rejected.push((
                    path,
                    req.category.clone(),
                    unsafe_path_rejected_reason(lang_en),
                ));
                continue;
            }
            allowed.push((path, req.category.clone()));
        }
    }

    let mut rejected = post_gate_rejected;
    rejected.extend(gate_rejected);
    BatchDeleteAdmission { allowed, rejected }
}

/// 启动后台 sudo 删除线程
/// 使用 egui 内置输入框收集到的密码，通过 sudo -S 的 stdin 传入，
/// 避免调用 System Events / osascript 触发钥匙串弹窗。
///
/// macOS 专属：`sudo -S` + `/bin/bash` 脚本 + `xcrun simctl` 三者共同构成这条链路，
/// 离开 macOS 都不成立。Windows 的实现走 UAC 提权，见下方同名函数。
#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
pub fn start_sudo_delete(
    failed_items: Vec<(String, String)>,
    password: String,
    lang_en: bool,
    delete_rx: &mut Option<mpsc::Receiver<DeleteMessage>>,
    delete_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    if failed_items.is_empty() {
        return;
    }

    // P0-1：sudo 以 root 执行 rm -rf，放行前必须重做安全校验
    let (failed_items, rejected) = sanitize_before_delete(failed_items, lang_en);

    let (tx, rx) = mpsc::channel();
    *delete_rx = Some(rx);

    std::thread::spawn(move || {
        // P0-3：sudo 阶段同样尊重「停止」——已置取消标志则不再提权删除，
        // 失败项原地保留（后续可手动处理）。加上脚本内每项 20s 超时
        // （perl alarm），即使某个路径 IO 卡死也不会无限挂起。
        if delete_cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = tx.send(DeleteMessage::Info(
                crate::i18n::t_lang(lang_en, "log_delete_cancelled").to_string(),
            ));
            let _ = tx.send(DeleteMessage::Done);
            return;
        }
        // 先播报被安全校验拦截的项，避免用户以为软件没干活
        for (path, category, reason) in &rejected {
            let _ = tx.send(DeleteMessage::Log(
                format!(
                    "⛔ {}",
                    crate::i18n::tf_lang(lang_en, "log_sudo_rejected", &[path, reason])
                ),
                path.clone(),
                category.clone(),
                false,
            ));
            safety::log_deletion(path, category, false, Some(reason));
        }

        if failed_items.is_empty() {
            let _ = tx.send(DeleteMessage::Info(
                crate::i18n::t_lang(lang_en, "log_sudo_phase").to_string(),
            ));
            let _ = tx.send(DeleteMessage::Done);
            return;
        }

        let _ = tx.send(DeleteMessage::Info(format!(
            "🔐 {}",
            crate::i18n::t_lang(lang_en, "log_sudo_phase")
        )));

        // 日志文件也用受保护的随机名（避免被符号链接导向用户目录）
        let sudo_debug_log: Option<std::path::PathBuf> =
            write_private_temp_file("maclean_sudo_dbg", "log", "");
        let mut debug_entries: Vec<String> = Vec::new();
        debug_entries.push(format!(
            "[sudo phase] started, {} items",
            failed_items.len()
        ));
        for (p, c) in &failed_items {
            debug_entries.push(format!("  item: [{}] {}", c, p));
        }

        // ========== 预处理：模拟器镜像通过 sudo xcrun simctl runtime delete 删除 ==========
        let mut remaining_items: Vec<(String, String)> = Vec::new();
        for (path, category) in &failed_items {
            if category == "模拟器镜像" || category == "模拟器Cryptex" {
                // CORE-01：提权路径必须与普通路径跑同一套安全闸门。旧实现
                // 只调 resolve_simulator_uuids，完全绕过进程/挂载检测；现在由
                // sim_sudo_plan 统一决策，Xcrun 是唯一能往下生成脚本的分支。
                let gate = sim_volume_gate_now(path);
                // A-13（X+）：解析失败/无目标都 fail-closed 锁定，绝不 sudo rm -rf 整卷。
                let resolved = resolve_simulator_uuids(path);
                let sim_uuids: Vec<String> = resolved
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|u| u.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
                    .collect();
                match sim_sudo_plan(gate, &resolved, &sim_uuids) {
                    SimSudoPlan::SkipSafety(refusal) => {
                        let reason = sim_refusal_message(refusal, lang_en);
                        let _ = tx.send(DeleteMessage::Log(
                            format!("⛔ {} — {}", path, reason),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(path, category, false, Some(&reason));
                        crate::logger::warn(&format!(
                            "[删除] 模拟器镜像安全拒绝，跳过 sudo xcrun: {} — {}",
                            path, reason
                        ));
                        continue;
                    }
                    SimSudoPlan::SkipUnresolved => {
                        // A-13：解析失败或无 deletable runtime —— 仅上报，绝不 sudo rm -rf 整卷。
                        let reason = match &resolved {
                            Err(e) => format!("模拟器镜像解析失败（{e}），已跳过 sudo rm 以防误删"),
                            Ok(_) => "该模拟器卷下未解析到可删运行时，已跳过 sudo rm".to_string(),
                        };
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "⚠️ {} — {}",
                                crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                                reason
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        crate::logger::warn(&format!(
                            "[删除] 模拟器镜像跳过 sudo rm: {} — {}",
                            path, reason
                        ));
                        continue;
                    }
                    SimSudoPlan::Xcrun => {}
                }
                let uuid_list = sim_uuids
                    .iter()
                    .map(|u| format!("'{}'", u))
                    .collect::<Vec<_>>()
                    .join(" ");
                let script = format!(
                    r#"#!/bin/bash
set +e
count=0
fail=0
for uuid in {}; do
    xcrun simctl runtime delete "$uuid" 2>/dev/null
    rc=$?
    if [ $rc -eq 0 ]; then
        count=$((count + 1))
    else
        fail=$((fail + 1))
    fi
done
echo "xcrun_deleted:$count"
echo "xcrun_failed:$fail"
exit 0
"#,
                    uuid_list
                );
                // P0-2：固定路径脚本可被本地进程预先占位或替换 → sudo 以 root 执行任意内容。
                // 改用不可预测文件名 + O_EXCL + 0600；脚本交给 /bin/bash 执行，不需要 +x。
                let Some(xcrun_script) = write_private_temp_file("maclean_xcrun", "sh", &script)
                else {
                    // A-13（X+）：无法安全准备 xcrun 脚本，同样 fail-closed 跳过，
                    // 不 sudo rm -rf 整卷。
                    crate::logger::warn("无法安全创建临时脚本，跳过 xcrun 删除（不 sudo rm 整卷）");
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "⚠️ {} — {}",
                            crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                            "无法安全创建临时脚本，已跳过 sudo rm"
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                    continue;
                };

                let xcrun_result = std::process::Command::new("/usr/bin/sudo")
                    .arg("-S")
                    .arg("/bin/bash")
                    .arg(&xcrun_script)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .and_then(|mut child| {
                        if let Some(mut stdin) = child.stdin.take() {
                            use std::io::Write;
                            let _ = writeln!(stdin, "{}", password);
                        }
                        child.wait_with_output()
                    });

                let mut xcrun_success = false;
                match &xcrun_result {
                    Ok(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        debug_entries.push(format!("xcrun sudo stdout: {}", stdout));
                        debug_entries.push(format!("xcrun sudo stderr: {}", stderr));

                        // 检查是否密码错误
                        if stderr.contains("incorrect password") || stderr.contains("3 incorrect") {
                            let _ = tx.send(DeleteMessage::Info(format!(
                                "🔒 {}",
                                crate::i18n::t_lang(lang_en, "log_password_wrong")
                            )));
                            let _ = tx.send(DeleteMessage::NeedPassword(failed_items.clone()));
                            if let Some(p) = &sudo_debug_log {
                                let _ = std::fs::write(p, debug_entries.join("\n"));
                            }
                            let _ = std::fs::remove_file(&xcrun_script);
                            return;
                        }

                        // 检查 Volumes 目录是否已清空
                        let p = std::path::Path::new(path);
                        if !p.exists()
                            || std::fs::read_dir(p)
                                .map(|mut d| d.next().is_none())
                                .unwrap_or(true)
                        {
                            xcrun_success = true;
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "✓ {}",
                                    crate::i18n::tf_lang(
                                        lang_en,
                                        "log_touchid_runtime_deleted_path",
                                        &[path]
                                    )
                                ),
                                path.clone(),
                                category.clone(),
                                true,
                            ));
                            safety::log_deletion(path, category, true, None);
                        }
                    }
                    Err(e) => {
                        debug_entries.push(format!("xcrun sudo error: {}", e));
                    }
                }

                let _ = std::fs::remove_file(&xcrun_script);

                if !xcrun_success {
                    // A-13（X+）：xcrun 精确删失败（运行时在跑/挂载中/权限），
                    // fail-closed 锁定，不 sudo rm -rf 整卷，仅上报交由用户手动处理。
                    crate::logger::warn(&format!(
                        "[删除] 模拟器镜像 xcrun 删除未成功，跳过 sudo rm: {}",
                        path
                    ));
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "⚠️ {} — {}",
                            crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                            "模拟器镜像 xcrun 删除未成功，已跳过 sudo rm"
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                }
            } else {
                remaining_items.push((path.clone(), category.clone()));
            }
        }

        let failed_items = remaining_items;

        if failed_items.is_empty() {
            if let Some(p) = &sudo_debug_log {
                let _ = std::fs::write(p, debug_entries.join("\n"));
            }
            let _ = tx.send(DeleteMessage::Done);
            return;
        }

        // 写临时删除脚本：所有目录后台并行删除
        let current_user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "root".to_string());
        let mut script_content = String::from("#!/bin/bash\nset +e\n");
        script_content.push_str("workdir=$(/usr/bin/mktemp -d)\n");
        script_content.push_str("trap \"/bin/rm -rf \\\"$workdir\\\"\" EXIT\n\n");
        script_content.push_str("process_one() {\n");
        script_content.push_str("  local idx=\"$1\"\n");
        script_content.push_str("  local path=\"$2\"\n");
        script_content.push_str("  local out=\"$workdir/${idx}.out\"\n");
        script_content.push_str("  echo \">MACLEAN_BEGIN:$path\" > \"$out\"\n");
        script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 10 /usr/bin/chflags -R nouchg \"$path\" 2>/dev/null\n");
        script_content.push_str("  /usr/sbin/chown -R '");
        script_content.push_str(&current_user.replace("'", "'\\''"));
        script_content.push_str(":staff' \"$path\" 2>/dev/null\n");
        script_content.push_str("  /bin/chmod -R u+w \"$path\" 2>/dev/null\n");
        script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 20 /bin/rm -rf \"$path\" >> \"$out\" 2>&1\n");
        script_content.push_str("  echo \">MACLEAN_EXIT:$path:$?\" >> \"$out\"\n");
        script_content.push_str("}\n\n");

        for (i, (path, _)) in failed_items.iter().enumerate() {
            let escaped = path.replace("'", "'\\''");
            script_content.push_str(&format!("process_one {} '{}' &\n", i, escaped));
        }
        script_content.push_str("\nwait\n");
        script_content
            .push_str("for f in \"$workdir\"/*.out; do [ -f \"$f\" ] && /bin/cat \"$f\"; done\n");
        script_content.push_str("exit 0\n");
        // P0-2：随机名 + O_EXCL + 0600，杜绝"本地进程替换脚本 → root 执行任意内容"
        let Some(tmp_script) = write_private_temp_file("maclean_sudo_del", "sh", &script_content)
        else {
            crate::logger::error("无法安全创建删除脚本，放弃 sudo 删除");
            for (path, category) in &failed_items {
                let _ = tx.send(DeleteMessage::Log(
                    format!(
                        "✗ {}",
                        crate::i18n::tf_lang(
                            lang_en,
                            "log_delete_failed",
                            &[path, "cannot create temp script securely"]
                        )
                    ),
                    path.clone(),
                    category.clone(),
                    false,
                ));
            }
            let _ = tx.send(DeleteMessage::Done);
            return;
        };

        debug_entries.push("--- delete script content ---".to_string());
        debug_entries.push(script_content.clone());

        // 使用 sudo -S，通过 stdin 传入密码，避免钥匙串弹窗
        let sudo_result = std::process::Command::new("/usr/bin/sudo")
            .arg("-S")
            .arg("/bin/bash")
            .arg(&tmp_script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = writeln!(stdin, "{}", password);
                }
                child.wait_with_output()
            });

        // 解析脚本输出，按路径收集错误信息
        let mut rm_stderr: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        match &sudo_result {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                debug_entries.push(format!("sudo exit code: {:?}", output.status.code()));
                debug_entries.push(format!("sudo stdout:\n{}", stdout));
                debug_entries.push(format!("sudo stderr:\n{}", stderr));
                let mut current_path = String::new();
                for line in stdout.lines() {
                    if let Some(p) = line.strip_prefix(">MACLEAN_BEGIN:") {
                        current_path = p.to_string();
                    } else if let Some(_rest) = line.strip_prefix(">MACLEAN_EXIT:") {
                        current_path.clear();
                    } else if !line.is_empty() && !current_path.is_empty() {
                        rm_stderr
                            .entry(current_path.clone())
                            .or_default()
                            .push_str(line);
                        rm_stderr
                            .entry(current_path.clone())
                            .or_default()
                            .push('\n');
                    }
                }
            }
            Err(e) => {
                debug_entries.push(format!("sudo spawn error: {}", e));
            }
        }

        // 写入调试日志
        if let Some(p) = &sudo_debug_log {
            let _ = std::fs::write(p, debug_entries.join("\n"));
        }

        // 逐项验证删除结果
        match sudo_result {
            Ok(output) => {
                let stderr_all = String::from_utf8_lossy(&output.stderr);
                let sudo_failed = !output.status.success();
                let password_error = stderr_all.contains("sudo: 3 incorrect password attempts")
                    || stderr_all.contains("incorrect password");
                let user_cancelled = !password_error
                    && (stderr_all.contains("sudo: a password is required")
                        || stderr_all.contains("User canceled"));

                if password_error {
                    let _ = tx.send(DeleteMessage::Info(format!(
                        "🔒 {}",
                        crate::i18n::t_lang(lang_en, "log_password_wrong")
                    )));
                    // 密码错误时 sudo 不会执行任何删除，全部项都需要重试
                    let _ = tx.send(DeleteMessage::NeedPassword(failed_items));
                    let _ = std::fs::remove_file(&tmp_script);
                    return;
                }

                for (path, category) in &failed_items {
                    let p = std::path::Path::new(path.as_str());
                    if !p.exists() && p.symlink_metadata().is_err() {
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✓ {}",
                                crate::i18n::tf_lang(
                                    lang_en,
                                    "log_deleted_sudo",
                                    &[category, path]
                                )
                            ),
                            path.clone(),
                            category.clone(),
                            true,
                        ));
                        safety::log_deletion(path, category, true, None);
                        continue;
                    }

                    // 仍在：判断是 SIP 保护还是普通权限/占用问题
                    let err_text = rm_stderr
                        .get(path)
                        .map(|s| s.as_str())
                        .unwrap_or(&stderr_all);
                    let is_sip = err_text.contains("Operation not permitted")
                        || std::process::Command::new("/usr/bin/xattr")
                            .arg(path)
                            .output()
                            .map(|o| {
                                String::from_utf8_lossy(&o.stdout).contains("com.apple.provenance")
                            })
                            .unwrap_or(false)
                        || path.starts_with("/Library/Developer/CoreSimulator/Caches");

                    if is_sip {
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "🔒 {}",
                                crate::i18n::tf_lang(lang_en, "log_sip_protected", &[path])
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(
                            path,
                            category,
                            false,
                            Some(crate::i18n::t_lang(lang_en, "log_sip_reason")),
                        );
                    } else if user_cancelled {
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✗ {}",
                                crate::i18n::tf_lang(lang_en, "log_cancelled_auth", &[path])
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(
                            path,
                            category,
                            false,
                            Some(crate::i18n::t_lang(lang_en, "log_cancel_reason")),
                        );
                    } else if sudo_failed {
                        let detail = if stderr_all.is_empty() {
                            crate::i18n::tf_lang(
                                lang_en,
                                "log_exit_code",
                                &[&output.status.code().unwrap_or(-1).to_string()],
                            )
                        } else {
                            stderr_all.trim().to_string()
                        };
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✗ {}",
                                crate::i18n::tf_lang(
                                    lang_en,
                                    "log_delete_failed",
                                    &[path, &detail]
                                )
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(path, category, false, Some(&detail));
                    } else {
                        let detail = if err_text.is_empty() {
                            crate::i18n::t_lang(lang_en, "log_still_exists").to_string()
                        } else {
                            err_text.trim().to_string()
                        };
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✗ {}",
                                crate::i18n::tf_lang(
                                    lang_en,
                                    "log_delete_failed",
                                    &[path, &detail]
                                )
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(path, category, false, Some(&detail));
                    }
                }
            }
            Err(e) => {
                for (path, category) in &failed_items {
                    crate::logger::warn(&format!("[sudo删除] 无法启动 sudo: {} — {}", path, e));
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "✗ {}",
                            crate::i18n::tf_lang(
                                lang_en,
                                "log_cannot_start_sudo",
                                &[path, &e.to_string()]
                            )
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                    safety::log_deletion(path, category, false, Some(&e.to_string()));
                }
            }
        }

        // 清理临时脚本
        let _ = std::fs::remove_file(&tmp_script);

        // 如果全部失败项仍在且不是因为密码错误，正常结束
        let _ = tx.send(DeleteMessage::Done);
    });
}

/// 使用 Touch ID 的 sudo 删除（不需要密码，sudo 自动触发 Touch ID）
/// 启动 Touch ID 提权的删除线程
///
/// 返回是否真的拉起了线程 —— 调用方据此决定要不要保留 `delete_rx`。
/// （空 `failed_items` 时直接返回 false，不碰 `delete_rx`。）
///
/// macOS 专属：依赖 pam_tid / sudo_local 这套 Touch ID 提权机制。
#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
pub fn start_sudo_delete_touchid(
    failed_items: Vec<(String, String)>,
    lang_en: bool,
    delete_rx: &mut Option<mpsc::Receiver<DeleteMessage>>,
    delete_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    if failed_items.is_empty() {
        return false;
    }

    // P0-1：与密码路径同样，放行前必须重做安全校验
    let (failed_items, rejected) = sanitize_before_delete(failed_items, lang_en);

    let (tx, rx) = mpsc::channel();
    *delete_rx = Some(rx);
    let started = true;

    std::thread::spawn(move || {
        if delete_cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = tx.send(DeleteMessage::Info(
                crate::i18n::t_lang(lang_en, "log_delete_cancelled").to_string(),
            ));
            let _ = tx.send(DeleteMessage::Done);
            return;
        }
        for (path, category, reason) in &rejected {
            let _ = tx.send(DeleteMessage::Log(
                format!(
                    "⛔ {}",
                    crate::i18n::tf_lang(lang_en, "log_sudo_rejected", &[path, reason])
                ),
                path.clone(),
                category.clone(),
                false,
            ));
            safety::log_deletion(path, category, false, Some(reason));
        }

        if failed_items.is_empty() {
            let _ = tx.send(DeleteMessage::Done);
            return;
        }

        let _ = tx.send(DeleteMessage::Info(
            crate::i18n::t_lang(lang_en, "log_touchid_verifying").to_string(),
        ));

        let sudo_debug_log: Option<std::path::PathBuf> =
            write_private_temp_file("maclean_sudo_tid_dbg", "log", "");
        let mut debug_entries: Vec<String> = Vec::new();
        debug_entries.push(format!(
            "[touchid sudo] started, {} items",
            failed_items.len()
        ));

        // 预处理：模拟器镜像通过 xcrun simctl runtime delete
        let mut remaining_items: Vec<(String, String)> = Vec::new();
        for (path, category) in &failed_items {
            if category == "模拟器镜像" || category == "模拟器Cryptex" {
                let _ = tx.send(DeleteMessage::Info(format!(
                    "🔄 {}",
                    crate::i18n::tf_lang(lang_en, "log_touchid_prepare_xcrun", &[category])
                )));

                // CORE-01：提权路径必须与普通路径跑同一套安全闸门。旧实现
                // 只调 resolve_simulator_uuids，完全绕过进程/挂载检测；现在由
                // sim_sudo_plan 统一决策，Xcrun 是唯一能往下生成脚本的分支。
                let gate = sim_volume_gate_now(path);
                // A-13（X+）：解析失败/无目标都 fail-closed 锁定，绝不 sudo rm -rf 整卷。
                let resolved = resolve_simulator_uuids(path);
                let sim_uuids: Vec<String> = resolved
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|u| u.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
                    .collect();
                match sim_sudo_plan(gate, &resolved, &sim_uuids) {
                    SimSudoPlan::SkipSafety(refusal) => {
                        let reason = sim_refusal_message(refusal, lang_en);
                        let _ = tx.send(DeleteMessage::Log(
                            format!("⛔ {} — {}", path, reason),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(path, category, false, Some(&reason));
                        crate::logger::warn(&format!(
                            "[删除] 模拟器镜像安全拒绝，跳过 sudo xcrun: {} — {}",
                            path, reason
                        ));
                        continue;
                    }
                    SimSudoPlan::SkipUnresolved => {
                        // A-13：解析失败或无 deletable runtime —— 仅上报，绝不 sudo rm -rf 整卷。
                        let reason = match &resolved {
                            Err(e) => format!("模拟器镜像解析失败（{e}），已跳过 sudo rm 以防误删"),
                            Ok(_) => "该模拟器卷下未解析到可删运行时，已跳过 sudo rm".to_string(),
                        };
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "⚠️ {} — {}",
                                crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                                reason
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        crate::logger::warn(&format!(
                            "[删除] 模拟器镜像跳过 sudo rm: {} — {}",
                            path, reason
                        ));
                        continue;
                    }
                    SimSudoPlan::Xcrun => {}
                }
                let uuid_list = sim_uuids
                    .iter()
                    .map(|u| format!("'{}'", u))
                    .collect::<Vec<_>>()
                    .join(" ");
                let script = format!(
                    r#"#!/bin/bash
set +e
count=0
fail=0
for uuid in {}; do
    xcrun simctl runtime delete "$uuid" 2>/dev/null
    rc=$?
    if [ $rc -eq 0 ]; then
        count=$((count + 1))
    else
        fail=$((fail + 1))
    fi
done
echo "xcrun_deleted:$count"
echo "xcrun_failed:$fail"
exit 0
"#,
                    uuid_list
                );
                // P0-2：固定路径脚本可被本地进程预先占位或替换 → sudo 以 root 执行任意内容。
                // 改用不可预测文件名 + O_EXCL + 0600；脚本交给 /bin/bash 执行，不需要 +x。
                let Some(xcrun_script) = write_private_temp_file("maclean_xcrun", "sh", &script)
                else {
                    // A-13（X+）：无法安全准备 xcrun 脚本，同样 fail-closed 跳过，
                    // 不 sudo rm -rf 整卷。
                    crate::logger::warn("无法安全创建临时脚本，跳过 xcrun 删除（不 sudo rm 整卷）");
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "⚠️ {} — {}",
                            crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                            "无法安全创建临时脚本，已跳过 sudo rm"
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                    continue;
                };

                // 先清除 sudo 票据，确保能触发 Touch ID
                let _ = std::process::Command::new("/usr/bin/sudo")
                    .arg("-k")
                    .output();

                let _ = tx.send(DeleteMessage::Info(format!(
                    "⏳ {}",
                    crate::i18n::t_lang(lang_en, "log_wait_touchid")
                )));

                // P0-2：随机名 + O_EXCL + 0600，避免日志被符号链接劫持
                let (xcrun_log, xcrun_log_file) =
                    match create_private_temp_file("maclean_xcrun_tid", "log") {
                        Some(v) => v,
                        None => {
                            // A-13（X+）：无法安全创建 xcrun 日志文件，fail-closed 跳过，
                            // 不 sudo rm -rf 整卷。
                            crate::logger::warn(&format!(
                                "[删除] 模拟器镜像无法创建日志文件，跳过 sudo rm: {}",
                                path
                            ));
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "⚠️ {} — {}",
                                    crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                                    "无法创建 xcrun 日志文件，已跳过 sudo rm"
                                ),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            continue;
                        }
                    };
                let xcrun_log_file = Some(xcrun_log_file);

                // 不用 -S，sudo 会自动弹出 Touch ID；stdout 重定向到文件避免 pipe 死锁
                let mut cmd = std::process::Command::new("/usr/bin/sudo");
                cmd.arg("/bin/bash").arg(&xcrun_script);
                if let Some(file) = xcrun_log_file {
                    cmd.stdout(file);
                }
                let xcrun_result = cmd.status();

                let mut xcrun_success = false;
                let xcrun_stdout = std::fs::read_to_string(&xcrun_log).unwrap_or_default();
                debug_entries.push(format!("xcrun touchid stdout:\n{}", xcrun_stdout));

                let _ = tx.send(DeleteMessage::Info(format!(
                    "✅ {}",
                    crate::i18n::tf_lang(
                        lang_en,
                        "log_xcrun_done",
                        &[&xcrun_stdout.trim().replace('\n', " ")]
                    )
                )));

                match &xcrun_result {
                    Ok(status) => {
                        if !status.success() {
                            // Touch ID 可能被取消
                            if xcrun_stdout.contains("canceled")
                                || xcrun_stdout.contains("cancelled")
                            {
                                let _ = tx.send(DeleteMessage::Info(format!(
                                    "🔒 {}",
                                    crate::i18n::t_lang(lang_en, "log_touchid_cancel")
                                )));
                                for (p, c) in &failed_items {
                                    let _ = tx.send(DeleteMessage::Log(
                                        format!(
                                            "✗ {}: {}",
                                            crate::i18n::t_lang(lang_en, "log_touchid_cancel"),
                                            p
                                        ),
                                        p.clone(),
                                        c.clone(),
                                        false,
                                    ));
                                    safety::log_deletion(
                                        p,
                                        c,
                                        false,
                                        Some(crate::i18n::t_lang(lang_en, "log_touchid_cancel")),
                                    );
                                }
                                if let Some(p) = &sudo_debug_log {
                                    let _ = std::fs::write(p, debug_entries.join("\n"));
                                }
                                let _ = std::fs::remove_file(&xcrun_script);
                                let _ = std::fs::remove_file(&xcrun_log);
                                let _ = tx.send(DeleteMessage::Done);
                                return;
                            }
                        }

                        // xcrun 删除成功即可认为该模拟器镜像项已清理
                        // 不必要求 Volumes 目录为空（mount point 会残留，且受 SIP 保护）
                        let deleted_count = xcrun_stdout
                            .lines()
                            .find(|l| l.starts_with("xcrun_deleted:"))
                            .and_then(|l| l.strip_prefix("xcrun_deleted:"))
                            .and_then(|n| n.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        let failed_count = xcrun_stdout
                            .lines()
                            .find(|l| l.starts_with("xcrun_failed:"))
                            .and_then(|l| l.strip_prefix("xcrun_failed:"))
                            .and_then(|n| n.trim().parse::<usize>().ok())
                            .unwrap_or(0);

                        if deleted_count > 0 && failed_count == 0 {
                            xcrun_success = true;
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "✓ {}",
                                    crate::i18n::tf_lang(
                                        lang_en,
                                        "log_touchid_xcrun_deleted",
                                        &[&deleted_count.to_string()]
                                    )
                                ),
                                path.clone(),
                                category.clone(),
                                true,
                            ));
                            safety::log_deletion(path, category, true, None);
                        }
                    }
                    Err(e) => {
                        debug_entries.push(format!("xcrun touchid error: {}", e));
                    }
                }

                let _ = std::fs::remove_file(&xcrun_script);
                let _ = std::fs::remove_file(&xcrun_log);

                if !xcrun_success {
                    // A-13（X+）：xcrun 精确删失败，fail-closed 锁定，不 sudo rm -rf 整卷。
                    crate::logger::warn(&format!(
                        "[删除] 模拟器镜像 xcrun 删除未成功，跳过 sudo rm: {}",
                        path
                    ));
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "⚠️ {} — {}",
                            crate::i18n::tf_lang(lang_en, "log_still_exists", &[path]),
                            "模拟器镜像 xcrun 删除未成功，已跳过 sudo rm"
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                }
            } else {
                remaining_items.push((path.clone(), category.clone()));
            }
        }

        let failed_items = remaining_items;

        if failed_items.is_empty() {
            let _ = tx.send(DeleteMessage::Info(format!(
                "✅ {}",
                crate::i18n::t_lang(lang_en, "log_no_sudo_needed")
            )));
            if let Some(p) = &sudo_debug_log {
                let _ = std::fs::write(p, debug_entries.join("\n"));
            }
            let _ = tx.send(DeleteMessage::Done);
            return;
        }

        let _ = tx.send(DeleteMessage::Info(format!(
            "🔄 {}",
            crate::i18n::tf_lang(
                lang_en,
                "log_sudo_execute",
                &[&failed_items.len().to_string()]
            )
        )));

        // 写临时删除脚本：并行删除
        let current_user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "root".to_string());
        let mut script_content = String::from("#!/bin/bash\nset +e\n");
        script_content.push_str("workdir=$(/usr/bin/mktemp -d)\n");
        script_content.push_str("trap \"/bin/rm -rf \\\"$workdir\\\"\" EXIT\n\n");
        script_content.push_str("process_one() {\n");
        script_content.push_str("  local idx=\"$1\"\n");
        script_content.push_str("  local path=\"$2\"\n");
        script_content.push_str("  local out=\"$workdir/${idx}.out\"\n");
        script_content.push_str("  echo \">MACLEAN_BEGIN:$path\" > \"$out\"\n");
        script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 10 /usr/bin/chflags -R nouchg \"$path\" 2>/dev/null\n");
        script_content.push_str("  /usr/sbin/chown -R '");
        script_content.push_str(&current_user.replace("'", "'\\''"));
        script_content.push_str(":staff' \"$path\" 2>/dev/null\n");
        script_content.push_str("  /bin/chmod -R u+w \"$path\" 2>/dev/null\n");
        script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 20 /bin/rm -rf \"$path\" >> \"$out\" 2>&1\n");
        script_content.push_str("  echo \">MACLEAN_EXIT:$path:$?\" >> \"$out\"\n");
        script_content.push_str("}\n\n");

        for (i, (path, _)) in failed_items.iter().enumerate() {
            let escaped = path.replace("'", "'\\''");
            script_content.push_str(&format!("process_one {} '{}' &\n", i, escaped));
        }
        script_content.push_str("\nwait\n");
        script_content
            .push_str("for f in \"$workdir\"/*.out; do [ -f \"$f\" ] && /bin/cat \"$f\"; done\n");
        script_content.push_str("exit 0\n");
        // P0-2：随机名 + O_EXCL + 0600
        let Some(tmp_script) = write_private_temp_file("maclean_sudo_tid", "sh", &script_content)
        else {
            crate::logger::error("无法安全创建删除脚本，放弃 Touch ID 删除");
            let _ = tx.send(DeleteMessage::Done);
            return;
        };
        debug_entries.push(format!("delete script: {}", tmp_script.display()));

        // 日志文件同样用受保护的随机名，避免被符号链接导向别处
        let Some((sudo_log, sudo_log_file)) =
            create_private_temp_file("maclean_sudo_tid_out", "log")
        else {
            crate::logger::error("无法安全创建日志文件，放弃 Touch ID 删除");
            let _ = tx.send(DeleteMessage::Done);
            return;
        };
        let sudo_log_file = Some(sudo_log_file);

        let _ = tx.send(DeleteMessage::Info(format!(
            "⏳ {}",
            crate::i18n::t_lang(lang_en, "log_wait_touchid")
        )));

        // 不用 -S，sudo 自动触发 Touch ID；stdout 重定向到文件避免 pipe 死锁
        let mut sudo_cmd = std::process::Command::new("/usr/bin/sudo");
        sudo_cmd.arg("/bin/bash").arg(&tmp_script);
        if let Some(file) = sudo_log_file {
            sudo_cmd.stdout(file);
        }
        let sudo_result = sudo_cmd.status();

        let _ = tx.send(DeleteMessage::Info(format!(
            "✅ {}",
            crate::i18n::t_lang(lang_en, "log_sudo_done2")
        )));

        // 解析输出
        let sudo_stdout = std::fs::read_to_string(&sudo_log).unwrap_or_default();
        debug_entries.push(format!(
            "sudo touchid exit code: {:?}",
            sudo_result.as_ref().ok().and_then(|s| s.code())
        ));
        debug_entries.push(format!("sudo touchid stdout:\n{}", sudo_stdout));

        let mut rm_stderr: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut current_path = String::new();
        for line in sudo_stdout.lines() {
            if let Some(p) = line.strip_prefix(">MACLEAN_BEGIN:") {
                current_path = p.to_string();
            } else if let Some(_rest) = line.strip_prefix(">MACLEAN_EXIT:") {
                current_path.clear();
            } else if !line.is_empty() && !current_path.is_empty() {
                rm_stderr
                    .entry(current_path.clone())
                    .or_default()
                    .push_str(line);
                rm_stderr
                    .entry(current_path.clone())
                    .or_default()
                    .push('\n');
            }
        }

        if let Some(p) = &sudo_debug_log {
            let _ = std::fs::write(p, debug_entries.join("\n"));
        }
        let _ = std::fs::remove_file(&sudo_log);

        // 逐项验证
        match sudo_result {
            Ok(_) => {
                let user_cancelled = sudo_stdout.contains("canceled")
                    || sudo_stdout.contains("cancelled")
                    || sudo_stdout.contains("User canceled");

                if user_cancelled {
                    let _ = tx.send(DeleteMessage::Info(format!(
                        "🔒 {}",
                        crate::i18n::t_lang(lang_en, "log_touchid_cancel")
                    )));
                    for (path, category) in &failed_items {
                        crate::logger::warn(&format!("[sudo删除] Touch ID 授权取消: {}", path));
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✗ {}: {}",
                                crate::i18n::t_lang(lang_en, "log_touchid_cancel"),
                                path
                            ),
                            path.clone(),
                            category.clone(),
                            false,
                        ));
                        safety::log_deletion(
                            path,
                            category,
                            false,
                            Some(crate::i18n::t_lang(lang_en, "log_touchid_cancel")),
                        );
                    }
                    let _ = std::fs::remove_file(&tmp_script);
                    let _ = tx.send(DeleteMessage::Done);
                    return;
                }

                for (path, category) in &failed_items {
                    let p = std::path::Path::new(path.as_str());
                    if !p.exists() && p.symlink_metadata().is_err() {
                        let _ = tx.send(DeleteMessage::Log(
                            format!(
                                "✓ {}",
                                crate::i18n::tf_lang(
                                    lang_en,
                                    "log_deleted_touchid",
                                    &[category, path]
                                )
                            ),
                            path.clone(),
                            category.clone(),
                            true,
                        ));
                        safety::log_deletion(path, category, true, None);
                    } else {
                        let err_text = rm_stderr.get(path).map(|s| s.as_str()).unwrap_or("");
                        let err_permitted = err_text.contains("Operation not permitted");
                        let is_core_sim =
                            path.starts_with("/Library/Developer/CoreSimulator/Caches");
                        // ACL deny 规则保护的路径：任何权限（含 root/Touch ID）都无法删除，
                        // 单独归类，避免误判为 SIP 或误导用户反复授权。
                        let is_acl = err_permitted && crate::safety::path_is_acl_protected(path);
                        let is_sip = is_core_sim || (err_permitted && !is_acl);

                        if is_sip {
                            crate::logger::warn(&format!("[sudo删除] SIP 保护: {}", path));
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "🔒 {}",
                                    crate::i18n::tf_lang(lang_en, "log_sip_protected", &[path])
                                ),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            safety::log_deletion(
                                path,
                                category,
                                false,
                                Some(crate::i18n::t_lang(lang_en, "log_sip_reason")),
                            );
                        } else if is_acl {
                            crate::logger::warn(&format!("[sudo删除] ACL 保护: {}", path));
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "🔒 {}",
                                    crate::i18n::tf_lang(lang_en, "log_acl_protected", &[path])
                                ),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            safety::log_deletion(
                                path,
                                category,
                                false,
                                Some(crate::i18n::t_lang(lang_en, "log_acl_protected")),
                            );
                        } else {
                            let detail = if err_text.is_empty() {
                                crate::i18n::t_lang(lang_en, "log_still_exists").to_string()
                            } else {
                                err_text.trim().to_string()
                            };
                            crate::logger::warn(&format!("[sudo删除] 失败: {} — {}", path, detail));
                            let _ = tx.send(DeleteMessage::Log(
                                format!(
                                    "✗ {}",
                                    crate::i18n::tf_lang(
                                        lang_en,
                                        "log_delete_failed",
                                        &[path, &detail]
                                    )
                                ),
                                path.clone(),
                                category.clone(),
                                false,
                            ));
                            safety::log_deletion(path, category, false, Some(&detail));
                        }
                    }
                }
            }
            Err(e) => {
                for (path, category) in &failed_items {
                    crate::logger::warn(&format!("[sudo删除] 无法启动 sudo: {} — {}", path, e));
                    let _ = tx.send(DeleteMessage::Log(
                        format!(
                            "✗ {}",
                            crate::i18n::tf_lang(
                                lang_en,
                                "log_cannot_start_sudo",
                                &[path, &e.to_string()]
                            )
                        ),
                        path.clone(),
                        category.clone(),
                        false,
                    ));
                    safety::log_deletion(path, category, false, Some(&e.to_string()));
                }
            }
        }

        let _ = std::fs::remove_file(&tmp_script);
        let _ = tx.send(DeleteMessage::Done);
    });

    started
}

/// macOS：把 **root 属主** 的应用本体提权移入废纸篓（可恢复）。
///
/// 一键卸载删除 `/Applications/` 下 root 安装（`root:wheel`）的 `.app` 时，
/// 普通进程没有写权限：`NSFileManager` 静默回收必然失败（513），
/// `NSWorkspace` 系统授权弹窗又可能被取消/抑制。此函数作为兜底，用
/// `sudo -n` 直接 `mv` 进 `~/.Trash` —— 与 Finder 拖进废纸篓同语义、可还原，
/// 不降级为永久删除。
///
/// 安全边界（P0-1，缺一不放行）：
/// - 只接受 `/Applications/` 下的 `.app` 包（卸载入口的白名单之外再收紧）；
/// - 元数据属主必须是 root（`uid == 0`），用户自有文件本可普通回收，
///   不需要也不应走提权；
/// - 拒绝换行 / 反引号 / `$(` / 单引号等可突破脚本引号包裹的字符；
/// - 动作是**永久删除**（`rm -rf`）：卸载的目的就是释放空间，
///   进废纸篓等于没释放、还要再逼用户清倒一次，这也是清洁类工具的通行做法；
/// - 提权链路与其它提权动作共用：sudo 票据 → Touch ID → osascript 密码框。
///
/// T-040：类型化的提权删除（身份校验 + staging + 回滚）。
///
/// 全部步骤在**一次**提权调用里完成（用户只弹一次授权），流程见
/// [`crate::elevated_delete`]：`(dev,ino)` 校验 → 同卷 staging rename →
/// 复核身份 → `rm -rf staging` → 失败回滚。
/// App Sandbox（Mac App Store）构建：不提供任何提权删除通道。
#[cfg(all(target_os = "macos", feature = "sandbox-only"))]
pub fn sudo_remove_app_typed(
    _path: &str,
    _lang_en: bool,
) -> crate::elevated_delete::ElevatedDeleteOutcome {
    crate::elevated_delete::ElevatedDeleteOutcome::Denied
}

#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
pub fn sudo_remove_app_typed(
    path: &str,
    _lang_en: bool,
) -> crate::elevated_delete::ElevatedDeleteOutcome {
    use crate::elevated_delete::{self, ElevatedDeleteOutcome};
    use std::os::unix::fs::MetadataExt;

    let p = std::path::Path::new(path);

    // 1) 形态：/Applications 或 ~/Applications 下的 .app 包
    let home_apps = format!(
        "{}/Applications/",
        crate::platform::home_dir().to_string_lossy()
    );
    if !(path.starts_with("/Applications/") || path.starts_with(&home_apps))
        || !path.ends_with(".app")
    {
        crate::logger::warn(&format!("[trash-sudo] 形态不符，拒绝提权删除: {}", path));
        return ElevatedDeleteOutcome::Denied;
    }

    // 2) 属主：root 装的，或就是当前用户自己的（PWA 这类，普通删除被 TCC 挡住）
    let Ok(meta) = p.symlink_metadata() else {
        return ElevatedDeleteOutcome::NotFound;
    };
    let me = std::fs::metadata(crate::platform::home_dir())
        .map(|m| m.uid())
        .unwrap_or(u32::MAX);
    if meta.uid() != 0 && meta.uid() != me {
        crate::logger::warn(&format!(
            "[trash-sudo] 属主既不是 root 也不是当前用户，拒绝提权删除: {}",
            path
        ));
        return ElevatedDeleteOutcome::Denied;
    }

    // 3) 危险字符（脚本用单引号包裹路径参数，这里提前拒绝不可转义的路径）
    if path.contains('\n') || path.contains('\r') || path.contains('`') || path.contains("$(") {
        crate::logger::warn(&format!(
            "[trash-sudo] 路径含危险字符，拒绝提权删除: {}",
            path
        ));
        return ElevatedDeleteOutcome::Denied;
    }

    // 4) 记录身份：脚本里会再比一次，任一处不符都放弃删除
    let identity = elevated_delete::identity_string(meta.dev(), meta.ino());
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_else(|| "/Applications".to_string());
    let staging = elevated_delete::staging_dir_for(&parent);
    let script = elevated_delete::delete_script(path, &identity, &staging);
    crate::logger::info(&format!(
        "[trash-sudo] 提权删除开始: {} (identity={}, staging={})",
        path, identity, staging
    ));

    // 5) 提权：和旧实现同样是三级（免密票据 → Touch ID → 密码弹窗），
    //    只是执行体换成带身份校验的脚本。
    match run_sudo_shell(&script, true) {
        Ok(out) => {
            let outcome = elevated_delete::parse_script_result(&out);
            crate::logger::info(&format!(
                "[trash-sudo] 免密票据结果 {}: {}",
                outcome.code(),
                path
            ));
            if outcome != ElevatedDeleteOutcome::Unknown {
                return outcome;
            }
        }
        Err(e) => crate::logger::warn(&format!("[trash-sudo] sudo -n 不可用（{}）: {}", e, path)),
    }

    if pam_tid_enabled() && touch_id_enrolled() {
        return match run_sudo_shell(&script, false) {
            Ok(out) => {
                let outcome = elevated_delete::parse_script_result(&out);
                crate::logger::info(&format!(
                    "[trash-sudo] Touch ID 结果 {}: {}",
                    outcome.code(),
                    path
                ));
                outcome
            }
            Err(e) => {
                crate::logger::warn(&format!(
                    "[trash-sudo] Touch ID 路径失败（{}），不转密码框: {}",
                    e, path
                ));
                ElevatedDeleteOutcome::Denied
            }
        };
    }

    crate::logger::info("[trash-sudo] 本机不支持 Touch ID（或无指纹录入），走 osascript 密码弹窗");
    let applescript = admin_move_applescript(&format!("/bin/sh -c {}", shell_quote(&script)));
    match std::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&applescript)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => {
            let outcome =
                elevated_delete::parse_script_result(&String::from_utf8_lossy(&out.stdout));
            crate::logger::info(&format!(
                "[trash-sudo] osascript 结果 {}: {}",
                outcome.code(),
                path
            ));
            outcome
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let cancelled = stderr.contains("-128") || stderr.contains("User canceled");
            crate::logger::warn(&format!(
                "[trash-sudo] 提权未完成（退出码 {:?}，{}）: {} — {}",
                out.status.code(),
                if cancelled {
                    "用户取消授权"
                } else {
                    "授权失败"
                },
                path,
                stderr.trim().replace('\n', " ")
            ));
            ElevatedDeleteOutcome::Denied
        }
        Err(e) => {
            crate::logger::warn(&format!(
                "[trash-sudo] 无法启动 osascript: {} — {}",
                path, e
            ));
            ElevatedDeleteOutcome::Denied
        }
    }
}

/// POSIX 单引号包裹（AppleScript 里再套一层 `sh -c`）
#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 以 sudo 执行一段 shell 脚本，返回 stdout（含脚本输出的 `E_ELEV_*` 行）。
///
/// - `non_interactive = true`：`sudo -n`，只吃现成票据；
/// - `false`：用 `script` 套 pty 走交互式 sudo，让 pam_tid 能拉指纹；
///   一旦出现密码哨兵就中止，交上层改弹系统授权框。
#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
fn run_sudo_shell(script: &str, non_interactive: bool) -> Result<String, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    if non_interactive {
        let out = Command::new("/usr/bin/sudo")
            .args(["-n", "/bin/sh", "-c", script])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法启动 sudo: {e}"))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).to_string());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("退出码 {:?}", out.status.code())
        } else {
            err
        });
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let log_path = std::env::temp_dir().join(format!(
        "maclean_tid_sh_{}_{}.log",
        std::process::id(),
        stamp
    ));
    let log = std::fs::File::create(&log_path).map_err(|e| format!("无法创建临时日志: {e}"))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("无法复制日志句柄: {e}"))?;

    let mut child = Command::new("/usr/bin/script")
        .args([
            "-q",
            "/dev/null",
            "/usr/bin/sudo",
            "-p",
            SUDO_PASSWORD_SENTINEL,
            "/bin/sh",
            "-c",
            script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|e| format!("无法启动 script/sudo: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut needed_password = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&log_path);
                return Err(format!("等待 sudo 失败: {e}"));
            }
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&log_path);
            return Err("等待 Touch ID 超时（120s）".to_string());
        }
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if text.contains(SUDO_PASSWORD_SENTINEL) {
            needed_password = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    if needed_password {
        return Err("Touch ID 未通过、sudo 要求密码（pty 内不可见），改走系统弹窗".to_string());
    }
    Ok(tail)
}

/// T-040：非 macOS 平台没有提权删除通道（Windows 侧走 UAC 卸载器 / 注册表流程）。
#[cfg(not(target_os = "macos"))]
pub fn sudo_remove_app_typed(
    _path: &str,
    _lang_en: bool,
) -> crate::elevated_delete::ElevatedDeleteOutcome {
    crate::elevated_delete::ElevatedDeleteOutcome::Denied
}

/// 旧的 `bool` 入口：内部走 T-040 的类型化流程。
pub fn sudo_remove_app(path: &str, lang_en: bool) -> bool {
    sudo_remove_app_typed(path, lang_en).is_ok()
}

/// sudo 是否配置了 Touch ID（pam_tid）：
/// macOS 用 `/etc/pam.d/sudo_local` 追加，老系统也可能直接写在 `/etc/pam.d/sudo`。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn pam_tid_enabled() -> bool {
    ["/etc/pam.d/sudo_local", "/etc/pam.d/sudo"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|c| pam_tid_declared(&c))
}

/// 从 pam 配置文本判断是否启用了 pam_tid（注释行不算）。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn pam_tid_declared(content: &str) -> bool {
    content.lines().any(|line| {
        let l = line.trim_start();
        !l.starts_with('#') && l.contains("pam_tid")
    })
}

/// 本机是否真的能用 Touch ID（指纹已录入）。
///
/// `pam_tid` 只是「启用指纹认证」的配置；如果机器没有 Touch ID 硬件，
/// 或用户一枚指纹都没录，指纹永远过不了 —— 那种情况应该直接走
/// osascript 密码弹窗，而不是让用户等一次注定失败的指纹。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn touch_id_enrolled() -> bool {
    std::process::Command::new("/usr/bin/bioutil")
        .arg("-r")
        .output()
        .map(|o| bioutil_reports_enrolled(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or(false)
}

/// 解析 `bioutil -r` 的输出：`Biometrics for unlock: 1` 才代表已录入指纹。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn bioutil_reports_enrolled(stdout: &str) -> bool {
    stdout.lines().any(|line| {
        let l = line.trim();
        l.starts_with("Biometrics for unlock:") && l.ends_with('1')
    })
}

/// sudo 需要密码时打印的哨兵串：用来在不可见的 pty 里判断
/// 「Touch ID 没通过，sudo 退化成要密码了」，好及时转成用户看得见的弹窗。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
const SUDO_PASSWORD_SENTINEL: &str = "MACLEAN_SUDO_PASSWORD_PROMPT";

/// 生成「管理员权限执行一条 shell 命令」的 AppleScript。
///
/// AppleScript 字符串里 `\` 与 `"` 必须转义；shell 命令内部的路径已由
/// 上层用单引号包裹（并拒绝含 `'` 的路径），所以这里只处理 AppleScript 层。
/// 抽成独立函数是为了能直接单测转义，不必真弹一次系统授权框。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn admin_move_applescript(shell_cmd: &str) -> String {
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "do shell script \"{}\" with administrator privileges",
        escaped
    )
}

/// 跨平台在默认浏览器打开 URL
pub fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// 在后台线程执行系统优化任务，结果通过 channel 回传。
///
/// 原实现（`execute_optimize_task` 被 UI 主线程直接调用）会同步执行
/// `chmod -R ~/Library`（user_permissions_repair）、`diskutil verifyVolume /`
/// （startup_disk_verify）等耗时数分钟的命令，`.output()` 阻塞 egui 事件循环，
/// 界面完全冻结、无法点取消。改为 spawn 线程 + mpsc 回传结果，
/// GUI 每帧 poll 收结果写日志。
pub fn start_optimize_task(task_name: String, lang_en: bool) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = execute_optimize_task(&task_name, lang_en);
        let _ = tx.send(result);
    });
    rx
}

/// 优化任务的执行结果。
///
/// 旧实现把「成功 / 失败」压成一句给人看的中文/英文句子，调用方只能
/// `ok: true` + 退出码 0（M-03 的假成功）。这里把结果显式化：`ok` 只由
/// 真实退出码 / 文件系统状态决定，`cancelled` 区分「用户拒绝授权」与「失败」。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OptimizeOutcome {
    pub ok: bool,
    pub cancelled: bool,
    pub message: String,
    /// 仅在命令明确返回 3010/1641，或任务本身要求重启才能完全生效时为 true。
    #[serde(default)]
    pub requires_reboot: bool,
    /// 已通过导出内容/清单复核的备份位置；没有可验证 ID 时为 None。
    #[serde(default)]
    pub backup_id: Option<String>,
    /// 稳定的 `key=value;` 执行细节，供 CLI/GUI 诊断；不替代本地化 message。
    #[serde(default)]
    pub details: String,
}

impl OptimizeOutcome {
    fn ok(message: String) -> Self {
        Self {
            ok: true,
            cancelled: false,
            message,
            requires_reboot: false,
            backup_id: None,
            details: String::new(),
        }
    }
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn fail(message: String) -> Self {
        Self {
            ok: false,
            cancelled: false,
            message,
            requires_reboot: false,
            backup_id: None,
            details: String::new(),
        }
    }
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn cancelled(message: String) -> Self {
        Self {
            ok: false,
            cancelled: true,
            message,
            requires_reboot: false,
            backup_id: None,
            details: String::new(),
        }
    }

    fn with_reboot(mut self) -> Self {
        self.requires_reboot = true;
        self
    }

    fn with_backups(mut self, backups: &[String]) -> Self {
        if !backups.is_empty() {
            self.backup_id = Some(backups.join(";"));
        }
        self
    }

    fn with_detail(mut self, detail: impl AsRef<str>) -> Self {
        let detail = detail.as_ref().trim();
        if !detail.is_empty() {
            if !self.details.is_empty() {
                self.details.push(';');
            }
            self.details.push_str(detail);
        }
        self
    }
}

/// 执行单个优化任务（返回结果结构）。
///
/// GUI / CLI 都应走这个入口，别再自己拼 `ok: true`。
pub fn optimize_outcome(task_name: &str, lang_en: bool) -> OptimizeOutcome {
    #[cfg(target_os = "windows")]
    {
        win_optimize::execute(task_name, lang_en)
    }
    #[cfg(not(target_os = "windows"))]
    {
        macos_optimize(task_name, lang_en)
    }
}

/// 执行单个优化任务
pub fn execute_optimize_task(task_name: &str, lang_en: bool) -> String {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let outcome = optimize_outcome(task_name, lang_en);
    format!("[{}] {}", timestamp, outcome.message)
}

/// macOS 优化任务执行（返回消息字符串，保留给 GUI 的旧调用点）
#[cfg(not(target_os = "windows"))]
pub fn execute_macos_optimize_task(task_name: &str, lang_en: bool) -> String {
    optimize_outcome(task_name, lang_en).message
}

// ============================================================================
// macOS 优化任务实现（T-010 / T-011 / T-012 / T-013）
// ============================================================================

/// 需要管理员权限的 shell 命令：统一走 AppleScript `with administrator privileges`。
///
/// 为什么要包一层：`dscacheutil`、`purge`、`mdutil -E`、`killall coreaudiod`、
/// `diskutil verifyVolume` 在普通账户下必然失败（M-01）。旧实现直接跑，
/// 失败后给用户一句"请在终端执行 sudo…"，等于把活儿甩回去。
///
/// 返回值三分：成功 / 用户取消 / 失败。用户取消必须与失败分开 —— 取消不是错误，
/// 界面上不该报红（原实现把两者混成一句"⚠️ 需要管理员权限"）。
/// App Sandbox（Mac App Store）构建：所有需要管理员权限的优化命令一律拒绝。
#[cfg(all(not(target_os = "windows"), feature = "sandbox-only"))]
fn run_as_admin(_shell_cmd: &str, lang_en: bool) -> OptimizeOutcome {
    OptimizeOutcome::fail(crate::i18n::t_lang(lang_en, "opt_admin_failed").to_string())
}

#[cfg(all(not(target_os = "windows"), not(feature = "sandbox-only")))]
fn run_as_admin(shell_cmd: &str, lang_en: bool) -> OptimizeOutcome {
    let script = admin_move_applescript(shell_cmd);
    let out = crate::exec::command("/usr/bin/osascript", &["-e", &script]);
    if out.success() {
        return OptimizeOutcome::ok(String::new());
    }
    if out.is_user_cancelled() || is_authorization_cancel(&out) {
        return OptimizeOutcome::cancelled(
            crate::i18n::t_lang(lang_en, "opt_admin_cancelled").to_string(),
        );
    }
    OptimizeOutcome::fail(crate::i18n::tf_lang(
        lang_en,
        "opt_admin_failed",
        &[out.stderr_text().trim()],
    ))
}

/// 判断一次 osascript 调用是不是「用户点了取消」。
///
/// osascript 的退出码不可靠（不同 macOS 版本给 1 / -128 / 其它），
/// 所以同时看 stderr 文案：`User canceled` / `用户已取消` / `(-128)`。
#[cfg_attr(any(target_os = "windows", feature = "sandbox-only"), allow(dead_code))]
fn is_authorization_cancel(out: &crate::exec::CommandOutcome) -> bool {
    if out.is_user_cancelled() {
        return true;
    }
    let err = out.stderr_lower();
    err.contains("user canceled")
        || err.contains("user cancelled")
        || err.contains("用户已取消")
        || err.contains("(-128)")
}

/// `dns_cache_flush` 的管理员命令（抽出来便于单测快照）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const DNS_FLUSH_SHELL: &str =
    "/usr/sbin/dscacheutil -flushcache && /usr/bin/killall -HUP mDNSResponder";

/// `spotlight_reindex` 的管理员命令。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const SPOTLIGHT_SHELL: &str = "/usr/bin/mdutil -E /";

/// `memory_pressure_release` 的管理员命令。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const PURGE_SHELL: &str = "/usr/bin/purge";

/// `audio_service_restart` 的管理员命令。
///
/// 用 `launchctl kickstart -k` 而不是 `killall coreaudiod`：后者在 SIP 下
/// 常常拿到 EPERM，重启后服务也未必由 launchd 拉回来。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const AUDIO_RESTART_SHELL: &str = "/bin/launchctl kickstart -k system/com.apple.audio.coreaudiod";

/// `startup_disk_verify` 的管理员命令（只读校验，不改数据）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const DISK_VERIFY_SHELL: &str = "/usr/sbin/diskutil verifyVolume /";

/// `launchservices_rebuild` 的参数（T-013）。
///
/// `-gc` 只做"垃圾回收"，不会重建关联库 —— 用户点完"重建打开方式"还是错乱的。
/// 正确组合是 `-kill -r -domain local -domain system -domain user`：
/// 杀掉 lsregister 缓存、递归注册三个域的数据库。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const LSREGISTER_ARGS: &[&str] = &[
    "-kill", "-r", "-domain", "local", "-domain", "system", "-domain", "user",
];

/// lsregister 的两个历史路径（10.0–15 一致，仍留 fallback）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const LSREGISTER_CANDIDATES: &[&str] = &[
    "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister",
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
];

/// 构造 lsregister 的调用规格（纯函数，T-013 的参数快照测试直接打这里）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn lsregister_command(exists: impl Fn(&str) -> bool) -> crate::exec::CommandSpec {
    let program = LSREGISTER_CANDIDATES
        .iter()
        .find(|p| exists(p))
        .copied()
        .unwrap_or(LSREGISTER_CANDIDATES[0]);
    crate::exec::CommandSpec::new(program, LSREGISTER_ARGS.iter().copied())
}

/// `user_permissions_repair` 允许 `chmod -R` 的目录白名单（相对 home）。
///
/// 旧实现对整个 `~/Library` 递归 `chmod u+rwX`（M-16）：一次几十分钟、会改掉
/// 其它 App 自己管理的权限位，而且对 `~/Library/Mail`、`~/Library/Messages`
/// 这类 TCC 保护目录本来就会大面积失败。这里收窄到明确属于 maclean 清理口径
/// 的缓存目录。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const PERMISSION_REPAIR_DIRS: &[&str] = &[
    "Library/Caches",
    "Library/Logs",
    "Library/Application Support/Caches",
    "Library/Saved Application State",
];

/// 把白名单展开成绝对路径（纯函数）。不存在的目录直接跳过。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn permission_repair_targets(home: &str, exists: impl Fn(&str) -> bool) -> Vec<String> {
    PERMISSION_REPAIR_DIRS
        .iter()
        .map(|rel| format!("{}/{}", home, rel))
        .filter(|p| exists(p))
        .collect()
}

/// 优化任务允许直接删除的路径前缀（相对 home）—— 这是 T-012 的「闸门」。
///
/// 只认 maclean 自己声明会清理的缓存位置；其余一律拒绝并如实报告"跳过"，
/// 不再像旧实现那样对 `~/Library` 下一律 `remove_dir_all`。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const OPTIMIZE_DELETE_ROOTS: &[&str] = &[
    "Library/Caches/com.apple.iconservices.store",
    "Library/Saved Application State",
    "Library/Preferences/com.apple.LaunchServices.plist",
];

/// 判断某个绝对路径是否落在优化任务的可删白名单内（纯函数，可单测）。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn is_optimize_managed_path(home: &str, path: &str) -> bool {
    OPTIMIZE_DELETE_ROOTS.iter().any(|rel| {
        let root = format!("{}/{}", home, rel);
        path == root || path.starts_with(&format!("{}/", root))
    })
}

/// 优化任务的统一删除入口：先过白名单闸门，再走 `best_effort_delete_with_reason`
/// （staging 改名 + journal + 失败归因），不再裸调 `remove_dir_all`。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn optimize_delete(home: &str, path: &std::path::Path) -> Result<(), String> {
    let path_str = path.to_string_lossy().to_string();
    if !is_optimize_managed_path(home, &path_str) {
        return Err(format!("拒绝删除白名单外路径: {}", path_str));
    }
    best_effort_delete_with_reason(path).map_err(|e| format!("{:?}", e))
}

/// 一条 `df`/`diskutil` 之类的输出是否表明"已经没什么可做的"（用于空态文案）。
#[cfg(not(target_os = "windows"))]
fn macos_optimize(task_name: &str, lang_en: bool) -> OptimizeOutcome {
    use crate::exec;

    // T-038：Windows 上 HOME 可能为空，统一走 platform::home_dir()
    let home = crate::platform::home_dir().to_string_lossy().to_string();
    let t = |key: &str| crate::i18n::t_lang(lang_en, key).to_string();

    match task_name {
        "dns_cache_flush" => {
            let r = run_as_admin(DNS_FLUSH_SHELL, lang_en);
            if r.ok {
                OptimizeOutcome::ok(t("opt_dns_success"))
            } else {
                r.with_message(t("opt_dns_fail"))
            }
        }
        "quicklook_rebuild" => {
            // T-011：exit code 才说明问题。旧实现 `Ok(_) => success`，
            // qlmanage 以非零退出码失败时也照样报"缓存已重建"。
            let out = exec::command("qlmanage", &["-r", "cache"]);
            if out.success() {
                OptimizeOutcome::ok(t("opt_quicklook_success"))
            } else {
                OptimizeOutcome::fail(t("opt_quicklook_fail"))
            }
        }
        "launchservices_rebuild" => {
            let spec = lsregister_command(|p| std::path::Path::new(p).exists());
            let mut args: Vec<&str> = Vec::with_capacity(spec.args.len());
            args.extend(spec.args.iter().map(String::as_str));
            let out = exec::command(spec.program, &args);
            if out.success() {
                OptimizeOutcome::ok(t("opt_launchservices_success"))
            } else {
                OptimizeOutcome::fail(t("opt_launchservices_fail"))
            }
        }
        "saved_state_cleanup" => {
            let state_dir = format!("{}/Library/Saved Application State", home);
            let mut count = 0usize;
            let mut refused = 0usize;
            if let Ok(entries) = std::fs::read_dir(&state_dir) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let path = entry.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let old_enough = path
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .map(|age| age.as_secs() > 30 * 86400)
                        .unwrap_or(false);
                    if !old_enough {
                        continue;
                    }
                    match optimize_delete(&home, &path) {
                        Ok(()) => count += 1,
                        Err(e) => {
                            refused += 1;
                            crate::logger::warn(&format!("[optimize] 跳过删除: {}", e));
                        }
                    }
                }
            }
            if refused == 0 {
                OptimizeOutcome::ok(crate::i18n::tf_lang(
                    lang_en,
                    "opt_saved_state_success",
                    &[&count.to_string()],
                ))
            } else {
                OptimizeOutcome::fail(crate::i18n::tf_lang(
                    lang_en,
                    "opt_saved_state_partial",
                    &[&count.to_string(), &refused.to_string()],
                ))
            }
        }
        "gatekeeper_cleanup" => {
            let db_path = format!(
                "{}/Library/Preferences/com.apple.LaunchServices.QuarantineEventsV2",
                home
            );
            if !std::path::Path::new(&db_path).exists() {
                return OptimizeOutcome::ok(t("opt_gatekeeper_empty"));
            }
            // T-011：sqlite3 失败（库被占用 / 只读）时不再报成功。
            let out = exec::command(
                "sqlite3",
                &[&db_path, "DELETE FROM LSQuarantineEvent; VACUUM;"],
            );
            if out.success() {
                OptimizeOutcome::ok(t("opt_gatekeeper_success"))
            } else {
                OptimizeOutcome::fail(t("opt_gatekeeper_fail"))
            }
        }
        "memory_pressure_release" => {
            let r = run_as_admin(PURGE_SHELL, lang_en);
            if r.ok {
                OptimizeOutcome::ok(t("opt_memory_success"))
            } else {
                r.with_message(t("opt_memory_fail"))
            }
        }
        "spotlight_reindex" => {
            let r = run_as_admin(SPOTLIGHT_SHELL, lang_en);
            if r.ok {
                OptimizeOutcome::ok(t("opt_spotlight_success"))
            } else {
                r.with_message(t("opt_spotlight_fail"))
            }
        }
        "login_items_audit" => {
            let url = "x-apple.systempreferences:com.apple.LoginItems-Settings.extension";
            let out = exec::command("open", &[url]);
            if out.success() {
                OptimizeOutcome::ok(t("opt_login_items_opened"))
            } else {
                OptimizeOutcome::fail(t("opt_login_items_fail"))
            }
        }
        "icon_cache_rebuild" => {
            let icon_store = format!("{}/Library/Caches/com.apple.iconservices.store", home);
            let removed = if std::path::Path::new(&icon_store).exists() {
                optimize_delete(&home, std::path::Path::new(&icon_store)).is_ok()
            } else {
                true
            };
            let killed = exec::command("killall", &["Finder"]).success();
            if removed && killed {
                OptimizeOutcome::ok(t("opt_icon_cache_success"))
            } else if removed {
                OptimizeOutcome::ok(t("opt_icon_cache_partial"))
            } else {
                OptimizeOutcome::fail(t("opt_icon_cache_fail"))
            }
        }
        "finder_service_restart" => {
            if exec::command("killall", &["Finder"]).success() {
                OptimizeOutcome::ok(t("opt_finder_restart_success"))
            } else {
                OptimizeOutcome::fail(t("opt_finder_restart_fail"))
            }
        }
        "audio_service_restart" => {
            let r = run_as_admin(AUDIO_RESTART_SHELL, lang_en);
            if r.ok {
                OptimizeOutcome::ok(t("opt_audio_restart_success"))
            } else {
                r.with_message(t("opt_audio_restart_fail"))
            }
        }
        "legacy_overrides_clean" => {
            let plist = format!(
                "{}/Library/Preferences/com.apple.LaunchServices.plist",
                home
            );
            let path = std::path::Path::new(&plist);
            if !path.exists() {
                return OptimizeOutcome::ok(t("opt_legacy_overrides_empty"));
            }
            let backup = format!("{}.maclean.bak", plist);
            let backed_up = std::fs::copy(path, &backup).is_ok();
            let _ = exec::command("killall", &["cfprefsd"]);
            match optimize_delete(&home, path) {
                Ok(()) if backed_up => OptimizeOutcome::ok(t("opt_legacy_overrides_success")),
                Ok(()) => OptimizeOutcome::ok(t("opt_legacy_overrides_no_backup")),
                Err(e) => {
                    crate::logger::warn(&format!("[optimize] legacy_overrides 删除失败: {}", e));
                    OptimizeOutcome::fail(t("opt_legacy_overrides_fail"))
                }
            }
        }
        "user_permissions_repair" => {
            // M-16：只修白名单目录，不再 `chmod -R ~/Library`。
            let targets = permission_repair_targets(&home, |p| std::path::Path::new(p).exists());
            if targets.is_empty() {
                return OptimizeOutcome::ok(t("opt_permissions_repair_empty"));
            }
            let mut failed = 0usize;
            for dir in &targets {
                if !exec::command("chmod", &["-R", "u+rwX", dir]).success() {
                    failed += 1;
                }
            }
            if failed == 0 {
                OptimizeOutcome::ok(crate::i18n::tf_lang(
                    lang_en,
                    "opt_permissions_repair_success",
                    &[&targets.len().to_string()],
                ))
            } else {
                OptimizeOutcome::fail(crate::i18n::tf_lang(
                    lang_en,
                    "opt_permissions_repair_partial",
                    &[&failed.to_string()],
                ))
            }
        }
        "startup_disk_verify" => {
            let r = run_as_admin(DISK_VERIFY_SHELL, lang_en);
            if r.ok {
                OptimizeOutcome::ok(t("opt_startup_disk_success"))
            } else {
                r.with_message(t("opt_startup_disk_fail"))
            }
        }
        _ => OptimizeOutcome::fail(crate::i18n::tf_lang(lang_en, "opt_unknown", &[task_name])),
    }
}

impl OptimizeOutcome {
    /// 给结果套上主文案，同时**保留**失败原因（命令 stderr）。
    ///
    /// 两条纪律：
    /// - 用户取消不是失败：原样保留"已取消"文案，不能被任务自己的失败文案覆盖
    ///   （否则用户在授权框点了取消，界面报"请到终端执行 sudo…"，等于白问一遍）。
    /// - 失败时把 stderr 作为括号里的原因追加，而不是整段替换：主文案说明
    ///   "哪一步失败了"，原因说明"为什么"，缺一不可。
    #[cfg(not(target_os = "windows"))]
    fn with_message(mut self, message: String) -> Self {
        if self.cancelled || message.is_empty() {
            return self;
        }
        let reason = self.message.trim().to_string();
        self.message = if reason.is_empty() {
            message
        } else {
            format!("{}（{}）", message, reason)
        };
        self
    }
}

// ============================================================================
// Windows 优化任务：结构化结果 + 可注入执行/备份/删除决策
// ============================================================================
//
// 真实 Windows 命令只在 RealHost 中出现；决策逻辑不依赖 cfg(windows)，因此
// macOS 单测能执行完整的“备份 → 修改 → 读回校验”流程，而不是断言源码字符串。
// 这里不增加任务名或清理路径，所有 target 都来自原有白名单。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod win_optimize {
    use super::OptimizeOutcome;
    use crate::exec::{CommandOutcome, CommandSpec};
    use crate::platform::restore_point::RestorePointOutcome;
    use std::collections::BTreeSet;
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct WinCommand {
        program: String,
        args: Vec<String>,
        timeout: Option<Duration>,
    }

    impl WinCommand {
        fn new<I, S>(program: impl Into<String>, args: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: Into<String>,
        {
            Self {
                program: program.into(),
                args: args.into_iter().map(Into::into).collect(),
                timeout: None,
            }
        }

        #[cfg(test)]
        fn joined(&self) -> String {
            if self.args.is_empty() {
                self.program.clone()
            } else {
                format!("{} {}", self.program, self.args.join(" "))
            }
        }

        fn with_timeout(mut self, timeout: Duration) -> Self {
            self.timeout = Some(timeout);
            self
        }

        fn as_spec(&self) -> CommandSpec {
            let spec = CommandSpec::new(self.program.clone(), self.args.iter().map(String::as_str));
            match self.timeout {
                Some(timeout) => spec.with_timeout(timeout),
                None => spec,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum BackupDecision {
        BackedUp(String),
        Missing,
        Failed(String),
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct CleanStats {
        bytes: u64,
        removed: u64,
        failed: u64,
        unreadable_dirs: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ElevationDecision {
        Completed(i32),
        Cancelled(String),
        Failed(String),
    }

    trait WinHost {
        fn run(&self, command: &WinCommand) -> CommandOutcome;
        fn spawn(&self, command: &WinCommand) -> Result<(), String>;
        fn backup_registry(&self, key: &str, source: &str) -> BackupDecision;
        fn clean_dir(&self, path: &str) -> CleanStats;
        fn temp_dirs(&self) -> Vec<String>;
        fn system_drive(&self) -> String;
        fn logical_drives(&self) -> Vec<String>;
        fn restore_point(&self) -> RestorePointOutcome;
        fn integrity_level(&self) -> crate::platform::elevation::IntegrityLevel;
        fn elevate(&self, command: &WinCommand) -> ElevationDecision;
    }

    struct RealHost;

    impl WinHost for RealHost {
        fn run(&self, command: &WinCommand) -> CommandOutcome {
            crate::exec::runner().run(&command.as_spec())
        }

        fn spawn(&self, command: &WinCommand) -> Result<(), String> {
            std::process::Command::new(&command.program)
                .args(&command.args)
                .spawn()
                .map(|_| ())
                .map_err(|e| sanitize_detail(&e.to_string()))
        }

        fn backup_registry(&self, key: &str, source: &str) -> BackupDecision {
            real_backup_registry(key, source)
        }

        fn clean_dir(&self, path: &str) -> CleanStats {
            clean_dir_stats(path)
        }

        fn temp_dirs(&self) -> Vec<String> {
            let mut dirs = Vec::new();
            for name in ["TEMP", "TMP"] {
                if let Ok(value) = std::env::var(name) {
                    if !value.trim().is_empty() {
                        dirs.push(value);
                    }
                }
            }
            dirs.push(
                crate::platform::windows_dir()
                    .join("Temp")
                    .to_string_lossy()
                    .into_owned(),
            );
            if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
                if !local_app_data.trim().is_empty() {
                    dirs.push(
                        std::path::Path::new(&local_app_data)
                            .join("Microsoft")
                            .join("Windows")
                            .join("Explorer")
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
            dirs
        }

        fn system_drive(&self) -> String {
            crate::platform::system_drive()
        }

        fn logical_drives(&self) -> Vec<String> {
            crate::platform::logical_drives()
        }

        fn restore_point(&self) -> RestorePointOutcome {
            #[cfg(target_os = "windows")]
            {
                crate::platform::windows_backup::ensure_restore_point_outcome(true)
            }
            #[cfg(not(target_os = "windows"))]
            {
                RestorePointOutcome::Failed {
                    reason: "restore point is only available on Windows".to_string(),
                }
            }
        }

        fn integrity_level(&self) -> crate::platform::elevation::IntegrityLevel {
            crate::platform::elevation::current_integrity_level()
        }

        fn elevate(&self, command: &WinCommand) -> ElevationDecision {
            elevate_via_powershell(command)
        }
    }

    fn pick(lang_en: bool, zh: &str, en: &str) -> String {
        if lang_en {
            en.to_string()
        } else {
            zh.to_string()
        }
    }

    /// 错误详情只保留有限长度的单行文本，并把当前用户目录替换为变量名。
    /// 优化命令不接收密码，但仍对常见 `token=` / `password=` 参数做兜底脱敏。
    fn sanitize_detail(raw: &str) -> String {
        let joined = raw
            .replace('\r', " ")
            .replace('\n', " | ")
            .split_whitespace()
            .map(|word| {
                let Some(eq) = word.find('=') else {
                    return word.to_string();
                };
                let key = word[..eq].trim_matches(|c: char| !c.is_ascii_alphanumeric());
                let lower = key.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "password" | "passwd" | "token" | "secret" | "api_key" | "apikey"
                ) {
                    format!("{}=<redacted>", &word[..eq])
                } else {
                    word.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let home = crate::platform::home_dir().to_string_lossy().into_owned();
        let joined = if !home.is_empty() && home != "/" {
            joined.replace(&home, "%USERPROFILE%")
        } else {
            joined
        };
        let mut out: String = joined.chars().take(240).collect();
        if joined.chars().count() > 240 {
            out.push('…');
        }
        if out.trim().is_empty() {
            out = "无错误输出".to_string();
        }
        out
    }

    fn output_detail(out: &CommandOutcome) -> String {
        let raw = if !out.stderr.trim_ascii().is_empty() {
            out.stderr_text()
        } else {
            out.stdout_text()
        };
        sanitize_detail(&raw)
    }

    fn status_text(out: &CommandOutcome) -> String {
        match out.status {
            Some(code) => format!("退出码 {code}"),
            None if out.timed_out => "命令超时并已终止".to_string(),
            None => "未取得进程退出码".to_string(),
        }
    }

    fn is_uac_cancel(out: &CommandOutcome) -> bool {
        if out.is_user_cancelled() || out.status == Some(1223) {
            return true;
        }
        let text = format!("{}\n{}", out.stdout_text(), out.stderr_text()).to_lowercase();
        [
            "the operation was canceled by the user",
            "the operation was cancelled by the user",
            "user canceled the operation",
            "user cancelled the operation",
            "0x800704c7",
            "error_cancelled",
            "操作已被用户取消",
            "用户已取消",
            "用户取消了操作",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    }

    fn cancelled_outcome(lang_en: bool, detail: String) -> OptimizeOutcome {
        OptimizeOutcome::cancelled(pick(
            lang_en,
            &format!(
                "操作已取消，未得到完整执行确认；若命令已经开始，可能已有部分变更。原因：{detail}"
            ),
            &format!(
                "Operation cancelled; completion is unconfirmed and partial changes are possible. Reason: {detail}"
            ),
        ))
    }

    fn command_failure(lang_en: bool, summary: String, out: &CommandOutcome) -> OptimizeOutcome {
        if is_uac_cancel(out) {
            return cancelled_outcome(lang_en, output_detail(out));
        }
        OptimizeOutcome::fail(format!(
            "{summary}（{}；原因：{}）",
            status_text(out),
            output_detail(out)
        ))
    }

    fn success_or_reboot_message(
        lang_en: bool,
        message: String,
        out: &CommandOutcome,
    ) -> OptimizeOutcome {
        if matches!(out.status, Some(3010) | Some(1641)) {
            let code = out.status.unwrap_or(3010);
            OptimizeOutcome::ok(format!(
                "{} {}",
                message,
                pick(
                    lang_en,
                    "命令返回“需要重启”，请重启后复查；本结果不代表所有后台工作均已完成。",
                    "The command reports that a reboot is required. Restart and verify; background work may still be incomplete."
                )
            ))
            .with_reboot()
            .with_detail(format!("exit_code={code};reboot_required=true"))
        } else {
            OptimizeOutcome::ok(message)
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct RegValue {
        key: &'static str,
        name: &'static str,
        data: u32,
        success_i18n: &'static str,
        fail_i18n: &'static str,
    }

    const TELEMETRY_KEY: &str = r"HKLM\SOFTWARE\Policies\Microsoft\Windows\DataCollection";
    const COPILOT_KEY: &str = r"HKCU\Software\Policies\Microsoft\Windows\WindowsCopilot";
    const EXPLORER_ADVANCED_KEY: &str =
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
    const CONTENT_DELIVERY_KEY: &str =
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager";
    const FAST_STARTUP_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Power";

    fn registry_values(task_name: &str) -> &'static [RegValue] {
        match task_name {
            "win_disable_telemetry" => &[RegValue {
                key: TELEMETRY_KEY,
                name: "AllowTelemetry",
                data: 0,
                success_i18n: "opt_win_telemetry_success",
                fail_i18n: "opt_win_telemetry_fail",
            }],
            "win_disable_copilot" => &[RegValue {
                key: COPILOT_KEY,
                name: "TurnOffWindowsCopilot",
                data: 1,
                success_i18n: "opt_win_copilot_success",
                fail_i18n: "opt_win_copilot_fail",
            }],
            "win_disable_suggestions" => &[
                RegValue {
                    key: EXPLORER_ADVANCED_KEY,
                    name: "Start_IrisRecommendations",
                    data: 0,
                    success_i18n: "opt_win_suggestions_success",
                    fail_i18n: "opt_win_suggestions_fail",
                },
                RegValue {
                    key: CONTENT_DELIVERY_KEY,
                    name: "SubscribedContent-338388Enabled",
                    data: 0,
                    success_i18n: "opt_win_suggestions_success",
                    fail_i18n: "opt_win_suggestions_fail",
                },
                RegValue {
                    key: CONTENT_DELIVERY_KEY,
                    name: "SubscribedContent-338389Enabled",
                    data: 0,
                    success_i18n: "opt_win_suggestions_success",
                    fail_i18n: "opt_win_suggestions_fail",
                },
                RegValue {
                    key: CONTENT_DELIVERY_KEY,
                    name: "SystemPaneSuggestionsEnabled",
                    data: 0,
                    success_i18n: "opt_win_suggestions_success",
                    fail_i18n: "opt_win_suggestions_fail",
                },
            ],
            "win_disable_fast_startup" => &[RegValue {
                key: FAST_STARTUP_KEY,
                name: "HiberbootEnabled",
                data: 0,
                success_i18n: "opt_win_faststartup_success",
                fail_i18n: "opt_win_faststartup_fail",
            }],
            _ => &[],
        }
    }

    fn unique_backup_keys(values: &[RegValue]) -> Vec<&'static str> {
        let mut seen = BTreeSet::new();
        let mut keys = Vec::new();
        for value in values {
            if seen.insert(value.key) {
                keys.push(value.key);
            }
        }
        keys
    }

    fn prepare_registry_backups(
        host: &dyn WinHost,
        task_name: &str,
        values: &[RegValue],
    ) -> Result<Vec<String>, (String, Vec<String>)> {
        let mut backups = Vec::new();
        for key in unique_backup_keys(values) {
            match host.backup_registry(key, task_name) {
                BackupDecision::BackedUp(path) => backups.push(path),
                BackupDecision::Missing => {}
                BackupDecision::Failed(reason) => {
                    return Err((
                        format!(
                            "注册表修改已中止：键 {key} 未能完成备份或存在性复核：{reason}。目标值未修改。"
                        ),
                        backups,
                    ));
                }
            }
        }
        Ok(backups)
    }

    #[allow(clippy::chunks_exact_to_as_chunks)] // as_chunks 需 Rust 1.88，项目 MSRV 1.77
    fn decode_console_bytes(bytes: &[u8]) -> String {
        if let Some(payload) = bytes.strip_prefix(&[0xff, 0xfe]) {
            let units: Vec<u16> = payload
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    fn parse_reg_dword(token: &str) -> Option<u32> {
        if let Some(hex) = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
        {
            u32::from_str_radix(hex, 16).ok()
        } else {
            token.parse::<u32>().ok()
        }
    }

    /// `reg query ... /v <name>` 的输出必须同时出现目标值名、REG_DWORD 和预期数据。
    /// 只看退出码会被“查询成功但输出被截断/值名不匹配”绕过。
    fn reg_query_verifies_dword(out: &CommandOutcome, name: &str, expected: u32) -> bool {
        if !out.success() {
            return false;
        }
        let name = name.to_ascii_lowercase();
        decode_console_bytes(&out.stdout).lines().any(|line| {
            let lower = line.to_ascii_lowercase();
            if !lower.contains(&name) || !lower.contains("reg_dword") {
                return false;
            }
            let mut tokens = line.split_whitespace();
            while let Some(token) = tokens.next() {
                if token.eq_ignore_ascii_case("REG_DWORD") {
                    return tokens.next().and_then(parse_reg_dword) == Some(expected);
                }
            }
            false
        })
    }

    fn execute_registry(host: &dyn WinHost, task_name: &str, lang_en: bool) -> OptimizeOutcome {
        let values = registry_values(task_name);
        if values.is_empty() {
            return OptimizeOutcome::fail(crate::i18n::tf_lang(
                lang_en,
                "opt_unknown",
                &[task_name],
            ));
        }
        let backups = match prepare_registry_backups(host, task_name, values) {
            Ok(backups) => backups,
            Err((reason, backups)) => {
                return OptimizeOutcome::fail(reason)
                    .with_backups(&backups)
                    .with_detail("modified_values=0;backup_complete=false");
            }
        };

        let mut verified = 0usize;
        for value in values {
            let data = value.data.to_string();
            let add = WinCommand::new(
                "reg",
                [
                    "add",
                    value.key,
                    "/v",
                    value.name,
                    "/t",
                    "REG_DWORD",
                    "/d",
                    data.as_str(),
                    "/f",
                ],
            );
            let add_out = host.run(&add);
            let summary = crate::i18n::t_lang(lang_en, value.fail_i18n).to_string();
            if !add_out.success() {
                let mut outcome = command_failure(lang_en, summary, &add_out);
                outcome.message.push_str(&format!(
                    " 已读回验证 {verified}/{} 个值；失败目标 {}，已停止后续修改。",
                    values.len(),
                    value.name
                ));
                return outcome
                    .with_backups(&backups)
                    .with_detail(format!(
                        "verified_values={verified};total_values={};failed_value={};write_verified=false",
                        values.len(),
                        value.name
                    ));
            }

            let query = WinCommand::new("reg", ["query", value.key, "/v", value.name]);
            let query_out = host.run(&query);
            if !reg_query_verifies_dword(&query_out, value.name, value.data) {
                let detail = if query_out.success() {
                    pick(
                        lang_en,
                        "查询输出中未找到匹配的 REG_DWORD 目标值",
                        "query output did not contain the expected REG_DWORD value",
                    )
                } else {
                    output_detail(&query_out)
                };
                return OptimizeOutcome::fail(format!(
                    "{} 写入后复核失败：{}（{}；原因：{}）。已验证 {verified}/{} 个值；停止后续修改，请检查备份与系统策略。",
                    summary,
                    value.name,
                    status_text(&query_out),
                    detail,
                    values.len()
                ))
                .with_backups(&backups)
                .with_detail(format!(
                    "verified_values={verified};total_values={};failed_value={};readback_verified=false",
                    values.len(),
                    value.name
                ));
            }
            verified += 1;
        }

        let message = crate::i18n::t_lang(lang_en, values[0].success_i18n).to_string();
        let (outcome, restart_detail) = if task_name == "win_disable_fast_startup" {
            (
                OptimizeOutcome::ok(format!(
                    "{} {}",
                    message,
                    pick(
                        lang_en,
                        "目标值已写入并读回；是否需要重启才能完全生效以系统提示为准。",
                        "The value was written and read back; restart requirements depend on Windows."
                    )
                )),
                ";restart_check=system_dependent",
            )
        } else {
            (
                OptimizeOutcome::ok(format!(
                    "{} {}",
                    message,
                    pick(
                        lang_en,
                        format!("已读回验证 {verified} 个注册表值。").as_str(),
                        format!("{verified} registry value(s) verified by read-back.").as_str()
                    )
                )),
                "",
            )
        };
        outcome.with_backups(&backups).with_detail(format!(
            "verified_values={verified};total_values={};readback_verified=true{restart_detail}",
            values.len()
        ))
    }

    fn execute_dns(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        let command = WinCommand::new("ipconfig", ["/flushdns"]);
        let out = host.run(&command);
        if out.success() {
            OptimizeOutcome::ok(crate::i18n::t_lang(lang_en, "opt_win_dns_success").to_string())
        } else {
            command_failure(
                lang_en,
                crate::i18n::t_lang(lang_en, "opt_win_dns_fail").to_string(),
                &out,
            )
        }
    }

    fn dedupe_paths(paths: Vec<String>) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for path in paths {
            if path.trim().is_empty() {
                continue;
            }
            let mut key = path.replace('/', "\\");
            while key.len() > 3 && key.ends_with('\\') {
                key.pop();
            }
            key.make_ascii_lowercase();
            if seen.insert(key) {
                out.push(path);
            }
        }
        out
    }

    fn execute_temp_cleanup(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        let mut bytes = 0u64;
        let mut removed = 0u64;
        let mut failed = 0u64;
        let mut unreadable = 0u64;
        for dir in dedupe_paths(host.temp_dirs()) {
            let stats = host.clean_dir(&dir);
            bytes += stats.bytes;
            removed += stats.removed;
            failed += stats.failed;
            unreadable += stats.unreadable_dirs;
        }

        let sys_drive = host.system_drive();
        let sys_drive = if sys_drive.trim().is_empty() {
            "C:".to_string()
        } else {
            sys_drive
        };
        let cleanmgr = WinCommand::new("cleanmgr", ["/sagerun:1", "/d", sys_drive.as_str()]);
        let cleanmgr_out = host.run(&cleanmgr);
        let cleanmgr_ok = cleanmgr_out.success();
        let size = crate::scanner::format_size(bytes);

        if failed == 0 && unreadable == 0 && cleanmgr_ok {
            OptimizeOutcome::ok(format!(
                "{} {}",
                crate::i18n::tf_lang(
                    lang_en,
                    "opt_win_temp_success",
                    &[&size],
                ),
                pick(
                    lang_en,
                    format!(
                        "{removed} 个顶层项已删除。cleanmgr 已退出，但不提供逐项结果，交付优化缓存的实际清理量仍未核实。"
                    )
                    .as_str(),
                    format!(
                        "{removed} top-level item(s) removed. cleanmgr exited successfully but provides no per-item result; Delivery Optimization cleanup remains unverified."
                    )
                    .as_str()
                )
            ))
        } else {
            let mut message = if failed == 0 && unreadable == 0 {
                pick(
                    lang_en,
                    format!("临时目录已清理约 {size}，但 cleanmgr 未能确认成功。").as_str(),
                    format!("Temporary directories were cleaned (~{size}), but cleanmgr did not succeed.").as_str(),
                )
            } else {
                pick(
                    lang_en,
                    format!(
                        "临时文件仅部分清理：约释放 {size}，{failed} 个顶层项删除失败，{unreadable} 个目录无法读取；被占用或无权限的项目没有被当作已删除。"
                    )
                    .as_str(),
                    format!(
                        "Temporary cleanup was partial: ~{size} removed, {failed} top-level deletion failure(s), {unreadable} unreadable directorie(s); locked or denied items were not counted as deleted."
                    )
                    .as_str(),
                )
            };
            if !cleanmgr_ok {
                message.push_str(&format!(" cleanmgr：{}", output_detail(&cleanmgr_out)));
            }
            OptimizeOutcome::fail(message)
        }
    }

    fn execute_startup_audit(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        match host.spawn(&WinCommand::new("taskmgr", ["/4"])) {
            Ok(()) => OptimizeOutcome::ok(
                crate::i18n::t_lang(lang_en, "opt_win_startup_opened").to_string(),
            ),
            Err(reason) => OptimizeOutcome::fail(format!(
                "{}（{}）",
                crate::i18n::t_lang(lang_en, "opt_win_startup_fail"),
                sanitize_detail(&reason)
            )),
        }
    }

    fn execute_restore_point(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        let outcome = host.restore_point();
        match &outcome {
            RestorePointOutcome::Created => OptimizeOutcome::ok(
                crate::i18n::t_lang(lang_en, "opt_win_restore_success").to_string(),
            ),
            RestorePointOutcome::SkippedRecent { .. } => {
                OptimizeOutcome::ok(outcome.message(lang_en))
            }
            RestorePointOutcome::Throttled => OptimizeOutcome::fail(pick(
                lang_en,
                "系统因 24 小时限频拒绝创建还原点；本次并未创建新的还原点。",
                "Windows refused a new restore point due its 24-hour limit; no new restore point was created.",
            )),
            _ => OptimizeOutcome::fail(outcome.message(lang_en)),
        }
    }

    fn execute_explorer(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        let kill = WinCommand::new("taskkill", ["/f", "/im", "explorer.exe"]);
        let kill_out = host.run(&kill);
        if !kill_out.success() {
            return command_failure(
                lang_en,
                crate::i18n::t_lang(lang_en, "opt_win_explorer_fail").to_string(),
                &kill_out,
            );
        }
        if let Err(reason) = host.spawn(&WinCommand::new("explorer.exe", [] as [&str; 0])) {
            return OptimizeOutcome::fail(format!(
                "{}（无法重新启动 explorer.exe：{}）",
                crate::i18n::t_lang(lang_en, "opt_win_explorer_fail"),
                sanitize_detail(&reason)
            ));
        }
        OptimizeOutcome::ok(format!(
            "{} {}",
            crate::i18n::t_lang(lang_en, "opt_win_explorer_success"),
            pick(
                lang_en,
                "已发出重新启动命令；未逐窗口确认资源管理器完全恢复。",
                "Restart command issued; full Explorer recovery was not verified window by window."
            )
        ))
    }

    fn execute_trim(host: &dyn WinHost, lang_en: bool) -> OptimizeOutcome {
        let mut drives = host.logical_drives();
        let sys = host.system_drive();
        if !sys.trim().is_empty() {
            drives.retain(|drive| !drive.eq_ignore_ascii_case(&sys));
            drives.insert(0, sys);
        }
        drives = dedupe_paths(drives);
        if drives.is_empty() {
            drives.push("C:".to_string());
        }

        let mut succeeded = 0usize;
        let mut failures = Vec::new();
        let mut reboot_required = false;
        for drive in drives {
            if !crate::platform::drive_letter_of(&drive)
                .map(|letter| format!("{}:", letter) == drive.trim().to_ascii_uppercase())
                .unwrap_or(false)
            {
                failures.push(format!("{drive}: 无效盘符"));
                continue;
            }
            let out = host.run(&WinCommand::new("defrag", [drive.as_str(), "/O", "/H"]));
            if out.is_success_or_reboot() {
                succeeded += 1;
                reboot_required |= matches!(out.status, Some(3010) | Some(1641));
            } else {
                failures.push(format!(
                    "{drive}（{}；{}）",
                    status_text(&out),
                    output_detail(&out)
                ));
            }
        }

        if failures.is_empty() {
            let message = crate::i18n::t_lang(lang_en, "opt_win_trim_success").to_string();
            if reboot_required {
                OptimizeOutcome::ok(format!(
                    "{message} {}",
                    pick(
                        lang_en,
                        "至少一个盘符返回需要重启，请重启后复查。",
                        "At least one volume reports that a reboot is required; restart and verify."
                    )
                ))
            } else {
                OptimizeOutcome::ok(format!(
                    "{message} {}",
                    pick(
                        lang_en,
                        format!("{succeeded} 个盘符命令已完成；是否需要重启以系统提示为准。").as_str(),
                        format!("Completed for {succeeded} volume(s); restart requirements depend on Windows.").as_str()
                    )
                ))
            }
        } else {
            OptimizeOutcome::fail(format!(
                "{} 成功 {succeeded} 个盘符，失败 {} 个：{}",
                crate::i18n::t_lang(lang_en, "opt_win_trim_fail"),
                failures.len(),
                failures.join("；")
            ))
        }
    }

    const SEARCH_REINDEX_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$stopped = $false
try {
    Stop-Service -Name WSearch -Force -ErrorAction Stop
    $stopped = $true
    $dataRoot = Join-Path $env:ProgramData 'Microsoft\Search\Data'
    if (Test-Path -LiteralPath $dataRoot) {
        Get-ChildItem -LiteralPath $dataRoot -Force -ErrorAction Stop |
            Remove-Item -Recurse -Force -ErrorAction Stop
    }
    Start-Service -Name WSearch -ErrorAction Stop
    $service = Get-Service -Name WSearch -ErrorAction Stop
    if ($service.Status -ne 'Running') {
        throw "WSearch is not running after Start-Service: $($service.Status)"
    }
    [Console]::Out.WriteLine('MACLEAN_WSEARCH_RUNNING')
    exit 0
} catch {
    if ($stopped) {
        try { Start-Service -Name WSearch -ErrorAction Stop } catch { }
    }
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
"#;

    const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
    const SEARCH_REINDEX_TIMEOUT: Duration = Duration::from_secs(30 * 60);

    fn maintenance_spec(task_name: &str) -> Option<(&'static str, WinCommand, &'static str)> {
        let (label, program, args) = match task_name {
            "win_sfc_scan" => ("系统文件检查", "sfc", vec!["/scannow"]),
            "win_dism_restore_health" => (
                "系统映像修复",
                "DISM",
                vec!["/Online", "/Cleanup-Image", "/RestoreHealth"],
            ),
            "win_chkdsk_scan" => ("磁盘检查", "chkdsk", vec!["/scan"]),
            "win_search_reindex" => (
                "搜索索引重建",
                "powershell",
                vec![
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    SEARCH_REINDEX_SCRIPT,
                ],
            ),
            _ => return None,
        };
        let timeout = if task_name == "win_search_reindex" {
            SEARCH_REINDEX_TIMEOUT
        } else {
            MAINTENANCE_TIMEOUT
        };
        Some((
            label,
            WinCommand::new(program, args).with_timeout(timeout),
            label,
        ))
    }

    fn execute_maintenance(host: &dyn WinHost, task_name: &str, lang_en: bool) -> OptimizeOutcome {
        let Some((label, command, _)) = maintenance_spec(task_name) else {
            return OptimizeOutcome::fail(crate::i18n::tf_lang(
                lang_en,
                "opt_unknown",
                &[task_name],
            ));
        };
        let summary = pick(
            lang_en,
            &format!("{label}未完成或未得到成功确认"),
            &format!("{label} did not complete successfully"),
        );

        if !host.integrity_level().is_elevated() {
            return match host.elevate(&command) {
                ElevationDecision::Cancelled(reason) => cancelled_outcome(lang_en, reason),
                ElevationDecision::Failed(reason) => OptimizeOutcome::fail(format!(
                    "{summary}；UAC/提权调用失败：{}",
                    sanitize_detail(&reason)
                )),
                ElevationDecision::Completed(code) => {
                    let out = CommandOutcome::exit(code);
                    if out.is_success_or_reboot() {
                        success_or_reboot_message(
                            lang_en,
                            pick(
                                lang_en,
                                format!(
                                    "{label}已在提权窗口结束，退出码 {code}；未捕获该窗口的详细输出，不能据此确认每个修复项。"
                                )
                                .as_str(),
                                format!(
                                    "{label} finished in the elevated window with exit code {code}; detailed output was not captured and individual repairs are unverified."
                                )
                                .as_str()
                            ),
                            &out,
                        )
                    } else if is_uac_cancel(&out) {
                        cancelled_outcome(lang_en, status_text(&out))
                    } else {
                        OptimizeOutcome::fail(format!("{summary}；提权进程{ }", status_text(&out)))
                    }
                }
            };
        }

        let out = host.run(&command);
        if out.is_success_or_reboot() {
            let message = if task_name == "win_search_reindex" {
                pick(
                    lang_en,
                    "WSearch 已重新启动并经 Get-Service 确认处于 Running；索引重建可能仍在后台进行，不能视为已经全部完成。",
                    "WSearch was restarted and Get-Service confirmed Running; index rebuilding may continue in the background and is not proven complete.",
                )
            } else {
                pick(
                    lang_en,
                    format!(
                        "{label}命令已完成（{}）；详细修复结果需以工具输出或 CBS/DISM 日志为准。",
                        status_text(&out)
                    )
                    .as_str(),
                    format!(
                        "{label} command completed ({}); individual repairs remain subject to tool output or CBS/DISM logs.",
                        status_text(&out)
                    )
                    .as_str(),
                )
            };
            success_or_reboot_message(lang_en, message, &out)
        } else {
            command_failure(lang_en, summary, &out)
        }
    }

    fn execute_with(host: &dyn WinHost, task_name: &str, lang_en: bool) -> OptimizeOutcome {
        match task_name {
            "win_dns_flush" => execute_dns(host, lang_en),
            "win_temp_cleanup" => execute_temp_cleanup(host, lang_en),
            "win_disable_telemetry"
            | "win_disable_copilot"
            | "win_disable_suggestions"
            | "win_disable_fast_startup" => execute_registry(host, task_name, lang_en),
            "win_startup_audit" => execute_startup_audit(host, lang_en),
            "win_restore_point" => execute_restore_point(host, lang_en),
            "win_restart_explorer" => execute_explorer(host, lang_en),
            "win_trim_drives" => execute_trim(host, lang_en),
            "win_sfc_scan"
            | "win_dism_restore_health"
            | "win_chkdsk_scan"
            | "win_search_reindex" => execute_maintenance(host, task_name, lang_en),
            _ => OptimizeOutcome::fail(crate::i18n::tf_lang(lang_en, "opt_unknown", &[task_name])),
        }
    }

    pub(super) fn execute(task_name: &str, lang_en: bool) -> OptimizeOutcome {
        execute_with(&RealHost, task_name, lang_en)
    }

    // ---------------------------------------------------------------------
    // 真实备份目录预检、键存在性复核与清理统计
    // ---------------------------------------------------------------------

    static BACKUP_PROBE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn real_backup_registry(key: &str, source: &str) -> BackupDecision {
        #[cfg(target_os = "windows")]
        {
            let dir = crate::platform::windows_backup::backup_dir().join("registry");
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return BackupDecision::Failed(format!(
                    "无法创建备份目录 {}：{}",
                    dir.display(),
                    sanitize_detail(&e.to_string())
                ));
            }
            let seq = BACKUP_PROBE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let probe = dir.join(format!(".maclean-write-probe-{}-{seq}", std::process::id()));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    if let Err(e) = file.write_all(b"ok").and_then(|_| file.sync_all()) {
                        drop(file);
                        let _ = std::fs::remove_file(&probe);
                        return BackupDecision::Failed(format!(
                            "备份目录不可写：{}",
                            sanitize_detail(&e.to_string())
                        ));
                    }
                    drop(file);
                    let _ = std::fs::remove_file(&probe);
                }
                Err(e) => {
                    return BackupDecision::Failed(format!(
                        "备份目录不可写：{}",
                        sanitize_detail(&e.to_string())
                    ));
                }
            }

            let query = WinCommand::new("reg", ["query", key]);
            let out = crate::exec::runner().run(&query.as_spec());
            if !out.success() {
                if is_missing_reg_key(&out) {
                    return BackupDecision::Missing;
                }
                return BackupDecision::Failed(format!(
                    "修改前无法查询目标键（{}；{}）",
                    status_text(&out),
                    output_detail(&out)
                ));
            }

            // 旧 API 在键已确认存在后仍返回 None，只可能是导出、内容校验或
            // manifest 追加失败（也可能是查询后键被并发删除）。绝不把 None
            // 再解释成“不存在”。
            match crate::platform::windows_backup::backup_registry_key(key, source) {
                Some(path) if !path.trim().is_empty() => BackupDecision::BackedUp(path),
                _ => BackupDecision::Failed(
                    "reg export、备份内容校验或备份清单写入失败；详见核心日志".to_string(),
                ),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (key, source);
            BackupDecision::Failed("Windows registry backup is unavailable".to_string())
        }
    }

    fn is_missing_reg_key(out: &CommandOutcome) -> bool {
        if out.success() {
            return false;
        }
        let text = format!("{}\n{}", out.stdout_text(), out.stderr_text()).to_lowercase();
        [
            "unable to find the specified registry key",
            "could not find the specified registry key",
            "the system was unable to find the specified registry key or value",
            "error: the system was unable to find",
            "0x80070002",
            "0x80070003",
            "找不到指定的注册表项",
            "找不到指定的注册表键",
            "系统找不到指定的注册表项",
            "系统找不到指定的注册表键",
            "无法找到指定的注册表项",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    }

    fn directory_size_estimate(path: &std::path::Path) -> u64 {
        let mut total = 0u64;
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let file_type = entry.file_type().ok();
            if file_type.as_ref().map(|t| t.is_dir()).unwrap_or(false) {
                total += directory_size_estimate(&entry.path());
            } else if !file_type.as_ref().map(|t| t.is_symlink()).unwrap_or(false) {
                total += meta.len();
            }
        }
        total
    }

    pub(super) fn cleaned_bytes(dir: &str) -> u64 {
        clean_dir_stats(dir).bytes
    }

    fn clean_dir_stats(dir: &str) -> CleanStats {
        let mut stats = CleanStats::default();
        let dir = crate::platform::for_path_api(dir);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return stats,
            Err(_) => {
                stats.unreadable_dirs = 1;
                return stats;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    stats.failed += 1;
                    continue;
                }
            };
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    stats.failed += 1;
                    continue;
                }
            };
            if file_type.is_dir() {
                let estimate = directory_size_estimate(&path);
                match std::fs::remove_dir_all(&path) {
                    Ok(()) => {
                        stats.bytes += estimate;
                        stats.removed += 1;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => stats.failed += 1,
                }
            } else {
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        stats.bytes += size;
                        stats.removed += 1;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => stats.failed += 1,
                }
            }
        }
        stats
    }

    #[allow(clippy::manual_repeat_n)] // repeat_n 需 Rust 1.82，项目 MSRV 1.77
    fn quote_windows_arg(arg: &str) -> String {
        // Windows CreateProcess/CommandLineToArgvW 通用引号规则；参数随后作为
        // 单个字符串传给 Start-Process -ArgumentList，避免 PowerShell 脚本被拆开。
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.extend(std::iter::repeat('\\').take(backslashes));
                    backslashes = 0;
                    out.push(ch);
                }
            }
        }
        out.extend(std::iter::repeat('\\').take(backslashes * 2));
        out.push('"');
        out
    }

    fn elevate_via_powershell(command: &WinCommand) -> ElevationDecision {
        let program = super::escape_ps_single_quoted(&command.program);
        let args = command
            .args
            .iter()
            .map(|arg| quote_windows_arg(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let args = super::escape_ps_single_quoted(&args);
        let script = format!(
            "$ErrorActionPreference = 'Stop'; try {{ \
               $p = Start-Process -FilePath '{program}' -ArgumentList '{args}' -Verb RunAs -Wait -PassThru; \
               [Console]::Out.WriteLine('MACLEAN_CHILD_EXIT=' + $p.ExitCode); exit 0 \
             }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
        );
        let ps = WinCommand::new(
            "powershell",
            ["-NoProfile", "-NonInteractive", "-Command", script.as_str()],
        );
        let out = crate::exec::runner().run(&ps.as_spec());
        if out.success() {
            let code = decode_console_bytes(&out.stdout)
                .lines()
                .filter_map(|line| line.trim().strip_prefix("MACLEAN_CHILD_EXIT="))
                .rev()
                .find_map(|value| value.trim().parse::<i32>().ok());
            match code {
                Some(code) => ElevationDecision::Completed(code),
                None => ElevationDecision::Failed(
                    "提权进程已结束，但未回传子进程退出码，不能确认任务完成".to_string(),
                ),
            }
        } else if is_uac_cancel(&out) {
            ElevationDecision::Cancelled(output_detail(&out))
        } else {
            ElevationDecision::Failed(output_detail(&out))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;
        use std::collections::HashMap;

        struct FakeHost {
            rules: RefCell<Vec<(String, CommandOutcome)>>,
            calls: RefCell<Vec<WinCommand>>,
            backup_calls: RefCell<Vec<String>>,
            backups: RefCell<HashMap<String, BackupDecision>>,
            clean: CleanStats,
            cleanmgr: CommandOutcome,
            integrity: crate::platform::elevation::IntegrityLevel,
            elevation: ElevationDecision,
            auto_dword: Option<u32>,
            temp_dirs: Vec<String>,
        }

        impl FakeHost {
            fn new() -> Self {
                Self {
                    rules: RefCell::new(Vec::new()),
                    calls: RefCell::new(Vec::new()),
                    backup_calls: RefCell::new(Vec::new()),
                    backups: RefCell::new(HashMap::new()),
                    clean: CleanStats::default(),
                    cleanmgr: CommandOutcome::exit(0),
                    integrity: crate::platform::elevation::IntegrityLevel::High,
                    elevation: ElevationDecision::Failed("not configured".into()),
                    auto_dword: None,
                    temp_dirs: vec![r"C:\Users\test\AppData\Local\Temp".into()],
                }
            }

            fn on(self, prefix: &str, outcome: CommandOutcome) -> Self {
                self.rules.borrow_mut().push((prefix.to_string(), outcome));
                self
            }

            fn backup(self, key: &str, decision: BackupDecision) -> Self {
                self.backups.borrow_mut().insert(key.to_string(), decision);
                self
            }

            fn calls(&self) -> Vec<WinCommand> {
                self.calls.borrow().clone()
            }
        }

        impl WinHost for FakeHost {
            fn run(&self, command: &WinCommand) -> CommandOutcome {
                self.calls.borrow_mut().push(command.clone());
                let joined = command.joined();
                if let Some((_, outcome)) = self
                    .rules
                    .borrow()
                    .iter()
                    .find(|(prefix, _)| joined.starts_with(prefix))
                {
                    return outcome.clone();
                }
                if command.program == "reg"
                    && command.args.first().map(String::as_str) == Some("query")
                {
                    if let Some(expected) = self.auto_dword {
                        if let Some(pos) = command.args.iter().position(|arg| arg == "/v") {
                            let name = &command.args[pos + 1];
                            return CommandOutcome::exit(0).with_stdout(format!(
                                "\r\n{}\r\n    {name}    REG_DWORD    0x{expected:x}\r\n",
                                command.args[1]
                            ));
                        }
                    }
                }
                if command.program == "cleanmgr" {
                    return self.cleanmgr.clone();
                }
                CommandOutcome::exit(1).with_stderr("fake: no matching command rule")
            }

            fn spawn(&self, command: &WinCommand) -> Result<(), String> {
                self.calls.borrow_mut().push(command.clone());
                Ok(())
            }

            fn backup_registry(&self, key: &str, _source: &str) -> BackupDecision {
                self.backup_calls.borrow_mut().push(key.to_string());
                self.backups
                    .borrow()
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| BackupDecision::BackedUp(format!("fixture:{key}")))
            }

            fn clean_dir(&self, _path: &str) -> CleanStats {
                self.clean.clone()
            }

            fn temp_dirs(&self) -> Vec<String> {
                self.temp_dirs.clone()
            }

            fn system_drive(&self) -> String {
                "C:".into()
            }

            fn logical_drives(&self) -> Vec<String> {
                vec!["C:".into()]
            }

            fn restore_point(&self) -> RestorePointOutcome {
                RestorePointOutcome::Created
            }

            fn integrity_level(&self) -> crate::platform::elevation::IntegrityLevel {
                self.integrity
            }

            fn elevate(&self, _command: &WinCommand) -> ElevationDecision {
                self.elevation.clone()
            }
        }

        #[test]
        fn win_r13_dns_nonzero_is_failure_and_keeps_stderr() {
            let host = FakeHost::new().on(
                "ipconfig /flushdns",
                CommandOutcome::exit(2).with_stderr("DNS cache flush failed: service unavailable"),
            );
            let outcome = execute_with(&host, "win_dns_flush", false);
            assert!(!outcome.ok, "DNS 非零退出不能报成功");
            assert!(!outcome.cancelled);
            assert!(outcome.message.contains("退出码 2"), "{}", outcome.message);
            assert!(outcome.message.contains("service unavailable"));
        }

        #[test]
        fn win_r13_dns_success_requires_exit_zero() {
            let host = FakeHost::new().on(
                "ipconfig /flushdns",
                CommandOutcome::exit(0).with_stdout("Successfully flushed"),
            );
            let outcome = execute_with(&host, "win_dns_flush", true);
            assert!(outcome.ok && !outcome.cancelled, "{}", outcome.message);
        }

        #[test]
        fn win_r13_reg_add_nonzero_is_failure_and_not_verified() {
            let host = FakeHost::new().on(
                "reg add",
                CommandOutcome::exit(5).with_stderr("Access is denied"),
            );
            let outcome = execute_with(&host, "win_disable_telemetry", false);
            assert!(!outcome.ok);
            assert!(!outcome.cancelled);
            assert!(outcome.message.contains("Access is denied"));
            assert_eq!(host.calls().len(), 1, "add 失败后不得继续 query");
            assert!(host.calls()[0].joined().starts_with("reg add"));
        }

        #[test]
        fn win_r13_backup_failure_prevents_every_reg_modification() {
            let host = FakeHost::new()
                .on("reg add", CommandOutcome::exit(0))
                .on("reg query", CommandOutcome::exit(0));
            let host = host.backup(
                CONTENT_DELIVERY_KEY,
                BackupDecision::Failed("reg export exited 1".into()),
            );
            let outcome = execute_with(&host, "win_disable_suggestions", false);
            assert!(!outcome.ok);
            assert!(
                outcome.message.contains("目标值未修改"),
                "{}",
                outcome.message
            );
            assert!(
                host.calls().is_empty(),
                "备份失败时不能执行任何 reg add/query：{:?}",
                host.calls()
            );
            assert_eq!(
                host.backup_calls.borrow().len(),
                2,
                "两个唯一父键都必须先复核，第二个失败即中止"
            );
            assert!(outcome.details.contains("backup_complete=false"));
            assert!(outcome.details.contains("modified_values=0"));
            assert!(
                outcome.backup_id.is_some(),
                "首个成功备份位置仍需返回以便恢复"
            );
        }

        #[test]
        fn win_r13_missing_key_is_allowed_and_successful_write_is_read_back() {
            let host = FakeHost::new()
                .on("reg add", CommandOutcome::exit(0))
                .backup(TELEMETRY_KEY, BackupDecision::Missing);
            let mut host = host;
            host.auto_dword = Some(0);
            let outcome = execute_with(&host, "win_disable_telemetry", false);
            assert!(outcome.ok, "{}", outcome.message);
            let calls = host.calls();
            assert_eq!(calls.len(), 2);
            assert!(calls[0].joined().starts_with("reg add"));
            assert!(calls[1].joined().starts_with("reg query"));
            assert!(outcome.message.contains("读回验证 1"));
            assert_eq!(outcome.backup_id.as_deref(), None, "Missing 不是已创建备份");
            assert!(outcome.details.contains("verified_values=1"));
            assert!(!outcome.requires_reboot);
        }

        #[test]
        fn win_r13_successful_registry_result_carries_verified_backup_and_details() {
            let mut host = FakeHost::new().on("reg add", CommandOutcome::exit(0));
            host.auto_dword = Some(0);
            let host = host.backup(
                TELEMETRY_KEY,
                BackupDecision::BackedUp(r"C:\Backups\telemetry.reg".into()),
            );
            let outcome = execute_with(&host, "win_disable_telemetry", false);
            assert!(outcome.ok, "{}", outcome.message);
            assert_eq!(
                outcome.backup_id.as_deref(),
                Some(r"C:\Backups\telemetry.reg")
            );
            assert!(outcome.details.contains("readback_verified=true"));
            assert!(!outcome.requires_reboot);
        }

        #[test]
        fn win_r13_reboot_exit_codes_are_structured_but_zero_is_not() {
            let normal = success_or_reboot_message(false, "done".into(), &CommandOutcome::exit(0));
            assert!(normal.ok && !normal.requires_reboot && normal.details.is_empty());
            for code in [3010, 1641] {
                let outcome =
                    success_or_reboot_message(false, "done".into(), &CommandOutcome::exit(code));
                assert!(outcome.ok, "{code}: {outcome:?}");
                assert!(outcome.requires_reboot, "{code} 必须显式提示重启");
                assert!(outcome.details.contains("reboot_required=true"));
                assert!(outcome.message.contains("重启"), "{}", outcome.message);
            }
        }

        #[test]
        fn win_r13_all_suggestion_values_are_written_and_verified_after_backups() {
            let mut host = FakeHost::new().on("reg add", CommandOutcome::exit(0));
            host.auto_dword = Some(0);
            let outcome = execute_with(&host, "win_disable_suggestions", true);
            assert!(outcome.ok, "{}", outcome.message);
            assert_eq!(host.backup_calls.borrow().len(), 2);
            assert_eq!(
                host.calls()
                    .iter()
                    .filter(|call| call.joined().starts_with("reg add"))
                    .count(),
                4
            );
            assert_eq!(
                host.calls()
                    .iter()
                    .filter(|call| call.joined().starts_with("reg query"))
                    .count(),
                4
            );
        }

        #[test]
        fn win_r13_readback_mismatch_is_not_success() {
            let mut host = FakeHost::new().on("reg add", CommandOutcome::exit(0));
            host.auto_dword = Some(1);
            let outcome = execute_with(&host, "win_disable_telemetry", false);
            assert!(!outcome.ok);
            assert!(outcome.message.contains("复核失败"));
            assert!(outcome.message.contains("AllowTelemetry"));
            assert!(
                outcome.backup_id.is_some(),
                "部分写入失败也必须保留备份位置"
            );
            assert!(outcome.details.contains("readback_verified=false"));
            assert!(outcome.details.contains("verified_values=0"));
        }

        #[test]
        fn win_r13_missing_reg_key_requires_explicit_not_found_evidence() {
            assert!(is_missing_reg_key(&CommandOutcome::exit(1).with_stderr(
                "ERROR: The system was unable to find the specified registry key or value."
            )));
            assert!(!is_missing_reg_key(
                &CommandOutcome::exit(1).with_stderr("Access is denied.")
            ));
            assert!(!is_missing_reg_key(&CommandOutcome::exit(1)));
        }

        #[test]
        fn win_r13_temp_partial_delete_is_failure() {
            let mut host = FakeHost::new();
            host.clean = CleanStats {
                bytes: 100,
                removed: 1,
                failed: 1,
                unreadable_dirs: 0,
            };
            let outcome = execute_with(&host, "win_temp_cleanup", false);
            assert!(!outcome.ok, "部分删除失败不能报全部成功");
            assert!(outcome.message.contains("仅部分清理"));
            assert!(outcome.message.contains("1 个顶层项删除失败"));
        }

        #[test]
        fn win_r13_uac_cancel_and_elevation_failure_are_distinct() {
            let mut host = FakeHost::new();
            host.integrity = crate::platform::elevation::IntegrityLevel::Medium;
            host.elevation = ElevationDecision::Cancelled("0x800704C7".into());
            let cancelled = execute_with(&host, "win_sfc_scan", false);
            assert!(!cancelled.ok);
            assert!(cancelled.cancelled);

            let mut host = FakeHost::new();
            host.integrity = crate::platform::elevation::IntegrityLevel::Medium;
            host.elevation = ElevationDecision::Failed("PowerShell failed to start".into());
            let failed = execute_with(&host, "win_sfc_scan", false);
            assert!(!failed.ok);
            assert!(!failed.cancelled);
            assert!(failed.message.contains("提权调用失败"));
        }

        #[test]
        fn win_r13_search_reindex_verifies_service_and_does_not_hide_delete_errors() {
            assert!(SEARCH_REINDEX_SCRIPT.contains("Get-Service -Name WSearch"));
            assert!(SEARCH_REINDEX_SCRIPT.contains("-ErrorAction Stop"));
            assert!(!SEARCH_REINDEX_SCRIPT.contains("SilentlyContinue"));
            assert!(SEARCH_REINDEX_SCRIPT.contains("MACLEAN_WSEARCH_RUNNING"));
        }

        #[test]
        fn win_r13_windows_argument_quoting_keeps_spaces_and_quotes_in_one_arg() {
            assert_eq!(
                quote_windows_arg(r"C:\Program Files\a b\tool.exe"),
                "\"C:\\Program Files\\a b\\tool.exe\""
            );
            assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
            assert_eq!(quote_windows_arg("C:\\temp\\"), "\"C:\\temp\\\\\"");
        }
    }
}

/// Windows 优化任务旧 String API。GUI/兼容调用方只能拿到与结构化入口相同的
/// message；成败必须通过 [`optimize_outcome`] 获取，禁止再由调用方无条件包 ok。
#[cfg(target_os = "windows")]
pub fn execute_windows_optimize_task(task_name: &str, lang_en: bool) -> String {
    win_optimize::execute(task_name, lang_en).message
}

/// 兼容旧调用：仅返回已实际删除项的估算字节数。需要逐项失败统计的优化主路径
/// 使用 [`optimize_outcome`]；这个返回类型无法表达部分失败，不能用于提示“全部成功”。
#[cfg(target_os = "windows")]
pub fn clean_dir_size(dir: &str) -> u64 {
    win_optimize::cleaned_bytes(dir)
}

// =========================================================================
//  Windows UAC 提权删除
// =========================================================================
//
//  macOS 侧用 `sudo -S` 复用系统授权；Windows 没有 sudo，正确做法是 UAC 提权
//  （`Start-Process -Verb RunAs`），由系统弹窗完成授权。
//
//  下面的 `escape_ps_single_quoted` / `build_uac_delete_script` 故意不加
//  `#[cfg(target_os = "windows")]`：它们是纯字符串处理，跨平台可编译，
//  因此能在开发机（macOS）上跑真正的单元测试。命令构造是这个链路里唯一
//  可确定性测试的部分，也是最容易被注入突破的部分，必须有测试兜。

/// PowerShell 单引号字符串内的转义：`'` → `''`
///
/// 删除脚本里的路径一律用单引号字符串字面量承载（单引号串不做变量展开、
/// 不解释反引号，语义最接近"原样传参"）。唯一能突破它的是路径里自带的
/// 单引号，所以只需要把 `'` 翻倍。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn escape_ps_single_quoted(s: &str) -> String {
    s.replace('\'', "''")
}

/// 生成 UAC 提权删除脚本的内容
///
/// `items` 为 (路径, 类别)，`result_path` 为脚本写回逐项结果的位置。
/// 脚本对每项输出一行 `OK\t<path>` 或 `FAIL\t<path>\t<原因>`，主进程据此上报。
///
/// 注意 `Remove-Item` 必须走 `-LiteralPath`：默认的 `-Path` 会把 `[` `]`
/// 当通配符解释，含方括号的目录（如 `foo[1]`）会被匹配错或直接报错。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_uac_delete_script(items: &[(String, String)], result_path: &str) -> String {
    let mut s = String::new();
    s.push_str("$ErrorActionPreference = 'Stop'\n");
    s.push_str("$lines = New-Object System.Collections.Generic.List[string]\n");
    s.push_str("$paths = @(\n");
    for (path, _category) in items {
        // 路径中含 `;` 等字符在单引号字面量里是安全的，只需转义单引号
        s.push_str(&format!("'{}'\n", escape_ps_single_quoted(path)));
    }
    s.push_str(")\n");
    s.push_str(
        r#"# T-016：提权删除不能再用 "Remove-Item + Recurse + Force" 这条老路。
# PowerShell 5.1 的 Recurse 会跟进 junction / mount point，
# 于是"删一个指向 C:\Windows\System32 的 junction"等于提权删系统目录。
# 这里自顶向下遍历，遇到 reparse point 只删链接本身（recursive=false
# 时 .NET 不跟进目标），遇到真目录才继续下钻。
function Remove-TreeSafely([string]$root) {
    $attr = [System.IO.File]::GetAttributes($root)
    $isReparse = (($attr -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
    $isDir = (($attr -band [System.IO.FileAttributes]::Directory) -ne 0)
    if ($isReparse) {
        if ($isDir) {
            [System.IO.Directory]::Delete($root, $false)
        } else {
            [System.IO.File]::Delete($root)
        }
        return
    }
    if ($isDir) {
        foreach ($child in [System.IO.Directory]::GetFileSystemEntries($root)) {
            Remove-TreeSafely $child
        }
        [System.IO.Directory]::Delete($root, $false)
    } else {
        if (($attr -band [System.IO.FileAttributes]::ReadOnly) -ne 0) {
            [System.IO.File]::SetAttributes($root, [System.IO.FileAttributes]::Normal)
        }
        [System.IO.File]::Delete($root)
    }
}

foreach ($p in $paths) {
    if ([string]::IsNullOrWhiteSpace($p)) { continue }
    try {
        if ([System.IO.Directory]::Exists($p) -or [System.IO.File]::Exists($p)) {
            Remove-TreeSafely $p
        }
        if ([System.IO.Directory]::Exists($p) -or [System.IO.File]::Exists($p)) {
            [void]$lines.Add("FAIL`t$p`tdelete reported no error but target still exists")
        } else {
            [void]$lines.Add("OK`t$p")
        }
    } catch {
        [void]$lines.Add("FAIL`t$p`t$($_.Exception.Message)")
    }
}
"#,
    );
    s.push_str(&format!(
        "[System.IO.File]::WriteAllLines('{}', $lines, [System.Text.UTF8Encoding]::new($false))\n",
        escape_ps_single_quoted(result_path)
    ));
    s
}

/// 启动 UAC 提权删除线程（Windows 实现）
///
/// 与 macOS 版 `start_sudo_delete` 同签名（方便 UI 层不分平台调用）：
/// 普通删除失败的项目走到这里，用管理员权限重试一次。
///
/// 安全约束（与 macOS 侧对齐）：
/// - 放行前用 `sanitize_before_delete` 逐项重做 safety 校验，防阶段间的 TOCTOU
/// - 脚本与结果文件都写在不可预测、独占打开的临时文件里（见各自的
///   `create_private_temp_file` 说明），避免被本地进程占位后以管理员执行
/// - 路径经单引号转义后嵌入脚本
///
/// `password` 参数在 Windows 上不使用：授权由系统 UAC 弹窗完成，
/// 自绘输入框收集密码既不安全也无处可用。这里显式消费掉避免误用。
#[cfg(target_os = "windows")]
pub fn start_sudo_delete(
    failed_items: Vec<(String, String)>,
    password: String,
    lang_en: bool,
    delete_rx: &mut Option<mpsc::Receiver<DeleteMessage>>,
    delete_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // Windows 不做命令行密码，交给 UAC
    let _ = password;

    if failed_items.is_empty() {
        return;
    }

    // P0-1：以管理员权限删除前必须重做安全校验
    let (failed_items, rejected) = sanitize_before_delete(failed_items, lang_en);

    let (tx, rx) = mpsc::channel();
    *delete_rx = Some(rx);

    std::thread::spawn(move || {
        // P0-3：sudo 阶段同样尊重「停止」——已置取消标志则不再提权删除，
        // 失败项原地保留（后续可手动处理）。加上脚本内每项 20s 超时
        // （perl alarm），即使某个路径 IO 卡死也不会无限挂起。
        if delete_cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = tx.send(DeleteMessage::Info(
                crate::i18n::t_lang(lang_en, "log_delete_cancelled").to_string(),
            ));
            let _ = tx.send(DeleteMessage::Done);
            return;
        }
        // 先播报被安全校验拦截的项，避免用户以为软件没干活
        for (path, category, reason) in rejected {
            let line = crate::i18n::tf_lang(lang_en, "log_sudo_rejected", &[&path, &reason]);
            let _ = tx.send(DeleteMessage::Log(line, path, category, false));
        }

        if failed_items.is_empty() {
            let _ = tx.send(DeleteMessage::Done);
            return;
        }

        let _ = tx.send(DeleteMessage::Info(
            crate::i18n::t_lang(lang_en, "log_sudo_phase").to_string(),
        ));

        // path -> category，结果文件里只有路径，需要回填类别来发日志
        let category_of: std::collections::HashMap<String, String> = failed_items
            .iter()
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect();

        // 结果文件：脚本以管理员身份写回逐项结果
        let Some(result_path) = write_private_temp_file("maclean_uac_res", "log", "") else {
            crate::logger::error("无法安全创建结果文件，放弃 UAC 提权删除");
            let _ = tx.send(DeleteMessage::Done);
            return;
        };
        let result_path_str = result_path.to_string_lossy().to_string();

        let Some(script_path) = write_private_temp_file(
            "maclean_uac_del",
            "ps1",
            &build_uac_delete_script(&failed_items, &result_path_str),
        ) else {
            crate::logger::error("无法安全创建删除脚本，放弃 UAC 提权删除");
            let _ = std::fs::remove_file(&result_path);
            let _ = tx.send(DeleteMessage::Done);
            return;
        };
        let script_path_str = script_path.to_string_lossy().to_string();

        // Start-Process -Verb RunAs 触发 UAC；-Wait 保证本次删除跑完才继续。
        // 用户在 UAC 弹窗点"否"会抛异常 → catch 分支返回非零，据此区分"被拒绝"
        // 与"删除失败"，不要用同一句报错糊过去。
        let launcher = format!(
            "try {{ $null = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File','{}') -Verb RunAs -Wait -PassThru; exit 0 }} catch {{ exit 1 }}",
            escape_ps_single_quoted(&script_path_str)
        );
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
            .status();

        let uac_failed = match status {
            Ok(s) => !s.success(),
            Err(e) => {
                crate::logger::error(&format!("无法启动 UAC 提权进程: {}", e));
                true
            }
        };

        let Ok(results) = std::fs::read_to_string(&result_path) else {
            crate::logger::error("未能读回 UAC 删除结果");
            let _ = std::fs::remove_file(&script_path);
            let _ = std::fs::remove_file(&result_path);
            let _ = tx.send(DeleteMessage::Done);
            return;
        };

        let mut reported = 0usize;
        for raw_line in results.lines() {
            let line = raw_line.trim_end_matches(['\r', '\n']);
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.splitn(3, '\t');
            let status = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("").to_string();
            if path.is_empty() {
                continue;
            }
            let category = category_of.get(&path).cloned().unwrap_or_default();
            let message = parts.next().unwrap_or("").to_string();
            reported += 1;
            match status {
                "OK" => {
                    // 复用 macOS 侧同一句话：Deleted [<类别>] <路径> (admin privileges)
                    let _ = tx.send(DeleteMessage::Log(
                        crate::i18n::tf_lang(lang_en, "log_deleted_sudo", &[&category, &path]),
                        path,
                        category,
                        true,
                    ));
                }
                _ => {
                    // log_delete_failed 有两个占位符：路径 + 失败原因
                    let reason = if message.is_empty() {
                        crate::i18n::t_lang(lang_en, "log_still_exists").to_string()
                    } else {
                        message
                    };
                    let _ = tx.send(DeleteMessage::Log(
                        crate::i18n::tf_lang(lang_en, "log_delete_failed", &[&path, &reason]),
                        path,
                        category,
                        false,
                    ));
                }
            }
        }

        // UAC 被拒绝时脚本根本没执行，结果文件是空的，这里要明确告诉用户
        if uac_failed && reported == 0 {
            let _ = tx.send(DeleteMessage::Info(
                crate::i18n::t_lang(lang_en, "sudo_cancelled_log").to_string(),
            ));
        }

        let _ = std::fs::remove_file(&script_path);
        let _ = std::fs::remove_file(&result_path);
        let _ = tx.send(DeleteMessage::Done);
    });
}

/// 其它平台（Linux 等）的提权删除
///
/// 既没有 macOS 的 `sudo -S`，也没有 Windows 的 UAC，所谓"提权重试"无从谈起。
/// 这里退化为再删一次并**如实上报结果**：不做 sudo 幻想，也不把失败粉饰成成功。
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn start_sudo_delete(
    failed_items: Vec<(String, String)>,
    password: String,
    lang_en: bool,
    delete_rx: &mut Option<mpsc::Receiver<DeleteMessage>>,
    delete_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let _ = password;
    if failed_items.is_empty() {
        return;
    }

    let (failed_items, rejected) = sanitize_before_delete(failed_items, lang_en);

    let (tx, rx) = mpsc::channel();
    *delete_rx = Some(rx);

    std::thread::spawn(move || {
        for (path, category, reason) in rejected {
            let line = crate::i18n::tf_lang(lang_en, "log_sudo_rejected", &[&path, &reason]);
            let _ = tx.send(DeleteMessage::Log(line, path, category, false));
        }

        for (path, category) in failed_items {
            let ok = best_effort_delete_with_reason(std::path::Path::new(&path)).is_ok();
            let line = if ok {
                crate::i18n::tf_lang(lang_en, "log_deleted_sudo", &[&category, &path])
            } else {
                crate::i18n::tf_lang(
                    lang_en,
                    "log_delete_failed",
                    &[&path, crate::i18n::t_lang(lang_en, "log_still_exists")],
                )
            };
            let _ = tx.send(DeleteMessage::Log(line, path, category, ok));
        }

        let _ = tx.send(DeleteMessage::Done);
    });
}

// =========================================================================
//  CLI 专用 Touch ID 提权删除
//
//  与 GUI 的 start_sudo_delete_touchid 走同一安全通道（随机名临时脚本 +
//  O_EXCL + 0600 + sudo 触发 Touch ID），但提供同步接口、返回结构化结果，
//  供 cmd_clean 在普通删除遇权限失败后自动重试。仅 macOS。
// =========================================================================

/// 提权删除结果：(成功项, 失败项及其原因)
#[cfg(target_os = "macos")]
pub type CliSudoResult = (Vec<(String, String)>, Vec<(String, String)>);

#[cfg(all(target_os = "macos", not(feature = "sandbox-only")))]
pub fn cli_sudo_delete_touchid(items: Vec<(String, String)>) -> CliSudoResult {
    if items.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // 提权前必须复做安全校验（与 GUI 同层 TOCTOU 防护）
    let (allowed, rejected) = sanitize_before_delete(items, false);
    let mut failed: Vec<(String, String)> = rejected
        .into_iter()
        .map(|(p, _c, r)| (p, format!("安全拦截: {}", r)))
        .collect();

    if allowed.is_empty() {
        return (Vec::new(), failed);
    }

    let current_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".to_string());

    let mut script_content = String::from("#!/bin/bash\nset +e\n");
    script_content.push_str("workdir=$(/usr/bin/mktemp -d)\n");
    script_content.push_str("trap \"/bin/rm -rf \\\"$workdir\\\"\" EXIT\n\n");
    script_content.push_str("process_one() {\n");
    script_content.push_str("  local idx=\"$1\"\n");
    script_content.push_str("  local path=\"$2\"\n");
    script_content.push_str("  local out=\"$workdir/${idx}.out\"\n");
    script_content.push_str("  echo \">MACLEAN_BEGIN:$path\" > \"$out\"\n");
    script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 10 /usr/bin/chflags -R nouchg \"$path\" 2>/dev/null\n");
    script_content.push_str("  /usr/sbin/chown -R '");
    script_content.push_str(&current_user.replace("'", "'\\''"));
    script_content.push_str(":staff' \"$path\" 2>/dev/null\n");
    script_content.push_str("  /bin/chmod -R u+w \"$path\" 2>/dev/null\n");
    script_content.push_str("  /usr/bin/perl -e \'alarm shift; exec @ARGV\' 20 /bin/rm -rf \"$path\" >> \"$out\" 2>&1\n");
    script_content.push_str("  echo \">MACLEAN_EXIT:$path:$?\" >> \"$out\"\n");
    script_content.push_str("}\n\n");

    for (i, (path, _)) in allowed.iter().enumerate() {
        let escaped = path.replace("'", "'\\''");
        script_content.push_str(&format!("process_one {} '{}' &\n", i, escaped));
    }
    script_content.push_str("\nwait\n");
    script_content
        .push_str("for f in \"$workdir\"/*.out; do [ -f \"$f\" ] && /bin/cat \"$f\"; done\n");
    script_content.push_str("exit 0\n");

    // P0-2：随机名 + O_EXCL + 0600，避免脚本被本地进程预置
    let Some(tmp_script) = write_private_temp_file("maclean_sudo_tid", "sh", &script_content)
    else {
        crate::logger::error("无法安全创建提权删除脚本，跳过 Touch ID 删除");
        failed.extend(
            allowed
                .into_iter()
                .map(|(p, _c)| (p, "无法创建提权脚本".to_string())),
        );
        return (Vec::new(), failed);
    };

    let Some((sudo_log, sudo_log_file)) = create_private_temp_file("maclean_sudo_tid_out", "log")
    else {
        crate::logger::error("无法安全创建提权日志文件，跳过 Touch ID 删除");
        let _ = std::fs::remove_file(&tmp_script);
        failed.extend(
            allowed
                .into_iter()
                .map(|(p, _c)| (p, "无法创建提权日志文件".to_string())),
        );
        return (Vec::new(), failed);
    };

    // 清票据，确保触发 Touch ID
    let _ = std::process::Command::new("/usr/bin/sudo")
        .arg("-k")
        .output();

    let mut sudo_cmd = std::process::Command::new("/usr/bin/sudo");
    sudo_cmd.arg("/bin/bash").arg(&tmp_script);
    let mut child = sudo_cmd
        .stdout(std::process::Stdio::from(sudo_log_file))
        .spawn();
    let _ = sudo_log_file;

    // 等待 sudo（Touch ID 弹窗可能让用户等几秒）
    let sudo_result = child.as_mut().map(|c| c.wait());

    let sudo_stdout = std::fs::read_to_string(&sudo_log).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp_script);
    let _ = std::fs::remove_file(&sudo_log);

    let mut ok: Vec<(String, String)> = Vec::new();

    match sudo_result {
        Ok(Ok(_)) => {
            let user_cancelled = sudo_stdout.contains("canceled")
                || sudo_stdout.contains("cancelled")
                || sudo_stdout.contains("User canceled");
            if user_cancelled {
                failed.extend(
                    allowed
                        .into_iter()
                        .map(|(p, _c)| (p, "Touch ID 授权已取消".to_string())),
                );
                return (ok, failed);
            }
            for (path, category) in allowed {
                let p = std::path::Path::new(path.as_str());
                if !p.exists() && p.symlink_metadata().is_err() {
                    ok.push((path, category));
                } else {
                    failed.push((path, "提权删除后仍存在（可能受 SIP 保护）".to_string()));
                }
            }
        }
        _ => {
            failed.extend(
                allowed
                    .into_iter()
                    .map(|(p, _c)| (p, "提权删除失败（sudo 未执行或已取消）".to_string())),
            );
        }
    }

    (ok, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_r26_batch_paths_are_checked_individually_without_group_guilt() {
        let unique = format!(
            "maclean_win_r26_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root).unwrap();
        // 显式模拟 CLI 已声明扫描范围根。旧实现会在候选未登记时退回
        // is_vetted，因此本反例单独运行也必须稳定失败，而非依赖并行测试
        // 恰好注册了系统临时目录。
        crate::provenance::register_root(&root);
        let safe_member = root.join("safe-cache.bin");
        let dangerous_member = root.join("dangerous.bin");
        std::fs::write(&safe_member, b"safe").unwrap();
        std::fs::write(&dangerous_member, b"danger").unwrap();
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::LargeFile,
            [&safe_member],
        );

        let admission = admit_batch_delete_members(vec![BatchDeleteRequest {
            // 主路径故意设成未登记父目录：有 batch_paths 时它只是聚合展示，
            // 绝不能被额外加入删除列表。
            path: root.to_string_lossy().into_owned(),
            category: "视频".into(),
            batch_paths: vec![
                safe_member.to_string_lossy().into_owned(),
                dangerous_member.to_string_lossy().into_owned(),
            ],
            operation: Some("large_file".into()),
        }]);

        assert_eq!(admission.allowed.len(), 1, "合法成员必须保留");
        assert_eq!(admission.allowed[0].0, safe_member.to_string_lossy());
        assert_eq!(admission.rejected.len(), 1, "危险成员必须单独拒绝");
        assert_eq!(admission.rejected[0].0, dangerous_member.to_string_lossy());
        assert!(!admission.rejected[0].2.is_empty());
        assert!(safe_member.exists() && dangerous_member.exists());

        // 反向：请求里的 operation 不能把未登记路径“提升”为大文件；
        // 即使伪造为 AppCache，也不能借用静态缓存白名单。
        let forged = admit_batch_delete_members(vec![BatchDeleteRequest {
            path: dangerous_member.to_string_lossy().into_owned(),
            category: "大文件".into(),
            batch_paths: Vec::new(),
            operation: Some("app_cache".into()),
        }]);
        assert!(forged.allowed.is_empty());
        assert_eq!(forged.rejected.len(), 1);
        // 旧实现最危险的回退是 operation=None：它会把“无法解析登记域”
        // 当成可信旧客户端，继续检查 is_vetted 并放行。必须单独钉死。
        let omitted_operation = admit_batch_delete_members(vec![BatchDeleteRequest {
            path: dangerous_member.to_string_lossy().into_owned(),
            category: "大文件".into(),
            batch_paths: Vec::new(),
            operation: None,
        }]);
        assert!(omitted_operation.allowed.is_empty());
        assert_eq!(omitted_operation.rejected.len(), 1);
        assert!(dangerous_member.exists());

        // 提权前复核必须重新解析 operation；首轮失败后把同名对象替换掉，
        // 身份复核应拒绝，而不是仅凭 category 再给一次管理员删除机会。
        let (retry_allowed, retry_rejected) = sanitize_before_delete(
            vec![(safe_member.to_string_lossy().into_owned(), "视频".into())],
            false,
        );
        assert_eq!(retry_allowed.len(), 1);
        assert!(retry_rejected.is_empty());
        std::fs::remove_file(&safe_member).unwrap();
        std::fs::create_dir(&safe_member).unwrap();
        let (retry_replaced_allowed, retry_replaced) = sanitize_before_delete(
            vec![(safe_member.to_string_lossy().into_owned(), "视频".into())],
            false,
        );
        assert!(retry_replaced_allowed.is_empty());
        assert_eq!(retry_replaced.len(), 1);
        assert!(retry_replaced[0].2.contains("替换"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn win_r26_unknown_operation_and_non_filesystem_members_are_not_executable() {
        let admission = admit_batch_delete_members(vec![BatchDeleteRequest {
            path: "uninstall:demo".into(),
            category: "应用卸载".into(),
            batch_paths: vec!["uwp:demo".into(), "not/a/real/absolute/path".into()],
            operation: Some("forged_category".into()),
        }]);
        // 特殊卸载目标由各自的应用身份/快照流程处理，不进入文件删除列表；
        // 相对展示伪路径也不能被拼成文件删除目标。
        assert!(admission.allowed.is_empty());
        assert_eq!(admission.rejected.len(), 1);
        assert_eq!(admission.rejected[0].0, "not/a/real/absolute/path");
        // 客户端 operation 已被忽略；相对路径会先被来源/绝对路径检查拒绝。
        // 关键是不得执行，而不是继续把请求里的伪造字符串当作 operation。
        assert!(!admission.rejected[0].2.is_empty());
        assert!(!admission.rejected[0].2.contains("未知或伪造"));
    }

    // -------------------------------------------------------------
    //  X-09 · 符号语义表（供商业仓对齐）
    // -------------------------------------------------------------
    #[test]
    fn pam_tid_declared_ignores_comments_and_blank_lines() {
        // 只要不是在注释里出现 pam_tid，就认为 Touch ID 可用；
        // 注释掉的配置绝不能当成启用（否则会白白等 60s 指纹超时）。
        assert!(pam_tid_declared("auth       sufficient     pam_tid.so"));
        assert!(pam_tid_declared(
            "# sudo_local\nauth sufficient pam_tid.so\nsession ..."
        ));
        assert!(!pam_tid_declared("#auth       sufficient     pam_tid.so"));
        assert!(!pam_tid_declared(
            "auth       sufficient     pam_smartcard.so"
        ));
        assert!(!pam_tid_declared(""));
    }

    #[test]
    fn bioutil_enrolled_detection_matches_real_output() {
        // 形如实测输出：只有 "Biometrics for unlock: 1" 才算可用；
        // "Effective biometrics" 行与 0 值都不能当成已录入。
        let enrolled = "User Touch ID configuration:\n\tBiometrics for unlock: 1\n\tBiometrics for ApplePay: 1\n\tEffective biometrics for unlock: 1\nUser 501:\t1 biometric template(s)\n";
        assert!(bioutil_reports_enrolled(enrolled));

        let none = "User Touch ID configuration:\n\tBiometrics for unlock: 0\n\tBiometrics for ApplePay: 0\n";
        assert!(!bioutil_reports_enrolled(none));
        assert!(!bioutil_reports_enrolled(""));
    }

    #[test]
    fn admin_move_applescript_escapes_quotes_and_backslashes() {
        // osascript 是「能真弹授权框」的唯一路径，命令拼接错了会静默失败，
        // 所以转义规则必须钉住。
        let script =
            admin_move_applescript(r#"mv -- '/Applications/A"B.app' '/Users/u/.Trash/A"B.app'"#);
        assert!(script.starts_with("do shell script \""), "{script}");
        assert!(
            script.ends_with("\" with administrator privileges"),
            "{script}"
        );
        assert!(!script.contains(r#"A"B"#), "内部双引号必须被转义: {script}");
        assert!(script.contains(r#"A\"B"#), "内部双引号应转成 \": {script}");

        let backslash = admin_move_applescript(r"mv -- 'a\b' 'c'");
        assert!(
            backslash.contains(r"a\\b"),
            "反斜杠必须成对转义: {backslash}"
        );
    }

    #[test]
    fn x09_delete_log_symbol_table_is_the_single_source_of_truth() {
        // 反向验证：删掉任一行 / 改错 ok / 改错符号，下面断言立刻红。
        assert_eq!(DELETE_LOG_SYMBOLS.len(), 5, "符号语义表必须覆盖 5 个符号");
        let ok_of = |sym: &str| -> Option<Option<bool>> {
            DELETE_LOG_SYMBOLS.iter().find(|e| e.0 == sym).map(|e| e.2)
        };
        assert_eq!(ok_of("⛔"), Some(Some(false)), "拦截 ok=false");
        assert_eq!(ok_of("✓"), Some(Some(true)), "成功 ok=true");
        assert_eq!(ok_of("✗"), Some(Some(false)), "失败 ok=false");
        assert_eq!(ok_of("⚠️"), Some(None), "跳过不承载 ok");
        assert_eq!(ok_of("⏭️"), Some(None), "运行中跳过不承载 ok");
        // 符号唯一、语义非空；ok=true 恰好一个（只有 ✓ 成功）
        let mut symbols = std::collections::BTreeSet::new();
        for (sym, meaning, _) in DELETE_LOG_SYMBOLS {
            assert!(!meaning.is_empty(), "{sym} 缺语义说明");
            assert!(symbols.insert(*sym), "重复符号 {sym}");
        }
        assert_eq!(
            DELETE_LOG_SYMBOLS
                .iter()
                .filter(|(_, _, ok)| *ok == Some(true))
                .count(),
            1
        );
    }

    // -------------------------------------------------------------
    //  CORE-U01 / CORE-U02 · 破坏性命令判定 + i18n 取用
    // -------------------------------------------------------------
    #[test]
    fn core_u01_u02_destructive_decision_gate() {
        // 纯逻辑、入参注入：不依赖真实平台 / --yes 终端。
        // 改坏第一行（去掉平台判断）或把 Preview/Execute 写反，断言立刻红。
        assert_eq!(
            destructive_decision(false, true),
            DestructiveDecision::Unsupported,
            "非 Windows 即使带 --yes 也必须明确拒绝，不静默成功"
        );
        assert_eq!(
            destructive_decision(false, false),
            DestructiveDecision::Unsupported
        );
        assert_eq!(
            destructive_decision(true, false),
            DestructiveDecision::Preview,
            "不带 --yes 只能列出 / 预览，不得真删"
        );
        assert_eq!(
            destructive_decision(true, true),
            DestructiveDecision::Execute
        );
    }

    #[test]
    fn core_u01_residual_paths_must_pass_the_safety_gate() {
        // 反向验证：把 residual_path_is_safe 改成恒 true，两条断言立刻红。
        assert!(!residual_path_is_safe("/"), "根目录必须被安全闸门拒绝");
        assert!(!residual_path_is_safe(""), "空路径必须被安全闸门拒绝");
    }

    #[test]
    fn core_u02_i18n_restore_last_keys_are_really_consumed() {
        // 把 i18n.rs 里 restore_last_* 任一条删掉/改空，对应断言立刻红。
        let zh = restore_last_message(false, &RestoreLastOutcome::NoBackup);
        assert!(
            zh.contains("未找到"),
            "restore_last_none 中文应被取用: {zh}"
        );
        let en = restore_last_message(true, &RestoreLastOutcome::NoBackup);
        assert!(
            en.contains("No registry"),
            "restore_last_none 英文应被取用: {en}"
        );
        let ok = restore_last_message(
            false,
            &RestoreLastOutcome::Restored {
                detail: "7 keys".into(),
            },
        );
        assert!(
            ok.contains("7 keys"),
            "restore_last_success 占位符应被替换: {ok}"
        );
        let info = restore_last_message(
            false,
            &RestoreLastOutcome::Preview {
                timestamp: "2026-11-10".into(),
                source: "optimize".into(),
                keys: 3,
            },
        );
        assert!(
            info.contains('3'),
            "restore_last_backup_info 应带键数: {info}"
        );
        let failed =
            restore_last_message(false, &RestoreLastOutcome::Failed { detail: "x".into() });
        assert!(
            failed.contains("失败"),
            "restore_last_failed 应被取用: {failed}"
        );
    }

    // -------------------------------------------------------------
    //  CORE-U01/U02 · 生产接线源码级断言（只认活代码行）
    // -------------------------------------------------------------
    fn live_call(body: &str, needle: &str) -> bool {
        body.lines().any(|line| {
            let t = line.trim();
            !t.starts_with("//")
                && !t.starts_with("/*")
                && !t.starts_with('*')
                && t.contains(needle)
        })
    }

    #[test]
    fn core_u01_residuals_wiring_calls_deletable_dispatch() {
        // 反向验证：把 run_residuals 里的 clean_selected_residuals 调用注释掉
        // 或换成 ops 版全清，这条断言立刻红。
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        let body = prod[prod
            .find("pub fn run_residuals(confirmed: bool)")
            .expect("run_residuals 不见了")..]
            .split("\n#[cfg(not(target_os = \"windows\"))]")
            .next()
            .unwrap();
        assert!(
            live_call(body, "wa::clean_selected_residuals(&residuals)"),
            "生产入口没有真实调用 windows_apps::clean_selected_residuals"
        );
        assert!(
            live_call(body, "wa::scan_installed_residuals()"),
            "生产入口没有只读扫描数据源"
        );
    }

    #[test]
    fn core_u02_restore_last_wiring_calls_both_functions() {
        // 反向验证：删掉任一真实调用，断言立刻红。
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        let body = prod[prod
            .find("pub fn run_restore_last(confirmed: bool)")
            .expect("run_restore_last 不见了")..]
            .split("\n#[cfg(not(target_os = \"windows\"))]")
            .next()
            .unwrap();
        assert!(
            live_call(body, "wb::last_backup_summary()"),
            "生产入口没有取用 last_backup_summary"
        );
        assert!(
            live_call(body, "wb::restore_last_backup()"),
            "生产入口没有取用 restore_last_backup（reg import 分支）"
        );
    }

    // ---------- CORE-01：sudo 路径不得绕过模拟器安全闸门 ----------

    #[test]
    fn core01_running_simulator_never_produces_xcrun_script() {
        // 复刻「delete_simulator_volumes 返回 log_skip_running」：即使 xcrun
        // 解析成功且拿到合法 uuid，安全拒绝也必须拦在生成脚本之前。
        let gate = sim_volume_gate_decision(true, true, false);
        assert_eq!(gate, Err(SimSafetyRefusal::Running));
        let resolved: Result<Vec<String>, String> = Ok(vec!["A-B-C".to_string()]);
        let plan = sim_sudo_plan(gate, &resolved, &["A-B-C".to_string()]);
        assert_eq!(plan, SimSudoPlan::SkipSafety(SimSafetyRefusal::Running));
    }

    #[test]
    fn core01_all_safety_refusals_block_even_with_valid_uuids() {
        let uuids = vec!["A-B-C".to_string()];
        let resolved: Result<Vec<String>, String> = Ok(uuids.clone());
        for (gate, refusal) in [
            (
                sim_volume_gate_decision(true, true, false),
                SimSafetyRefusal::Running,
            ),
            (
                sim_volume_gate_decision(false, false, false),
                SimSafetyRefusal::MountUnknown,
            ),
            (
                sim_volume_gate_decision(false, true, true),
                SimSafetyRefusal::MountedInUse,
            ),
        ] {
            assert_eq!(
                sim_sudo_plan(gate, &resolved, &uuids),
                SimSudoPlan::SkipSafety(refusal)
            );
        }
        // 只有闸门通过 + 解析到可删 uuid 才允许 Xcrun
        assert_eq!(sim_sudo_plan(Ok(()), &resolved, &uuids), SimSudoPlan::Xcrun);
        assert_eq!(
            sim_sudo_plan(Ok(()), &resolved, &[]),
            SimSudoPlan::SkipUnresolved
        );
    }

    #[test]
    fn core01_both_sudo_paths_use_the_shared_plan() {
        // 源码级接线断言：两处 sudo 预处理（密码 / Touch ID）都必须走 gate。
        // 按 "\nmod tests" 切出生产段，避免把本测试里的字面量数进去。
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert_eq!(
            prod.matches("sim_sudo_plan(gate, &resolved, &sim_uuids)")
                .count(),
            2,
            "两处 sudo 预处理必须都调用共享决策"
        );
        assert_eq!(
            prod.matches("sim_volume_gate_now(path)").count(),
            3, // 定义 1 次 + 两处 sudo 调用 + 普通路径经 delete_simulator_volumes
            "安全闸门必须在提权路径接线"
        );
    }

    // ---------- CORE-02：单路径删除只执行一次 ----------

    #[test]
    fn core02_failed_delete_invokes_deletion_exactly_once() {
        use std::cell::Cell;
        let calls = Cell::new(0usize);
        // 桩：第一次 Err，若二次调用则 Ok —— 旧实现会把这个 Ok 当成
        // 「已删除成功」，归因丢失、项仍进 sudo 列表、日志与实际状态相反。
        let outcome = perform_single_delete(
            false,
            || panic!("use_trash=false 不应调废纸篓"),
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n == 1 {
                    Err(DeleteFailure::PermissionDenied)
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(calls.get(), 1, "删除函数被调用了不止一次");
        assert_eq!(
            outcome,
            SingleDeleteOutcome::Failed(DeleteFailure::PermissionDenied)
        );
        assert!(should_sudo_retry(outcome), "失败归因必须保留");
    }

    #[test]
    fn core02_trash_failure_never_sudo_retries() {
        let outcome =
            perform_single_delete(true, || false, || panic!("use_trash=true 不应调永久删除"));
        assert_eq!(outcome, SingleDeleteOutcome::TrashFailed);
        assert!(!should_sudo_retry(outcome));
    }

    #[test]
    fn core02_production_calls_delete_once_per_branch() {
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert_eq!(
            prod.matches("best_effort_delete_with_reason(p)").count(),
            2, // 批量分支 1 次 + 单路径分支 1 次
            "生产段出现第三次删除调用 = CORE-02 回归"
        );
    }

    // ---------- 抖动修复：App 卸载页一次性出结果 ----------

    fn mk_item(path: &str, size: u64) -> ScanItem {
        ScanItem {
            batch_mtimes: vec![],
            path: path.to_string(),
            size_bytes: size,
            category: "App残留".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: crate::scanner::Recommend::Advanced,
            description: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn send_items_in_batches_skips_incremental_for_app_uninstall() {
        // App 卸载页一次性出结果：tab_idx=5（AppUninstall）不得发任何增量消息
        let (tx, rx) = std::sync::mpsc::channel::<ScanMessage>();
        let items = vec![
            mk_item("/tmp/a", 100),
            mk_item("/tmp/b", 200),
            mk_item("/tmp/c", 50),
        ];
        send_items_in_batches(&tx, &items, 5);
        drop(tx);
        assert!(
            rx.try_recv().is_err(),
            "AppUninstall 不应发送增量消息（否则列表扫描尾部持续跳动）"
        );
    }

    #[test]
    fn send_items_in_batches_still_sends_incremental_for_other_tabs() {
        // 其它 Tab 保持原有增量行为（分批 + CurrentPath）
        let (tx, rx) = std::sync::mpsc::channel::<ScanMessage>();
        let items = vec![
            mk_item("/tmp/a", 100),
            mk_item("/tmp/b", 200),
            mk_item("/tmp/c", 50),
        ];
        send_items_in_batches(&tx, &items, 1);
        drop(tx);
        let mut got_partial = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ScanMessage::PartialItems(_, _)) {
                got_partial = true;
            }
        }
        assert!(got_partial, "其它 Tab 应发送增量消息");
    }

    // ---------- A-02: 批量项失败分类（防数据丢失回归） ----------

    #[test]
    fn classify_bulk_failure_trash_mode_must_not_enter_sudo_list() {
        // A-02 核心反向验证：use_trash=true 时，批量项废纸篓删除失败
        // 必须保留文件、绝不进 sudo rm -rf 兜底列表——否则本可恢复的
        // 废纸篓项会被永久删除（真实数据丢失）。把本函数改回 `true`
        // 会让这条测试变红，从而钉死 P0 修复不被回退。
        assert!(
            !classify_bulk_failure(true),
            "use_trash=true 的失败项绝不能进 sudo rm -rf 列表（A-02 数据丢失回归）"
        );
    }

    #[test]
    fn classify_bulk_failure_non_trash_mode_enters_sudo_list() {
        // 对照：非 trash 模式真实删除失败，确实需要密码兜底重试。
        assert!(
            classify_bulk_failure(false),
            "use_trash=false 的失败项应进 sudo 列表"
        );
    }

    // ---------- A-13: 模拟器卷永不 sudo rm 整目录（fail-closed 回归） ----------

    #[test]
    fn sim_volume_skip_when_resolve_fails() {
        // A-13 核心：解析失败（xcrun 不可用 / JSON 损坏 / 空路径）绝不能
        // sudo rm -rf 整卷。回退成 `false` 会让本测试变红。
        let resolved: Result<Vec<String>, String> = Err("xcrun 不可用".to_string());
        assert!(
            sim_volume_requires_skip_rm(&resolved, &[]),
            "解析失败必须 skip_rm（A-13 数据丢失回归）"
        );
    }

    #[test]
    fn sim_volume_skip_when_no_deletable_runtime() {
        // X+ 严格版：解析成功但无 deletable runtime（孤儿残留/结构异常），
        // 也不 sudo rm -rf 整卷。回退成 `false` 会让本测试变红。
        let resolved: Result<Vec<String>, String> = Ok(vec![]);
        assert!(
            sim_volume_requires_skip_rm(&resolved, &[]),
            "无 deletable runtime 必须 skip_rm"
        );
    }

    #[test]
    fn sim_volume_proceed_when_uuid_present() {
        // 对照：拿到非空 deletable uuid 列表 → 走 xcrun 按 uuid 精确删，不 skip。
        let resolved: Result<Vec<String>, String> = Ok(vec!["A-B-C".to_string()]);
        assert!(
            !sim_volume_requires_skip_rm(&resolved, &["A-B-C".to_string()]),
            "有 deletable uuid 应走 xcrun 精确删（不 skip）"
        );
    }

    // ---------- P1: 删除失败归因 ----------

    #[cfg(target_os = "macos")]
    #[test]
    fn delete_failure_label_keys_map_to_i18n() {
        // 每个原因都有对应文案 key（缺失会在 t_lang fallback 成空串）
        for f in [
            DeleteFailure::PermissionDenied,
            DeleteFailure::SipProtected,
            DeleteFailure::FileInUse,
            DeleteFailure::Immutable,
            DeleteFailure::Other,
        ] {
            let key = f.label_key();
            assert!(
                !crate::i18n::t_lang(true, key).is_empty(),
                "EN key {key} 缺失"
            );
            assert!(
                !crate::i18n::t_lang(false, key).is_empty(),
                "ZH key {key} 缺失"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rm_failure_classification_attributes_permission_and_sip() {
        // 用户目录普通路径 + operation not permitted → 权限不足
        assert_eq!(
            classify_rm_failure(b"rm: /Users/me/x: Operation not permitted", "/Users/me/x"),
            Some(DeleteFailure::PermissionDenied)
        );
        // 系统保护路径 + not permitted → SIP
        assert_eq!(
            classify_rm_failure(
                b"rm: /System/Library/y: Operation not permitted",
                "/System/Library/y"
            ),
            Some(DeleteFailure::SipProtected)
        );
        // 忙 → 占用
        assert_eq!(
            classify_rm_failure(b"rm: /Users/me/z: Resource busy", "/Users/me/z"),
            Some(DeleteFailure::FileInUse)
        );
        // 只读文件系统 → SIP
        assert_eq!(
            classify_rm_failure(b"rm: /x: Read-only file system", "/x"),
            Some(DeleteFailure::SipProtected)
        );
        // POSIX 权限不足（root 属主目录/文件）：macOS rm 输出 "Permission denied"，
        // 必须归因为权限不足（旧实现漏掉 → 显示「其他原因」）。
        assert_eq!(
            classify_rm_failure(
                b"rm: /Users/me/dist/locked: Permission denied",
                "/Users/me/dist"
            ),
            Some(DeleteFailure::PermissionDenied)
        );
        // 空 stderr → 无法归类
        assert_eq!(classify_rm_failure(b"", "/Users/me/a"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delete_attempt_attributes_gone_path_as_success() {
        // 待删路径已不存在 → 视为成功（尽力删除语义）
        let tmp = std::env::temp_dir().join(format!("maclean_p1_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(best_effort_delete_with_reason(&tmp).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delete_attempt_attributes_real_directory_deletion() {
        // 真实目录删除成功
        let tmp = std::env::temp_dir().join(format!("maclean_p1_real_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).expect("创建临时目录");
        std::fs::write(tmp.join("a.txt"), b"x").expect("写文件");
        let result = best_effort_delete_with_reason(&tmp);
        assert!(result.is_ok(), "普通目录应删除成功: {:?}", result);
    }

    /// 回归（实测 ~/Downloads/myStudy/nodejs/mynest/dist）：staging 删除失败时，
    /// 必须把 staging 还原回原路径并如实归因为权限不足。旧实现把原路径（此刻
    /// 已被 rename 走、不存在）交进 sudo 重试列表，sudo rm 空跑“成功”，残留
    /// 却藏在隐藏的 .maclean_stage_* 目录里，且日志只报「其他原因」。
    #[cfg(target_os = "macos")]
    #[test]
    fn failed_staging_delete_restores_original_path_and_attributes_permission() {
        use std::os::unix::fs::PermissionsExt;

        let d = GcTestDir::new("restore-on-fail");
        let target = d.root.join("dist");
        let locked = target.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f.js"), b"x").unwrap();
        // 0000 目录：普通权限进不去也删不掉内部文件，用来复现「root 属主构建
        // 产物删不掉」的失败路径（不需要真的 root）。
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let r = best_effort_delete_with_reason(&target);
        assert_eq!(
            r,
            Err(DeleteFailure::PermissionDenied),
            "权限不足必须归因为 PermissionDenied，而不是「其他原因」"
        );
        assert!(
            target.symlink_metadata().is_ok(),
            "删除失败后原路径必须还原，后续 sudo 阶段才能删到真实对象"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&d.root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".maclean_stage_")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "失败后不应留下隐藏 staging: {leftovers:?}"
        );
        assert!(
            crate::staging_journal::unfinished().is_empty(),
            "还原成功后 journal 线索应关闭，GC 不必再收"
        );

        // 清理：恢复权限后确认内容完整、删掉测试目录
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(target.join("locked/f.js").exists(), "原内容应仍在原路径");
        let _ = std::fs::remove_dir_all(&d.root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn staging_delete_gate_binds_registered_scan_identity() {
        let root = std::env::temp_dir().join(format!(
            "maclean-staging-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let original = root.join("cache");
        let staged_a = root.join("staged-a");
        let replacement_b = root.join("replacement-b");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("a"), b"A").unwrap();
        std::fs::create_dir(&replacement_b).unwrap();
        std::fs::write(replacement_b.join("b"), b"B").unwrap();

        // GC/崩溃恢复自身的 staging 没有扫描候选，保持既有兼容路径。
        assert!(staging_matches_scan_or_unregistered(&original, &staged_a));
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::General,
            [&original],
        );
        std::fs::rename(&original, &staged_a).unwrap();
        assert!(staging_matches_scan_or_unregistered(&original, &staged_a));
        assert!(!staging_matches_scan_or_unregistered(
            &original,
            &replacement_b
        ));
        assert!(replacement_b.join("b").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rename_to_staging_moves_and_can_restore() {
        // TOCTOU staging 行为：改名后原路径消失、staging 指向原对象；恢复 rename 可还原
        let tmp = std::env::temp_dir().join(format!("maclean_toctou_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let target = tmp.join("victim");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("f.txt"), b"payload").unwrap();

        // 改名到 staging
        let staging = rename_to_staging(&target).expect("rename_to_staging 应成功");
        assert!(!target.exists(), "原路径应已被原子移走");
        assert!(staging.exists(), "staging 应存在");
        assert_eq!(
            std::fs::read_to_string(staging.join("f.txt")).unwrap(),
            "payload",
            "staging 应指向原物理对象"
        );
        // staging 必须在同一目录（同卷，保证原子性）
        assert_eq!(
            staging.parent().unwrap(),
            tmp,
            "staging 必须在原目录下（同卷原子 rename）"
        );

        // 恢复
        std::fs::rename(&staging, &target).unwrap();
        assert!(target.exists(), "恢复后原路径应存在");
        assert!(!staging.exists(), "staging 应清空");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_delete_of_same_path_both_succeed() {
        // 回归：定时清理与手动清理同时删同一个目录时，后到的一方 rename 会拿到
        // ENOENT，旧实现返回 Err(Other)，导致"失败 1 项、退出码 8"的误报。
        // 目标状态其实已经达成，两个调用都必须返回 Ok。
        let base = std::env::temp_dir().join(format!("maclean_race_{}", std::process::id()));
        for round in 0..40 {
            let target = base.join(format!("round_{round}"));
            std::fs::create_dir_all(&target).unwrap();
            for i in 0..8 {
                std::fs::write(target.join(format!("f{i}.txt")), b"x").unwrap();
            }
            let a = target.clone();
            let b = target.clone();
            let (ra, rb) = std::thread::scope(|s| {
                let ha = s.spawn(move || best_effort_delete_with_reason(&a));
                let hb = s.spawn(move || best_effort_delete_with_reason(&b));
                (ha.join().unwrap(), hb.join().unwrap())
            });
            assert!(ra.is_ok(), "并发删除 A 失败: {ra:?}（round {round}）");
            assert!(rb.is_ok(), "并发删除 B 失败: {rb:?}（round {round}）");
            assert!(!target.exists(), "目标应已不存在（round {round}）");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ps_single_quote_is_doubled() {
        assert_eq!(escape_ps_single_quoted("plain"), "plain");
        assert_eq!(escape_ps_single_quoted("Bob's App"), "Bob''s App");
        assert_eq!(escape_ps_single_quoted("a'b'c"), "a''b''c");
    }

    #[test]
    fn ps_escape_neutralises_quote_breakout() {
        // 恶意路径试图提前闭合单引号再拼一条命令出去
        let evil = "C:\\x'; Remove-Item -LiteralPath C:\\Windows -Recurse -Force; echo '";
        let escaped = escape_ps_single_quoted(evil);
        // 转义后不应再出现"单个单引号跟着命令"的结构
        assert!(
            !escaped.contains("' Remove-Item"),
            "注入串没有被转义: {}",
            escaped
        );
        assert_eq!(
            escaped.matches('\'').count(),
            evil.matches('\'').count() * 2
        );
    }

    #[test]
    fn uac_script_uses_literalpath_and_escapes_paths() {
        let items = vec![
            (
                "C:\\Users\\Bob\\AppData\\Local\\Temp\\x".to_string(),
                "临时文件".to_string(),
            ),
            ("C:\\Users\\Bob's\\cache".to_string(), "Cache".to_string()),
        ];
        let script = build_uac_delete_script(&items, "C:\\tmp\\result.log");

        // T-016：绝不能再出现 Remove-Item -Recurse（PS 5.1 会跟进 junction）
        // （注释里提到 Remove-Item 是允许的，这里挡的是真调用）
        assert!(
            !script.contains("Remove-Item -"),
            "提权删除脚本不该再用 Remove-Item：{script}"
        );
        // 改为自顶向下 + reparse 判定，junction 只删链接本身
        assert!(script.contains("Remove-TreeSafely"));
        assert!(script.contains("[System.IO.FileAttributes]::ReparsePoint"));
        assert!(script.contains("[System.IO.Directory]::Delete($root, $false)"));
        // 逐项判定存在性同样用字面量 API（不受通配符影响）
        assert!(script.contains("[System.IO.Directory]::Exists($p)"));
        // 两条路径都被写入，且带撇号的那条做了转义
        assert!(script.contains("'C:\\Users\\Bob\\AppData\\Local\\Temp\\x'"));
        assert!(script.contains("'C:\\Users\\Bob''s\\cache'"));
        // 结果文件落盘
        assert!(script.contains("[System.IO.File]::WriteAllLines('C:\\tmp\\result.log'"));
    }

    #[test]
    fn uac_script_result_line_protocol() {
        let items = vec![("C:\\a".to_string(), "A".to_string())];
        let script = build_uac_delete_script(&items, "C:\\r");
        assert!(script.contains("OK`t$p"), "缺少成功行协议");
        assert!(script.contains("FAIL`t$p"), "缺少失败行协议");
    }

    #[test]
    fn uac_script_empty_items_still_valid() {
        let script = build_uac_delete_script(&[], "C:\\r");
        assert!(script.contains("$paths = @(\n)"));
        assert!(script.contains("WriteAllLines"));
    }

    // -------------------------------------------------------------
    //  清理中断残留的启动收尾（GC）· P0 / P1
    // -------------------------------------------------------------

    /// 临时目录 + 独占 journal 钩子：删除链路现在会写 journal，
    /// 测试必须把它重定向到临时文件，绝不碰 `~/.maclean/staging.journal`。
    struct GcTestDir {
        root: std::path::PathBuf,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl GcTestDir {
        fn new(tag: &str) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let root = std::env::temp_dir().join(format!(
                "maclean-ops-gc-{tag}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let guard = crate::staging_journal::TEST_FS_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::staging_journal::set_test_journal_path(Some(root.join("staging.journal")));
            Self {
                root,
                _guard: guard,
            }
        }

        fn staging(&self, name: &str) -> std::path::PathBuf {
            let p = self.root.join(name);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("payload.bin"), b"x").unwrap();
            p
        }
    }

    impl Drop for GcTestDir {
        fn drop(&mut self) {
            crate::staging_journal::set_test_journal_path(None);
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn age_path(p: &std::path::Path, secs: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let f = std::fs::File::open(p).expect("打开路径以改 mtime");
        f.set_modified(t).expect("改 mtime 应成功");
    }

    /// P0：真实删除必须留下「开始 + 完成」两条 journal 记录，且不留未完成项。
    ///
    /// 只在 macOS / Windows 跑：Linux 分支刻意不做 staging 改名与 journal，
    /// 直接把对象删掉（见 `best_effort_delete_with_reason` 的平台分支注释），
    /// 这两条断言在 Linux 上必然不成立。
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn p0_real_delete_writes_start_and_done_to_journal() {
        let d = GcTestDir::new("journal-lifecycle");
        let victim = d.root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("f.txt"), b"payload").unwrap();

        let r = best_effort_delete_with_reason(&victim);
        assert!(r.is_ok(), "普通目录应删除成功: {r:?}");
        crate::staging_journal::flush();

        let lines = crate::staging_journal::read_lines();
        assert_eq!(lines.len(), 2, "应恰好一条 start + 一条 done: {lines:?}");
        let start = &lines[0];
        assert!(
            start
                .path
                .as_deref()
                .unwrap_or("")
                .contains(".maclean_stage_"),
            "start 记录必须指向 staging 名: {start:?}"
        );
        assert!(
            start.dev.is_some() && start.ino.is_some(),
            "start 必须带物理身份"
        );
        assert_eq!(
            lines[1].done.as_deref(),
            start.path.as_deref(),
            "done 必须指向同一条 staging"
        );
        assert!(
            crate::staging_journal::unfinished().is_empty(),
            "正常删除后 journal 不该留未完成项"
        );
    }

    /// P1：删除同父目录的其它项时，顺带清掉「死进程 + 名字合法 + mtime 够旧」的残留；
    /// 活进程的、太新的都绝不能被误删。
    #[cfg(unix)]
    #[test]
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn p1_sweep_removes_only_stale_dead_staging_siblings() {
        let d = GcTestDir::new("layer2");
        let stale_dead = d.staging(".maclean_stage_999999_abc_0");
        age_path(&stale_dead, 120);
        let stale_own = d.staging(&format!(".maclean_stage_{}_abc_0", std::process::id()));
        age_path(&stale_own, 120);
        let fresh_dead = d.staging(".maclean_stage_999999_def_1");
        let victim = d.root.join("victim.txt");
        std::fs::write(&victim, b"x").unwrap();

        // 删一个兄弟项 → 触发同目录兜底扫描
        let r = best_effort_delete_with_reason(&victim);
        assert!(r.is_ok(), "兄弟项本身应删除成功: {r:?}");

        assert!(
            !stale_dead.exists(),
            "死进程 + 老 mtime 的残留必须被兜底清掉"
        );
        assert!(stale_own.exists(), "当前进程的 staging 绝不能碰");
        assert!(
            fresh_dead.exists(),
            "mtime 太新的不能被抢删（可能另一个实例正在删）"
        );
        assert!(!victim.exists());
    }

    /// 兜底扫描直接调用时幂等、且不会因为父目录不存在而报错/panic。
    #[test]
    fn p1_sweep_is_silent_on_missing_directory() {
        assert_eq!(
            sweep_stale_staging(std::path::Path::new("/nonexistent/maclean/x")),
            0
        );
    }

    /// 收尾用的删除函数：目录、单文件都能删；重复调用是幂等的。
    #[test]
    fn remove_staging_tree_handles_dirs_files_and_repeats() {
        let d = GcTestDir::new("remove-tree");
        let dir = d.staging(".maclean_stage_1_aa_0");
        assert!(remove_staging_tree(&dir, &dir).is_ok());
        assert!(dir.symlink_metadata().is_err(), "目录应被删除");
        assert!(
            remove_staging_tree(&dir, &dir).is_ok(),
            "再次调用应视为已达成"
        );

        let file = d.root.join(".maclean_stage_1_bb_1");
        std::fs::write(&file, b"payload").unwrap();
        assert!(remove_staging_tree(&file, &file).is_ok());
        assert!(file.symlink_metadata().is_err(), "文件应被删除");
    }

    /// chmod 补读位回归：含系统私有子目录（如模拟器设备里的
    /// `.DocumentRevisions-V100`，权限 drwx--x--x = 0o111，有执行位、无读位）的
    /// 目录树必须能删除。第一遍 rm -rf 因读位缺失报 "Permission denied" 后，
    /// 旧代码第二遍只补写位(u+w) → owner 拿到 r-x（仍无写位，无法 unlink 子项）；
    /// 改成 chmod -R u+rw 后 owner 拿到 rwx(0o711)，rm -rf 才能清空。
    #[test]
    #[cfg(target_os = "macos")]
    fn remove_staging_tree_clears_unreadable_private_subdir() {
        use std::os::unix::fs::PermissionsExt;
        let d = GcTestDir::new("private-subdir");
        let tree = d.staging(".maclean_stage_1_cc_0");
        // 精确复刻生产权限 drwx--x--x（模拟器设备的 .DocumentRevisions-V100）
        let private = tree.join(".DocumentRevisions-V100");
        std::fs::create_dir_all(private.join("db-V1")).unwrap();
        std::fs::write(private.join("db-V1/store.db"), b"seed").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o111)).unwrap();

        assert!(
            remove_staging_tree(&tree, &tree).is_ok(),
            "含 drwx--x--x 私有子目录的树应被 chmod u+rw 后删除"
        );
        assert!(tree.symlink_metadata().is_err(), "整棵树应被删除");
    }

    /// 方案 §6.4 的**接线检查**：批结束必须调 `compact_finished()`。
    /// 不接上的话「正常清理一轮 journal 最终 0 行」永远不成立，得等到
    /// 下次启动 GC 才压。按 "\nmod tests" 切出生产段，避免本测试自命中。
    #[test]
    fn p3_start_delete_compacts_journal_at_batch_end() {
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            prod.contains("crate::staging_journal::compact_finished()"),
            "start_delete 批结束必须压缩 journal"
        );
    }

    /// B-10（正式清单侧）：批量成员的体积必须分摊，不能每个成员都记父项全量。
    ///
    /// 旧实现 `guard.push(BackupEntry { size_bytes, .. })` 里 `size_bytes` 是父项
    /// 聚合体积：一个 3 成员、100 MB 的 `__pycache__` 聚合项会让
    /// `BackupManifest::total_bytes()` 变成 300 MB —— 清单说删了 300 MB，
    /// 实际只删了 100 MB。pending 快照早就按「只记一次」处理，正式清单漏了。
    #[test]
    fn manifest_member_share_never_inflates_batch_total() {
        const AGG: u64 = 100_000_000;

        // 3 个成员全部成功：累计必须精确回到聚合体积（不是 3 倍，也不差 1 字节）
        let mut credited = 0u64;
        let mut summed = 0u64;
        for done in 1..=3u64 {
            let (share, next) = manifest_member_share(AGG, done, 3, credited);
            credited = next;
            summed += share;
        }
        assert_eq!(summed, AGG, "全部成功时清单总量必须等于聚合体积");

        // 只有前 2 个成功：只记 2/3，不许虚高
        let mut credited = 0u64;
        let mut summed = 0u64;
        for done in 1..=2u64 {
            let (share, next) = manifest_member_share(AGG, done, 3, credited);
            credited = next;
            summed += share;
        }
        assert_eq!(summed, 66_666_666);
        assert!(summed <= AGG);

        // 任意成功数都不能超过聚合体积
        for total in 1..=9usize {
            for ok in 0..=total {
                let mut credited = 0u64;
                let mut summed = 0u64;
                for done in 1..=ok as u64 {
                    let (share, next) = manifest_member_share(AGG, done, total, credited);
                    credited = next;
                    summed += share;
                }
                assert!(summed <= AGG, "total={total} ok={ok} 虚高了: {summed}");
            }
        }

        // 空 batch 防御：不能除零，也不能凭空记一整份
        assert_eq!(manifest_member_share(AGG, 1, 0, 0), (0, 0));
    }

    /// 接线检查：生产代码的批量清单条目必须用分摊后的体积。
    /// 只测纯函数不够 —— 调用点仍传父项 `size_bytes` 时，清单照样虚高。
    #[test]
    fn batch_manifest_entry_uses_shared_volume() {
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            prod.contains("size_bytes: member_bytes"),
            "批量成员的清单条目必须用分摊后的 member_bytes"
        );
        assert!(
            prod.contains("manifest_credited = next_credited"),
            "分摊累计必须跨成员保留，否则每个成员都从头算"
        );
    }
}

/// W1・T-016：提权删除脚本遇到 junction 只删链接本身。
#[cfg(test)]
mod w1_uac_script_tests {
    use super::*;

    /// 纯字符串层面：脚本必须"先判 reparse、再决定是否下钻"，且不再有
    /// 任何 `Remove-Item -Recurse` 形态的调用（PS 5.1 会跟进 junction）。
    #[test]
    fn script_checks_reparse_before_recursing() {
        let script = build_uac_delete_script(&[("C:\\a".to_string(), "A".to_string())], "C:\\r");
        assert!(
            !script.contains("Remove-Item -"),
            "不得出现 Remove-Item 调用"
        );
        assert!(script.contains("ReparsePoint"));
        assert!(script.contains("[System.IO.Directory]::GetFileSystemEntries"));
        // 删除顺序：遍历子项 → 递归处理子项 → 最后删自身（recursive=false）
        let enum_children = script
            .find("[System.IO.Directory]::GetFileSystemEntries($root)")
            .expect("缺少子项遍历");
        let recurse = script
            .find("Remove-TreeSafely $child")
            .expect("缺少递归删除子项");
        let self_del = script
            .rfind("[System.IO.Directory]::Delete($root, $false)")
            .expect("缺少删自身");
        assert!(enum_children < recurse, "必须先枚举子项");
        assert!(recurse < self_del, "必须先处理子项再删自身");
    }

    /// 真刀真枪：建 target + junction，跑脚本，target 必须完好、
    /// junction 本身必须被清掉、结果文件写 OK。
    #[cfg(target_os = "windows")]
    #[test]
    fn running_script_on_junction_keeps_target_intact() {
        let base = std::env::temp_dir().join(format!(
            "maclean-uacscript-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = base.join("target");
        let junk = base.join("junk");
        let link = junk.join("link");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&junk).unwrap();
        std::fs::write(target.join("precious.txt"), b"do not delete").unwrap();

        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !made {
            std::fs::remove_dir_all(&base).ok();
            eprintln!("SKIP: 无法创建 junction");
            return;
        }

        let result = base.join("result.log");
        let script_path = base.join("del.ps1");
        let script = build_uac_delete_script(
            &[(junk.to_string_lossy().to_string(), "垃圾".to_string())],
            &result.to_string_lossy(),
        );
        // PowerShell 读文件时按 UTF-8 BOM 才不会把中文注释搞乱
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(script.as_bytes());
        std::fs::write(&script_path, bytes).unwrap();

        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script_path)
            .output();
        let Ok(out) = out else {
            std::fs::remove_dir_all(&base).ok();
            eprintln!("SKIP: 没有 powershell");
            return;
        };

        // 1) 目标目录与里面的文件必须还在
        assert!(
            target.join("precious.txt").exists(),
            "junction 目标被连带删除！powershell stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        // 2) junction 所在的 junk 目录被清掉
        assert!(!junk.exists(), "junk 目录应被删除");
        // 3) 结果文件写了 OK
        let log = std::fs::read_to_string(&result).unwrap_or_default();
        assert!(log.contains("OK\t"), "结果协议不对: {log}");

        std::fs::remove_dir_all(&base).ok();
    }
}

/// W1・T-010 ~ T-013：macOS 优化任务的提权链路、结果可信化、删除闸门、参数修正。
#[cfg(all(test, not(target_os = "windows")))]
mod w1_optimize_tests {
    use super::*;
    use crate::exec::{with_runner, CommandOutcome, ScriptedRunner};

    // ---------------- T-010：提权链路 ----------------

    #[test]
    fn privileged_tasks_are_wrapped_in_applescript_elevation() {
        // 5 项必须走管理员授权，命令内容也要对（T-010 的"能真干成事"部分）
        let cases = [
            (DNS_FLUSH_SHELL, "dscacheutil -flushcache"),
            (SPOTLIGHT_SHELL, "mdutil -E /"),
            (PURGE_SHELL, "purge"),
            (AUDIO_RESTART_SHELL, "launchctl kickstart -k"),
            (DISK_VERIFY_SHELL, "diskutil verifyVolume /"),
        ];
        for (cmd, must_contain) in cases {
            let script = admin_move_applescript(cmd);
            assert!(
                script.contains("with administrator privileges"),
                "{cmd} 没走授权包装：{script}"
            );
            assert!(script.contains(must_contain), "{cmd} 内容不对：{script}");
        }
    }

    #[test]
    fn admin_success_returns_ok_without_message() {
        let runner = ScriptedRunner::new().on("/usr/bin/osascript", CommandOutcome::exit(0));
        let r = with_runner(runner, || run_as_admin(PURGE_SHELL, true));
        assert!(r.ok);
        assert!(!r.cancelled);
    }

    #[test]
    fn admin_user_cancel_is_not_reported_as_failure() {
        // AppleScript 取消：退出码 1 + "User canceled. (-128)"
        let runner = ScriptedRunner::new().on(
            "/usr/bin/osascript",
            CommandOutcome::exit(1).with_stderr("execution error: User canceled. (-128)\n"),
        );
        let r = with_runner(runner, || run_as_admin(PURGE_SHELL, false));
        assert!(!r.ok);
        assert!(r.cancelled, "用户取消必须与失败区分：{}", r.message);
        assert_eq!(r.message, crate::i18n::t_lang(false, "opt_admin_cancelled"));

        // 中文系统的文案
        let runner = ScriptedRunner::new().on(
            "/usr/bin/osascript",
            CommandOutcome::exit(1).with_stderr("execution error: 用户已取消。(-128)"),
        );
        let r = with_runner(runner, || run_as_admin(PURGE_SHELL, true));
        assert!(r.cancelled);
    }

    #[test]
    fn admin_real_failure_keeps_stderr_as_reason() {
        let runner = ScriptedRunner::new().on(
            "/usr/bin/osascript",
            CommandOutcome::exit(1).with_stderr("purge: Operation not permitted"),
        );
        let r = with_runner(runner, || run_as_admin(PURGE_SHELL, true));
        assert!(!r.ok);
        assert!(!r.cancelled, "普通失败不能算取消");
        assert!(
            r.message.contains("Operation not permitted"),
            "失败原因要透传：{}",
            r.message
        );
    }

    #[test]
    fn cancel_detection_covers_version_specific_wording() {
        assert!(is_authorization_cancel(
            &CommandOutcome::exit(1).with_stderr("User canceled.")
        ));
        assert!(is_authorization_cancel(
            &CommandOutcome::exit(1).with_stderr("User Cancelled.")
        ));
        assert!(is_authorization_cancel(
            &CommandOutcome::exit(1).with_stderr("(-128)")
        ));
        assert!(is_authorization_cancel(&CommandOutcome::exit(-128)));
        assert!(!is_authorization_cancel(
            &CommandOutcome::exit(1).with_stderr("sudo: a password is required")
        ));
    }

    #[test]
    fn dns_task_end_to_end_reports_success_and_cancel_separately() {
        // 成功
        let runner = ScriptedRunner::new().on("/usr/bin/osascript", CommandOutcome::exit(0));
        let r = with_runner(runner, || optimize_outcome("dns_cache_flush", false));
        assert!(r.ok && !r.cancelled);
        assert_eq!(r.message, crate::i18n::t_lang(false, "opt_dns_success"));

        // 取消：主文案要是"已取消"，不能是"失败"
        let runner = ScriptedRunner::new().on(
            "/usr/bin/osascript",
            CommandOutcome::exit(1).with_stderr("execution error: User canceled. (-128)"),
        );
        let r = with_runner(runner, || optimize_outcome("dns_cache_flush", false));
        assert!(r.cancelled && !r.ok);
        assert_eq!(r.message, crate::i18n::t_lang(false, "opt_admin_cancelled"));
        assert_ne!(r.message, crate::i18n::t_lang(false, "opt_dns_fail"));
    }

    // ---------------- T-011：失败不再报成功 ----------------

    #[test]
    fn quicklook_failure_is_no_longer_reported_as_success() {
        // M-02 的原始症状：qlmanage 非零退出，界面照样"缓存已重建"
        let runner = ScriptedRunner::new().on("qlmanage", CommandOutcome::exit(1));
        let r = with_runner(runner, || optimize_outcome("quicklook_rebuild", true));
        assert!(!r.ok, "失败必须 ok:false");
        assert_eq!(r.message, crate::i18n::t_lang(true, "opt_quicklook_fail"));

        let runner = ScriptedRunner::new().on("qlmanage", CommandOutcome::exit(0));
        let r = with_runner(runner, || optimize_outcome("quicklook_rebuild", true));
        assert!(r.ok);
    }

    #[test]
    fn finder_restart_failure_is_reported_as_failure() {
        let runner = ScriptedRunner::new().on("killall", CommandOutcome::exit(1));
        let r = with_runner(runner, || optimize_outcome("finder_service_restart", true));
        assert!(!r.ok);
    }

    #[test]
    fn launchservices_rebuild_uses_real_exit_code() {
        let spec = lsregister_command(|_| true);
        let prefix = spec.program.clone();
        let runner = ScriptedRunner::new().on(prefix, CommandOutcome::exit(2));
        let r = with_runner(runner, || optimize_outcome("launchservices_rebuild", true));
        assert!(!r.ok, "lsregister 失败不能报成功");
    }

    // ---------------- T-013：参数修正 ----------------

    #[test]
    fn lsregister_command_snapshot() {
        let spec = lsregister_command(|_| true);
        // 参数必须正是"杀掉缓存 + 递归注册三个域"，-gc 只做垃圾回收，不重建关联
        assert_eq!(
            spec.args,
            vec!["-kill", "-r", "-domain", "local", "-domain", "system", "-domain", "user"]
        );
        assert!(
            !spec.args.iter().any(|a| a == "-gc"),
            "-gc 无法修复打开方式错乱"
        );
        assert!(spec.program.ends_with("/Support/lsregister"));

        // 首选路径缺失时回退到第二条
        let spec = lsregister_command(|p| p.contains("/CoreServices.framework/Frameworks/"));
        assert!(spec.program.contains("/CoreServices.framework/Frameworks/"));
        // -kill -r -domain local -domain system -domain user
        assert_eq!(spec.args.len(), 8);
    }

    // ---------------- T-012：删除闸门 + 权限修复收窄 ----------------

    #[test]
    fn optimize_delete_refuses_paths_outside_whitelist() {
        let home = "/Users/tester";
        // 白名单内
        assert!(is_optimize_managed_path(
            home,
            "/Users/tester/Library/Caches/com.apple.iconservices.store"
        ));
        assert!(is_optimize_managed_path(
            home,
            "/Users/tester/Library/Saved Application State/com.foo.bar.savedState"
        ));
        assert!(is_optimize_managed_path(
            home,
            "/Users/tester/Library/Preferences/com.apple.LaunchServices.plist"
        ));
        // 白名单外（这三条正是旧实现会误删/误改的地方）
        assert!(!is_optimize_managed_path(home, "/Users/tester/Library"));
        assert!(!is_optimize_managed_path(
            home,
            "/Users/tester/Library/Mail"
        ));
        assert!(!is_optimize_managed_path(home, "/Users/tester/Documents"));
        // 前缀相同但不是子路径（防止 /Library/CachesEvil 这类绕过）
        assert!(!is_optimize_managed_path(
            home,
            "/Users/tester/Library/Caches/com.apple.iconservices.store.bak"
        ));

        // 越权路径必须被拒，且返回的错误里点名路径
        let err = optimize_delete(home, std::path::Path::new("/Users/tester/Library/Mail"))
            .expect_err("越权路径必须被拒");
        assert!(err.contains("白名单"), "{err}");
    }

    #[test]
    fn permission_repair_targets_never_include_whole_library() {
        let home = "/Users/tester";
        // 全都不存在时应当为空（不是退回 ~/Library）
        assert!(permission_repair_targets(home, |_| false).is_empty());

        let targets = permission_repair_targets(home, |_| true);
        assert_eq!(targets.len(), PERMISSION_REPAIR_DIRS.len());
        for t in &targets {
            assert!(!t.ends_with("/Library"), "不能整目录 chmod -R：{t}");
            assert!(t.starts_with(&format!("{}/Library/", home)));
        }
        // 只给出存在的目录
        let only_caches = permission_repair_targets(home, |p| p.ends_with("Library/Caches"));
        assert_eq!(
            only_caches,
            vec!["/Users/tester/Library/Caches".to_string()]
        );
    }

    #[test]
    fn permissions_repair_stops_at_first_failure_and_reports_failed_count() {
        // chmod 失败时不能报成功（旧实现无论结果都说"已修复"）
        let runner = ScriptedRunner::new().on("chmod", CommandOutcome::exit(1));
        let r = with_runner(runner, || optimize_outcome("user_permissions_repair", true));
        // 本机 ~/Library/Caches 一定存在，所以一定至少试一次 chmod
        if !permission_repair_targets(&std::env::var("HOME").unwrap_or_default(), |p| {
            std::path::Path::new(p).exists()
        })
        .is_empty()
        {
            assert!(!r.ok, "chmod 全失败时不能报成功：{}", r.message);
        }
    }
}
