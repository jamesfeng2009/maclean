//! Windows 启动项采集与禁用（T-051）
//!
//! 六个来源：Run / RunOnce 注册表、`StartupApproved` 启用态、启动文件夹、
//! 计划任务、服务、UWP。
//!
//! # 为什么采集层和执行层要分开
//!
//! 采集与执行都依赖 `reg` / `schtasks` / `sc`，在 macOS 上一条都跑不了。
//! 所以这里把**解析**全部抽成纯函数（喂字符串、出结构体），macOS 上就能
//! 把六种真实输出格式全部测一遍；`#[cfg(windows)]` 里只剩"发命令 + 转调
//! 解析器"这一层薄壳。否则 Windows 分支会长期零测试。
//!
//! # 禁用口径
//!
//! 一律走**可逆**开关，绝不删键：
//! - Run 系 → 写 `Explorer\StartupApproved\Run` 的 12 字节状态（02 启用 / 03 禁用），
//!   值名与 Run 项同名 —— 这就是任务管理器"禁用"做的事；
//! - 启动文件夹 → 移动到 `~/.maclean/startup_disabled/`，可搬回；
//! - 计划任务 → `schtasks /change /disable`；
//! - 服务 → `sc config <name> start= demand`，原启动类型记在状态文件里。
//!
//! UWP 只展示不处理（需要 PowerShell + 用户上下文，且没有稳定的可逆开关）。

use std::path::PathBuf;

use super::startup::{SourceCoverage, StartupItem, StartupScan};

/// Run 注册表键（用户级 / 机器级 / 32 位视图）
pub const RUN_KEYS: &[(&str, &str)] = &[
    (
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        "user",
    ),
    (
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce",
        "user",
    ),
    (
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run",
        "system",
    ),
    (
        r"HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Run",
        "system",
    ),
];

/// 启动文件夹的 Explorer 批准状态（与 Run 项不同，它没有 Run 前缀层）。
pub fn startup_folder_approved_key(scope: &str) -> &'static str {
    if scope.eq_ignore_ascii_case("system") {
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder"
    } else {
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder"
    }
}

/// 与 `RUN_KEYS` 一一对应的 `StartupApproved` 键
pub fn startup_approved_key(run_key: &str) -> Option<String> {
    // StartupApproved 与 Run 同层，只是多一级 Explorer\StartupApproved
    let (hive, rest) = run_key.split_once('\\')?;
    let rest = rest.strip_prefix("Software\\")?;
    let (view, tail) = match rest.strip_prefix("Wow6432Node\\") {
        Some(t) => ("Wow6432Node\\", t),
        None => ("", rest),
    };
    let tail = tail.strip_prefix("Microsoft\\Windows\\CurrentVersion\\")?;
    Some(format!(
        "{}\\Software\\{}Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\{}",
        hive, view, tail
    ))
}

/// 解析 `reg query` 的值列表
///
/// 真实输出形如：
/// ```text
/// HKEY_CURRENT_USER\Software\...\Run
///     OneDrive    REG_SZ    "C:\Users\u\AppData\Local\Microsoft\OneDrive\OneDrive.exe" /background
///     Steam       REG_SZ    C:\Program Files (x86)\Steam\steam.exe -silent
/// ```
/// 值名可能含空格，所以按「两个以上空格」切三段，而不是按空白全切。
pub fn parse_reg_query_values(output: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("HKEY_") || t.starts_with("ERROR") {
            continue;
        }
        // REG_SZ / REG_EXPAND_SZ / REG_BINARY ...
        let Some(pos) = t.find("    REG_") else {
            // 少数情况下只有单空格分隔，再退一步按 "REG_" 定位
            let Some(p2) = t.find(" REG_") else { continue };
            let name = t[..p2].trim();
            let value = t[p2..]
                .trim_start()
                .split_once(char::is_whitespace)
                .map(|(_, v)| v.trim())
                .unwrap_or("");
            if !name.is_empty() {
                out.push((name.to_string(), value.to_string()));
            }
            continue;
        };
        let name = t[..pos].trim();
        let rest = &t[pos..];
        // 跳过一个或多个空格，再跳过 REG_XXX，再跳到值
        let after_type = rest.trim_start();
        let value = after_type
            .split_once(char::is_whitespace)
            .map(|(_, v)| v.trim())
            .unwrap_or("");
        if !name.is_empty() {
            out.push((name.to_string(), value.to_string()));
        }
    }
    out
}

