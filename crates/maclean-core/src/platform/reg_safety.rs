//! 注册表备份的可信性校验
//!
//! 这个模块刻意**不做** `cfg(target_os)` 限定，尽管它只服务于 Windows 侧。
//!
//! 原因：`platform::windows_backup` 整体是 `#[cfg(target_os = "windows")]`，
//! 代码写进去在本机（macOS）既编译不到也测不到。而这里的判定是最后一道关
//! ——通过后紧接着就是 `reg import`（往注册表里写东西），写完就追不回来了。

// H-02：不再用 `#![allow(dead_code)]` 掩盖"校验函数彻底失去调用点"。本模块
// 已由 platform/mod.rs 声明为 `pub mod`，公开 API 在 macOS 开发机上也有
// 消费者（windows_backup.rs 的源码断言）与本机行为测试。

use std::path::Path;

// =========================================================================
//  注册表备份清单（F-09 / B-06）：定义放在无 cfg 模块，便于本机行为测试
// =========================================================================

/// 一次注册表备份的记录
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RegBackupEntry {
    /// 时间戳字符串（yyyy-MM-dd HH:mm:ss，用于显示与分批）
    pub timestamp: String,
    /// 备份来源（如 win_disable_telemetry）
    pub source: String,
    /// .reg 备份文件完整路径
    pub reg_file: String,
    /// 原始注册表键路径（如 HKLM\SOFTWARE\...）
    pub reg_key: String,
}

/// 备份清单
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RegBackupManifest {
    pub entries: Vec<RegBackupEntry>,
}

/// F-09：解析备份清单。损坏 JSON 必须返回 Err，绝不 `unwrap_or_default`
/// 静默清空 —— 那会让所有备份条目凭空消失，还原入口失效。
pub fn parse_reg_manifest(content: &str) -> Result<RegBackupManifest, String> {
    serde_json::from_str::<RegBackupManifest>(content)
        .map_err(|e| format!("备份清单解析失败，拒绝按空清单继续: {}", e))
}

/// B-06：按 `(timestamp, source)` 分组，返回**最后一批**的索引。
///
/// 旧实现取 `entries.last().source` 后把历史上所有同 source 的 `.reg` 全
/// import；同 source 连续备份两次会把旧值一起写回。这里锁定最后一次备份
/// 那一批（时间戳相同的一批）。
pub fn last_backup_batch(keys: &[(String, String)]) -> Vec<usize> {
    let Some((last_t, last_s)) = keys.last() else {
        return Vec::new();
    };
    keys.iter()
        .enumerate()
        .filter(|(_, (t, s))| t == last_t && s == last_s)
        .map(|(i, _)| i)
        .collect()
}

/// F-09：powershell 取时间失败时的回退时间戳。
///
/// 用 SystemTime 秒 + pid + 进程内递增序号，永不为空、彼此唯一，
/// 避免退化为 `_<source>_<key>.reg` 后被 `reg export /y` 覆盖旧备份。
pub fn fallback_file_stamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}_{}", secs, std::process::id(), seq)
}

/// 把 hive 别名统一为规范全称。
///
/// 注意：这里**只**做别名，不做语义合并。HKCU 与 HKU\<当前 SID>、HKCR 与
/// HKCU\Software\Classes、HKCC 与 HKLM\SYSTEM\...\CurrentControlSet 在语义上
/// 可能相关，但不是同一个字符串身份；把它们互相映射会让备份跨 hive 写入。
fn canonical_hive(component: &str) -> Option<&'static str> {
    match component.to_ascii_lowercase().as_str() {
        "hklm" | "hkey_local_machine" => Some("hkey_local_machine"),
        "hkcu" | "hkey_current_user" => Some("hkey_current_user"),
        "hku" | "hkey_users" => Some("hkey_users"),
        "hkcr" | "hkey_classes_root" => Some("hkey_classes_root"),
        "hkcc" | "hkey_current_config" => Some("hkey_current_config"),
        _ => None,
    }
}

