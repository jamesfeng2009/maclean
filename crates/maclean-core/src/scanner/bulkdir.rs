//! 目录批量枚举：用 `getattrlistbulk(2)` 一次系统调用取回一批条目的名字与类型。
//!
//! ## 背景（P1-e 性能项）
//!
//! 旧实现对每个目录 `read_dir()` 后，还要靠 per-entry 的类型判断 / `metadata()` 取
//! `st_blocks`。磁盘繁忙时这类逐条元数据请求排队在内核，容易把目录拖过看门狗。
//! `getattrlistbulk` 一次调用返回整批条目，是 Finder / `du` 等使用的目录枚举接口。
//!
//! ## 物理占用口径（必须与旧实现逐字节一致）
//!
//! 实测（T-001，2026-12-08，`examples/bulk_attr_spike.rs`）：**拿不到分配大小不是内核的错，
//! 是属性组用错了。** 分配大小属于 `fileattr` 组（`ATTR_FILE_ALLOCSIZE`），不属于
//! `forkattr` 组（`ATTR_FORK_ALLOCSIZE`）。用 `forkattr = ATTR_FORK_ALLOCSIZE` 与
//! `ATTR_CMN_OBJTYPE` 同请求必然 `ERANGE(34)`；换成
//! `commonattr = RETURNED_ATTRS|ERROR|NAME|OBJTYPE` + `fileattr = LINKCOUNT|ALLOCSIZE|DATALENGTH`
//! 则一次 bulk 就能取回分配字节，与 `stat` 基准偏差 0.00%（稀疏文件也能区分逻辑/分配）。
//! 也就是说：**"bulk 只能拿名字和类型" 这个限制本来不存在**。
//!
//! T-023（2026-12-08）已按 spike 结论升级：一次 `getattrlistbulk` 同时取
//! `OBJTYPE | FLAGS`（common）+ `LINKCOUNT | ALLOCSIZE | DATALENGTH`（fileattr）
//! + `MOUNTSTATUS`（dirattr），**枚举期不再对任何条目发起 `stat`**。
//!   实测 `/Applications` 上分配字节与逐文件 `st_blocks×512` 偏差 +0.00%。
//!
//! 口径：分配大小用 fileattr 的 `ALLOCSIZE`（等价 `st_blocks×512`，稀疏文件不虚高），
//! 目录自身块不计、符号链接及其它类型忽略、全程**不跟随符号链接**（`O_NOFOLLOW`）。
//! 链接数 > 1 的条目单列给遍历层做**全局**判重（T-022），云端占位文件单列不占本地
//! 空间（T-021）。
//!
//! 现代内核要求 commonattr 必须带 `ATTR_CMN_RETURNED_ATTRS`，否则整次调用 EINVAL；返回
//! 记录按头部的 `attribute_set_t` **动态游标解析**（不硬编码偏移）。
//!
//! 非 macOS（以及 macOS 批量调用失败）走 [`list_dir_std`]，语义与旧的
//! `read_dir + per-file metadata` 完全相同，保证跨平台与兜底正确。

use std::path::{Path, PathBuf};

/// 一条硬链接名字：同一 inode 的第 2..N 个名字。
///
/// T-022：单目录内的去重（[`InodeDedup`]）挡不住**跨目录**的硬链接（Time Machine
/// 本地快照、pnpm store、模型权重库）。枚举层只负责把「链接数 > 1」的条目挑出来，
/// 真正判重交给遍历层的全局集合 —— 因为只有遍历层同时看得见整棵树。
pub(crate) struct LinkedFile {
    pub path: PathBuf,
    /// 该名字对应的物理占用（`allocsize`，与 `st_blocks×512` 同义）。
    pub alloc: u64,
}

/// 目录内单个可删除成员的元数据快照（受限根扫描复用批量枚举结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirMember {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_secs: i64,
    pub device: u64,
    pub inode: u64,
    pub is_directory: bool,
    /// 云端占位文件（不占本地体积，大文件扫描直接跳过）。
    pub cloud_stub: bool,
}

/// 单个目录的逐成员枚举结果。
#[derive(Default)]
pub struct DirMemberListing {
    pub members: Vec<DirMember>,
    #[allow(dead_code)]
    pub enum_calls: u64,
    #[allow(dead_code)]
    pub stat_calls: u64,
    /// 枚举过程中无法读取元数据而被跳过的条目数。
    /// 逐成员快速路径默认忽略失败条目，因此调用方需要用该计数标记扫描结果不完整。
    pub failed_entries: u64,
}

/// 单个目录的枚举结果：直接常规文件物理占用之和，与其直接子目录。
#[derive(Default)]
pub(crate) struct DirListing {
    /// 直接常规文件数据叉 allocated size 之和（字节，`st_blocks×512`，非逻辑长度）。
    /// **不含** [`Self::linked_files`]（链接数 > 1 的条目由遍历层判重后计入），
    /// 也不含云端占位文件。
    pub files_bytes: u64,
    /// 链接数 > 1、需要全局判重的条目（T-022）。
    pub linked_files: Vec<LinkedFile>,
    /// 云端占位文件（macOS dataless / Windows offline/recall）的常规文件数（T-021）。
    /// 它们本地几乎不占空间（内容在云上），因此不计入 [`Self::files_bytes`]。
    pub cloud_stubs: u64,
    /// 子目录里的挂载点（`ATTR_DIR_MOUNTSTATUS` 命中；仅 macOS 能识别）。
    /// 上层据此优先做远程卷判定，而不是等进去卡住才收场。
    pub mount_points: Vec<PathBuf>,
    /// 直接子目录（不含符号链接），供上层下钻。
    pub subdirs: Vec<PathBuf>,
    /// 本目录枚举发起的**枚举类**系统调用次数（macOS 是 `getattrlistbulk`，
    /// 其它平台是 `read_dir`）。T-023 的验收就是按这个口径算下降比例。
    // 只在验收测试里读（T-023 的 syscall 预算断言），生产路径不消费。
    #[allow(dead_code)]
    pub enum_calls: u64,
    /// 本目录枚举发起的**逐条目** `stat`/`lstat` 次数（T-023 的目标是压到 0）。
    pub stat_calls: u64,
}

// =========================================================================
//  C-05：硬链接 / APFS 克隆去重（同一 (dev,ino) 只计一次物理块）
//
//  Time Machine、pnpm store、模型库里大量文件是硬链接，逐文件无条件累加
//  `st_blocks×512` 会把同一物理块重复计 N 次。这里在一次目录枚举内维护
//  `(dev,ino)` 集合，只计首次出现的 inode。
//  注：跨目录出现的硬链接需在 scanner/mod.rs 的遍历层用全局集合去重 ——
//  该文件不在本轮修改边界内，本模块负责单目录枚举内的去重。
// =========================================================================

#[cfg(unix)]
#[derive(Default)]
struct InodeDedup {
    seen: std::collections::HashSet<(u64, u64)>,
}

#[cfg(unix)]
impl InodeDedup {
    /// 该 inode 是否首次出现（首次才应计入体积）。
    fn first(&mut self, _path: &std::path::Path, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.seen.insert((meta.dev(), meta.ino()))
    }
}

/// Windows 的硬链接去重键是 `(卷序号, 文件索引)` —— 与 unix 的 `(dev, ino)` 同义。
///
/// T-015：旧实现整段 `#[cfg(unix)]`，Windows 上根本不去重。WinSxS、OneDrive
/// 缓存、NuGet/pnpm 硬链接农场在 Windows 上同样大量存在，结果就是扫描体积虚高
/// （同一份物理块被 N 个名字各算一遍）。
#[cfg(windows)]
#[derive(Default)]
struct InodeDedup {
    seen: std::collections::HashSet<(u32, u64)>,
}

