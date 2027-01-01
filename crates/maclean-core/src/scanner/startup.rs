//! 启动项管理扫描器（macOS）
//!
//! 枚举用户/系统 LaunchAgent 与 LaunchDaemon，读取每个 plist 的 Label，
//! 并对照 `launchctl list` 判断当前是否已加载。
//!
//! 设计原则（对标 MangoDisk startup 模块，但更保守）：
//! - 只读扫描：本模块不做任何修改；启用/禁用由 UI 层调用
//!   `disable_startup_item` / `enable_startup_item`（mv 到备份目录，可逆）。
//! - 不 killall/bootout：已在运行的 launchd 服务不会因移除 plist 而终止，
//!   下次登录/重启后不再加载 —— 避免把系统服务误杀导致异常。

use std::path::{Path, PathBuf};

/// 一个启动项（launchd 服务 / 登录项 / 包内嵌 / 后台任务）
#[derive(Debug, Clone)]
pub struct StartupItem {
    /// launchd Label（plist 内 <key>Label</key>；读取失败时用文件名）
    pub label: String,
    /// plist 绝对路径（登录项等无路径的来源填一个稳定标识路径）
    pub plist: PathBuf,
    /// 作用域：user / system
    pub scope: String,
    /// 当前是否已加载（launchctl list 中可见）
    pub enabled: bool,
    /// T-039：来源 —— `launchd` / `login_item` / `embedded` / `btm`
    pub source: String,
    /// T-039：能否在应用内禁用（BTM / 包内嵌只读展示时为 false）
    pub editable: bool,
}

/// T-039：某个来源的采集状态 —— 让 UI 能区分"确实 0 项"与"读不到"
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCoverage {
    /// 来源 id：launchd / login_item / embedded / btm
    pub source: String,
    /// 人读名字
    pub label: String,
    /// `ok` / `unavailable` / `denied`
    pub state: &'static str,
    /// 状态说明（读不到时的原因，或"共 N 项"）
    pub detail: String,
}

impl SourceCoverage {
    pub fn ok(source: &str, label: &str, count: usize) -> Self {
        Self {
            source: source.to_string(),
            label: label.to_string(),
            state: "ok",
            detail: format!("共 {} 项", count),
        }
    }

    pub fn unavailable(source: &str, label: &str, reason: impl Into<String>) -> Self {
        Self {
            source: source.to_string(),
            label: label.to_string(),
            state: "unavailable",
            detail: reason.into(),
        }
    }

    pub fn denied(source: &str, label: &str, reason: impl Into<String>) -> Self {
        Self {
            source: source.to_string(),
            label: label.to_string(),
            state: "denied",
            detail: reason.into(),
        }
    }

    /// "不可用" 必须是明确的一行文案，不能被渲染成 "0 项"
    pub fn describe(&self) -> String {
        match self.state {
            "ok" => format!("{}: {}", self.label, self.detail),
            "denied" => format!("{}: 权限不足（{}）", self.label, self.detail),
            _ => format!("{}: 不可用（{}）", self.label, self.detail),
        }
    }
}

/// T-039：一次启动项扫描的结果（条目 + 每个来源的覆盖状态）
#[derive(Debug, Clone, Default)]
pub struct StartupScan {
    pub items: Vec<StartupItem>,
    pub coverage: Vec<SourceCoverage>,
}

/// 扫描全部启动项（条目 + 来源覆盖状态）
pub fn scan_startup() -> StartupScan {
    let mut scan = StartupScan::default();
    scan.items.extend(scan_launchd_items(&mut scan.coverage));
    scan.items.extend(scan_login_items(&mut scan.coverage));
    scan.items
        .extend(scan_embedded_login_items(&mut scan.coverage));
    scan.items.extend(scan_background_tasks(&mut scan.coverage));
    scan.items = finalize_startup_items(scan.items);
    scan
}

/// 扫描全部启动项（兼容旧调用方，等价于 [`scan_startup`] 的条目部分）
pub fn scan_startup_items() -> Vec<StartupItem> {
    scan_startup().items
}

