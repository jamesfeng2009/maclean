//! 卸载命令退出码语义（W-04 / T-017）
//!
//! 单独成模块而不是塞在 `scanner::windows_apps` 里：那个模块整体
//! `#[cfg(windows)]`，里面的单测在 macOS 开发机上根本跑不到 —— 而"3010 算成功"
//! 这件事恰恰是最需要每次都验证的那种规则。
//!
//! 三件事在这里落地，否则"卸载失败"和"卸载成功但要重启"会混成一团：
//! - `3010` / `1641`：**成功**（前者=成功但需重启，后者=已发起重启）。
//!   以前用 `status.success()` 判，这两个码算失败，于是又跑一遍提权卸载 ——
//!   用户的观感是"点了两次卸载、第二次报权限错误"。
//! - 超时：卸载器挂死不能拖住整个进程，180s 强杀并按超时归因。
//! - 用户取消 UAC（1602）：是取消，不是失败。
/// 卸载命令的退出码语义（W-04 / T-017）。
///
/// 三件事必须在这里落地，否则"卸载失败"和"卸载成功但要重启"会被混成一团：
/// - `3010` / `1641`：**成功**（前者=成功但需重启，后者=已发起重启）。
///   以前用 `status.success()` 判，这两个码算失败，于是又跑一遍提权卸载 ——
///   用户的观感是"点了两次卸载、第二次报权限错误"。
/// - 超时：卸载器挂死不能拖住整个进程，180s 强杀并按超时归因。
/// - 用户取消 UAC（1602）：是取消，不是失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallVerdict {
    pub ok: bool,
    /// 成功但需要重启（3010/1641）
    pub needs_restart: bool,
    /// 用户主动取消（UAC 拒绝 / 关闭提权弹窗）
    pub cancelled: bool,
    pub detail: String,
}

pub const UNINSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

impl UninstallVerdict {
    /// 把一次命令结果翻译成卸载结论。
    ///
    /// `label` 只用于文案（"MSI 静默卸载" / "PowerShell 提权卸载"）。
    pub fn from_outcome(outcome: &crate::exec::CommandOutcome, label: &str) -> Self {
        if outcome.timed_out {
            return UninstallVerdict {
                ok: false,
                needs_restart: false,
                cancelled: false,
                detail: format!(
                    "{}超时（{}s）已强制结束，卸载可能未完成",
                    label,
                    UNINSTALL_TIMEOUT.as_secs()
                ),
            };
        }
        let code = outcome.status;
        match code {
            Some(0) => UninstallVerdict {
                ok: true,
                needs_restart: false,
                cancelled: false,
                detail: format!("{}成功", label),
            },
            Some(3010) => UninstallVerdict {
                ok: true,
                needs_restart: true,
                cancelled: false,
                detail: format!("{}成功，需要重启电脑完成卸载", label),
            },
            Some(1641) => UninstallVerdict {
                ok: true,
                needs_restart: true,
                cancelled: false,
                detail: format!("{}成功，已发起重启", label),
            },
            Some(1602) | Some(1223) => UninstallVerdict {
                ok: false,
                needs_restart: false,
                cancelled: true,
                detail: format!("{}被用户取消（未授权管理员权限）", label),
            },
            Some(1618) => UninstallVerdict {
                ok: false,
                needs_restart: false,
                cancelled: false,
                detail: format!("{}失败：另一个安装/卸载正在进行（1618）", label),
            },
            Some(c) => {
                let stderr = outcome.stderr_text();
                let tail: String = stderr
                    .trim()
                    .chars()
                    .rev()
                    .take(200)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let detail = if tail.trim().is_empty() {
                    format!("{}失败（退出码 {}）", label, c)
                } else {
                    format!("{}失败（退出码 {}）: {}", label, c, tail.trim())
                };
                UninstallVerdict {
                    ok: false,
                    needs_restart: false,
                    cancelled: false,
                    detail,
                }
            }
            None => UninstallVerdict {
                ok: false,
                needs_restart: false,
                cancelled: false,
                detail: format!("{}失败（拿不到退出码）", label),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::CommandOutcome;

    #[test]
    fn reboot_required_codes_are_success_not_failure() {
        let v = UninstallVerdict::from_outcome(&CommandOutcome::exit(3010), "MSI 静默卸载");
        assert!(v.ok, "3010 必须视为成功");
        assert!(v.needs_restart && !v.cancelled);
        assert!(v.detail.contains("重启"), "{}", v.detail);

        let v = UninstallVerdict::from_outcome(&CommandOutcome::exit(1641), "MSI 静默卸载");
        assert!(v.ok && v.needs_restart);

        let v = UninstallVerdict::from_outcome(&CommandOutcome::exit(0), "MSI 静默卸载");
        assert!(v.ok && !v.needs_restart);
    }

    #[test]
    fn timeout_is_attributed_and_never_reported_as_success() {
        let v = UninstallVerdict::from_outcome(&CommandOutcome::timed_out(), "卸载程序");
        assert!(!v.ok && !v.needs_restart);
        assert!(v.detail.contains("超时"), "{}", v.detail);
        assert!(
            v.detail.contains(&UNINSTALL_TIMEOUT.as_secs().to_string()),
            "{}",
            v.detail
        );
    }

    #[test]
    fn user_cancelled_uac_is_distinguishable_from_failure() {
        let v = UninstallVerdict::from_outcome(&CommandOutcome::exit(1602), "PowerShell 提权卸载");
        assert!(!v.ok && v.cancelled);

        let v = UninstallVerdict::from_outcome(
            &CommandOutcome::exit(5).with_stderr("installer: access denied\n"),
            "PowerShell 提权卸载",
        );
        assert!(!v.ok && !v.cancelled);
        assert!(
            v.detail.contains('5') && v.detail.contains("access denied"),
            "{}",
            v.detail
        );

        let v = UninstallVerdict::from_outcome(&CommandOutcome::default(), "卸载程序");
        assert!(!v.ok && v.detail.contains("拿不到退出码"), "{}", v.detail);
    }

    /// 3010 之后不得再发第二次 msiexec（W-04 的实际症状）。
    #[cfg(windows)]
    #[test]
    fn msi_does_not_retry_after_reboot_required() {
        use crate::exec::{with_runner, ScriptedRunner};
        let runner = ScriptedRunner::new().on("msiexec", CommandOutcome::exit(3010));
        let (ok, detail, needs_restart) = with_runner(runner, || {
            crate::scanner::windows_apps::execute_msi_uninstall_detailed(
                "msiexec /x {11111111-2222-3333-4444-555555555555}",
            )
        });
        assert!(ok, "{detail}");
        assert!(needs_restart, "{detail}");
        assert!(detail.contains("重启"), "{detail}");
    }
}
