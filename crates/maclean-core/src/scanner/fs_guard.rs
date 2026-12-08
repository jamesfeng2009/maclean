//! 文件系统遍历护栏。
//!
//! 目标：在「下钻进入某个目录」**之前**就识别并跳过会让 `readdir`/`stat`
//! 长期阻塞在内核、或属于越权访问的路径 —— 而不是等它卡死、再靠超时硬等。
//!
//! 两类目标：
//!
//! 1. **网络 / FUSE / 虚拟化共享文件系统**（NFS、SMB、WebDAV、SSHFS、
//!    macFUSE、virtiofs、vmhgfs、vboxsf …）。它们的挂载点是真实目录而不是
//!    符号链接，所以 `WalkDir::follow_links(false)` 根本挡不住；一旦走进，
//!    枚举和 `stat` 全部走网络，对端休眠 / 掉线时调用会在内核里无限期挂起。
//!    典型：OrbStack 以 NFS 把 `~/OrbStack` 挂进主目录。
//!
//! 2. **macOS TCC 沙盒容器**（`~/Library/Containers/<app>`、
//!    `~/Library/Group Containers/...`）。未获授权访问其它 App 的容器时，
//!    `readdir` 会被 TCC 拖到逐项超时；这类数据本就应在对应 App 内清理，
//!    maclean 默认不深入。
//!
//! 远程挂载点通过**一次性读取内核挂载表**（`getmntinfo(MNT_NOWAIT)`）得到，
//! 纯本地查询、不会触碰网络对端；之后只做路径前缀（组件级）匹配，从而做到
//! 「快跳、不硬等」。
//!
//! Windows 侧（T-024）没有挂载表可读，改用两条判据：
//!
//! 1. **UNC 路径**（`\\server\share\...`、`\\?\UNC\...`）：路径本身就是
//!    网络地址，纯字符串判定，可跨平台单测；
//! 2. **映射盘符**（`Z:` → 网络盘）：`GetDriveTypeW` 返回 `DRIVE_REMOTE(4)`
//!    即为网络盘。按盘符结果缓存，避免每个目录一次 syscall。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// 视为「网络 / FUSE / 虚拟化共享」的文件系统类型名（macOS `f_fstypename`）。
///
/// 本地外置盘（apfs / hfs / exfat / fat32 等）不在此列，仍正常扫描；
/// 通过 macFUSE 挂载的 NTFS/网盘（osxfuse / macfuse）会落入 FUSE 分支被跳过。
#[cfg_attr(target_os = "windows", allow(dead_code))]
const REMOTE_OR_FUSE_TYPES: &[&str] = &[
    // 网络文件系统
    "nfs",
    "smbfs",
    "cifs",
    "webdav",
    "afpfs",
    "ftp",
    "ftpfs",
    "sshfs",
    "ceph",
    "cephfs",
    "9p",
    "9pfs",
    "virtiofs",
    "acfs",
    // FUSE / 用户态文件系统（网盘、容器挂载、NTFS-3G 等都可能无限期阻塞）
    "osxfuse",
    "macfuse",
    "fuse",
    "fusefs",
    "fuse_tx",
    "gvisor-fuse",
    // 虚拟机共享文件夹（宿主机<->客机桥接，行为等同网络盘）
    "vmhgfs",
    "vboxsf",
    "prl_fs",
    "prl_fsf",
    "drvfs",
];

/// 挂载表缓存有效期：短 TTL，既能避免每个目录都查一次 syscall，又能在
/// 扫描中途新插入 U 盘 / 网络卷后较快感知。
const MOUNT_CACHE_TTL: Duration = Duration::from_secs(10);

static MOUNT_CACHE: OnceLock<Mutex<(Instant, Vec<PathBuf>)>> = OnceLock::new();

