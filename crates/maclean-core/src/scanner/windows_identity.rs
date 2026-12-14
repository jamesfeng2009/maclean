//! Windows 应用与卸载身份的纯逻辑。
//!
//! 此模块不依赖 `reg.exe`，因此完整 ID、快照和归属反例可以在所有开发平台
//! 执行。真正的注册表枚举/命令执行仍由 `windows_apps` 与 Windows E2E 验证。

use super::win_protection::WindowsAppInfo;

/// 构造不依赖 `reg.exe` 输出大小写的完整注册表身份。
pub fn format_registry_id(hive: &str, view: &str, full_key: &str) -> String {
    format!("{hive}|{view}|{}", full_key.trim().replace('/', "\\"))
}

/// 规范化后的完整注册表身份。
///
/// `hive` 与 `full_key` 都使用长 hive 名和 `\` 分隔符并转小写；注册表键及
/// 值名本身不区分大小写。比较时必须连同 `view` 一起比较，不能只看 `full_key`
/// ——HKLM32/HKLM64 可能同时枚举出同一条路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryIdentity {
    pub hive: String,
    pub view: String,
    pub full_key: String,
}

impl RegistryIdentity {
    /// 稳定、大小写/斜杠归一化的存储键；不合并 32/64 位视图。
    pub fn storage_key(&self) -> String {
        format!("{}|{}|{}", self.hive, self.view, self.full_key)
    }
}

/// 规范化不带 view 的注册表键路径。残留扫描不区分 32/64 位视图时，
/// 仍必须保留完整路径及 hive，不能只按最后一个叶子名授权。
pub fn normalize_registry_key_path(key: &str) -> Option<String> {
    normalize_full_key(key)
}

fn canonical_hive(hive: &str) -> Option<&'static str> {
    if hive.eq_ignore_ascii_case("HKLM") || hive.eq_ignore_ascii_case("HKEY_LOCAL_MACHINE") {
        Some("hkey_local_machine")
    } else if hive.eq_ignore_ascii_case("HKCU") || hive.eq_ignore_ascii_case("HKEY_CURRENT_USER") {
        Some("hkey_current_user")
    } else if hive.eq_ignore_ascii_case("HKU") || hive.eq_ignore_ascii_case("HKEY_USERS") {
        Some("hkey_users")
    } else if hive.eq_ignore_ascii_case("HKCR") || hive.eq_ignore_ascii_case("HKEY_CLASSES_ROOT") {
        Some("hkey_classes_root")
    } else if hive.eq_ignore_ascii_case("HKCC") || hive.eq_ignore_ascii_case("HKEY_CURRENT_CONFIG")
    {
        Some("hkey_current_config")
    } else {
        None
    }
}

fn normalize_full_key(full_key: &str) -> Option<String> {
    let mut components = full_key
        .trim()
        .split(['\\', '/'])
        .filter(|component| !component.is_empty());
    let hive = canonical_hive(components.next()?)?;
    let rest: Vec<String> = components
        .map(|component| component.to_ascii_lowercase())
        .collect();
    if rest.is_empty() {
        return None;
    }
    Some(format!("{hive}\\{}", rest.join("\\")))
}

/// 规范化 `HKLM|64|HKEY_LOCAL_MACHINE\...`（或 `HKLM/...` 形式的键路径）。
///
/// hive 前缀与完整键路径的根必须一致，避免把 `HKCU|64|HKLM\...` 这种拼接
/// 当成另一个身份。通配符、空键和未知 view 一律无效。
pub fn normalize_registry_id(id: &str) -> Option<RegistryIdentity> {
    let mut parts = id.trim().splitn(3, '|');
    let raw_hive = parts.next()?.trim();
    let view = parts.next()?.trim();
    let raw_key = parts.next()?.trim();
    let hive = canonical_hive(raw_hive)?;
    if !matches!(view, "32" | "64")
        || raw_key.is_empty()
        || raw_key.contains('*')
        || raw_key.contains('\0')
    {
        return None;
    }
    let full_key = normalize_full_key(raw_key)?;
    let key_hive = full_key.split('\\').next()?;
    if key_hive != hive {
        return None;
    }
    Some(RegistryIdentity {
        hive: hive.to_string(),
        view: view.to_string(),
        full_key,
    })
}