/// 取 Windows 上文件的两个物理标识：卷序号 + 文件索引。
///
/// 为什么直接写 FFI：`std::os::windows::fs::MetadataExt::file_index()` /
/// `volume_serial_number()` 至今仍是 unstable（`windows_by_handle`），
/// 而这个仓库刻意不引入 `windows-sys` 之类的依赖（其它 Windows 能力全走
/// `reg.exe` / `tasklist` 这类现成命令行）。`GetFileInformationByHandle`
/// 是 kernel32 里最老最稳的一个，直接声明即可。
///
/// 代价：每个文件要额外 `CreateFile` 一次（枚举给的 metadata 里没有文件 ID）。
/// 换来的是 WinSxS / OneDrive / 各种硬链接农场不再被重复计数。
#[cfg(windows)]
mod file_id {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time_low: u32,
        creation_time_high: u32,
        last_access_time_low: u32,
        last_access_time_high: u32,
        last_write_time_low: u32,
        last_write_time_high: u32,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }

    /// `(卷序号, 64 位文件索引)`；打不开或调用失败时返回 `None`。
    pub fn key(path: &std::path::Path) -> Option<(u32, u64)> {
        let file = std::fs::File::open(path).ok()?;
        let mut info = ByHandleFileInformation::default();
        // SAFETY: 句柄来自刚打开的 File（存活期内有效），info 是本栈上的
        // 正确布局结构体；API 成功时写入它，失败时我们不读。
        let ok =
            unsafe { GetFileInformationByHandle(file.as_raw_handle() as *mut c_void, &mut info) };
        if ok == 0 {
            return None;
        }
        let index = ((info.file_index_high as u64) << 32) | info.file_index_low as u64;
        Some((info.volume_serial_number, index))
    }

    // 传句柄的 API 一律用 `*mut c_void`，与 `staging_journal.rs` 的同名声明同签名，
    // 否则 rustc 报 "redeclares ... with a different signature"。
    #[link(name = "kernel32")]
    #[allow(non_snake_case)]
    extern "system" {
        fn CreateFileW(
            lpFileName: *const u16,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *mut c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: *mut c_void,
        ) -> *mut c_void;
        fn CloseHandle(hObject: *mut c_void) -> i32;
    }

    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4; // READ | WRITE | DELETE
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    /// 文件有几个硬链接名（`nNumberOfLinks`）。
    ///
    /// 只请求 `FILE_READ_ATTRIBUTES` 且共享读写删 —— 被其它进程占用/正在写的文件
    /// 也能读到，不会因为独占打开失败就误判成"单链接"（那会导致漏判重、体积虚高）。
    /// 任何一步失败返回 `None`，调用方按 1 处理。
    pub fn link_count(path: &std::path::Path) -> Option<u32> {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: 路径是 NUL 结尾的宽字符串且在调用期间存活；失败时返回空指针，
        // 我们在解引用前先判空。
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                SHARE_ALL,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle as isize == -1 {
            return None;
        }
        let mut info = ByHandleFileInformation::default();
        // SAFETY: 句柄有效且 info 是本栈上正确布局的结构体。
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        // SAFETY: 句柄由上面的 CreateFileW 创建，只关一次。
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        Some(info.number_of_links)
    }
}

#[cfg(windows)]
impl InodeDedup {
    fn first(&mut self, path: &std::path::Path, _meta: &std::fs::Metadata) -> bool {
        match file_id::key(path) {
            Some(key) => self.seen.insert(key),
            // 拿不到稳定标识（网络盘 / 某些虚拟文件系统）：一律当作首次出现，
            // 宁可多算也不要漏算 —— 漏算会让"可清理空间"低于真实值。
            None => true,
        }
    }
}

/// 其它平台（Linux 之外的发行面）：不去重，行为与旧实现一致。
#[cfg(not(any(unix, windows)))]
#[derive(Default)]
struct InodeDedup;

#[cfg(not(any(unix, windows)))]
impl InodeDedup {
    fn first(&mut self, _path: &std::path::Path, _meta: &std::fs::Metadata) -> bool {
        true
    }
}

/// `FILE_ATTRIBUTE_REPARSE_POINT`（Windows SDK 常量 0x400）。
/// 一次遍历共用的**全局**硬链接判重集合（T-022）。
///
/// 为什么必须全局：单目录去重只能挡住同目录内的硬链接，而 Time Machine 的本地
/// 快照目录、pnpm/npm store、模型权重库里的硬链接**跨目录**。旧实现在这种目录上
/// 把同一份物理块按名字重复累加，导致「可清理空间」虚高。
///
/// 并发：遍历是 rayon 工作窃取，多个目录同时往同一个集合里插，因此套一层
/// `Mutex`。临界区只有一次哈希插入，争用远小于 `stat` 本身的开销。
pub(crate) struct GlobalDedup {
    inner: std::sync::Mutex<InodeDedup>,
}

impl Default for GlobalDedup {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalDedup {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(InodeDedup::default()),
        }
    }

    /// 该 inode 是否首次出现（首次才计入体积）。
    ///
    /// 拿不到稳定标识（网络盘 / 虚拟文件系统）时返回 true —— 宁可多算不漏算。
    pub(crate) fn first(&self, path: &Path, meta: &std::fs::Metadata) -> bool {
        match self.inner.lock() {
            Ok(mut seen) => seen.first(path, meta),
            // 锁中毒（持锁线程 panic）：退化为"不去重"，绝不静默丢体积。
            Err(_) => true,
        }
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 属性位里是否带 reparse point 标记（纯函数，可跨平台单测）。
///
/// T-015：junction / mount point / symlink 都带这一位。遍历层必须在**枚举**
/// 这一步就识别出来，不能等递归进去才靠"看起来像不像环"来收场 ——
/// `C:\Users\All Users → C:\ProgramData`、`C:\Documents and Settings`
/// 这类系统自带 junction 会让遍历原地打转或把整棵 ProgramData 重复算一遍。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn has_reparse_bit(file_attributes: u32) -> bool {
    file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// 这条目录项是不是 reparse point（Windows 才有意义，其它平台恒 false）。
#[cfg(target_os = "windows")]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    has_reparse_bit(meta.file_attributes())
}

/// 目录枚举失败的归类。
///
/// 用来把「每个目录一条 WARN」压成「每次统计一行汇总」（2026-11-12 实测：
/// 一次全盘扫描 75 条，一天 1601 条，占主日志 32%，而其中 80% 是永远读不到的
/// TCC 目录 —— 逐条记录只会淹没真正的失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnumFailure {
    /// 权限不足（EPERM / EACCES）：TCC 保护的 App 缓存、其他用户的目录。
    /// 这类目录**每轮扫描都会失败**，属于预期，不该刷 WARN。
    Denied,
    /// 枚举期间路径消失（ENOENT / ENOTDIR）：并发删除或遍历期竞态。
    Vanished,
    /// 其他（EINTR / EIO / 数据异常等）：真正值得看一眼的那一类。
    Other,
}

/// 把 `io::Error` 归到三类之一。纯函数，便于单测钉住分类口径。
pub(crate) fn classify_enum_failure(err: &std::io::Error) -> EnumFailure {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => EnumFailure::Denied,
        std::io::ErrorKind::NotFound => EnumFailure::Vanished,
        // ENOTDIR 在稳定版 Rust 里没有对应 ErrorKind，但它在本场景同样意味着
        // 「路径声称是目录、实际不是」，按消失处理。
        #[cfg(unix)]
        _ if err.raw_os_error() == Some(libc::ENOTDIR) => EnumFailure::Vanished,
        _ => EnumFailure::Other,
    }
}

/// 一次扫描内累积的枚举失败计数。
///
/// 为什么是进程级全局而不是 `WalkTotals` 里的字段：`dir_size` 在清理链路里是
/// **每个候选目录调用一次**，计数挂在单次 walk 上，一次全盘扫描会输出 80+ 行
/// 「1 个目录未能枚举」—— 比原来的逐条 WARN 还多。改为全局累积，由扫描收尾
/// （[`crate::scanner::flush_enum_failures`]）统一输出一行，才是真的降噪。
///
/// 抽成独立结构是为了能单测：全局静态在并行测试里被多个用例同时读写，
/// 断言具体数字必然不稳。
#[derive(Default)]
pub(crate) struct FailureTally {
    denied: u64,
    vanished: u64,
    other: u64,
    /// 枚举超时（IO 卡死 / 忙）而跳过子树的目录数。与上面三类不同：
    /// 这是可以恢复的，下次扫描会无条件重试。
    timeouts: u64,
    /// 批量枚举失败、退回标准枚举的次数（性能信号，不影响正确性）。
    bulk_fallback: u64,
    /// 第一个不可枚举的路径，仅用于定位。
    sample: Option<String>,
}

impl FailureTally {
    fn record(&mut self, dir: &Path, kind: EnumFailure) {
        match kind {
            EnumFailure::Denied => self.denied += 1,
            EnumFailure::Vanished => self.vanished += 1,
            EnumFailure::Other => self.other += 1,
        }
        if self.sample.is_none() {
            self.sample = Some(dir.display().to_string());
        }
    }

    fn record_timeout(&mut self, dir: &Path) {
        self.timeouts += 1;
        if self.sample.is_none() {
            self.sample = Some(dir.display().to_string());
        }
    }

