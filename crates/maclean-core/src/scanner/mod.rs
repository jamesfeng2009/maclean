//! 扫描器模块 - 负责扫描各类可清理的项目
//!
//! 本模块定义了扫描器的核心数据结构和 trait，
//! 并导出具体的子模块：开发者缓存、大文件、应用缓存、APFS 快照。

use std::path::{Path, PathBuf};
use std::time::Duration;

// 导出缓存模块
pub mod cache;

// 导出子模块
#[cfg(target_os = "macos")]
pub mod apfs;
// app_cache/app_data 扫描 macOS 专属路径（~/Library/Containers 等），
// Windows 上不支持，用 cfg 包装（调用点已确认全部在 cfg(macos) 内）。
// optimize 内部已按平台返回不同任务清单，无需限制平台。
#[cfg(target_os = "macos")]
pub mod app_cache;
#[cfg(target_os = "macos")]
pub mod app_data;
// 语义化清理项目录（named catalog）：工具链注册表 + 已安装应用驱动，
// 对标 MangoDisk 的 "WeChat application cache / Go build cache" 粒度。
// 依赖 ~/Library/Containers 等 macOS 路径，仅 macOS。
pub mod cache_registry;
pub mod cloud_stub;
pub mod dev_cache;
pub mod dev_rules;
pub mod project_rules;
pub mod scoped;
#[cfg(target_os = "macos")]
pub mod named_catalog;
// 文件系统遍历护栏（网络/FUSE 挂载点 + TCC 容器快跳）与有界阻塞 IO 池：
// 必须先于各扫描器声明，供 dir_size / read_dir 及具体扫描器复用。
pub mod fs_guard;
pub mod io_pool;
// 扫描子进度钩子：dev_cache 等长耗时扫描器每完成一个子扫描就上报一次，
// 壳层（Tauri）把「模块内部百分比」映射到整体进度，避免长时间钉死在 10%。
pub mod progress;
// 目录批量枚举（macOS getattrlistbulk：一次 syscall 取回一批条目类型 + 物理占用）。
pub mod bulkdir;
// 只读「大目录」占用分析的持久化增量体积缓存（P2，重扫提速）。
pub mod sizecache;
// 负载自适应（后台 QoS / 负载信号 / 自适应并发闸门 / 繁忙看门狗参数）。
// 全平台可编译：非 macOS 上 apply_bg_priority 为 no-op。
pub mod dup_files;
pub mod large_files;
pub mod load;
pub mod optimize;
// startup/uninstall 刻意不加 cfg（2026-09-28）：cli/ui/app 里的调用点
// （App.startup_items 字段类型、CLI startup/uninstall 子命令、启动项面板）
// 是跨平台编译的，cfg(macos) 会直接砸断 Windows 构建（交叉 check 11 错）。
// 两模块自身只用 std::process::Command 与路径字符串，Windows 上可编译；
// 扫描目标（~/Library/LaunchAgents、/Applications 等）在 Windows 不存在，
// 天然返回空结果，不会误扫误删。
pub mod startup;
pub mod windows_startup;
// 残留名称匹配：刻意不限定平台，见模块顶部注释。放在 scanner 根而非
// windows_apps 内，是为了让它（连同规定的删除保护）在开发机上可被编译和测试。
pub mod residual_match;
pub mod uninstall;
// Windows 应用扫描/卸载：采集层通过外部 reg/PowerShell 命令工作，没有
// Windows-only API。刻意在所有平台编译，使身份、快照和删除编排的本机测试
// 能真正编译生产代码；真实命令只在对应函数被调用时启动。
pub mod windows_apps;
// Windows 应用保护**判定**：刻意不加 cfg。它原本在 windows_apps.rs 里，
// 结果在开发机上整段不编译、一行测试都跑不到 —— 而这是卸载前的最后一道
// 保护。判定只依赖 String/bool 和跨平台文件系统调用，必须本机可测。
// 详见 win_protection.rs 模块顶部注释。
pub mod win_protection;
// Windows 卸载 ID/快照纯逻辑：无 cfg，保证非 Windows 也能执行正反测试。
pub mod windows_identity;
// macOS 官方卸载器**识别**：同样刻意不加 cfg（理由同 win_protection）。
// 名字判定、搜索路径、启动命令构造全是纯逻辑，加 cfg 就等于在开发机上
// 零测试；只有真正 spawn 进程的几行放在 cfg(macos) 里。
pub mod official_uninstaller;

/// 推荐等级 / 扫描项 / 扫描结果 —— Open Core 拆分后迁移至公开契约层
/// `maclean-types::domain`（2026-10-07，tasks.md P3-1/P3-4）。
///
/// 这里只做 re-export：全仓既有 `crate::scanner::Recommend` /
/// `ScanItem` / `ScanResult` 引用路径不变，序列化形状逐字保留。
pub use maclean_types::domain::{Recommend, ScanItem, ScanResult};

/// 扫描器 trait - 所有具体扫描器都需实现此接口
pub trait Scanner {
    /// 执行扫描，返回扫描结果
    fn scan(&self) -> ScanResult;
}

