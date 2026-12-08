//! 平台抽象层
//!
//! 提供跨平台基础函数，屏蔽 macOS / Windows 差异。
//! - 路径相关：home_dir / app_data_dir / expand_path
//! - 删除到废纸篓：move_to_trash
//! - check_deletable 的跨平台实现

use std::path::{Path, PathBuf};

// 提权状态检测（W-F4）。纯逻辑 + 一次 whoami 调用，不引 FFI 依赖，
// 因此**不作平台限定**：Windows 分支的解析必须在 macOS 上就能测。
pub mod elevation;
// 完全磁盘访问探测与引导（T-056）：纯逻辑，macOS 之外的平台返回 Unknown
pub mod fda;

// Windows 操作前备份模块（系统还原点 + 注册表备份 + 还原入口）
#[cfg(target_os = "windows")]
pub mod windows_backup;
// macOS 进程内「移入废纸篓」（NSFileManager / NSWorkspace），替代 osascript 代删
#[cfg(target_os = "macos")]
mod macos_trash;
// 系统还原点结果分类（T-035）。纯逻辑，不作平台限定 —— 四类文案要能在开发机测。
pub mod apfs_snapshot;
pub mod ns_apps;
pub mod restore_point;
// 注册表备份的可信性校验。刻意不作平台限定 —— 这是 `reg import` 前最后一道关，
// 必须在开发机上就能编译和测试，详见模块顶部注释。
// H-02：公开模块，让校验函数与清单解析成为真实公开 API（去掉 allow(dead_code) 后
// 也不会因"本机编译不到 windows_backup"而报 dead_code）。
pub mod reg_safety;

// 环境探测缝（T-003）：提权能力与运行中进程集合必须可注入，
// 否则"删运行中应用的数据目录要拦一下"只能靠真机手工验证。
pub mod probe;

pub use probe::{
    is_executable_running, privilege, running_processes, Privilege, PrivilegeProbe, ProcessProbe,
};

/// 获取当前用户 home 目录
///
/// macOS: $HOME
/// Windows: %USERPROFILE%
pub fn home_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(format!("{}\\Users\\Default", system_drive())))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp"))
    }
}

/// T-030：系统盘盘符（不带反斜杠，形如 `C:` / `D:`）
///
/// 取 `%SystemDrive%`，回退到 `%SystemRoot%` 的前两个字符，最后才回退 `C:`。
/// **不要在任何地方写死 `C:`** —— 系统装到 D: 的机器上，temp 清理 / cleanmgr /
/// defrag 全部会指向一个不存在的盘（静默失效的经典形态，W-06/W-07）。
pub fn system_drive() -> String {
    #[cfg(target_os = "windows")]
    {
        if let Ok(d) = std::env::var("SystemDrive") {
            if drive_letter_of(&d).is_some() {
                return normalize_drive(&d);
            }
        }
        if let Ok(root) = std::env::var("SystemRoot") {
            if drive_letter_of(&root).is_some() {
                return normalize_drive(&root);
            }
        }
        "C:".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        String::new()
    }
}

/// 从任意路径里取出盘符字母（`D:` / `d:\` / `\\?\D:\x` 都认）
pub fn drive_letter_of(path: &str) -> Option<char> {
    let s = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut it = s.chars();
    let c = it.next()?;
    if !c.is_ascii_alphabetic() {
        return None;
    }
    match it.next() {
        Some(':') => Some(c.to_ascii_uppercase()),
        _ => None,
    }
}

/// `d:` / `d:\` / `D:\Windows` → `D:`
#[cfg(target_os = "windows")]
fn normalize_drive(path: &str) -> String {
    match drive_letter_of(path) {
        Some(c) => format!("{}:", c),
        None => "C:".to_string(),
    }
}

/// Windows 目录（`%SystemRoot%`，回退 `<system_drive>\Windows`）
pub fn windows_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(root) = std::env::var("SystemRoot") {
            if !root.trim().is_empty() {
                return PathBuf::from(root);
            }
        }
        PathBuf::from(format!("{}\\Windows", system_drive()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/")
    }
}

/// `GetLogicalDrives` 的位图 → 盘符列表（纯函数，便于在任意平台测试）
///
/// bit0=A … bit25=Z。`drives_from_mask(0b0111)` → `["A:", "B:", "C:"]`。
pub fn drives_from_mask(mask: u32) -> Vec<String> {
    (0..26u32)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| format!("{}:", (b'A' + i as u8) as char))
        .collect()
}

/// 本机所有可用盘符（`C:`、`D:` …）。非 Windows 返回空表。
pub fn logical_drives() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        // SAFETY: 无参、无指针、无生命周期，失败只返回 0
        let mask = unsafe { GetLogicalDrives() };
        drives_from_mask(mask)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// 系统真实家目录（macOS）
///
/// 与 [`NSFileManager`] 决定废纸篓位置时用的家目录一致：忽略 `$HOME` 覆盖，
/// 沙盒环境下返回容器家目录。删除走 NSFileManager、还原按 `$HOME` 找的时候，
/// 一旦 `$HOME` 被覆盖就会出现"删得进去、还原不出来"，两边必须用同一个家目录。
#[cfg(target_os = "macos")]
pub fn real_home_dir() -> PathBuf {
    use objc2_foundation::NSHomeDirectory;
    PathBuf::from(NSHomeDirectory().to_string())
}

/// maclean 应用数据目录（日志、缓存等）
///
/// macOS: ~/.maclean/
/// Windows: %APPDATA%\maclean\
/// 旧版应用数据目录（`~/.maclean`）
///
/// M-15：放 home 根目录有两个代价 —— ① Time Machine 会把日志/清单一起备份，
/// 换机器恢复时带回来一堆过期状态；② home 根多一个点目录，用户在 Finder 里
/// 既看不见也不知道能不能删。新位置按 Apple 规范放
/// `~/Library/Application Support/maclean`。
pub fn legacy_app_data_dir() -> PathBuf {
    home_dir().join(".maclean")
}

/// macOS 应用数据目录（纯函数，便于直接断言路径形状）
#[cfg(target_os = "macos")]
fn app_data_dir_macos(home: &std::path::Path) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join("maclean")
}

/// 是否该把旧目录搬到新位置
///
/// 只在"新目录不存在，或存在但为空"时搬；新目录里有东西就当作已经在用新位置。
#[cfg(target_os = "macos")]
fn should_migrate_legacy(new_exists: bool, new_is_empty: bool) -> bool {
    !new_exists || new_is_empty
}

/// 把旧目录整体搬到新位置（进程内只做一次）
///
/// 规则刻意保守：**只有新目录不存在或为空时才整体 rename**；一旦新目录里
/// 已经有东西，就当作"用户已经在用新位置"，不合并、不覆盖、不删除旧目录 ——
/// 宁可留一个旧目录让用户自己看一眼，也不做可能丢数据的合并。
#[cfg(target_os = "macos")]
fn migrate_legacy_app_data_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let old = legacy_app_data_dir();
        if !old.is_dir() {
            return;
        }
        let new = home_dir()
            .join("Library")
            .join("Application Support")
            .join("maclean");
        if new.exists() {
            let empty = std::fs::read_dir(&new)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if !should_migrate_legacy(true, empty) {
                return;
            }
            let _ = std::fs::remove_dir(&new);
        }
        if let Some(parent) = new.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::rename(&old, &new);
    });
}

pub fn app_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        migrate_legacy_app_data_once();
        app_data_dir_macos(&home_dir())
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home_dir().join("AppData").join("Roaming"))
            .join("maclean")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        home_dir().join(".maclean")
    }
}