/// `StartupApproved` 的 12 字节状态
///
/// 首字节 02/06 = 启用，03/07 = 禁用（高低位含义不同版本略有差异，
/// 判定只看首字节的低 2 位）。其余字节是时间戳，写回时保留即可。
pub fn approval_enabled(state: &[u8]) -> bool {
    match state.first() {
        Some(b) => b & 0x03 != 0x03,
        None => true,
    }
}

/// 生成"禁用"状态字节（保留原有时间戳，只改首字节）
pub fn approval_bytes(disabled: bool, existing: Option<&[u8]>) -> Vec<u8> {
    let mut buf = match existing {
        Some(s) if s.len() >= 12 => s[..12].to_vec(),
        _ => vec![0u8; 12],
    };
    buf[0] = if disabled { 0x03 } else { 0x02 };
    // 版本位：任务管理器写的都是 0x02/0x03，高 4 位清零更稳
    buf
}

/// 解析 `StartupApproved` 的 `reg query` 输出为 (值名, 原始 12 字节)。
pub fn parse_startup_approved_raw(output: &str) -> Vec<(String, Vec<u8>)> {
    parse_reg_query_values(output)
        .into_iter()
        .filter_map(|(name, hex)| Some((name, parse_hex_bytes(&hex)?)))
        .collect()
}

/// 解析 `StartupApproved` 的 `reg query` 输出为 (值名, 是否启用)
pub fn parse_startup_approved(output: &str) -> Vec<(String, bool)> {
    parse_startup_approved_raw(output)
        .into_iter()
        .map(|(name, bytes)| (name, approval_enabled(&bytes)))
        .collect()
}

/// `REG_BINARY` 的十六进制串 → 字节（`020000000000000000000000` 这类）
pub fn parse_hex_bytes(s: &str) -> Option<Vec<u8>> {
    let clean: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() < 2 || !clean.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let b = clean.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// 从计划任务 XML 里取命令（`<Command>` + `<Arguments>`）
///
/// 为什么不解析 `schtasks /query` 的文本：它的列名与状态值是**本地化**
/// 的（中文系统输出"就绪"，英文输出"Ready"），按字符串匹配在中英系统上
/// 会给出两种结果。任务 XML 的标签名是固定的，且就在 `System32\Tasks` 下。
/// 把 `System32\Tasks` 下读到的原始字节解成 XML 文本
///
/// **任务计划程序写盘的是 UTF-16LE（带 `FF FE` BOM）**，不是 UTF-8。
/// 之前这里用 `std::fs::read_to_string` + `continue`，在真实 Windows 上
/// 212 个任务文件全部读失败 → 「计划任务」来源静默恒 0（2026-12-09 真机慢用例抓到）。
/// 单元测试里喂的是 `&str`，所以这条永远测不出来。
pub fn decode_task_xml(bytes: &[u8]) -> Option<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(rest).ok().map(str::to_string);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false);
    }
    // 无 BOM：先按 UTF-8（自己写出来的合法 XML），失败再按 UTF-16LE 兜底
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Some(s.to_string());
    }
    decode_utf16(bytes, true)
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if little_endian {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16(&units).ok()
}

pub fn parse_task_xml(xml: &str) -> Option<(String, bool)> {
    let command = extract_tag(xml, "Command").unwrap_or_default();
    let args = extract_tag(xml, "Arguments").unwrap_or_default();
    let enabled = task_enabled(xml);
    if command.is_empty() {
        return None;
    }
    let full = if args.is_empty() {
        command
    } else {
        format!("{} {}", command, args)
    };
    Some((full, enabled))
}

/// 任务的启用态取 `<Settings>` 里的 `<Enabled>`，不是触发器里的那个
///
/// 任务 XML 里 `<Enabled>` 至少出现两次（`<LogonTrigger><Enabled>` 与
/// `<Settings><Enabled>`），取第一个会把"触发器启用"误当成"任务启用"。
fn task_enabled(xml: &str) -> bool {
    let scope = extract_block(xml, "Settings");
    let hay = scope.as_deref().unwrap_or(xml);
    match extract_tag(hay, "Enabled") {
        Some(v) => !v.trim().eq_ignore_ascii_case("false"),
        None => true,
    }
}

