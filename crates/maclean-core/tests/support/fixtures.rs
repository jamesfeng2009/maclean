//! 测试夹具库（T-005 / `docs/platform/TESTING.md` 第四节）。
//!
//! 平台行为的回归测试几乎都卡在同一件事上：**造不出那种文件系统状态**。
//! junction 环、跨目录硬链接、稀疏文件、immutable、只读卷、权限拒绝 ——
//! 每个都得靠一堆 `mklink` / `chflags` / `hdiutil` 手工命令，于是没人写测试。
//!
//! 这里把 9 类夹具做成 RAII：构造时创建，`Drop` 时无条件清理（即使 panic）。
//! 所有夹具都在 [`Sandbox`] 里，绝不会碰真实用户目录。
//!
//! 用法：
//!
//! ```ignore
//! mod support;
//! use support::fixtures::*;
//!
//! #[test]
//! fn symlink_ring_does_not_hang_the_walker() {
//!     let mut sb = Sandbox::new("symlink-ring");
//!     sb.symlink_ring().expect("fixture");
//!     let (bytes, complete) = maclean_core::scanner::dir_size_accurate(sb.path());
//!     assert!(complete);
//!     assert!(bytes < 1024 * 1024);
//! }
//! ```
//!
//! 环境不满足时（无权限建 junction、`hdiutil` 忙）一律 `Ok(None)` 或
//! `Err(FixtureSkip)`，由测试**显式**跳过 —— 不允许"造不出来就算通过"。

#![allow(dead_code)] // 每个测试文件只用其中一部分夹具

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 夹具环境不满足（缺权限 / 缺工具），调用方应跳过而不是失败。
#[derive(Debug)]
pub struct FixtureSkip(pub String);

impl std::fmt::Display for FixtureSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "夹具跳过: {}", self.0)
    }
}

impl std::error::Error for FixtureSkip {}

/// 夹具退出时执行的动作（用于恢复 chmod / chflags / 卸载卷）。
type Cleanup = Box<dyn FnOnce()>;

/// 隔离的临时工作目录。`Drop` 时递归删除，并用 `chmod` 兜底
/// （否则 `permission_denied_dir` 会让 `remove_dir_all` 失败、留垃圾）。
pub struct Sandbox {
    root: PathBuf,
    cleanup: Vec<Cleanup>,
}

