//! C-3 · 定时清理
//!
//! # 缺口
//!
//! 此前没有任何定时能力：想定期清理只能自己记得打开应用点一遍。
//! 清理工具的价值恰恰在于"不用记得"。
//!
//! # 两条腿
//!
//! 1. **应用内**：启动时和运行时定期检查，到期就跑一次安全清理。
//!    覆盖"应用开着"的情况。
//! 2. **系统级**：launchd（macOS）/ 任务计划（Windows）注册一个周期性任务。
//!    覆盖"应用没开"的情况 —— 这才是定时清理的主场景，
//!    否则"定时"只在你恰好打开了应用时才成立。
//!
//! # 钟点：交给系统调度器，不自己算时区
//!
//! 早期版本只有"每 N 天"，没有钟点 —— 用户无法预期它什么时候跑。
//! M-F10 补上 `schedule_hour`（本地时间 0-23），但**本地时区换算不自己做**：
//! - macOS 用 `StartCalendarInterval`（launchd 按系统本地时区解释 Hour/Minute）
//! - Windows 用 `schtasks /st HH:00`（同样按本地时间）
//!
//! 我们只负责"N 天到没到"这一层（`--only-if-due` + `is_due`）。两件事分开：
//! 系统管"每天几点叫我"，我们管"叫了之后今天该不该真清"。这样既不用引
//! chrono，也不会出现"自己算的时区比系统错一小时"。
//!
//! # 平台无关
//!
//! 到期判定与命令构造都是纯函数，不加 cfg；真正 spawn 进程的几行才分平台。

use std::path::PathBuf;

/// 可选的清理间隔（天）
///
/// 只给三档：太少选择没用，太多选择是噪音。其它值一律夹到最近的合法档。
pub const INTERVAL_OPTIONS: [u32; 3] = [1, 7, 30];

/// 归一化间隔：把任意输入夹到合法档位
///
/// 配置文件是手写的 JSON，不夹一下会出现 "间隔 0 天" 这种每帧都触发的怪物。
pub fn normalize_interval_days(days: u32) -> u32 {
    INTERVAL_OPTIONS
        .iter()
        .copied()
        .min_by_key(|d| days.abs_diff(*d))
        .unwrap_or(7)
}

/// 是否到期（纯函数）
///
/// - 未开启 → 永不触发
/// - 从未跑过（last_run == 0）→ 立即跑一次。这是"开启即生效"的意图，
///   用户设了定时不该等 N 天才看到它工作。
/// - 时钟回拨（now < last_run）→ 不跑。回拨后 `now - last_run` 会下溢，
///   在 release 下 saturating 成 0，在 debug 下直接 panic。
pub fn is_due(enabled: bool, interval_days: u32, last_run: u64, now: u64) -> bool {
    if !enabled {
        return false;
    }
    if last_run == 0 {
        return true;
    }
    let Some(elapsed) = now.checked_sub(last_run) else {
        return false;
    };
    elapsed >= interval_days as u64 * 86_400
}

/// launchd 任务标签
///
/// 旧版本用的是 `men.sunge.maclean.cleanup`（反向域名不是我们的域名）。
/// 安装/卸载时会一并清理旧标签，避免升级后留下两个任务同时跑。
pub const LAUNCHD_LABEL: &str = "app.maclean.cleanup";

/// 旧版 launchd 任务标签（仅用于升级清理）
pub const LEGACY_LAUNCHD_LABEL: &str = "men.sunge.maclean.cleanup";

fn launchd_agents_dir() -> PathBuf {
    crate::platform::home_dir()
        .join("Library")
        .join("LaunchAgents")
}

/// launchd plist 路径
pub fn launchd_plist_path() -> PathBuf {
    launchd_agents_dir().join(format!("{}.plist", LAUNCHD_LABEL))
}

/// 旧版 plist 路径（升级时删除）
pub fn legacy_launchd_plist_path() -> PathBuf {
    launchd_agents_dir().join(format!("{}.plist", LEGACY_LAUNCHD_LABEL))
}