/// 来源一：LaunchAgents / LaunchDaemons 目录
fn scan_launchd_items(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
    // T-038：不读 HOME（Windows 上可能为空），走统一 home 解析
    let home = crate::platform::home_dir().to_string_lossy().to_string();
    let dirs = vec![
        // 用户 LaunchAgent
        (PathBuf::from(&home).join("Library/LaunchAgents"), "user"),
        // 系统 LaunchAgent
        (PathBuf::from("/Library/LaunchAgents"), "system"),
        // 系统 LaunchDaemon
        (PathBuf::from("/Library/LaunchDaemons"), "system"),
    ];

    // H-09 · 用户域与系统域分别枚举，系统服务不再被误标 enabled=false
    let (user_loaded, system_loaded) = loaded_labels();

    let mut items: Vec<StartupItem> = Vec::new();
    let mut total = 0usize;
    for (dir, scope) in dirs {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                // T-039：目录读不到不能静默当成"0 项"
                if dir.exists() {
                    coverage.push(SourceCoverage::denied(
                        "launchd",
                        &format!("{} 启动项", scope),
                        format!("{}（{}）", e, dir.display()),
                    ));
                }
                continue;
            }
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().map(|e| e == "plist").unwrap_or(false) {
                let label = read_label(&path).unwrap_or_else(|| {
                    path.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default()
                });
                // 用户级项看用户域；系统级项看系统域（并兼容其在用户域可见）
                let enabled = if scope == "user" {
                    user_loaded.contains(&label)
                } else {
                    system_loaded.contains(&label) || user_loaded.contains(&label)
                };
                total += 1;
                items.push(StartupItem {
                    label,
                    plist: path,
                    scope: scope.to_string(),
                    enabled,
                    source: "launchd".to_string(),
                    editable: true,
                });
            }
        }
    }
    coverage.insert(
        0,
        SourceCoverage::ok("launchd", "系统服务（launchd）", total),
    );
    items
}

/// 来源二：登录项（`LSSharedFileList`，用 System Events 读取）
fn scan_login_items(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
    #[cfg(feature = "sandbox-only")]
    {
        coverage.push(SourceCoverage::unavailable(
            "login_item",
            "登录项",
            "App Sandbox 版本不读取登录项",
        ));
        return Vec::new();
    }
    #[cfg(not(feature = "sandbox-only"))]
    {
    let Some(out) = command_stdout(
        "osascript",
        &[
            "-e",
            "tell application \"System Events\" to get the name of every login item",
        ],
    ) else {
        coverage.push(SourceCoverage::unavailable(
            "login_item",
            "登录项",
            "System Events 不可用（可能需要在系统设置里授权自动化权限）",
        ));
        return Vec::new();
    };
    let names = parse_login_item_names(&out);
    let items: Vec<StartupItem> = names
        .iter()
        .map(|name| StartupItem {
            label: name.clone(),
            // 登录项没有 plist：用 app support 下的稳定占位路径作为标识
            // （必须是绝对路径，UI 会按路径去重），禁用走 System Events
            plist: virtual_item_path("login_item", &login_item_key(name)),
            scope: "user".to_string(),
            enabled: true,
            source: "login_item".to_string(),
            editable: true,
        })
        .collect();
    coverage.push(SourceCoverage::ok("login_item", "登录项", items.len()));
    items
    }
}

/// 来源三：应用包内嵌登录项（`Contents/Library/LoginItems/*.app`）
fn scan_embedded_login_items(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
    let mut items = Vec::new();
    let apps_dir = PathBuf::from("/Applications");
    let Ok(entries) = std::fs::read_dir(&apps_dir) else {
        coverage.push(SourceCoverage::unavailable(
            "embedded",
            "包内登录项",
            "无法读取 /Applications",
        ));
        return items;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().map(|e| e != "app").unwrap_or(true) {
            continue;
        }
        let embedded = path.join("Contents/Library/LoginItems");
        let Ok(sub) = std::fs::read_dir(&embedded) else {
            continue;
        };
        for e in sub.filter_map(|e| e.ok()) {
            let helper = e.path();
            if helper.extension().map(|x| x != "app").unwrap_or(true) {
                continue;
            }
            let helper_name = helper
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let host = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            items.push(StartupItem {
                label: format!("{}（{} 内嵌）", helper_name, host),
                plist: helper,
                scope: "user".to_string(),
                enabled: true,
                // 包内嵌项由宿主 App 的 SMAppService 注册，外部删除会破坏签名
                source: "embedded".to_string(),
                editable: false,
            });
        }
    }
    coverage.push(SourceCoverage::ok("embedded", "包内登录项", items.len()));
    items
}

