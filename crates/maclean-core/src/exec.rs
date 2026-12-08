//! 子进程执行缝（T-003 / `docs/platform/TESTING.md` 第三节 S1+S2）。
//!
//! ## 问题
//!
//! 仓库里有 124 处 `Command::new(...)`。它们直接决定产品行为（卸载、提权、
//! 系统维护、磁盘容量），但**没有任何注入点** —— 于是"退出码 3010 应视为成功"
//! "超时后要终止并归因"这类分支只能靠人工点一遍，CI 里无法断言。
//!
//! ## 做法
//!
//! 把「执行」抽成 [`CommandRunner`]，把「结果」抽成 [`CommandOutcome`]：
//!
//! - 生产路径走 [`SystemRunner`]（std::process + 超时 + 双向管道，行为与改造前一致）；
//! - 测试用 [`ScriptedRunner`] 或 [`with_runner`] 注入固定的 stdout/stderr/退出码/超时标记；
//! - 语义判定（成功 / 需重启 / 用户取消）集中在 [`CommandOutcome`] 的方法上，
//!   这样"同一条判定"在生产和测试里走的是同一份代码。
//!
//! ## 迁移策略
//!
//! 不要求一次改完 124 处。按 `TESTING.md` 的清单逐批迁移，**未迁移的调用保持
//! 原样**，因此本模块的引入对现有行为零影响（见 `system_runner_matches_std_process`）。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// 一次命令调用的描述。刻意只保留 program + args：
/// 需要环境变量或工作目录的调用点极少，真需要时再加，不做通用进程库。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    /// 单次调用超时；`None` 表示用 [`command_timeout`] 的默认值。
    ///
    /// 存在的理由：卸载器这类"用户机器上千奇百怪、可能挂死"的调用需要比
    /// 查询类命令更长的窗口（180s），而 `df`/`ps` 这类查询必须很快放弃。
    pub timeout: Option<Duration>,
}

impl CommandSpec {
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            timeout: None,
        }
    }

    /// 覆盖本次调用的超时。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// 一次命令调用的结果。
///
/// `timed_out` 与 `status` 是**正交**的：超时被杀时 `status` 可能是 `None`
/// （拿不到退出码）或被杀信号对应的值，调用方必须显式判 `timed_out`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

impl CommandOutcome {
    /// 构造一个"正常结束、退出码为 `code`"的结果（测试与兜底用）。
    pub fn exit(code: i32) -> Self {
        Self {
            status: Some(code),
            ..Default::default()
        }
    }

    pub fn with_stdout(mut self, text: impl AsRef<[u8]>) -> Self {
        self.stdout = text.as_ref().to_vec();
        self
    }

    pub fn with_stderr(mut self, text: impl AsRef<[u8]>) -> Self {
        self.stderr = text.as_ref().to_vec();
        self
    }

    pub fn timed_out() -> Self {
        Self {
            timed_out: true,
            ..Default::default()
        }
    }

    /// 严格成功：拿到退出码 0 且没有超时。
    pub fn success(&self) -> bool {
        !self.timed_out && self.status == Some(0)
    }

    /// Windows 安装器语义：`3010` / `1641` 表示"成功但需重启"。
    ///
    /// 旧代码用 `status.success()` 判，这两个码会被当成失败，进而触发一次
    /// 多余的提权重试（W-04）。
    pub fn is_success_or_reboot(&self) -> bool {
        if self.timed_out {
            return false;
        }
        matches!(self.status, Some(0) | Some(3010) | Some(1641))
    }

    /// AppleScript 用户取消：`osascript` 以 `-128` 表示 "User canceled"。
    ///
    /// 取消不是失败 —— 文案与日志必须区分，否则用户会以为工具坏了。
    pub fn is_user_cancelled(&self) -> bool {
        if self.status == Some(-128) {
            return true;
        }
        let combined = format!("{}{}", self.stderr_text(), self.stdout_text());
        combined.contains("-128") || combined.contains("User canceled")
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).to_string()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).to_string()
    }

    /// 失败归因用：把 stderr 归一成小写，便于调用方匹配关键字。
    pub fn stderr_lower(&self) -> String {
        self.stderr_text().to_lowercase()
    }
}

/// 执行器抽象。要求 `Send + Sync`：扫描链路会在 rayon / scoped thread 里调用。
pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &CommandSpec) -> CommandOutcome;
}

/// 生产实现：`std::process::Command` + 超时强杀。
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> CommandOutcome {
        let timeout = match spec.timeout {
            Some(t) => t,
            None => command_timeout(),
        };
        run_with_timeout(spec, timeout)
    }
}