/// 完整 ID 是否指向扫描器支持的 Win32 Uninstall 直接子键。
///
/// 精确重查只能读取这些根下的一个产品键，不能借“完整 ID”查询任意注册表
/// 路径。32/64 view 必须与显式 WOW6432Node 路径一致，且不允许继续下钻子键。
pub fn is_supported_uninstall_registry_identity(id: &RegistryIdentity) -> bool {
    let Some(prefix) = id.full_key.strip_prefix(&format!("{}\\", id.hive)) else {
        return false;
    };
    let root = match (id.hive.as_str(), id.view.as_str()) {
        ("hkey_local_machine" | "hkey_current_user", "64") => {
            "software\\microsoft\\windows\\currentversion\\uninstall\\"
        }
        ("hkey_local_machine" | "hkey_current_user", "32") => {
            "software\\wow6432node\\microsoft\\windows\\currentversion\\uninstall\\"
        }
        _ => return false,
    };
    let Some(leaf) = prefix.strip_prefix(root) else {
        return false;
    };
    !leaf.is_empty() && !leaf.contains('\\')
}

/// 解析 `uninstall:<registry-id>` 中的完整键路径。
///
/// 保留旧接口的切片返回形式；新代码需要做相等比较时应使用
/// [`normalize_registry_id`]，以同时获得 hive/key 的规范化结果。
pub fn parse_registry_id(id: &str) -> Option<(&str, &str, &str)> {
    normalize_registry_id(id)?;
    let mut parts = id.trim().splitn(3, '|');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// 卸载选择器解析结果。
enum AppKeyQuery {
    Exact(RegistryIdentity),
    Bare(String),
}

fn parse_app_key_query(requested: &str) -> Result<AppKeyQuery, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Err("空的 Windows 卸载标识".to_string());
    }
    let candidate = requested
        .strip_prefix("uninstall:")
        .unwrap_or(requested)
        .trim();
    if candidate.is_empty() {
        return Err("空的 Windows 卸载标识".to_string());
    }

    // 完整 ID 可以带 `uninstall:`，也可以完全不带前缀。只要出现 `|`，
    // 就必须是合法完整 ID，不能在解析失败后退回裸 key 匹配。
    if candidate.contains('|') {
        return normalize_registry_id(candidate)
            .map(AppKeyQuery::Exact)
            .ok_or_else(|| "无效或不一致的 Windows 卸载注册表 ID".to_string());
    }
    Ok(AppKeyQuery::Bare(candidate.to_string()))
}

/// 在已扫描应用列表中按完整 ID 或唯一裸键名选择应用（纯逻辑）。
///
/// - 完整 ID：hive、view、完整键路径全部相等，绝不退化为只比较末段/full_key；
/// - `uninstall:<key_name>`：只有裸键名全局唯一时才接受；
/// - 0 个匹配返回 `Ok(None)`，多个匹配返回 `Err`，不“取第一个”。
pub fn select_app_by_key(
    apps: &[WindowsAppInfo],
    requested: &str,
) -> Result<Option<WindowsAppInfo>, String> {
    match parse_app_key_query(requested)? {
        AppKeyQuery::Exact(id) => {
            let matches: Vec<_> = apps
                .iter()
                .filter(|app| {
                    app.registry_id
                        .as_deref()
                        .and_then(normalize_registry_id)
                        .is_some_and(|current| current == id)
                })
                .collect();
            match matches.len() {
                0 => Ok(None),
                1 => Ok(Some(matches[0].clone())),
                _ => Err("完整卸载 ID 匹配多个应用记录，已拒绝执行".to_string()),
            }
        }
        AppKeyQuery::Bare(key_name) => {
            let matches: Vec<_> = apps
                .iter()
                .filter(|app| app.key_name.trim().eq_ignore_ascii_case(key_name.trim()))
                .collect();
            match matches.len() {
                0 => Ok(None),
                1 => Ok(Some(matches[0].clone())),
                _ => Err(format!(
                    "卸载标识 {key_name} 对应多个安装位置，请重新扫描并选择完整安装项"
                )),
            }
        }
    }
}