/// 把注册表键拆成可比较的完整组件。
///
/// - 同时接受 `\` 和 `/`，忽略重复/尾部分隔符；
/// - hive 与其余组件大小写不敏感；
/// - WOW6432Node 原样保留（仅统一大小写），不能把 32/64 位视图合并；
/// - 非空组件内的空格不做 trim：注册表键名可以包含空格，过度归一化会把
///   两个不同键误认成同一个。
///
/// 无法识别 hive 时返回 `None`，调用方必须 fail-closed。
fn key_components(key: &str) -> Option<Vec<String>> {
    let mut raw = key.split(['\\', '/']).filter(|s| !s.is_empty());
    let hive = canonical_hive(raw.next()?)?;
    let mut components = Vec::new();
    components.push(hive.to_string());
    components.extend(raw.map(|component| component.to_lowercase()));
    Some(components)
}

/// `child` 是否位于 `parent` 子树内（含自身）
///
/// 必须按**完整组件**比较。`"HKLM\\Software\\ensed"` 是 `"HKLM\\Software\\e"`
/// 的字符串前缀，但并不是它的子键 —— 只比前缀会把别人的子树认进来。
/// 两边都必须是受支持的完整 hive 路径，避免相对路径在无效身份上恒真。
pub fn key_is_within(child: &str, parent: &str) -> bool {
    let (Some(c), Some(p)) = (key_components(child), key_components(parent)) else {
        return false;
    };
    c.len() >= p.len() && c.iter().zip(p.iter()).all(|(a, b)| a == b)
}

/// 从 .reg 文件内容里取出它要写入的注册表键列表
///
/// 格式形如：
/// ```text
/// Windows Registry Editor Version 5.00
///
/// [HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Bar]
/// "Name"="value"
/// [-HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Gone]   ; 删除键
/// ```
///
/// 注意 `[-...]` 是**删除**键的形式，同样要算进来 —— 它比加值更危险。
pub fn reg_file_keys(content: &str) -> Vec<String> {
    parse_reg_sections(content, false).unwrap_or_default()
}

/// 解析所有 `[HKEY...]` / `[-HKEY...]` 段。
///
/// `strict = true` 时，疑似段头但无法完整解析的行直接报错。不能忽略这种行：
/// 若 `reg.exe` 与我们对畸形文本的解释不同，忽略它就可能形成校验盲区。
fn parse_reg_sections(content: &str, strict: bool) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for (line_no, raw) in content.lines().enumerate() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some(end) = rest.rfind(']') else {
            if strict {
                return Err(format!(
                    "备份文件第 {} 行的注册表键段格式无效，拒绝导入",
                    line_no + 1
                ));
            }
            continue;
        };
        let suffix = rest[end + 1..].trim();
        if !suffix.is_empty() && !suffix.starts_with(';') {
            if strict {
                return Err(format!(
                    "备份文件第 {} 行的注册表键段含无法识别的后缀，拒绝导入",
                    line_no + 1
                ));
            }
            continue;
        }

        // 不 trim 键名内部或两端的空格：它们可能是真实键名的一部分。
        let inner = &rest[..end];
        let key = inner.strip_prefix('-').unwrap_or(inner);
        if key.is_empty() {
            if strict {
                return Err(format!(
                    "备份文件第 {} 行没有注册表键名，拒绝导入",
                    line_no + 1
                ));
            }
            continue;
        }
        keys.push(key.to_string());
    }
    Ok(keys)
}

