//! T-001 spike：验证 `getattrlistbulk(2)` 能否在**一次调用**里同时拿到
//! 分配大小、逻辑大小、硬链接数与 dataless 标志。
//!
//! 背景：`scanner/bulkdir.rs` 的注释断言"`ATTR_FORK_ALLOCSIZE` 与 OBJTYPE 同
//! 请求会 ERANGE，所以 bulk 拿不到分配大小"，于是退化为"bulk 取名字 + 每文件
//! 一次 `stat`"。MangoDisk 的 `bulk_directory.rs` 用 `ATTR_FILE_ALLOCSIZE`
//! （fileattr 组，不是 forkattr）且同样带 OBJTYPE，看起来没有这个限制。
//!
//! 本 spike 用三种属性组合对同一目录实测，输出 rc / errno / 解析出的数值，
//! 用来判定"到底是内核限制，还是我们用错了属性组"。
//!
//! 用法：
//!   cargo run -p maclean-core --example bulk_attr_spike -- /Applications
//!   cargo run -p maclean-core --example bulk_attr_spike -- "$HOME/Library/Caches"
//!
//! 注：`#![allow(dead_code)]` 是有意的 —— 三种属性组合里有失败变体（B 组必然
//! ERANGE），保留完整定义才能对着代码复查实测结论，不为通过 lint 而删掉证据。