/// 来源四：macOS 13+ 的后台任务（BTM）
///
/// `sfltool dumpbtm` 在 13/14 上**必须 root**，普通用户拿不到清单。这里不
/// 提权去读（读个列表就弹密码框体验很差），而是明确标 `denied`，让 UI 显示
/// "需要管理员权限" 而不是"0 项"。
fn scan_background_tasks(coverage: &mut Vec<SourceCoverage>) -> Vec<StartupItem> {
    // T-039：非 root 时 `sfltool dumpbtm` 会被系统卡住（实测等到超时），
    // 先判 euid，避免每次扫描白等几秒。
    #[cfg(target_os = "macos")]
    if unsafe { libc::geteuid() } != 0 {
        coverage.push(SourceCoverage::denied(
            "btm",
            "后台任务（BTM）",
            "sfltool dumpbtm 需要管理员权限",
        ));
        return Vec::new();
    }
    let Some(out) = command_stdout("sfltool", &["dumpbtm"]) else {
        coverage.push(SourceCoverage::denied(
            "btm",
            "后台任务（BTM）",
            "sfltool dumpbtm 需要管理员权限",
        ));
        return Vec::new();
    };
    let parsed = parse_btm_dump(&out);
    if parsed.is_empty() && out.trim().is_empty() {
        coverage.push(SourceCoverage::unavailable(
            "btm",
            "后台任务（BTM）",
            "系统未返回任何后台任务",
        ));
        return Vec::new();
    }
    let items: Vec<StartupItem> = parsed
        .iter()
        .map(|entry| StartupItem {
            label: entry.name.clone(),
            plist: virtual_item_path("btm", &entry.uuid),
            scope: "system".to_string(),
            enabled: !entry.disabled,
            source: "btm".to_string(),
            editable: false,
        })
        .collect();
    coverage.push(SourceCoverage::ok("btm", "后台任务（BTM）", items.len()));
    items
}

/// 非 plist 来源（登录项 / BTM）的占位路径：绝对路径、稳定、不存在于磁盘
fn virtual_item_path(source: &str, key: &str) -> PathBuf {
    crate::platform::app_data_dir()
        .join("virtual-startup")
        .join(source)
        .join(key)
}

/// 登录项名字：osascript 返回 `a, b, c` 或 `{}`
fn parse_login_item_names(output: &str) -> Vec<String> {
    output
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(',')
        .map(|s| s.trim().trim_matches('"').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 登录项在伪路径里的稳定 key（禁用时按名字回调 System Events）
fn login_item_key(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect()
}

/// BTM 清单里的一条
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtmEntry {
    pub name: String,
    pub uuid: String,
    pub disabled: bool,
}

/// 解析 `sfltool dumpbtm` 的文本输出
///
/// 输出按条目分段，每段含 `Name:`、`UUID:`、`Disposition:` / `Enabled:` 字段。
/// 这里只取三样：名字、UUID、是否被禁用 —— 只读展示用，不需要完整语义。
pub fn parse_btm_dump(output: &str) -> Vec<BtmEntry> {
    let mut entries: Vec<BtmEntry> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => {
                if value.is_empty() {
                    continue;
                }
                entries.push(BtmEntry {
                    name: value.to_string(),
                    uuid: String::new(),
                    disabled: false,
                });
            }
            "UUID" => {
                if let Some(last) = entries.last_mut() {
                    if last.uuid.is_empty() {
                        last.uuid = value.to_string();
                    }
                }
            }
            "Disposition" => {
                // 形如 "Disposition: [enabled, allowed, visible, notified]"
                if let Some(last) = entries.last_mut() {
                    last.disabled = value.contains("disabled");
                }
            }
            _ => {}
        }
    }
    // 没有 UUID 的条目（老系统输出）用名字派生，避免伪路径重复
    for (idx, entry) in entries.iter_mut().enumerate() {
        if entry.uuid.is_empty() {
            entry.uuid = format!("{}-{}", login_item_key(&entry.name), idx);
        }
    }
    entries
}

/// T-039：系统级启动项的禁用需要提权（`/Library/LaunchDaemons` 普通用户不可写）
pub fn needs_elevation(item: &StartupItem) -> bool {
    if item.source != "launchd" || item.scope != "system" {
        return false;
    }
    let Some(parent) = item.plist.parent() else {
        return false;
    };
    // 目录不可写 → 需要提权（不实际尝试写，避免副作用）
    #[cfg(unix)]
    {
        match std::fs::metadata(parent) {
            Ok(meta) => {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o200 == 0
            }
            Err(_) => true,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        false
    }
}

/// T-039：拼出提权禁用用的 shell 片段（纯函数，便于断言转义）
///
/// 用单引号包裹路径并把内部单引号按 POSIX 规则写成 `'\''`，保证路径里
/// 出现空格/引号/中文都不会把命令拆坏。
pub fn elevated_move_script(src: &str, dst_dir: &str) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    format!(
        "mkdir -p {dst} && mv {src} {dst}/",
        dst = q(dst_dir),
        src = q(src)
    )
}