/// 测试/脚本实现：按 "program 前 N 个参数" 匹配固定结果。
///
/// 之所以按前缀匹配而不是精确匹配：调用点的参数里常带路径（每次测试都不同），
/// 断言只关心 "powershell / reg / osascript" 这一层。
#[derive(Default)]
pub struct ScriptedRunner {
    rules: Vec<(String, CommandOutcome)>,
    /// 没有命中任何规则的调用结果是这个（默认"退出码 1"，避免测试悄悄成功）。
    fallback: Option<CommandOutcome>,
}

impl ScriptedRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// 命中条件：`format!("{program} {args...}")` 以 `prefix` 开头。
    pub fn on(mut self, prefix: impl Into<String>, outcome: CommandOutcome) -> Self {
        self.rules.push((prefix.into(), outcome));
        self
    }

    pub fn fallback(mut self, outcome: CommandOutcome) -> Self {
        self.fallback = Some(outcome);
        self
    }

    fn lookup(&self, spec: &CommandSpec) -> CommandOutcome {
        let joined = if spec.args.is_empty() {
            spec.program.clone()
        } else {
            format!("{} {}", spec.program, spec.args.join(" "))
        };
        for (prefix, outcome) in &self.rules {
            if joined.starts_with(prefix.as_str()) {
                return outcome.clone();
            }
        }
        self.fallback
            .clone()
            .unwrap_or_else(|| CommandOutcome::exit(1).with_stderr("scripted: no rule matched"))
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, spec: &CommandSpec) -> CommandOutcome {
        self.lookup(spec)
    }
}

/// 默认超时。测试可用 `MACLEAN_TEST_TIMEOUT_MS` 覆盖（S2），
/// 否则"验证 180s 超时"这件事没人会真跑。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

pub fn command_timeout() -> Duration {
    timeout_from(std::env::var("MACLEAN_TEST_TIMEOUT_MS").ok().as_deref())
}

/// 纯函数形式，便于单测 —— 不去改进程级环境变量（会污染并行测试）。
fn timeout_from(raw: Option<&str>) -> Duration {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.max(1)))
        .unwrap_or(DEFAULT_TIMEOUT)
}

static GLOBAL_RUNNER: OnceLock<Arc<dyn CommandRunner>> = OnceLock::new();

fn global_runner() -> Arc<dyn CommandRunner> {
    GLOBAL_RUNNER.get_or_init(|| Arc::new(SystemRunner)).clone()
}

thread_local! {
    /// 线程内覆盖：比全局安装安全，测试并行跑不会互相污染。
    static LOCAL_RUNNER: std::cell::RefCell<Option<Arc<dyn CommandRunner>>> =
        const { std::cell::RefCell::new(None) };
}

/// 当前生效的执行器（线程内覆盖优先）。
pub fn runner() -> Arc<dyn CommandRunner> {
    LOCAL_RUNNER
        .with(|slot| slot.borrow().clone())
        .unwrap_or_else(global_runner)
}

/// 在闭包内临时替换执行器，退出时恢复。
///
/// 只影响**当前线程**：`command()` 内部会开线程读管道，但调度决策都在调用线程，
/// 所以单元测试是可预测的。跨线程（rayon）场景请在任务入口处先取 `runner()`。
pub fn with_runner<T>(runner: impl CommandRunner + 'static, f: impl FnOnce() -> T) -> T {
    let previous = LOCAL_RUNNER.with(|slot| slot.replace(Some(Arc::new(runner))));
    let out = f();
    LOCAL_RUNNER.with(|slot| {
        slot.replace(previous);
    });
    out
}

/// 带显式上限的执行入口：测试直接调它，避免依赖环境变量。
pub(crate) fn run_with_timeout(spec: &CommandSpec, limit: Duration) -> CommandOutcome {
    let mut child = match Command::new(&spec.program)
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            // 启动失败与"命令跑了但失败"必须区分：前者多半是命令不存在/无权限，
            // 调用方据此给出可执行提示，而不是"未知错误"。
            return CommandOutcome::exit(127)
                .with_stderr(format!("无法启动 {}: {e}", spec.program));
        }
    };

    // 管道必须由独立线程抽干，否则子进程写满 64KB 缓冲后会阻塞在 write 上，
    // 主线程却在等 try_wait —— 双方互等，超时也救不回来。
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.code().unwrap_or(-1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    // 超时被杀时子进程可能还留着孙进程持有管道；join 前给它一个短窗口，
    // 不为了极端情况把调用方挂死。
    let stdout = join_with_grace(out_handle);
    let stderr = join_with_grace(err_handle);

    CommandOutcome {
        status,
        stdout,
        stderr,
        timed_out,
    }
}

