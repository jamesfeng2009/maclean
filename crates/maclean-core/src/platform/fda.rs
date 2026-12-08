//! 完全磁盘访问（FDA）探测与引导（T-056）
//!
//! # 问题
//!
//! macOS 上不给「完全磁盘访问」时，`~/Library/Safari`、`~/Library/Mail`、
//! `~/Library/Messages` 等目录 `read_dir` 直接返回 EPERM。旧实现只会把
//! 这些路径算成"不存在"，用户看到的是"我的电脑没有这些数据"，而不是
//! "你少给了一个权限"。
//!
//! # 判定方式
//!
//! 不看配置文件（TCC.db 本身就受 SIP 保护），而是**试读一条真实被保护的
//! 路径**：能列出目录 = 有权限；EPERM = 没有；路径不存在 = 无法判定。
//! 这跟系统设置里那个开关的真实效果一致，不会出现"显示已授权但扫不到"。
//!
//! 探测结果只用于**引导**，绝不用于放宽任何删除闸门。

use std::path::{Path, PathBuf};

/// FDA 探测结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdaState {
    /// 有权限（至少一个被保护目录可读）
    Granted,
    /// 明确被拒（EPERM）
    Denied,
    /// 无法判定（被保护目录都不存在，例如全新系统）
    Unknown,
}

impl FdaState {
    pub fn is_denied(self) -> bool {
        self == Self::Denied
    }
}

/// 系统设置里的「完全磁盘访问」深链
///
/// 这个 URL scheme 从 macOS 13 起稳定；打开后落在「隐私与安全性 →
/// 完全磁盘访问」，用户只需把自己的 App 加进去。
pub const FDA_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

/// 用来探测权限的候选路径（按"最常见的被保护目录"排序）
pub fn probe_paths(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join("Library/Safari"),
        home.join("Library/Mail"),
        home.join("Library/Messages"),
        home.join("Library/Application Support/com.apple.TCC"),
    ]
}

/// 对一组路径做探测（纯逻辑，注入路径以便测试）
pub fn probe_with(paths: &[PathBuf]) -> FdaState {
    let mut saw_existing = false;
    for p in paths {
        match std::fs::read_dir(p) {
            Ok(_) => return FdaState::Granted,
            Err(e) => match e.kind() {
                std::io::ErrorKind::PermissionDenied => return FdaState::Denied,
                std::io::ErrorKind::NotFound => continue,
                // 其它错误（例如不是目录）不构成"被拒"的证据
                _ => {
                    saw_existing = true;
                    continue;
                }
            },
        }
    }
    if saw_existing {
        FdaState::Unknown
    } else {
        // 全都不存在：无法判定。**不能**当成 Granted —— 那会给用户
        // 一个"已授权"的假象，然后继续扫不到东西。
        FdaState::Unknown
    }
}

/// 探测当前机器（macOS 之外的平台恒为 Unknown）
pub fn probe() -> FdaState {
    if !cfg!(target_os = "macos") {
        return FdaState::Unknown;
    }
    probe_with(&probe_paths(&crate::platform::home_dir()))
}

/// 给人看的引导文案（含深链与具体步骤）
pub fn guidance(state: FdaState) -> String {
    match state {
        FdaState::Granted => {
            "已获得「完全磁盘访问」授权，可以扫描受保护目录（Safari / 邮件 / 信息）。".to_string()
        }
        FdaState::Denied => format!(
            "缺少「完全磁盘访问」授权：Safari、邮件、信息的缓存扫不到（不是它们不存在）。\n\
             \x20 打开：系统设置 → 隐私与安全性 → 完全磁盘访问\n\
             \x20 深链：{}\n\
             \x20 步骤：点「+」把 maclean 加入列表 → 打开开关 → 重启 maclean 后重新扫描。",
            FDA_SETTINGS_URL
        ),
        FdaState::Unknown => format!(
            "无法判定「完全磁盘访问」状态（受保护目录都不存在）。\n\
             \x20 如果你确认有 Safari/邮件数据却扫不到，请手动检查：\n\
             \x20 系统设置 → 隐私与安全性 → 完全磁盘访问（深链：{}）",
            FDA_SETTINGS_URL
        ),
    }
}

/// 打开「完全磁盘访问」设置面板（仅 macOS）
pub fn open_settings() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(FDA_SETTINGS_URL)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t056_probe_uses_real_permission_errors() {
        let tmp = std::env::temp_dir().join(format!("maclean_fda_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 可读目录 → Granted
        assert_eq!(probe_with(std::slice::from_ref(&tmp)), FdaState::Granted);

        // 全都不存在 → Unknown（不能当成 Granted，也不能当成 Denied）
        assert_eq!(
            probe_with(&[tmp.join("nope1"), tmp.join("nope2")]),
            FdaState::Unknown
        );

        // 空列表 → Unknown
        assert_eq!(probe_with(&[]), FdaState::Unknown);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn t056_denied_state_has_actionable_guidance() {
        let text = guidance(FdaState::Denied);
        // 必须同时给出：原因、深链、具体步骤
        assert!(text.contains("完全磁盘访问"));
        assert!(text.contains(FDA_SETTINGS_URL));
        assert!(text.contains("重启"));
        assert!(FdaState::Denied.is_denied());
        assert!(!FdaState::Granted.is_denied());
        // Granted 的文案不该误导用户去改设置
        assert!(!guidance(FdaState::Granted).contains(FDA_SETTINGS_URL));
    }

    #[test]
    fn t056_url_is_the_privacy_pane() {
        assert!(FDA_SETTINGS_URL.starts_with("x-apple.systempreferences:"));
        assert!(FDA_SETTINGS_URL.contains("Privacy_AllFiles"));
    }
}
