//! T-005 自测：夹具本身能用、能清、不误判。
//!
//! 这组测试的目的不是验证产品行为，而是保证后面 40 多条任务的回归测试
//! **有一个可信的地基** —— 夹具悄悄失效（`chmod` 没生效、junction 没建上）
//! 会让上层测试变成假绿。

mod support;

use std::fs;
use support::fixtures::{FixtureSkip, Sandbox};

fn skip_or_panic(result: Result<PathBuf, FixtureSkip>, what: &str) -> Option<PathBuf> {
    match result {
        Ok(path) => Some(path),
        Err(skip) => {
            // 显式跳过：打印原因，绝不当成通过（TESTING.md 第八节纪律 3）。
            eprintln!("[skip] {what}: {skip}");
            None
        }
    }
}

use std::path::PathBuf;

#[test]
fn sandbox_is_isolated_and_self_cleaning() {
    let path = {
        let sb = Sandbox::new("selfclean");
        let p = sb.path().to_path_buf();
        fs::write(p.join("marker.txt"), b"x").expect("write marker");
        assert!(p.exists());
        p
    };
    assert!(!path.exists(), "Sandbox Drop 后必须删干净");
}

#[test]
fn symlink_ring_is_created_and_walker_terminates() {
    let mut sb = Sandbox::new("ring");
    let Some(root) = skip_or_panic(sb.symlink_ring(), "symlink_ring") else {
        return;
    };
    // 不跟随链接的遍历必须能结束，且体积远小于"无限递归"的量级。
    let started = std::time::Instant::now();
    let (bytes, _complete) = maclean_core::scanner::dir_size_accurate(&root);
    let elapsed = started.elapsed();

    // 这里**不断言** `complete`：目录看门狗在拥塞时会主动剪枝并置 incomplete，
    // 那是并发策略的产物，与"环有没有被跟随"无关。环本身的分类断言在
    // `bulkdir::directory_symlink_ring_is_not_reported_as_subdir`（决定论、不看时钟）。
    assert!(
        bytes < 1024 * 1024,
        "环里没有真实大文件，体积应接近 0，实为 {bytes}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "遍历在环上必须立刻结束，实际 {elapsed:?}"
    );
}

#[test]
fn hardlinks_in_one_dir_share_one_inode() {
    let mut sb = Sandbox::new("hard1");
    let Some(dir) = skip_or_panic(sb.hardlinks_in_one_dir(4), "hardlinks_in_one_dir") else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir.join("f0")).expect("stat");
        assert_eq!(meta.nlink(), 4, "4 个名字应共享 1 个 inode");
    }
    let count = fs::read_dir(&dir).expect("read_dir").count();
    assert_eq!(count, 4);
}