/// T-032（W-16）：把绝对路径转成 Windows 长路径形式（`\\?\` 前缀）。
///
/// `MAX_PATH = 260` 是 Win32 ANSI/UTF-16 API 的历史限制，`node_modules`、
/// 嵌套 Java 包、构建产物目录很容易越过它，越过后 `CreateFile`/`RemoveFile`
/// 返回 `ERROR_PATH_NOT_FOUND` —— 用户看到的是"扫不出来/删不掉"，而不是"路径太长"。
///
/// 规则（与 Win32 文档一致）：
/// - 只处理**绝对路径**；相对路径、空串原样返回（加前缀反而会变成别的语义）
/// - 已带 `\\?\` 的原样返回（幂等）
/// - UNC（`\\server\share`）→ `\\?\UNC\server\share`
/// - 统一把 `/` 换成 `\`，否则 `\\?\C:/x` 会被拒
///
/// 非 Windows 平台调用它没有意义，但函数本身保持纯逻辑，便于在本机测。
pub fn windows_long_path(path: &str) -> String {
    let unified = path.replace('/', "\\");
    if unified.trim().is_empty() {
        return unified;
    }
    if unified.starts_with(r"\\?\") || unified.starts_with(r"\\.\") {
        return unified;
    }
    if let Some(rest) = unified.strip_prefix(r"\\") {
        return format!(r"\\?\UNC\{}", rest);
    }
    // 盘符绝对路径：`C:\...`
    if drive_letter_of(&unified).is_some() {
        return format!(r"\\?\{}", unified);
    }
    // 相对路径 / 无盘符：不处理
    unified
}

/// 需要落盘操作时用的路径：Windows 上转长路径形式，其他平台原样
pub fn for_path_api(path: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        windows_long_path(path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        path.to_string()
    }
}

/// T-038：本地（非漫游）数据目录。
///
/// 域环境下 `%APPDATA%` 会被漫游同步到服务器，把几十 GB 的删除备份塞进去等于
/// 每次开机验一次「同步风暴」。凡是不需要跟着用户走上别的机器的数据
///（日志、备份、还原点时间戳）一律走这里：
///
/// - Windows: `%LOCALAPPDATA%\maclean`（读不到时退回 `app_data_dir()`）
/// - 其他平台: 与 `app_data_dir()` 相同（macOS 的 Application Support 本来就不漫游）
pub fn local_app_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        match std::env::var("LOCALAPPDATA") {
            Ok(local) if !local.trim().is_empty() => PathBuf::from(local).join("maclean"),
            _ => app_data_dir(),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        app_data_dir()
    }
}

// 2026-09-18 删除了 `platform::expand_path`：全仓零引用，且与
// `scanner::cache_registry::expand_path`（两参数、真正被 scan() 调用的那个）
// 重复。两份实现并存时，"改哪份才算生效"是个陷阱。

/// F-07：root 属主且当前进程非 root 时，返回「需提权」原因。
///
/// 抽成无 cfg 的纯函数，让这条判定在本机也能被行为测试覆盖。
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn root_owned_needs_privilege(uid: u32, euid: u32) -> Option<&'static str> {
    if uid == 0 && euid != 0 {
        Some("root 属主：需要管理员权限（提权删除）")
    } else {
        None
    }
}

/// 检测路径是否可删除（跨平台）
///
/// 返回 (deletable, reason)
pub fn check_deletable(path: &str) -> (bool, String) {
    let p = Path::new(path);

    // APFS 快照由专门逻辑处理
    if path.starts_with("snapshot:") {
        return (true, String::new());
    }

    #[cfg(target_os = "macos")]
    {
        // SIP/系统保护路径（/System、/usr、/Library/Developer/CoreSimulator 等）：
        // 任何权限（含管理员/Touch ID）都无法删除。扫描期直接标记不可删，
        // 默认不出现在清理列表（show_protected 开关打开时才可见、标不可删），
        // 避免"勾选 → 授权 → 删除失败(SIP) → 再弹窗"的循环。
        // 判定与删除入口 safety::is_critical_system_path 共用同一张表，
        // 保证"扫不出来"与"删不掉"永远一致。
        if crate::safety::is_critical_system_path(path) {
            return (
                false,
                "SIP保护: 此路径受 macOS 系统保护，任何权限均无法删除".to_string(),
            );
        }

        // F-07：旧实现对 uid==0 直接 return (true, "")，与函数末尾恒等，
        // 属主检查是死代码。真正接线：root 属主且当前用户非 root 时明确标注
        // 需提权，让上层走提权链路，而不是假装和普通文件一样可删。
        if let Ok(meta) = p.symlink_metadata() {
            use std::os::unix::fs::MetadataExt;
            // T-062（M-17）：扫描期就要说清"能不能删"。下面两类以前完全不判，
            // 结果扫描页显示可删、点了之后才失败，用户以为工具坏了。
            if let Some(verdict) = immutable_blocker(p) {
                return verdict;
            }
            let euid = unsafe { libc::geteuid() };
            if let Some(reason) = root_owned_needs_privilege(meta.uid(), euid) {
                return (true, reason.to_string());
            }
            if let Some(verdict) = parent_not_writable(p) {
                return verdict;
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        // T-063（W-18）：旧实现这里是一段纯注释 + `let _ = p`，恒返回"可删"，
        // 于是 Program Files / System32 下的东西在扫描期一律显示为可删，
        // 用户点下去才撞 ACL —— 和 macOS 侧"扫描期就说清需提权"的口径不一致。
        if let Some(reason) = windows_protected_reason(p) {
            return (true, reason.to_string());
        }
    }

    (true, String::new())
}

/// 目标是否位于只读卷（P1-2）
///
/// OrbStack 挂载卷、APFS 快照等只读卷上，Finder 无法把文件移入废纸篓，
/// 调用 osascript 只会弹"Some files can't be processed"对话框且**无法静音**。
/// 删除前预先探测：命中只读卷直接记失败跳过，不触发系统弹窗。
///
/// 探测失败（路径不可解析、statvfs 出错）一律返回 false —— 宁可让 Finder
/// 弹窗，也不因误判把可删文件跳过。
pub fn path_on_readonly_volume(path: &str) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let _ = path;
        #[cfg(unix)]
        {
            use std::ffi::CString;
            let Ok(c_path) = CString::new(path) else {
                return false;
            };
            let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c_path.as_ptr(), &mut buf) } != 0 {
                return false;
            }
            (buf.f_flag & libc::ST_RDONLY) != 0
        }
        #[cfg(windows)]
        {
            false
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
        false
    }
}

/// 端到端验证用的「隔离废纸篓」注入点，**仅 debug 构建存在**。
///
/// macOS 的 `NSFileManager` 用 `NSHomeDirectory()` 决定废纸篓位置，忽略
/// `$HOME`，所以 `HOME=$TMPHOME` 只能隔离 config/日志/备份清单，隔离不了
/// 真实 `~/.Trash`。真跑 `clean --tab large-files --yes` 必须换掉这个 sink。
///
/// release 构建里这个函数恒返回 `None`，整条分支被编译器消掉 —— 生产行为
/// 与加这段之前逐字一致，没有可被环境变量改变的用户面开关。
#[cfg(debug_assertions)]
fn test_trash_sink() -> Option<PathBuf> {
    let sink = std::env::var_os("MACLEAN_TEST_TRASH_DIR").map(PathBuf::from)?;
    // 误配置的防御：真实废纸篓（以及它的祖先/子孙）绝不能被当 sink，
    // 否则测试文件会写进用户数据区，正是我们要避开的地方。
    #[cfg(target_os = "macos")]
    let real_trash = real_home_dir().join(".Trash");
    #[cfg(not(target_os = "macos"))]
    let real_trash = home_dir().join(".Trash");
    if !sink.is_absolute() || sink.starts_with(&real_trash) || real_trash.starts_with(&sink) {
        return None;
    }
    Some(sink)
}

#[cfg(not(debug_assertions))]
fn test_trash_sink() -> Option<PathBuf> {
    None
}

/// 把文件改名进隔离 sink，**同名绝不覆盖**。
///
/// 只用 `symlink_metadata` 预判会有 TOCTOU 窗口（判空与 rename 之间名字
/// 可能被占用，而 POSIX `rename` 会直接覆盖目标）。这里改用 `create_new`
/// 独占创建占位：名字归本进程之后，rename 覆盖的是自己的占位文件，
/// 不可能碰到任何别人的数据。悬空 symlink 同样会让 `create_new` 失败。
///
/// 刻意只支持普通文件：目录无法用占位文件原子占名，猜错就是数据丢失。
/// 目录返回 false → 调用方按 `TrashFailed` 保留原文件，绝不降级永久删除。
fn rename_into_sink(path: &str, sink: &Path) -> bool {
    let src = Path::new(path);
    if !src.is_file() {
        return false;
    }
    if std::fs::create_dir_all(sink).is_err() {
        return false;
    }
    let Some(name) = src.file_name() else {
        return false;
    };
    let base = name.to_string_lossy();
    for n in 0..1000u32 {
        let candidate = if n == 0 {
            sink.join(name)
        } else {
            sink.join(format!("{base} [{n}]"))
        };
        let Ok(_guard) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        else {
            continue;
        };
        return match std::fs::rename(src, &candidate) {
            Ok(()) => true,
            Err(_) => {
                // rename 失败时把占位清掉，不在 sink 里留垃圾
                let _ = std::fs::remove_file(candidate);
                false
            }
        };
    }
    false
}