/// T-034：从 `schtasks /query /tn X /fo LIST /v` 的输出里取出「Task To Run」。
///
/// 旧实现只看命令成功与否，于是"任务表里那条记录指向一个**已经不存在的旧路径**"
/// 会被当成"已注册"。升级换了安装目录之后，任务每天照常"成功"启动，清理一次没做。
///
/// 输出是本地化的（中文系统是「要运行的任务:」），所以不按标签文本匹配，
/// 而是按"值的形状"取：第一个冒号之后的、以 `.exe` 结尾的那一段。
/// 认不出来返回 `None` —— 调用方要退化成"只看命令成功"，不能因为解析失败就说没注册。
pub fn parse_task_to_run(query_list_verbose: &str) -> Option<String> {
    for line in query_list_verbose.lines() {
        let Some((_key, val)) = line.split_once(':') else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        // 带引号：取引号内；不带引号：截到 .exe 为止（后面可能跟着参数）
        let candidate = if let Some(rest) = val.strip_prefix('"') {
            match rest.find('"') {
                Some(end) => rest[..end].to_string(),
                None => rest.to_string(),
            }
        } else {
            let lower = val.to_ascii_lowercase();
            match lower.find(".exe") {
                Some(pos) => val[..pos + 4].to_string(),
                None => continue,
            }
        };
        if candidate.to_ascii_lowercase().ends_with(".exe") {
            return Some(candidate);
        }
    }
    None
}