/// 提权禁用：把 plist 移到备份目录（走 osascript `with administrator privileges`）
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn disable_startup_item_elevated(
    item: &StartupItem,
    backup_root: &Path,
) -> Result<String, String> {
    #[cfg(feature = "sandbox-only")]
    {
        let _ = backup_root;
        return Err(format!(
            "App Sandbox 版本不支持提权禁用启动项: {}",
            item.plist.display()
        ));
    }
    #[cfg(not(feature = "sandbox-only"))]
    {
    if !item.plist.exists() {
        return Err(format!("plist 不存在: {}", item.plist.display()));
    }
    let backup_dir = backup_dir_for(item, backup_root);
    let dst = backup_dir.display().to_string();
    let script = elevated_move_script(&item.plist.display().to_string(), &dst);
    let apple = format!(
        "do shell script \"{}\" with administrator privileges",
        script.replace('\\', "\\\\").replace('"', "\\\"")
    );
    match super::io_pool::command_output_checked(
        "osascript",
        &["-e", &apple],
        std::time::Duration::from_secs(120),
    ) {
        super::io_pool::CommandOutcome::Success(_) => {
            let target = backup_dir.join(
                item.plist
                    .file_name()
                    .ok_or_else(|| "无法解析文件名".to_string())?,
            );
            Ok(target.display().to_string())
        }
        super::io_pool::CommandOutcome::Failed(out) => Err(format!(
            "提权移动失败（用户可能取消了授权）: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        super::io_pool::CommandOutcome::Timeout => Err("提权移动超时".to_string()),
        super::io_pool::CommandOutcome::SpawnError(e) => Err(format!("无法启动 osascript: {e}")),
    }
    }
}

/// H-09 · 排序收尾（抽成纯函数，开发机可做行为测试；不再让 scan 在目录
/// 为空时「循环零次即通过」）。同状态按 Label 升序。
fn finalize_startup_items(mut items: Vec<StartupItem>) -> Vec<StartupItem> {
    items.sort_by(|a, b| {
        b.enabled
            .cmp(&a.enabled)
            .then_with(|| a.label.cmp(&b.label))
    });
    items
}

/// 读取 plist 中的 Label（兼容 XML 与二进制 plist）
pub fn read_label(path: &Path) -> Option<String> {
    // 优先原生解析：文件是 XML plist 时直接取**顶层** Label
    if let Ok(bytes) = std::fs::read(path) {
        if let Ok(text) = String::from_utf8(bytes) {
            if text.contains("<dict") {
                if let Some(label) = label_from_xml(&text) {
                    return Some(label);
                }
            }
        }
        // 二进制 plist：走下面的 plutil 转 XML
    }
    // C-12 · 带超时 + 退出码检查（不再裸跑 output()，失败与「没有结果」可区分）
    let text = command_stdout("plutil", &["-convert", "xml1", "-o", "-", path.to_str()?])?;
    label_from_xml(&text)
}

/// 从 plist XML 文本里取**顶层** `Label` 的值（T-061 / M-18）。
///
/// 旧实现是 `text.find("<key>Label</key>")` 取第一处 —— 只要某个嵌套字典
/// （`EnvironmentVariables`、`ProgramArguments` 的字典参数等）里先出现
/// 一个叫 `Label` 的键，就会把**嵌套里的值**当成启动项 label 返回。
/// 而禁用/启用是按 label 反查的，label 一旦取错就"找不到这一项"，
/// 表现为点了没反应。这里改成按 `<dict>` 嵌套深度判定：只认深度 1（根字典）。
fn label_from_xml(text: &str) -> Option<String> {
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("<key>") {
        let key_open = cursor + rel;
        // 这个 <key> 处在第几层 dict：数它前面的开合标签
        let depth = dict_depth(&text[..key_open]);
        let key_close = text[key_open..].find("</key>")? + key_open;
        let key = text[key_open + "<key>".len()..key_close].trim().to_string();
        cursor = key_close + "</key>".len();

        if depth != 1 || key != "Label" {
            continue;
        }
        let tail = &text[cursor..];
        let open = tail.find("<string>")?;
        // 值区里若先遇到下一个 <key>，说明这个 Label 没有字符串值（数组/字典值）
        if let Some(next_key) = tail.find("<key>") {
            if next_key < open {
                continue;
            }
        }
        let start = cursor + open + "<string>".len();
        let close = text[start..].find("</string>")? + start;
        return Some(text[start..close].to_string());
    }
    None
}

/// `<dict>` 相对 `</dict>` 的净深度（只数忽略属性的标签）。
fn dict_depth(prefix: &str) -> usize {
    let opens = prefix.matches("<dict>").count();
    let closes = prefix.matches("</dict>").count();
    opens.saturating_sub(closes)
}

/// H-09 · 解析 `launchctl list` 输出（PID Status Label，跳过表头）。
/// 抽成纯函数，开发机上可做表驱动单测（旧测试只对自己写的常量断言 contains）。
fn parse_loaded_labels(text: &str) -> std::collections::HashSet<String> {
    text.lines()
        .skip(1) // 表头
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let _pid = parts.next()?;
            let _status = parts.next()?;
            parts.next().map(str::to_string)
        })
        .collect()
}

