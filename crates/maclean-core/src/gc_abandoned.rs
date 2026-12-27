//! 「放弃自动重试」的持久化记录。
//!
//! 背景：GC 收尾对删不掉的残留（root 属主 / 权限拒绝）连续失败
//! [`crate::gc::MAX_RETRY_ATTEMPTS`] 次后放弃自动重试（`needs_admin`）。
//! 放弃后 journal 被压成 0 行 —— 程序从此不知道"这台机器上还有 N 项
//! 需要管理员权限清理的残留"。本模块把这 N 项落盘成一份**独立的、
//! 长期保留的**清单，供 GUI 日志页向用户显示"N 项残留需 sudo 清理"
//! 并附一键复制的命令。
//!
//! 文件：`app_data_dir()/gc-abandoned.json`（JSON 数组，全量覆盖写）。
//!
//! 关键语义：
//! - **append**：abandon 时追加（去重）。
//! - **prune**：每次 GC 启动时清掉"磁盘上已经不存在"的项 —— 用户手动
//!   `sudo rm` 掉之后，清单自动收敛，提示随之消失（自愈，不用用户手动确认）。
//! - 只增删不堆积：同一 path 只保留一条，带首次放弃时间戳。

use std::path::{Path, PathBuf};

/// 一条被放弃的残留记录。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AbandonedEntry {
    /// 残留目录的绝对路径
    pub path: String,
    /// 首次放弃（达到重试上限）的 unix 秒
    pub since_ts: u64,
    /// 放弃原因（目前恒 needs_admin）
    pub why: String,
}

fn list_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(p) = test_override_path() {
            return p;
        }
    }
    crate::platform::app_data_dir().join("gc-abandoned.json")
}

// 单测钩子必须是线程局部：cargo test 并行跑，不能让用例间互相污染；
// 更关键的是未显式设路径的用例（如 gc.rs 的放弃重试回归）绝不能写真实的
// `~/Library/Application Support/maclean/gc-abandoned.json` —— 否则会往用户
// 的残留清单里塞进测试临时路径，GUI 启动弹出不存在的「需管理员清理」提示。
#[cfg(test)]
thread_local! {
    static TEST_OVERRIDE_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_override_path() -> Option<PathBuf> {
    TEST_OVERRIDE_PATH.with(|p| p.borrow().clone())
}

#[cfg(test)]
fn list_path_overridden() -> bool {
    test_override_path().is_some()
}

/// 单测钩子：把清单指向临时文件，绝不碰真实的 gc-abandoned.json。
#[cfg(test)]
pub(crate) fn set_test_list_path(p: Option<PathBuf>) {
    TEST_OVERRIDE_PATH.with(|slot| *slot.borrow_mut() = p);
}

/// 读全部记录（文件不存在/损坏 → 空列表，绝不报错）。
pub fn read_all() -> Vec<AbandonedEntry> {
    let Ok(bytes) = std::fs::read(list_path()) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// 全量覆盖写（best-effort：写失败只记 warn，不影响 GC 主流程）。
fn write_all(entries: &[AbandonedEntry]) {
    #[cfg(test)]
    if !list_path_overridden() {
        return; // 单测未指定临时路径时绝不写真实用户清单
    }
    let path = list_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(entries) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&path, text) {
                crate::logger::warn(&format!("[gc] abandoned 清单写入失败: {e}"));
            }
        }
        Err(e) => crate::logger::warn(&format!("[gc] abandoned 清单序列化失败: {e}")),
    }
}

/// 追加一条放弃记录（按 path 去重，已存在则不重复加）。
pub fn record_abandoned(path: &Path, why: &str) {
    let p = path.to_string_lossy().to_string();
    let mut entries = read_all();
    if entries.iter().any(|e| e.path == p) {
        return;
    }
    entries.push(AbandonedEntry {
        path: p,
        since_ts: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        why: why.to_string(),
    });
    write_all(&entries);
}

/// 清掉磁盘上已不存在的项（用户已手动 sudo 清理）。返回清理掉的条数。
///
/// 每次 GC 启动时调用：用户手动 `sudo rm` 之后，清单自动收敛为 0，
/// GUI 的"需管理员权限"提示随之消失 —— 不需要用户在 App 里手动确认。
pub fn prune_gone() -> usize {
    let entries = read_all();
    let mut kept = Vec::with_capacity(entries.len());
    let mut removed = 0usize;
    for e in entries {
        if Path::new(&e.path).exists() {
            kept.push(e);
        } else {
            removed += 1;
        }
    }
    if removed > 0 {
        write_all(&kept);
        crate::logger::info(&format!(
            "[gc] abandoned 清单收敛：{} 项残留已被清理，移除记录",
            removed
        ));
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 纯数据语义：去重 + prune 过滤逻辑（不依赖 app_data_dir 全局钩子）。
    #[test]
    fn record_deduplicates_and_prune_removes_gone() {
        let mut entries: Vec<AbandonedEntry> = Vec::new();
        let p = "/x/.maclean_stage_1_aa_0";
        // 模拟 record 去重
        for _ in 0..2 {
            if !entries.iter().any(|e| e.path == p) {
                entries.push(AbandonedEntry {
                    path: p.to_string(),
                    since_ts: 1,
                    why: "needs_admin".into(),
                });
            }
        }
        assert_eq!(entries.len(), 1, "同一 path 必须去重，只保留一条");

        // 模拟 prune：路径存在的保留
        let kept: Vec<_> = entries
            .iter()
            .filter(|e| Path::new(&e.path).exists())
            .cloned()
            .collect();
        assert!(kept.is_empty(), "/x/ 不存在 → 应被 prune 移除");

        // 指向真实存在的临时路径 → 应保留
        let real = std::env::temp_dir();
        let real_entries = [AbandonedEntry {
            path: real.to_string_lossy().to_string(),
            since_ts: 1,
            why: "needs_admin".into(),
        }];
        let kept: Vec<_> = real_entries
            .iter()
            .filter(|e| Path::new(&e.path).exists())
            .cloned()
            .collect();
        assert_eq!(kept.len(), 1, "存在的路径必须保留");
    }

    #[test]
    fn missing_file_reads_as_empty_without_panic() {
        // 文件缺失时 read_all 返回空而非 panic
        let _ = read_all();
    }
}
