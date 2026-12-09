//! Windows 真机慢用例 —— 专供 nightly 的 `cargo test … -- --ignored`。
//!
//! # 为什么要有这个文件
//!
//! `.github/workflows/windows-ci.yml` 里「单元测试（nightly 追加 --ignored 慢夹具）」
//! 这一步此前在 Windows 上只跑得到 2 条硬编码 macOS 路径的用例（路径不存在 → 直接
//! return），`real_machine_gc.rs` 又被 `#![cfg(target_os = "macos")]` 整文件排除，
//! 于是这一步"绿"得毫无信息量，抓不到任何 Windows 侧的漂移。
//!
//! 这里补上真正依赖 Windows 真机状态、又**完全只读**的慢用例：
//! 读四个 Run 键、解码 `StartupApproved`、解析 `System32\Tasks` 下的真实任务 XML、
//! 解析服务的 `Start` 值、确认回收站根目录与回收站口径。全部不写注册表、不改任务、
//! 不动服务，跑多少遍都安全。
//!
//! 默认 `#[ignore]`：这些用例要起 `reg.exe`、递归几百个任务 XML、扫一万多条服务项，
//! 日常 push 跑会拖慢反馈；每夜跑一次足够发现"只在 Windows 上漂"的问题。
//!
//! 本地（macOS）无法执行，只能交叉编译验证：
//! `cargo xwin test --target x86_64-pc-windows-msvc -p maclean-core --test windows_slow_sampling -- --list`

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

use maclean_core::backup::RecoveryOutcome;
use maclean_core::scanner::windows_startup::{
    approval_enabled, decode_task_xml, parse_hex_bytes, parse_reg_query_values,
    parse_services_start, parse_startup_approved, parse_task_xml, scan_windows_startup, split_id,
    startup_approved_key, task_name_from_rel, RUN_KEYS,
};

/// 跑一条命令，返回 (是否退码 0, stdout+stderr 原始字节)。命令本身起不来时才返回 None。
///
/// 保留原始字节：真机上 `reg.exe` 的管道编码不一定是 UTF-8，
/// 断言失败时要能看出到底是"空输出"还是"编码不对"，否则只能瞎猜。
fn run_bytes(program: &str, args: &[&str]) -> Option<(bool, Vec<u8>)> {
    let out = Command::new(program).args(args).output().ok()?;
    let mut bytes = out.stdout;
    bytes.extend_from_slice(&out.stderr);
    Some((out.status.success(), bytes))
}

fn run(program: &str, args: &[&str]) -> Option<(bool, String)> {
    run_bytes(program, args).map(|(ok, bytes)| (ok, String::from_utf8_lossy(&bytes).into_owned()))
}

/// 前 48 字节的十六进制，用于看清编码（UTF-16LE 会是 `48 00 4b 00 ...`）
fn hex_head(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(48)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn system32_tasks_root() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string()))
        .join("System32/Tasks")
}