// 实测脚本：未被调用的变体（尤其必然 ERANGE 的 B 组）是证据，不是死代码。
#![allow(dead_code)]

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("此 spike 仅在 macOS 上有意义（getattrlistbulk 是 Darwin 专有接口）");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    /// ATTR_CMN_FLAGS = 0x00040000（此前误写为 0x400，导致整条记录错位）
    const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
    /// ATTR_DIR_MOUNTSTATUS = 0x4（0x8 是 ATTR_DIR_LINKCOUNT）
    const ATTR_DIR_MOUNTSTATUS: u32 = 0x0000_0004;
    const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
    /// ATTR_FILE_ALLOCSIZE = 0x4（0x8 是 ATTR_FILE_IOBLOCKSIZE）
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const ATTR_FORK_ALLOCSIZE: u32 = 0x0000_0001;
    const SF_DATALESS: u32 = 0x4000_0000;
    const VREG: u32 = 1;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct Totals {
        entries: u32,
        files: u32,
        dataless: u32,
        linked: u32,
        bytes_alloc: u64,
        bytes_len: u64,
    }

    #[derive(Clone, Copy)]
    enum Variant {
        /// 我们想用的组合：分配大小走 fileattr。
        FileAttr,
        /// 现有代码试过的组合：分配大小走 forkattr（预期 ERANGE）。
        ForkAttr,
        /// 完整组合：再加 devid / flags / mountstatus（T-023 想一次拿全）。
        Full,
    }

    impl Variant {
        fn name(self) -> &'static str {
            match self {
                Variant::FileAttr => "A: fileattr=ALLOCSIZE|DATALENGTH|LINKCOUNT",
                Variant::ForkAttr => "B: forkattr=ALLOCSIZE（对照组，预期失败）",
                Variant::Full => "C: A + DEVID|FLAGS + dir MOUNTSTATUS",
            }
        }

        fn attrlist(self) -> AttrList {
            match self {
                Variant::FileAttr => AttrList {
                    bitmapcount: ATTR_BIT_MAP_COUNT,
                    reserved: 0,
                    commonattr: ATTR_CMN_RETURNED_ATTRS
                        | ATTR_CMN_ERROR
                        | ATTR_CMN_NAME
                        | ATTR_CMN_OBJTYPE,
                    volattr: 0,
                    dirattr: 0,
                    fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH,
                    forkattr: 0,
                },
                Variant::ForkAttr => AttrList {
                    bitmapcount: ATTR_BIT_MAP_COUNT,
                    reserved: 0,
                    commonattr: ATTR_CMN_RETURNED_ATTRS
                        | ATTR_CMN_ERROR
                        | ATTR_CMN_NAME
                        | ATTR_CMN_OBJTYPE,
                    volattr: 0,
                    dirattr: 0,
                    fileattr: 0,
                    forkattr: ATTR_FORK_ALLOCSIZE,
                },
                Variant::Full => AttrList {
                    bitmapcount: ATTR_BIT_MAP_COUNT,
                    reserved: 0,
                    commonattr: ATTR_CMN_RETURNED_ATTRS
                        | ATTR_CMN_ERROR
                        | ATTR_CMN_NAME
                        | ATTR_CMN_DEVID
                        | ATTR_CMN_OBJTYPE
                        | ATTR_CMN_FLAGS,
                    volattr: 0,
                    dirattr: ATTR_DIR_MOUNTSTATUS,
                    fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH,
                    forkattr: 0,
                },
            }
        }

        fn wants_dataless(self) -> bool {
            matches!(self, Variant::Full)
        }
    }

    /// 8 字节对齐（sizeof(off_t) = 8，内核按自然对齐排布字段）。
    fn align8(offset: usize) -> usize {
        (offset + 7) & !7
    }

    fn read_u32(buf: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
    }

    fn read_i64(buf: &[u8], at: usize) -> i64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&buf[at..at + 8]);
        i64::from_ne_bytes(b)
    }

    /// 记录内的顺序 = `attribute_set_t` 里的**位序**（低位在前），
    /// 不是请求时的书写顺序。之前把 ATTR_CMN_ERROR 当第一个字段解析，
    /// 导致 objtype 全部错位、常规文件恒为 0。
    struct Cursor<'a> {
        buf: &'a [u8],
        at: usize,
        end: usize,
    }

    impl<'a> Cursor<'a> {
        fn new(buf: &'a [u8], base: usize, len: usize) -> Self {
            Self {
                buf,
                at: base,
                end: base + len,
            }
        }
        fn u32(&mut self) -> Option<u32> {
            if self.at + 4 > self.end {
                return None;
            }
            let v = read_u32(self.buf, self.at);
            self.at += 4;
            Some(v)
        }
        fn skip(&mut self, n: usize) -> Option<()> {
            if self.at + n > self.end {
                return None;
            }
            self.at += n;
            Some(())
        }
        fn align8(&mut self) -> Option<()> {
            self.at = (self.at + 7) & !7;
            if self.at > self.end {
                return None;
            }
            Some(())
        }
        fn i64(&mut self) -> Option<i64> {
            self.align8()?;
            if self.at + 8 > self.end {
                return None;
            }
            let v = read_i64(self.buf, self.at);
            self.at += 8;
            Some(v)
        }
    }

    /// 解析一条记录。返回 (objtype, alloc, logical, linkcount, flags)。
    fn parse_record(
        buf: &[u8],
        base: usize,
        len: usize,
        _variant: Variant,
    ) -> Option<(u32, i64, i64, u32, u32)> {
        // attribute_set_t：5 × u32（common / vol / dir / file / fork）
        if len < 24 {
            return None;
        }
        let returned_common = read_u32(buf, base + 4);
        let returned_dir = read_u32(buf, base + 12);
        let returned_file = read_u32(buf, base + 16);

        // u32 长度(4) + attribute_set_t(5×u32=20) → 数据从 base+24 开始
        let mut cur = Cursor::new(buf, base + 24, len);

        // common：按位序 0x1 → 0x2 → 0x8 → 0x40000 → 0x20000000
        if returned_common & ATTR_CMN_NAME != 0 {
            cur.skip(8)?; // attrreference_t: i32 offset + u32 length
        }
        if returned_common & ATTR_CMN_DEVID != 0 {
            cur.skip(4)?;
        }
        let mut objtype = 0u32;
        if returned_common & ATTR_CMN_OBJTYPE != 0 {
            objtype = cur.u32()?;
        }
        let mut flags = 0u32;
        if returned_common & ATTR_CMN_FLAGS != 0 {
            flags = cur.u32()?;
        }
        if returned_common & ATTR_CMN_ERROR != 0 {
            cur.skip(4)?;
        }

        // dirattr
        if returned_dir & ATTR_DIR_MOUNTSTATUS != 0 {
            cur.skip(4)?;
        }

        // fileattr：LINKCOUNT(0x1) → ALLOCSIZE(0x4) → DATALENGTH(0x200)
        let mut linkcount = 0u32;
        if returned_file & ATTR_FILE_LINKCOUNT != 0 {
            linkcount = cur.u32()?;
        }
        let mut alloc = -1i64;
        if returned_file & ATTR_FILE_ALLOCSIZE != 0 {
            alloc = cur.i64()?;
        }
        let mut logical = -1i64;
        if returned_file & ATTR_FILE_DATALENGTH != 0 {
            logical = cur.i64()?;
        }

        Some((objtype, alloc, logical, linkcount, flags))
    }

    fn scan(path: &Path, variant: Variant) -> std::io::Result<Totals> {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut totals = Totals::default();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut al = variant.attrlist();
            let n = unsafe {
                libc::getattrlistbulk(
                    fd,
                    (&mut al as *mut AttrList).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(err);
            }
            if n == 0 {
                break;
            }
            let mut off = 0usize;
            for _ in 0..n {
                let rec_len = read_u32(&buf, off) as usize;
                if rec_len == 0 || off + rec_len > buf.len() {
                    break;
                }
                totals.entries += 1;
                if std::env::var("SPIKE_DEBUG").is_ok() && totals.entries <= 3 {
                    let n = rec_len.min(96);
                    eprintln!("[debug] len={rec_len} hex={:02x?}", &buf[off..off + n]);
                }
                if let Some((objtype, alloc, logical, linkcount, flags)) =
                    parse_record(&buf, off, rec_len, variant)
                {
                    if objtype == VREG {
                        totals.files += 1;
                        if alloc > 0 {
                            totals.bytes_alloc += alloc as u64;
                        }
                        if logical > 0 {
                            totals.bytes_len += logical as u64;
                        }
                        if linkcount > 1 {
                            totals.linked += 1;
                        }
                        if flags & SF_DATALESS != 0 {
                            totals.dataless += 1;
                        }
                    }
                }
                off += rec_len;
            }
        }
        unsafe { libc::close(fd) };
        Ok(totals)
    }

    pub fn run() {
        let root = std::env::args()
            .nth(1)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/Applications"));
        println!("目录: {}", root.display());

        // 交叉验证：对同一批文件用 stat 累加，作为 bulk 的数字基准。
        let (stat_files, stat_alloc) = stat_reference(&root);
        println!("[基准 stat] 文件数 {stat_files}，分配字节 {stat_alloc}");
        println!();

        let mut verdict_fork_errno = 0;
        for variant in [Variant::FileAttr, Variant::ForkAttr, Variant::Full] {
            match scan(&root, variant) {
                Ok(t) => {
                    let delta = if stat_alloc == 0 {
                        0.0
                    } else {
                        (t.bytes_alloc as f64 - stat_alloc as f64) / stat_alloc as f64 * 100.0
                    };
                    println!("{}", variant.name());
                    println!(
                        "  OK  条目 {} / 常规文件 {} / 分配 {} / 逻辑 {} / 硬链接 {} / dataless {}  (与 stat 偏差 {:+.2}%)",
                        t.entries, t.files, t.bytes_alloc, t.bytes_len, t.linked, t.dataless, delta
                    );
                }
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(0);
                    if matches!(variant, Variant::ForkAttr) {
                        verdict_fork_errno = errno;
                    }
                    println!("{}", variant.name());
                    println!("  FAIL errno={errno} ({e})");
                }
            }
            println!();
        }

        println!("结论提示：");
        println!("  A 成功且分配字节与 stat 接近 → 现有注释里的 ERANGE 是属性组用错，T-023 可做，每文件 stat 可去掉");
        println!(
            "  A 失败 errno={verdict_fork_errno} → 内核确实不支持，保留 per-file stat，T-023 关闭"
        );
    }

    /// 用 `read_dir` + `metadata` 算一遍分配字节，作为对照基准（不递归，只算直接文件）。
    fn stat_reference(root: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let mut files = 0u64;
        let mut bytes = 0u64;
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        files += 1;
                        bytes += meta.blocks() * 512;
                    }
                }
            }
        }
        (files, bytes)
    }
}
