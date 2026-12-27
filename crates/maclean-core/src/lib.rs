//! # maclean-core
//!
//! maclean 的 UI 无关核心：扫描器、安全闸门（safety）、删除/提权执行（ops）、
//! 备份清单、启动项、系统优化、调度与跨平台抽象。
//!
//! - egui 壳（`maclean` bin）与 Tauri 壳（`maclean-tauri`）都只通过本 crate
//!   触达文件系统；
//! - **任何删除都必须经过 [`safety`] 闸门**，前端拿不到裸文件句柄；
//! - 本 crate 不依赖 egui / Web 技术，可在 CI / 容器中独立编译与测试。
//!
//! 阶段 0（2026-10）从原单 crate 抽取，行为与抽取前逐行一致。

pub mod app_protection;
pub mod atomic_write;
pub mod backup;
pub mod config;
pub(crate) mod container_tools;
pub mod design_tokens;
pub mod dir_analysis;
pub mod elevated_delete;
/// 子进程执行缝（T-003）：`CommandRunner` / `CommandOutcome` / 可注入超时。
/// 新代码一律走这里，便于 CI 用 `ScriptedRunner` 断言退出码与超时分支。
pub mod exec;
pub mod gc;
pub mod gc_abandoned;
pub mod i18n;
pub mod im_data;
pub mod logger;
pub mod ops;
pub mod platform;
pub mod provenance;
pub mod reg_tree;
pub mod rules;
pub mod safety;
pub mod scan_purpose;
pub mod scanner;
pub mod scheduler;
pub mod staging_journal;
pub mod uninstall_cmd;
pub mod uninstall_exit;

/// 编译进二进制的 core crate 版本。
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 构建时由 CI/发布脚本注入的源码 revision。
///
/// 不从运行时的 `.git` 目录读取：安装包通常不包含 Git 元数据。未注入时
/// 返回 `unknown`，诊断界面必须如实显示，不能用工作区版本冒充 commit。
pub const CORE_SOURCE_REVISION: &str = match option_env!("MACLEAN_CORE_GIT_COMMIT") {
    Some(value) if !value.is_empty() => value,
    _ => "unknown",
};

/// 诊断与发布核对使用的完整版本标识。
pub fn core_version_label() -> String {
    format!("{CORE_VERSION}+{CORE_SOURCE_REVISION}")
}

/// 写入扫描日志（用于追踪扫描进度，崩溃时定位问题）
///
/// 与 egui 壳 bin 中同名函数保持同一实现：core 内扫描器（如大文件扫描）
/// 通过本函数记录进度，Tauri 壳同样能在日志文件中看到完整轨迹。
pub fn log_scan_step(msg: &str) {
    logger::info(msg);
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn version_label_never_hides_missing_revision() {
        assert_eq!(CORE_VERSION, env!("CARGO_PKG_VERSION"));
        let label = core_version_label();
        assert!(label.starts_with(&format!("{CORE_VERSION}+")));
        let revision = label.split_once('+').expect("version separator").1;
        assert!(!revision.trim().is_empty());
        if option_env!("MACLEAN_CORE_GIT_COMMIT").is_none() {
            assert_eq!(revision, "unknown");
        }
    }
}