/// C-17：扫描结果统一收尾（共享 helper / 排序守卫，收敛各 Scanner 的口径）。
///
/// - 按路径去重（多规则 / 多来源可能命中同一目录）；
/// - 按 `size_bytes` 降序排序（macOS 侧既有口径；Windows 侧此前不排序，统一于此）；
/// - 汇总 `total_size`（去重后之和，避免重复计体积）。
///
/// 各 Scanner 在 `scan()` 收尾统一调用，避免「有的排序、有的不排序」「体积口径不一」。
/// RuleScanner 已接入；作为公开 helper，其它 Scanner 也复用同一实现。
pub fn finalize_scan_result(mut items: Vec<ScanItem>, scan_time_ms: u64) -> ScanResult {
    flush_enum_failures();
    let mut seen = std::collections::HashSet::new();
    items.retain(|i| seen.insert(i.path.clone()));
    items.sort_by_key(|a| std::cmp::Reverse(a.size_bytes));
    let total_size: u64 = items.iter().map(|i| i.size_bytes).sum();
    ScanResult {
        total_size,
        scan_time_ms,
        items,
    }
}

/// 把本轮累积的「目录枚举失败」汇总成一行日志输出（已输出过则为空转）。
///
/// 一次扫描一行，取代原来「每个不可枚举目录一条 WARN」——2026-11-12 实测：
/// 一次全盘 75 条、一天 1601 条，占主日志 32%，其中 80% 是永远读不到的 TCC 目录。
/// 体积被低计这件事仍然可见（权限 N 个），只是不再刷屏。
///
/// 扫描编排的收尾处调用一次，目前两处：
/// - CLI：`apps/maclean-cli` 的 `main()` 在进程退出前调（唯一必经点，
///   scan / clean / list 都覆盖，不用逐条命令接线）；
/// - App：`scan` 命令收尾，接在既有的 `sizecache::flush()` 之后。
///
/// `finalize_scan_result` 里也调了一次，覆盖只走单个 Scanner、不经过编排层的路径。
/// 由于是「取走并清零」，重复调用安全。
pub fn flush_enum_failures() {
    if let Some(summary) = bulkdir::take_enum_failures() {
        crate::logger::info(&format!("[dir_size] {summary}"));
    }
}

/// 带超时的扫描执行器。
///
/// 文件系统异常（如损坏的 APFS 目录、挂起的网络卷）会让 `read_dir`
/// 永久阻塞，普通线程无法安全中断。本执行器把扫描放到独立线程，
/// 超时未返回即视为"跳过该扫描"，调用方继续后续流程；卡死的线程
/// 在进程退出时由系统回收。内部用 `catch_unwind` 兜底：扫描器 panic
/// 或超时一律返回 `None`，不炸线程。
///
/// 返回 `Some(result)` 表示正常完成；`None` 表示超时或 panic。
pub fn scan_with_timeout<R, F>(timeout: Duration, f: F) -> Option<R>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        // 扫描整体跑在后台 QoS，不与用户前台应用平权抢 CPU / IO。
        load::apply_bg_priority();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
        // sync_channel 容量 1：发送永不阻塞，recv_timeout 收到即返回
        let _ = tx.send(result);
    });
    rx.recv_timeout(timeout).ok().flatten()
}

/// 检测路径是否可被当前用户删除
/// 返回 (deletable, reason)
/// 跨平台实现：委托给 platform 模块
pub fn check_deletable(path: &str) -> (bool, String) {
    crate::platform::check_deletable(path)
}

/// 格式化字节大小为人类可读字符串
///
/// 返回格式如（1000 进制 SI，与 macOS Finder / 前端 `fmt` 一致）:
/// - "189.3G"
/// - "7.2G"
/// - "345.6M"
/// - "12.3K"
/// - "512B"
///
/// 曾经这里用 1024 制而前端用 1000 制，同一个 `size_bytes` 在列表里显示
/// `11.4 GB`、在 `ScanItem.description` 里显示 `10.6G`（11.4e9 / 2³⁰ = 10.6），
/// 用户会以为是两个不同的数。两边统一到 1000 制后同一个字节数只有一种显示。
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000.0 * 1_000.0;
    const GB: f64 = 1_000.0 * 1_000.0 * 1_000.0;

    let size = bytes as f64;
    if size >= GB {
        format!("{:.1}G", size / GB)
    } else if size >= MB {
        format!("{:.1}M", size / MB)
    } else if size >= KB {
        format!("{:.1}K", size / KB)
    } else {
        format!("{}B", bytes)
    }
}

/// 单目录遍历超时：超过视为该目录本次枚举磁盘 IO 卡死，**仅本次统计**跳过其子树。
/// 不落盘、不跨扫描记忆——下次扫描会无条件重新尝试（慢盘唤醒 / 外置盘重新挂载
/// 后即可自然恢复，避免一次偶发卡顿把目录长期判小）。
const DIR_SCAN_TIMEOUT: Duration = Duration::from_secs(10);

/// 磁盘分析「大目录」准确统计的单目录枚举超时：比清理扫描更宽松，给慢盘 /
/// 休眠唤醒 / 刚挂载的外置磁盘足够时间，尽量一次就统计准确。
const ACCURATE_DIR_TIMEOUT: Duration = Duration::from_secs(20);

/// TCC 沙盒容器内目录的枚举超时（快速失败）。
///
/// 未授权访问其它 App 的 `Containers` / `Group Containers` 时，readdir/stat 往往
/// 卡在内核等待；容器路径因此用比普通目录短得多的预算：真正可读的（本机 IM、
/// Docker/OrbStack 自身数据）枚举本身是毫秒级，2s 绰绰有余；读不到的也不硬等
/// 10s，贴合"容器快速跳过、不硬等"。
const TCC_DIR_SCAN_TIMEOUT: Duration = Duration::from_secs(2);