/// H-09 · 解析 `launchctl print system` 输出里的服务 label。
/// 只收「含点号、形如 bundle id」的 token，避免把状态词/十六进制地址当服务名。
fn parse_system_service_labels(text: &str) -> std::collections::HashSet<String> {
    text.lines()
        .flat_map(|line| line.split_whitespace())
        .filter(|tok| {
            tok.contains('.')
                && !tok.starts_with("0x")
                && tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
        })
        .map(str::to_string)
        .collect()
}

/// C-12 · 带超时 + 退出码检查地读命令 stdout。
/// 失败 / 超时 / 未启动都记日志并返回 None；「确实没有结果」是
/// Success(空输出) → Some("")，二者在 CommandOutcome 层已可区分。
fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    match super::io_pool::command_output_checked(program, args, std::time::Duration::from_secs(5)) {
        super::io_pool::CommandOutcome::Success(out) => {
            Some(String::from_utf8_lossy(&out.stdout).to_string())
        }
        super::io_pool::CommandOutcome::Failed(_) => {
            crate::logger::warn(&format!("{} 退出码非 0，按未知处理", program));
            None
        }
        super::io_pool::CommandOutcome::Timeout => {
            crate::logger::warn(&format!("{} 执行超时，按未知处理", program));
            None
        }
        super::io_pool::CommandOutcome::SpawnError(e) => {
            crate::logger::warn(&format!("{} 无法启动: {}", program, e));
            None
        }
    }
}

/// 收集当前已加载的 Label：用户域（launchctl list）+ 系统域（launchctl print system）。
///
/// H-09 · 旧实现只用 `launchctl list`（当前用户域），而目录清单里含
/// /Library/LaunchAgents 与 LaunchDaemons，系统服务必被误标 enabled=false。
/// 现在系统服务单独用 `launchctl print system` 枚举。
fn loaded_labels() -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let user = command_stdout("launchctl", &["list"])
        .map(|s| parse_loaded_labels(&s))
        .unwrap_or_default();
    let system = command_stdout("launchctl", &["print", "system"])
        .map(|s| parse_system_service_labels(&s))
        .unwrap_or_default();
    (user, system)
}

/// 禁用启动项：把 plist 移到备份目录（可逆，不 bootout 运行中服务）
fn backup_dir_for(item: &StartupItem, backup_root: &Path) -> PathBuf {
    // 备份路径 = backup_root/<scope>/<原目录名>/<file>
    // 原目录名（LaunchAgents / LaunchDaemons）让 CLI 的 enable 能反推出
    // 原 plist 路径；旧版备份没有这层子目录时由 enable 做 fallback。
    let parent = item
        .plist
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    backup_root.join(&item.scope).join(parent)
}

/// 从备份恢复原路径：备份路径 -> (scope, 原 plist 路径)
/// 调用点在 cli 的 cmd_startup（macOS 专属），其它平台编译但不使用。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn restore_origin_from_backup(
    backup_path: &Path,
    backup_root: &Path,
    home: &str,
) -> Result<StartupItem, String> {
    let Ok(rel) = backup_path.strip_prefix(backup_root) else {
        return Err("备份文件不在备份根目录内".to_string());
    };
    let segs: Vec<&str> = rel.iter().filter_map(|s| s.to_str()).collect();
    if segs.len() >= 2 {
        let scope = segs[0].to_string();
        let file = segs[segs.len() - 1];
        let label =
            read_label(backup_path).unwrap_or_else(|| file.trim_end_matches(".plist").to_string());
        if segs.len() == 3 {
            // 新结构：<scope>/<LaunchAgents|LaunchDaemons>/<file>
            let dir_key = segs[1];
            let base = if scope == "user" {
                PathBuf::from(home).join("Library")
            } else {
                PathBuf::from("/Library")
            };
            let origin = base.join(dir_key).join(file);
            return Ok(StartupItem {
                label,
                plist: origin,
                scope,
                enabled: false,
                source: "launchd".to_string(),
                editable: true,
            });
        }
        // 旧结构：<scope>/<file> —— 用文件名在三个原目录中定位
        let home = PathBuf::from(home);
        let candidates = [
            home.join("Library/LaunchAgents"),
            PathBuf::from("/Library/LaunchAgents"),
            PathBuf::from("/Library/LaunchDaemons"),
        ];
        for dir in &candidates {
            let origin = dir.join(file);
            if origin.exists() {
                return Ok(StartupItem {
                    label,
                    plist: origin,
                    scope,
                    enabled: false,
                    source: "launchd".to_string(),
                    editable: true,
                });
            }
        }
        return Err(format!(
            "无法推断原路径（旧版备份），请用 GUI 恢复: {}",
            backup_path.display()
        ));
    }
    Err("备份路径结构异常".to_string())
}