/// 递归收集 `System32\Tasks` 下的任务定义文件（与采集层同样的遍历口径，
/// 含系统任务 —— 这里要的是"解析器能吃下真实 XML"，不只是用户任务）。
fn collect_task_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_task_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn run_registry_sources_are_queryable() {
    let mut readable = 0usize;
    let mut values = 0usize;
    for (key, _scope) in RUN_KEYS {
        let Some((ok, bytes)) = run_bytes("reg", &["query", key]) else {
            panic!("reg.exe 起不来，无法查询 {key}");
        };
        if !ok {
            // 键不存在（精简镜像 / 新 profile 的常见情况）是正常情况，不算失败
            eprintln!("跳过不存在的键: {key}");
            continue;
        }
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            // 退码 0 但没有任何输出：空键，采不到值是正常的
            eprintln!("{} 退码 0 但输出为空（空键），跳过", key);
            continue;
        }
        readable += 1;
        let out = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            out.contains("HKEY_"),
            "reg query 退码 0 但输出里没有键名: {key}\n前 48 字节(hex): {}\n文本: {:?}",
            hex_head(&bytes),
            out.chars().take(200).collect::<String>()
        );
        let parsed = parse_reg_query_values(&out);
        values += parsed.len();
        for (name, cmd) in &parsed {
            assert!(!name.trim().is_empty(), "{key} 解析出空值名");
            assert!(!cmd.trim().is_empty(), "{key} 的 {name} 解析出空命令");
        }
    }
    assert!(readable > 0, "四个 Run 键一条都读不到，reg query 全失败");
    eprintln!(
        "Run 来源：可读 {}/{} 个键，共 {} 个值",
        readable,
        RUN_KEYS.len(),
        values
    );
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn startup_approved_state_decodes() {
    let mut decoded = 0usize;
    let mut present = false;
    for (key, _scope) in RUN_KEYS {
        let approved_key = startup_approved_key(key).expect("Run 键应能映射出 StartupApproved 键");
        let Some((ok, out)) = run("reg", &["query", &approved_key]) else {
            panic!("reg.exe 起不来，无法查询 {approved_key}");
        };
        if !ok {
            continue;
        }
        present = true;
        // 1) 真实输出必须能被解析成 (值名, 启用态)
        let states = parse_startup_approved(&out);
        for (name, _enabled) in &states {
            assert!(!name.trim().is_empty(), "{approved_key} 解析出空值名");
        }
        decoded += states.len();
        // 2) 原始 12 字节状态值必须能单独解码，且与批量解析口径一致
        for line in out.lines() {
            let mut cols = line.split_whitespace().collect::<Vec<_>>();
            let Some(pos) = cols.iter().position(|c| *c == "REG_BINARY") else {
                continue;
            };
            if pos + 1 >= cols.len() {
                continue;
            }
            let hex = cols.drain(pos + 1..).collect::<Vec<_>>().join("");
            let bytes = parse_hex_bytes(&hex)
                .unwrap_or_else(|| panic!("StartupApproved 值无法解码: {line}"));
            assert!(!bytes.is_empty(), "StartupApproved 值解码为空: {line}");
            // 不 panic 即可：启用/禁用两种都可能
            let _ = approval_enabled(&bytes);
        }
    }
    if !present {
        eprintln!("跳过：本机没有任何 StartupApproved 键（新建用户/精简镜像的常见情况）");
        return;
    }
    eprintln!("StartupApproved：解码 {decoded} 条状态值");
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn scheduled_tasks_parse_from_system32() {
    let root = system32_tasks_root();
    assert!(root.is_dir(), "计划任务目录不存在: {}", root.display());
    let mut files = Vec::new();
    collect_task_files(&root, &mut files);
    assert!(!files.is_empty(), "{} 下一个任务文件都没有", root.display());

    let mut parsed = 0usize;
    let mut unreadable = 0usize;
    let mut undecodable = 0usize;
    let mut bad_name = 0usize;
    for p in &files {
        // 真机文件是 UTF-16LE + BOM：必须走 decode_task_xml，
        // `read_to_string` 会一个都读不出来（这正是这条用例要守的回归点）
        let Ok(bytes) = std::fs::read(p) else {
            unreadable += 1;
            continue;
        };
        let Some(xml) = decode_task_xml(&bytes) else {
            undecodable += 1;
            continue;
        };
        let Some((command, _enabled)) = parse_task_xml(&xml) else {
            continue;
        };
        parsed += 1;
        if parsed <= 3 {
            eprintln!("样例任务: {} -> {}", p.display(), command);
        }
        let rel = p.strip_prefix(&root).unwrap_or(p).display().to_string();
        let name = task_name_from_rel(&rel);
        if !name.starts_with('\\') || name.trim_end() == "\\" {
            bad_name += 1;
        }
    }
    assert!(
        parsed >= 5,
        "只解析出 {parsed} 个任务（{} 个文件，{unreadable} 个读不了，{undecodable} 个解码失败），解析器与真机格式不符",
        files.len()
    );
    assert_eq!(
        undecodable, 0,
        "{undecodable} 个任务文件编码无法识别（应为 UTF-16LE+BOM）"
    );
    assert_eq!(
        bad_name, 0,
        "{bad_name} 个任务名不符合 schtasks 口径（应以 \\ 开头）"
    );
    eprintln!(
        "计划任务：{} 个文件，成功解析 {parsed} 个，读不了 {unreadable} 个，解码失败 {undecodable} 个",
        files.len()
    );
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn services_registry_start_values_parse() {
    let Some((ok, out)) = run(
        "reg",
        &[
            "query",
            r"HKLM\SYSTEM\CurrentControlSet\Services",
            "/s",
            "/v",
            "Start",
        ],
    ) else {
        panic!("reg.exe 起不来，无法查询服务表");
    };
    assert!(ok, "查询服务表失败:\n{out}");
    let services = parse_services_start(&out);
    assert!(
        services.len() > 50,
        "只解析出 {} 个服务，明显少于真实镜像",
        services.len()
    );
    let auto = services.iter().filter(|(_, start)| *start == 2).count();
    assert!(
        auto > 0,
        "{} 个服务里没有任何 Start=2 的自动启动项",
        services.len()
    );
    for (name, start) in services.iter().take(3) {
        eprintln!("样例服务: {name} Start={start}");
    }
    eprintln!("服务：共 {} 项，自动启动 {auto} 项", services.len());
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn recycle_bin_present_and_outcome_policy() {
    // 1) 真机上回收站根目录必须在 —— 这是 T-060 回收站分支的前提
    let root = Path::new(r"C:\$Recycle.Bin");
    assert!(root.is_dir(), "回收站根目录不存在: {}", root.display());
    let mut sids = 0usize;
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                sids += 1;
            }
        }
    }
    eprintln!("回收站：根目录存在，{} 个 SID 子目录", sids);

    // 2) 落点口径：Windows + 走回收站 → RecycleBin；不回收 → Permanent
    assert_eq!(
        RecoveryOutcome::of(true, "windows"),
        RecoveryOutcome::RecycleBin
    );
    assert_eq!(
        RecoveryOutcome::of(false, "windows"),
        RecoveryOutcome::Permanent
    );
    assert!(RecoveryOutcome::of(true, "windows").user_recoverable());
    assert!(!RecoveryOutcome::of(false, "windows").user_recoverable());
    eprintln!(
        "回收站口径: {}",
        RecoveryOutcome::of(true, "windows").hint()
    );
}

#[test]
#[ignore = "Windows 真机慢用例：只读采样注册表 / 计划任务 / 服务 / 回收站"]
fn full_startup_scan_smoke() {
    let started = std::time::Instant::now();
    let scan = scan_windows_startup();
    let elapsed = started.elapsed();

    assert!(!scan.coverage.is_empty(), "采集结果没有任何来源说明");
    for c in &scan.coverage {
        eprintln!("来源 {} [{}] {}", c.source, c.state, c.detail);
    }
    // 采集层必须显式说明 UWP 不采集，不能冒充"0 项"
    let uwp = scan
        .coverage
        .iter()
        .find(|c| c.source == "uwp")
        .expect("缺少 uwp 的覆盖说明");
    assert_eq!(uwp.state, "unavailable");

    for item in &scan.items {
        assert!(
            split_id(&item.plist).is_some(),
            "启动项标识无法还原: {}",
            item.label
        );
        assert!(!item.source.is_empty(), "启动项缺少来源: {}", item.label);
    }
    eprintln!(
        "全量启动项：{} 项，{} 个来源，耗时 {:?}",
        scan.items.len(),
        scan.coverage.len(),
        elapsed
    );
}