/// 快速统计（清理扫描）的遍历最大深度；磁盘分析的准确统计不受此限。
const DIR_MAX_DEPTH: usize = 50;

/// 本地目录**首次**枚举超时后的退避重试预算（快速清理统计）。
///
/// 仅对本地卷、且首次 [`DIR_SCAN_TIMEOUT`] 已超时后使用：高负载下本地 APFS 目录的
/// `readdir` 也可能排队超过 10s（并非损坏），此时自适应并发通常已被超时信号压到
/// 2–4，给一次更长的机会把「只是慢」的子树统计进来，而不是成片误剪为 0。远程卷 /
/// TCC 容器不享受重试（不可达 / 无权限，重试无意义）。
const LOCAL_RETRY_TIMEOUT: Duration = Duration::from_secs(28);

/// 「大目录」准确统计的本地退避重试预算（比快速清理更宽松）。
const ACCURATE_RETRY_TIMEOUT: Duration = Duration::from_secs(45);

/// 在有界 IO 池内执行一次目录相关阻塞操作 `f`，统一应用目录看门狗策略：
///
/// - 远程 / FUSE 挂载点：直接返回 `None`，绝不发起注定卡在内核的枚举；
/// - TCC 沙盒容器：仅给 [`TCC_DIR_SCAN_TIMEOUT`] 短预算、**不重试**（多为无权限）；
/// - 普通本地目录：先给 `first`（快扫 10s / 准确 20s）；首次超时后**退避重试一次**
///   `retry`（快扫 28s / 准确 45s），仍失败才判定该子树本次不可枚举。
///
/// `f` 必须可重复调用（[`Fn`]）以支持重试；其结果需可跨线程传递。
fn run_dir_io<R, F>(dir: &Path, first: Duration, retry: Duration, f: F) -> Option<R>
where
    R: Send + 'static,
    F: Fn() -> R + Send + Sync + 'static,
{
    // 网络 / FUSE 挂载点：不可达，直接判不可枚举（调用方按跳过处理）。
    if fs_guard::is_remote_path(dir) {
        return None;
    }
    let is_tcc = fs_guard::is_tcc_sandbox_container(dir);
    let first_timeout = if is_tcc { TCC_DIR_SCAN_TIMEOUT } else { first };
    // Arc 让同一份只读捕获（如目标 PathBuf）能安全地用于至多两次尝试。
    let f = std::sync::Arc::new(f);
    let run = move |timeout: Duration| {
        let f = f.clone();
        io_pool::run_with_timeout(move || f(), timeout)
    };

    if let Some(r) = run(first_timeout) {
        return Some(r);
    }
    // 容器多为 TCC 拒绝（枚举在 2s 内被系统挡住），重试也不会突然可读，快速失败。
    if is_tcc {
        return None;
    }
    // 本地卷首次超时：大概率是高负载排队慢（该超时已作为拥塞信号压低了自适应并发）。
    // 退避重试一次，尽量保住大子树；仍超时才剪枝，由调用方标记不完整。
    crate::logger::warn(&format!(
        "[dir_watchdog] 本地目录首次枚举超时，降低并发后退避重试一次: {}",
        dir.display()
    ));
    run(retry)
}

/// 带超时的目录枚举：返回子路径列表。
///
/// 目录磁盘 IO 卡死（readdir 在内核长时间不返回）时，超时返回 None，
/// 调用方直接跳过该目录——单个坏目录不再阻塞整个扫描流程。
/// 与 dir_size 的目录级隔离共用 DIR_SCAN_TIMEOUT。
pub fn read_dir_with_timeout(dir: &Path) -> Option<Vec<PathBuf>> {
    // 远程 / TCC 快跳、本地繁忙退避重试的统一看门狗在 run_dir_io 内处理。
    let d = dir.to_path_buf();
    let paths = run_dir_io(dir, DIR_SCAN_TIMEOUT, LOCAL_RETRY_TIMEOUT, move || {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&d) {
            for e in entries.flatten() {
                paths.push(e.path());
            }
        }
        paths
    });
    match paths {
        Some(paths) => Some(paths),
        None => {
            crate::logger::warn(&format!(
                "[read_dir] 目录遍历超时/失败（IO 卡死或被系统拒绝），跳过: {}",
                dir.display()
            ));
            None
        }
    }
}

/// 带看门狗的逐成员目录枚举（macOS 批量属性路径）。
///
/// 供大文件并行遍历复用：既避开逐文件 `stat`，也避免单个卡死目录拖住整轮扫描。
pub(crate) fn list_dir_members_with_timeout(dir: &Path) -> Option<bulkdir::DirMemberListing> {
    let d = dir.to_path_buf();
    run_dir_io(dir, DIR_SCAN_TIMEOUT, LOCAL_RETRY_TIMEOUT, move || {
        bulkdir::list_dir_members(&d)
    })
    .and_then(|result| result.ok())
}