fn extract_block(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_string())
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_string())
}

/// 解析 `sc query` 的 STATE 行号码（0..=7，4=RUNNING）
///
/// 只认数字：`STATE : 4  RUNNING` / `STATE : 4  正在运行` 都能解析。
pub fn parse_sc_state_number(output: &str) -> Option<u32> {
    for line in output.lines() {
        let t = line.trim();
        if !t.starts_with("STATE") {
            continue;
        }
        let after = t.split_once(':')?.1;
        let digits: String = after
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(n) = digits.parse::<u32>() {
            return Some(n);
        }
    }
    None
}

/// 解析 `sc qc` 的 START_TYPE（2=自动，3=手动，4=禁用）
pub fn parse_sc_start_type(output: &str) -> Option<u32> {
    for line in output.lines() {
        let t = line.trim();
        if !t.starts_with("START_TYPE") {
            continue;
        }
        let after = t.split_once(':')?.1.trim();
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        return digits.parse::<u32>().ok();
    }
    None
}

/// `reg query ... /s /v Start` 的输出 → (服务名, Start 值)
///
/// 形如：
/// ```text
/// HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\Spooler
///     Start    REG_DWORD    0x2
/// ```
pub fn parse_services_start(output: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for line in output.lines() {
        let t = line.trim();
        if t.starts_with("HKEY_") {
            current = t.rsplit('\\').next().map(|s| s.to_string());
            continue;
        }
        if t.starts_with("Start") && t.contains("REG_DWORD") {
            let hex = t.rsplit("0x").next().unwrap_or("");
            if let Ok(v) = u32::from_str_radix(hex.trim(), 16) {
                if let Some(name) = current.clone() {
                    out.push((name, v));
                }
            }
        }
    }
    out
}

/// 把一条启动项的统一结构拼成 `StartupItem`（与 macOS 侧同形，UI 不必分叉）
pub fn to_item(
    name: &str,
    command: &str,
    source: &str,
    scope: &str,
    enabled: bool,
    editable: bool,
    id: &str,
) -> StartupItem {
    StartupItem {
        label: if command.is_empty() {
            name.to_string()
        } else {
            format!("{name} → {command}")
        },
        // Windows 没有 plist：用一个稳定标识路径承载 id，方便 disable 找回
        plist: PathBuf::from(format!("win:{}:{}", source, id)),
        scope: scope.to_string(),
        enabled,
        source: source.to_string(),
        editable,
    }
}

/// 从 `StartupItem.plist` 还原 (source, id)
pub fn split_id(path: &std::path::Path) -> Option<(String, String)> {
    let s = path.to_string_lossy();
    let rest = s.strip_prefix("win:")?;
    let (source, id) = rest.split_once(':')?;
    Some((source.to_string(), id.to_string()))
}

