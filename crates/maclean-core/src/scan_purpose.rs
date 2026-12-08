//! T-044：计量口径的类型化（`ScanPurpose`）。
//!
//! 同一张图里出现「这个目录 12 GB / 另一个页面 11.4 GB」是典型的静默不一致：
//! 清理页按**物理占用**（`st_blocks×512`，稀疏文件/APFS 克隆不虚高），
//! 重复文件页按**逻辑长度**（`st_len`，因为"删掉这份能省多少"取决于文件内容
//! 大小，用户理解的是"这个文件多大"），大文件页又回到物理占用。
//!
//! 三个口径都合理，问题在于**靠 call site 各自记得**。这里把口径收敛成一个
//! 枚举：调用方必须显式说"我在为什么目的量大小"，再由本模块决定用哪个字段。
//! 新增用途时编译器会强制补一条映射，不会悄悄套用别的页面的口径。

/// 扫描目的 —— 决定同一个文件该报哪个数字
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanPurpose {
    /// 清理：量"删掉能腾出多少磁盘" → 物理占用
    Cleanup,
    /// 重复文件：量"这个文件内容多大" → 逻辑长度
    Duplicate,
    /// 大文件：量"它实际占了多少磁盘" → 物理占用
    LargeFiles,
}

/// 大小的语义
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeUnit {
    /// 物理占用（`st_blocks×512` / Windows 分配大小）
    Allocated,
    /// 逻辑长度（`st_len`）
    Logical,
}

impl ScanPurpose {
    /// 该用途应当使用哪个口径
    pub fn unit(self) -> SizeUnit {
        match self {
            ScanPurpose::Cleanup | ScanPurpose::LargeFiles => SizeUnit::Allocated,
            ScanPurpose::Duplicate => SizeUnit::Logical,
        }
    }

    /// 给 UI 解释用的文案（"为什么这两个数字不一样"）
    pub fn explain(self) -> &'static str {
        match self {
            ScanPurpose::Cleanup => "清理量按磁盘实际占用（物理块）计算，稀疏文件不会虚高",
            ScanPurpose::Duplicate => "重复文件按文件内容长度计算，便于判断删掉能省多少内容",
            ScanPurpose::LargeFiles => {
                "大文件按磁盘实际占用（物理块）计算，与 Finder 的“大小”可能不同"
            }
        }
    }
}

/// 从两个已算好的值里挑一个（纯函数，测试主入口）
pub fn pick(purpose: ScanPurpose, allocated: u64, logical: u64) -> u64 {
    match purpose.unit() {
        SizeUnit::Allocated => allocated,
        SizeUnit::Logical => logical,
    }
}

/// 按用途从文件元数据取值
pub fn file_size(purpose: ScanPurpose, md: &std::fs::Metadata) -> u64 {
    match purpose.unit() {
        SizeUnit::Allocated => allocated_size(md),
        SizeUnit::Logical => md.len(),
    }
}

/// 物理占用：unix 用 `st_blocks×512`，其它平台退回逻辑长度
pub fn allocated_size(md: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        md.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        md.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purpose_maps_to_expected_unit() {
        assert_eq!(ScanPurpose::Cleanup.unit(), SizeUnit::Allocated);
        assert_eq!(ScanPurpose::LargeFiles.unit(), SizeUnit::Allocated);
        assert_eq!(ScanPurpose::Duplicate.unit(), SizeUnit::Logical);
    }

    /// 同一组数字在三个页面里"选哪个"必须有明确答案，且解释不为空
    #[test]
    fn pick_differs_by_purpose_and_every_purpose_explains_itself() {
        let allocated = 104_857_600; // 100 MB 物理
        let logical = 1_073_741_824; // 1 GB 逻辑
        assert_eq!(pick(ScanPurpose::Cleanup, allocated, logical), allocated);
        assert_eq!(pick(ScanPurpose::LargeFiles, allocated, logical), allocated);
        assert_eq!(pick(ScanPurpose::Duplicate, allocated, logical), logical);
        for p in [
            ScanPurpose::Cleanup,
            ScanPurpose::Duplicate,
            ScanPurpose::LargeFiles,
        ] {
            assert!(!p.explain().is_empty());
        }
    }

    /// 稀疏文件：逻辑 64 MB，物理占用远小于它
    #[test]
    fn sparse_file_allocated_is_smaller_than_logical() {
        let tmp = std::env::temp_dir().join(format!("maclean_sparse_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("sparse.bin");
        let file = std::fs::File::create(&f).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        drop(file);

        let md = std::fs::metadata(&f).unwrap();
        let allocated = file_size(ScanPurpose::Cleanup, &md);
        let logical = file_size(ScanPurpose::Duplicate, &md);
        assert_eq!(logical, 64 * 1024 * 1024);
        #[cfg(not(unix))]
        let _ = allocated;
        #[cfg(unix)]
        assert!(
            allocated < logical,
            "稀疏文件物理占用应小于逻辑长度（{} vs {}）",
            allocated,
            logical
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