/// 递归计算目录大小（字节），并返回该次统计是否因超时而不完整。
///
/// 返回 (大小, incomplete)：incomplete=true 表示统计过程中有目录枚举超时（或触达
/// 远程挂载点）而有子树没能计入，该大小是「至少」占用，真实值可能更大。磁盘分析等
/// 可用它给对应项追加“统计不完整”提示。
///
/// 实现（P1-e 重构）：
/// - **工作窃取并行遍历**（[`walk_tree`]）：每个目录枚举完就把兄弟子目录作为可被
///   rayon 其它线程窃取的任务派发，不再有旧实现「逐层 collect→par_iter」的 join
///   栅栏——一个慢目录不会再挡住空闲线程下钻其旁支子树，高负载下尾部更短。
/// - **批量枚举**（[`bulkdir::list_dir`]）：macOS 用 `getattrlistbulk` 一次系统调用
///   取回一批条目的类型与物理占用（数据叉 allocated size），消除旧实现「每文件一次
///   metadata/stat」的海量系统调用，从根上降低高磁盘负载下的排队与看门狗超时概率。
/// - **目录级看门狗**：每个目录的枚举经 [`run_dir_io`] 放到有界阻塞 IO 池并带超时；
///   远程/FUSE 快跳、TCC 短预算、本地首次超时在降并发后退避重试一次。卡死只跳过该
///   子树，不拖垮整轮。
///
/// **不做任何持久记忆**：超时不落盘、不写黑名单，下次扫描无条件重试。慢盘唤醒、外置
/// 盘重新挂载、负载恢复后下一次即可统计到真实体量，不会因一次偶发卡顿被长期记 0。
///
/// 口径：只计常规文件的 `st_blocks×512`（或 macOS 数据叉 allocated size），稀疏文件
/// 不虚高；符号链接不跟随；遇到无法访问的条目直接跳过、不报错。
pub fn dir_size_impl(path: &Path) -> (u64, bool) {
    let r = walk_tree(path, WalkMode::Fast);
    (r.bytes, r.incomplete)
}

/// 目录统计的完整报告（给需要区分「云端未下载」与"真实占用"的调用方）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirSizeReport {
    /// 本地物理占用（字节）。
    pub bytes: u64,
    /// 是否有子树因超时/远程卷没能统计（此时 `bytes` 是「至少」值）。
    pub incomplete: bool,
    /// 其中的云端占位文件数（T-021）：它们的体积在云上，未计入 `bytes`。
    pub cloud_stubs: u64,
}

/// 快扫版完整报告（[`dir_size_impl`] 的详细形态）。
pub fn dir_size_report(path: &Path) -> DirSizeReport {
    walk_tree(path, WalkMode::Fast)
}

/// 递归计算目录大小（字节），见 [`dir_size_impl`]
pub fn dir_size(path: &Path) -> u64 {
    dir_size_impl(path).0
}

/// 磁盘分析「大目录」专用的**尽力准确**目录统计。
///
/// 返回 `(占用字节数, incomplete)`：`incomplete == true` 表示存在因磁盘 IO 卡死 /
/// 繁忙 / 远程挂载点而**本次没能统计到**的子树，此时字节数是「至少」占用，真实值可能
/// 更大，调用方应向用户如实标注，而不是当成精确的小数字展示。
///
/// 与为「快速、绝不卡死」设计的 [`dir_size_impl`] 相比：
/// - **不做深度截断**，再深的目录也一直走到文件；
/// - 单目录看门狗更宽松（[`ACCURATE_DIR_TIMEOUT`] + [`ACCURATE_RETRY_TIMEOUT`]）。
///
/// 其余（工作窃取遍历、批量枚举、远程快跳、稀疏文件按物理块计、不跟随链接、不落盘不
/// 记忆）与 [`dir_size_impl`] 完全一致。只读「大目录」占用分析在 [`crate::scanner::
/// sizecache`] 里还会对**完整统计结果**做持久化缓存，未变化的大目录重扫时秒回。
pub fn dir_size_accurate(path: &Path) -> (u64, bool) {
    let r = walk_tree(path, WalkMode::Accurate);
    (r.bytes, r.incomplete)
}

/// 准确统计版完整报告（[`dir_size_accurate`] 的详细形态）。
pub fn dir_size_accurate_report(path: &Path) -> DirSizeReport {
    walk_tree(path, WalkMode::Accurate)
}

/// 遍历精度档位：快扫（清理链路，深度截断 + 较短看门狗）/ 准确（磁盘分析，无截断 +
/// 宽松看门狗）。两者共用同一套工作窃取遍历与口径，只在预算与深度上限上不同。
#[derive(Clone, Copy)]
enum WalkMode {
    Fast,
    Accurate,
}

impl WalkMode {
    fn first_timeout(self) -> Duration {
        match self {
            WalkMode::Fast => DIR_SCAN_TIMEOUT,
            WalkMode::Accurate => ACCURATE_DIR_TIMEOUT,
        }
    }
    fn retry_timeout(self) -> Duration {
        match self {
            WalkMode::Fast => LOCAL_RETRY_TIMEOUT,
            WalkMode::Accurate => ACCURATE_RETRY_TIMEOUT,
        }
    }
    /// 快扫限制最大深度（[`DIR_MAX_DEPTH`]）；准确统计不截断。
    fn depth_cap(self) -> Option<usize> {
        match self {
            WalkMode::Fast => Some(DIR_MAX_DEPTH),
            WalkMode::Accurate => None,
        }
    }
}

struct WalkTotals {
    bytes: std::sync::atomic::AtomicU64,
    incomplete: std::sync::atomic::AtomicBool,
    /// T-022：整棵树共用的硬链接判重集合（跨目录也要去重）。
    dedup: bulkdir::GlobalDedup,
    /// T-021：识别到的云端占位文件数（不计入 `bytes`）。
    cloud_stubs: std::sync::atomic::AtomicU64,
}