pub fn disable_startup_item(item: &StartupItem, backup_root: &Path) -> Result<String, String> {
    if !item.plist.exists() {
        return Err(format!("plist 不存在: {}", item.plist.display()));
    }
    let backup_dir = backup_dir_for(item, backup_root);
    std::fs::create_dir_all(&backup_dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    let target = backup_dir.join(
        item.plist
            .file_name()
            .ok_or_else(|| "无法解析文件名".to_string())?,
    );
    if target.exists() {
        return Err(format!("备份目录已存在同名文件: {}", target.display()));
    }
    std::fs::rename(&item.plist, &target).map_err(|e| format!("移动失败: {e}"))?;
    Ok(target.display().to_string())
}

/// 启用（恢复）启动项：从备份目录移回原位置
pub fn enable_startup_item(item: &StartupItem, backup_root: &Path) -> Result<String, String> {
    let file_name = item
        .plist
        .file_name()
        .ok_or_else(|| "无法解析文件名".to_string())?;
    // 新结构：<scope>/<原目录名>/<file>
    let mut source = backup_dir_for(item, backup_root).join(file_name);
    // 旧结构 fallback：<scope>/<file>
    if !source.exists() {
        source = backup_root.join(&item.scope).join(file_name);
    }
    if !source.exists() {
        return Err(format!("备份中不存在: {}", source.display()));
    }
    if let Some(parent) = item.plist.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建原目录失败: {e}"))?;
    }
    std::fs::rename(&source, &item.plist).map_err(|e| format!("恢复失败: {e}"))?;
    Ok(item.plist.display().to_string())
}

