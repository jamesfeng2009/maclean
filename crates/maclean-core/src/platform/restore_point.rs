//! T-035（W-11）：系统还原点的**结果分类**。
//!
//! 原来的实现把 `Checkpoint-Computer` 的失败统一压成 `failed: <stderr>`，
//! 用户在界面里只会看到一坨英文报错，而且"没建成"和"本来就不该建"混在一起：
//!
//! | 真实情况 | 旧行为 | 用户该看到什么 |
//! |---|---|---|
//! | 非管理员 | `failed: ...` | 需管理员：以管理员身份运行才能创建还原点 |
//! | 系统保护被关 | `failed: ...` | 系统还原已关闭：先在「系统属性 → 系统保护」里开启 |
//! | 24h 内已建过 | `failed: ...` | 24 小时内已创建过还原点，本次跳过 |
//! | 真失败 | `failed: ...` | 创建失败：<原因> |
//!
//! 关键约束：**任何一种情况都不能阻断清理流程**，只影响提示文案。
//! 分类逻辑是纯函数，因此能在开发机（macOS）上直接测，不需要 Windows 真机。

use serde::{Deserialize, Serialize};

/// 还原点创建结果
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RestorePointOutcome {
    /// 本次真的创建成功
    Created,
    /// 距上次创建不足 24h（系统限频），主动跳过
    SkippedRecent { last_secs_ago: u64 },
    /// 需要管理员权限
    NeedsAdmin,
    /// 系统保护 / 系统还原被关闭
    Disabled,
    /// 系统 24h 限频（非我们主动跳，而是 Windows 拒绝）
    Throttled,
    /// 其他失败（附原始 stderr 的首行，便于排查）
    Failed { reason: String },
}

impl RestorePointOutcome {
    /// 稳定错误码，供 UI / 日志 / 遥测按码分支（文案可以改，码不能改）
    pub fn code(&self) -> &'static str {
        match self {
            Self::Created => "E_RESTORE_OK",
            Self::SkippedRecent { .. } => "E_RESTORE_SKIPPED_RECENT",
            Self::NeedsAdmin => "E_RESTORE_NEEDS_ADMIN",
            Self::Disabled => "E_RESTORE_DISABLED",
            Self::Throttled => "E_RESTORE_THROTTLED",
            Self::Failed { .. } => "E_RESTORE_FAILED",
        }
    }

    /// 是否"这一轮可以继续清理"。
    ///
    /// 只有真正需要用户去处理的两种（需管理员 / 系统还原关闭）算"未就绪"，
    /// 但即便它们也**不阻断**清理 —— 由调用方决定要不要提示。
    pub fn created(&self) -> bool {
        matches!(
            self,
            Self::Created | Self::SkippedRecent { .. } | Self::Throttled
        )
    }

    /// 面向用户的说明（`lang_en = true` 用英文）
    pub fn message(&self, lang_en: bool) -> String {
        match self {
            Self::Created => {
                pick(lang_en, "已创建系统还原点", "System restore point created").into()
            }
            Self::SkippedRecent { last_secs_ago } => {
                let hours = last_secs_ago / 3600;
                if lang_en {
                    format!("Skipped: a restore point was created {hours}h ago (24h limit)")
                } else {
                    format!("跳过：{hours} 小时前刚创建过还原点（系统限 24 小时）")
                }
            }
            Self::NeedsAdmin => pick(
                lang_en,
                "需管理员：以管理员身份运行才能创建还原点",
                "Needs administrator: run as administrator to create a restore point",
            )
            .into(),
            Self::Disabled => pick(
                lang_en,
                "系统还原已关闭：先在「系统属性 → 系统保护」里开启",
                "System protection is off: enable it in System Properties → System Protection",
            )
            .into(),
            Self::Throttled => pick(
                lang_en,
                "24 小时内已创建过还原点，系统拒绝重复创建；本次清理继续",
                "Windows refused: a restore point already exists within 24h; cleanup continues",
            )
            .into(),
            Self::Failed { reason } => {
                if lang_en {
                    format!("Restore point failed: {reason}")
                } else {
                    format!("创建还原点失败：{reason}")
                }
            }
        }
    }
}

fn pick(lang_en: bool, zh: &'static str, en: &'static str) -> &'static str {
    if lang_en {
        en
    } else {
        zh
    }
}