impl WalkTotals {
    fn new() -> Self {
        Self {
            bytes: std::sync::atomic::AtomicU64::new(0),
            incomplete: std::sync::atomic::AtomicBool::new(false),
            dedup: bulkdir::GlobalDedup::new(),
            cloud_stubs: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Photos / Music / TV 资源库 bundle 有意整体跳过（与历史 filter 一致）。
fn is_media_library_bundle(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".photoslibrary")
        || lower.ends_with(".musiclibrary")
        || lower.ends_with(".tvlibrary")
}

/// 工作窃取并行遍历入口。
fn walk_tree(root: &Path, mode: WalkMode) -> DirSizeReport {
    use std::sync::atomic::Ordering;
    // 网络 / FUSE 挂载点：不深入统计（不可达），直接给「不完整、占用未知」。
    // TCC 容器不在此一刀切（Docker/OrbStack 等具体容器路径需要可只读统计），
    // 它们走有界 IO 池：能读则读、卡则按目录超时剪枝，不会永久挂起。
    if fs_guard::is_remote_path(root) {
        return DirSizeReport {
            bytes: 0,
            incomplete: true,
            cloud_stubs: 0,
        };
    }
    let totals = WalkTotals::new();
    rayon::scope(|s| visit_dir(s, &totals, root.to_path_buf(), 0, mode));
    DirSizeReport {
        bytes: totals.bytes.load(Ordering::Relaxed),
        incomplete: totals.incomplete.load(Ordering::Relaxed),
        cloud_stubs: totals.cloud_stubs.load(Ordering::Relaxed),
    }
}

/// 统计单个目录并把子目录派发为可窃取的兄弟任务。
fn visit_dir<'scope>(
    s: &rayon::Scope<'scope>,
    w: &'scope WalkTotals,
    dir: PathBuf,
    depth: usize,
    mode: WalkMode,
) {
    use std::sync::atomic::Ordering;

    // 快扫深度截断（准确统计无上限）。命中即静默剪枝，不计 incomplete。
    if let Some(cap) = mode.depth_cap() {
        if depth > cap {
            return;
        }
    }
    if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
        if is_media_library_bundle(name) {
            return;
        }
    }

    // 每个目录独立看门狗（远程/TCC 快跳、本地繁忙退避重试一次）；枚举本体走批量
    // getattrlistbulk，返回该目录直接文件的物理占用之和与直接子目录。
    let task = dir.clone();
    let listed = run_dir_io(
        &dir,
        mode.first_timeout(),
        mode.retry_timeout(),
        move || match bulkdir::list_dir(&task) {
            Ok(l) => (l, None),
            // 整目录读不到：体积仍按 0 计（与旧行为一致），但不再静默 ——
            // 按原因记账，扫描收尾统一输出一行汇总，而不是每个目录一条 WARN。
            Err(e) => (
                bulkdir::DirListing::default(),
                Some(bulkdir::classify_enum_failure(&e)),
            ),
        },
    );

    let listing = match listed {
        Some((listing, failure)) => {
            if let Some(kind) = failure {
                bulkdir::record_enum_failure(&dir, kind);
            }
            listing
        }
        None => {
            // 该目录本次枚举超时（IO 卡死/忙）：本次只跳过其子树并标记不完整，
            // 不落盘、不记忆——下次扫描无条件重试。
            // 逐目录 WARN 改为记账：一天 354 条超时 WARN 单独刷屏没有价值，
            // 汇总成「N 个目录枚举超时」反而更容易看出是哪类目录在拖。
            w.incomplete.store(true, Ordering::Relaxed);
            bulkdir::record_enum_timeout(&dir);
            return;
        }
    };

    w.bytes.fetch_add(listing.files_bytes, Ordering::Relaxed);
    // T-022：链接数 > 1 的条目在**全局**集合里判重后才计入 —— 跨目录的硬链接
    // （Time Machine 本地快照、pnpm store、模型权重库）只算一次物理占用。
    for linked in &listing.linked_files {
        match std::fs::symlink_metadata(&linked.path) {
            Ok(meta) => {
                if w.dedup.first(&linked.path, &meta) {
                    w.bytes.fetch_add(linked.alloc, Ordering::Relaxed);
                }
            }
            // 枚举与 stat 之间被删：按首次出现计，不丢体积。
            Err(_) => {
                w.bytes.fetch_add(linked.alloc, Ordering::Relaxed);
            }
        }
    }
    if listing.cloud_stubs > 0 {
        w.cloud_stubs
            .fetch_add(listing.cloud_stubs, Ordering::Relaxed);
    }

    // 下钻前快跳网络 / FUSE 挂载点：挂载点是真目录、不跟随链接挡不住，在此剪枝才能
    // 避免对其子项发起走网络、会卡在内核的枚举。
    //
    // T-023/T-024：内核在批量枚举时已经用 `DIR_MNTSTATUS_MNTPOINT` 标出了哪些子目录
    // 是**挂载点**，这里是免费信息，不需要再补一次 `statfs`。挂载点一律不下钻 ——
    // 外置盘 / DMG / 网络盘 / 另一块 APFS 卷的容量不属于本卷，并进 `dir_size` 会让
    // "这个目录占多少"彻底失真（同一份数据可能被算两次，也可能把别人的盘算进来）。
    // 只要裁剪过，体积就是"不完整"的，如实上报而不是假装算全了。
    let mounts: std::collections::HashSet<PathBuf> = listing.mount_points.iter().cloned().collect();
    let mut subdirs: Vec<PathBuf> = Vec::with_capacity(listing.subdirs.len());
    for sub in listing.subdirs {
        if mounts.contains(&sub) {
            w.incomplete.store(true, Ordering::Relaxed);
            continue;
        }
        if fs_guard::is_remote_path(&sub) {
            w.incomplete.store(true, Ordering::Relaxed);
            continue;
        }
        subdirs.push(sub);
    }