/// UWP PackageFullName 必须是 `Name_Version_Arch_ResourceId_PublisherId`。
/// 只允许包标识字符；它会进入 PowerShell 单引号字符串，必须在执行前拒绝
/// 引号、空白、路径分隔符以及裸 Name/不完整标识。ResourceId 可以为空，
/// 因而普通包常见形式是 `Name_1.2.3.4_x64__publisher`（连续两个下划线）。
pub fn valid_uwp_package_full_name(package: &str) -> bool {
    let package = package.trim();
    if package.is_empty()
        || package.len() > 512
        || !package
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return false;
    }
    let parts: Vec<&str> = package.split('_').collect();
    if parts.len() != 5 {
        return false;
    }
    let [name, version, arch, resource_id, publisher] =
        <[&str; 5]>::try_from(parts).expect("length checked");
    !name.is_empty()
        && !version.is_empty()
        && version.split('.').count() >= 3
        && version
            .split('.')
            .all(|segment| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()))
        && !arch.is_empty()
        && !publisher.is_empty()
        && resource_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

/// 在当前 UWP 扫描结果中按完整 PackageFullName 精确选择。
pub fn select_uwp_by_package(
    apps: &[WindowsAppInfo],
    package_full_name: &str,
) -> Result<WindowsAppInfo, String> {
    if !valid_uwp_package_full_name(package_full_name) {
        return Err("UWP PackageFullName 格式无效，已阻止执行".to_string());
    }
    let matches: Vec<_> = apps
        .iter()
        .filter(|app| app.is_uwp && app.key_name.eq_ignore_ascii_case(package_full_name.trim()))
        .collect();
    match matches.len() {
        0 => Err("目标 UWP 应用已不存在，请重新扫描".to_string()),
        1 => Ok(matches[0].clone()),
        _ => Err("UWP PackageFullName 匹配多个记录，已拒绝执行".to_string()),
    }
}

/// 调用方传入的 path 必须与 expected 是同一个应用，防止“A 快照 + B 命令”。
pub fn uninstall_path_matches_app(path: &str, expected: &WindowsAppInfo) -> Result<(), String> {
    let reject = || "卸载路径与扫描应用快照不一致，已阻止执行".to_string();
    if let Some(package) = path.strip_prefix("uwp:") {
        if expected.is_uwp && expected.key_name.eq_ignore_ascii_case(package.trim()) {
            return Ok(());
        }
        return Err(reject());
    }
    let uninstall_target = path
        .strip_prefix("uninstall:")
        .or_else(|| (!path.contains(':') && path.contains('|')).then_some(path));
    if let Some(target) = uninstall_target {
        if expected.is_uwp {
            return Err(reject());
        }
        let target = target.trim();
        if let (Ok(query), Some(registry_id)) = (
            parse_app_key_query(path),
            expected
                .registry_id
                .as_deref()
                .and_then(normalize_registry_id),
        ) {
            if let AppKeyQuery::Exact(requested) = query {
                if requested == registry_id {
                    return Ok(());
                }
                return Err(reject());
            }
        }
        if expected.key_name.trim().eq_ignore_ascii_case(target)
            || expected
                .key_name
                .strip_prefix("dir:")
                .is_some_and(|name| name.eq_ignore_ascii_case(target))
        {
            return Ok(());
        }
        return Err(reject());
    }
    if let Some(target) = path.strip_prefix("dir:") {
        if expected.is_uwp || expected.registry_id.is_some() {
            return Err(reject());
        }
        let expected_dir = expected.key_name.strip_prefix("dir:").unwrap_or("");
        let same_dir = windows_path_components(target) == windows_path_components(expected_dir);
        let matches_install_location =
            expected
                .install_location
                .as_deref()
                .is_some_and(|location| {
                    windows_path_components(target) == windows_path_components(location)
                });
        if same_dir && matches_install_location {
            return Ok(());
        }
        return Err(reject());
    }
    Err("未知的卸载路径格式".to_string())
}

fn windows_path_components(path: &str) -> Vec<String> {
    path.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .split('\\')
        .filter(|component| !component.is_empty())
        .map(|component| component.to_ascii_lowercase())
        .collect()
}