fn join_with_grace<T>(handle: std::thread::JoinHandle<T>) -> T
where
    T: Send + 'static + Default,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(handle.join().ok());
    });
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(Some(value)) => value,
        _ => T::default(),
    }
}

/// 便捷执行：`command("df", ["-k", "/"])`。
pub fn command(program: impl Into<String>, args: &[&str]) -> CommandOutcome {
    runner().run(&CommandSpec::new(program, args.iter().copied()))
}

/// 带自定义超时的执行（卸载器这类慢且可能挂死的调用）。
pub fn command_with_timeout(
    program: impl Into<String>,
    args: &[&str],
    timeout: Duration,
) -> CommandOutcome {
    runner().run(&CommandSpec::new(program, args.iter().copied()).with_timeout(timeout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripted_runner_treats_reboot_required_as_success() {
        // W-04 的根因：3010 曾被 status.success() 判成失败，于是多跑一次提权卸载。
        let runner = ScriptedRunner::new().on("msiexec", CommandOutcome::exit(3010));
        let out = with_runner(runner, || command("msiexec", &["/x", "a.msi", "/qn"]));
        assert!(out.is_success_or_reboot());
        assert!(!out.success(), "3010 不是严格成功");
    }

    #[test]
    fn scripted_runner_exposes_timeout_as_orthogonal_flag() {
        let runner = ScriptedRunner::new().on("purge", CommandOutcome::timed_out());
        let out = with_runner(runner, || command("purge", &[]));
        assert!(out.timed_out);
        assert!(!out.success());
        assert!(!out.is_success_or_reboot());
        assert_eq!(out.status, None);
    }

    #[test]
    fn scripted_runner_detects_osascript_user_cancel() {
        // 用户取消不是失败：文案与日志必须能区分，否则用户以为工具坏了。
        let runner = ScriptedRunner::new().on(
            "osascript",
            CommandOutcome::exit(1).with_stderr("execution error: User canceled. (-128)"),
        );
        let out = with_runner(runner, || command("osascript", &["-e", "..."]));
        assert!(out.is_user_cancelled());
        assert!(!out.success());
    }

    #[test]
    fn scripted_runner_falls_back_instead_of_silently_succeeding() {
        let out = with_runner(ScriptedRunner::new(), || command("whatever", &[]));
        assert_eq!(out.status, Some(1));
        assert!(!out.success(), "未命中的调用必须默认失败，不能假绿");
    }

    #[test]
    fn system_runner_enforces_timeout_and_kills_child() {
        // 用真实的 sleep 验证强杀：上限 300ms，断言整体不超 3s（防挂死）。
        let started = Instant::now();
        let out = run_with_timeout(
            &CommandSpec::new("sleep", ["5"]),
            Duration::from_millis(300),
        );
        assert!(out.timed_out, "超时未标记");
        assert!(started.elapsed() < Duration::from_secs(3), "未能强杀子进程");
    }

    #[test]
    fn timeout_override_is_parsed_without_touching_the_environment() {
        assert_eq!(timeout_from(Some("300")), Duration::from_millis(300));
        assert_eq!(
            timeout_from(Some("0")),
            Duration::from_millis(1),
            "0 会被夹到 1ms"
        );
        assert_eq!(timeout_from(Some("  ")), DEFAULT_TIMEOUT);
        assert_eq!(timeout_from(Some("abc")), DEFAULT_TIMEOUT);
        assert_eq!(timeout_from(None), DEFAULT_TIMEOUT);
    }

    #[test]
    fn system_runner_matches_std_process() {
        // 金丝雀：替换执行器后行为必须与改造前一致（否则"迁移"就是引入回归）。
        let out = SystemRunner.run(&CommandSpec::new("printf", ["hello"]));
        assert_eq!(out.status, Some(0));
        assert_eq!(out.stdout, b"hello");
        assert!(!out.timed_out);
    }

    #[test]
    fn missing_program_is_reported_not_panicking() {
        let out = SystemRunner.run(&CommandSpec::new(
            "maclean-definitely-not-a-command",
            [] as [&str; 0],
        ));
        assert_eq!(out.status, Some(127));
        assert!(out.stderr_text().contains("无法启动"));
    }
}