    spawn_children(s, w, subdirs, depth + 1, mode);
}

/// 把一批子目录派发为可被 rayon 其它工作线程**窃取**的兄弟任务。
///
/// 除最后一个目录在当前任务内直接递归外，其余各自 `spawn`。这样一个目录刚枚举完，它
/// 的多个子树立刻可被空闲线程并行拿走，不存在旧实现「整层必须全部枚举完才统一进入下一
/// 层」的栅栏；慢目录所在的分支不会拖住旁支分支，高负载下整体墙钟更短。
fn spawn_children<'scope>(
    s: &rayon::Scope<'scope>,
    w: &'scope WalkTotals,
    mut dirs: Vec<PathBuf>,
    depth: usize,
    mode: WalkMode,
) {
    let inline = dirs.pop();
    for d in dirs {
        s.spawn(move |s2| visit_dir(s2, w, d, depth, mode));
    }
    if let Some(d) = inline {
        visit_dir(s, w, d, depth, mode);
    }
}

/// 取一个路径占用的磁盘大小：普通文件取其长度，目录/其它递归统计。
/// 仅用于在“从聚合项中剔除个别危险成员”时回减大小（罕见路径）。
fn path_disk_size(p: &Path) -> u64 {
    match p.symlink_metadata() {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => dir_size(p),
        Err(_) => 0,
    }
}

/// 将扫描器本轮实际产出的文件系统对象登记为删除候选。
///
/// 必须在扫描完成后、任何删除请求到达前调用；不能根据 IPC/CLI 回传的路径
/// 调用。`deletable=false` 的项不登记，聚合描述路径不登记，只登记真正会
/// 进入删除流程的 `path` 或 `batch_paths`。专用扫描器（大文件、Windows
/// 应用）已登记更精确操作域时保持不变。
pub fn register_scan_item_candidates(items: &[ScanItem]) {
    let mut paths = Vec::new();
    for item in items {
        if !item.deletable {
            continue;
        }
        if item.batch_paths.is_empty() {
            paths.push(item.path.clone());
        } else {
            paths.extend(item.batch_paths.iter().cloned());
        }
    }
    if !paths.is_empty() {
        // 合并成单次批量登记：避免上千个条目逐条扫描全量候选表导致 O(N²)。
        crate::provenance::register_scan_item_paths(paths);
    }
}

/// 把字符串中**第一段**连续阿拉伯数字替换为 `n`（用于同步聚合项描述里的成员计数，
/// 如 “~/ 下的 .DS_Store 文件 (11 个)” → “(10 个)”）。没有数字则原样不动。
fn replace_first_usize(s: &mut String, n: usize) {
    let bytes = s.as_bytes();
    let Some(start) = bytes.iter().position(|c| c.is_ascii_digit()) else {
        return;
    };
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    s.replace_range(start..end, &n.to_string());
}

/// 净化聚合扫描项：只保留能通过 `safety` 安全闸门的 `batch_paths` 成员。
///
/// 这是“安全清理零拦截”不变量在扫描阶段的落点——凡是会被默认勾选的安全聚合项
/// （.DS_Store / __pycache__ / Monorepo 子包等），其展示数量、大小与真实删除成员
/// 必须全部已通过安全检查；命中保护规则的个别成员在扫描期就剔除，而不是先放进
/// 篮子、等到删除阶段再弹“已安全拦截 N 项”。
///
/// - 有成员被剔除时：回减该项大小，并把描述中的计数同步为新成员数；
/// - 净化后一个可删成员都不剩：返回 `false`，调用方应整条移除。
///
/// 注意：单项（`batch_paths` 为空）不在此处理，原样返回其 `deletable`。
pub fn retain_safe_batch_members(item: &mut ScanItem) -> bool {
    if item.batch_paths.is_empty() {
        return item.deletable;
    }
    let before = item.batch_paths.len();
    let mut removed_bytes: u64 = 0;
    // 同步过滤 batch_paths 与 batch_mtimes（安全闸门命中的成员在扫描期剔除）
    let mut kept_paths: Vec<String> = Vec::with_capacity(before);
    let mut kept_mtimes: Vec<i64> = Vec::with_capacity(before);
    for (i, bp) in item.batch_paths.iter().enumerate() {
        // A-07a：统一走闸门。Danger 与 Warning 一律不放行，扫描期就剔除，
        // 免得用户勾选后在删除阶段才被拒；此前各出口判定口径不一致。
        if crate::safety::gate_allows(bp, &item.category) {
            kept_paths.push(bp.clone());
            kept_mtimes.push(item.batch_mtimes.get(i).copied().unwrap_or(0));
        } else {
            removed_bytes = removed_bytes.saturating_add(path_disk_size(Path::new(bp)));
        }
    }
    item.batch_paths = kept_paths;
    item.batch_mtimes = kept_mtimes;
    if item.batch_paths.is_empty() {
        return false;
    }
    if item.batch_paths.len() != before {
        item.size_bytes = item.size_bytes.saturating_sub(removed_bytes);
        replace_first_usize(&mut item.path, item.batch_paths.len());
    }
    true
}