/// 目录直接发现项没有注册表命令可重查；执行前必须证明卸载器位于该应用
/// 安装目录内，且目录形状通过残留删除同款结构闸门。
pub fn validate_directory_uninstall_target(app: &WindowsAppInfo) -> Result<(), String> {
    if app.is_uwp || app.registry_id.is_some() || !app.key_name.starts_with("dir:") {
        return Err("不是目录直接发现的卸载项".to_string());
    }
    let install_location = app
        .install_location
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "目录卸载项缺少安装位置，已阻止执行".to_string())?;
    if !super::residual_match::is_deletable_fs_path(install_location) {
        return Err("目录卸载项的安装路径未通过安全闸门，已阻止执行".to_string());
    }

    let command = app
        .quiet_uninstall_string
        .as_deref()
        .or(app.uninstall_string.as_deref())
        .ok_or_else(|| "目录卸载项缺少卸载命令".to_string())?;
    let (executable, _) = crate::uninstall_cmd::parse_uninstall_command(command);
    let install = windows_path_components(install_location);
    let exe = windows_path_components(&executable);
    let safe_relative = |components: &[String]| {
        !components
            .iter()
            .any(|component| component == "." || component == "..")
    };
    let within = install.len() >= 2
        && exe.len() > install.len()
        && safe_relative(&install)
        && safe_relative(&exe)
        && exe.starts_with(&install);
    if !within {
        return Err("卸载器不在扫描确认的安装目录内，已阻止执行".to_string());
    }
    let decision = crate::safety::gate_decision(install_location, "Windows 卸载程序");
    if !decision.is_safe() {
        let reason = decision.reason().unwrap_or("路径未通过安全闸门");
        return Err(format!("目录卸载项未通过中心安全闸门，已阻止：{reason}"));
    }
    Ok(())
}

/// 卸载前必须保持不变的身份与命令字段。
///
/// 不使用 `estimated_size` 等易变展示字段，也不忽略 UninstallString 的
/// 变化：扫描后被其他安装器改写的命令绝不能按旧确认执行。
pub fn uninstall_fingerprint(app: &WindowsAppInfo) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        app.name.trim(),
        app.publisher.as_deref().unwrap_or("").trim(),
        app.display_version.as_deref().unwrap_or("").trim(),
        app.install_location.as_deref().unwrap_or("").trim(),
        app.uninstall_string.as_deref().unwrap_or("").trim(),
        app.quiet_uninstall_string.as_deref().unwrap_or("").trim(),
        app.registry_id.as_deref().unwrap_or("").trim(),
    )
}

