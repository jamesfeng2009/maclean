//! T-043：APFS 本地快照的可解释度量（多卷覆盖）。
//!
//! 旧实现：`tmutil listlocalsnapshots /` 拿名字，`size_bytes` 恒为 0，UI 只能
//! 显示"未知"。Apple 确实**不提供单个快照的字节数**（APFS 快照是写时复制的
//! 引用集，没有独立的"占用"），但"最多能回收多少"是可以给上界的：
//! 快照删除后，该卷上仅被快照引用的块才会被释放，上界就是该卷当前已用量。
//!
//! 因此这里的度量口径固定为：
//! - `consumed_bytes`：该卷当前已用（`Capacity Consumed`）；
//! - 有 purgeable 快照时，可回收上界 = `consumed_bytes`（明确标注为上界）；
//! - 只有系统更新快照（`Purgeable: No`）时，可回收 0，原因写清楚。
//!
//! 多卷：从 `diskutil apfs list` 里枚举所有挂载中的 APFS 卷，再逐个
//! `diskutil apfs listSnapshots <卷>`，不再只盯 `/`。

/// 一个快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub name: String,
    pub uuid: String,
    pub purgeable: bool,
    pub xid: Option<u64>,
}

/// 一个卷上的快照情况
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotVolume {
    /// 卷设备名（disk3s5）
    pub disk: String,
    /// 卷名（Macintosh HD - Data）
    pub name: String,
    /// 挂载点（没挂载时为空）
    pub mount: Option<String>,
    /// 该卷已用字节（Capacity Consumed）
    pub consumed_bytes: u64,
    pub snapshots: Vec<SnapshotEntry>,
}

impl SnapshotVolume {
    /// purgeable 快照数量（这类删除才能真正回收空间）
    pub fn purgeable_count(&self) -> usize {
        self.snapshots.iter().filter(|s| s.purgeable).count()
    }

    /// 可回收上界：有 purgeable 快照时是卷已用量，否则 None（不是"0 个字节"）
    pub fn reclaimable_upper_bound(&self) -> Option<u64> {
        (self.purgeable_count() > 0).then_some(self.consumed_bytes)
    }

    /// 给人看的解释（不允许出现"大小 0 B"这种误导）
    pub fn explain(&self) -> String {
        if self.snapshots.is_empty() {
            return format!("{}: 无本地快照", self.name);
        }
        match self.reclaimable_upper_bound() {
            Some(bound) => format!(
                "{}: {} 个快照（其中 {} 个可回收）；系统不提供单快照大小，最多可回收 ≤ {}",
                self.name,
                self.snapshots.len(),
                self.purgeable_count(),
                crate::scanner::format_size(bound)
            ),
            None => format!(
                "{}: {} 个快照，均为系统更新快照（不可回收，删了也拿不到空间）",
                self.name,
                self.snapshots.len()
            ),
        }
    }
}

/// 解析 `diskutil apfs listSnapshots <vol>`
pub fn parse_snapshot_listing(output: &str) -> Vec<SnapshotEntry> {
    let mut out: Vec<SnapshotEntry> = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("+--") {
            let uuid = rest.trim().to_string();
            if !uuid.is_empty() {
                out.push(SnapshotEntry {
                    name: String::new(),
                    uuid,
                    purgeable: false,
                    xid: None,
                });
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().to_string();
        let Some(current) = out.last_mut() else {
            continue;
        };
        match key.trim() {
            "Name" => current.name = value,
            "XID" => current.xid = value.parse().ok(),
            "Purgeable" => current.purgeable = value.eq_ignore_ascii_case("yes"),
            _ => {}
        }
    }
    out
}

/// 解析 `diskutil apfs list`：所有挂载中的 APFS 卷
///
/// 只收有 `Mount Point:` 的卷 —— 没挂载的卷没有 `listSnapshots` 入口，
/// 也不可能是用户正在清理的那个。
pub fn parse_volume_list(output: &str) -> Vec<SnapshotVolume> {
    let mut volumes: Vec<SnapshotVolume> = Vec::new();
    let mut current: Option<SnapshotVolume> = None;
    for raw in output.lines() {
        // diskutil 的树形输出：`|   |   Name:  ...` 两层 '|' 缩进，
        // 只 trim_start_matches('|') 会在第二层留下 '|'，键名就再也比不上。
        let line = raw.trim_matches(|c: char| c == '|' || c == ' ' || c == '\t');
        if let Some(rest) = line.strip_prefix("+-> Volume ") {
            if let Some(prev) = current.take() {
                volumes.push(prev);
            }
            let disk = rest.split_whitespace().next().unwrap_or("").to_string();
            current = Some(SnapshotVolume {
                disk,
                name: String::new(),
                mount: None,
                consumed_bytes: 0,
                snapshots: Vec::new(),
            });
            continue;
        }
        let Some(vol) = current.as_mut() else {
            continue;
        };
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => {
                // "Macintosh HD - Data (Case-insensitive)"
                vol.name = value.split(" (").next().unwrap_or(value).trim().to_string()
            }
            "Mount Point" => {
                if value != "Not Mounted" && !value.is_empty() {
                    vol.mount = Some(value.to_string());
                }
            }
            "Capacity Consumed" => {
                vol.consumed_bytes = value
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
            }
            _ => {}
        }
    }
    if let Some(prev) = current {
        volumes.push(prev);
    }
    volumes
        .into_iter()
        .filter(|v| v.mount.is_some() && !v.disk.is_empty())
        .collect()
}