/// T-039：禁用登录项（登录项不是 plist，走 System Events 的 `delete login item`）
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn disable_login_item(name: &str) -> Result<String, String> {
    #[cfg(feature = "sandbox-only")]
    {
        let _ = name;
        return Err("App Sandbox 版本不支持修改登录项".to_string());
    }
    #[cfg(not(feature = "sandbox-only"))]
    {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "tell application \"System Events\" to delete login item \"{}\"",
            escaped
        );
        match super::io_pool::command_output_checked(
            "osascript",
            &["-e", &script],
            std::time::Duration::from_secs(30),
        ) {
            super::io_pool::CommandOutcome::Success(_) => Ok(format!("已移除登录项: {}", name)),
            super::io_pool::CommandOutcome::Failed(out) => Err(format!(
                "移除登录项失败: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            super::io_pool::CommandOutcome::Timeout => Err("移除登录项超时".to_string()),
            super::io_pool::CommandOutcome::SpawnError(e) => Err(format!("无法启动 osascript: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_labels_parses_launchctl_output() {
        // H-09 · 不再对自己写的常量断言 contains("Label")，直接表驱动测纯函数
        let sample = "PID\tStatus\tLabel\n\
                      123\t0\tcom.apple.example.one\n\
                      -\t0\tcom.apple.example.two\n";
        let set = parse_loaded_labels(sample);
        assert!(set.contains("com.apple.example.one"));
        assert!(set.contains("com.apple.example.two"));
        assert!(!set.contains("Label"), "表头不能被当成服务名");
        assert_eq!(set.len(), 2);
        // 反向验证：去掉 skip(1)（表头），Label 会被算进集合，断言必红
    }

    #[test]
    fn loaded_labels_skips_malformed_lines() {
        let set = parse_loaded_labels("PID Status Label\nshort\n\n\t123\t0\tcom.apple.x\n");
        assert!(set.contains("com.apple.x"));
        assert!(!set.contains("short"), "字段不足的行不能产出服务名");
    }

    #[test]
    fn system_service_labels_are_parsed_from_launchctl_print() {
        let sample =
            "state = active\n  0x1f  com.apple.sysmond  M  A\n  12345  com.example.daemon  D\n";
        let set = parse_system_service_labels(sample);
        assert!(set.contains("com.apple.sysmond"));
        assert!(set.contains("com.example.daemon"));
        assert!(!set.contains("0x1f"), "十六进制地址不能被当成服务名");
        assert!(!set.contains("state"));
    }

    #[test]
    fn startup_items_are_sorted_with_same_state_by_label() {
        // H-09 · scan 在目录为空时循环零次即通过；这里直接测生产排序函数
        let mk = |label: &str, enabled: bool| StartupItem {
            label: label.to_string(),
            plist: PathBuf::from(format!("/Library/LaunchAgents/{}.plist", label)),
            scope: "system".to_string(),
            enabled,
            source: "launchd".to_string(),
            editable: true,
        };
        let items = vec![mk("b", true), mk("a", true), mk("d", false), mk("c", false)];
        let sorted = finalize_startup_items(items);
        let on: Vec<&str> = sorted
            .iter()
            .filter(|i| i.enabled)
            .map(|i| i.label.as_str())
            .collect();
        let off: Vec<&str> = sorted
            .iter()
            .filter(|i| !i.enabled)
            .map(|i| i.label.as_str())
            .collect();
        assert_eq!(on, vec!["a", "b"]);
        assert_eq!(off, vec!["c", "d"]);
        // 反向验证：把 finalize_startup_items 改成不排序，上面两条必红
    }

    #[test]
    fn scan_returns_items_with_required_fields() {
        // 真实机器上至少能扫出一些（哪怕 0 个），字段必须完整。
        // 排序/解析逻辑由上面几个行为测试覆盖（不依赖目录里恰好有启动项）。
        let items = scan_startup_items();
        for it in &items {
            assert!(!it.label.is_empty(), "label 不能为空");
            assert!(it.plist.is_absolute(), "plist 必须绝对路径");
            assert!(it.scope == "user" || it.scope == "system", "scope 非法");
        }
    }

    #[test]
    fn disable_and_enable_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("maclean_startup_test_{}", std::process::id()));
        let src = tmp.join("test-agent.plist");
        let backup = tmp.join("backup");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&src, b"<?xml version=\"1.0\"?><plist><dict><key>Label</key><string>com.test.agent</string></dict></plist>")
            .unwrap();

        let item = StartupItem {
            label: "com.test.agent".to_string(),
            plist: src.clone(),
            scope: "user".to_string(),
            enabled: true,
            source: "launchd".to_string(),
            editable: true,
        };
        let disabled = disable_startup_item(&item, &backup).unwrap();
        assert!(!src.exists(), "禁用后原文件应被移走");
        assert!(Path::new(&disabled).exists(), "备份文件应存在");

        let restored = enable_startup_item(&item, &backup).unwrap();
        assert_eq!(Path::new(&restored), src.as_path(), "恢复路径应等于原路径");
        assert!(!Path::new(&disabled).exists(), "恢复后备份应清空");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// T-061（M-18）反面用例：嵌套字典里的 `Label` 必须被忽略。
    ///
    /// 真机上的来源是 `EnvironmentVariables` 这类子字典 —— 旧实现取"第一处
    /// `<key>Label</key>`"，于是把环境变量里的 label 当成启动项 label，
    /// 禁用/启用按 label 反查就找不到项。
    #[test]
    fn nested_label_in_plist_is_ignored() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>EnvironmentVariables</key>
    <dict>
        <key>Label</key>
        <string>com.decoy.nested</string>
    </dict>
    <key>Label</key>
    <string>com.real.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/true</string>
    </array>
</dict>
</plist>"#;
        assert_eq!(
            label_from_xml(xml).as_deref(),
            Some("com.real.agent"),
            "必须取顶层 Label，不能被嵌套字典骗到"
        );
    }

    /// T-061：深度判定不能只看"第一处"，也要扛住嵌套里没有顶层 Label 的情况。
    #[test]
    fn label_only_in_nested_dict_yields_none() {
        let xml = r#"<plist version="1.0"><dict>
            <key>EnvironmentVariables</key><dict><key>Label</key><string>x</string></dict>
        </dict></plist>"#;
        assert_eq!(label_from_xml(xml), None, "只有嵌套 Label 时不能瞎猜");
    }

    /// T-061：真实 plist 里 Label 未必排第一，前后还有别的顶层键。
    #[test]
    fn label_is_found_among_sibling_keys() {
        let xml = r#"<plist version="1.0"><dict>
            <key>Disabled</key><false/>
            <key>Label</key><string>com.example.job</string>
            <key>Program</key><string>/bin/sh</string>
        </dict></plist>"#;
        assert_eq!(label_from_xml(xml).as_deref(), Some("com.example.job"));
    }

    /// T-061：读不到 Label 时 `read_label` 返回 None（调用方会用文件名兜底）。
    #[test]
    fn read_label_returns_none_without_label_key() {
        let tmp = std::env::temp_dir().join(format!("maclean_label_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("no-label.plist");
        std::fs::write(&f, b"<?xml version=\"1.0\"?><plist><dict><key>Program</key><string>/bin/ls</string></dict></plist>").unwrap();
        assert_eq!(read_label(&f), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// T-039：osascript 返回的登录项列表（含空集与带空格的项名）
    #[test]
    fn login_item_names_are_parsed() {
        assert_eq!(
            parse_login_item_names("Docker, Slack, "),
            vec!["Docker".to_string(), "Slack".to_string()]
        );
        assert_eq!(
            parse_login_item_names("Google Chrome"),
            vec!["Google Chrome"]
        );
        assert!(parse_login_item_names("{}").is_empty());
        assert!(parse_login_item_names("").is_empty());
    }

    /// T-039：BTM 输出解析 —— 逐条带名字/UUID/禁用状态
    #[test]
    fn btm_dump_is_parsed_into_entries() {
        let sample = "Records for each BTM entry:\
\n  Record 1:\
\n    Name: Docker Desktop\
\n    UUID: 11111111-2222-3333-4444-555555555555\
\n    Disposition: [enabled, allowed, visible]\
\n  Record 2:\
\n    Name: Legacy Helper\
\n    UUID: 66666666-7777-8888-9999-000000000000\
\n    Disposition: [disabled, allowed]\
\n";
        let entries = parse_btm_dump(sample);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "Docker Desktop");
        assert!(!entries[0].disabled);
        assert!(entries[1].disabled, "Disposition 里含 disabled 要标成禁用");
        assert!(entries[1].uuid.starts_with("6666"));
    }

    /// T-039：老系统输出没有 UUID 时也不能产生重复的伪路径
    #[test]
    fn btm_entries_without_uuid_get_unique_keys() {
        let entries = parse_btm_dump("Name: Same\nName: Same\n");
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].uuid, entries[1].uuid);
    }

    /// T-039：覆盖状态必须能区分"0 项"和"读了但拿不到"
    #[test]
    fn coverage_distinguishes_zero_items_from_unavailable() {
        assert_eq!(
            SourceCoverage::ok("btm", "后台任务", 0).describe(),
            "后台任务: 共 0 项"
        );
        let denied = SourceCoverage::denied("btm", "后台任务", "需要管理员权限");
        assert!(denied.describe().contains("权限不足"));
        assert!(!denied.describe().contains("共 0 项"));
        let unavailable =
            SourceCoverage::unavailable("login_item", "登录项", "System Events 不可用");
        assert!(unavailable.describe().contains("不可用"));
    }

    /// T-039：四源都要出现在扫描结果里，不能因为某个源不可用就整段消失
    #[test]
    fn scan_reports_every_source() {
        let scan = scan_startup();
        for source in ["launchd", "login_item", "embedded", "btm"] {
            assert!(
                scan.coverage.iter().any(|c| c.source == source),
                "缺少来源覆盖状态: {}",
                source
            );
        }
        // 每个条目必须声明来源，且只读来源不可编辑
        for item in &scan.items {
            assert!(!item.source.is_empty());
            if item.source == "btm" || item.source == "embedded" {
                assert!(!item.editable, "只读来源不能标成可禁用");
            }
        }
    }

    /// T-039：提权脚本的转义（空格、单引号、中文）
    #[test]
    fn elevated_move_script_quotes_paths_safely() {
        let script = elevated_move_script(
            "/Library/LaunchDaemons/my agent's job.plist",
            "/Users/x/Library/Application Support/maclean/backup",
        );
        assert!(script.starts_with("mkdir -p '"));
        // 单引号必须按 POSIX 规则写成 '\'' 四字符形式，否则命令会被拆坏
        assert!(script.contains("'\\''"), "单引号必须转义: {}", script);
        assert!(
            script.contains("Application Support"),
            "含空格的目录要保持整体"
        );
        assert!(script.trim_end().ends_with("/"), "mv 目标必须是目录");
    }

    /// T-039：只有系统级 launchd 项可能要求提权
    #[test]
    fn elevation_is_only_required_for_system_launchd() {
        let mk = |scope: &str, source: &str, path: &str| StartupItem {
            label: "x".into(),
            plist: PathBuf::from(path),
            scope: scope.into(),
            enabled: true,
            source: source.into(),
            editable: true,
        };
        assert!(!needs_elevation(&mk(
            "user",
            "launchd",
            "/Users/x/Library/LaunchAgents/a.plist"
        )));
        assert!(!needs_elevation(&mk(
            "system",
            "btm",
            "/Library/LaunchDaemons/a.plist"
        )));
        // 不存在的系统目录 → 保守判定为需要提权
        // 只有 unix 分支会去看目录权限；Windows 上 needs_elevation 恒 false（无 launchd）
        #[cfg(unix)]
        assert!(needs_elevation(&mk(
            "system",
            "launchd",
            "/Library/NopeNotHere/a.plist"
        )));
        #[cfg(not(unix))]
        assert!(!needs_elevation(&mk(
            "system",
            "launchd",
            "/Library/NopeNotHere/a.plist"
        )));
    }

    /// T-061 正向：从真实文件读（走文件 IO，而不是只测纯函数）。
    #[test]
    fn read_label_reads_top_level_from_file() {
        let tmp = std::env::temp_dir().join(format!("maclean_label_ok_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("ok.plist");
        std::fs::write(
            &f,
            br#"<?xml version="1.0"?>
<plist version="1.0"><dict>
  <key>EnvironmentVariables</key><dict><key>Label</key><string>wrong</string></dict>
  <key>Label</key><string>com.right.one</string>
</dict></plist>"#,
        )
        .unwrap();
        assert_eq!(read_label(&f).as_deref(), Some("com.right.one"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
