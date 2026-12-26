//! 环境探测缝（T-003 / `docs/platform/TESTING.md` 第三节 S3+S4）。
//!
//! 两类"测试里永远为真/永远为假"的环境条件集中在这里：
//!
//! - [`Privilege`]（S3）：能不能弹管理员授权 / 是否已经是 root / 环境不允许。
//!   提权分支的**降级路径**是最容易出事、也最没人测的路径，必须可注入。
//! - [`ProcessProbe`]（S4）：哪些应用正在运行。没有它，"删运行中应用的数据目录
//!   要拦一下"（M-06 / T-014）只能靠真机手工验证。
//!
//! 两者都支持线程内覆盖，测试并行跑不会互相污染；也都能配合
//! [`crate::exec::with_runner`] 使用 —— 系统实现本身就经由 `exec` 调子进程，
//! 因此进程快照也可以被 `ScriptedRunner` 伪造。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::exec;

/// 提权能力：三种状态互斥，调用方必须显式处理 `Unavailable`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// 已经是 root（`geteuid() == 0`），无需授权。
    Root,
    /// 普通用户，但可以发起一次系统授权（osascript / UAC）。
    Prompt,
    /// 环境不允许弹授权（无 GUI 会话、被策略禁止、测试强制关闭）。
    Unavailable,
}

impl Privilege {
    /// 是否值得尝试提权动作：`Root` 直接可用，`Prompt` 值得试一次。
    pub fn can_attempt(self) -> bool {
        !matches!(self, Privilege::Unavailable)
    }
}

pub trait PrivilegeProbe: Send + Sync {
    fn state(&self) -> Privilege;
}

pub struct SystemPrivilege;

impl PrivilegeProbe for SystemPrivilege {
    fn state(&self) -> Privilege {
        // 显式关闭：计划任务 / 无人值守场景下不弹窗，直接判不可用。
        if std::env::var_os("MACLEAN_NO_PRIVILEGE_PROMPT").is_some() {
            return Privilege::Unavailable;
        }
        #[cfg(unix)]
        {
            if unsafe { libc::geteuid() } == 0 {
                return Privilege::Root;
            }
        }
        Privilege::Prompt
    }
}

thread_local! {
    static LOCAL_PRIVILEGE: std::cell::RefCell<Option<Arc<dyn PrivilegeProbe>>> =
        const { std::cell::RefCell::new(None) };
    static LOCAL_PROCESSES: std::cell::RefCell<Option<Arc<dyn ProcessProbe>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn privilege() -> Privilege {
    LOCAL_PRIVILEGE
        .with(|slot| slot.borrow().clone())
        .map(|probe| probe.state())
        .unwrap_or_else(|| SystemPrivilege.state())
}

/// 固定状态的探针（测试用）。
pub struct FixedPrivilege(pub Privilege);

impl PrivilegeProbe for FixedPrivilege {
    fn state(&self) -> Privilege {
        self.0
    }
}

pub fn with_privilege<T>(probe: impl PrivilegeProbe + 'static, f: impl FnOnce() -> T) -> T {
    let previous = LOCAL_PRIVILEGE.with(|slot| slot.replace(Some(Arc::new(probe))));
    let out = f();
    LOCAL_PRIVILEGE.with(|slot| {
        slot.replace(previous);
    });
    out
}

/// 运行中进程的快照来源。
pub trait ProcessProbe: Send + Sync {
    /// 返回可执行文件全路径的集合（小写、正斜杠归一后的形式不作要求，
    /// 匹配由调用方决定 —— 这里只保证"是 ps/tasklist 能看到的那份"）。
    fn running(&self) -> HashSet<String>;
}

/// 系统实现：macOS `ps -Ao comm=`，Windows `tasklist`。
///
/// 带 2 秒缓存：一次扫描会对成百上千个候选路径做"是否在运行"判断，
/// 每个都 fork 一次 `ps` 是不可接受的（原实现已经踩过这个坑）。
pub struct SystemProcess;

const SNAPSHOT_TTL: Duration = Duration::from_secs(2);

/// 进程快照缓存：(取快照的时刻, 归一化后的进程名集合)。
type SnapshotCache = OnceLock<Mutex<Option<(Instant, HashSet<String>)>>>;

static SNAPSHOT: SnapshotCache = OnceLock::new();

impl ProcessProbe for SystemProcess {
    fn running(&self) -> HashSet<String> {
        let cache = SNAPSHOT.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some((at, set)) = guard.as_ref() {
                if at.elapsed() < SNAPSHOT_TTL {
                    return set.clone();
                }
            }
        }
        let fresh = read_snapshot();
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((Instant::now(), fresh.clone()));
        }
        fresh
    }
}