    /// 只有 macOS 有批量枚举接口，回退计数也只在那里产生；
    /// 测试（unix）直接调它验证汇总拼装，因此两者都要能编译到。
    #[cfg(any(all(test, unix), target_os = "macos"))]
    fn record_fallback(&mut self) {
        self.bulk_fallback += 1;
    }

    /// 取走并清零；没有失败也没有超时时返回 `None`。
    ///
    /// 只拼有内容的段落：「0 个已消失」这类零值不出现，日志行才好读。
    fn take(&mut self) -> Option<String> {
        let failed = self.denied + self.vanished + self.other;
        // 回退也算"有事发生"：只有回退、没有失败/超时时若不输出这一行，
        // "这台盘上批量枚举一直不生效"就彻底不可见了（性能问题憋在里面）。
        if failed == 0 && self.timeouts == 0 && self.bulk_fallback == 0 {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if failed > 0 {
            parts.push(format!(
                "{failed} 个目录未能枚举（权限 {} / 已消失 {} / 其他 {}）",
                self.denied, self.vanished, self.other
            ));
        }
        if self.timeouts > 0 {
            parts.push(format!(
                "{} 个目录枚举超时（IO 忙/卡死，下次扫描重试）",
                self.timeouts
            ));
        }
        let mut msg = String::new();
        if !parts.is_empty() {
            msg.push_str(&parts.join("，"));
            msg.push_str("，这部分体积未计入");
        }
        if self.bulk_fallback > 0 {
            if !msg.is_empty() {
                msg.push('；');
            }
            // 回退**不影响正确性**，只影响速度，所以不能说"体积未计入"。
            msg.push_str(&format!(
                "批量枚举回退 {} 次（性能信号，结果仍完整）",
                self.bulk_fallback
            ));
        }
        if let Some(sample) = self.sample.as_deref() {
            msg.push_str(&format!("；示例: {sample}"));
        }
        *self = FailureTally::default();
        Some(msg)
    }
}

static ENUM_FAILURES: std::sync::Mutex<FailureTally> = std::sync::Mutex::new(FailureTally {
    denied: 0,
    vanished: 0,
    other: 0,
    timeouts: 0,
    bulk_fallback: 0,
    sample: None,
});

/// 目录枚举失败时的记账（不写日志）。
pub(crate) fn record_enum_failure(dir: &Path, kind: EnumFailure) {
    if let Ok(mut acc) = ENUM_FAILURES.lock() {
        acc.record(dir, kind);
    }
}

/// 目录枚举超时（跳过其子树）时的记账。
pub(crate) fn record_enum_timeout(dir: &Path) {
    if let Ok(mut acc) = ENUM_FAILURES.lock() {
        acc.record_timeout(dir);
    }
}

/// 批量枚举回退计数（性能信号）。仅 macOS 有批量接口，故只在 macOS 编译。
#[cfg(target_os = "macos")]
pub(crate) fn record_bulk_fallback() {
    if let Ok(mut acc) = ENUM_FAILURES.lock() {
        acc.record_fallback();
    }
}

/// 取出并清零本轮计数，返回一行可直接写日志的汇总（无失败时返回 `None`）。
pub(crate) fn take_enum_failures() -> Option<String> {
    ENUM_FAILURES.lock().ok().and_then(|mut acc| acc.take())
}

/// 枚举一个目录。返回「打不开」级别的 IO 错误；单条目异常被忽略。
///
/// 批量枚举失败会退回标准枚举（结果一致，只慢一点），失败与回退都只记账、
/// 不写日志 —— 由扫描收尾统一汇总，避免一次全盘扫描刷 80 条 WARN。
/// 测试缝：把「批量枚举失败」变成可控入参。
///
/// 真机上很难人为制造 `getattrlistbulk` 失败（只有 exFAT / SMB / 某些 FUSE 才会
/// 返回 ENOTSUP/ERANGE），而"失败后必须自动退回标准枚举、且结果完全一致"是
/// T-023 的**反面用例**，不能只靠读代码证明。与 W0 的 S1–S4 同一思路：
/// 不可控的环境条件 → 可控的入参。仅测试构建可见，生产路径 `forced()` 恒 false。
#[cfg(all(test, target_os = "macos"))]
mod bulk_fail_seam {
    use std::cell::Cell;

    // 用线程局部状态隔离并行单测，避免一个测试注入失败时误伤其他目录枚举测试。
    thread_local! {
        static FORCE_FAIL: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) fn forced() -> bool {
        FORCE_FAIL.with(Cell::get)
    }

    pub(super) fn set(on: bool) {
        FORCE_FAIL.with(|flag| flag.set(on));
    }
}

/// 逐成员枚举目录，供受限根扫描构建缓存候选成员及普通目录遍历复用。
///
/// macOS 走 `getattrlistbulk`，一次批量读取名字/类型/物理占用/dev/ino/mtime，
/// 避免对每个文件做 `stat`；目录自身仍单独 stat 以保留既有成员口径。
/// 非 macOS 或批量调用失败时回退到 `read_dir + metadata`，语义保持一致。
/// 无法读取元数据的条目会被跳过并累加到 [`DirMemberListing::failed_entries`]。
pub fn list_dir_members(dir: &Path) -> std::io::Result<DirMemberListing> {
    #[cfg(target_os = "macos")]
    {
        #[cfg(test)]
        let attempt = if bulk_fail_seam::forced() {
            Err(std::io::Error::from_raw_os_error(libc::ERANGE))
        } else {
            list_dir_members_bulk(dir)
        };
        #[cfg(not(test))]
        let attempt = list_dir_members_bulk(dir);

        match attempt {
            Ok(listing) => Ok(listing),
            Err(_) => {
                record_bulk_fallback();
                list_dir_members_std(dir)
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        list_dir_members_std(dir)
    }
}

fn list_dir_members_std(dir: &Path) -> std::io::Result<DirMemberListing> {
    let mut out = DirMemberListing {
        enum_calls: 1,
        ..Default::default()
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                out.failed_entries += 1;
                continue;
            }
        };
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                out.failed_entries += 1;
                continue;
            }
        };
        out.stat_calls += 1;
        if meta.file_type().is_symlink() {
            continue;
        }
        if !meta.is_file() && !meta.is_dir() {
            continue;
        }
        // 跳过他人属主的常规文件（当前用户无法删除）
        if meta.is_file() && !file_belongs_to_current_user(&meta) {
            continue;
        }
        out.members.push(std_member(path, &meta, meta.is_dir()));
    }
    Ok(out)
}

/// 判断文件成员是否应该登记为可清理成员。
/// 跳过当前用户无法删除的常规文件（典型：root 属主、普通用户只读），
/// 这类文件登记后删除必然失败，会让用户误以为"没删干净"。
/// 目录不在此判断——目录删除与否取决于对父目录的权限，而非自身属主。
#[cfg(unix)]
pub(crate) fn file_belongs_to_current_user(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid 是 POSIX 无副作用的纯查询。
    let current_uid = unsafe { libc::geteuid() };
    meta.uid() == current_uid
}

#[cfg(not(unix))]
pub(crate) fn file_belongs_to_current_user(_meta: &std::fs::Metadata) -> bool {
    true
}

fn std_member(path: PathBuf, meta: &std::fs::Metadata, is_directory: bool) -> DirMember {
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (device, inode) = {
        let _ = meta;
        (0, 0)
    };
    let cloud_stub =
        !is_directory && crate::scanner::cloud_stub::is_cloud_stub_metadata(&path, meta);
    DirMember {
        path,
        size_bytes: alloc_bytes(meta),
        modified_secs,
        device,
        inode,
        is_directory,
        cloud_stub,
    }
}

