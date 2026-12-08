//! T-031：`reg query <root> /s` 的整棵子树解析。
//!
//! 旧实现是"先列一级子键，再对每个子键单独 `reg query`"：300 个应用的机器上
//! 就是 300+ 次进程冷启动（每次 150–400ms），`app-cache` 扫描十几秒起步，
//! 而且任何一次超时都只影响那一个应用 —— 慢得没有痕迹。
//!
//! 现在一次 `/s` 把整棵 Uninstall 树取回来，由本模块把输出切成
//! 「子键 → 值表」，之后在内存里遍历。解析是纯字符串处理，因此放在
//! **无平台限定**的模块里，开发机（macOS）上可以直接测。

use std::collections::BTreeMap;

/// 一个注册表子键与它的值（键名保留完整路径，值名保留原始大小写）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegKeyValues {
    pub path: String,
    pub values: BTreeMap<String, String>,
}

impl RegKeyValues {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// 值名不区分大小写地取值（注册表值名本身大小写不敏感）
    pub fn get_ci(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 解析 `reg query <root> /s` 的输出
///
/// 真实输出形态：
///
/// ```text
/// HKEY_LOCAL_MACHINE\SOFTWARE\...\Uninstall\7-Zip
///     DisplayName    REG_SZ    7-Zip 23.01
///     InstallLocation    REG_SZ    C:\Program Files\7-Zip
///     NoModify    REG_DWORD    0x1
/// ```
///
/// 三个必须容忍的点：
/// - 子键可能是 `HKEY_CURRENT_USER\...`，也可能在 32 位视图下同一路径重复出现；
/// - 值数据里含空格（`C:\Program Files\7-Zip`）甚至含 `REG_` 字样；
/// - 空值（`DisplayName    REG_SZ    `）—— 数据为空串，不能因此丢掉整行。
pub fn parse_reg_query_subtree(output: &str) -> Vec<RegKeyValues> {
    let mut keys: Vec<RegKeyValues> = Vec::new();

    for raw in output.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        // 未缩进且以 HKEY 开头 → 新的子键
        if !raw.starts_with(' ') && !raw.starts_with('\t') && raw.starts_with("HKEY") {
            keys.push(RegKeyValues {
                path: raw.trim().to_string(),
                values: BTreeMap::new(),
            });
            continue;
        }
        let Some(current) = keys.last_mut() else {
            continue;
        };
        let line = raw.trim();
        if let Some((name, value)) = split_value_line(line) {
            current.values.insert(name, value);
        }
    }

    keys
}

/// 把 `DisplayName    REG_SZ    data` 切成 `(DisplayName, data)`
///
/// 类型 token 是第一个 `REG_` 开头的字段：名字是它之前的部分（`(Default)` 表示默认值），
/// 数据是类型 token 之后的部分（原样保留，含空格）。
fn split_value_line(line: &str) -> Option<(String, String)> {
    let upper = line.to_ascii_uppercase();
    let pos = upper.find("REG_")?;
    // 类型 token 必须在字段起始位置（前面是空白），否则说明它是数据的一部分
    let before = &line[..pos];
    if !before.is_empty() && !before.ends_with(' ') && !before.ends_with('\t') {
        return None;
    }
    let name = before.trim();
    if name.is_empty() {
        return None;
    }
    // 跳过一个类型 token（到下一个空白为止）
    let rest = &line[pos..];
    let after_type = match rest.find([' ', '\t']) {
        Some(i) => &rest[i..],
        None => "",
    };
    Some((name.to_string(), after_type.trim_start().to_string()))
}

/// 值的常见形态：`1` / `0x1`
pub fn value_is_true(value: &str) -> bool {
    let v = value.trim();
    if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16)
            .map(|n| n != 0)
            .unwrap_or(false);
    }
    v == "1"
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\r
HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\7-Zip\r
    DisplayName    REG_SZ    7-Zip 23.01\r
    InstallLocation    REG_SZ    C:\\Program Files\\7-Zip\r
    UninstallString    REG_SZ    \"C:\\Program Files\\7-Zip\\Uninstall.exe\"\r
    EstimatedSize    REG_DWORD    0x1a00\r
    SystemComponent    REG_DWORD    0x1\r
\r
HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{GUID}\r
    DisplayName    REG_SZ    Microsoft Visual C++ 2015\r
    QuietUninstallString    REG_SZ    MsiExec.exe /X{GUID} /qn\r
";

    #[test]
    fn subtree_is_split_into_keys_with_values() {
        let keys = parse_reg_query_subtree(SAMPLE);
        assert_eq!(keys.len(), 2);
        assert!(keys[0].path.ends_with("Uninstall\\7-Zip"));
        assert_eq!(keys[0].get("DisplayName"), Some("7-Zip 23.01"));
        // 值数据里的空格必须原样保留
        assert_eq!(
            keys[0].get("InstallLocation"),
            Some("C:\\Program Files\\7-Zip")
        );
        assert_eq!(keys[0].get("EstimatedSize"), Some("0x1a00"));
        assert!(value_is_true(keys[0].get("SystemComponent").unwrap()));
        assert!(!value_is_true("0x0"));
        assert!(value_is_true("1"));
        assert!(!value_is_true("0"));
    }

    #[test]
    fn quoted_uninstall_string_keeps_quotes() {
        let keys = parse_reg_query_subtree(SAMPLE);
        assert_eq!(
            keys[0].get("UninstallString"),
            Some("\"C:\\Program Files\\7-Zip\\Uninstall.exe\"")
        );
    }

    /// 值名大小写不敏感；数据里出现 REG_ 也不该把类型判错
    #[test]
    fn value_lookup_is_case_insensitive_and_survives_reg_in_data() {
        let out = "HKEY_CURRENT_USER\\Software\\X\n    displayname    REG_SZ    Tool\n    Note    REG_SZ    set REG_SZ manually\n";
        let keys = parse_reg_query_subtree(out);
        assert_eq!(keys[0].get_ci("DisplayName"), Some("Tool"));
        assert_eq!(keys[0].get_ci("note"), Some("set REG_SZ manually"));
    }

    /// 空值、垃圾行、没有子键的输出版本都不能 panic
    #[test]
    fn empty_values_and_junk_lines_are_tolerated() {
        let out = "junk before any key\nHKEY_LOCAL_MACHINE\\X\n    DisplayName    REG_SZ    \n    BadLine\n";
        let keys = parse_reg_query_subtree(out);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].get("DisplayName"), Some(""));

        assert!(parse_reg_query_subtree("").is_empty());
        assert!(parse_reg_query_subtree("    DisplayName    REG_SZ    orphan\n").is_empty());
    }

    /// `(Default)` 值也要能取到
    #[test]
    fn default_value_is_parsed() {
        let out = "HKEY_CURRENT_USER\\Software\\Y\n    (Default)    REG_SZ    hello\n";
        let keys = parse_reg_query_subtree(out);
        assert_eq!(keys[0].get("(Default)"), Some("hello"));
    }
}
