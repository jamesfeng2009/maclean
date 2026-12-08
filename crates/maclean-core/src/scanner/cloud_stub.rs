//! 云端占位文件识别（T-021）。
//!
//! iCloud Drive 的「仅在线」文件、OneDrive 的「按需文件」、坚果云/百度网盘的
//! 同步占位，在磁盘上只是**一个几乎不占空间的壳**：内容在云上，本地读一次就会
//! 触发下载（`RECALL_ON_DATA_ACCESS`）。
//!
//! 对本工具来说这是两件必须做对的事：
//!
//! 1. **体积口径**：占位文件不能算作"本地占用"。它本地只有几 KB 元数据，
//!    算进去会让「可清理空间」虚高，用户按这个数字删完发现没腾出空间。
//! 2. **绝不 open**：重复文件扫描、哈希、预览都要读内容。对占位文件读一次
//!    就是一次网络下载（可能几百 MB，还会计入流量），因此必须在**进候选之前**
//!    就按属性/命名拦掉，而不是"打开后才发现是占位"。
//!
//! 判据（两端都实测过，见 `docs/platform/MACOS_WINDOWS_REVIEW-2026-12-08.md`）：
//!
//! | 平台 | 判据 |
//! | --- | --- |
//! | macOS | `st_flags & SF_DATALESS (0x4000_0000)`；iCloud 占位命名 `.<name>.icloud` |
//! | Windows | `FILE_ATTRIBUTE_OFFLINE (0x1000)`、`RECALL_ON_DATA_ACCESS (0x400000)`、`RECALL_ON_OPEN (0x40000)` |
//!
//! 注意：真实 dataless 文件**无法在测试里伪造**（内核只对真正的云占位打这一位，
//! W0 已确认 `fixtures::placeholder()` 只能返回 `FixtureSkip`）。所以这里的测试
//! 全部落在纯函数上：位判定、命名判定、以及"扫描器不许 open"的接线断言。

/// 占位文件的种类。UI 上要区分「云端未下载」与"普通文件"，所以种类必须带出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudStubKind {
    /// macOS `SF_DATALESS`：iCloud 的"仅在线"文件。
    MacDataless,
    /// Windows `FILE_ATTRIBUTE_OFFLINE`：被分层存储（HFS/OneDrive）驱逐到云。
    WindowsOffline,
    /// Windows `RECALL_ON_DATA_ACCESS`：按需文件，打开时触发下载。
    WindowsRecallOnDataAccess,
    /// Windows `RECALL_ON_OPEN`。
    WindowsRecallOnOpen,
    /// 命名判据：iCloud 的 `.<name>.icloud` 占位壳。
    ICloudPlaceholder,
}

impl CloudStubKind {
    /// 面向用户的文案 key（i18n）。两端共用一句「云端未下载」，避免用户误删。
    pub fn label_key(self) -> &'static str {
        "scanner_cloud_stub_not_downloaded"
    }

    /// 这类占位是否会在读取时触发网络下载 —— 决定扫描器要不要跳过 open。
    pub fn recall_on_read(self) -> bool {
        match self {
            CloudStubKind::MacDataless
            | CloudStubKind::WindowsRecallOnDataAccess
            | CloudStubKind::WindowsRecallOnOpen => true,
            // 纯 offline 位与 iCloud 命名壳：本地内容为 0，同样不读。
            CloudStubKind::WindowsOffline | CloudStubKind::ICloudPlaceholder => true,
        }
    }
}

/// macOS `st_flags` 里的 dataless 位。
pub const SF_DATALESS: u32 = 0x4000_0000;

/// Windows 文件属性位。
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// 只按命名判定：iCloud 占位把原名藏进 `.<name>.icloud`。
///
/// 这条判据在**没有属性**的场景（跨平台读到 iCloud 目录、备份盘拷贝）仍然有效。
pub fn from_name(file_name: &str) -> Option<CloudStubKind> {
    if file_name.len() > ".icloud".len()
        && file_name.starts_with('.')
        && file_name.ends_with(".icloud")
    {
        return Some(CloudStubKind::ICloudPlaceholder);
    }
    None
}

/// 只按 macOS `st_flags` 判定。
pub fn from_mac_flags(st_flags: u32) -> Option<CloudStubKind> {
    if st_flags & SF_DATALESS != 0 {
        return Some(CloudStubKind::MacDataless);
    }
    None
}

/// 只按 Windows 文件属性判定（位序：recall 比 offline 更具体，优先报告）。
pub fn from_windows_attributes(attrs: u32) -> Option<CloudStubKind> {
    if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0 {
        return Some(CloudStubKind::WindowsRecallOnDataAccess);
    }
    if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
        return Some(CloudStubKind::WindowsRecallOnOpen);
    }
    if attrs & FILE_ATTRIBUTE_OFFLINE != 0 {
        return Some(CloudStubKind::WindowsOffline);
    }
    None
}