/// T-022 的验收集成用例（2026-12-08 起不再 ignore）。
///
/// 旧现状：跨目录硬链接被重复计入体积（`bulkdir.rs` 的 `InodeDedup` 只在
/// 单次 `list_dir` 内有效）。现在枚举层把「链接数 > 1」的条目上报给遍历层，
/// 由 `bulkdir::GlobalDedup` 在**整棵树**范围内判重，因此这条是回归测试：
/// 生产若退回收口，体积会变成 2 MiB，断言直接变红。
#[test]
fn hardlinks_across_dirs_are_counted_once() {
    let mut sb = Sandbox::new("hard2");
    if let Err(skip) = sb.hardlinks_across_dirs() {
        eprintln!("[skip] hardlinks_across_dirs: {skip}");
        return;
    }
    let (bytes, _complete) = maclean_core::scanner::dir_size_accurate(sb.path());
    // `complete` 不作断言：它受 io_pool 拥塞剪枝影响（并发测试下会假阴性），
    // 与"体积是否正确"不是同一件事（见 TESTING.md S2 说明）。
    // 1 MiB 数据 + 两个名字：正确口径是 1 MiB（不是 2 MiB）。
    let one_mib = 1u64 << 20;
    assert!(
        bytes < one_mib * 3 / 2,
        "跨目录硬链接被重复计数：{bytes} 字节（应 ≈ {one_mib}）"
    );

    // T-022 验收：与 `du -sk`（硬链接只算一次）对比，误差 < 2%。
    // 这是外部工具的独立口径，能抓住"两个名字各算一遍"这类自证式假绿。
    let out = std::process::Command::new("du")
        .arg("-sk")
        .arg(sb.path())
        .output();
    let Ok(out) = out else {
        eprintln!("[skip] du 不可用");
        return;
    };
    if !out.status.success() {
        eprintln!("[skip] du 执行失败");
        return;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let du_bytes = text
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .expect("du -sk 输出应可解析");
    let diff = (bytes as f64 - du_bytes as f64).abs();
    assert!(
        diff / (du_bytes as f64) < 0.02,
        "与 du 误差 {:.2}% 超过 2%（本实现 {bytes} B vs du {du_bytes} B）",
        diff / (du_bytes as f64) * 100.0
    );
}

#[test]
fn sparse_file_has_huge_logical_size_but_tiny_allocation() {
    let mut sb = Sandbox::new("sparse");
    let Some(path) = skip_or_panic(sb.sparse_file(8 << 30), "sparse_file") else {
        return;
    };
    let meta = fs::metadata(&path).expect("stat");
    assert!(meta.len() >= 8 << 30, "逻辑大小应是 8 GiB");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let allocated = meta.blocks() * 512;
        assert!(
            allocated < 8 << 20,
            "稀疏文件物理占用应远小于逻辑大小，实际 {allocated}"
        );
    }
}

#[test]
fn permission_denied_dir_really_denies_and_is_restored() {
    let mut sb = Sandbox::new("denied");
    let Some(dir) = skip_or_panic(sb.permission_denied_dir(), "permission_denied_dir") else {
        return;
    };
    let err = fs::read_dir(&dir).expect_err("chmod 000 后 read_dir 必须失败");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied,
        "应归因到 Denied 而不是 Other"
    );
    // Drop 里恢复权限 -> 沙箱能删掉。这里显式 drop 一次验证清理路径。
    drop(sb);
}

#[test]
fn immutable_file_can_be_created_and_restored() {
    let mut sb = Sandbox::new("immutable");
    let Some(path) = skip_or_panic(sb.immutable_file(), "immutable_file") else {
        return;
    };
    assert!(path.exists());
    drop(sb);
    assert!(!path.exists(), "immutable 必须先恢复权限再删，否则会留残留");
}

#[test]
fn many_files_fixture_scales() {
    let mut sb = Sandbox::new("many");
    let Some(dir) = skip_or_panic(sb.many_files(200), "many_files") else {
        return;
    };
    assert_eq!(fs::read_dir(&dir).expect("read_dir").count(), 200);
}

#[cfg(target_os = "macos")]
#[test]
fn read_only_volume_is_writable_never() {
    let mut sb = Sandbox::new("rovol");
    let Some(mount) = skip_or_panic(sb.read_only_volume(), "read_only_volume") else {
        return;
    };
    assert!(mount.exists(), "只读卷应已挂载");
    let write = fs::write(mount.join("nope.txt"), b"x");
    assert!(write.is_err(), "只读卷上写入必须失败");
}

#[cfg(target_os = "windows")]
#[test]
fn junction_ring_is_created() {
    let mut sb = Sandbox::new("junction");
    let Some(root) = skip_or_panic(sb.junction_ring(), "junction_ring") else {
        return;
    };
    assert!(root.join("to-b").exists());
}

#[test]
fn placeholder_fixture_is_documented_as_impossible() {
    // 这条测试存在的意义：把"造不出来"变成显式的已知限制，
    // 而不是让后来的同学以为夹具库漏了一项。
    let mut sb = Sandbox::new("placeholder");
    match sb.placeholder() {
        Err(FixtureSkip(msg)) => assert!(msg.contains("无法伪造")),
        Ok(_) => panic!("占位文件理论上不可能被伪造，夹具定义有问题"),
    }
}