static SCAN_HOME_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 仅供启用 `e2e-fixtures` 的宿主在严格校验隔离根后设置扫描 home。
///
/// Windows 的 `dirs::home_dir()` 走 Known Folder API，不跟随进程内
/// `USERPROFILE`；而安全层另有注册表真实 profile 来源。因此这里只改变
/// “枚举哪些目录”，不能也不应改变 `safety::protected_homes()`。
#[cfg(feature = "e2e-fixtures")]
pub fn set_scan_home_override_for_e2e(home: PathBuf) -> Result<(), String> {
    if !home.is_absolute() || !home.is_dir() {
        return Err("扫描 home 覆盖必须是已存在的绝对目录".into());
    }
    SCAN_HOME_OVERRIDE
        .set(home)
        .map_err(|_| "扫描 home 覆盖在进程内只能设置一次".into())
}

/// 获取当前扫描范围使用的 home 目录。
///
/// 使用 dirs crate 获取，若获取失败则返回**空路径**（而不是 "/"）。
/// E2E 宿主可在严格校验后覆盖为隔离 home；正式构建没有该入口。
///
/// 之所以不能回退到 "/"：各扫描器都拿它去 join("Library/...")，回退到 "/"
/// 会变成扫描 `/Library/Application Support`、`/Library/Caches` 这类系统目录，
/// 且扫描结果被标为可删除。
pub fn home_dir() -> PathBuf {
    SCAN_HOME_OVERRIDE
        .get()
        .cloned()
        .or_else(dirs::home_dir)
        .unwrap_or_default()
}

pub fn has_scan_home_override_for_e2e() -> bool {
    SCAN_HOME_OVERRIDE.get().is_some()
}

