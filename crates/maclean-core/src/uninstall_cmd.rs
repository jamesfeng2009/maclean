//! T-036（W-12）：Windows 卸载命令的解析与提权脚本拼装。
//!
//! 刻意放在**无平台限定**的模块里：这两个函数是纯字符串处理，正是当年出 bug 的
//! 地方（`UninstallString` 被按空白硬切、提权串把参数塞进一对单引号），
//! 而 `scanner::windows_apps` 整个模块挂着 `#[cfg(target_os = "windows")]`，
//! 放那里等于只能等 Windows 真机才能发现回归。

/// 解析注册表里的 `UninstallString`
///
/// 旧实现按空白切分，只在整串以 `"` 开头时才认引号，于是这几类真实写法全都会错：
///
/// | 注册表里的写法 | 旧结果 | 现在 |
/// |---|---|---|
/// | `"C:\Program Files\App\uninst.exe"` | 正确 | 正确 |
/// | `C:\Program Files\App\uninst.exe /S` | exe 被截断成 `C:\Program` | 完整路径 |
/// | `MsiExec.exe /X{GUID},/qn` | 参数粘成一坨 | 逗号当分隔符 |
/// | `"C:\App\u.exe" "/f1 C:\a,b.log"` | 引号参数被拆散 | 引号内逗号不动 |
///
/// 规则：空白与**引号外**的逗号分隔 token；引号（单/双）内的内容原样保留，
/// 引号本身不进结果；未闭合的引号按"吃掉行尾"处理，不 panic。
pub fn parse_uninstall_command(cmd: &str) -> (String, Vec<String>) {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;

    for c in cmd.trim().chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    has_token = true;
                } else if c.is_whitespace() || c == ',' {
                    if has_token || !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                } else {
                    cur.push(c);
                    has_token = true;
                }
            }
        }
    }
    if has_token || !cur.is_empty() {
        tokens.push(cur);
    }

    if tokens.is_empty() {
        return (String::new(), Vec::new());
    }

    // 未加引号的路径带空格（`C:\Program Files\App\uninst.exe /S`）时，
    // 前几个 token 其实属于同一个路径。判据：token 里看不出可执行文件扩展名，
    // 就把下一个 token 接上；遇到以 `/`、`-` 开头的开关立刻停手，避免把参数吃进路径。
    let mut exe = tokens[0].clone();
    let mut next = 1usize;
    while !looks_executable(&exe) && next < tokens.len() && !is_switch(&tokens[next]) {
        exe.push(' ');
        exe.push_str(&tokens[next]);
        next += 1;
    }
    (exe, tokens[next..].to_vec())
}

/// 是否已经是个可执行文件路径（看扩展名，不要求文件真的存在）
fn looks_executable(s: &str) -> bool {
    let lower = s.trim_matches('"').to_ascii_lowercase();
    [".exe", ".com", ".bat", ".cmd", ".msi", ".ps1"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// 是否是命令行开关（`/S`、`-uninstall`、`--silent`）
fn is_switch(s: &str) -> bool {
    s.starts_with('/') || s.starts_with('-')
}

/// 生成提权卸载的 PowerShell 脚本
///
/// 旧实现把整串参数塞进一对单引号（`-ArgumentList '/S /D=C:\x'`），三个后果：
/// ① 带空格的参数被 PowerShell 当数组分隔符切开；② 参数里的 `,` 被当数组分隔；
/// ③ 参数里有单引号就直接语法错误。
///
/// 现在逐项生成字符串数组（`@('a','b')`），单引号按 PowerShell 规则双写；
/// 没有参数时省略 `-ArgumentList`，不传空数组。
pub fn powershell_elevated_script(exe_path: &str, args: &[String]) -> String {
    fn ps_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }
    let arg_list = if args.is_empty() {
        String::new()
    } else {
        let items: Vec<String> = args.iter().map(|a| ps_quote(a)).collect();
        format!(" -ArgumentList @({})", items.join(","))
    };
    format!(
        "Start-Process -FilePath {}{} -Verb RunAs -Wait -PassThru | Select-Object -ExpandProperty ExitCode",
        ps_quote(exe_path),
        arg_list
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_path_with_spaces_survives() {
        let (exe, args) = parse_uninstall_command(r#""C:\Program Files\App\uninst.exe""#);
        assert_eq!(exe, r"C:\Program Files\App\uninst.exe");
        assert!(args.is_empty());
    }

    /// 旧实现在这里会把 exe 截成 `C:\Program` —— 最典型的静默失败。
    #[test]
    fn unquoted_path_with_spaces_is_not_truncated() {
        let (exe, args) = parse_uninstall_command(r#"C:\Program Files\App\uninst.exe /S"#);
        assert_eq!(exe, r"C:\Program Files\App\uninst.exe");
        assert_eq!(args, vec!["/S"]);
    }

    #[test]
    fn commas_outside_quotes_split_and_inside_quotes_do_not() {
        let (exe, args) = parse_uninstall_command("MsiExec.exe /X{GUID},/qn");
        assert_eq!(exe, "MsiExec.exe");
        assert_eq!(args, vec!["/X{GUID}", "/qn"]);

        let (exe, args) = parse_uninstall_command(r#""C:\App\u.exe" "/f1 C:\a,b.log""#);
        assert_eq!(exe, r"C:\App\u.exe");
        assert_eq!(args, vec![r"/f1 C:\a,b.log"]);
    }

    #[test]
    fn empty_and_unterminated_quotes_do_not_panic() {
        assert_eq!(parse_uninstall_command("   "), (String::new(), Vec::new()));
        let (exe, args) = parse_uninstall_command(r#""C:\App\u.exe"#);
        assert_eq!(exe, r"C:\App\u.exe");
        assert!(args.is_empty());
    }

    #[test]
    fn elevated_script_never_joins_args_into_one_quoted_string() {
        let script = powershell_elevated_script(
            r"C:\Program Files\App\u.exe",
            &["/S".to_string(), r#"/D=C:\Program Files\App"#.to_string()],
        );
        assert!(
            script.contains(r#"-FilePath 'C:\Program Files\App\u.exe'"#),
            "{script}"
        );
        assert!(
            script.contains(r#"-ArgumentList @('/S','/D=C:\Program Files\App')"#),
            "{script}"
        );
        // 不能退化成单引号包住整串参数
        assert!(!script.contains(r#"'/S /D="#), "{script}");
    }

    #[test]
    fn elevated_script_escapes_single_quotes_and_omits_empty_args() {
        let script = powershell_elevated_script("C:\\a'b\\u.exe", &[]);
        assert!(script.contains("'C:\\a''b\\u.exe'"), "{script}");
        assert!(!script.contains("-ArgumentList"), "{script}");
    }
}
