//! 提权状态检测与再启动（W-F4 / T-053 前置）
//!
//! 这套东西以前整个仓库里一条都没有：`IsUserAnAdmin` / `TokenElevation`
//! 零命中，于是所有需要管理员的维护任务只能在失败后说一句"失败了"，
//! 用户完全不知道该干什么。
//!
//! # 为什么不引 `windows-sys`
//!
//! 判定提权只需要看当前令牌的完整性级别。`whoami /groups /fo csv` 的输出里
//! 带强制完整性 SID，而且 SID 是**语言无关**的固定字符串：
//!
//! - `S-1-16-4096`  低
//! - `S-1-16-8192`  中（普通用户，UAC 未提升）
//! - `S-1-16-12288` 高（已提升 / 管理员）
//! - `S-1-16-16384` 系统
//!
//! 解析这串 SID 就够判定，不必为了一个 bool 拉一整套 FFI 绑定进来。
//! 再启动用 PowerShell 的 `Start-Process -Verb RunAs`，由系统弹 UAC。

/// 令牌完整性级别
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IntegrityLevel {
    Low,
    Medium,
    High,
    System,
    /// 输出里没有可识别的 SID —— 未知，按"未提升"处理（fail-closed：
    /// 宁可多要一次授权，也不能假装已是管理员）
    Unknown,
}

impl IntegrityLevel {
    /// 是否具备管理员级权限（高完整性及以上）
    pub fn is_elevated(self) -> bool {
        matches!(self, Self::High | Self::System)
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Low => "低完整性",
            Self::Medium => "普通用户（未提升）",
            Self::High => "管理员（已提升）",
            Self::System => "系统级",
            Self::Unknown => "未知",
        }
    }
}

/// 从 `whoami /groups /fo csv` 的输出里解析完整性级别
///
/// 抽成纯函数是为了能在 macOS 上把这段逻辑测透 —— Windows 分支本来
/// 一辈子跑不到单测。
pub fn parse_integrity_level(output: &str) -> IntegrityLevel {
    // 高 → 系统 → 中 → 低，按"权限从高到低"判定：同一段输出里可能出现
    // 多个相关 SID，取最高那个才是真实令牌级别。
    if output.contains("S-1-16-16384") {
        return IntegrityLevel::System;
    }
    if output.contains("S-1-16-12288") {
        return IntegrityLevel::High;
    }
    if output.contains("S-1-16-8192") {
        return IntegrityLevel::Medium;
    }
    if output.contains("S-1-16-4096") {
        return IntegrityLevel::Low;
    }
    IntegrityLevel::Unknown
}

/// 当前进程是否已提权
pub fn current_integrity_level() -> IntegrityLevel {
    #[cfg(target_os = "windows")]
    {
        let out = std::process::Command::new("whoami")
            .args(["/groups", "/fo", "csv"])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                parse_integrity_level(&String::from_utf8_lossy(&o.stdout))
            }
            _ => IntegrityLevel::Unknown,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        // macOS / Linux 的权限模型不是令牌完整性：这里恒返回 Unknown，
        // 由调用方按各自平台判断（macOS 走 osascript 授权）。
        IntegrityLevel::Unknown
    }
}

/// 已提权？
pub fn is_elevated() -> bool {
    current_integrity_level().is_elevated()
}

/// 以管理员身份重新启动一个命令（Windows：弹 UAC；其它平台：不支持）
///
/// 返回 `Ok(true)` 表示已成功把命令交给提权窗口；`Ok(false)` 表示用户
/// 在 UAC 弹窗上点了"否"。
pub fn relaunch_elevated(program: &str, args: &[&str]) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        // -Verb RunAs 会弹 UAC；用户拒绝时 PowerShell 退出码非 0。
        let arg_list = args
            .iter()
            .map(|a| format!("'{}'", a.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        let script = format!(
            "try {{ Start-Process -FilePath '{}' -ArgumentList {} -Verb RunAs -Wait; exit 0 }} \
             catch {{ exit 1 }}",
            program.replace('\'', "''"),
            if arg_list.is_empty() {
                "@()".to_string()
            } else {
                format!("@({})", arg_list)
            }
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| format!("无法调用 PowerShell：{e}"))?;
        if out.status.success() {
            Ok(true)
        } else {
            // 区分"用户拒绝 UAC"与"命令自己失败"：前者 stdout 里没有输出，
            // 这里统一按拒绝处理，让上层提示"已取消/需要授权"。
            Ok(false)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (program, args);
        Err("提权重启仅 Windows 支持".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wf4_parse_integrity_level_from_real_whoami_shape() {
        // 管理员（已提升）的真实输出片段
        let elevated = r#""组名","类型","SID","属性"
"Mandatory Label\High Mandatory Level","标签","S-1-16-12288",""
"BUILTIN\Administrators","别名","S-1-5-32-544","已启用组, 默认组, 启用的组"
"#;
        assert_eq!(parse_integrity_level(elevated), IntegrityLevel::High);
        assert!(parse_integrity_level(elevated).is_elevated());

        // 普通用户（UAC 未提升）
        let medium = r#""Mandatory Label\Medium Mandatory Level","标签","S-1-16-8192","""#;
        assert_eq!(parse_integrity_level(medium), IntegrityLevel::Medium);
        assert!(!parse_integrity_level(medium).is_elevated());

        // 系统级优先
        let system = "S-1-16-8192\nS-1-16-16384";
        assert_eq!(parse_integrity_level(system), IntegrityLevel::System);

        // 解析不出来 → Unknown，且按未提权处理（fail-closed）
        assert_eq!(parse_integrity_level(""), IntegrityLevel::Unknown);
        assert!(!IntegrityLevel::Unknown.is_elevated());
    }

    #[test]
    fn wf4_integrity_levels_are_ordered() {
        assert!(IntegrityLevel::High > IntegrityLevel::Medium);
        assert!(IntegrityLevel::System > IntegrityLevel::High);
        // describe 不允许空话
        for l in [
            IntegrityLevel::Low,
            IntegrityLevel::Medium,
            IntegrityLevel::High,
            IntegrityLevel::System,
            IntegrityLevel::Unknown,
        ] {
            assert!(!l.describe().is_empty());
        }
    }
}