#[cfg(target_os = "macos")]
mod imp {
    use super::REMOTE_OR_FUSE_TYPES;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    /// 把 `statfs` 里的 `[c_char; N]` C 字符串字段转成小写 `String`。
    fn c_char_array_to_string(buf: &[i8]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).to_ascii_lowercase()
    }

    fn c_char_array_to_osstring(buf: &[i8]) -> OsString {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        OsString::from_vec(bytes)
    }

    /// 读取内核挂载表，返回所有「网络 / FUSE / 虚拟化共享」挂载点。
    ///
    /// 用 `MNT_NOWAIT(=2)`：立即返回当前已知挂载信息，不等待对在途 IO 的
    /// 文件系统做完整统计（`MNT_WAIT` 在 NFS 掉线时自身就可能阻塞）。
    pub(super) fn remote_mount_points() -> Vec<PathBuf> {
        let mut mntbuf: *mut libc::statfs = std::ptr::null_mut();
        // MNT_WAIT=1, MNT_NOWAIT=2（见 macOS <sys/mount.h>）。
        let count = unsafe { libc::getmntinfo(&mut mntbuf, 2) };
        if count <= 0 || mntbuf.is_null() {
            return Vec::new();
        }
        let entries = unsafe { std::slice::from_raw_parts(mntbuf, count as usize) };
        entries
            .iter()
            .filter_map(|s| {
                let fstype = c_char_array_to_string(&s.f_fstypename);
                if REMOTE_OR_FUSE_TYPES.contains(&fstype.as_str()) {
                    Some(PathBuf::from(c_char_array_to_osstring(&s.f_mntonname)))
                } else {
                    None
                }
            })
            .collect()
    }
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    /// Windows 没有挂载表可枚举（UNC / 盘符判定在 `fs_guard::is_remote_path`
    /// 里分别处理），因此这里返回空表。
    pub(super) fn remote_mount_points() -> Vec<PathBuf> {
        Vec::new()
    }

    #[link(name = "kernel32")]
    extern "system" {
        /// `GetDriveTypeW(lpRootPathName)`；返回 0=未知 1=无效 2=可移动
        /// 3=固定 4=网络 5=光驱 6=内存盘。
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }

    /// `DRIVE_REMOTE`（网络盘）。
    const DRIVE_REMOTE: u32 = 4;

    /// 按盘符缓存结果：挂载状态在同一秒内不会变，而每个目录都问一次
    /// `GetDriveTypeW` 是纯浪费（架构评审里这类"每目录一次 syscall"正是要消掉的）。
    pub(super) fn drive_is_remote(drive: char) -> bool {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use std::sync::OnceLock;

        static CACHE: OnceLock<Mutex<HashMap<char, bool>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let key = drive.to_ascii_uppercase();

        if let Ok(guard) = cache.lock() {
            if let Some(v) = guard.get(&key) {
                return *v;
            }
        }

        // `Z:\` 形式（必须带反斜杠，否则 API 返回 DRIVE_NO_ROOT_DIR）。
        let root: Vec<u16> = [key, ':', '\\', '\0'].iter().map(|c| *c as u16).collect();
        let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
        let remote = kind == DRIVE_REMOTE;

        if let Ok(mut guard) = cache.lock() {
            guard.insert(key, remote);
        }
        remote
    }
}

#[cfg(all(not(target_os = "macos"), not(windows)))]
mod imp {
    use std::path::PathBuf;

    /// 其它平台暂不内置挂载表识别：本地外置盘照常扫描，极端慢路径由
    /// 有界 IO 池 + 扫描器级硬超时兜底，不会永久挂起。
    pub(super) fn remote_mount_points() -> Vec<PathBuf> {
        Vec::new()
    }
}

/// 取（带 TTL 缓存的）远程/FUSE 挂载点列表。
fn remote_mount_points_cached() -> Vec<PathBuf> {
    let slot =
        MOUNT_CACHE.get_or_init(|| Mutex::new((Instant::now() - MOUNT_CACHE_TTL, Vec::new())));
    let mut guard = match slot.lock() {
        Ok(g) => g,
        // 中毒只说明上次持锁线程 panic，直接重建即可。
        Err(p) => p.into_inner(),
    };
    let (ref mut at, ref mut mounts) = *guard;
    if at.elapsed() >= MOUNT_CACHE_TTL {
        *mounts = imp::remote_mount_points();
        *at = Instant::now();
    }
    mounts.clone()
}

/// 把路径前端当作「Windows 路径字符串」提取盘符（`Z:`）或 UNC 前缀。
///
/// 纯字符串判定，因此在 macOS / Linux 上也能对 Windows 路径做单测 ——
/// 这台机器上没有 SMB 映射盘可挂，纯函数是唯一能真实断言的部分。
fn nt_drive_of(path: &str) -> Option<char> {
    let bytes: Vec<char> = path.chars().take(8).collect();
    // `Z:` / `Z:\` / `Z:foo`
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == ':' {
        return Some(bytes[0].to_ascii_uppercase());
    }
    None
}