/// 移动文件/目录到废纸篓（跨平台）
///
/// macOS: 进程内 `NSFileManager`（静默回收）→ `NSWorkspace.recycleURLs`
///   （由本 App 弹正规 Touch ID / 密码授权），详见 [`macos_trash`]；
///   失败时**绝不**降级为永久删除。
/// Windows: 调用 SHFileOperation FO_DELETE + FOF_ALLOWUNDO
///
/// debug 构建可通过 `MACLEAN_TEST_TRASH_DIR` 把回收动作改写到隔离目录，
/// 供端到端「真删」验证；release 构建不含此通道。
pub fn move_to_trash(path: &str) -> bool {
    let p = Path::new(path);
    if !p.exists() && p.symlink_metadata().is_err() {
        return false;
    }
    if let Some(sink) = test_trash_sink() {
        return rename_into_sink(path, &sink);
    }

    #[cfg(target_os = "macos")]
    {
        macos_trash::move_to_trash_impl(path)
    }

    #[cfg(target_os = "windows")]
    {
        // T-033：单项也走批量实现，保证"手动清理"和"批量清理"是同一条代码路径
        // （旧实现两套逻辑，修了批量忘了单项是这类 bug 的常见复发形态）。
        move_many_to_trash(&[path.to_string()])
            .first()
            .copied()
            .unwrap_or(false)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // 本平台没有可用的废纸篓实现。绝不能伪装成"已移入废纸篓"直接
        // remove —— 调用方（use_trash 链路）承诺失败即保留文件。
        let _ = p;
        false
    }
}

/// T-033：批量移入回收站（Windows 一次进程处理全部；其他平台退化为逐项）。
///
/// 返回值与入参一一对应。**任何一项拿不到真实结果都算失败**，不会把
/// "没输出"当成成功 —— 与 [`move_to_trash`] 的"失败即保留文件"承诺一致。
pub fn move_many_to_trash(paths: &[String]) -> Vec<bool> {
    if paths.is_empty() {
        return Vec::new();
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(sink) = test_trash_sink() {
            return paths.iter().map(|p| rename_into_sink(p, &sink)).collect();
        }
        let mut args: Vec<String> = vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            powershell_recycle_batch_script().into(),
        ];
        // `-Command <script> <args...>`：脚本里用 `$args` 取，路径不会被拼进代码
        args.extend(paths.iter().cloned());
        let out = std::process::Command::new("powershell")
            .args(&args)
            .output();
        let mut results = vec![false; paths.len()];
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                for (path, ok) in parse_recycle_batch_output(&text) {
                    if let Some(idx) = paths.iter().position(|p| p == &path) {
                        results[idx] = ok;
                    }
                }
                for (idx, ok) in results.iter().enumerate() {
                    if !*ok {
                        crate::logger::warn(&format!(
                            "移入回收站未确认成功（将保留文件）: {}（脚本退出码 {:?}）",
                            paths[idx],
                            o.status.code()
                        ));
                    }
                }
            }
            Err(e) => {
                crate::logger::warn(&format!("批量回收站命令启动失败: {}", e));
            }
        }
        results
    }
    #[cfg(not(target_os = "windows"))]
    {
        paths.iter().map(|p| move_to_trash(p)).collect()
    }
}

/// T-033（W-09）：批量移入回收站的 PowerShell 脚本（一次性处理所有路径）。
///
/// 旧实现对**每一项**起一个 PowerShell 进程，100 项就是 100 次冷启动（每次
/// 200ms～1s），用户点"清理"后要等一分多钟；更糟的是用了 `OnlyErrorDialogs`：
/// 一旦某一项出错（被占用、权限不足），回收站会**弹一个没人看的对话框**并把
/// 整个进程卡住 —— 计划任务场景下就等于永远不结束。
///
/// 现在：
/// - 一个进程处理全部路径，逐条 `SHFileOperation`（`FO_DELETE` + `FOF_ALLOWUNDO`）
/// - 强制无界面：`FOF_SILENT | FOF_NOCONFIRMATION | FOF_NOERRORUI`，绝不阻塞
/// - 每条打印 `OK<TAB>path` / `FAIL<TAB>path<TAB>code`，由 Rust 侧解析，
///   失败项交给调用方决定是否退化成永久删除或报错
pub fn powershell_recycle_batch_script() -> &'static str {
    r#"Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public class MacleanRecycle {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  public struct SHFILEOPSTRUCT {
    public IntPtr hwnd; public uint wFunc; public string pFrom; public string pTo;
    public ushort fFlags;
    [MarshalAs(UnmanagedType.Bool)] public bool fAnyOperationsAborted;
    public IntPtr hNameMappings; public string lpszProgressTitle;
  }
  [DllImport("shell32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
  public static extern int SHFileOperation(ref SHFILEOPSTRUCT op);
}
'@
$FO_DELETE = 3
# ALLOWUNDO(0x40) | NOCONFIRMATION(0x10) | SILENT(0x4) | NOERRORUI(0x400)
$flags = 0x40 -bor 0x10 -bor 0x4 -bor 0x400
foreach ($p in $args) {
  $op = New-Object MacleanRecycle+SHFILEOPSTRUCT
  $op.wFunc = $FO_DELETE
  $op.pFrom = $p + [char]0 + [char]0
  $op.fFlags = [uint16]$flags
  $rc = [MacleanRecycle]::SHFileOperation([ref]$op)
  if ($rc -eq 0 -and -not $op.fAnyOperationsAborted) { Write-Output ("OK`t" + $p) }
  else { Write-Output ("FAIL`t" + $p + "`t" + $rc) }
}
"#
}

/// 解析批量回收脚本的输出：`Vec<(path, ok)>`
///
/// 认不出的行一律忽略；**没出现在输出里的路径由调用方回退**，绝不默认成功
/// （否则"进程中途被杀"会被当成全部成功）。
pub fn parse_recycle_batch_output(output: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let mut parts = line.trim_end().split('\t');
        let (Some(tag), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        match tag {
            "OK" => out.push((path.to_string(), true)),
            "FAIL" => out.push((path.to_string(), false)),
            _ => {}
        }
    }
    out
}

/// T-062：文件被 `uchg` / `schg` 锁定时一定删不掉（必须先 `chflags` 解锁）。
///
/// 返回 `Some((false, 原因))`。之所以判"不可删"而不是"可删但需先解锁"：
/// 当前代码里没有任何自动解锁的路径，标成可删就是骗用户。
#[cfg(target_os = "macos")]
fn immutable_blocker(p: &std::path::Path) -> Option<(bool, String)> {
    let flags = read_flags(p)?;
    immutable_blocker_from_flags(flags)
}

/// 用 `lstat` 取 BSD 文件标志位（`std::os::unix::fs::MetadataExt` 不暴露 `st_flags`）。
#[cfg(target_os = "macos")]
fn read_flags(p: &std::path::Path) -> Option<u32> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: stat 是本栈上正确布局的结构体，路径是有效的 NUL 结尾 C 串；
    // lstat 成功时填满它，我们只在返回 0 时读取。
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.st_flags)
}

/// 纯判定：给定 `st_flags` 是否构成"锁定"。
#[cfg(target_os = "macos")]
fn immutable_blocker_from_flags(flags: u32) -> Option<(bool, String)> {
    const UF_IMMUTABLE: u32 = 0x0000_0002;
    const SF_IMMUTABLE: u32 = 0x0002_0000;
    if flags & (UF_IMMUTABLE | SF_IMMUTABLE) != 0 {
        let which = if flags & SF_IMMUTABLE != 0 {
            "schg"
        } else {
            "uchg"
        };
        return Some((false, format!("已锁定({which})：需先解锁才能删除")));
    }
    None
}