/// 从 `Checkpoint-Computer` 的 stderr + 当前是否管理员，判断失败属于哪一类。
///
/// 只做**保守**归类：认不出的错误一律 `Failed`，绝不把失败说成成功。
pub fn classify_checkpoint_failure(stderr: &str, is_admin: bool) -> RestorePointOutcome {
    let s = stderr.to_ascii_lowercase();

    if !is_admin {
        // 非管理员跑 Checkpoint-Computer 会报 "requires elevation"/"拒绝访问" 之类，
        // 直接按身份判，避免依赖本地化文案
        return RestorePointOutcome::NeedsAdmin;
    }

    // 0x80070422 = 服务被禁用（SRService / VSS 被关）
    // 0x8004230F = VSS 写入器问题；0x80070005 = 拒绝访问
    let disabled_markers = [
        "system protection is disabled",
        "system restore is disabled",
        "系统保护已关闭",
        "系统还原已关闭",
        "0x80070422",
        "service_disabled",
        "the service cannot be started",
    ];
    if disabled_markers.iter().any(|m| s.contains(m)) {
        return RestorePointOutcome::Disabled;
    }

    let admin_markers = [
        "requires elevation",
        "access is denied",
        "0x80070005",
        "拒绝访问",
    ];
    if admin_markers.iter().any(|m| s.contains(m)) {
        return RestorePointOutcome::NeedsAdmin;
    }

    let throttle_markers = [
        "24 hours",
        "24 小时",
        "0x800423f2", // VSS_E_MAXIMUM_NUMBER_OF_SHADOW_COPIES_REACHED
        "already been created",
        "已被创建",
    ];
    if throttle_markers.iter().any(|m| s.contains(m)) {
        return RestorePointOutcome::Throttled;
    }

    let first = stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unknown")
        .to_string();
    RestorePointOutcome::Failed { reason: first }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_admin_is_classified_as_needs_admin_regardless_of_wording() {
        // 本地化文案千变万化，身份是更可靠的判据
        let o = classify_checkpoint_failure("随便什么中文报错", false);
        assert_eq!(o, RestorePointOutcome::NeedsAdmin);
        assert_eq!(o.code(), "E_RESTORE_NEEDS_ADMIN");
        assert!(!o.created());
        assert!(o.message(false).contains("管理员"));
        assert!(o.message(true).to_lowercase().contains("administrator"));
    }

    #[test]
    fn disabled_system_protection_is_its_own_outcome() {
        for stderr in [
            "System protection is disabled.",
            "系统保护已关闭。",
            "Checkpoint-Computer : ... (0x80070422)",
        ] {
            let o = classify_checkpoint_failure(stderr, true);
            assert_eq!(o, RestorePointOutcome::Disabled, "输入: {stderr}");
            assert!(o.message(false).contains("系统还原已关闭"));
            assert!(o.message(true).contains("System Protection"));
        }
    }

    #[test]
    fn throttle_from_windows_is_not_reported_as_failure() {
        for stderr in [
            "A restore point has already been created in the last 24 hours.",
            "错误 0x800423F2",
            "系统还原点已在 24 小时内创建",
        ] {
            let o = classify_checkpoint_failure(stderr, true);
            assert_eq!(o, RestorePointOutcome::Throttled, "输入: {stderr}");
            // 限频属于「本轮不需要再建」，不能当失败阻断清理
            assert!(o.created(), "受限频必须允许继续清理");
            assert!(o.message(false).contains("继续"));
        }
    }

    #[test]
    fn unknown_error_keeps_the_first_stderr_line_and_is_never_success() {
        let o = classify_checkpoint_failure("\n  VSS 写入器超时  \n第二行不该出现", true);
        assert_eq!(o.code(), "E_RESTORE_FAILED");
        assert!(!o.created());
        match &o {
            RestorePointOutcome::Failed { reason } => {
                assert_eq!(reason, "VSS 写入器超时");
                assert!(!reason.contains("第二行"));
            }
            other => panic!("应为 Failed，实际 {other:?}"),
        }
        // 空 stderr 也要给出可读原因，而不是空串
        match classify_checkpoint_failure("", true) {
            RestorePointOutcome::Failed { reason } => assert_eq!(reason, "unknown"),
            other => panic!("应为 Failed，实际 {other:?}"),
        }
    }

    #[test]
    fn admin_access_denied_is_needs_admin_not_generic_failure() {
        for stderr in [
            "Access is denied.",
            "拒绝访问。",
            "This operation requires elevation.",
        ] {
            assert_eq!(
                classify_checkpoint_failure(stderr, true),
                RestorePointOutcome::NeedsAdmin,
                "输入: {stderr}"
            );
        }
    }
}