/// 该路径是否为 Windows UNC 形式（`\\server\share`、`\\?\UNC\server\share`）。
///
/// 反斜杠与正斜杠都接受：Rust 的 `Path` 在 macOS 上不会把 `\\` 当分隔符，
/// 用户也可能从日志里粘贴正斜杠写法。
pub fn is_unc_path_str(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("\\\\?\\unc\\") || lower.starts_with("//?/unc/") {
        return true;
    }
    let norm = lower.replace('/', "\\");
    norm.starts_with("\\\\") && !norm.starts_with("\\\\?\\") && !norm.starts_with("\\\\.\\")
}

/// 组件级前缀匹配：`path` 是否等于或位于某个挂载点之内。
///
/// 用 [`Path::starts_with`]（按 path component 比较），因此 `/Orb` 不会
/// 误匹配 `/OrbStack`，也无需自己拼尾部斜杠。
fn is_within_any(path: &Path, mounts: &[PathBuf]) -> bool {
    mounts
        .iter()
        .any(|m| path == m.as_path() || path.starts_with(m))
}

/// `path` 是否位于网络 / FUSE / 虚拟化共享挂载点之内（含挂载点本身）。
pub fn is_remote_path(path: &Path) -> bool {
    // T-024：UNC 路径本身就是网络地址（Windows 上也是最容易被误遍历的一类：
    // 断网时 `read_dir` 会挂几十秒到几分钟，远超任何看门狗预算）。
    let as_str = path.to_string_lossy();
    if is_unc_path_str(&as_str) {
        return true;
    }
    // T-024：Windows 映射盘符（`Z:` → `\\server\share`）。
    if let Some(drive) = nt_drive_of(&as_str) {
        if drive_is_remote(drive) {
            return true;
        }
    }
    let mounts = remote_mount_points_cached();
    is_within_any(path, &mounts)
}

/// 盘符是否指向网络盘（`GetDriveTypeW == DRIVE_REMOTE(4)`）。
///
/// 非 Windows 平台恒 `false`：盘符语义只存在于 Windows。
#[cfg(windows)]
fn drive_is_remote(drive: char) -> bool {
    imp::drive_is_remote(drive)
}

#[cfg(not(windows))]
fn drive_is_remote(_drive: char) -> bool {
    false
}

/// 判断相对主目录的路径是否落在 TCC 沙盒容器整棵子树内（纯路径规则，可跨平台单测）。
///
/// 命中：
/// - `~/Library/Containers/**`（含容器根，未授权访问其它 App 容器会被 TCC 拖死）
/// - `~/Library/Group Containers/**`（含组容器根）
fn is_tcc_container_relative(rel_components: &[String]) -> bool {
    if rel_components.len() < 2 {
        return false;
    }
    rel_components[0] == "Library"
        && (rel_components[1] == "Containers" || rel_components[1] == "Group Containers")
}

/// `path` 是否为 macOS TCC 沙盒容器（或其内部任意路径），不应被 maclean 深入遍历。
pub fn is_tcc_sandbox_container(path: &Path) -> bool {
    is_tcc_sandbox_container_under(path, &super::home_dir())
}

/// 同上，但主目录由调用方指定（T-020：扫描器要能在测试里注入一个假 home）。
pub fn is_tcc_sandbox_container_under(path: &Path, home: &Path) -> bool {
    let rel = match path.strip_prefix(home) {
        Ok(r) => r,
        Err(_) => return false,
    };
    let comps: Vec<String> = rel
        .iter()
        .filter_map(|c| c.to_str())
        .map(|s| s.to_string())
        .collect();
    is_tcc_container_relative(&comps)
}