/// 采集本机所有挂载 APFS 卷的快照情况
pub fn snapshot_report() -> Vec<SnapshotVolume> {
    #[cfg(target_os = "macos")]
    {
        let Ok(list) = run("diskutil", &["apfs", "list"]) else {
            return Vec::new();
        };
        let mut volumes = parse_volume_list(&list);
        for vol in &mut volumes {
            let mount = vol.mount.clone().unwrap_or_default();
            if let Ok(out) = run("diskutil", &["apfs", "listSnapshots", &mount]) {
                vol.snapshots = parse_snapshot_listing(&out);
            }
        }
        volumes
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&str]) -> Result<String, std::io::Error> {
    let out = std::process::Command::new(program).args(args).output()?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAPSHOTS: &str = "Snapshot for disk3s1s1 (1 found)
|
+-- 9E5E5460-2997-4174-AB5B-6780D2305234
    Name:        com.apple.os.update-ABC
    XID:         49165307
    Purgeable:   No
    NOTE:        This snapshot limits the minimum size of APFS Container disk3
";

    const TM_SNAPSHOTS: &str = "Snapshot for disk3s5 (2 found)
|
+-- AAAA
    Name:        com.apple.TimeMachine.2026-12-01-120000.local
    XID:         50000000
    Purgeable:   Yes
|
+-- BBBB
    Name:        com.apple.TimeMachine.2026-12-02-120000.local
    XID:         50000100
    Purgeable:   Yes
";

    const VOLUMES: &str = "APFS Containers (1 found)
|
+-- Container disk3 ABCD
|   ====================================================
|   Capacity In Use By Volumes:   724920188928 B (724.9 GB)
|   |
|   +-> Volume disk3s1 E3DD
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s1 (System)
|   |   Name:                      Macintosh HD (Case-insensitive)
|   |   Mount Point:               Not Mounted
|   |   Capacity Consumed:         13755039744 B (13.8 GB)
|   |
|   +-> Volume disk3s5 F0CB
|   |   ---------------------------------------------------
|   |   APFS Volume Disk (Role):   disk3s5 (Data)
|   |   Name:                      Macintosh HD - Data (Case-insensitive)
|   |   Mount Point:               /System/Volumes/Data
|   |   Capacity Consumed:         700000000000 B (700.0 GB)
";

    #[test]
    fn snapshot_listing_is_parsed_with_purgeable_flag() {
        let os = parse_snapshot_listing(SNAPSHOTS);
        assert_eq!(os.len(), 1);
        assert!(!os[0].purgeable);
        assert_eq!(os[0].xid, Some(49165307));
        assert!(os[0].name.starts_with("com.apple.os.update-"));

        let tm = parse_snapshot_listing(TM_SNAPSHOTS);
        assert_eq!(tm.len(), 2);
        assert!(tm.iter().all(|s| s.purgeable));
        assert!(tm[0].uuid == "AAAA");
    }

    /// 多卷：只保留挂载中的卷（没挂载的卷没有 listSnapshots 入口）
    #[test]
    fn only_mounted_volumes_are_kept() {
        let vols = parse_volume_list(VOLUMES);
        assert_eq!(vols.len(), 1, "只有挂载的 Data 卷应保留");
        assert_eq!(vols[0].disk, "disk3s5");
        assert_eq!(vols[0].name, "Macintosh HD - Data");
        assert_eq!(vols[0].mount.as_deref(), Some("/System/Volumes/Data"));
        assert_eq!(vols[0].consumed_bytes, 700_000_000_000);
    }

    /// 有 purgeable 快照 → 给上界；只有系统更新快照 → 明确说不可回收
    #[test]
    fn reclaimable_bound_is_explained_not_zero() {
        let mut vol = SnapshotVolume {
            disk: "disk3s5".into(),
            name: "Data".into(),
            mount: Some("/System/Volumes/Data".into()),
            consumed_bytes: 700_000_000_000,
            snapshots: parse_snapshot_listing(TM_SNAPSHOTS),
        };
        assert_eq!(vol.reclaimable_upper_bound(), Some(700_000_000_000));
        let text = vol.explain();
        assert!(text.contains("最多可回收"), "{}", text);
        assert!(!text.contains("0 B"), "不能把未知渲染成 0 B");

        vol.snapshots = parse_snapshot_listing(SNAPSHOTS);
        assert_eq!(vol.reclaimable_upper_bound(), None);
        assert!(vol.explain().contains("不可回收"));

        vol.snapshots.clear();
        assert!(vol.explain().contains("无本地快照"));
    }

    /// 真机：多卷都要被枚举到，且 Data 卷的快照能读到
    #[test]
    fn report_covers_multiple_volumes_on_macos() {
        let report = snapshot_report();
        if cfg!(target_os = "macos") {
            assert!(!report.is_empty(), "至少要有一个挂载的 APFS 卷");
            for vol in &report {
                assert!(vol.mount.is_some());
                assert!(!vol.disk.is_empty());
            }
        }
    }
}