/// T-062：删除子项需要**父目录**写权限。父目录不可写时标"需提权"，
/// 让上层走提权链路 —— 与 root 属主那类保持同一口径（deletable=true + 原因）。
///
/// 用 `faccessat(AT_EACCESS)` 而不是自己读 mode 位：它会把 ACL、卷挂载参数
/// （只读挂载、`noowner`）一起算进去，比手算 `mode & 0o200` 准得多。
#[cfg(target_os = "macos")]
fn parent_not_writable(p: &std::path::Path) -> Option<(bool, String)> {
    let parent = p.parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(parent.as_os_str().as_bytes()).ok()?;
    let rc = unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), libc::W_OK, libc::AT_EACCESS) };
    if rc == 0 {
        None
    } else {
        Some((true, format!("需提权：父目录不可写({})", parent.display())))
    }
}

/// T-063：路径是否落在"普通用户删不掉"的系统目录下（纯比较，便于跨平台单测）。
///
/// 用**路径分量**比较而不是裸前缀：`C:\Program FilesXYZ` 不能被当成
/// `C:\Program Files` 的子路径（W-18 这类误判的经典来源）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_under_any_root(path: &str, roots: &[String]) -> bool {
    let norm = path.replace('/', "\\").to_ascii_lowercase();
    roots.iter().any(|root| {
        let root = root.trim_end_matches('\\').to_ascii_lowercase();
        if root.is_empty() {
            return false;
        }
        norm == root || norm.starts_with(&(root.clone() + "\\"))
    })
}

#[cfg(target_os = "windows")]
fn windows_protected_reason(path: &std::path::Path) -> Option<&'static str> {
    let mut roots: Vec<String> = Vec::new();
    for key in [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
        "windir",
        "SystemRoot",
    ] {
        if let Ok(v) = std::env::var(key) {
            roots.push(v);
        }
    }
    let path = path.to_string_lossy();
    if is_under_any_root(&path, &roots) {
        Some("需管理员：位于系统或程序目录")
    } else {
        None
    }
}

/// T-068：解析 `reg query` 输出的 `AppsUseLightTheme`。
///
/// 输入形如：
/// ```text
///
/// HKEY_CURRENT_USER\Software\...\Personalize
///     AppsUseLightTheme    REG_DWORD    0x1
///
/// ```
/// 返回 `Some(true)` 表示浅色、`Some(false)` 表示深色、`None` 表示读不到
/// （键不存在 / 输出被截断）。旧实现取最后一个 `0x`，遇到尾随空行或别的
/// 键就误判。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn parse_apps_use_light_theme(text: &str) -> Option<bool> {
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("AppsUseLightTheme") else {
            continue;
        };
        let value = rest.split_whitespace().last()?;
        let hex = value.trim_start_matches("0x").trim_start_matches("0X");
        let parsed = u32::from_str_radix(hex, 16).ok()?;
        return Some(parsed != 0);
    }
    None
}

/// 系统是否处于深色外观（用于首次启动时初始化主题）
///
/// - macOS: `defaults read -g AppleInterfaceStyle`，输出含 "Dark" 即深色
/// - Windows: `HKCU\...\Themes\Personalize` 的 `AppsUseLightTheme` 为 0 即深色
/// - 其它平台 / 命令失败：按浅色处理
///
/// 只在首次启动（config.json 不存在）时调用一次，失败不影响可用性。
pub fn system_prefers_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output();
        matches!(
            out.ok().map(|o| String::from_utf8_lossy(&o.stdout).to_string()),
            Some(s) if s.trim().eq_ignore_ascii_case("dark")
        )
    }

    #[cfg(target_os = "windows")]
    {
        let out = std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .output();
        match out {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout).to_string();
                // T-068（W-30）：旧实现 `rsplit_once("0x")` 取**最后**一处，
                // 输出末尾带回车/空行/别的键时会读到错的那一段。改成按行定位
                // 目标键再解析，抽成纯函数便于跨平台单测。
                parse_apps_use_light_theme(&s) == Some(false)
            }
            Err(_) => false,
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// 磁盘容量查询失败的原因（T-025）。
///
/// 要求"网络卷返回明确错误码"：把"查不到"和"这是网络卷、根本不该给出数字"
/// 分成两个值，UI 才能给出正确文案（而不是显示 0 B 让用户以为磁盘满了）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskInfoError {
    /// 目标卷是网络卷（`statfs` 里没有 `MNT_LOCAL`）：不提供容量数字。
    NetworkVolume,
    /// Foundation 查询失败（API 返回 nil / 卷被卸载 / 路径不存在）。
    QueryFailed,
}

impl DiskInfoError {
    /// 稳定的错误码字符串（CLI 与日志共用，不要随意改）。
    pub fn code(self) -> &'static str {
        match self {
            DiskInfoError::NetworkVolume => "E_DISK_NETWORK_VOLUME",
            DiskInfoError::QueryFailed => "E_DISK_QUERY_FAILED",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            DiskInfoError::NetworkVolume => "目标卷是网络卷，不提供本地容量数据",
            DiskInfoError::QueryFailed => "无法读取卷容量（卷可能已卸载）",
        }
    }
}

/// 卷容量快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskCapacity {
    /// 卷总容量（字节）。
    pub total: u64,
    /// 用户可用容量（字节，含可清除空间 —— 与 Finder 一致）。
    pub available: u64,
    /// 实际查询的挂载点。
    pub mount: &'static str,
}

/// macOS 上的容量查询锚点。
///
/// 从 Catalina 起 `/` 是只读系统卷，用户数据在 `/System/Volumes/Data`；
/// 对 `/` 查容量会得到系统卷（数字与 Finder 显示的差一大截）。
#[cfg(target_os = "macos")]
const MACOS_CAPACITY_ANCHORS: &[&str] = &["/System/Volumes/Data", "/"];

/// `MNT_LOCAL`（`<sys/mount.h>`）：本地卷标志。缺了它就是网络 / 远程卷。
#[cfg(target_os = "macos")]
const MNT_LOCAL: u32 = 0x0000_1000;

/// 该路径所在卷是否本地卷（纯 syscall，不走网络）。
#[cfg(target_os = "macos")]
fn is_local_volume(path: &str) -> Option<bool> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut buf) };
    if rc != 0 {
        return None;
    }
    Some(buf.f_flags & MNT_LOCAL != 0)
}

/// Foundation 容量查询的 objc 桥（T-025）。
///
/// 为什么要走 Foundation，而不是继续 `df -k`：
/// `df` 的 Available 是**原始空闲块**，不含 APFS 可清除空间（本地快照、
/// 可清理缓存），与 Finder 显示的"可用"常常差好几 GB。Apple 为这个场景
/// 提供了 `NSURLVolumeAvailableCapacityForImportantUsageKey`（Finder 自己
/// 用的就是它），只能通过 objc 运行时取。
///
/// 实测（本机 2026-12-08）：`df` 报 275 GB，Foundation 报 304 GB —— 差的
/// 29 GB 正是可清除空间，也是用户看到 Finder 数字更大的原因。
#[cfg(target_os = "macos")]
mod foundation_capacity {
    use std::ffi::{c_char, c_void, CString};

    type Id = *mut c_void;

    /// Finder（"关于本机 → 存储"）用的可用容量键。
    pub(super) const KEY_AVAILABLE_IMPORTANT: &str =
        "NSURLVolumeAvailableCapacityForImportantUsageKey";
    /// 卷总容量键。
    pub(super) const KEY_TOTAL: &str = "NSURLVolumeTotalCapacityKey";

    // 必须先链接 Framework，`objc_getClass("NSURL")` 才能取到类 ——
    // 否则返回 null，后续消息发送直接段错误（这个坑踩过一次）。
    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    fn class(name: &str) -> Id {
        let c = CString::new(name).expect("类名不含 NUL");
        unsafe { objc_getClass(c.as_ptr()) }
    }

    fn sel(name: &str) -> *mut c_void {
        let c = CString::new(name).expect("selector 不含 NUL");
        unsafe { sel_registerName(c.as_ptr()) }
    }