/// 是否应在遍历时**跳过下钻**该目录：远程/FUSE 挂载点，或 TCC 沙盒容器。
///
/// 这是所有递归遍历（dir_size 分层 BFS、各 WalkDir）统一调用的快跳入口。
pub fn should_skip_traversal(path: &Path) -> bool {
    is_remote_path(path) || is_tcc_sandbox_container(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comps(s: &str) -> Vec<String> {
        Path::new(s)
            .iter()
            .filter_map(|c| c.to_str())
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn tcc_container_roots_and_subtrees_are_protected() {
        assert!(is_tcc_container_relative(&comps("Library/Containers")));
        assert!(is_tcc_container_relative(&comps(
            "Library/Containers/com.tencent.xinWeChat"
        )));
        assert!(is_tcc_container_relative(&comps(
            "Library/Containers/com.tencent.xinWeChat/Data/Library/Caches"
        )));
        assert!(is_tcc_container_relative(&comps(
            "Library/Group Containers/59GAB.com.tencent.xinWeChat"
        )));
        assert!(is_tcc_container_relative(&comps(
            "Library/Group Containers/group.com.apple.notes/Library/Caches"
        )));
    }

    #[test]
    fn normal_library_dirs_are_not_tcc_containers() {
        assert!(!is_tcc_container_relative(&comps("Library")));
        assert!(!is_tcc_container_relative(&comps("Library/Caches")));
        assert!(!is_tcc_container_relative(&comps(
            "Library/Application Support/JetBrains"
        )));
        assert!(!is_tcc_container_relative(&comps("Library/Logs/JetBrains")));
    }

    #[test]
    fn mount_prefix_matches_by_component_not_string_prefix() {
        let mounts = vec![PathBuf::from("/Users/u/OrbStack")];
        assert!(is_within_any(Path::new("/Users/u/OrbStack"), &mounts));
        assert!(is_within_any(
            Path::new("/Users/u/OrbStack/data/img.qcow2"),
            &mounts
        ));
        // 字符串前缀相同但不是同一组件，不得误判
        assert!(!is_within_any(Path::new("/Users/u/OrbStackExtra"), &mounts));
        assert!(!is_within_any(Path::new("/Users/u/Projects"), &mounts));
    }

    /// T-024：UNC 路径判定（纯字符串，macOS 上也能真实断言）。
    #[test]
    fn unc_paths_are_remote() {
        // 标准 UNC：\\server\share\dir（源码里写成 4 个反斜杠）
        assert!(is_unc_path_str(r"\\fileserver\team\report.docx"));
        assert!(is_unc_path_str("//fileserver/team/report.docx"));
        assert!(is_unc_path_str(r"\\?\UNC\fileserver\team"));
        assert!(is_unc_path_str("//?/UNC/fileserver/team"));
        // 本地盘 / 设备命名空间 / 普通路径不能误判
        assert!(!is_unc_path_str(r"C:\Users\fengyu"));
        assert!(!is_unc_path_str(r"D:"));
        assert!(!is_unc_path_str(r"\\?\C:\Users\fengyu"));
        assert!(!is_unc_path_str(r"\\.\pipe\maclean"));
        assert!(!is_unc_path_str("/Users/fengyu"));
    }

    /// T-024：盘符提取只认 `X:` 形式。
    #[test]
    fn nt_drive_extraction() {
        assert_eq!(nt_drive_of(r"Z:\share\a"), Some('Z'));
        assert_eq!(nt_drive_of("e:/data"), Some('E'));
        assert_eq!(nt_drive_of("C:"), Some('C'));
        assert_eq!(nt_drive_of("/Users/fengyu"), None);
        assert_eq!(nt_drive_of(r"\\server\share"), None);
        assert_eq!(nt_drive_of(""), None);
    }

    /// T-024：`is_remote_path` 对 UNC 必须立刻为真（不依赖挂载表，也不等超时）。
    #[test]
    fn is_remote_path_short_circuits_on_unc() {
        assert!(is_remote_path(Path::new(r"\\nas\photos\2026")));
        // 普通本地路径不能因为"看起来奇怪"被判成远程。
        assert!(!is_remote_path(Path::new("/tmp")));
    }

    /// T-020：TCC 判定支持注入 home（扫描器要在假 home 里跑测试）。
    #[test]
    fn tcc_detection_accepts_injected_home() {
        let home = Path::new("/fake/home");
        assert!(is_tcc_sandbox_container_under(
            Path::new("/fake/home/Library/Containers/com.x/Data"),
            home
        ));
        assert!(is_tcc_sandbox_container_under(
            Path::new("/fake/home/Library/Group Containers/g/Data"),
            home
        ));
        assert!(!is_tcc_sandbox_container_under(
            Path::new("/fake/home/Library/Caches"),
            home
        ));
        // 不在该 home 下的路径一律不算（避免拿当前用户 home 误判）
        assert!(!is_tcc_sandbox_container_under(
            Path::new("/other/home/Library/Containers/com.x"),
            home
        ));
    }

    #[test]
    fn multiple_remote_mounts_are_detected() {
        let mounts = vec![
            PathBuf::from("/Users/u/OrbStack"),
            PathBuf::from("/Volumes/team-smb"),
        ];
        assert!(is_within_any(Path::new("/Volumes/team-smb/a"), &mounts));
        assert!(!is_within_any(Path::new("/Volumes/local-usb"), &mounts));
    }
}