/// 按 BOM 解码 `.reg` 字节流。
///
/// Windows `reg export` 在常见系统上生成带 FF FE BOM 的 UTF-16LE；手工导出或
/// 较新的工具也可能生成 UTF-8/BOM。这里不使用 lossy 解码：截断的 UTF-16、
/// 非法 UTF-8、UTF-16BE/UTF-32 或伪造 BOM 都必须失败，不能靠替换字符绕过
/// 后面的 hive/子树判断。
pub fn decode_reg_content(bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("备份文件为空，拒绝导入".to_string());
    }

    let text = if let Some(payload) = bytes.strip_prefix(&[0xff, 0xfe]) {
        if payload.starts_with(&[0x00, 0x00]) {
            return Err("不支持 UTF-32LE 编码的 .reg 备份，拒绝导入".to_string());
        }
        if payload.len() % 2 != 0 {
            return Err("UTF-16LE 备份长度为奇数，文件可能已截断，拒绝导入".to_string());
        }
        #[allow(clippy::chunks_exact_to_as_chunks)] // 保持 Rust 1.77 MSRV
        let units: Vec<u16> = payload
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16(&units)
            .map_err(|e| format!("UTF-16LE 备份含无效字符（{}），拒绝导入", e))?
    } else if let Some(payload) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        std::str::from_utf8(payload)
            .map_err(|e| format!("UTF-8 BOM 备份内容无效（{}），拒绝导入", e))?
            .to_string()
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        return Err("不支持 UTF-16BE 编码的 .reg 备份，拒绝导入".to_string());
    } else if bytes.starts_with(&[0x00, 0x00, 0xfe, 0xff]) {
        return Err("不支持 UTF-32BE 编码的 .reg 备份，拒绝导入".to_string());
    } else {
        std::str::from_utf8(bytes)
            .map_err(|e| {
                format!(
                    "备份文件既不是有效 UTF-8，也没有受支持的 UTF-16LE BOM: {}",
                    e
                )
            })?
            .to_string()
    };

    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// 校验真实 `.reg` 文档头。只有注册表编辑器 5.00 格式被接受。
fn validate_reg_header(content: &str) -> Result<(), String> {
    let first = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| "备份文件没有注册表文档头，拒绝导入".to_string())?;
    if !first.eq_ignore_ascii_case("Windows Registry Editor Version 5.00")
        && !first.eq_ignore_ascii_case("REGEDIT4")
    {
        return Err(format!(
            "备份文件不是受支持的 Windows Registry Editor 5.00/REGEDIT4 文档（首行: {}），拒绝导入",
            first.chars().take(80).collect::<String>()
        ));
    }
    Ok(())
}

/// 备份文件是否落在我们自己的备份目录内
///
/// `canonical_candidate` 必须由调用方先做 `canonicalize()`：原始路径可能是软链
/// 或含 `..`，先 canonicalize 再比较才不会被指向别处的文件骗过。
pub fn file_is_within_backup_dir(canonical_candidate: &Path, canonical_root: &Path) -> bool {
    canonical_candidate == canonical_root || canonical_candidate.starts_with(canonical_root)
}

/// 校验一条备份项是否可以安全地被执行 `reg import`
///
/// 三重检查，任一不过都拒绝：
/// 1. 文件内容非空且确实声明了要写的键
/// 2. 声明的键全部落在 `entry.reg_key` 子树内 —— 防止 manifest 或 .reg 文件被
///    换掉后偷渡无关注册表键
/// 3. `entry.reg_key` 本身是我们认知内的根（HKLM/HKCU/HKU/HKCR/HKCC，且至少
///    带一个子键组件），不是 `HKCR\\*` 之类的通配面
///
/// `content` 直接接收文件字节：按 BOM 支持 UTF-16LE / UTF-8，调用方不能先做
/// lossy 解码。返回 Ok(()) 表示放行，Err 里是给用户看的拒绝原因。
pub fn validate_backup_file(reg_key: &str, path: &Path) -> Result<(), String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("读取备份文件 {} 失败: {}", path.display(), e))?;
    validate_backup_entry_content(reg_key, &bytes)
}

pub fn validate_backup_entry_content(
    reg_key: &str,
    content: impl AsRef<[u8]>,
) -> Result<(), String> {
    if reg_key.contains('*') {
        return Err(format!("备份键 {} 含通配符，拒绝导入", reg_key));
    }
    if !root_is_expected(reg_key) {
        return Err(format!("备份键 {} 不在受支持的根下，拒绝导入", reg_key));
    }

    let content = decode_reg_content(content.as_ref())?;
    validate_reg_header(&content)?;
    let keys = parse_reg_sections(&content, true)?;
    if keys.is_empty() {
        return Err("备份文件里没有任何注册表键，拒绝导入".to_string());
    }

    for k in &keys {
        if !root_is_expected(k) {
            return Err(format!(
                "备份文件声明的键 {} 不是完整的受支持 hive 子键，拒绝导入",
                k
            ));
        }
        if !key_is_within(k, reg_key) {
            return Err(format!(
                "备份文件试图写入范围外的键 {}（备份源为 {}），拒绝导入",
                k, reg_key
            ));
        }
    }

    Ok(())
}