/// 计划任务里记的 exe 是否就是**当前**这个 exe
///
/// 归一化掉大小写、斜杠方向、`\\?\` 前缀与首尾引号后做**全路径**比较：
/// 只比文件名会让"装在 C:\A 的旧版 vs 装在 D:\B 的新版"误判为同一个。
pub fn task_to_run_matches_exe(task_to_run: &str, current_exe: &std::path::Path) -> bool {
    fn norm(s: &str) -> String {
        let s = s.trim().trim_matches('"');
        let s = s.strip_prefix(r"\\?\").unwrap_or(s);
        s.replace('/', "\\").to_ascii_lowercase()
    }
    norm(task_to_run) == norm(&current_exe.to_string_lossy())
}

/// 定时任务是否真的注册在系统里
///
/// `config.json` 里的 `schedule_enabled=true` 只代表开关被打开过：plist 被删、
/// 任务被 bootout，或配置来自另一台机器时，任务并不会执行。状态展示必须区分
/// "配置已开启"和"系统里确实有任务"，否则会误报成功。
pub fn is_registered() -> bool {
    #[cfg(target_os = "macos")]
    {
        if !launchd_plist_path().exists() {
            return false;
        }
        std::process::Command::new("launchctl")
            .arg("list")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(LAUNCHD_LABEL))
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        let out = std::process::Command::new("schtasks")
            .args(["/query", "/tn", WINDOWS_TASK_NAME, "/fo", "LIST", "/v"])
            .output();
        let Ok(o) = out else { return false };
        if !o.status.success() {
            return false;
        }
        // T-034：任务存在还不够，还要看它指向的 exe 是不是当前这个
        let text = String::from_utf8_lossy(&o.stdout).to_string();
        let current = std::env::current_exe().ok();
        match (parse_task_to_run(&text), current) {
            (Some(run), Some(exe)) if !task_to_run_matches_exe(&run, &exe) => {
                crate::logger::warn(&format!(
                    "计划任务指向的可执行文件已失效：任务里是 {}，当前是 {}",
                    run,
                    exe.display()
                ));
                false
            }
            _ => true,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// 定时任务日志路径（launchd 的 stdout/stderr 落这里）
pub fn schedule_log_path() -> PathBuf {
    crate::logger::log_dir().join("schedule.log")
}

/// 定时任务日志轮转阈值（5 MB）
const SCHEDULE_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// 轮转定时任务日志
///
/// launchd 的 stdout/stderr 直接 append 到同一个文件，不轮转的话它会
/// 无限增长。超过阈值就改名为 `schedule.log.1`（只保留一份旧日志）。
/// 返回是否发生了轮转。
pub fn rotate_log_if_needed() -> bool {
    let log = schedule_log_path();
    let Ok(meta) = std::fs::metadata(&log) else {
        return false;
    };
    if meta.len() < SCHEDULE_LOG_MAX_BYTES {
        return false;
    }
    let rotated = log.with_extension("log.1");
    let _ = std::fs::remove_file(&rotated);
    std::fs::rename(&log, &rotated).is_ok()
}

/// G-07：XML 文本节点转义（`& < > " '`）。
///
/// exe 路径或日志目录里含 `&`/`<`/`>` 时，未转义的 plist 会被 launchd
/// 判为非法 XML，定时任务静默注册不上；`&` 必须最先替换，否则会把后面
/// 生成的实体里的 `&` 又转义一次。
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// T-045：决定定时任务里写哪个可执行文件。
///
/// 问题背景：GUI 壳（Tauri / egui）注册定时任务时，`current_exe()` 拿到的是
/// GUI 二进制。它在无人值守的 launchd / 计划任务里启动后只弹一个窗口（或无窗口），
/// 清理根本没跑 —— 定时任务"注册成功但从不干活"，属于最难发现的一类静默失效。
///
/// 规则：
/// - 显式给了路径：必须存在，否则**注册即失败**（不写一个指向空文件的计划任务）
/// - 没给：退回 `current_exe()`（CLI / 旧行为）
/// - 两者都没有：兜底成裸名（找不到就算了，反正系统会报错）
///
/// `exists` 作为入参注入，测试才能在不造真文件的情况下验证三种分支。
pub fn resolve_schedule_exe(
    explicit: Option<&std::path::Path>,
    current: Option<&std::path::Path>,
    exists: &dyn Fn(&std::path::Path) -> bool,
) -> Result<String, String> {
    if let Some(p) = explicit {
        if !exists(p) {
            return Err(format!("指定的可执行文件不存在: {}", p.display()));
        }
        return Ok(p.to_string_lossy().to_string());
    }
    if let Some(p) = current {
        if exists(p) {
            return Ok(p.to_string_lossy().to_string());
        }
        return Ok(p.to_string_lossy().to_string());
    }
    Err("无法确定清理程序路径：请用 --exe 指定".to_string())
}

/// 生成 launchd plist（G-07 纯函数：exe 与日志路径由入参传入）
///
/// `StartInterval` 按秒计。`RunAtLoad` 开 + `--only-if-due`：登录时补跑
/// 一次错过的清理（机器关机/休眠错过定时点时，launchd 不会补），
/// 但命令自己会先判断是否真的到期，未到期直接退出，不会每次登录都清。
pub fn launchd_plist_for(interval_days: u32, exe: &str, log: &str) -> String {
    launchd_plist_at(interval_days, None, exe, log)
}

/// 生成 launchd plist（可指定钟点）
///
/// `hour = Some(h)` 时用 `StartCalendarInterval`（每天 h:00 触发一次），
/// 由 `--only-if-due` 决定当天是否真清；`None` 时退回 `StartInterval`
/// （每 N 天固定间隔）。两种模式都保留 `RunAtLoad`，用于补跑错过的窗口。
pub fn launchd_plist_at(interval_days: u32, hour: Option<u8>, exe: &str, log: &str) -> String {
    let schedule = match hour {
        Some(h) => format!(
            "    <key>StartCalendarInterval</key>\n    <dict>\n        <key>Hour</key>\n        <integer>{}</integer>\n        <key>Minute</key>\n        <integer>0</integer>\n    </dict>\n",
            h.min(23)
        ),
        None => format!("    <key>StartInterval</key>\n    <integer>{}</integer>\n", interval_days as u64 * 86_400),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>clean</string>
        <string>--safe-only</string>
        <string>--scheduled</string>
        <string>--only-if-due</string>
    </array>
{schedule}    <key>RunAtLoad</key>
    <true/>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(LAUNCHD_LABEL),
        exe = xml_escape(exe),
        schedule = schedule,
        log = xml_escape(log),
    )
}

/// 生成 launchd plist（使用真实日志路径的生产包装）
pub fn launchd_plist(interval_days: u32, exe: &str) -> String {
    launchd_plist_at(
        interval_days,
        None,
        exe,
        &schedule_log_path().to_string_lossy(),
    )
}

/// Windows 计划任务名（create / query / delete 三处共用一个常量）
///
/// 三处各写一遍字符串时，改一处漏一处 = "注册成功但 `is_registered()` 恒 false"，
/// 或"注销删的是不存在的任务"。抽常量而不是靠人眼对齐。
pub const WINDOWS_TASK_NAME: &str = "MacleanCleanup";

/// Windows 任务计划程序：`schtasks /create` 的参数（纯函数）
///
/// `#[cfg_attr]` 说明：这个函数只在 Windows 构建里被调用，但刻意不在函数上
/// 加 cfg —— 加了的话 macOS 开发机上整段不编译，`/sc daily /mo N` 拼错也
/// 没人会发现。允许它在非 Windows 构建里"未使用"，换来的测试覆盖是值的。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn schtasks_create_args(interval_days: u32, exe: &str) -> Vec<String> {
    schtasks_create_args_at(interval_days, None, exe)
}

/// Windows 任务计划参数（可指定钟点）
///
/// `/st HH:00` 决定"几点跑"，`/mo N` 决定"隔几天跑"；两者组合出
/// "每 N 天的 HH:00"。未指定钟点时**不加 `/st`**，让系统按默认时间，
/// 而不是我们编一个 02:00 出来。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn schtasks_create_args_at(interval_days: u32, hour: Option<u8>, exe: &str) -> Vec<String> {
    let mut args = vec![
        "/create".to_string(),
        "/f".to_string(),
        "/tn".to_string(),
        WINDOWS_TASK_NAME.to_string(),
        "/sc".to_string(),
        "daily".to_string(),
        "/mo".to_string(),
        interval_days.to_string(),
        "/tr".to_string(),
        // 必须带 --scheduled：schtasks 是非交互环境，缺少它 CLI 会以
        // 退出码 4（需要确认）直接退出，定时清理永远不会落盘 last_run。
        // --only-if-due 让登录补偿执行时先判断是否真的到期。
        format!("\"{}\" clean --safe-only --scheduled --only-if-due", exe),
        // W-21：清理要删 Program Files / 系统缓存，任务必须以最高权限运行，
        // 否则每次都在"拒绝访问"上失败，而且失败是静默的（用户只看到空间没变）。
        "/rl".to_string(),
        "HIGHEST".to_string(),
    ];
    if let Some(h) = hour {
        args.push("/st".to_string());
        args.push(format!("{:02}:00", h.min(23)));
    }
    args
}

/// 卸载系统定时任务的命令（纯函数，返回 (program, args)）
///
/// macOS 用 `launchctl bootout`（现代接口，`unload` 已废弃）；Windows 用
/// `schtasks /delete`。完整的 macOS 卸载（含旧标签与 plist 文件清理）见
/// [`uninstall`]。
pub fn uninstall_command() -> (String, Vec<String>) {
    #[cfg(target_os = "macos")]
    {
        (
            "launchctl".to_string(),
            macos_bootout_args(LAUNCHD_LABEL, &launchd_plist_path()),
        )
    }
    #[cfg(target_os = "windows")]
    {
        (
            "schtasks".to_string(),
            vec![
                "/delete".to_string(),
                "/f".to_string(),
                "/tn".to_string(),
                WINDOWS_TASK_NAME.to_string(),
            ],
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        (String::new(), Vec::new())
    }
}

/// macOS `launchctl bootout gui/<uid> <plist>` 参数
#[cfg(target_os = "macos")]
fn macos_bootout_args(label: &str, plist: &std::path::Path) -> Vec<String> {
    let uid = unsafe { libc::getuid() };
    vec![
        "bootout".to_string(),
        format!("gui/{}/{}", uid, label),
        plist.to_string_lossy().to_string(),
    ]
}

/// 卸载系统定时任务
///
/// macOS：先 bootout 当前标签与旧标签（升级清理），再删除对应的 plist 文件。
/// 任何一步失败都继续尝试下一步，最后把第一个错误返回给调用方 ——
/// 不能因为旧任务不存在就报"移除失败"。
#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for (label, plist) in [
        (LAUNCHD_LABEL, launchd_plist_path()),
        (LEGACY_LAUNCHD_LABEL, legacy_launchd_plist_path()),
    ] {
        if plist.exists() || label == LAUNCHD_LABEL {
            if let Ok(o) = std::process::Command::new("launchctl")
                .args(macos_bootout_args(label, &plist))
                .output()
            {
                if !o.status.success() && first_err.is_none() {
                    let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    // "Could not find service" 说明本来就没装，不算失败
                    if !msg.contains("Could not find service")
                        && !msg.contains("No such process")
                        && !msg.is_empty()
                    {
                        first_err = Some(msg);
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&plist);
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn uninstall() -> Result<(), String> {
    let (prog, args) = uninstall_command();
    let out = std::process::Command::new(prog).args(args).output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 安装系统定时任务
///
/// 返回 Ok(()) 仅表示"命令发出去了"。launchd / schtasks 都可能因为权限
/// 或策略失败，调用方要把这一点如实告诉用户，不能说"已开启定时清理"。
#[cfg(target_os = "macos")]
pub fn install(interval_days: u32) -> Result<(), String> {
    install_at(interval_days, None)
}

/// 安装系统定时任务（可指定本地钟点）
#[cfg(target_os = "macos")]
pub fn install_at(interval_days: u32, hour: Option<u8>) -> Result<(), String> {
    install_with_exe(interval_days, hour, None)
}

/// T-045：安装定时任务并指定真正干活的 CLI 可执行文件。
///
/// GUI 壳必须走这个入口 —— 把 GUI 二进制写进 plist，任务会每天"成功"启动一次窗口，
/// 清理一次都不做。`exe = None` 等价于旧行为（用 `current_exe()`）。
#[cfg(target_os = "macos")]
pub fn install_with_exe(
    interval_days: u32,
    hour: Option<u8>,
    exe: Option<&std::path::Path>,
) -> Result<(), String> {
    let current = std::env::current_exe().ok();
    let exe = resolve_schedule_exe(exe, current.as_deref(), &|p| p.exists())?;
    let path = launchd_plist_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建 LaunchAgents 目录失败: {}", e))?;
    }
    // 先清掉旧标签：升级后旧 plist 仍会被 launchd 加载，两个任务会重复清理
    let legacy = legacy_launchd_plist_path();
    if legacy.exists() {
        let _ = std::process::Command::new("launchctl")
            .args(macos_bootout_args(LEGACY_LAUNCHD_LABEL, &legacy))
            .output();
        let _ = std::fs::remove_file(&legacy);
    }
    // 重装前先 bootout 当前标签，否则 bootstrap 会报 "service already loaded"
    let _ = std::process::Command::new("launchctl")
        .args(macos_bootout_args(LAUNCHD_LABEL, &path))
        .output();

    rotate_log_if_needed();
    let plist = launchd_plist_at(
        interval_days,
        hour,
        &exe,
        &schedule_log_path().to_string_lossy(),
    );
    std::fs::write(&path, plist).map_err(|e| format!("写入 plist 失败: {}", e))?;

    let uid = unsafe { libc::getuid() };
    let out = std::process::Command::new("launchctl")
        .args([
            "bootstrap",
            &format!("gui/{}", uid),
            &path.to_string_lossy(),
        ])
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            // 老系统可能不支持 bootstrap：退回 load，仍失败则如实回传
            let bootstrap_err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            match std::process::Command::new("launchctl")
                .args(["load", &path.to_string_lossy()])
                .output()
            {
                Ok(fallback) if fallback.status.success() => Ok(()),
                Ok(fallback) => {
                    let fallback_err = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
                    Err(if bootstrap_err.is_empty() {
                        fallback_err
                    } else {
                        format!("{} / {}", bootstrap_err, fallback_err)
                    })
                }
                Err(e) => Err(format!("{} / {}", bootstrap_err, e)),
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(target_os = "windows")]
pub fn install(interval_days: u32) -> Result<(), String> {
    install_at(interval_days, None)
}

#[cfg(target_os = "windows")]
pub fn install_at(interval_days: u32, hour: Option<u8>) -> Result<(), String> {
    install_with_exe(interval_days, hour, None)
}

/// T-045（Windows）：同 macOS，GUI 壳必须显式给出 CLI 的 exe 路径。
#[cfg(target_os = "windows")]
pub fn install_with_exe(
    interval_days: u32,
    hour: Option<u8>,
    exe: Option<&std::path::Path>,
) -> Result<(), String> {
    let current = std::env::current_exe().ok();
    let exe = resolve_schedule_exe(exe, current.as_deref(), &|p| p.exists())?;
    let out = std::process::Command::new("schtasks")
        .args(schtasks_create_args_at(interval_days, hour, &exe))
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn install(_interval_days: u32) -> Result<(), String> {
    Err("当前平台不支持注册系统定时任务".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn install_at(_interval_days: u32, _hour: Option<u8>) -> Result<(), String> {
    install(_interval_days)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn install_with_exe(
    _interval_days: u32,
    _hour: Option<u8>,
    _exe: Option<&std::path::Path>,
) -> Result<(), String> {
    Err("当前平台不支持注册系统定时任务".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-034：本地化输出也要能认出「Task To Run」，且带参数时只取 exe。
    #[test]
    fn task_to_run_is_parsed_from_verbose_listing() {
        let en = "HostName:                              PC-HOST\nTaskName:                              \\MacleanCleanup\nTask To Run:                           C:\\Apps\\maclean\\maclean.exe --only-if-due\n";
        assert_eq!(
            parse_task_to_run(en).as_deref(),
            Some(r"C:\Apps\maclean\maclean.exe")
        );

        // 中文系统：标签是「要运行的任务」，形状判据照样成立
        let zh = "主机名:        PC\n任务名:        \\MacleanCleanup\n要运行的任务: C:\\Apps\\maclean\\maclean.exe\n";
        assert_eq!(
            parse_task_to_run(zh).as_deref(),
            Some(r"C:\Apps\maclean\maclean.exe")
        );

        // 带引号（路径含空格）
        let quoted =
            "Task To Run:                           \"C:\\Program Files\\App\\maclean.exe\"\n";
        assert_eq!(
            parse_task_to_run(quoted).as_deref(),
            Some(r"C:\Program Files\App\maclean.exe")
        );

        // 解析不出来就返回 None，由调用方退化成旧判据
        assert_eq!(parse_task_to_run("Task To Run:  N/A\n"), None);
    }

    /// T-034：升级换目录后必须能发现"任务指向旧路径"。
    #[test]
    fn task_to_run_mismatch_detects_moved_install_dir() {
        let exe = std::path::Path::new("C:\\Apps\\maclean\\maclean.exe");
        assert!(task_to_run_matches_exe("c:/apps/MACLEAN/maclean.exe", exe));
        assert!(task_to_run_matches_exe(
            r"\\?\C:\Apps\maclean\maclean.exe",
            exe
        ));
        assert!(!task_to_run_matches_exe(
            "C:\\Old\\maclean\\maclean.exe",
            exe
        ));
        // 只比文件名会让「旧的装在 C，新的装在 D」误判成同一个
        assert!(!task_to_run_matches_exe(
            "D:\\Apps\\maclean\\maclean.exe",
            exe
        ));
    }

    /// T-045：GUI 壳由 --exe 指定 CLI，路径不存在必须当场失败。
    #[test]
    fn explicit_exe_wins_and_must_exist() {
        let exists = |p: &std::path::Path| p.to_string_lossy().ends_with("maclean-cli");
        let got = resolve_schedule_exe(
            Some(std::path::Path::new("/opt/maclean-cli")),
            Some(std::path::Path::new(
                "/Applications/Maclean.app/Contents/MacOS/maclean",
            )),
            &exists,
        );
        assert_eq!(got.unwrap(), "/opt/maclean-cli");

        let err = resolve_schedule_exe(
            Some(std::path::Path::new("/opt/missing")),
            Some(std::path::Path::new("/opt/maclean-cli")),
            &exists,
        )
        .unwrap_err();
        assert!(err.contains("不存在"), "{err}");
        assert!(err.contains("/opt/missing"), "报错要带具体路径: {err}");
    }

    /// 不指定时保持旧行为：用 current_exe()；两者都没有才报错。
    #[test]
    fn falls_back_to_current_exe_then_errors() {
        let exists = |_: &std::path::Path| true;
        let got = resolve_schedule_exe(
            None,
            Some(std::path::Path::new("/usr/local/bin/maclean")),
            &exists,
        );
        assert_eq!(got.unwrap(), "/usr/local/bin/maclean");

        assert!(resolve_schedule_exe(None, None, &exists).is_err());
    }

    #[test]
    fn disabled_means_never_due() {
        // 反向验证：开关关掉时，即使早就超期也不得触发
        assert!(!is_due(false, 1, 0, u64::MAX));
        assert!(!is_due(false, 1, 100, 100 + 86_400 * 10));
    }

    #[test]
    fn first_run_fires_immediately() {
        // 设了定时却要等 N 天才第一次生效，用户会以为功能坏了
        assert!(is_due(true, 30, 0, 1_000));
    }

    #[test]
    fn due_only_after_the_interval_elapses() {
        let last = 1_000_000;
        assert!(!is_due(true, 7, last, last + 86_400 * 6));
        assert!(is_due(true, 7, last, last + 86_400 * 7));
        assert!(is_due(true, 1, last, last + 86_400));
    }

    #[test]
    fn a_clock_rollback_never_triggers_a_run() {
        // 回拨防护：不加这条，debug 构建下 now - last_run 会直接 panic
        assert!(!is_due(true, 1, 5_000, 1_000));
        assert!(!is_due(true, 1, 5_000, 4_999));
    }

    #[test]
    fn odd_intervals_snap_to_a_supported_value() {
        assert_eq!(normalize_interval_days(0), 1);
        assert_eq!(normalize_interval_days(2), 1);
        assert_eq!(normalize_interval_days(5), 7);
        assert_eq!(normalize_interval_days(9), 7);
        assert_eq!(normalize_interval_days(365), 30);
        // 合法档位必须原样返回，不能被"归一化"挪走
        for d in INTERVAL_OPTIONS {
            assert_eq!(normalize_interval_days(d), d);
        }
    }

    #[test]
    fn launchd_plist_carries_the_interval_in_seconds() {
        let plist = launchd_plist(7, "/usr/local/bin/maclean");
        assert!(plist.contains(&format!("<string>{}</string>", LAUNCHD_LABEL)));
        // 旧标签不能出现在新 plist 里（只用于升级清理）
        assert!(!plist.contains(LEGACY_LAUNCHD_LABEL));
        // StartInterval 是秒：写成天数的话任务会每天跑，与设定不符
        assert!(plist.contains(&format!("<integer>{}</integer>", 7 * 86_400)));
        assert!(plist.contains("<string>/usr/local/bin/maclean</string>"));
        assert!(plist.contains("<string>clean</string>"));
        // P0 回归：缺 --scheduled 时非交互 launchd 会以退出码 4 直接退出，
        // 定时清理永远不执行、schedule_last_run 永远不落盘。
        assert!(plist.contains("<string>--scheduled</string>"));
        assert!(plist.contains("<string>--only-if-due</string>"));
        // RunAtLoad + --only-if-due：登录时补跑错过的清理，但未到期会跳过
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn schtasks_uses_a_daily_schedule_with_a_multiplier() {
        let args = schtasks_create_args(7, r"C:\Program Files\maclean.exe");
        assert_eq!(args[0], "/create");
        // /sc daily + /mo N 才是"每 N 天"；只写 daily 是每天
        let sc = args.iter().position(|a| a == "/sc").unwrap();
        assert_eq!(args[sc + 1], "daily");
        let mo = args.iter().position(|a| a == "/mo").unwrap();
        assert_eq!(args[mo + 1], "7");
        // 同样必须带 --scheduled，否则 schtasks 跑起来会被确认保护挡掉
        let tr = args.iter().position(|a| a == "/tr").unwrap();
        let cmd = &args[tr + 1];
        assert!(
            cmd.contains("--scheduled"),
            "schtasks 命令缺少 --scheduled: {cmd}"
        );
        assert!(cmd.contains("--only-if-due"));
        assert!(cmd.contains("--safe-only"));
    }

    #[test]
    fn uninstall_command_targets_the_same_task_name() {
        // 卸载命令必须与安装时用同一个任务标识，否则会留下一个永远跑的孤儿任务
        let (prog, args) = uninstall_command();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            assert!(!prog.is_empty());
            assert!(!args.is_empty());
        }
        // Linux 尚无定时任务实现：卸载命令必须显式为空（fail-closed），
        // 不能伪装成调用一个不存在的调度器。
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert!(prog.is_empty());
            assert!(args.is_empty());
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(prog, "launchctl");
            assert!(args.iter().any(|a| a.contains(LAUNCHD_LABEL)));
            assert!(args.iter().any(|a| a == "bootout"));
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(prog, "schtasks");
            assert!(args.iter().any(|a| a == "MacleanCleanup"));
        }
    }

    // ---------- G-07：launchd plist XML 转义 ----------

    #[test]
    fn xml_escape_neutralizes_all_five_special_characters() {
        assert_eq!(
            xml_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
        // `&` 先替换，实体里的 & 才不会被二次转义
        assert_eq!(xml_escape("&"), "&amp;");
        assert_eq!(xml_escape("plain/path"), "plain/path");
    }

    #[test]
    fn launchd_plist_escapes_special_characters_in_exe_and_log_paths() {
        // G-07 验收：exe 与日志目录含 & < > " ' 时 plist 仍是可解析 XML。
        // 反向验证：把 launchd_plist_for 里的 xml_escape 去掉，下面断言必红。
        let exe = "/Applications/My & Co's <App>.app";
        let log = "/Users/a&b/Logs/<schedule>\"x\".log";
        let plist = launchd_plist_for(7, exe, log);
        assert!(plist.contains("<string>/Applications/My &amp; Co&apos;s &lt;App&gt;.app</string>"));
        assert!(plist
            .contains("<string>/Users/a&amp;b/Logs/&lt;schedule&gt;&quot;x&quot;.log</string>"));
        for raw in ["<App>", "<schedule>", "a&b", "Co's"] {
            assert!(!plist.contains(raw), "路径里的特殊字符未转义: {raw}");
        }
        // 标签结构仍完整，StartInterval 不受转义影响
        assert!(plist.contains("<integer>604800</integer>"));
        assert!(plist.contains("<string>--scheduled</string>"));
    }

    /// M-F10：指定钟点时用 `StartCalendarInterval`（本地时间），不再用秒级间隔
    #[test]
    fn plist_with_hour_uses_calendar_interval() {
        let plist = launchd_plist_at(7, Some(20), "/x/maclean", "/tmp/s.log");
        assert!(
            plist.contains("<key>StartCalendarInterval</key>"),
            "有钟点时必须用日历触发"
        );
        assert!(plist.contains("<key>Hour</key>"), "缺 Hour: {plist}");
        assert!(
            plist.contains("<integer>20</integer>"),
            "钟点值不对: {plist}"
        );
        assert!(plist.contains("<key>Minute</key>"), "缺 Minute");
        assert!(
            !plist.contains("<key>StartInterval</key>"),
            "两种触发方式不能同时写"
        );
        // 间隔判定仍由 CLI 负责，plist 里必须保留这两个参数
        assert!(plist.contains("--only-if-due"));
        assert!(plist.contains("--scheduled"));
    }

    /// 反向：没给钟点时保持原有 StartInterval 语义（不擅自编一个钟点）
    #[test]
    fn plist_without_hour_keeps_start_interval() {
        let plist = launchd_plist_at(7, None, "/x/maclean", "/tmp/s.log");
        assert!(plist.contains("<key>StartInterval</key>"));
        assert!(plist.contains(&(7 * 86_400).to_string()));
        assert!(!plist.contains("StartCalendarInterval"));
    }

    /// 越界钟点不能直接写进 plist（launchd 会判非法 → 任务静默不注册）
    #[test]
    fn plist_clamps_out_of_range_hour() {
        let plist = launchd_plist_at(1, Some(31), "/x/maclean", "/tmp/s.log");
        assert!(
            plist.contains("<integer>23</integer>"),
            "应夹到 23: {plist}"
        );
    }

    /// Windows：给了钟点才加 `/st`，且格式是零填充 HH:00
    #[test]
    fn schtasks_adds_start_time_only_when_hour_given() {
        let no_hour = schtasks_create_args_at(3, None, "C:\\maclean.exe");
        assert!(!no_hour.iter().any(|a| a == "/st"), "不该凭空指定时间");

        let with_hour = schtasks_create_args_at(3, Some(20), "C:\\maclean.exe");
        let i = with_hour.iter().position(|a| a == "/st").expect("缺 /st");
        assert_eq!(with_hour[i + 1], "20:00");
        let j = with_hour.iter().position(|a| a == "/mo").expect("缺 /mo");
        assert_eq!(with_hour[j + 1], "3", "间隔天数不能被 /st 挤掉");

        let padded = schtasks_create_args_at(1, Some(5), "x.exe");
        let k = padded.iter().position(|a| a == "/st").unwrap();
        assert_eq!(padded[k + 1], "05:00", "必须零填充，schtasks 认 05:00");
    }

    /// W-21：计划任务必须 /rl HIGHEST（否则删系统目录稳定失败且静默），
    /// 且 create/query/delete 用的任务名必须是同一个常量
    #[test]
    fn schtasks_runs_with_highest_privileges_and_one_task_name() {
        let args = schtasks_create_args(7, "C:\\maclean.exe");
        let i = args
            .iter()
            .position(|a| a == "/rl")
            .expect("缺 /rl：任务会以普通权限跑，删 Program Files 必失败");
        assert_eq!(args[i + 1], "HIGHEST");
        let j = args.iter().position(|a| a == "/tn").expect("缺 /tn");
        assert_eq!(args[j + 1], WINDOWS_TASK_NAME);

        // 注销命令必须指向同一个任务名。非 Windows 平台使用各自的调度实现；
        // Linux 尚无实现，由 uninstall_command_targets_the_same_task_name
        // 单独断言为空，不能在这里用 cfg!(macos) 误豁免 Linux。
        #[cfg(target_os = "windows")]
        {
            let (_, del_args) = uninstall_command();
            assert!(
                del_args.iter().any(|a| a == WINDOWS_TASK_NAME),
                "Windows 注销参数必须带同一个任务名"
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            // 先验证创建参数中的任务名非空；平台卸载命令由专门测试覆盖。
            assert!(args.iter().any(|a| a == WINDOWS_TASK_NAME));
        }
    }

    /// config 里的钟点归一化：越界一律当"未指定"
    #[test]
    fn hour_normalisation_rejects_out_of_range() {
        use crate::config::normalize_schedule_hour;
        assert_eq!(normalize_schedule_hour(Some(0)), Some(0));
        assert_eq!(normalize_schedule_hour(Some(23)), Some(23));
        assert_eq!(normalize_schedule_hour(Some(24)), None);
        assert_eq!(normalize_schedule_hour(Some(255)), None);
        assert_eq!(normalize_schedule_hour(None), None);
    }
}