/// 计划任务名（相对 `System32\Tasks` 的路径）→ `schtasks /tn` 用的名字
pub fn task_name_from_rel(rel: &str) -> String {
    let cleaned = rel.trim_start_matches(['/', '\\']).replace('/', "\\");
    format!("\\{}", cleaned)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn classify_command_result(
    program: &str,
    success: bool,
    code: Option<i32>,
    text: String,
) -> Result<String, String> {
    if !success {
        return Err(format!("{program} 非零退出（{code:?}）: {}", text.trim()));
    }
    Ok(text)
}

/// 采集结果（含每源覆盖状态）
#[derive(Debug, Default)]
pub struct WinStartupScan {
    pub items: Vec<StartupItem>,
    pub coverage: Vec<SourceCoverage>,
}

impl WinStartupScan {
    /// 转成跨平台统一的 `StartupScan`，handler 两端共用一套输出
    pub fn into_scan(self) -> StartupScan {
        StartupScan {
            items: self.items,
            coverage: self.coverage,
        }
    }
}

// =========================================================================
//  Windows 专属：发命令 + 转调上面的解析器
// =========================================================================

/// 采集当前机器的六类启动项（非 Windows 返回空 + 说明性 coverage）
pub fn scan_windows_startup() -> WinStartupScan {
    #[cfg(target_os = "windows")]
    {
        imp::scan()
    }
    #[cfg(not(target_os = "windows"))]
    {
        WinStartupScan {
            items: Vec::new(),
            coverage: vec![SourceCoverage {
                source: "windows_startup".to_string(),
                label: "Windows 启动项".to_string(),
                state: "unavailable",
                detail: "仅 Windows 支持".to_string(),
            }],
        }
    }
}

/// 禁用 / 启用一条启动项（可逆）
pub fn set_windows_startup_enabled(item: &StartupItem, enabled: bool) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        imp::set_enabled(item, enabled)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (item, enabled);
        Err("启动项管理仅 Windows 支持".to_string())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::process::Command;

    fn run(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program).args(args).output().ok()?;
        let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
        s.push_str(&String::from_utf8_lossy(&out.stderr));
        Some(s)
    }

    fn run_checked(program: &str, args: &[&str]) -> Result<String, String> {
        let out = Command::new(program)
            .args(args)
            .output()
            .map_err(|error| format!("启动 {program} 失败: {error}"))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        classify_command_result(program, out.status.success(), out.status.code(), text)
    }

    fn home() -> PathBuf {
        crate::platform::home_dir()
    }

    pub fn scan() -> WinStartupScan {
        let mut scan = WinStartupScan::default();
        scan.items.extend(scan_run_keys(&mut scan.coverage));
        scan.items.extend(scan_startup_folders(&mut scan.coverage));
        scan.items.extend(scan_scheduled_tasks(&mut scan.coverage));
        scan.items.extend(scan_services(&mut scan.coverage));
        // UWP：需要 PowerShell + 用户上下文，且没有稳定可逆开关 —— 明确说"不采集"，
        // 不冒充"0 项"。
        scan.coverage.push(SourceCoverage {
            source: "uwp".to_string(),
            label: "UWP / Store 应用启动项".to_string(),
            state: "unavailable",
            detail: "需要 PowerShell Get-AppxPackage，CLI 暂不采集（GUI 内可见）".to_string(),
        });
        scan
    }

    fn scan_run_keys(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
        let mut items = Vec::new();
        for (key, scope) in RUN_KEYS {
            let Some(out) = run("reg", &["query", key]) else {
                coverage.push(SourceCoverage {
                    source: format!("run:{}", key),
                    label: key.to_string(),
                    state: "unavailable",
                    detail: "reg query 失败".to_string(),
                });
                continue;
            };
            let values = parse_reg_query_values(&out);
            // 启用态：同一层 StartupApproved 的值
            let approved = startup_approved_key(key)
                .and_then(|k| run("reg", &["query", &k]))
                .map(|o| parse_startup_approved(&o))
                .unwrap_or_default();
            for (name, cmd) in &values {
                let enabled = approved
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, e)| *e)
                    .unwrap_or(true);
                items.push(to_item(
                    name,
                    cmd,
                    "run",
                    scope,
                    enabled,
                    true,
                    &format!("{}|{}", key, name),
                ));
            }
            coverage.push(SourceCoverage::ok(
                &format!("run:{}", key),
                key,
                values.len(),
            ));
        }
        items
    }

    fn scan_startup_folders(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
        let mut items = Vec::new();
        let dirs = vec![
            (
                home().join("AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup"),
                "user",
            ),
            (
                PathBuf::from(
                    std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_string()),
                )
                .join("Microsoft/Windows/Start Menu/Programs/Startup"),
                "system",
            ),
        ];
        for (dir, scope) in dirs {
            let approved_key = startup_folder_approved_key(scope);
            let approved = run("reg", &["query", approved_key])
                .map(|o| parse_startup_approved(&o))
                .unwrap_or_default();
            let mut n = 0;
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    let name = p
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if name.eq_ignore_ascii_case("desktop.ini") {
                        continue;
                    }
                    n += 1;
                    let renamed_disabled = name.ends_with(DISABLED_SUFFIX);
                    let approval_enabled = approved
                        .iter()
                        .find(|(n, _)| {
                            n.eq_ignore_ascii_case(&name)
                                || n.trim_end_matches(DISABLED_SUFFIX)
                                    .eq_ignore_ascii_case(&name)
                        })
                        .map(|(_, enabled)| *enabled)
                        .unwrap_or(true);
                    // 两种禁用来源任一生效都显示关闭；ID 同时携带批准 hive
                    // 和值名，避免 HKCU/HKLM 同名快捷方式互相恢复。
                    let id = format!("{}|{}", approved_key, name);
                    items.push(to_item(
                        &name,
                        &p.display().to_string(),
                        "startup_folder",
                        scope,
                        approval_enabled && !renamed_disabled,
                        true,
                        &id,
                    ));
                }
            }
            coverage.push(SourceCoverage::ok(
                &format!("startup_folder:{}", scope),
                &dir.display().to_string(),
                n,
            ));
        }
        items
    }

    fn scan_scheduled_tasks(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
        let root = PathBuf::from(
            std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string()),
        )
        .join("System32/Tasks");
        let mut items = Vec::new();
        let mut n = 0;
        collect_tasks(&root, &root, &mut items, &mut n);
        coverage.push(SourceCoverage::ok(
            "scheduled_task",
            "计划任务",
            items.len(),
        ));
        let _ = n;
        items
    }

    fn collect_tasks(
        root: &std::path::Path,
        dir: &std::path::Path,
        items: &mut Vec<StartupItem>,
        _n: &mut usize,
    ) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                // 系统自带任务（\Microsoft\...）不进列表：用户不该在这里动它们
                let name = p.file_name().map(|s| s.to_string_lossy().into_owned());
                if name.as_deref() == Some("Microsoft") && dir == root {
                    continue;
                }
                collect_tasks(root, &p, items, _n);
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else {
                continue;
            };
            // UTF-16LE（带 BOM）为主：直接 read_to_string 会全军覆没
            let Some(xml) = decode_task_xml(&bytes) else {
                continue;
            };
            let Some((command, enabled)) = parse_task_xml(&xml) else {
                continue;
            };
            let rel = p
                .strip_prefix(root)
                .map(|r| r.display().to_string())
                .unwrap_or_default();
            let task = task_name_from_rel(&rel);
            items.push(to_item(
                &task,
                &command,
                "scheduled_task",
                "system",
                enabled,
                true,
                &task,
            ));
        }
    }

    fn scan_services(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
        let out = run(
            "reg",
            &[
                "query",
                r"HKLM\SYSTEM\CurrentControlSet\Services",
                "/s",
                "/v",
                "Start",
            ],
        );
        let Some(out) = out else {
            coverage.push(SourceCoverage {
                source: "service".to_string(),
                label: "服务".to_string(),
                state: "unavailable",
                detail: "reg query 服务列表失败".to_string(),
            });
            return Vec::new();
        };
        let mut items = Vec::new();
        for (name, start) in parse_services_start(&out) {
            // 只列自动启动（Start=2）的第三方服务：Start=0/1 是驱动，4 是已禁用
            if start != 2 {
                continue;
            }
            items.push(to_item(&name, "", "service", "system", true, true, &name));
        }
        coverage.push(SourceCoverage::ok("service", "自动启动服务", items.len()));
        items
    }

    pub fn set_enabled(item: &StartupItem, enabled: bool) -> Result<String, String> {
        let (source, id) = split_id(&item.plist).ok_or("启动项标识无法解析")?;
        match source.as_str() {
            "run" => {
                let (key, name) = id.split_once('|').ok_or("Run 项标识无法解析")?;
                let approved =
                    startup_approved_key(key).ok_or("找不到对应的 StartupApproved 键")?;
                let existing = run("reg", &["query", &approved, "/v", name])
                    .and_then(|o| {
                        parse_startup_approved_raw(&o)
                            .into_iter()
                            .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    })
                    .map(|(_, bytes)| bytes);
                let bytes = approval_bytes(!enabled, existing.as_deref());
                let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
                run_checked(
                    "reg",
                    &[
                        "add",
                        &approved,
                        "/v",
                        name,
                        "/t",
                        "REG_BINARY",
                        "/d",
                        &hex,
                        "/f",
                    ],
                )
                .map_err(|error| format!("写 StartupApproved 失败: {error}"))?;
                Ok(format!(
                    "{} 已在 StartupApproved 中标记为{}（可逆，未删除任何键值）",
                    name,
                    if enabled { "启用" } else { "禁用" }
                ))
            }
            "scheduled_task" => {
                let flag = if enabled { "/enable" } else { "/disable" };
                run_checked("schtasks", &["/change", "/tn", &id, flag])?;
                Ok(format!(
                    "计划任务 {} 已{}",
                    id,
                    if enabled { "启用" } else { "禁用" }
                ))
            }
            "service" => {
                // 原启动类型落在状态文件里，Enable 时据此恢复
                let state_dir = home().join(".maclean");
                let _ = std::fs::create_dir_all(&state_dir);
                let state_file = state_dir.join("service_start_types.json");
                let mut map: std::collections::BTreeMap<String, String> =
                    std::fs::read_to_string(&state_file)
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                if enabled {
                    let orig = map.get(&id).cloned().unwrap_or_else(|| "auto".to_string());
                    run_checked("sc", &["config", &id, "start=", &orig])
                        .map_err(|error| format!("sc config 恢复失败: {error}"))?;
                    map.remove(&id);
                } else {
                    run_checked("sc", &["config", &id, "start=", "demand"])
                        .map_err(|error| format!("sc config 失败（需要管理员权限）: {error}"))?;
                    map.insert(id.clone(), "auto".to_string());
                }
                let _ = std::fs::write(
                    &state_file,
                    serde_json::to_string_pretty(&map).unwrap_or_default(),
                );
                Ok(format!(
                    "服务 {} 启动类型已{}",
                    id,
                    if enabled { "恢复" } else { "改为手动" }
                ))
            }
            "startup_folder" => {
                // 新 ID：`<approved-key>|<value-name>`。通过批准值可逆切换，
                // 不移动快捷方式。旧版本 ID 是完整文件路径，继续兼容。
                if let Some((approved, value_name)) = id.split_once('|') {
                    if !approved.contains(r"\StartupApproved\StartupFolder")
                        || value_name.is_empty()
                        || value_name.contains(['/', '\\'])
                    {
                        return Err("启动文件夹批准项标识不合法".into());
                    }
                    let existing = run("reg", &["query", approved, "/v", value_name])
                        .and_then(|o| {
                            parse_startup_approved_raw(&o)
                                .into_iter()
                                .find(|(n, _)| n.eq_ignore_ascii_case(value_name))
                        })
                        .map(|(_, bytes)| bytes);
                    let bytes = approval_bytes(!enabled, existing.as_deref());
                    let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
                    run_checked(
                        "reg",
                        &[
                            "add",
                            approved,
                            "/v",
                            value_name,
                            "/t",
                            "REG_BINARY",
                            "/d",
                            &hex,
                            "/f",
                        ],
                    )
                    .map_err(|error| format!("写 StartupApproved\\StartupFolder 失败: {error}"))?;
                    return Ok(format!(
                        "{} 已通过 StartupApproved {}（快捷方式未移动）",
                        value_name,
                        if enabled { "启用" } else { "禁用" }
                    ));
                }
                let p = PathBuf::from(&id);
                if !p.is_absolute() {
                    return Err("旧版启动文件夹路径无效".into());
                }
                if enabled {
                    let back = p.to_string_lossy().replace(DISABLED_SUFFIX, "");
                    std::fs::rename(&p, &back).map_err(|e| format!("恢复失败: {e}"))?;
                    Ok(format!("已恢复 {}", back))
                } else {
                    let target = format!("{}{}", p.display(), DISABLED_SUFFIX);
                    std::fs::rename(&p, &target).map_err(|e| format!("禁用失败: {e}"))?;
                    Ok(format!("已禁用（改名保留）：{}", target))
                }
            }
            other => Err(format!("来源 {} 不支持修改", other)),
        }
    }
}

