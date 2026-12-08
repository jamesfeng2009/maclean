//! T-032：把 `assets/windows.manifest`（长路径感知 / DPI 感知 / asInvoked）和
//! 应用图标真正嵌进 Windows exe。
//!
//! 为什么手写而不用 `embed-resource`：本仓库对依赖很克制（`deny.toml` 卡
//! license/bans/advisories），多引一个 crate 只为了调一次 rc 不划算。这里只用
//! `std::process::Command` 调现成的 `.rc` 编译器，再通过 `rustc-link-arg-bins`
//! 把编出来的 `.res` 直接交给链接器。
//!
//! 行为约定（三档，都不影响其它平台的构建）：
//! 1. 非 Windows 目标：什么都不做（macOS 构建不该出现任何额外产物）。
//! 2. Windows 目标但找不到 rc 工具：打 `cargo:warning` 后跳过 —— 交叉 `check`
//!    在没有 rc 的机器上仍然能过，只是 exe 里没有 manifest（宁可降级也不让
//!    整个 Windows 编译面变红）。
//! 3. 找到工具：编 `.res` 并挂到 bin 的链接参数上。
//!
//! 工具优先级：`llvm-rc`（rustup/LLVM 自带，交叉编译首选）→ `rc.exe`（Windows
//! 上装了 VS Build Tools）→ `x86_64-w64-mingw32-windres`（mingw 兜底）。
//! 可用 `MACLEAN_RC=<路径>` 显式指定，`MACLEAN_SKIP_RC=1` 强制跳过。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/windows.manifest");
    println!("cargo:rerun-if-changed=../../assets/icon/maclean.ico");
    println!("cargo:rerun-if-env-changed=MACLEAN_RC");
    println!("cargo:rerun-if-env-changed=MACLEAN_SKIP_RC");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    if std::env::var("MACLEAN_SKIP_RC").ok().as_deref() == Some("1") {
        println!("cargo:warning=MACLEAN_SKIP_RC=1：跳过 manifest/图标嵌入");
        return;
    }

    let manifest = Path::new("../../assets/windows.manifest");
    let icon = Path::new("../../assets/icon/maclean.ico");
    let manifest_abs = match std::fs::canonicalize(manifest) {
        Ok(p) => p,
        Err(e) => {
            println!(
                "cargo:warning=找不到 {}（{e}），跳过 manifest 嵌入",
                manifest.display()
            );
            return;
        }
    };

    let Some((tool, kind)) = find_rc() else {
        println!(
            "cargo:warning=未找到 .rc 编译器（llvm-rc / rc.exe / windres），\
             Windows exe 将不含 manifest；装 llvm 或设 MACLEAN_RC 后重编即可"
        );
        return;
    };

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    // rc 里的路径必须用反斜杠以外的写法都行，但含空格就得加引号，这里统一加。
    let rc_path = out_dir.join("maclean.rc");
    let res_path = out_dir.join("maclean.res");
    let mut rc_text = String::new();
    // RT_MANIFEST = 24；exe 的 manifest 资源 ID 必须是 1
    rc_text.push_str(&format!("1 24 \"{}\"\n", manifest_abs.display()));
    if let Ok(icon_abs) = std::fs::canonicalize(icon) {
        // RT_GROUP_ICON / RT_ICON：`1 ICON "x.ico"` 会同时写组图标和各级尺寸
        rc_text.push_str(&format!("1 ICON \"{}\"\n", icon_abs.display()));
    }
    if let Err(e) = std::fs::write(&rc_path, rc_text) {
        println!("cargo:warning=写 .rc 失败（{e}），跳过 manifest 嵌入");
        return;
    }

    let mut cmd = Command::new(&tool);
    // 踩坑：llvm-rc 把任何以 `/` 开头的参数都当选项，所以**输入文件不能传绝对
    // 路径**（会被读成 `/Users` 这个"选项"，报 "Exactly one input file should be
    // provided"）。这里 cwd 切到 OUT_DIR、只传相对文件名，输出仍给绝对路径。
    cmd.current_dir(&out_dir);
    match kind {
        RcKind::Windres => {
            // windres 用 GNU 风格参数（正斜杠路径无所谓）
            cmd.arg("--input").arg("maclean.rc");
            cmd.arg("--output").arg(&res_path);
            cmd.arg("--output-format=coff");
        }
        RcKind::Msvc => {
            cmd.arg(format!("/fo{}", res_path.display()));
            cmd.arg("maclean.rc");
        }
    }
    match cmd.output() {
        Ok(out) if out.status.success() => {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
        Ok(out) => println!(
            "cargo:warning={} 编译 .rc 失败（exit {:?}）：{}；exe 将不含 manifest",
            tool.display(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => println!(
            "cargo:warning=无法执行 {}（{e}），exe 将不含 manifest",
            tool.display()
        ),
    }
}

enum RcKind {
    /// `llvm-rc` / `rc.exe`：MSVC 风格 `/fo<out> <in>`
    Msvc,
    /// mingw `windres`：`--input/--output/--output-format=coff`
    Windres,
}

fn find_rc() -> Option<(PathBuf, RcKind)> {
    if let Ok(explicit) = std::env::var("MACLEAN_RC") {
        if !explicit.trim().is_empty() {
            let p = PathBuf::from(explicit);
            let kind = if p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.contains("windres"))
                .unwrap_or(false)
            {
                RcKind::Windres
            } else {
                RcKind::Msvc
            };
            return Some((p, kind));
        }
    }
    for (name, kind) in [
        ("llvm-rc", RcKind::Msvc),
        ("rc.exe", RcKind::Msvc),
        ("rc", RcKind::Msvc),
        ("x86_64-w64-mingw32-windres", RcKind::Windres),
        ("windres", RcKind::Windres),
    ] {
        if let Some(p) = which(name) {
            return Some((p, kind));
        }
    }
    None
}

/// 最小 PATH 查找（不引 `which` crate）
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}