/// 清掉进程快照缓存。
///
/// `SystemProcess` 有 2 秒 TTL 缓存；退出应用后需要立刻重新读取真实进程表时
/// 必须清掉，否则刚退出的应用仍会被判为运行中。
pub fn invalidate_process_cache() {
    if let Some(cache) = SNAPSHOT.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

/// 清掉进程快照缓存（仅测试用）。
///
/// `SystemProcess` 有 2 秒 TTL 缓存；同一个测试二进制里先跑的用例可能已经把
/// **真实**进程集合灌进缓存，让"伪造 ps 输出"的用例拿到脏数据而红/绿随机。
#[cfg(test)]
fn reset_snapshot_cache() {
    invalidate_process_cache();
}

fn read_snapshot() -> HashSet<String> {
    #[cfg(target_os = "macos")]
    {
        let out = exec::command("ps", &["-Ao", "comm="]);
        if !out.success() {
            return HashSet::new();
        }
        out.stdout_text()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }
    #[cfg(target_os = "windows")]
    {
        let out = exec::command("tasklist", &["/FO", "CSV", "/NH"]);
        if !out.success() {
            return HashSet::new();
        }
        // 每行形如 "chrome.exe","1234","Console","1","123,456 K"
        out.stdout_text()
            .lines()
            .filter_map(|line| line.split(',').next())
            .map(|name| name.trim_matches('"').to_string())
            .filter(|name| !name.is_empty())
            .collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        HashSet::new()
    }
}

/// 固定的进程集合（测试用）。
pub struct FixedProcesses(pub HashSet<String>);

impl FixedProcesses {
    pub fn of(items: &[&str]) -> Self {
        Self(items.iter().map(|s| s.to_string()).collect())
    }
}

impl ProcessProbe for FixedProcesses {
    fn running(&self) -> HashSet<String> {
        self.0.clone()
    }
}

/// 是否有测试注入了进程探针（`with_processes`）。
///
/// T-042 之后 macOS 的"应用是否在跑"优先走 NSWorkspace，那会把注入的
/// `FixedProcesses` 绕过去 —— 测试就再也伪造不出"某 App 正在运行"。
/// 有注入时一律走注入的探针，保证注入语义优先于平台快路径。
pub fn has_injected_processes() -> bool {
    LOCAL_PROCESSES.with(|slot| slot.borrow().is_some())
}

pub fn running_processes() -> HashSet<String> {
    LOCAL_PROCESSES
        .with(|slot| slot.borrow().clone())
        .map(|probe| probe.running())
        .unwrap_or_else(|| SystemProcess.running())
}

pub fn with_processes<T>(probe: impl ProcessProbe + 'static, f: impl FnOnce() -> T) -> T {
    let previous = LOCAL_PROCESSES.with(|slot| slot.replace(Some(Arc::new(probe))));
    let out = f();
    LOCAL_PROCESSES.with(|slot| {
        slot.replace(previous);
    });
    out
}

/// 常用判定：`path` 指向的可执行文件当前是否在运行。
///
/// 大小写不敏感 + 反斜杠归一：Windows 上 `C:\Program Files\X\X.exe` 与
/// `c:/program files/x/x.exe` 必须等价，否则保护会漏。
pub fn is_executable_running(path: &str) -> bool {
    let needle = path.replace('\\', "/").to_lowercase();
    if needle.is_empty() {
        return false;
    }
    running_processes()
        .iter()
        .any(|running| running.replace('\\', "/").to_lowercase() == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privilege_override_is_scoped_and_restored() {
        assert_ne!(privilege(), Privilege::Unavailable);
        with_privilege(FixedPrivilege(Privilege::Unavailable), || {
            assert_eq!(privilege(), Privilege::Unavailable);
            assert!(!privilege().can_attempt());
        });
        assert_ne!(privilege(), Privilege::Unavailable, "退出闭包后必须恢复");
    }

    #[test]
    fn ephemeral_privilege_states_are_explicit() {
        with_privilege(FixedPrivilege(Privilege::Root), || {
            assert!(privilege().can_attempt());
        });
        with_privilege(FixedPrivilege(Privilege::Prompt), || {
            assert!(privilege().can_attempt());
        });
    }

    #[test]
    fn running_process_lookup_is_case_and_separator_insensitive() {
        let probe = FixedProcesses::of(&[r"C:\Program Files\Demo\Demo.EXE"]);
        with_processes(probe, || {
            assert!(is_executable_running(r"c:/program files/demo/demo.exe"));
            assert!(!is_executable_running(
                "/Applications/Other.app/Contents/MacOS/Other"
            ));
        });
    }

    /// 系统实现本身经由 exec 调外部命令，所以可以用 `ScriptedRunner` 完整伪造，
    /// 不需要真的启动一个进程。
    ///
    /// 两个平台各写一份：解析格式完全不同（macOS `ps -Ao comm=` 每行一个路径，
    /// Windows `tasklist /FO CSV /NH` 每行 CSV 且内存字段自带逗号）。2026-12-08
    /// 首轮 Windows CI 就是在这里红的 —— 只按 macOS 格式断言，Windows 上必然失败。
    #[cfg(target_os = "macos")]
    #[test]
    fn process_snapshot_can_be_faked_through_the_command_seam() {
        reset_snapshot_cache();
        let runner = exec::ScriptedRunner::new().on(
            "ps -Ao comm=",
            exec::CommandOutcome::exit(0).with_stdout("/usr/sbin/x\n/a b/c\n"),
        );
        let set = exec::with_runner(runner, || SystemProcess.running());
        assert!(set.contains("/usr/sbin/x"));
        assert!(set.contains("/a b/c"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn process_snapshot_can_be_faked_through_the_command_seam() {
        reset_snapshot_cache();
        let runner = exec::ScriptedRunner::new().on(
            "tasklist /FO CSV /NH",
            exec::CommandOutcome::exit(0).with_stdout(
                "\"x.exe\",\"1234\",\"Console\",\"1\",\"123,456 K\"\n\
                 \"y.exe\",\"5678\",\"Services\",\"0\",\"2,048 K\"\n",
            ),
        );
        let set = exec::with_runner(runner, || SystemProcess.running());
        assert!(set.contains("x.exe"), "set = {set:?}");
        assert!(set.contains("y.exe"), "内存字段里的逗号不能被当成列分隔");
    }

    #[test]
    fn empty_snapshot_means_unknown_not_running() {
        with_processes(FixedProcesses::of(&[]), || {
            assert!(!is_executable_running(
                "/Applications/Anything.app/Contents/MacOS/Anything"
            ));
        });
    }
}