impl Sandbox {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "maclean-fx-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create sandbox");
        Self {
            root,
            cleanup: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn on_drop(&mut self, f: impl FnOnce() + 'static) {
        self.cleanup.push(Box::new(f));
    }

    /// 符号链接环：`a` 指向 `b`，`b` 指向 `a`。遍历器若跟随链接会死循环。
    pub fn symlink_ring(&mut self) -> Result<PathBuf, FixtureSkip> {
        let a = self.join("ring-a");
        let b = self.join("ring-b");
        fs::create_dir_all(&a).map_err(io_skip)?;
        fs::create_dir_all(&b).map_err(io_skip)?;
        symlink_dir(&a, &b.join("to-a")).map_err(io_skip)?;
        symlink_dir(&b, &a.join("to-b")).map_err(io_skip)?;
        Ok(a)
    }

    /// 单目录内的硬链接林：`n` 个名字指向同一个 inode。
    pub fn hardlinks_in_one_dir(&mut self, n: usize) -> Result<PathBuf, FixtureSkip> {
        let dir = self.join("hard-a");
        fs::create_dir_all(&dir).map_err(io_skip)?;
        let first = dir.join("f0");
        fs::write(&first, vec![7u8; 4096]).map_err(io_skip)?;
        for i in 1..n {
            hardlink(&first, &dir.join(format!("f{i}"))).map_err(io_skip)?;
        }
        Ok(dir)
    }

    /// 跨目录硬链接：两个子目录各自持有指向同一 inode 的名字。
    ///
    /// T-022 的验收夹具 —— 现状会被重复计数（见 `pending` 测试）。
    pub fn hardlinks_across_dirs(&mut self) -> Result<(PathBuf, PathBuf), FixtureSkip> {
        let d1 = self.join("hard-x");
        let d2 = self.join("hard-y");
        fs::create_dir_all(&d1).map_err(io_skip)?;
        fs::create_dir_all(&d2).map_err(io_skip)?;
        let first = d1.join("payload");
        fs::write(&first, vec![3u8; 1 << 20]).map_err(io_skip)?;
        hardlink(&first, &d2.join("linked")).map_err(io_skip)?;
        Ok((d1, d2))
    }

    /// 稀疏文件：逻辑 8 GiB、物理占用接近 0。
    pub fn sparse_file(&mut self, logical: u64) -> Result<PathBuf, FixtureSkip> {
        let path = self.join("sparse.bin");
        let mut file = fs::File::create(&path).map_err(io_skip)?;
        file.set_len(logical).map_err(io_skip)?;
        // 写 1 字节制造一个真实数据区，避免"全稀疏"被某些文件系统特殊对待。
        file.seek(SeekFrom::Start(0)).map_err(io_skip)?;
        file.write_all(&[1]).map_err(io_skip)?;
        file.sync_all().ok();
        Ok(path)
    }

    /// immutable 文件（macOS `chflags uchg` / Windows `attrib +R`）。
    ///
    /// 删除前必须恢复，否则沙箱清理会失败 —— `Drop` 里已经挂好。
    pub fn immutable_file(&mut self) -> Result<PathBuf, FixtureSkip> {
        let path = self.join("frozen.txt");
        fs::write(&path, b"immutable").map_err(io_skip)?;
        set_immutable(&path, true).map_err(io_skip)?;
        let restore = path.clone();
        self.on_drop(move || {
            let _ = set_immutable(&restore, false);
        });
        Ok(path)
    }

    /// 权限拒绝目录（`chmod 000`）。删除/遍历都应归因到 Denied，而不是 Other。
    pub fn permission_denied_dir(&mut self) -> Result<PathBuf, FixtureSkip> {
        let dir = self.join("denied");
        fs::create_dir_all(&dir).map_err(io_skip)?;
        fs::write(dir.join("inside.txt"), b"x").map_err(io_skip)?;
        set_mode(&dir, 0o000).map_err(io_skip)?;
        let restore = dir.clone();
        self.on_drop(move || {
            let _ = set_mode(&restore, 0o755);
        });
        Ok(dir)
    }

    /// `n` 个空文件，用来压枚举器（T-023 / T-031 / T-033 的量级夹具）。
    pub fn many_files(&mut self, n: usize) -> Result<PathBuf, FixtureSkip> {
        let dir = self.join("many");
        fs::create_dir_all(&dir).map_err(io_skip)?;
        for i in 0..n {
            fs::write(dir.join(format!("f{i:05}")), b"x").map_err(io_skip)?;
        }
        Ok(dir)
    }

    /// 只读卷（macOS：挂一个只读 dmg）。返回挂载点。
    ///
    /// `hdiutil` 不可用或机器忙时返回 `Err(FixtureSkip)`，测试应跳过。
    #[cfg(target_os = "macos")]
    pub fn read_only_volume(&mut self) -> Result<PathBuf, FixtureSkip> {
        let dmg = self.join("ro.dmg");
        let src = self.join("ro-src");
        fs::create_dir_all(&src).map_err(io_skip)?;
        fs::write(src.join("hello.txt"), b"hi").map_err(io_skip)?;

        let created = std::process::Command::new("hdiutil")
            .args([
                "create",
                "-quiet",
                "-size",
                "8m",
                "-fs",
                "HFS+",
                "-volname",
                "MACLEANFX",
            ])
            .arg("-srcfolder")
            .arg(&src)
            .arg(&dmg)
            .status();
        match created {
            Ok(s) if s.success() => {}
            _ => return Err(FixtureSkip("hdiutil create 失败".into())),
        }

        let out = std::process::Command::new("hdiutil")
            .args(["attach", "-readonly", "-nobrowse", "-noverify", "-plist"])
            .arg(&dmg)
            .output()
            .map_err(io_skip)?;
        if !out.status.success() {
            return Err(FixtureSkip(
                "hdiutil attach 失败（可能已有同名卷挂载）".into(),
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        // 从 plist 里抠 mount-point（不引 plist 依赖，纯字符串足够）
        let mount = text
            .split("<key>mount-point</key>")
            .nth(1)
            .and_then(|rest| rest.split("<string>").nth(1))
            .and_then(|rest| rest.split("</string>").next())
            .map(PathBuf::from)
            .ok_or_else(|| FixtureSkip("attach 输出里没有 mount-point".into()))?;

        let detach = mount.clone();
        self.on_drop(move || {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", "-force", "-quiet"])
                .arg(&detach)
                .status();
        });
        Ok(mount)
    }

    /// Windows junction 环：`a` → `b`，`b` → `a`。
    ///
    /// junction 不需要管理员权限（符号链接需要），所以这是 Windows 上最可靠的
    /// reparse 夹具。非 Windows 直接 `Err(FixtureSkip)`。
    pub fn junction_ring(&mut self) -> Result<PathBuf, FixtureSkip> {
        #[cfg(target_os = "windows")]
        {
            let a = self.join("jn-a");
            let b = self.join("jn-b");
            fs::create_dir_all(&a).map_err(io_skip)?;
            fs::create_dir_all(&b).map_err(io_skip)?;
            junction(&b, &a.join("to-b")).map_err(io_skip)?;
            junction(&a, &b.join("to-a")).map_err(io_skip)?;
            fs::write(a.join("inside.txt"), b"x").map_err(io_skip)?;
            Ok(a)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(FixtureSkip("junction 只在 Windows 上有意义".into()))
        }
    }

    /// 云占位文件：**无法人为伪造**（`SF_DATALESS` / `RECALL_ON_DATA_ACCESS`
    /// 都由系统在真实同步客户端下设置）。
    ///
    /// 结论：占位判定必须做成纯函数（见 `TESTING.md` 第四节），
    /// 真机只做一次字段确认。这里保留占位，防止有人以为漏了。
    pub fn placeholder(&mut self) -> Result<PathBuf, FixtureSkip> {
        Err(FixtureSkip(
            "占位文件无法伪造：改用 is_placeholder 纯函数单测 + 真机一次性确认".into(),
        ))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // 逆序恢复：先解除 chmod 000 / uchg，再删目录。
        while let Some(action) = self.cleanup.pop() {
            action();
        }
        let _ = fs::remove_dir_all(&self.root);
        // 兜底：仍有残留说明有子项权限没恢复，再试一次后放弃（不留脏数据在 /tmp）。
        if self.root.exists() {
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("chmod")
                    .args(["-R", "u+rwX"])
                    .arg(&self.root)
                    .status();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn io_skip(e: std::io::Error) -> FixtureSkip {
    FixtureSkip(e.to_string())
}

#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(not(any(unix, windows)))]
fn symlink_dir(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlink unsupported",
    ))
}

#[cfg(unix)]
fn hardlink(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to)
}

#[cfg(not(unix))]
fn hardlink(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to)
}

#[cfg(target_os = "macos")]
fn set_immutable(path: &Path, on: bool) -> std::io::Result<()> {
    let flag = if on { "uchg" } else { "nouchg" };
    let status = std::process::Command::new("chflags")
        .arg(flag)
        .arg(path)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("chflags 失败"))
    }
}

#[cfg(target_os = "windows")]
fn set_immutable(path: &Path, on: bool) -> std::io::Result<()> {
    let arg = if on { "+R" } else { "-R" };
    let status = std::process::Command::new("attrib")
        .arg(arg)
        .arg(path)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("attrib 失败"))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn set_immutable(_path: &Path, _on: bool) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "immutable unsupported",
    ))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "chmod unsupported",
    ))
}

#[cfg(target_os = "windows")]
fn junction(target: &Path, link: &Path) -> std::io::Result<()> {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("mklink /J 失败"))
    }
}