/// 扫描后如卸载信息发生变化，必须要求重新扫描/确认，不能执行旧命令。
pub fn assert_uninstall_snapshot_unchanged(
    expected: &WindowsAppInfo,
    current: &WindowsAppInfo,
) -> Result<(), String> {
    if uninstall_fingerprint(expected) != uninstall_fingerprint(current) {
        return Err(format!(
            "应用 {} 的卸载信息在扫描后发生变化，已阻止执行，请重新扫描并确认",
            expected.name
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(hive: &str, view: &str, key: &str, command: &str) -> WindowsAppInfo {
        WindowsAppInfo {
            name: "Acme Widget".into(),
            install_location: Some(r"C:\Program Files\Acme\Widget".into()),
            uninstall_string: Some(command.into()),
            quiet_uninstall_string: None,
            estimated_size: None,
            publisher: Some("Acme Inc".into()),
            display_version: Some("7.2.1".into()),
            key_name: "{SAME-PRODUCT-CODE}".into(),
            registry_id: Some(format_registry_id(hive, view, key)),
            is_uwp: false,
            system_component: false,
        }
    }

    #[test]
    fn directory_uninstall_identity_uses_full_path_not_display_name() {
        let mut expected = app("HKLM", "64", "unused", "unused");
        expected.registry_id = None;
        expected.key_name = r"dir:C:\Program Files\Acme".into();
        expected.install_location = Some(r"C:\Program Files\Acme".into());

        assert!(uninstall_path_matches_app(r"dir:C:\Program Files\Acme", &expected).is_ok());
        assert!(uninstall_path_matches_app(r"dir:c:/program files/acme/", &expected).is_ok());
        assert!(uninstall_path_matches_app(r"dir:Acme", &expected).is_err());
        assert!(uninstall_path_matches_app(r"dir:C:\Program Files (x86)\Acme", &expected).is_err());

        expected.install_location = Some(r"D:\Elsewhere\Acme".into());
        assert!(uninstall_path_matches_app(r"dir:C:\Program Files\Acme", &expected).is_err());
    }

    #[test]
    fn registry_id_round_trips_hive_view_and_full_subkey() {
        let id = format_registry_id(
            "HKLM",
            "32",
            r"HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
        );
        let (hive, view, key) = parse_registry_id(&id).expect("valid id");
        assert_eq!(hive, "HKLM");
        assert_eq!(view, "32");
        assert!(key.contains("WOW6432Node"));

        assert!(parse_registry_id("HKLM|64|").is_none());
        assert!(parse_registry_id("HKLM|arm|SOFTWARE\\X").is_none());
        assert!(parse_registry_id("EVIL|64|SOFTWARE\\X").is_none());
        assert!(parse_registry_id("HKLM|64|SOFTWARE\\*").is_none());
    }

    #[test]
    fn exact_uninstall_query_is_limited_to_supported_product_roots_and_view() {
        let valid = [
            r"HKCU|64|HKEY_CURRENT_USER\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
            r"HKLM|64|HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
            r"HKCU|32|HKEY_CURRENT_USER\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
            r"HKLM|32|HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
        ];
        for raw in valid {
            let id = normalize_registry_id(raw).expect("valid identity");
            assert!(
                is_supported_uninstall_registry_identity(&id),
                "should be supported: {raw}"
            );
        }

        let invalid = [
            r"HKCU|64|HKEY_CURRENT_USER\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            r"HKCU|64|HKEY_CURRENT_USER\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Acme\Sub",
            r"HKCU|32|HKEY_CURRENT_USER\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
            r"HKCU|64|HKEY_CURRENT_USER\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
            r"HKLM|64|HKEY_LOCAL_MACHINE\SOFTWARE\Acme",
            r"HKU|64|HKEY_USERS\S-1-5-21\Software\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
        ];
        for raw in invalid {
            if let Some(id) = normalize_registry_id(raw) {
                assert!(
                    !is_supported_uninstall_registry_identity(&id),
                    "must reject unsupported query: {raw}"
                );
            }
        }
    }

    #[test]
    fn same_key_name_in_different_hives_has_different_identity() {
        let hklm64 = app(
            "HKLM",
            "64",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
            "C:\\old.exe /uninstall",
        );
        let hklm32 = app(
            "HKLM",
            "32",
            r"HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
            "C:\\old32.exe /uninstall",
        );
        let hkcu = app(
            "HKCU",
            "64",
            r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
            "C:\\user.exe /uninstall",
        );
        let ids = [
            hklm64.registry_id.as_ref().unwrap(),
            hklm32.registry_id.as_ref().unwrap(),
            hkcu.registry_id.as_ref().unwrap(),
        ];
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            3
        );
    }

    #[test]
    fn snapshot_accepts_unchanged_and_rejects_command_tampering() {
        let expected = app("HKCU", "64", r"HKCU\SOFTWARE\Acme\Widget", "old.exe /u");
        let current = expected.clone();
        assert_uninstall_snapshot_unchanged(&expected, &current).unwrap();

        let mut tampered = current.clone();
        tampered.uninstall_string = Some("powershell -ExecutionPolicy Bypass -evil".into());
        assert!(assert_uninstall_snapshot_unchanged(&expected, &tampered).is_err());

        let mut tampered_version = current.clone();
        tampered_version.display_version = Some("9.9.9".into());
        assert!(assert_uninstall_snapshot_unchanged(&expected, &tampered_version).is_err());

        let mut tampered_location = current;
        tampered_location.install_location = Some(r"C:\OtherProduct".into());
        assert!(assert_uninstall_snapshot_unchanged(&expected, &tampered_location).is_err());
    }

    fn selected_command(apps: &[WindowsAppInfo], query: &str) -> Option<String> {
        select_app_by_key(apps, query)
            .expect("selection should not be ambiguous/invalid")
            .and_then(|app| app.uninstall_string)
    }

    #[test]
    fn full_id_is_accepted_with_or_without_uninstall_prefix_and_normalized() {
        let target = app(
            "HKLM",
            "64",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{X}",
            r"C:\target\uninstall.exe",
        );
        let apps = vec![target.clone()];
        let raw = target.registry_id.as_deref().unwrap();
        assert_eq!(
            selected_command(&apps, raw).as_deref(),
            Some(r"C:\target\uninstall.exe")
        );
        assert_eq!(
            selected_command(&apps, &format!("uninstall:{raw}")).as_deref(),
            Some(r"C:\target\uninstall.exe")
        );

        let normalized_query = raw
            .replacen("HKLM|64|", "hkey_local_machine|64|", 1)
            .replace('\\', "/")
            .to_ascii_lowercase();
        assert_eq!(
            selected_command(&apps, &normalized_query).as_deref(),
            Some(r"C:\target\uninstall.exe")
        );
    }

    #[test]
    fn same_key_name_in_hklm64_hklm32_and_hkcu_requires_full_identity() {
        let full = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{SAME}";
        let mut hklm64 = app("HKLM", "64", full, r"C:\hklm64.exe /u");
        hklm64.key_name = "{SAME}".into();
        let mut hklm32 = app("HKLM", "32", full, r"C:\hklm32.exe /u");
        hklm32.key_name = "{SAME}".into();
        let mut hkcu = app(
            "HKCU",
            "64",
            r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{SAME}",
            r"C:\hkcu.exe /u",
        );
        hkcu.key_name = "{SAME}".into();
        let apps = vec![hklm64.clone(), hklm32.clone(), hkcu.clone()];

        for query in ["{SAME}", "uninstall:{SAME}"] {
            let error = select_app_by_key(&apps, query).expect_err("ambiguous bare key");
            assert!(error.contains("多个安装位置"), "{error}");
        }
        for target in [&hklm64, &hklm32, &hkcu] {
            let id = target.registry_id.as_deref().unwrap();
            assert_eq!(
                selected_command(&apps, id),
                target.uninstall_string,
                "full id must select exactly its own hive/view"
            );
        }
    }

    #[test]
    fn same_full_key_in_different_views_never_cross_matches() {
        // 刻意让 registry_id 的 full_key 完全相同，只有 view 不同。旧实现
        // 在 uninstall: 分支里会因只比较 full_key 得到两个匹配并拒绝；
        // 若“取第一个”则可能执行另一个视图的卸载命令。
        let full = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{SHARED}";
        let mut wide = app("HKLM", "64", full, "wide.exe");
        wide.key_name = "{SHARED}".into();
        let mut wow = app("HKLM", "32", full, "wow.exe");
        wow.key_name = "{SHARED}".into();
        let apps = vec![wide, wow];
        let wide_id = format_registry_id("HKLM", "64", full);
        let wow_id = format_registry_id("HKLM", "32", full);
        assert_eq!(
            selected_command(&apps, &wide_id).as_deref(),
            Some("wide.exe")
        );
        assert_eq!(selected_command(&apps, &wow_id).as_deref(), Some("wow.exe"));
    }

    #[test]
    fn forged_hive_view_and_unknown_ids_fail_closed() {
        let target = app("HKLM", "64", r"HKLM\SOFTWARE\Acme\Widget", "old.exe");
        let apps = vec![target];
        let invalid = [
            "EVIL|64|HKLM\\SOFTWARE\\Acme\\Widget",
            "HKCU|64|HKLM\\SOFTWARE\\Acme\\Widget",
            "HKLM|32|HKCU\\SOFTWARE\\Acme\\Widget",
            "HKLM|arm|HKLM\\SOFTWARE\\Acme\\Widget",
            "HKLM|64|",
            "HKLM|64|HKLM\\SOFTWARE\\*",
        ];
        for query in invalid {
            assert!(
                select_app_by_key(&apps, query).is_err(),
                "invalid id accepted: {query}"
            );
        }
        assert_eq!(
            select_app_by_key(&apps, "HKLM|64|HKLM\\SOFTWARE\\Acme\\Unknown").unwrap(),
            None
        );
        assert_eq!(select_app_by_key(&apps, "{UNKNOWN}").unwrap(), None);
        assert_eq!(
            select_app_by_key(&apps, "uninstall:HKLM|64|HKLM\\SOFTWARE\\Acme\\Unknown").unwrap(),
            None
        );
    }

    #[test]
    fn unique_bare_key_and_unknown_plain_id_keep_compatibility() {
        let mut target = app("HKCU", "64", r"HKCU\SOFTWARE\Acme\Unique", "u.exe");
        target.key_name = "{UNIQUE}".into();
        let apps = vec![target.clone()];
        assert_eq!(
            select_app_by_key(&apps, "uninstall:{unique}")
                .unwrap()
                .unwrap()
                .uninstall_string,
            target.uninstall_string
        );
        assert!(select_app_by_key(&apps, "{OTHER}").unwrap().is_none());
    }

    #[test]
    fn path_expected_pairing_and_uwp_injection_are_checked() {
        let mut win32 = app("HKCU", "64", r"HKCU\SOFTWARE\Acme\Widget", "old.exe");
        win32.key_name = "{WIDGET}".into();
        assert!(uninstall_path_matches_app("uninstall:{WIDGET}", &win32).is_ok());
        assert!(uninstall_path_matches_app("uninstall:{OTHER}", &win32).is_err());
        assert!(uninstall_path_matches_app(
            &format!("uninstall:{}", win32.registry_id.as_ref().unwrap()),
            &win32
        )
        .is_ok());
        assert!(uninstall_path_matches_app(win32.registry_id.as_ref().unwrap(), &win32).is_ok());
        let mut other = win32.clone();
        other.registry_id = Some(format_registry_id(
            "HKCU",
            "64",
            r"HKCU\SOFTWARE\Acme\Other",
        ));
        assert!(uninstall_path_matches_app(
            &format!("uninstall:{}", win32.registry_id.as_ref().unwrap()),
            &other
        )
        .is_err());

        let mut uwp = win32.clone();
        uwp.is_uwp = true;
        uwp.key_name = "Acme.Widget_1.0.0_x64__8weky".into();
        uwp.registry_id = None;
        assert!(uninstall_path_matches_app(&format!("uwp:{}", uwp.key_name), &uwp).is_ok());
        assert!(uninstall_path_matches_app("uwp:Other.Package_1.0", &uwp).is_err());
        assert!(!valid_uwp_package_full_name("x'; Remove-AppxPackage"));
        assert!(!valid_uwp_package_full_name("../evil"));
        assert!(!valid_uwp_package_full_name("Acme.Widget"));
        assert!(!valid_uwp_package_full_name("Other.Package_1.0"));
        assert!(!valid_uwp_package_full_name(
            "Acme.Widget_1.0.0.0_x64_only-four"
        ));
        assert!(valid_uwp_package_full_name(&uwp.key_name));
        assert!(valid_uwp_package_full_name(
            "Acme.Widget_1.0.0.0_x64_en-US_8weky"
        ));
    }

    fn dir_app(install: &str, command: &str) -> WindowsAppInfo {
        let mut app = app("HKCU", "64", r"HKCU\SOFTWARE\Acme\Ignored", command);
        app.key_name = "dir:Widget".into();
        app.registry_id = None;
        app.install_location = Some(install.into());
        app.uninstall_string = Some(command.into());
        app.quiet_uninstall_string = None;
        app
    }

    #[test]
    fn directory_uninstaller_must_stay_inside_confirmed_install_location() {
        let outside = dir_app(
            r"C:\Program Files\Acme\Widget",
            r"C:\Windows\System32\cmd.exe /c evil",
        );
        assert!(validate_directory_uninstall_target(&outside).is_err());

        let traversal = dir_app(
            r"C:\Program Files\Acme\Widget",
            r"C:\Program Files\Acme\Widget\..\..\evil.exe",
        );
        assert!(validate_directory_uninstall_target(&traversal).is_err());

        let wrong_kind = app("HKCU", "64", r"HKCU\SOFTWARE\Acme\Widget", "old.exe");
        assert!(validate_directory_uninstall_target(&wrong_kind).is_err());

        let valid = dir_app(
            r"C:\Program Files\Acme\Widget",
            r"C:\Program Files\Acme\Widget\uninstall.exe /S",
        );
        // 中心安全闸门可能因测试机策略拒绝；无论放行与否，都不能绕过前面的
        // 目录归属检查。这里仅固定合法路径不会因形状/归属被拒。
        match validate_directory_uninstall_target(&valid) {
            Ok(()) => {}
            Err(error) => assert!(!error.contains("不在扫描确认的安装目录内"), "{error}"),
        }
    }
}