/// 备份键的根是否在预期范围内（B-09）
///
/// 接受 HKLM/HKCU/HKU/HKCR/HKCC 及其全称别名，但**至少再带一个子键组件**：
/// 单独一个 `HKEY_LOCAL_MACHINE` 会让 `key_is_within` 退化成该 hive 内恒真——
/// manifest 里把 `reg_key` 改成裸 hive，任意 HKLM 键都能通过子树检查。
/// 另外拒绝 `*` 通配面。WOW6432Node 不会被删除或合并。
fn root_is_expected(reg_key: &str) -> bool {
    if reg_key.contains('*') {
        return false;
    }
    key_components(reg_key)
        .map(|components| {
            // HKU 的第二段是用户 hive 标识（SID/.DEFAULT），不是业务子键；
            // 只写到 HKU\<SID> 仍等于开放整个用户 hive。
            let min_depth = if components.first().map(String::as_str) == Some("hkey_users") {
                3
            } else {
                2
            };
            components.len() >= min_depth
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- key_is_within ----------

    #[test]
    fn within_checks_whole_components_not_prefix() {
        // 只比字符串前缀会把 "ensed" 当成 "e" 的子键
        assert!(key_is_within(
            r"HKLM\SOFTWARE\Foo\Bar",
            r"HKLM\SOFTWARE\Foo"
        ));
        assert!(!key_is_within(
            r"HKLM\SOFTWARE\EvilExtra",
            r"HKLM\SOFTWARE\Ev"
        ));
        assert!(key_is_within(r"HKLM\SOFTWARE\Foo", r"HKLM\SOFTWARE\Foo"));
        // 换 hive 不算
        assert!(!key_is_within(r"HKCU\SOFTWARE\Foo", r"HKLM\SOFTWARE\Foo"));
    }

    #[test]
    fn within_is_case_insensitive_and_slash_tolerant() {
        assert!(key_is_within(
            r"hklm\software\foo\bar",
            r"HKLM\SOFTWARE\Foo"
        ));
        // 正斜杠也要能拆：reg import 认它，我们不认就会漏判
        assert!(key_is_within("HKLM/SOFTWARE/Foo/Bar", r"HKLM\SOFTWARE\Foo"));
        assert!(!key_is_within("HKLM/SOFTWARE/Foo/Bar", r"HKLM\SOFTWARE\Ba"));
    }

    // ---------- reg_file_keys ----------

    #[test]
    fn parses_keys_including_deletion_form() {
        let content = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "\r\n",
            r"[HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Bar]",
            "\r\n",
            "\"Name\"=dword:00000001\r\n",
            "\r\n",
            r"[-HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Gone]",
            "\r\n",
        );
        let keys = reg_file_keys(content);
        assert_eq!(
            keys,
            vec![
                r"HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Bar".to_string(),
                r"HKEY_LOCAL_MACHINE\SOFTWARE\Foo\Gone".to_string(),
            ]
        );
    }

    #[test]
    fn junk_content_yields_no_keys() {
        assert!(reg_file_keys("").is_empty());
        assert!(reg_file_keys("not a reg file at all").is_empty());
        assert!(reg_file_keys("[unterminated").is_empty());
    }

    // ---------- validate_backup_entry_content ----------

    #[test]
    fn legit_backup_passes() {
        let content = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            r"[HKEY_CURRENT_USER\SOFTWARE\maclean\test]",
            "\r\n",
            "\"a\"=\"b\"\r\n",
        );
        assert!(
            validate_backup_entry_content(r"HKEY_CURRENT_USER\SOFTWARE\maclean\test", content)
                .is_ok()
        );
    }

    #[test]
    fn tampered_reg_file_smuggling_other_keys_is_rejected() {
        // 这是本模块要挡的核心场景：manifest.json 位于用户可写的 %APPDATA%，
        // 换个 reg_file 或改个文件内容，就能借"还原"往任意位置写注册表。
        let evil = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\maclean\\ok]\r\n",
            "\"a\"=\"b\"\r\n",
            // 偷渡：往 Run 键写持久化
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run]\r\n",
            "\"Evil\"=\"C:\\\\Windows\\\\Temp\\\\evil.exe\"\r\n",
        );
        let err = validate_backup_entry_content(r"HKEY_LOCAL_MACHINE\SOFTWARE\maclean\ok", evil)
            .unwrap_err();
        assert!(
            err.contains("范围外"),
            "错误信息应当说明是越界写入，实际: {}",
            err
        );
    }

    #[test]
    fn empty_and_hive_less_backup_keys_are_rejected() {
        let content = r#"[HKEY_CURRENT_USER\SOFTWARE\x]"#;
        // 空 reg_key：子树检查会退化成恒真，必须先卡住 root
        assert!(validate_backup_entry_content("", content).is_err());
        // 未知 hive
        assert!(validate_backup_entry_content(r"HKEY_ELSEWHERE\x", content).is_err());
        // 空内容
        assert!(validate_backup_entry_content(r"HKEY_CURRENT_USER\SOFTWARE\x", "").is_err());
    }

    // ---------- WIN-R06 / TR-3.6：hive 别名与子树身份 ----------

    const HIVES: &[(&str, &str)] = &[
        ("HKLM", "HKEY_LOCAL_MACHINE"),
        ("HKCU", "HKEY_CURRENT_USER"),
        ("HKU", "HKEY_USERS"),
        ("HKCR", "HKEY_CLASSES_ROOT"),
        ("HKCC", "HKEY_CURRENT_CONFIG"),
    ];

    fn reg_document(key: &str) -> String {
        format!(
            "Windows Registry Editor Version 5.00\r\n\r\n[{}]\r\n\"Value\"=\"ok\"\r\n",
            key
        )
    }

    #[test]
    fn tr36_abbreviated_and_full_hive_aliases_validate_in_both_directions() {
        for (short, full) in HIVES {
            let manifest_short = format!(r"{}\SOFTWARE\MacLean\Test", short);
            let reg_full = format!(r"{}\SOFTWARE\MacLean\Test\Child", full);
            assert!(
                validate_backup_entry_content(&manifest_short, reg_document(&reg_full)).is_ok(),
                "缩写 manifest {} 应接受全称 .reg {}",
                manifest_short,
                reg_full
            );
            assert!(root_is_expected(&manifest_short));

            let manifest_full = format!(r"{}\SOFTWARE\MacLean\Test", full);
            let reg_short = format!(r"{}\SOFTWARE\MacLean\Test\Child", short);
            assert!(
                validate_backup_entry_content(&manifest_full, reg_document(&reg_short)).is_ok(),
                "全称 manifest {} 应接受缩写 .reg {}",
                manifest_full,
                reg_short
            );
        }
    }

    #[test]
    fn tr36_key_identity_normalizes_case_slashes_duplicates_and_trailing_separators() {
        assert!(key_is_within(
            r"hkey_local_machine/software//maclean/test/child/",
            r"HKLM\Software\MacLean\Test\\"
        ));
        assert!(key_is_within(
            r"HKCU\SOFTWARE\MacLean\Test\",
            r"hkcu/software/maclean/test"
        ));
        assert!(!key_is_within(
            r"HKLM\SOFTWARE\MacLean\TestOther",
            r"HKLM\SOFTWARE\MacLean\Test"
        ));
        // 空格可能是真实键名的一部分，不能 trim 后把两个键混同。
        assert!(!key_is_within(
            r"HKLM\SOFTWARE\MacLean\Test ",
            r"HKLM\SOFTWARE\MacLean\Test"
        ));
        // 尾部斜杠只表示分隔，不改变 hive 或键身份。
        assert!(root_is_expected(r"HKCC\SOFTWARE\MacLean\Test\"));
    }

    #[test]
    fn tr36_cross_hive_cross_vendor_and_out_of_subtree_are_rejected() {
        let cross_hive = reg_document(r"HKEY_CURRENT_USER\SOFTWARE\MacLean\Test");
        assert!(validate_backup_entry_content(
            r"HKEY_LOCAL_MACHINE\SOFTWARE\MacLean\Test",
            &cross_hive
        )
        .is_err());
        assert!(!key_is_within(
            r"HKU\S-1-5-21-1000\SOFTWARE\MacLean\Test",
            r"HKCU\SOFTWARE\MacLean\Test"
        ));
        // HKCR 是独立的合并视图身份，不能借 HKCU\Software\Classes 与它混同。
        assert!(!key_is_within(
            r"HKCU\SOFTWARE\Classes\MacLean.Test",
            r"HKCR\MacLean.Test"
        ));

        let other_vendor = reg_document(
            r"HKEY_LOCAL_MACHINE\SOFTWARE\OtherVendor\OtherProduct\CurrentVersion\Run",
        );
        let err = validate_backup_entry_content(
            r"HKEY_LOCAL_MACHINE\SOFTWARE\MacLean\Test",
            &other_vendor,
        )
        .unwrap_err();
        assert!(err.contains("范围外"), "实际错误: {}", err);

        // manifest 被改到另一厂商、原 .reg 未变：同样不能通过。
        let original = reg_document(r"HKEY_CURRENT_USER\SOFTWARE\MacLean\Test");
        assert!(validate_backup_entry_content(
            r"HKEY_CURRENT_USER\SOFTWARE\OtherVendor\OtherProduct",
            &original
        )
        .is_err());

        // 即使缩写/全称混用，越界判断仍按完整组件执行。
        assert!(!key_is_within(
            r"HKEY_LOCAL_MACHINE\SOFTWARE\MacLean\TestEvil",
            r"HKLM\SOFTWARE\MacLean\Test"
        ));
    }

    #[test]
    fn tr36_wow6432node_view_is_preserved_not_merged_with_64bit_view() {
        assert!(key_is_within(
            r"HKLM\SOFTWARE\WOW6432Node\MacLean\Test\Child",
            r"HKEY_LOCAL_MACHINE\SOFTWARE\wow6432node\MacLean\Test"
        ));
        assert!(!key_is_within(
            r"HKLM\SOFTWARE\WOW6432Node\MacLean\Test",
            r"HKLM\SOFTWARE\MacLean\Test"
        ));
        assert!(!key_is_within(
            r"HKLM\SOFTWARE\MacLean\Test",
            r"HKLM\SOFTWARE\WOW6432Node\MacLean\Test"
        ));
    }

    // ---------- WIN-R26 / TR-3.7：.reg BOM 与编码 ----------

    fn utf16le_bytes(text: &str, include_bom: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        if include_bom {
            bytes.extend_from_slice(&[0xff, 0xfe]);
        }
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn tr37_utf16le_and_utf8_bom_backups_validate_with_real_reg_text() {
        let text = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "\r\n",
            "[HKEY_CURRENT_USER\\SOFTWARE\\MacLean\\编码测试]\r\n",
            "\"Path\"=hex(2):43,00,3a,00,5c,00,4f,00,4b,00,00,00\r\n",
            "\"Count\"=dword:00000001\r\n",
            "\"Data\"=hex:01,00,00,00\r\n",
            "\"Multi\"=hex(7):61,00,00,00,62,00,00,00,00,00,00,00\r\n",
        );
        let manifest = r"HKCU\SOFTWARE\MacLean\编码测试";

        let utf16 = utf16le_bytes(text, true);
        assert!(
            validate_backup_entry_content(manifest, &utf16).is_ok(),
            "带 BOM 的 UTF-16LE reg export 必须可校验"
        );

        let mut utf8_bom = vec![0xef, 0xbb, 0xbf];
        utf8_bom.extend_from_slice(text.as_bytes());
        assert!(
            validate_backup_entry_content(manifest, &utf8_bom).is_ok(),
            "带 BOM 的 UTF-8 .reg 必须可校验"
        );
        assert!(validate_backup_entry_content(manifest, text.as_bytes()).is_ok());
    }

    #[test]
    fn tr37_empty_invalid_forged_and_bad_encoding_fail_without_panic() {
        // 使用全称根，确保反向用例失败于文档/编码/子树检查，而不是旧实现
        // 不认识缩写 hive，避免“错误原因碰巧正确”的假覆盖。
        let manifest = r"HKEY_CURRENT_USER\SOFTWARE\MacLean\Test";
        assert!(validate_backup_entry_content(manifest, b"").is_err());
        assert!(validate_backup_entry_content(manifest, b"\xff\xfe").is_err());
        assert!(validate_backup_entry_content(manifest, b"not a registry file").is_err());
        assert!(validate_backup_entry_content(
            manifest,
            reg_document(r"HKCU\SOFTWARE\MacLean\Test").replace(
                "Windows Registry Editor Version 5.00",
                "Forged Registry Header",
            ),
        )
        .is_err());

        // 奇数字节、非法 UTF-8、UTF-16BE BOM 都必须明确拒绝，不能 panic。
        assert!(validate_backup_entry_content(manifest, [0xff, 0xfe, 0x41]).is_err());
        // 孤立高代理项：长度为偶数也不能被 lossy 解码偷偷替换后放行。
        assert!(validate_backup_entry_content(manifest, [0xff, 0xfe, 0x00, 0xd8]).is_err());
        assert!(validate_backup_entry_content(manifest, [0xc3, 0x28]).is_err());
        assert!(
            validate_backup_entry_content(manifest, [0xfe, 0xff, 0x00, 0x5b, 0x00, 0x48]).is_err()
        );
        // 只有伪造头和越界键，不得因文本里出现合法 manifest 名称而放行。
        let forged = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "[HKEY_CURRENT_USER\\SOFTWARE\\MacLean\\Test]\r\n",
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\OtherVendor\\Run]\r\n",
        );
        assert!(validate_backup_entry_content(manifest, forged.as_bytes()).is_err());
    }

    #[test]
    fn tr37_backup_file_reads_original_bytes_and_rejects_missing_file() {
        let unique = fallback_file_stamp();
        let dir = std::env::temp_dir().join(format!("maclean-reg-safety-{}", unique));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("utf16le.reg");
        let text = reg_document(r"HKEY_CURRENT_USER\SOFTWARE\MacLean\Test");
        std::fs::write(&path, utf16le_bytes(&text, true)).unwrap();
        assert!(validate_backup_file(r"HKCU\SOFTWARE\MacLean\Test", &path).is_ok());

        let missing = dir.join("missing.reg");
        assert!(validate_backup_file(r"HKCU\SOFTWARE\MacLean\Test", &missing).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tr37_utf16le_cross_hive_and_tampered_vendor_are_rejected() {
        for key in [
            r"HKEY_LOCAL_MACHINE\SOFTWARE\\MacLean\Test",
            r"HKEY_CURRENT_USER\SOFTWARE\OtherVendor\OtherProduct",
        ] {
            let bytes = utf16le_bytes(&reg_document(key), true);
            assert!(
                validate_backup_entry_content(r"HKEY_CURRENT_USER\SOFTWARE\MacLean\Test", &bytes)
                    .is_err(),
                "UTF-16LE 中的越界键必须拒绝: {}",
                key
            );
        }
    }

    // ---------- file_is_within_backup_dir ----------

    #[test]
    fn backup_file_must_live_under_backup_root() {
        let root = Path::new("/Users/bob/.maclean/backup/registry");
        assert!(file_is_within_backup_dir(
            Path::new("/Users/bob/.maclean/backup/registry/a.reg"),
            root
        ));
        // 逃逸到别处（调用方已 canonicalize，所以 ../ 已展开）
        assert!(!file_is_within_backup_dir(
            Path::new("/Users/bob/evil.reg"),
            root
        ));
        // 父目录不是子目录
        assert!(!file_is_within_backup_dir(
            Path::new("/Users/bob/.maclean/backup"),
            root
        ));
    }

    // ---------- 调用点检查 ----------
    //
    // 老规矩：纯函数再对，没人调用就是死代码。windows_backup.rs 在本机编译不到
    // （cfg(windows)），只能用源码级检查保证"还原入口确实接了这道校验"。

    /// H-02：断言**调用表达式**而非裸字符串包含 —— 把调用注释掉但保留
    /// 字符串的老坑必须挡住。
    fn has_live_call(body: &str, needle: &str) -> bool {
        body.lines().any(|line| {
            let t = line.trim();
            !t.starts_with("//") && !t.starts_with('*') && t.contains(needle)
        })
    }

    #[test]
    fn restore_entrypoint_actually_validates() {
        // H-02：按 `\nmod tests` 切出生产段，避免把测试模块自己的字符串数进去。
        let src = include_str!("windows_backup.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        let restore = prod[prod
            .find("pub fn restore_last_backup")
            .expect("restore_last_backup 不见了")..]
            .split("\npub fn ")
            .next()
            .unwrap();

        assert!(
            has_live_call(restore, "validate_backup_file("),
            "restore_last_backup 没有接入按原始字节读取的内容校验，reg import 失去防护"
        );
        assert!(
            has_live_call(restore, "file_is_within_backup_dir("),
            "restore_last_backup 没有校验 .reg 文件是否位于备份目录内"
        );
        // B-08：reg import 必须用 canonicalize 后的同一路径。
        assert!(
            has_live_call(restore, "canonical_file"),
            "reg import 未使用 canonicalize 后的路径"
        );
        assert!(
            !restore.contains("[\"import\", &entry.reg_file]"),
            "reg import 又退回使用 manifest 里的原始字符串路径"
        );
    }

    #[test]
    fn export_success_is_content_validated_before_manifest_append() {
        let src = include_str!("windows_backup.rs");
        let prod = src.split("\nmod tests").next().unwrap_or(src);
        let backup = prod[prod
            .find("pub fn backup_registry_key")
            .expect("backup_registry_key 不见了")..]
            .split("\npub fn ")
            .next()
            .unwrap();
        let validation = backup
            .find("validate_backup_file(")
            .expect("reg export 成功后没有读取并校验 .reg 内容");
        let manifest_append = backup
            .find("manifest.entries.push")
            .expect("备份函数不再追加 manifest");
        assert!(
            validation < manifest_append,
            "必须先验证导出内容，成功后才能写入 manifest"
        );
    }

    // ---------- B-09 ----------

    #[test]
    fn b09_bare_hive_and_wildcard_keys_are_rejected() {
        let content = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run]\r\n",
            "\"Evil\"=\"C:\\\\evil.exe\"\r\n",
        );
        // 裸 hive：子树检查恒真，必须拒绝
        assert!(validate_backup_entry_content("HKEY_LOCAL_MACHINE", content).is_err());
        assert!(validate_backup_entry_content(r"HKEY_LOCAL_MACHINE\*", content).is_err());
        // 反向验证：把 root_is_expected 改回只校验 hive，第一条断言必红。
        // 合法业务前缀仍放行（别把正常备份误杀）
        assert!(validate_backup_entry_content(
            r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            content
        )
        .is_ok());
    }

    // ---------- B-06 ----------

    #[test]
    fn b06_only_the_last_batch_is_selected_for_same_source() {
        let k = |t: &str| (t.to_string(), "win_disable_telemetry".to_string());
        let keys = vec![
            k("2026-01-01 10:00:00"),
            k("2026-01-01 10:00:00"),
            k("2026-01-01 10:00:01"),
            k("2026-01-01 10:00:01"),
        ];
        // 同 source 连续备份两次 → 只还原第二批（索引 2、3）
        assert_eq!(last_backup_batch(&keys), vec![2, 3]);
        assert!(last_backup_batch(&[]).is_empty());
    }

    // ---------- F-09 ----------

    #[test]
    fn f09_corrupt_manifest_is_rejected_not_silently_emptied() {
        assert!(parse_reg_manifest("{\"entries\": [").is_err());
        assert!(parse_reg_manifest("").is_err());
        assert_eq!(
            parse_reg_manifest("{\"entries\":[]}")
                .unwrap()
                .entries
                .len(),
            0
        );
        // 反向验证：改回 unwrap_or_default，第一条断言必红。
    }

    #[test]
    fn f09_fallback_stamp_is_nonempty_and_unique() {
        let a = fallback_file_stamp();
        let b = fallback_file_stamp();
        assert!(!a.is_empty());
        assert_ne!(a, b, "回退时间戳必须唯一，避免覆盖旧 .reg 备份");
    }
}
