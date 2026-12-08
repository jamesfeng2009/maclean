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
//! 也就是说：**"bulk 只能拿名字和类型" 这个限制本来不存在**，本模块现在的
//! "批量取名字类型 + 逐文件 stat_blocks" 是为了少改代码，不是内核约束。
//! 后续若要再提一次性能，按 T-023 换成 fileattr 组合即可。
//!
//! 因此当前实现：bulk 批量取 **名字 + 类型**（对 d_type 未知的文件系统更稳），再只
//! 对**常规文件**取一次物理占用（`st_blocks×512`，稀疏文件不虚高）。目录自身块不计、
//! 符号链接及其它类型忽略、全程**不跟随符号链接**（`O_NOFOLLOW` + 内核类型）。
//!
//! 现代内核要求 commonattr 必须带 `ATTR_CMN_RETURNED_ATTRS`，否则整次调用 EINVAL；返回
//! 记录按头部的 `attribute_set_t` **动态游标解析**（不硬编码偏移）。
//!
//! 非 macOS（以及 macOS 批量调用失败）走 [`list_dir_std`]，语义与旧的
//! `read_dir + per-file metadata` 完全相同，保证跨平台与兜底正确。

use std::path::{Path, PathBuf};

/// 单个目录的枚举结果：直接常规文件物理占用之和，与其直接子目录。
#[derive(Default)]
pub(crate) struct DirListing {
    /// 直接常规文件数据叉 allocated size 之和（字节，`st_blocks×512`，非逻辑长度）。
    pub files_bytes: u64,
    /// 直接子目录（不含符号链接），供上层下钻。
    pub subdirs: Vec<PathBuf>,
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
        if failed == 0 && self.timeouts == 0 {
            self.bulk_fallback = 0;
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
        let mut msg = parts.join("，");
        msg.push_str("，这部分体积未计入");
        if self.bulk_fallback > 0 {
            msg.push_str(&format!("；批量枚举回退 {} 次", self.bulk_fallback));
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
pub(crate) fn list_dir(dir: &Path) -> std::io::Result<DirListing> {
    #[cfg(target_os = "macos")]
    {
        match list_dir_bulk(dir) {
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
    let mut out = DirListing::default();
    // C-05 / T-015：单目录枚举内按物理标识去重，硬链接只计一次物理块。
    // unix 用 (dev,ino)，Windows 用 (卷序号,文件索引)。
    let mut dedup = InodeDedup::default();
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
            if let Ok(meta) = entry.metadata() {
                if !dedup.first(&path, &meta) {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    out.files_bytes += meta.blocks() * 512;
                }
                #[cfg(not(unix))]
                {
                    out.files_bytes += meta.len();
                }
            }
        }
    }
    Ok(out)
}

// =========================================================================
//  macOS：getattrlistbulk 批量取名字 + 类型
// =========================================================================

#[cfg(target_os = "macos")]
mod imp_bulk {
    use super::{DirListing, Path, PathBuf};
    use std::ffi::CString;
    use std::mem;
    use std::os::unix::ffi::OsStrExt;

    /// vnode 类型（`<sys/vnode.h>` enum vtype，libc 未导出，Abi 稳定）。
    const VREG: i32 = 1; // 常规文件
    const VDIR: i32 = 2; // 目录（VLNK=5，其余值一律忽略）

    /// commonattr 位（部分 libc 未导出，按稳定 ABI 声明）。
    const ATTR_CMN_ERROR_LOCAL: libc::attrgroup_t = 0x2000_0000;
    const ATTR_CMN_RETURNED_ATTRS_LOCAL: libc::attrgroup_t = 0x8000_0000;

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    /// 每次批量调用缓冲区（1 MiB），装不下循环续取。
    const BULK_BUF_SIZE: usize = 1 << 20;
    /// 定长头：length(4) + returned attribute_set_t(20)。
    const MIN_HEADER: usize = 4 + 20;

    struct RawEntry {
        name: Vec<u8>,
        objtype: i32,
    }

    pub(super) fn list_dir_bulk(dir: &Path) -> std::io::Result<DirListing> {
        let common = ATTR_CMN_RETURNED_ATTRS_LOCAL
            | ATTR_CMN_ERROR_LOCAL
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE;
        let entries = collect(dir, common)?;

        let mut out = DirListing::default();
        // C-05：与 std 回退同口径，单目录枚举内按 (dev,ino) 去重。
        #[cfg(unix)]
        let mut dedup = super::InodeDedup::default();
        for e in entries {
            match e.objtype {
                VDIR => {
                    let child: PathBuf = dir.join(std::ffi::OsStr::from_bytes(&e.name));
                    out.subdirs.push(child);
                }
                VREG => {
                    // bulk 在本内核不回 allocated size：只对常规文件取一次物理占用。
                    let path = dir.join(std::ffi::OsStr::from_bytes(&e.name));
                    if let Ok(meta) = std::fs::symlink_metadata(&path) {
                        if meta.is_file() {
                            #[cfg(unix)]
                            {
                                // C-05：同一 inode 的硬链接只计一次。
                                if dedup.first(&path, &meta) {
                                    use std::os::unix::fs::MetadataExt;
                                    out.files_bytes =
                                        out.files_bytes.saturating_add(meta.blocks() * 512);
                                }
                            }
                            #[cfg(not(unix))]
                            {
                                out.files_bytes = out.files_bytes.saturating_add(meta.len());
                            }
                        }
                    }
                }
                _ => {
                    // 符号链接（VLNK=5）及其它类型：忽略，不跟随、不计体积。
                }
            }
        }
        Ok(out)
    }

    fn collect(dir: &Path, common: u32) -> std::io::Result<Vec<RawEntry>> {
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
        attrlist.commonattr = common;

        let mut buf: Vec<u8> = vec![0u8; BULK_BUF_SIZE];
        let mut entries: Vec<RawEntry> = Vec::new();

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

                let mut p = cursor + MIN_HEADER;

                let mut entry_error = 0u32;
                if ret_common & ATTR_CMN_ERROR_LOCAL != 0 {
                    if p + 4 > end {
                        return Err(malformed("error 字段越界"));
                    }
                    entry_error = read_u32(&buf, p);
                    p += 4;
                }

                if ret_common & libc::ATTR_CMN_NAME == 0 {
                    cursor = end;
                    continue;
                }
                if p + 8 > end {
                    return Err(malformed("name attrreference 越界"));
                }
                let name_ref_base = p;
                let name_dataoff = read_i32(&buf, p).max(0) as usize;
                let name_len = read_u32(&buf, p + 4) as usize;
                p += 8;
                let name_base = name_ref_base + name_dataoff;
                if name_len == 0 || name_base + name_len > end {
                    return Err(malformed("名字偏移/长度非法"));
                }
                let mut name = buf[name_base..name_base + name_len].to_vec();
                if name.last() == Some(&0) {
                    name.pop();
                }

                let mut objtype = 0i32;
                if ret_common & libc::ATTR_CMN_OBJTYPE != 0 {
                    if p + 4 > end {
                        return Err(malformed("objtype 越界"));
                    }
                    objtype = read_i32(&buf, p);
                }

                if entry_error != 0 {
                    cursor = end;
                    continue;
                }

                entries.push(RawEntry { name, objtype });
                cursor = end;
            }
        }

        Ok(entries)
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
    #[inline]
    fn read_i32(buf: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes(buf[at..at + 4].try_into().unwrap())
    }
}

#[cfg(target_os = "macos")]
use imp_bulk::list_dir_bulk;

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
        let (ref_bytes, _) = reference(&tmp);
        assert_eq!(got.files_bytes, one, "硬链接只能计一次物理块");
        assert_eq!(ref_bytes, one, "独立参照也应只计一次");
        assert_eq!(got.files_bytes, ref_bytes, "生产与独立参照必须一致");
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
        // 两个名字指向同一份物理块：只计一次
        let one = std::fs::metadata(&a).unwrap();
        #[cfg(unix)]
        let expected = {
            use std::os::unix::fs::MetadataExt;
            one.blocks() * 512
        };
        #[cfg(not(unix))]
        let expected = one.len();
        assert_eq!(
            listing.files_bytes, expected,
            "硬链接被重复计数（实际 {}，应为 {}）",
            listing.files_bytes, expected
        );

        std::fs::remove_dir_all(&tmp).ok();
    }
}