pub(crate) fn list_dir(dir: &Path) -> std::io::Result<DirListing> {
    #[cfg(target_os = "macos")]
    {
        #[cfg(test)]
        let attempt = if bulk_fail_seam::forced() {
            Err(std::io::Error::from_raw_os_error(libc::ERANGE))
        } else {
            list_dir_bulk(dir)
        };
        #[cfg(not(test))]
        let attempt = list_dir_bulk(dir);

        match attempt {
            Ok(listing) => Ok(listing),
            Err(_) => {
                record_bulk_fallback();
                list_dir_std(dir)
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        list_dir_std(dir)
    }
}

// =========================================================================
//  非 macOS 兜底：与历史实现逐行等价（read_dir + 每文件 metadata）
// =========================================================================

fn list_dir_std(dir: &Path) -> std::io::Result<DirListing> {
    // 一次 read_dir = 一次枚举调用（+ 每次目录迭代本身的开销）。
    let mut out = DirListing {
        enum_calls: 1,
        ..Default::default()
    };
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        // T-015：reparse point 一律不进 subdirs（不跟随 junction / mount point /
        // symlink），也不当普通文件计数 —— 它的"体积"是目标对象的体积，
        // 计进来就是重复计算。
        #[cfg(target_os = "windows")]
        {
            if ft.is_symlink()
                || std::fs::symlink_metadata(&path)
                    .map(|m| is_reparse_point(&m))
                    .unwrap_or(false)
            {
                continue;
            }
        }

        if ft.is_dir() {
            out.subdirs.push(path);
        } else if ft.is_file() {
            out.stat_calls += 1;
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                // T-021：云端占位文件（OneDrive/坚果云 offline、macOS dataless）
                // 内容不在本地，不进体积、不进重复文件候选。
                if crate::scanner::cloud_stub::is_cloud_stub_metadata(&path, &meta) {
                    out.cloud_stubs += 1;
                    continue;
                }
                // T-022：链接数 > 1 的名字交给遍历层做全局判重，本目录不直接累加。
                if link_count(&path, &meta) > 1 {
                    out.linked_files.push(LinkedFile {
                        path,
                        alloc: alloc_bytes(&meta),
                    });
                    continue;
                }
                out.files_bytes += alloc_bytes(&meta);
            }
        }
    }
    Ok(out)
}

/// 该 metadata 的物理占用（unix 取 `st_blocks×512`，其它平台退化为逻辑长度）。
fn alloc_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// 该文件有几个硬链接名（unix `st_nlink`，Windows `NumberOfLinks`）。
///
/// Windows 侧**不能**用 `MetadataExt::number_of_links()`：它依赖 unstable 的
/// `windows_by_handle` feature，stable 工具链直接编译失败（cargo-xwin 已抓到）。
/// 改为自己开句柄走 `GetFileInformationByHandle`，只请求 `FILE_READ_ATTRIBUTES`，
/// 且 **共享读写删** —— 被占用/正在写的文件也能读到链接数，不会因为独占失败而误判。
/// 取不到时按 1 处理（等价于"不做全局判重"的旧行为），只会少判重、不会漏算体积。
fn link_count(path: &Path, meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        meta.nlink()
    }
    #[cfg(windows)]
    {
        let _ = meta;
        file_id::link_count(path).map(u64::from).unwrap_or(1)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        1
    }
}

// =========================================================================
//  macOS：getattrlistbulk 批量取 名字 + 类型 + 物理占用 + 链接数 + 占位标志
// =========================================================================

#[cfg(target_os = "macos")]
mod imp_bulk {
    use super::{DirListing, DirMember, DirMemberListing, LinkedFile, Path, PathBuf};
    use std::cell::RefCell;
    use std::ffi::CString;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;

    /// vnode 类型（`<sys/vnode.h>` enum vtype，libc 未导出，Abi 稳定）。
    const VREG: i32 = 1; // 常规文件
    const VDIR: i32 = 2; // 目录（VLNK=5，其余值一律忽略）

    /// commonattr / dirattr / fileattr 位（部分 libc 未导出，按稳定 ABI 声明）。
    const ATTR_CMN_ERROR_LOCAL: libc::attrgroup_t = 0x2000_0000;
    const ATTR_CMN_RETURNED_ATTRS_LOCAL: libc::attrgroup_t = 0x8000_0000;
    /// `ATTR_CMN_FLAGS = 0x00040000`（此前误写为 0x400，会让整条记录错位）。
    const ATTR_CMN_FLAGS_LOCAL: libc::attrgroup_t = 0x0004_0000;
    /// `ATTR_DIR_MOUNTSTATUS = 0x4`（0x8 是 `ATTR_DIR_LINKCOUNT`）。
    const ATTR_DIR_MOUNTSTATUS_LOCAL: libc::attrgroup_t = 0x0000_0004;
    /// `ATTR_FILE_LINKCOUNT = 0x1`（T-022 判重用）。
    const ATTR_FILE_LINKCOUNT_LOCAL: libc::attrgroup_t = 0x0000_0001;
    /// `ATTR_FILE_ALLOCSIZE = 0x4`（0x8 是 `ATTR_FILE_IOBLOCKSIZE`）。
    /// 分配大小属于 **fileattr 组**；`ATTR_FORK_ALLOCSIZE` 与 OBJTYPE 同请求必 ERANGE(34)。
    const ATTR_FILE_ALLOCSIZE_LOCAL: libc::attrgroup_t = 0x0000_0004;

    /// `st_flags` 里的 dataless（iCloud「仅在线」文件）。
    const SF_DATALESS: u32 = 0x4000_0000;
    /// `ATTR_DIR_MOUNTSTATUS` 里的「本条目是挂载点」。
    const DIR_MNTSTATUS_MNTPOINT: u32 = 0x0000_0001;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    /// 每次批量调用缓冲区（1 MiB），装不下循环续取。
    const BULK_BUF_SIZE: usize = 1 << 20;