/// home 目录是否有效（扫描器入口应先用它做守卫）
pub fn has_home() -> bool {
    !home_dir().as_os_str().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_size_units() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1_000), "1.0K");
        assert_eq!(format_size(1_000_000), "1.0M");
        assert_eq!(format_size(1_000_000_000), "1.0G");
        // 边界：不因浮点误差串位
        assert_eq!(format_size(1_500_000_000), "1.5G");
        // 与前端 fmt 同口径：11.4 GB 的字节数在这里也是 11.4G（不是 10.6G）。
        assert_eq!(format_size(11_400_000_000), "11.4G");
    }

    #[test]
    fn recommend_default_selected_only_safe_levels() {
        // 只有 Safe / CacheOnly 会被"智能选择"默认勾选，
        // Caution / Advanced 必须保持未选（这是默认安全策略的核心）
        assert!(Recommend::Safe.default_selected());
        assert!(Recommend::CacheOnly.default_selected());
        assert!(!Recommend::Caution.default_selected());
        assert!(!Recommend::Advanced.default_selected());
    }

    #[test]
    fn retain_safe_batch_members_drops_guarded_and_resyncs() {
        let root = home_dir().join(format!("maclean_retain_test_{}", std::process::id()));
        crate::provenance::register_root(&root); // A-07b：声明本用例的扫描根
        let safe1 = root.join("a/.DS_Store");
        let safe2 = root.join("b/.DS_Store");
        // node_modules 属“清单管理目录”，其内成员会被第 4.6 层拦（与 go/pkg/mod 同源）
        let bad = root.join("proj/node_modules/.DS_Store");
        for (p, n) in [(&safe1, 10u64), (&safe2, 20), (&bad, 30)] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![b'x'; n as usize]).unwrap();
        }

        let mk = |paths: Vec<&std::path::Path>, size: u64| ScanItem {
            batch_mtimes: vec![],
            path: format!("~/ 下的 .DS_Store 文件 ({} 个)", paths.len()),
            size_bytes: size,
            category: "DS_Store".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            recommend: Recommend::Safe,
            description: String::new(),
            batch_paths: paths
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            ..Default::default()
        };

        // 3 个成员（2 安全 + 1 受保护）→ 剔除受保护成员，计数/大小同步
        let mut item = mk(vec![&safe1, &bad, &safe2], 60);
        assert!(
            retain_safe_batch_members(&mut item),
            "仍有安全成员应保留该项"
        );
        assert_eq!(item.batch_paths.len(), 2);
        assert!(
            !item.batch_paths.iter().any(|p| p.contains("node_modules")),
            "受保护成员必须被剔除"
        );
        assert_eq!(item.size_bytes, 30, "应回减被剔除成员的 30 字节");
        assert!(
            item.path.contains("(2 个)"),
            "计数应同步为 2: {}",
            item.path
        );

        // 全部受保护 → 返回 false，调用方整条移除
        let mut all_bad = mk(vec![&bad], 30);
        assert!(
            !retain_safe_batch_members(&mut all_bad),
            "无安全成员应整条丢弃"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recommend_labels_are_stable() {
        // 锁的是 `i18n::recommend_label`（自 theme 迁移，语义不变） —— UI 徽标真正调用的那个。
        // 此前这条用例锁的是 `Recommend::label()`（已删），后者零生产调用：
        // 锁在一个没人用的副本上，UI 文案改了这条用例照样绿。
        // 改动需同步 maclean-ui-design-v2.html。
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Safe, false),
            "安全"
        );
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::CacheOnly, false),
            "仅缓存"
        );
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Caution, false),
            "谨慎"
        );
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Advanced, false),
            "高级"
        );
        // 英文侧
        assert_eq!(crate::i18n::recommend_label(&Recommend::Safe, true), "Safe");
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Advanced, true),
            "Advanced"
        );
    }

    #[test]
    fn recommend_label_has_two_diverging_copies() {
        // 同一套等级，仓里还剩两份文案源，且**不一致**：
        //   theme::recommend_label   → UI 徽标：安全 / 仅缓存 / 谨慎 / 高级
        //   i18n::translate_recommend → 日志等纯文本：推荐 / 仅缓存 / 谨慎 / 需确认
        // Safe 与 Advanced 两档对不上。不强行统一（改哪边都是产品决策），
        // 但把差异钉住：以后有人改其中一份，这条会红，逼他确认另一份。
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Safe, false),
            "安全"
        );
        assert_eq!(
            crate::i18n::translate_recommend(&Recommend::Safe, false),
            "推荐"
        );
        assert_eq!(
            crate::i18n::recommend_label(&Recommend::Advanced, false),
            "高级"
        );
        assert_eq!(
            crate::i18n::translate_recommend(&Recommend::Advanced, false),
            "需确认"
        );
    }

    #[test]
    fn scan_with_timeout_returns_result_when_fast() {
        let r = scan_with_timeout(Duration::from_secs(5), || ScanResult {
            items: Vec::new(),
            total_size: 42,
            scan_time_ms: 1,
        });
        assert!(r.is_some());
        assert_eq!(r.unwrap().total_size, 42);
    }

    #[test]
    fn scan_with_timeout_returns_none_on_timeout() {
        // 超时：卡住的扫描被放弃，返回 None（卡死线程 200ms 后自然结束）
        let r = scan_with_timeout(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(200));
            ScanResult {
                items: Vec::new(),
                total_size: 0,
                scan_time_ms: 0,
            }
        });
        assert!(r.is_none());
    }

    #[test]
    fn scan_with_timeout_catches_panic() {
        // panic 的扫描器不炸线程，视为扫描失败返回 None
        let r = scan_with_timeout(Duration::from_secs(5), || {
            panic!("boom");
        });
        assert!(r.is_none());
    }

    // ---- 大目录准确统计 / 黑名单 TTL ----

    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn unique_temp(tag: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("{tag}_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// 写 8KiB 高熵内容：不可压缩、非稀疏，确保在盘上实打实占 >=8192 字节块。
    fn write_8k(path: &Path) {
        let data: Vec<u8> = (0..8192u32).map(|i| (i * 73 + 17) as u8).collect();
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn dir_size_accurate_counts_regular_tree() {
        let base = unique_temp("mcl_acc_tree");
        std::fs::create_dir_all(base.join("x/sub")).unwrap();
        std::fs::create_dir_all(base.join("y")).unwrap();
        write_8k(&base.join("x/f1"));
        write_8k(&base.join("x/sub/f2"));
        write_8k(&base.join("y/f3"));

        let (size, incomplete) = dir_size_accurate(&base);
        assert!(!incomplete, "常规可读目录不应被标记为统计不完整");
        assert!(
            size >= 3 * 8192,
            "三个 8KiB 文件应按实际磁盘块计入（>=24KiB），实际 {size}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_size_accurate_has_no_depth_truncation() {
        // 55 层深链（超过快速统计的 DIR_MAX_DEPTH=50），末端放唯一的 8KiB 文件
        let base = unique_temp("mcl_acc_deep");
        let mut leaf = base.clone();
        for _ in 0..55 {
            leaf.push("d");
        }
        std::fs::create_dir_all(&leaf).unwrap();
        write_8k(&leaf.join("deep.bin"));

        // 准确统计：不做深度截断，能走到 55 层下的文件
        let (acc, incomplete) = dir_size_accurate(&base);
        assert!(!incomplete);
        assert!(acc >= 8192, "准确统计应覆盖深度>50 的文件，实际 {acc}");

        // 快速统计：深度 50 以上被整段截断，链上唯一文件不被计入
        let fast = dir_size_impl(&base).0;
        assert_eq!(
            fast, 0,
            "快速统计受深度截断，深链唯一文件应为 0，实际 {fast}"
        );
        assert!(fast < acc, "准确统计必须不小于被深度截断的快速统计");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn finalize_scan_result_sorts_dedups_and_sums() {
        // C-17：共享 helper 口径 —— 按 size 降序、按路径去重、total_size 为去重后之和。
        // 反向验证：把排序改成升序 / 去掉去重，下面断言必红。
        let mk = |path: &str, size: u64| ScanItem {
            batch_mtimes: vec![],
            path: path.to_string(),
            size_bytes: size,
            category: String::new(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            recommend: Recommend::Safe,
            description: String::new(),
            batch_paths: vec![],
            ..Default::default()
        };
        let items = vec![
            mk("/a", 100),
            mk("/c", 300),
            mk("/a", 999), // 重复路径，应被去重（保留先出现的 100）
            mk("/b", 200),
        ];
        let result = finalize_scan_result(items, 7);
        assert_eq!(result.scan_time_ms, 7);
        assert_eq!(result.items.len(), 3, "重复路径应去重");
        assert_eq!(result.items[0].path, "/c");
        assert_eq!(result.items[1].path, "/b");
        assert_eq!(result.items[2].path, "/a");
        assert_eq!(result.total_size, 600, "应只累加去重后的 100+200+300");
    }
}