/// 综合判定：命名 + 当前平台的属性位。
///
/// 属性优先于命名（属性是内核给的权威信号），命名作为跨平台兜底。
pub fn classify(
    file_name: &str,
    mac_flags: Option<u32>,
    win_attrs: Option<u32>,
) -> Option<CloudStubKind> {
    if let Some(kind) = mac_flags.and_then(from_mac_flags) {
        return Some(kind);
    }
    if let Some(kind) = win_attrs.and_then(from_windows_attributes) {
        return Some(kind);
    }
    from_name(file_name)
}

/// 就地从 `Metadata` 判定（生产路径入口，无额外系统调用）。
pub fn is_cloud_stub_metadata(path: &std::path::Path, meta: &std::fs::Metadata) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        classify(name, Some(meta.st_flags()), None).is_some()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        classify(name, None, Some(meta.file_attributes())).is_some()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = meta;
        classify(name, None, None).is_some()
    }
}

/// 就地从"路径 + 文件名"判定：给只拿到名字的调用方（如重复文件候选）用。
pub fn is_cloud_stub_name(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| from_name(n).is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_dataless_flag_is_recognized() {
        assert_eq!(
            from_mac_flags(SF_DATALESS),
            Some(CloudStubKind::MacDataless)
        );
        // 与其它 st_flags 位共存时仍要识别（uchg=0x2、hidden=0x8000）。
        assert_eq!(
            from_mac_flags(SF_DATALESS | 0x2 | 0x8000),
            Some(CloudStubKind::MacDataless)
        );
        // 普通文件不能误判。
        assert_eq!(from_mac_flags(0), None);
        assert_eq!(from_mac_flags(0x2), None);
    }

    #[test]
    fn windows_recall_and_offline_are_recognized() {
        assert_eq!(
            from_windows_attributes(FILE_ATTRIBUTE_OFFLINE),
            Some(CloudStubKind::WindowsOffline)
        );
        assert_eq!(
            from_windows_attributes(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS),
            Some(CloudStubKind::WindowsRecallOnDataAccess)
        );
        assert_eq!(
            from_windows_attributes(FILE_ATTRIBUTE_RECALL_ON_OPEN),
            Some(CloudStubKind::WindowsRecallOnOpen)
        );
        // recall 比 offline 更具体：两个位都有时报告 recall。
        assert_eq!(
            from_windows_attributes(FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS),
            Some(CloudStubKind::WindowsRecallOnDataAccess)
        );
        // 仅 ARCHIVE(0x20) / DIRECTORY(0x10) 之类不能误判。
        assert_eq!(from_windows_attributes(0x20), None);
        assert_eq!(from_windows_attributes(0x10), None);
    }

    #[test]
    fn icloud_placeholder_name_is_recognized() {
        assert_eq!(
            from_name(".report.pdf.icloud"),
            Some(CloudStubKind::ICloudPlaceholder)
        );
        // 只有壳、没有原名的不算；正常文件名（含 icloud 字样）不算。
        assert_eq!(from_name(".icloud"), None);
        assert_eq!(from_name("icloud"), None);
        assert_eq!(from_name("my.icloud.txt"), None);
        assert_eq!(from_name("report.pdf.icloud"), None);
        assert_eq!(from_name("普通文件.txt"), None);
    }

    #[test]
    fn classify_prefers_attributes_over_name() {
        // 属性优先：命名像占位但属性说 dataless 时，报属性那一种。
        assert_eq!(
            classify(".a.icloud", Some(SF_DATALESS), None),
            Some(CloudStubKind::MacDataless)
        );
        // 无属性时落到命名。
        assert_eq!(
            classify(".a.icloud", Some(0), Some(0)),
            Some(CloudStubKind::ICloudPlaceholder)
        );
        assert_eq!(classify("plain.bin", Some(0), Some(0)), None);
    }

    #[test]
    fn every_kind_must_not_be_opened_and_has_ui_label() {
        for kind in [
            CloudStubKind::MacDataless,
            CloudStubKind::WindowsOffline,
            CloudStubKind::WindowsRecallOnDataAccess,
            CloudStubKind::WindowsRecallOnOpen,
            CloudStubKind::ICloudPlaceholder,
        ] {
            assert!(
                kind.recall_on_read(),
                "{kind:?} 读内容就会触发下载，扫描器必须跳过 open"
            );
            assert_eq!(kind.label_key(), "scanner_cloud_stub_not_downloaded");
        }
    }
}