    /// `objc_msgSend` 是变参函数，Rust 不能直接声明，只能按调用点 ABI
    /// 逐次 transmute（Apple 文档里唯一的正确用法）。
    macro_rules! msg_send {
        ($ty:ty, $recv:expr, $sel:expr $(, $arg:expr)*) => {{
            let f: $ty = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
            f($recv, sel($sel) $(, $arg)*)
        }};
    }

    /// 建一个自动释放池，避免每次查询都漏出一堆 autoreleased 对象
    /// （CLI 长驻进程里一秒几十次查询会积累成真实内存增长）。
    struct AutoreleasePool(Id);

    impl AutoreleasePool {
        fn new() -> Self {
            Self(msg_send!(
                extern "C" fn(Id, *mut c_void) -> Id,
                class("NSAutoreleasePool"),
                "new"
            ))
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // [pool drain] 无返回值。
                let _: () = msg_send!(extern "C" fn(Id, *mut c_void) -> (), self.0, "drain");
            }
        }
    }

    /// `[NSString stringWithUTF8String:]`
    fn ns_string(s: &str) -> Id {
        let c = CString::new(s).unwrap_or_default();
        msg_send!(
            extern "C" fn(Id, *mut c_void, *const c_char) -> Id,
            class("NSString"),
            "stringWithUTF8String:",
            c.as_ptr()
        )
    }

    /// 对 `path` 查 `key` 对应的整数值；失败返回 `None`。
    ///
    /// 用 `getResourceValue:forKey:error:` 而不是 `resourceValuesForKeys:error:`：
    /// 后者一次性要多个键，任一键不支持就整体返回 nil（模糊了失败原因）。
    pub(super) fn resource_value(path: &str, key: &str) -> Option<i64> {
        let _pool = AutoreleasePool::new();
        let path_ns = ns_string(path);
        if path_ns.is_null() {
            return None;
        }
        // 注意：`fileURLWithPath:` 要 NSString，传裸 `char*` 会段错误。
        let url = msg_send!(
            extern "C" fn(Id, *mut c_void, Id) -> Id,
            class("NSURL"),
            "fileURLWithPath:",
            path_ns
        );
        if url.is_null() {
            return None;
        }
        let key_ns = ns_string(key);
        let mut value: Id = std::ptr::null_mut();
        let ok = msg_send!(
            extern "C" fn(Id, *mut c_void, *mut Id, Id, *mut Id) -> i8,
            url,
            "getResourceValue:forKey:error:",
            &mut value as *mut Id,
            key_ns,
            std::ptr::null_mut()
        );
        if ok == 0 || value.is_null() {
            return None;
        }
        Some(msg_send!(
            extern "C" fn(Id, *mut c_void) -> i64,
            value,
            "longLongValue"
        ))
    }
}

/// macOS：用 Foundation 取卷容量（T-025）。
///
/// 返回 `DiskCapacity`；网络卷或查询失败给明确错误码，绝不返回 0 冒充"磁盘已满"。
#[cfg(target_os = "macos")]
pub fn disk_capacity() -> Result<DiskCapacity, DiskInfoError> {
    for anchor in MACOS_CAPACITY_ANCHORS {
        let verdict = judge_anchor(
            anchor,
            is_local_volume(anchor),
            foundation_capacity::resource_value(
                anchor,
                foundation_capacity::KEY_AVAILABLE_IMPORTANT,
            ),
            foundation_capacity::resource_value(anchor, foundation_capacity::KEY_TOTAL),
        );
        match verdict {
            AnchorVerdict::Capacity(cap) => return Ok(cap),
            AnchorVerdict::NetworkVolume => return Err(DiskInfoError::NetworkVolume),
            AnchorVerdict::TryNext => continue,
        }
    }
    Err(DiskInfoError::QueryFailed)
}

/// 单个锚点的判定结果。
///
/// 只在 macOS 的 `disk_capacity` 里用；测试在其它平台也会编译到它，
/// 因此非 macOS 上显式允许"未使用"（Windows 交叉 check 不该为它报噪音）。
#[derive(Debug, PartialEq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum AnchorVerdict {
    /// 拿到了可用数字
    Capacity(DiskCapacity),
    /// 锚点落在网络卷上 → 立即失败，**不**降级去读 df（那个数字更不准）
    NetworkVolume,
    /// 锚点不存在 / 数值不合理 → 换下一个锚点
    TryNext,
}

/// 纯决策：把「是不是本地卷」+「Foundation 回来的两个数」映射成结论。
///
/// 抽出来是为了能真的测到"网络卷返回明确错误码"这条 —— 真机上
/// `/` 和 `/System/Volumes/Data` 永远不可能是网络卷，那个分支在集成测试里
/// 根本走不到，只有把它变成纯函数、把入参喂进去，验收才算数。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn judge_anchor(
    mount: &'static str,
    local: Option<bool>,
    available: Option<i64>,
    total: Option<i64>,
) -> AnchorVerdict {
    match local {
        None => return AnchorVerdict::TryNext,
        Some(false) => return AnchorVerdict::NetworkVolume,
        Some(true) => {}
    }
    match (available, total) {
        (Some(available), Some(total)) if available >= 0 && total > 0 => {
            AnchorVerdict::Capacity(DiskCapacity {
                total: total as u64,
                available: available as u64,
                mount,
            })
        }
        _ => AnchorVerdict::TryNext,
    }
}

/// 获取磁盘信息 (macOS 实现) → (total, free)
///
/// 主路径：Foundation `NSURLVolumeAvailableCapacityForImportantUsageKey`
/// （与 Finder 同源，含 APFS 可清除空间，见 T-025）。
/// 兜底：Foundation 不可用时退回 `df -k /`（`parts[1]` 总容量、`parts[3]` 可用）。
#[cfg(target_os = "macos")]
fn get_disk_info_macos() -> (u64, u64) {
    if let Ok(cap) = disk_capacity() {
        return (cap.total, cap.available);
    }
    get_disk_info_macos_via_df()
}

/// `df -k /` 兜底路径（T-003 金丝雀：走执行缝，输出解析可在测试里注入）。
///
/// 单独成函数是因为 W0 的两条注入测试只能在**这条路径上**断言：
/// Foundation 在主路径上会先成功返回，注入的 `df` 输出永远不会被读到。
#[cfg(target_os = "macos")]
fn get_disk_info_macos_via_df() -> (u64, u64) {
    let outcome = crate::exec::command("df", &["-k", "/"]);
    if !outcome.success() {
        return (0, 0);
    }
    parse_df_k(&outcome.stdout_text())
}

/// `df -k /` 输出解析（纯函数，便于单测）。
///
/// 跳过表头，取第 2 列（1024 字节块总数）与第 4 列（Available）。
/// 第 3 列是 Used，不是可用量 —— 这里曾经错过一次（F-08）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_df_k(text: &str) -> (u64, u64) {
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            if let (Ok(total_kb), Ok(free_kb)) = (parts[1].parse::<u64>(), parts[3].parse::<u64>())
            {
                return (total_kb.saturating_mul(1024), free_kb.saturating_mul(1024));
            }
        }
    }
    (0, 0)
}

/// F-08：解析 `Get-PSDrive C | Select-Object Used,Free | ConvertTo-Json`
///
/// ConvertTo-Json 压缩成单行时，旧逐行 `starts_with("\"Used\"")` 全部不命中、
/// 静默返回 (0,0)。改用 serde_json 按字段取值；纯函数不加 cfg，便于本机测试。
/// 仅在 Windows 磁盘信息路径被调用，非 Windows 构建下按平台 gate 抑制 dead_code。
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_psdrive_json(text: &str) -> (u64, u64) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return (0, 0);
    };
    let used = v.get("Used").and_then(|x| x.as_u64()).unwrap_or(0);
    let free = v.get("Free").and_then(|x| x.as_u64()).unwrap_or(0);
    (used.saturating_add(free), free)
}

/// 获取磁盘信息 (Windows 实现) → (total, free)
#[cfg(target_os = "windows")]
fn get_disk_info_windows() -> (u64, u64) {
    let output = std::process::Command::new("powershell")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg("Get-PSDrive C | Select-Object Used,Free | ConvertTo-Json")
        .output();
    let Ok(output) = output else {
        return (0, 0);
    };
    if !output.status.success() {
        return (0, 0);
    }
    parse_psdrive_json(&String::from_utf8_lossy(&output.stdout))
}