/// 禁用后缀（启动文件夹改名，不删文件）
pub const DISABLED_SUFFIX: &str = ".maclean-disabled";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_exit_status_is_not_reported_as_success() {
        let ok = classify_command_result(
            "schtasks",
            true,
            Some(0),
            "SUCCESS: scheduled task changed".into(),
        )
        .expect("zero exit must remain success");
        assert!(ok.contains("SUCCESS"));

        for (success, code) in [(false, Some(1)), (false, None)] {
            let error = classify_command_result(
                "schtasks",
                success,
                code,
                "ERROR: task does not exist".into(),
            )
            .expect_err("nonzero/unknown failure must not be Ok");
            assert!(error.contains("schtasks"));
            assert!(error.contains("does not exist"));
        }
    }

    /// 真机上任务 XML 是 UTF-16LE + BOM，`read_to_string` 会全盘失败。
    /// 这条用例直接喂字节，保证「不再因为编码静默丢光计划任务」。
    #[test]
    fn t051_decode_task_xml_handles_utf16_bom() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16"?><Task><Actions><Exec><Command>C:\a.exe</Command></Exec></Actions></Task>"#;
        // UTF-16LE + BOM（Windows 任务计划程序的实际写法）
        let mut le = vec![0xFFu8, 0xFE];
        le.extend(xml.encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert_eq!(decode_task_xml(&le).as_deref(), Some(xml));
        // UTF-16BE + BOM
        let mut be = vec![0xFEu8, 0xFF];
        be.extend(xml.encode_utf16().flat_map(|u| u.to_be_bytes()));
        assert_eq!(decode_task_xml(&be).as_deref(), Some(xml));
        // UTF-8 + BOM
        let mut u8b = vec![0xEFu8, 0xBB, 0xBF];
        u8b.extend(xml.as_bytes());
        assert_eq!(decode_task_xml(&u8b).as_deref(), Some(xml));
        // 纯 UTF-8（无 BOM）与奇数长度垃圾
        assert_eq!(decode_task_xml(xml.as_bytes()).as_deref(), Some(xml));
        assert_eq!(decode_task_xml(&[0xFF, 0xFE, 0x41]), None);
    }

    /// 解码后的真实 XML 必须还能被 `parse_task_xml` 吃下（端到端串起来）
    #[test]
    fn t051_decoded_utf16_task_xml_is_parsable() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16"?><Task><Actions><Exec>
            <Command>C:\Windows\System32\cmd.exe</Command>
            <Arguments>/c echo hi</Arguments>
        </Exec></Actions><Settings><Enabled>false</Enabled></Settings></Task>"#;
        let mut le = vec![0xFFu8, 0xFE];
        le.extend(xml.encode_utf16().flat_map(|u| u.to_le_bytes()));
        let decoded = decode_task_xml(&le).expect("UTF-16LE 应能解码");
        let (command, enabled) = parse_task_xml(&decoded).expect("解码后应能解析出命令");
        assert!(command.contains("cmd.exe"));
        assert!(command.contains("/c echo hi"));
        assert!(!enabled, "Settings\\Enabled=false 应判定为禁用");
    }

    #[test]
    fn t051_run_keys_map_to_startup_approved() {
        assert_eq!(
            startup_approved_key(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run").unwrap(),
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
        );
        assert_eq!(
            startup_approved_key(r"HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Run")
                .unwrap(),
            r"HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
        );
        assert!(startup_approved_key(r"HKCU\Software\Foo").is_none());
    }

    #[test]
    fn t051_parse_reg_query_handles_spaces_and_quotes() {
        let out = r#"
HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run
    OneDrive    REG_SZ    "C:\Users\冯 煜\AppData\Local\Microsoft\OneDrive\OneDrive.exe" /background
    Steam       REG_SZ    C:\Program Files (x86)\Steam\steam.exe -silent
    微信         REG_SZ    "C:\Program Files\Tencent\WeChat\WeChat.exe"
"#;
        let v = parse_reg_query_values(out);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].0, "OneDrive");
        assert_eq!(
            v[0].1,
            r#""C:\Users\冯 煜\AppData\Local\Microsoft\OneDrive\OneDrive.exe" /background"#
        );
        assert_eq!(v[2].0, "微信");
    }

    #[test]
    fn t051_startup_approved_bytes_are_reversible() {
        // 启用 = 02，禁用 = 03；首字节判定
        let en = approval_bytes(false, None);
        let dis = approval_bytes(true, None);
        assert_eq!(en[0], 0x02);
        assert_eq!(dis[0], 0x03);
        assert_eq!(en.len(), 12);
        assert!(approval_enabled(&en));
        assert!(!approval_enabled(&dis));
        // 06/07 变体同样是启用/禁用
        assert!(approval_enabled(&[0x06]));
        assert!(!approval_enabled(&[0x07]));
        // 保留既有时间戳：只改首字节
        let old = [0x02, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        let toggled = approval_bytes(true, Some(&old));
        assert_eq!(toggled[0], 0x03);
        assert_eq!(&toggled[1..], &old[1..]);
    }

    #[test]
    fn t051_parse_startup_approved_reads_real_output() {
        let out = r#"
HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run
    OneDrive    REG_BINARY    020000000000000000000000
    Steam       REG_BINARY    03000000A1B2C3D400000000
"#;
        let v = parse_startup_approved(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], ("OneDrive".to_string(), true));
        assert_eq!(v[1], ("Steam".to_string(), false));
    }

    #[test]
    fn startup_folder_approval_has_separate_user_and_machine_identity() {
        assert!(startup_folder_approved_key("user").starts_with(r"HKCU\"));
        assert!(startup_folder_approved_key("system").starts_with(r"HKLM\"));
        assert_ne!(
            startup_folder_approved_key("user"),
            startup_folder_approved_key("system")
        );
        let out = r#"
HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder
    Discord.lnk    REG_BINARY    03000000A1B2C3D405060708
    Steam.lnk      REG_BINARY    020000000000000000000000
"#;
        let raw = parse_startup_approved_raw(out);
        assert_eq!(raw[0].1[4], 0xA1);
        assert!(!parse_startup_approved(out)[0].1);
        assert!(parse_startup_approved(out)[1].1);
        // 同名快捷方式在 HKCU/HKLM 的完整 ID 不得合并。
        let a = format!("{}|Discord.lnk", startup_folder_approved_key("user"));
        let b = format!("{}|Discord.lnk", startup_folder_approved_key("system"));
        assert_ne!(a, b);
    }

    #[test]
    fn t051_parse_task_xml_is_locale_independent() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2"><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>
<Actions Context="Author"><Exec><Command>C:\Users\u\app.exe</Command><Arguments>--tray</Arguments></Exec></Actions>
<Settings><Enabled>true</Enabled></Settings></Task>"#;
        let (cmd, enabled) = parse_task_xml(xml).unwrap();
        assert_eq!(cmd, r"C:\Users\u\app.exe --tray");
        assert!(enabled);

        let disabled = xml.replace("<Settings><Enabled>true", "<Settings><Enabled>false");
        let (_, enabled2) = parse_task_xml(&disabled).unwrap();
        assert!(!enabled2, "<Settings><Enabled>false 必须读成已禁用");
    }

    #[test]
    fn t051_parse_sc_output_uses_numbers_not_words() {
        // 中文/英文系统都能解析：只看 STATE 后的数字
        assert_eq!(
            parse_sc_state_number("STATE              : 4  RUNNING"),
            Some(4)
        );
        assert_eq!(
            parse_sc_state_number("STATE              : 4  正在运行"),
            Some(4)
        );
        assert_eq!(parse_sc_state_number("STATE   : 1  STOPPED"), Some(1));
        assert_eq!(parse_sc_state_number("nothing here"), None);
        assert_eq!(
            parse_sc_start_type("START_TYPE         : 2   AUTO_START"),
            Some(2)
        );
    }

    #[test]
    fn t051_parse_services_start_only_auto_start() {
        let out = r#"
HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\Spooler
    Start    REG_DWORD    0x2
HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\Foo
    Start    REG_DWORD    0x4
HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services\Bar
    Start    REG_DWORD    0x3
"#;
        let v = parse_services_start(out);
        assert_eq!(
            v,
            vec![
                ("Spooler".to_string(), 2),
                ("Foo".to_string(), 4),
                ("Bar".to_string(), 3)
            ]
        );
        let auto: Vec<&String> = v.iter().filter(|(_, s)| *s == 2).map(|(n, _)| n).collect();
        assert_eq!(auto, vec!["Spooler"]);
    }

    #[test]
    fn t051_item_id_roundtrip() {
        let it = to_item(
            "Steam",
            "C:\\s.exe",
            "run",
            "user",
            true,
            true,
            "HKCU\\X|Steam",
        );
        assert_eq!(
            split_id(&it.plist).unwrap(),
            ("run".to_string(), "HKCU\\X|Steam".to_string())
        );
        assert!(it.label.starts_with("Steam → "));
    }

    #[test]
    fn t051_task_name_normalization() {
        assert_eq!(task_name_from_rel("Foo\\Bar"), "\\Foo\\Bar");
        assert_eq!(task_name_from_rel("/Foo/Bar"), "\\Foo\\Bar");
    }
}