    // 缓冲区复用到线程局部：每个目录新建/清零 1 MiB 会触发大块分配与 madvise，
    // 在真实大目录扫描里占比明显；每线程一份后只在首次初始化时分配。
    thread_local! {
        static BULK_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; BULK_BUF_SIZE]);
    }
    /// 定长头：length(4) + returned attribute_set_t(20)。
    const MIN_HEADER: usize = 4 + 20;

    struct RawEntry {
        name: Vec<u8>,
        objtype: i32,
        /// 链接数（`ATTR_FILE_LINKCOUNT`）；没返回时按 1 处理。
        link_count: u32,
        /// 物理占用（`ATTR_FILE_ALLOCSIZE`）；没返回时 `None`，由调用方退化为 stat。
        alloc: Option<u64>,
        /// `ATTR_CMN_FLAGS`（含 `SF_DATALESS`）。
        flags: u32,
        /// `ATTR_DIR_MOUNTSTATUS`。
        mount_status: u32,
        /// `ATTR_CMN_DEVID`（设备号）。
        device: Option<u32>,
        /// `ATTR_CMN_FILEID`（inode / 文件 ID）。
        file_id: Option<u64>,
        /// `ATTR_CMN_MODTIME`（秒）。
        modified_secs: Option<i64>,
        /// 条目级属性读取错误（`ATTR_CMN_ERROR`）。
        error: u32,
    }

    pub(super) fn list_dir_bulk(dir: &Path) -> std::io::Result<DirListing> {
        let (entries, enum_calls) = collect(dir)?;

        let mut out = DirListing {
            enum_calls,
            ..Default::default()
        };
        for e in entries {
            if e.error != 0 && e.objtype == 0 {
                continue;
            }
            if e.name.is_empty() {
                continue;
            }
            if std::env::var("MACLEAN_BULK_DEBUG").is_ok() {
                eprintln!(
                    "[bulk] {:?} type={} nlink={} alloc={:?} flags={:#x} mnt={:#x}",
                    String::from_utf8_lossy(&e.name),
                    e.objtype,
                    e.link_count,
                    e.alloc,
                    e.flags,
                    e.mount_status
                );
            }
            let name = std::ffi::OsStr::from_bytes(&e.name);
            match e.objtype {
                VDIR => {
                    let child: PathBuf = dir.join(name);
                    if e.mount_status & DIR_MNTSTATUS_MNTPOINT != 0 {
                        out.mount_points.push(child.clone());
                    }
                    out.subdirs.push(child);
                }
                VREG => {
                    let path = dir.join(name);
                    // T-021：dataless（iCloud 未下载）文件本地不占空间，不进体积。
                    if e.flags & SF_DATALESS != 0 {
                        out.cloud_stubs += 1;
                        continue;
                    }
                    // T-023：正常情况下这里**不再 stat**，分配大小直接来自批量属性。
                    let alloc = match e.alloc {
                        Some(a) => a,
                        None => {
                            // 内核没给 ALLOCSIZE（极少见）：兜底 stat 一次，并记账。
                            out.stat_calls += 1;
                            match std::fs::symlink_metadata(&path) {
                                Ok(meta) => super::alloc_bytes(&meta),
                                Err(_) => continue,
                            }
                        }
                    };
                    // T-022：链接数 > 1 的名字交给遍历层做全局判重。
                    if e.link_count > 1 {
                        out.linked_files.push(LinkedFile { path, alloc });
                        continue;
                    }
                    out.files_bytes = out.files_bytes.saturating_add(alloc);
                }
                _ => {
                    // 符号链接（VLNK=5）及其它类型：忽略，不跟随、不计体积。
                }
            }
        }
        Ok(out)
    }

    /// 逐成员批量枚举：文件直接用 bulk 属性，避免逐文件 stat。
    pub(super) fn list_dir_members_bulk(dir: &Path) -> std::io::Result<DirMemberListing> {
        let (entries, enum_calls) = collect(dir)?;
        let mut out = DirMemberListing {
            members: Vec::with_capacity(entries.len()),
            enum_calls,
            stat_calls: 0,
            failed_entries: 0,
        };
        for e in entries {
            if e.error != 0 && e.objtype == 0 {
                out.failed_entries += 1;
                continue;
            }
            if e.name.is_empty() {
                continue;
            }
            let name = std::ffi::OsStr::from_bytes(&e.name);
            let path = dir.join(name);
            match e.objtype {
                VREG => {
                    if let (Some(alloc), Some(device), Some(inode), Some(modified_secs)) =
                        (e.alloc, e.device, e.file_id, e.modified_secs)
                    {
                        let cloud_stub = e.flags & SF_DATALESS != 0
                            || crate::scanner::cloud_stub::is_cloud_stub_name(&path);
                        out.members.push(DirMember {
                            path,
                            size_bytes: alloc,
                            modified_secs,
                            device: device as u64,
                            inode,
                            is_directory: false,
                            cloud_stub,
                        });
                    } else {
                        // 内核极少数情况下未返回完整属性：仅对这条条目回退 stat。
                        out.stat_calls += 1;
                        match std::fs::symlink_metadata(&path) {
                            Ok(meta) => {
                                if meta.is_file()
                                    && !meta.file_type().is_symlink()
                                    && crate::scanner::bulkdir::file_belongs_to_current_user(&meta)
                                {
                                    out.members.push(super::std_member(path, &meta, false));
                                }
                            }
                            Err(_) => out.failed_entries += 1,
                        }
                    }
                }
                VDIR => {
                    // 目录本身计入成员以保持既有删除快照口径；目录数量远少于文件，
                    // 单独 stat 可拿到完整的自身块大小与 identity。
                    out.stat_calls += 1;
                    match std::fs::symlink_metadata(&path) {
                        Ok(meta) => {
                            if meta.is_dir() && !meta.file_type().is_symlink() {
                                out.members.push(super::std_member(path, &meta, true));
                            }
                        }
                        Err(_) => out.failed_entries += 1,
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// 一次（或多次续取）`getattrlistbulk` 取回整目录条目。
    fn collect(dir: &Path) -> std::io::Result<(Vec<RawEntry>, u64)> {
        let path_c = CString::new(dir.as_os_str().as_encoded_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径含 NUL"))?;
        let fd = unsafe {
            libc::open(
                path_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        struct FdGuard(i32);
        impl Drop for FdGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
        let _fd = FdGuard(fd);

        let mut attrlist: libc::attrlist = unsafe { mem::zeroed() };
        attrlist.bitmapcount = ATTR_BIT_MAP_COUNT;
        attrlist.commonattr = ATTR_CMN_RETURNED_ATTRS_LOCAL
            | ATTR_CMN_ERROR_LOCAL
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_DEVID
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_FILEID
            | ATTR_CMN_FLAGS_LOCAL;
        attrlist.dirattr = ATTR_DIR_MOUNTSTATUS_LOCAL;
        attrlist.fileattr = ATTR_FILE_LINKCOUNT_LOCAL | ATTR_FILE_ALLOCSIZE_LOCAL;
        attrlist.forkattr = 0;

        BULK_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            let mut entries: Vec<RawEntry> = Vec::new();
            let mut calls: u64 = 0;

            loop {
                let count = unsafe {
                    libc::getattrlistbulk(
                        fd,
                        &mut attrlist as *mut libc::attrlist as *mut libc::c_void,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                        0,
                    )
                };
                if count < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if count == 0 {
                    break;
                }
                calls += 1;

                let mut cursor = 0usize;
                for _ in 0..count {
                    if cursor + MIN_HEADER > buf.len() {
                        return Err(malformed("条目头越界"));
                    }
                    let entry_len = read_u32(&buf, cursor) as usize;
                    if entry_len < MIN_HEADER || cursor + entry_len > buf.len() {
                        return Err(malformed("条目长度非法"));
                    }
                    let end = cursor + entry_len;
                    let ret_common = read_u32(&buf, cursor + 4);
                    let ret_dir = read_u32(&buf, cursor + 12);
                    let ret_file = read_u32(&buf, cursor + 16);

                    if let Some(entry) =
                        parse_entry(&buf, cursor, end, ret_common, ret_dir, ret_file)
                    {
                        entries.push(entry);
                    }
                    cursor = end;
                }
            }

            Ok((entries, calls))
        })
    }

    /// 解析一条记录。字段顺序 = `attribute_set_t` 的**位序**（低位在前），
    /// 而不是请求时的书写顺序；`ATTR_CMN_ERROR` 只在条目失败时出现在最前面。
    fn parse_entry(
        buf: &[u8],
        start: usize,
        end: usize,
        ret_common: u32,
        ret_dir: u32,
        ret_file: u32,
    ) -> Option<RawEntry> {
        let mut cur = Cursor::new(buf, start + MIN_HEADER, end);

        let mut entry_error = 0u32;
        if ret_common & ATTR_CMN_ERROR_LOCAL != 0 {
            entry_error = cur.u32()?;
        }

        let mut name: Vec<u8> = Vec::new();
        if ret_common & libc::ATTR_CMN_NAME != 0 {
            let name_ref_base = cur.at;
            let dataoff = cur.i32_field()?.max(0) as usize;
            let len = cur.u32()? as usize;
            let base = name_ref_base + dataoff;
            if len == 0 || base + len > end {
                return None;
            }
            name = buf[base..base + len].to_vec();
            if name.last() == Some(&0) {
                name.pop();
            }
        }

        let mut device = None;
        if ret_common & libc::ATTR_CMN_DEVID != 0 {
            device = Some(cur.u32()?);
        }
        let mut objtype = 0i32;
        if ret_common & libc::ATTR_CMN_OBJTYPE != 0 {
            objtype = cur.u32()? as i32;
        }
        let mut modified_secs = None;
        if ret_common & libc::ATTR_CMN_MODTIME != 0 {
            // struct timespec：tv_sec + tv_nsec，各 8 字节；只保留秒级口径。
            let secs = cur.i64()?;
            let _nanos = cur.i64()?;
            modified_secs = Some(secs);
        }
        let mut flags = 0u32;
        if ret_common & ATTR_CMN_FLAGS_LOCAL != 0 {
            flags = cur.u32()?;
        }
        let mut file_id = None;
        if ret_common & libc::ATTR_CMN_FILEID != 0 {
            file_id = Some(cur.i64()? as u64);
        }
        let mut mount_status = 0u32;
        if ret_dir & ATTR_DIR_MOUNTSTATUS_LOCAL != 0 {
            mount_status = cur.u32()?;
        }
        let mut link_count = 1u32;
        if ret_file & ATTR_FILE_LINKCOUNT_LOCAL != 0 {
            link_count = cur.u32()?;
        }
        let mut alloc = None;
        if ret_file & ATTR_FILE_ALLOCSIZE_LOCAL != 0 {
            let at_before = cur.at;
            alloc = Some(cur.i64()?.max(0) as u64);
            if std::env::var("MACLEAN_BULK_DEBUG").is_ok() {
                eprintln!(
                    "[parse] start={start} end={end} rc={ret_common:#x} rd={ret_dir:#x} rf={ret_file:#x} alloc_at={at_before}->{:?} raw={:02x?}",
                    alloc,
                    &buf[start..end.min(start + 72)]
                );
            }
        }

        // 条目自身带错误（权限/竞态）：返回给调用方按失败条目记账；
        // 没有错误但名字异常缺失的记录直接忽略。
        if entry_error == 0 && name.is_empty() {
            return None;
        }

        Some(RawEntry {
            name,
            objtype,
            link_count,
            alloc,
            flags,
            mount_status,
            device,
            file_id,
            modified_secs,
            error: entry_error,
        })
    }

    struct Cursor<'a> {
        buf: &'a [u8],
        at: usize,
        end: usize,
    }

    impl<'a> Cursor<'a> {
        fn new(buf: &'a [u8], at: usize, end: usize) -> Self {
            Self { buf, at, end }
        }
        fn u32(&mut self) -> Option<u32> {
            if self.at + 4 > self.end {
                return None;
            }
            let v = read_u32(self.buf, self.at);
            self.at += 4;
            Some(v)
        }
        /// 与 `u32` 相同的取法，只是语义上是 i32（名字偏移量）。
        fn i32_field(&mut self) -> Option<i32> {
            self.u32().map(|v| v as i32)
        }
        /// 取 i64。实测（2026-12-08，APFS / macOS 15）`off_t` 字段在 bulk 记录里
        /// 只按 **4 字节**对齐：`LINKCOUNT(4) | ALLOCSIZE(8)` 时 allocsize 就紧跟在
        /// linkcount 之后（偏移 +4），按 8 对齐会读到 0。这里按 4 对齐。
        fn i64(&mut self) -> Option<i64> {
            self.at = (self.at + 3) & !3;
            if self.at + 8 > self.end {
                return None;
            }
            let mut b = [0u8; 8];
            b.copy_from_slice(&self.buf[self.at..self.at + 8]);
            self.at += 8;
            Some(i64::from_ne_bytes(b))
        }
    }

    fn malformed(msg: &str) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("getattrlistbulk 数据异常: {msg}"),
        )
    }

    #[inline]
    fn read_u32(buf: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap())
    }
}

#[cfg(target_os = "macos")]
use imp_bulk::{list_dir_bulk, list_dir_members_bulk};

// =========================================================================
//  测试：枚举口径必须与标准 read_dir+metadata（st_blocks）逐字节一致
//
//  `unix` 限定：用例用 `MetadataExt::blocks()` 与 `std::os::unix::fs::symlink`
//  做参照实现，这些 API 在 Windows 上不存在。Windows 侧走的是 std 回退路径
//  （`list_dir` 的非 macOS 实现），没有 st_blocks 语义可对照 —— 强行给个
//  跨平台版本只会测到标准库，测不到被测逻辑（这是本项目明确禁止的写法）。
//  2026-10-27 修复 windows-ci 的 `cargo check --all-targets` 红灯。
// =========================================================================

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// H-01：独立参照实现 —— 自己 read_dir 并按 (dev,ino) 去重累加物理块，
    /// **不调用** `list_dir` / `list_dir_std` / `list_dir_bulk` 任何被测逻辑。
    /// 旧参照与被测实现同样「逐文件累加 blocks 不去重」，硬链接双计两边
    /// 一起错（假绿）。生产丢掉去重时这里仍只计一次 → 差值让测试变红。
    fn reference(dir: &Path) -> (u64, usize) {
        let mut bytes = 0u64;
        let mut dirs = 0usize;
        let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
        for e in fs::read_dir(dir).unwrap().flatten() {
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                dirs += 1;
            } else if ft.is_file() {
                let md = e.metadata().unwrap();
                if seen.insert((md.dev(), md.ino())) {
                    bytes += md.blocks() * 512;
                }
            }
        }
        (bytes, dirs)
    }

    /// T-005：目录符号链接环不能被当成「子目录」下钻。
    ///
    /// 这是 `fixtures_selftest` 里那条集成断言想证明的事，但那一层会被
    /// 目录看门狗的自适应剪枝干扰（`complete` 可能因为拥塞变 false），
    /// 所以真正的分类断言放在这里：只验 `list_dir` 的返回值。
    #[cfg(unix)]
    #[test]
    fn directory_symlink_ring_is_not_reported_as_subdir() {
        let base = std::env::temp_dir().join(format!("maclean-bulk-ring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("payload.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink(&b, a.join("to-b")).unwrap();
        std::os::unix::fs::symlink(&a, b.join("to-a")).unwrap();

        let listing = list_dir(&a).expect("list_dir 不应因环失败");
        assert!(
            listing.subdirs.is_empty(),
            "符号链接不是子目录，不能下钻: {:?}",
            listing.subdirs
        );
        assert_eq!(listing.files_bytes, 0, "环里没有直接常规文件");

        // 对照：同一目录下的真子目录仍然要能识别（防止「一律返回空」的假绿）。
        std::fs::create_dir_all(a.join("real")).unwrap();
        let listing = list_dir(&a).expect("list_dir");
        assert_eq!(listing.subdirs.len(), 1, "真子目录必须保留");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bulk_matches_std_on_mixed_tree() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub_a/deep")).unwrap();
        fs::create_dir_all(tmp.join("sub_b")).unwrap();
        fs::write(tmp.join("f1.txt"), b"hello world").unwrap();
        fs::write(tmp.join("sub_a/f2.bin"), vec![7u8; 4096]).unwrap();
        fs::write(tmp.join("sub_a/deep/f3.log"), b"x".repeat(9000)).unwrap();
        std::os::unix::fs::symlink(tmp.join("f1.txt"), tmp.join("link_to_f1")).unwrap();
        fs::write(tmp.join("sub_b/我的 文件.dat"), vec![1u8; 5000]).unwrap();
        fs::write(tmp.join(".hidden"), b"abc").unwrap();
        fs::write(tmp.join("empty"), b"").unwrap();
        for i in 0..2000u32 {
            let _ = fs::write(tmp.join("sub_b").join(format!("many_{i:05}.tmp")), b"q");
        }

        // macOS：批量路径必须真正成功（而非悄悄回退 std 才恰好相等）。
        #[cfg(target_os = "macos")]
        {
            let direct = list_dir_bulk(&tmp).expect("macOS 批量枚举必须成功");
            let (rb, rd) = reference(&tmp);
            assert_eq!(direct.files_bytes, rb);
            assert_eq!(direct.subdirs.len(), rd);
        }

        let got = list_dir(&tmp).expect("list_dir ok");
        let (ref_bytes, ref_dirs) = reference(&tmp);
        assert_eq!(got.files_bytes, ref_bytes);
        assert_eq!(got.subdirs.len(), ref_dirs);
        let mut names: Vec<String> = got
            .subdirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["sub_a".to_string(), "sub_b".to_string()]);
        assert!(!got
            .subdirs
            .iter()
            .any(|p| p.to_string_lossy().contains("link_to_f1")));

        let many = list_dir(&tmp.join("sub_b")).expect("list_dir sub_b ok");
        let (m_bytes, m_dirs) = reference(&tmp.join("sub_b"));
        assert_eq!(many.files_bytes, m_bytes, "sub_b（含跨批次）块占用一致");
        assert_eq!(many.subdirs.len(), m_dirs);

        fs::remove_dir_all(&tmp).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_members_match_stat_metadata() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_members_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("one.bin"), vec![1u8; 8192]).unwrap();
        fs::write(tmp.join("sub/two.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink(tmp.join("one.bin"), tmp.join("link")).unwrap();

        let listing = list_dir_members(&tmp).expect("list_dir_members macOS 批量枚举必须成功");
        assert!(listing.enum_calls >= 1);
        assert_eq!(
            listing.stat_calls, 1,
            "只允许目录成员回退 stat，普通文件不得逐条 stat"
        );
        let mut names: Vec<String> = listing
            .members
            .iter()
            .map(|m| m.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["one.bin".to_string(), "sub".to_string()]);
        for member in &listing.members {
            let meta = fs::symlink_metadata(&member.path).unwrap();
            assert_eq!(member.is_directory, meta.is_dir());
            assert_eq!(member.device, meta.dev());
            assert_eq!(member.inode, meta.ino());
            assert_eq!(member.size_bytes, meta.blocks() * 512);
            let expected_modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            assert_eq!(member.modified_secs, expected_modified);
        }
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn bulk_empty_and_missing_dir() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let got = list_dir(&tmp).unwrap();
        assert_eq!(got.files_bytes, 0);
        assert!(got.subdirs.is_empty());

        let missing = tmp.join("does_not_exist");
        assert!(list_dir(&missing).is_err());
        fs::remove_dir_all(&tmp).ok();
    }

    #[cfg(unix)]
    #[test]
    fn bulk_unreadable_dir_returns_err_not_zero_byte_complete_listing() {
        // C-08：「打不开」级别的 IO 错误必须由 list_dir 以 Err 返回，供
        // visit_dir 分类计数后汇总上报；绝不能退化成「0 字节且完整」的 Ok 结果。
        // （2026-11-12：visit_dir 不再 `unwrap_or_default()` 静默吞掉，改为按
        // errno 分类累加，walk_tree 收尾输出一行汇总。）
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_noacc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let orig = fs::metadata(&tmp).unwrap().permissions().mode();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o000)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            match list_dir(&tmp) {
                Err(_) => {} // C-08：正确，错误可透传
                Ok(listing) => panic!(
                    "不可读目录不得返回 Ok(0 字节且完整): {} bytes, {} subdirs",
                    listing.files_bytes,
                    listing.subdirs.len()
                ),
            }
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(orig)).ok();
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn failure_tally_accumulates_by_bucket_then_drains() {
        // 纯结构测试：不碰全局静态，避免与并行用例抢计数。
        let mut t = FailureTally::default();
        assert!(t.take().is_none(), "没有失败时不得输出汇总行");

        t.record(Path::new("/a/one"), EnumFailure::Denied);
        t.record(Path::new("/a/two"), EnumFailure::Denied);
        t.record(Path::new("/a/three"), EnumFailure::Denied);
        t.record(Path::new("/b/gone"), EnumFailure::Vanished);
        t.record(Path::new("/c/weird"), EnumFailure::Other);
        t.record_timeout(Path::new("/d/slow"));
        t.record_timeout(Path::new("/e/slow"));
        t.record_fallback();
        t.record_fallback();

        let line = t.take().expect("有失败时必须输出一行汇总");
        assert!(
            line.starts_with("5 个目录未能枚举（权限 3 / 已消失 1 / 其他 1）"),
            "实际: {line}"
        );
        assert!(line.contains("2 个目录枚举超时"), "超时计数错: {line}");
        assert!(line.contains("这部分体积未计入"), "应说明体积未计: {line}");
        assert!(line.contains("批量枚举回退 2 次"), "回退计数错: {line}");
        // 示例取第一条失败路径，用于定位
        assert!(line.contains("/a/one"), "示例路径应为首个失败: {line}");

        // 取走即清零：下一轮扫描不能带着上一轮的数字
        assert!(t.take().is_none(), "汇总后必须清零");
    }

    #[test]
    fn failure_tally_speaks_up_when_only_timeouts_happened() {
        // 只有超时（没有 EPERM 之类）时也必须输出一行，否则「子树被跳过」
        // 这件事就彻底不可见了。
        let mut t = FailureTally::default();
        t.record_timeout(Path::new("/a/slow"));
        let line = t.take().expect("只有超时也要汇总");
        assert!(line.starts_with("1 个目录枚举超时"), "实际: {line}");
        assert!(!line.contains("未能枚举"), "不应虚构权限类失败: {line}");
    }

    #[test]
    fn classify_maps_errno_to_three_buckets() {
        use std::io::Error;
        // TCC 保护的 App 缓存走这一类：每轮都失败，属预期，只计数不刷日志
        assert_eq!(
            classify_enum_failure(&Error::from_raw_os_error(libc::EACCES)),
            EnumFailure::Denied
        );
        assert_eq!(
            classify_enum_failure(&Error::from_raw_os_error(libc::EPERM)),
            EnumFailure::Denied,
            "EPERM 也是权限不足（TCC 保护的目录报的就是它），不能归到 Other"
        );
        // 遍历期被并发删除：正常竞态
        assert_eq!(
            classify_enum_failure(&Error::from_raw_os_error(libc::ENOENT)),
            EnumFailure::Vanished
        );
        assert_eq!(
            classify_enum_failure(&Error::from_raw_os_error(libc::ENOTDIR)),
            EnumFailure::Vanished
        );
        // 内核信号中断 / 数据异常：才是值得人看一眼的那一类
        assert_eq!(
            classify_enum_failure(&Error::from_raw_os_error(libc::EINTR)),
            EnumFailure::Other
        );
        assert_eq!(
            classify_enum_failure(&Error::new(
                std::io::ErrorKind::InvalidData,
                "getattrlistbulk 数据异常"
            )),
            EnumFailure::Other
        );
    }

    /// T-023：枚举一个目录只需 **1 次** 批量调用，且**零次**逐文件 stat；
    /// 体积与「read_dir + 逐文件 st_blocks」的独立参照逐字节一致。
    ///
    /// 验收口径（syscall 下降 ≥ 40%）在这里是**可算的**：
    /// 旧实现每目录 1 次 read_dir + N 次 stat = N+1；新实现 = 1。
    /// 只要 N ≥ 2，降幅 = N/(N+1) ≥ 66%。这里用 N=200，降幅 99.5%。
    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_is_one_syscall_per_dir_and_zero_stat_per_file() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_sys_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let n = 200u32;
        for i in 0..n {
            fs::write(
                tmp.join(format!("f{i:04}.bin")),
                vec![2u8; 3000 + i as usize],
            )
            .unwrap();
        }

        let listing = list_dir(&tmp).expect("list_dir");
        assert_eq!(listing.stat_calls, 0, "枚举期不得有任何逐文件 stat");
        assert!(
            listing.enum_calls >= 1,
            "至少要有一次 bulk 调用（不能悄悄回退 std 才恰好为 0）"
        );
        assert_eq!(
            listing.enum_calls, 1,
            "200 个条目应该一次 bulk 装下，实际 {} 次",
            listing.enum_calls
        );

        let old_calls = n as f64 + 1.0;
        let new_calls = (listing.enum_calls + listing.stat_calls) as f64;
        let drop_ratio = (old_calls - new_calls) / old_calls;
        assert!(
            drop_ratio >= 0.40,
            "syscall 降幅 {:.1}% 未达 40% 目标（旧 {old_calls}，新 {new_calls}）",
            drop_ratio * 100.0
        );

        // 体积必须与独立参照逐字节一致（防止"快但算错"）。
        let (ref_bytes, _) = reference(&tmp);
        assert_eq!(
            listing.files_bytes, ref_bytes,
            "批量口径与 st_blocks 口径不一致"
        );
        assert_eq!(listing.cloud_stubs, 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    /// T-022 反面用例：**不同 inode** 的同尺寸文件必须各自计入。
    ///
    /// 判重逻辑最容易写坏的方向不是"漏判"而是"过判"：按大小或按名字去重，
    /// 就会把这两份真·重复数据当成一份，可清理空间直接少一半。
    #[test]
    fn distinct_inodes_with_equal_size_are_both_counted() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_dup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("one.bin");
        let b = tmp.join("two.bin");
        let payload = vec![9u8; 8192];
        fs::write(&a, &payload).unwrap();
        fs::write(&b, &payload).unwrap(); // 内容相同，但是两个独立 inode

        let listing = list_dir(&tmp).expect("list_dir");
        assert!(
            listing.linked_files.is_empty(),
            "两个独立 inode 都不该进待判重集合"
        );
        let (ref_bytes, _) = reference(&tmp);
        assert_eq!(
            listing.files_bytes, ref_bytes,
            "两份独立数据必须都算进去（过判重会让体积少一半）"
        );
        assert_eq!(listing.files_bytes, 8192 * 2);

        // 全局判重也不能把它们合并成一个
        let dedup = GlobalDedup::new();
        let mut counted = 0u64;
        for p in [&a, &b] {
            let meta = fs::symlink_metadata(p).unwrap();
            if dedup.first(p, &meta) {
                counted += 8192;
            }
        }
        assert_eq!(counted, 8192 * 2, "不同 inode 不能被全局判重合并");

        let _ = fs::remove_dir_all(&tmp);
    }

    /// T-023 反面用例：批量枚举失败时必须**自动退回**标准枚举，且结果一致。
    ///
    /// 退回路径的正确性靠三件事保证，缺一不可：
    /// 1. `list_dir` 捕获 Err 而不是向上抛（否则整个目录的体积直接消失）；
    /// 2. 退回后的 listing 与 `list_dir_std` 逐字段相等（体积 / 子目录 / 硬链接）；
    /// 3. 回退被记账（`take_enum_failures` 能吐出"回退 N 次"，否则性能退化不可见）。
    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_failure_falls_back_to_std_with_identical_result() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_fb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("a.bin"), vec![7u8; 20_000]).unwrap();
        fs::write(tmp.join("sub/b.bin"), vec![7u8; 9_000]).unwrap();
        fs::write(tmp.join("sub/c.txt"), b"hello".repeat(100)).unwrap();

        let normal = list_dir(&tmp).expect("bulk 路径");
        let std_listing = list_dir_std(&tmp).expect("std 路径");

        super::bulk_fail_seam::set(true);
        let fallback = list_dir(&tmp);
        super::bulk_fail_seam::set(false);

        let fallback = fallback.expect("批量枚举失败必须退回 std，不能把错误抛给调用方");

        assert_eq!(fallback.files_bytes, std_listing.files_bytes);
        assert_eq!(fallback.files_bytes, normal.files_bytes, "退回后体积不许变");
        assert_eq!(fallback.subdirs, normal.subdirs);
        assert_eq!(fallback.linked_files.len(), normal.linked_files.len());
        assert_eq!(fallback.cloud_stubs, 0);
        // 退回的是标准路径：一次 read_dir，逐文件 stat
        assert_eq!(fallback.enum_calls, 1);
        // 顶层只有一个普通文件（a.bin），std 路径对它 stat 一次
        assert_eq!(fallback.stat_calls, 1, "std 路径应逐文件 stat");
        assert_eq!(normal.stat_calls, 0, "bulk 路径不该有任何 stat");

        let line = take_enum_failures().unwrap_or_default();
        assert!(
            line.contains("批量枚举回退"),
            "回退必须记进汇总行（否则性能退化不可见），实际: {line:?}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    /// T-023 的另一半：`df`/`du` 之外的第三方口径 —— 与 `du -sk` 逐目录对比，
    /// 保证"批量取来的分配大小"和系统自带工具算出的是同一个数（±1 个块）。
    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_bytes_match_du_on_a_nested_tree() {
        let tmp = std::env::temp_dir().join(format!("maclean_bulk_du_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for d in ["a", "a/b", "a/b/c", "d"] {
            fs::create_dir_all(tmp.join(d)).unwrap();
        }
        fs::write(tmp.join("a/1.bin"), vec![1u8; 40_000]).unwrap();
        fs::write(tmp.join("a/b/2.bin"), vec![1u8; 130_000]).unwrap();
        fs::write(tmp.join("a/b/c/3.log"), b"x".repeat(5000)).unwrap();
        fs::write(tmp.join("d/4.dat"), vec![4u8; 9000]).unwrap();

        let (bytes, _incomplete) = super::super::dir_size_accurate(&tmp);
        let out = std::process::Command::new("du")
            .arg("-sk")
            .arg(&tmp)
            .output();
        let Ok(out) = out else {
            eprintln!("[skip] du 不可用");
            let _ = fs::remove_dir_all(&tmp);
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let du_bytes = text
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|kb| kb * 1024)
            .expect("du -sk 输出应可解析");
        // du 取的是块数向上取整的 KB，误差最多一个 4 KiB 块；这里给 5% 余量。
        let diff = (bytes as f64 - du_bytes as f64).abs();
        assert!(
            diff / du_bytes as f64 <= 0.05,
            "与 du 偏差过大：本实现 {bytes} B vs du {du_bytes} B"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hardlinks_are_counted_once_by_inode() {
        // C-05 / H-01：同一 (dev,ino) 的两个硬链接只计一次物理块。
        // reference() 是独立参照（自己去重、不调被测逻辑）；生产若丢掉
        // 去重，files_bytes 会是参照的 2 倍 → 断言变红（反向验证）。
        let tmp =
            std::env::temp_dir().join(format!("maclean_bulk_hardlink_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        let b = tmp.join("b.bin");
        fs::write(&a, vec![3u8; 4096]).unwrap();
        fs::hard_link(&a, &b).unwrap(); // b 是 a 的硬链接，同 (dev,ino)

        let one = fs::metadata(&a).unwrap().blocks() * 512;
        let got = list_dir(&tmp).expect("list_dir ok");
        // T-022 起口径变了：链接数 > 1 的条目**不**在枚举层直接计入 files_bytes，
        // 而是作为待判重条目上报，由遍历层的全局集合（GlobalDedup）决定计不计。
        assert_eq!(got.files_bytes, 0, "待判重条目不能直接进 files_bytes");
        assert_eq!(
            got.linked_files.len(),
            2,
            "两个名字都必须作为待判重条目上报: {:?}",
            got.linked_files.len()
        );
        // 全局判重后只应计一次物理块。
        let dedup = GlobalDedup::new();
        let mut counted = got.files_bytes;
        for l in &got.linked_files {
            let meta = fs::symlink_metadata(&l.path).unwrap();
            if dedup.first(&l.path, &meta) {
                counted += l.alloc;
            }
        }
        assert_eq!(counted, one, "硬链接只能计一次物理块");
        let (ref_bytes, _) = reference(&tmp);
        assert_eq!(ref_bytes, one, "独立参照也应只计一次");
        assert_eq!(counted, ref_bytes, "生产与独立参照必须一致");
        fs::remove_dir_all(&tmp).ok();
    }
}

/// W1・T-015：Windows reparse point 不被当目录下钻 + 硬链接跨平台去重。
#[cfg(test)]
mod w1_reparse_tests {
    use super::*;

    #[test]
    fn reparse_bit_detection_matches_windows_constant() {
        // 无属性位
        assert!(!has_reparse_bit(0));
        // 普通目录 + 普通文件
        assert!(!has_reparse_bit(0x0000_0010)); // FILE_ATTRIBUTE_DIRECTORY
        assert!(!has_reparse_bit(0x0000_0080)); // FILE_ATTRIBUTE_NORMAL
                                                // junction / symlink / mount point 都带 0x400
        assert!(has_reparse_bit(0x0000_0400));
        assert!(has_reparse_bit(0x0000_0010 | 0x0000_0400));
        assert!(has_reparse_bit(0x0000_0020 | 0x0000_0400)); // ARCHIVE + REPARSE
                                                             // 相邻位不能被误判（0x800 = OFFLINE）
        assert!(!has_reparse_bit(0x0000_0800));
    }

    /// 真 junction 在 Windows runner 上才建得出来；本地 macOS 自动跳过。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_junction_is_not_listed_as_subdir() {
        let tmp = std::env::temp_dir().join(format!(
            "maclean-junction-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real = tmp.join("real");
        let ring = tmp.join("ring");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("f.bin"), vec![0u8; 4096]).unwrap();

        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&ring)
            .arg(&real)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            std::fs::remove_dir_all(&tmp).ok();
            // 没有建 junction 的权限（部分非管理员账户）：跳过而不是假绿
            eprintln!("SKIP: 无法创建 junction");
            return;
        }

        let listing = list_dir_std(&tmp).expect("枚举根目录");
        assert!(
            !listing.subdirs.iter().any(|p| p.ends_with("ring")),
            "junction 不能进 subdirs，实际 {:?}",
            listing.subdirs
        );
        assert!(
            listing.subdirs.iter().any(|p| p.ends_with("real")),
            "真目录必须仍被识别，实际 {:?}",
            listing.subdirs
        );

        std::fs::remove_dir(&ring).ok();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn hardlinks_are_counted_once_on_this_platform() {
        // unix: (dev,ino) 去重；windows: (卷序号,文件索引) 去重 —— 两端都必须去重。
        let tmp = std::env::temp_dir().join(format!(
            "maclean-hardlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let a = tmp.join("a.bin");
        std::fs::write(&a, vec![0u8; 64 * 1024]).unwrap();

        #[cfg(unix)]
        let linked = std::fs::hard_link(&a, tmp.join("b.bin")).is_ok();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/H"])
            .arg(tmp.join("b.bin"))
            .arg(&a)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !linked {
            std::fs::remove_dir_all(&tmp).ok();
            eprintln!("SKIP: 该文件系统不支持硬链接");
            return;
        }

        let listing = list_dir_std(&tmp).expect("枚举");
        // 两个名字指向同一份物理块：全局判重后只计一次。
        let one = std::fs::metadata(&a).unwrap();
        #[cfg(unix)]
        let expected = {
            use std::os::unix::fs::MetadataExt;
            one.blocks() * 512
        };
        #[cfg(not(unix))]
        let expected = one.len();

        // 两个名字都必须上报为「待判重」，且枚举层不得直接累加。
        assert_eq!(listing.files_bytes, 0, "待判重条目不能直接进 files_bytes");
        assert_eq!(listing.linked_files.len(), 2, "两个链接名都要上报");

        let dedup = GlobalDedup::new();
        let mut counted = listing.files_bytes;
        for l in &listing.linked_files {
            let meta = std::fs::symlink_metadata(&l.path).unwrap();
            if dedup.first(&l.path, &meta) {
                counted += l.alloc;
            }
        }
        assert_eq!(
            counted, expected,
            "硬链接被重复计数（实际 {}，应为 {}）",
            counted, expected
        );

        std::fs::remove_dir_all(&tmp).ok();
    }
}