/// 获取磁盘信息 (total, free)
///
/// macOS: `df -k /`；Windows: PowerShell `Get-PSDrive C`。
pub fn disk_info() -> (u64, u64) {
    #[cfg(target_os = "macos")]
    {
        get_disk_info_macos()
    }

    #[cfg(target_os = "windows")]
    {
        get_disk_info_windows()
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-025：Foundation 口径的容量必须是"真数字"，且与 `statfs` 的总量一致。
    ///
    /// 三条断言对应验收的三件事：
    /// 1. 拿得到（不是 0 B，也不是负数）；
    /// 2. 总量与内核 `statfs` 同源（`f_blocks × f_bsize`），差 < 1%；
    /// 3. 可用量 ≥ `df` 的原始可用块（Foundation 含 APFS 可清除空间，只会更大）。
    #[cfg(target_os = "macos")]
    #[test]
    fn disk_capacity_matches_kernel_and_is_not_smaller_than_df() {
        let cap = disk_capacity().expect("本机应能取到容量");
        assert!(cap.total > 0, "总容量不能是 0");
        assert!(cap.available > 0, "可用容量不能是 0");
        assert!(
            cap.available <= cap.total,
            "可用 {} 不能大于总量 {}",
            cap.available,
            cap.total
        );

        // 与 statfs 对比（同一条 syscall 链路，不同 API）。
        let c = std::ffi::CString::new(cap.mount).unwrap();
        let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c.as_ptr(), &mut buf) };
        assert_eq!(rc, 0, "statfs 失败");
        let kernel_total = buf.f_blocks as u64 * buf.f_bsize as u64;
        let diff = (cap.total as f64 - kernel_total as f64).abs();
        assert!(
            diff / (kernel_total as f64) < 0.01,
            "Foundation 总量 {} 与 statfs 总量 {} 差超过 1%",
            cap.total,
            kernel_total
        );

        // 与 df 的原始可用块对比：Foundation 只会 ≥ df（含可清除空间）。
        if let Ok(out) = std::process::Command::new("df")
            .args(["-k", cap.mount])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let (_, df_avail) = parse_df_k(&text);
                if df_avail > 0 {
                    assert!(
                        cap.available + 1024 * 1024 >= df_avail,
                        "Foundation 可用 {} 小于 df 的原始可用 {}（口径反了）",
                        cap.available,
                        df_avail
                    );
                }
            }
        }
    }

    /// M-15：应用数据搬到 `~/Library/Application Support/maclean`
    ///
    /// 断言的是"路径形状"，不调用 `app_data_dir()` —— 后者会触发真实迁移，
    /// 单测不该在开发机上搬目录。
    #[cfg(target_os = "macos")]
    #[test]
    fn app_data_dir_is_under_application_support() {
        let home = std::path::Path::new("/Users/someone");
        let dir = app_data_dir_macos(home);
        assert_eq!(
            dir,
            std::path::Path::new("/Users/someone/Library/Application Support/maclean")
        );
        // 反向：绝不能再落在 home 根下的点目录（Time Machine 会把日志一起备份）
        assert_ne!(dir, home.join(".maclean"));
        assert_eq!(legacy_app_data_dir().file_name().unwrap(), ".maclean");
    }

    /// M-15：迁移只在"新目录不存在或为空"时发生，绝不覆盖已有数据
    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_migration_only_when_target_is_free() {
        assert!(should_migrate_legacy(false, false), "新目录不存在 → 搬");
        assert!(should_migrate_legacy(true, true), "新目录为空 → 搬");
        assert!(
            !should_migrate_legacy(true, false),
            "新目录已有内容 → 不搬、不合并、不覆盖"
        );
    }

    // ---------------- T-030：系统盘 / 盘符枚举 ----------------

    /// T-033：批量脚本必须一次进程处理全部路径，且强制无界面
    #[test]
    fn recycle_batch_script_is_promptless_and_loops_in_one_process() {
        let script = powershell_recycle_batch_script();
        // 标志位：允许撤销（进回收站）+ 不确认 + 静默 + 不弹错误 UI
        assert!(script.contains("0x40"), "必须有 FOF_ALLOWUNDO");
        assert!(script.contains("0x10"), "必须有 FOF_NOCONFIRMATION");
        assert!(
            script.contains("0x400"),
            "必须有 FOF_NOERRORUI（无人值守不弹窗）"
        );
        // 绝不能再用 OnlyErrorDialogs / SendToRecycleBin 那套 VB API
        assert!(
            !script.contains("OnlyErrorDialogs"),
            "不能退回会阻塞的 VB API"
        );
        // 一次进程处理多个路径：循环 $args，而不是每条路径起一个进程
        assert!(script.contains("foreach ($p in $args)"));
        assert!(script.contains("SHFileOperation"));
    }

    /// T-033：输出解析——没出现的路径不默认成功
    #[test]
    fn recycle_batch_output_parsing_is_exact() {
        let output = "OK\tC:\\a\\1.log\nFAIL\tC:\\a\\2.log\t32\n噪声行\n";
        let parsed = parse_recycle_batch_output(output);
        assert_eq!(
            parsed,
            vec![
                (r"C:\a\1.log".to_string(), true),
                (r"C:\a\2.log".to_string(), false)
            ]
        );

        // 进程被杀 / 完全没输出：解析结果为空，调用方按失败处理
        assert!(parse_recycle_batch_output("").is_empty());
        assert!(parse_recycle_batch_output("random garbage").is_empty());
    }

    /// T-032：长路径前缀的四种形态 + 幂等
    #[test]
    fn long_path_prefix_is_added_once_and_unc_is_handled() {
        assert_eq!(
            windows_long_path(r"C:\a\b\node_modules\x"),
            r"\\?\C:\a\b\node_modules\x"
        );
        // 正斜杠先归一
        assert_eq!(windows_long_path("C:/a/b"), r"\\?\C:\a\b");
        // 幂等：已带前缀不再叠加
        assert_eq!(windows_long_path(r"\\?\C:\a\b"), r"\\?\C:\a\b");
        assert_eq!(windows_long_path(r"\\.\pipe\x"), r"\\.\pipe\x");
        // UNC → UNC 形式
        assert_eq!(
            windows_long_path(r"\\server\share\dir"),
            r"\\?\UNC\server\share\dir"
        );
        // 相对路径 / 空串不乱加前缀（加了就是另一个意思）
        assert_eq!(windows_long_path("relative/dir"), r"relative\dir");
        assert_eq!(windows_long_path(""), "");
    }

    /// T-038：备份 / 日志只进本地目录；非 Windows 与 app_data_dir 同路。
    #[test]
    fn local_app_data_dir_never_roams() {
        let local = local_app_data_dir();
        assert!(local.to_string_lossy().contains("maclean"), "{local:?}");
        if std::env::consts::OS != "windows" {
            assert_eq!(local, app_data_dir());
        } else {
            // Windows 上必须落在 LocalAppData 下，而不是 Roaming
            let s = local.to_string_lossy().to_lowercase();
            assert!(!s.contains("\\roaming"), "不该进漫游目录: {s}");
        }
    }

    #[test]
    fn drives_from_mask_maps_bits_to_letters() {
        assert!(drives_from_mask(0).is_empty());
        assert_eq!(drives_from_mask(0b111), vec!["A:", "B:", "C:"]);
        // 稀疏位：只有 C 和 D
        assert_eq!(drives_from_mask(0b1100), vec!["C:", "D:"]);
        // Z 位是 bit25，不能越界
        assert_eq!(drives_from_mask(1 << 25), vec!["Z:"]);
    }

    #[test]
    fn drive_letter_of_accepts_drive_paths_and_verbatim_prefix() {
        assert_eq!(drive_letter_of("C:"), Some('C'));
        assert_eq!(drive_letter_of("d:"), Some('D'));
        assert_eq!(drive_letter_of("D:\\Windows"), Some('D'));
        assert_eq!(drive_letter_of("\\\\?\\D:\\x"), Some('D'));
        // 相对路径 / UNC / 空串都不该被当成盘符
        assert_eq!(drive_letter_of("Windows\\x"), None);
        assert_eq!(drive_letter_of("\\\\server\\share"), None);
        assert_eq!(drive_letter_of(""), None);
    }

    /// 系统盘是 D: 时，`windows_dir()` 必须跟着走（回退路径也不能拼死 C:）。
    #[test]
    fn windows_dir_follows_system_drive_on_windows() {
        if std::env::consts::OS != "windows" {
            // 非 Windows 平台只验回退口径，避免测出与平台无关的假绿
            assert_eq!(system_drive(), "");
            return;
        }
        let drive = system_drive();
        assert_eq!(drive.len(), 2, "形如 D:，实际 {drive}");
        assert!(drive.ends_with(':'));
        let dir = windows_dir().to_string_lossy().to_lowercase();
        assert!(
            dir.contains("windows"),
            "windows_dir 应指向 Windows 目录: {dir}"
        );
    }

    /// T-062（M-17）：`uchg` 锁定的文件在**扫描期**就要判不可删。
    ///
    /// 用真文件 + 真 `chflags` 走一遍，而不是只测纯函数 —— 这条 bug 的本质
    /// 就是"扫描期没去看标志位"，只测 `immutable_blocker_from_flags` 会漏掉接线。
    #[cfg(target_os = "macos")]
    #[test]
    fn zero_flags_is_not_locked() {
        assert!(immutable_blocker_from_flags(0).is_none());
        let (deletable, reason) = immutable_blocker_from_flags(0x0000_0002).unwrap();
        assert!(!deletable, "uchg 必须判不可删");
        assert!(reason.contains("uchg"), "原因要能指导用户: {reason}");
        let (deletable, reason) = immutable_blocker_from_flags(0x0002_0000).unwrap();
        assert!(!deletable);
        assert!(reason.contains("schg"), "系统级锁定要单独说明: {reason}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uchg_file_is_reported_undeletable_at_scan_time() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = std::env::temp_dir().join(format!("maclean_uchg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("locked.txt");
        std::fs::write(&f, b"x").unwrap();

        let c = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::chflags(c.as_ptr(), 0x0000_0002) },
            0,
            "chflags uchg 失败"
        );

        let (deletable, reason) = check_deletable(f.to_str().unwrap());
        assert!(!deletable, "锁定文件不能显示为可删");
        assert!(reason.contains("锁定"), "原因应说明已锁定: {reason}");

        // 清理：先解锁再删
        assert_eq!(unsafe { libc::chflags(c.as_ptr(), 0) }, 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// T-062：父目录不可写时，子项标"需提权"（deletable 仍为 true），
    /// 与 root 属主那类保持同一口径。
    #[cfg(target_os = "macos")]
    #[test]
    fn child_of_readonly_dir_needs_privilege() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("maclean_rodir_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let child = tmp.join("inside.txt");
        std::fs::write(&child, b"y").unwrap();

        let before = check_deletable(child.to_str().unwrap());
        assert_eq!(before, (true, String::new()), "可写父目录下不该报需提权");

        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o500)).unwrap();
        let after = check_deletable(child.to_str().unwrap());
        assert!(after.0, "仍是可删（提权后可删），不能直接判死");
        assert!(after.1.contains("父目录"), "原因应指向父目录: {after:?}");

        // 恢复，否则删不掉
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// T-063（W-18）：Windows 系统/程序目录下要说"需管理员"，用户目录不受影响。
    ///
    /// 纯比较逻辑，在 macOS 上也能测 —— 真正的 Windows 分支只在编译期存在，
    /// 但"哪些路径算受保护"这个判定必须两端一致，所以抽成纯函数。
    #[test]
    fn protected_roots_match_by_component_not_prefix() {
        let roots = vec![r"C:\Program Files".to_string(), r"C:\Windows".to_string()];
        assert!(is_under_any_root(r"C:\Program Files\app\a.exe", &roots));
        assert!(
            is_under_any_root(r"c:\program files\app", &roots),
            "大小写不敏感"
        );
        assert!(
            is_under_any_root(r"C:/Program Files/app", &roots),
            "正斜杠也要认"
        );
        assert!(is_under_any_root(r"C:\Program Files", &roots), "根自身也算");
        // 关键反例：仅字符串前缀相同的兄弟目录不能被误判
        assert!(!is_under_any_root(r"C:\Program FilesXYZ\a.exe", &roots));
        assert!(!is_under_any_root(
            r"C:\Users\fengyu\AppData\Local\Temp\a.tmp",
            &roots
        ));
        assert!(!is_under_any_root(r"D:\Games\x.exe", &roots));
        // 空根列表不能把一切都判成受保护
        assert!(!is_under_any_root(r"C:\Windows\notepad.exe", &[]));
    }

    /// T-068（W-30）：`reg query` 输出解析要扛住尾随空行与其它键。
    #[test]
    fn apps_use_light_theme_parsing_survives_noise() {
        let clean =
            "HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize
    AppsUseLightTheme    REG_DWORD    0x1

";
        assert_eq!(parse_apps_use_light_theme(clean), Some(true));
        assert_eq!(
            parse_apps_use_light_theme(
                "  AppsUseLightTheme    REG_DWORD    0x0

"
            ),
            Some(false),
            "深色（0x0）必须判成 false，且 CRLF 不影响"
        );
        // 旧实现 `rsplit_once("0x")` 会在这里取到 0x2 判成浅色
        let noisy = "apps_use_light_0x9
AppsUseLightTheme    REG_DWORD    0x0
OtherKey    REG_DWORD    0x2
";
        assert_eq!(
            parse_apps_use_light_theme(noisy),
            Some(false),
            "不能被后面的 0x2 带跑"
        );
        // 键不存在 / 输出为空：返回 None，由调用方按浅色处理，不能编造
        assert_eq!(parse_apps_use_light_theme(""), None);
        assert_eq!(
            parse_apps_use_light_theme(
                "HKEY_CURRENT_USER\\...
    SystemUsesLightTheme    REG_DWORD    0x1
"
            ),
            None
        );
    }

    /// T-025 反面用例：网络卷必须**明确报错**，不能返回假数字。
    ///
    /// 真机上两个锚点永远在本地盘，这条分支只有喂入参才走得到 —— 这正是把它
    /// 抽成 `judge_anchor` 的原因。顺带锁住三种"拿不到数"的退化路径：锚点不存在
    /// （None）、数值缺失、总量为 0 或可用为负，都必须换下一个锚点而不是编一个数。
    #[test]
    fn judge_anchor_maps_every_case_without_inventing_numbers() {
        // 网络卷：即便 Foundation 给了数字，也必须判失败
        assert_eq!(
            judge_anchor("/Volumes/smb", Some(false), Some(100), Some(200)),
            AnchorVerdict::NetworkVolume
        );
        // 锚点不存在（老系统没有 Data 卷）
        assert_eq!(
            judge_anchor("/System/Volumes/Data", None, Some(100), Some(200)),
            AnchorVerdict::TryNext
        );
        // 数值缺失 / 不合理
        assert_eq!(
            judge_anchor("/", Some(true), None, Some(200)),
            AnchorVerdict::TryNext
        );
        assert_eq!(
            judge_anchor("/", Some(true), Some(100), None),
            AnchorVerdict::TryNext
        );
        assert_eq!(
            judge_anchor("/", Some(true), Some(-1), Some(200)),
            AnchorVerdict::TryNext
        );
        assert_eq!(
            judge_anchor("/", Some(true), Some(0), Some(0)),
            AnchorVerdict::TryNext
        );
        // 正常：数字原样带出来
        assert_eq!(
            judge_anchor("/", Some(true), Some(1234), Some(5678)),
            AnchorVerdict::Capacity(DiskCapacity {
                total: 5678,
                available: 1234,
                mount: "/",
            })
        );
    }

    /// T-025：错误码必须稳定（CLI 与 UI 都按它分支），且两种原因不能混淆。
    #[cfg(target_os = "macos")]
    #[test]
    fn disk_error_codes_are_distinct_and_stable() {
        assert_eq!(DiskInfoError::NetworkVolume.code(), "E_DISK_NETWORK_VOLUME");
        assert_eq!(DiskInfoError::QueryFailed.code(), "E_DISK_QUERY_FAILED");
        assert_ne!(
            DiskInfoError::NetworkVolume.code(),
            DiskInfoError::QueryFailed.code()
        );
        assert!(!DiskInfoError::NetworkVolume.message().is_empty());
        assert!(!DiskInfoError::QueryFailed.message().is_empty());
    }

    /// T-025：不存在的路径上 `statfs` 直接失败 → 明确判为"非本地卷"
    /// （不抛 panic、不静默当成 0 B 容量）。
    #[cfg(target_os = "macos")]
    #[test]
    fn nonexistent_anchor_is_not_reported_as_local() {
        assert_eq!(is_local_volume("/definitely/not/here/maclean"), None);
        assert_eq!(is_local_volume("/"), Some(true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn check_deletable_marks_sip_protected_paths_undeletable() {
        // SIP/系统保护路径（含 CoreSimulator）：任何权限都删不掉，
        // 扫描期必须标不可删 —— 否则用户勾选 → 授权 → 删除失败(SIP) → 弹窗循环。
        for p in [
            "/Library/Developer/CoreSimulator/Volumes/runtime",
            "/Library/Developer/CoreSimulator/Caches/iOS",
            "/System/Library/Frameworks",
            "/usr/bin",
            "/Library/LaunchDaemons/com.example.plist",
        ] {
            let (deletable, reason) = check_deletable(p);
            assert!(!deletable, "SIP 路径不应可删: {p}");
            assert!(!reason.is_empty(), "SIP 路径应有不可删原因: {p}");
        }
    }

    // ---------- T-003：磁盘容量的执行缝 ----------

    #[test]
    fn df_parsing_takes_available_not_used() {
        // 真实 macOS 输出：Filesystem 1024-blocks Used Available Capacity Mounted
        let text = "Filesystem   1024-blocks      Used Available Capacity  Mounted on\n\
                    /dev/disk3s1s1   971350180  10485760 500000000     3%    /\n";
        let (total, free) = parse_df_k(text);
        assert_eq!(total, 971_350_180 * 1024);
        assert_eq!(
            free,
            500_000_000 * 1024,
            "第 4 列才是 Available，不是第 3 列 Used"
        );
    }

    #[test]
    fn df_parsing_of_garbage_is_zero_not_panic() {
        assert_eq!(parse_df_k(""), (0, 0));
        assert_eq!(parse_df_k("Filesystem blocks Used Available\n"), (0, 0));
        assert_eq!(parse_df_k("only one column\n"), (0, 0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_disk_info_is_injectable_through_the_command_seam() {
        use crate::exec::{with_runner, CommandOutcome, ScriptedRunner};
        let runner = ScriptedRunner::new().on(
            "df -k /",
            CommandOutcome::exit(0).with_stdout(
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                 /dev/disk3s1s1 1000 400 600 40% /\n",
            ),
        );
        let (total, free) = with_runner(runner, get_disk_info_macos_via_df);
        assert_eq!((total, free), (1_000 * 1024, 600 * 1024));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_disk_info_reports_zero_when_command_fails() {
        use crate::exec::{with_runner, CommandOutcome, ScriptedRunner};
        let runner = ScriptedRunner::new().on("df -k /", CommandOutcome::exit(1));
        assert_eq!(with_runner(runner, get_disk_info_macos_via_df), (0, 0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn check_deletable_keeps_user_paths_deletable() {
        // 用户目录/缓存不在系统保护表内，仍可删（走废纸篓或提权）
        let home = crate::scanner::home_dir();
        for p in [
            home.join("Library/Caches/com.example")
                .to_string_lossy()
                .to_string(),
            home.join("Downloads/tmp").to_string_lossy().to_string(),
            home.join(".npm/_cacache").to_string_lossy().to_string(),
        ] {
            let (deletable, _) = check_deletable(&p);
            assert!(deletable, "用户路径应可删: {p}");
        }
    }

    // ---------- F-07 ----------

    #[test]
    fn root_owned_needs_privilege_is_not_dead_code() {
        // 反向验证：把生产函数改回恒返回 None，第一条断言必红。
        assert!(root_owned_needs_privilege(0, 501).is_some());
        assert!(root_owned_needs_privilege(0, 0).is_none()); // 已是 root
        assert!(root_owned_needs_privilege(501, 501).is_none()); // 普通属主
    }

    // ---------- F-08 ----------

    #[test]
    fn psdrive_json_parses_compact_and_pretty_and_rejects_garbage() {
        // 压缩单行（旧逐行解析的盲区）
        assert_eq!(
            parse_psdrive_json("{\"Used\":123,\"Free\":456}"),
            (579, 456)
        );
        // 多行展开
        assert_eq!(
            parse_psdrive_json("{\n  \"Used\": 100,\n  \"Free\": 200\n}"),
            (300, 200)
        );
        // 无效 JSON 明确 (0,0)，不再静默误报容量
        assert_eq!(parse_psdrive_json("not json"), (0, 0));
    }

    // ---------- 隔离废纸篓 sink（端到端 `--yes` 真删验证用） ----------

    fn sink_fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("maclean_sink_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sink_rename_never_overwrites_same_name() {
        let tmp = sink_fixture("same_name");
        let sink = tmp.join("Trash");
        let src_dir = tmp.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("big.bin");

        std::fs::write(&src, b"first").unwrap();
        assert!(rename_into_sink(&src.to_string_lossy(), &sink));
        std::fs::write(&src, b"second").unwrap();
        assert!(rename_into_sink(&src.to_string_lossy(), &sink));

        assert_eq!(
            std::fs::read(sink.join("big.bin")).unwrap(),
            b"first".to_vec()
        );
        assert_eq!(
            std::fs::read(sink.join("big.bin [1]")).unwrap(),
            b"second".to_vec()
        );
        assert!(!src.exists(), "源文件应已被搬走");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn sink_rename_treats_dangling_symlink_as_occupied() {
        use std::os::unix::fs::symlink;
        let tmp = sink_fixture("dangling");
        let sink = tmp.join("Trash");
        std::fs::create_dir_all(&sink).unwrap();
        let taken = sink.join("big.bin");
        symlink("/definitely/not/existing/target", &taken).unwrap();

        let src = tmp.join("big.bin");
        std::fs::write(&src, b"payload").unwrap();
        assert!(rename_into_sink(&src.to_string_lossy(), &sink));

        // 悬空链接原样保留（create_new 认的是名字被占用，不看目标是否存在）
        assert!(taken.symlink_metadata().is_ok());
        assert_eq!(
            std::fs::read_link(&taken).unwrap(),
            PathBuf::from("/definitely/not/existing/target")
        );
        assert_eq!(
            std::fs::read(sink.join("big.bin [1]")).unwrap(),
            b"payload".to_vec()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sink_rename_is_fail_closed_for_dirs_and_missing_sources() {
        let tmp = sink_fixture("fail_closed");
        let sink = tmp.join("Trash");
        let dir = tmp.join("adir");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!rename_into_sink(&dir.to_string_lossy(), &sink));
        assert!(dir.exists(), "目录必须原样保留，绝不猜一个搬法");
        assert!(!rename_into_sink(
            &tmp.join("nope.bin").to_string_lossy(),
            &sink
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sink_is_debug_only_and_wired_into_move_to_trash() {
        // 源码级接线断言：按 \nmod tests 切掉测试段，避免自命中。
        let src = include_str!("mod.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        assert!(
            prod.contains("if let Some(sink) = test_trash_sink()"),
            "move_to_trash 没有接上隔离 sink"
        );
        assert!(
            prod.contains("return rename_into_sink(path, &sink);"),
            "sink 分支没有真正调用改名实现"
        );
        assert!(
            prod.contains("#[cfg(debug_assertions)]"),
            "env 读取必须被 debug_assertions 包住"
        );
        assert!(
            prod.contains("#[cfg(not(debug_assertions))]"),
            "release 构建必须有恒 None 的桩"
        );
        assert!(
            prod.contains(".create_new(true)"),
            "同名防覆盖必须靠独占创建，不能退化成先 exists 再 rename"
        );
        assert!(
            prod.contains("sink.starts_with(&real_trash)"),
            "真实废纸篓必须被排除在允许的 sink 之外"
        );
    }
}
