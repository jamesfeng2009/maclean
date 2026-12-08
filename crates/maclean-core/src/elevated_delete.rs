//! T-040：提权删除的类型化流程（身份校验 → staging rename → 删除 → 回滚）。
//!
//! 旧实现是 `sudo rm -rf -- <path>` 一把梭：
//! - 用户看到的路径和我们真正删的对象之间没有任何**身份校验**（中间被替换成
//!   别的目录、或路径被软链到别处，就直接删错东西）；
//! - `rm -rf` 失败一半时既没有中间状态也没法回滚，用户只能看到"失败"；
//! - 结果只有 `bool`，上层无法区分"用户取消授权"和"删到一半失败"。
//!
//! 现在的流程全部在一次提权调用里完成（只弹一次授权），并按
//! `(dev, ino)` 校验对象身份：
//!
//! 1. 校验身份：`stat` 出来的 `dev:ino` 必须等于调用方在**无特权上下文**
//!    里读到的值，否则直接 `E_IDENTITY` 放弃（不做任何移动/删除）；
//! 2. staging：`mv` 到同卷的 `.maclean-staging/` 下（同一卷才能 rename，
//!    跨卷 `mv` 会退化成拷贝，失败时更难回滚）；
//! 3. 复核：staging 里的对象 `dev:ino` 仍须等于原值，否则 move 回原位并报
//!    `E_VERIFY_ROLLED_BACK`；
//! 4. 删除：`rm -rf` staging 副本；失败则 move 回原位（`E_DELETE_ROLLED_BACK`），
//!    连回滚都失败时才 `E_DELETE_NO_RETURN`（此时必须如实告诉用户文件在哪）。
//!
//! 脚本与解析都是纯字符串逻辑，因此在开发机（macOS/非 macOS）上都能单测。

/// 提权删除的结果（类型化状态码，替代原来的 `bool`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevatedDeleteOutcome {
    /// 已删除
    Deleted,
    /// 目标已不存在（可能用户手动删了）—— 不算失败，但也不能报"已删除"
    NotFound,
    /// 身份不匹配（对象被换掉了），未做任何改动
    IdentityMismatch,
    /// 无法移动到 staging（权限/占用/跨卷）
    StagingFailed,
    /// 复核身份失败，但已成功回滚到原位
    VerifyRolledBack,
    /// 复核身份失败，且回滚失败（对象留在 staging）
    VerifyLostFile,
    /// 删除失败，但已成功回滚到原位
    DeleteRolledBack,
    /// 删除失败，且回滚失败（对象留在 staging）
    DeleteLostFile,
    /// 提权被拒绝（用户取消 / 无可用授权通道）
    Denied,
    /// 脚本没给出可识别的结果
    Unknown,
}

impl ElevatedDeleteOutcome {
    /// 稳定的状态码（日志/前端契约，别改已有值）
    pub fn code(self) -> &'static str {
        match self {
            ElevatedDeleteOutcome::Deleted => "E_ELEV_DELETED",
            ElevatedDeleteOutcome::NotFound => "E_ELEV_NOT_FOUND",
            ElevatedDeleteOutcome::IdentityMismatch => "E_ELEV_IDENTITY",
            ElevatedDeleteOutcome::StagingFailed => "E_ELEV_STAGING",
            ElevatedDeleteOutcome::VerifyRolledBack => "E_ELEV_VERIFY_ROLLED_BACK",
            ElevatedDeleteOutcome::VerifyLostFile => "E_ELEV_VERIFY_NO_RETURN",
            ElevatedDeleteOutcome::DeleteRolledBack => "E_ELEV_DELETE_ROLLED_BACK",
            ElevatedDeleteOutcome::DeleteLostFile => "E_ELEV_DELETE_NO_RETURN",
            ElevatedDeleteOutcome::Denied => "E_ELEV_DENIED",
            ElevatedDeleteOutcome::Unknown => "E_ELEV_UNKNOWN",
        }
    }

    /// 目标是否"已经不在了"（Deleted / NotFound 都算目标消失）
    pub fn target_gone(self) -> bool {
        matches!(
            self,
            ElevatedDeleteOutcome::Deleted | ElevatedDeleteOutcome::NotFound
        )
    }

    /// 是否算成功完成卸载（只有真删除才算）
    pub fn is_ok(self) -> bool {
        matches!(self, ElevatedDeleteOutcome::Deleted)
    }

    /// 对象是否可能停在 staging 目录（必须告知用户，不能假装"没删掉而已"）
    pub fn left_in_staging(self) -> bool {
        matches!(
            self,
            ElevatedDeleteOutcome::VerifyLostFile | ElevatedDeleteOutcome::DeleteLostFile
        )
    }

    /// 给人看的说明
    pub fn message(self, staging_dir: &str) -> String {
        match self {
            ElevatedDeleteOutcome::Deleted => "已提权删除".to_string(),
            ElevatedDeleteOutcome::NotFound => "目标已不存在（无需删除）".to_string(),
            ElevatedDeleteOutcome::IdentityMismatch => {
                "删除对象在授权过程中被替换，已放弃删除（未做任何改动）".to_string()
            }
            ElevatedDeleteOutcome::StagingFailed => {
                "无法把目标移动到临时目录（可能被占用或权限不足），未删除".to_string()
            }
            ElevatedDeleteOutcome::VerifyRolledBack => {
                "删除前复核发现对象不一致，已回滚到原位".to_string()
            }
            ElevatedDeleteOutcome::VerifyLostFile => {
                format!("删除前复核失败且回滚失败，文件仍在 {}", staging_dir)
            }
            ElevatedDeleteOutcome::DeleteRolledBack => {
                "删除失败，已回滚到原位（文件未损坏）".to_string()
            }
            ElevatedDeleteOutcome::DeleteLostFile => {
                format!("删除失败且回滚失败，文件可能仍在 {}", staging_dir)
            }
            ElevatedDeleteOutcome::Denied => "未获得授权（用户取消或没有可用授权通道）".to_string(),
            ElevatedDeleteOutcome::Unknown => "提权删除结果未知（脚本无输出）".to_string(),
        }
    }
}

/// `(dev, ino)` 的身份字符串，脚本里用 `stat -f '%d:%i'` 生成同形态
pub fn identity_string(dev: u64, ino: u64) -> String {
    format!("{}:{}", dev, ino)
}

/// 同一卷上的 staging 目录（与被删对象同父目录，保证 rename 而不是拷贝）
pub fn staging_dir_for(parent: &str) -> String {
    let trimmed = parent.trim_end_matches('/');
    if trimmed.is_empty() {
        "/.maclean-staging".to_string()
    } else {
        format!("{}/.maclean-staging", trimmed)
    }
}

/// POSIX 单引号转义
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 生成提权删除脚本（`/bin/sh -c` 执行；结果以 `E_ELEV_*` 单行输出）
pub fn delete_script(target: &str, expect_identity: &str, staging_dir: &str) -> String {
    format!(
        r#"set -u
target={target}
expect={expect}
staging={staging}

if [ ! -e "$target" ]; then
  echo E_ELEV_NOT_FOUND
  exit 0
fi

got=$(/usr/bin/stat -f '%d:%i' -- "$target" 2>/dev/null || echo none)
if [ "$got" != "$expect" ]; then
  echo E_ELEV_IDENTITY
  exit 0
fi

if ! /bin/mkdir -p "$staging" 2>/dev/null; then
  echo E_ELEV_STAGING
  exit 0
fi
dest="$staging/$(/usr/bin/basename -- "$target").$$"
if ! /bin/mv -- "$target" "$dest" 2>/dev/null; then
  echo E_ELEV_STAGING
  exit 0
fi

got2=$(/usr/bin/stat -f '%d:%i' -- "$dest" 2>/dev/null || echo none)
if [ "$got2" != "$expect" ]; then
  if /bin/mv -- "$dest" "$target" 2>/dev/null; then
    echo E_ELEV_VERIFY_ROLLED_BACK
  else
    echo E_ELEV_VERIFY_NO_RETURN
  fi
  exit 0
fi

if /bin/rm -rf -- "$dest" 2>/dev/null; then
  echo E_ELEV_DELETED
else
  if /bin/mv -- "$dest" "$target" 2>/dev/null; then
    echo E_ELEV_DELETE_ROLLED_BACK
  else
    echo E_ELEV_DELETE_NO_RETURN
  fi
fi
exit 0
"#,
        target = shq(target),
        expect = shq(expect_identity),
        staging = shq(staging_dir),
    )
}

/// 解析脚本输出（只认单独一行的 `E_ELEV_*`；噪声行忽略）
pub fn parse_script_result(stdout: &str) -> ElevatedDeleteOutcome {
    for raw in stdout.lines().rev() {
        match raw.trim() {
            "E_ELEV_DELETED" => return ElevatedDeleteOutcome::Deleted,
            "E_ELEV_NOT_FOUND" => return ElevatedDeleteOutcome::NotFound,
            "E_ELEV_IDENTITY" => return ElevatedDeleteOutcome::IdentityMismatch,
            "E_ELEV_STAGING" => return ElevatedDeleteOutcome::StagingFailed,
            "E_ELEV_VERIFY_ROLLED_BACK" => return ElevatedDeleteOutcome::VerifyRolledBack,
            "E_ELEV_VERIFY_NO_RETURN" => return ElevatedDeleteOutcome::VerifyLostFile,
            "E_ELEV_DELETE_ROLLED_BACK" => return ElevatedDeleteOutcome::DeleteRolledBack,
            "E_ELEV_DELETE_NO_RETURN" => return ElevatedDeleteOutcome::DeleteLostFile,
            _ => {}
        }
    }
    ElevatedDeleteOutcome::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_stable() {
        let all = [
            ElevatedDeleteOutcome::Deleted,
            ElevatedDeleteOutcome::NotFound,
            ElevatedDeleteOutcome::IdentityMismatch,
            ElevatedDeleteOutcome::StagingFailed,
            ElevatedDeleteOutcome::VerifyRolledBack,
            ElevatedDeleteOutcome::VerifyLostFile,
            ElevatedDeleteOutcome::DeleteRolledBack,
            ElevatedDeleteOutcome::DeleteLostFile,
            ElevatedDeleteOutcome::Denied,
            ElevatedDeleteOutcome::Unknown,
        ];
        let mut codes: Vec<&str> = all.iter().map(|o| o.code()).collect();
        codes.sort_unstable();
        let before = codes.len();
        codes.dedup();
        assert_eq!(before, codes.len(), "状态码不能重复");
        assert!(all.iter().all(|o| o.code().starts_with("E_ELEV_")));
    }

    /// 脚本必须先校验身份、再 move、复核后再删，且带同卷 staging
    #[test]
    fn script_checks_identity_before_touching_anything() {
        let script = delete_script(
            "/Applications/Foo.app",
            "16777229:12345",
            "/Applications/.maclean-staging",
        );
        let id_check = script.find("E_ELEV_IDENTITY").expect("必须有身份校验分支");
        let mv = script
            .find("/bin/mv -- \"$target\"")
            .expect("必须有 staging move");
        let rm = script.find("/bin/rm -rf").expect("必须有删除");
        assert!(id_check < mv, "身份校验必须在 move 之前");
        assert!(mv < rm, "删除必须在 staging move 之后");
        assert!(
            script.contains("E_ELEV_DELETE_ROLLED_BACK"),
            "删除失败必须回滚"
        );
        assert!(
            !script.contains("rm -rf -- \"$target\""),
            "绝不能原地 rm 目标"
        );
    }

    /// 路径里的单引号必须转义，否则脚本会被注入/截断
    #[test]
    fn paths_are_quoted_safely() {
        let script = delete_script(
            "/Applications/O'Brien.app",
            "1:2",
            "/Applications/.maclean-staging",
        );
        assert!(script.contains("O'\\''Brien.app"), "单引号必须转义");
    }

    #[test]
    fn result_parsing_maps_every_branch() {
        assert_eq!(
            parse_script_result("E_ELEV_DELETED\n"),
            ElevatedDeleteOutcome::Deleted
        );
        assert_eq!(
            parse_script_result("noise\nE_ELEV_DELETE_ROLLED_BACK\n"),
            ElevatedDeleteOutcome::DeleteRolledBack
        );
        assert_eq!(
            parse_script_result(""),
            ElevatedDeleteOutcome::Unknown,
            "无输出不能当成功"
        );
        assert!(!ElevatedDeleteOutcome::Unknown.is_ok());
        assert!(ElevatedDeleteOutcome::DeleteLostFile.left_in_staging());
        assert!(!ElevatedDeleteOutcome::DeleteRolledBack.left_in_staging());
        assert!(ElevatedDeleteOutcome::NotFound.target_gone());
        assert!(!ElevatedDeleteOutcome::NotFound.is_ok());
    }

    #[test]
    fn identity_and_staging_helpers() {
        assert_eq!(identity_string(16777229, 42), "16777229:42");
        assert_eq!(
            staging_dir_for("/Applications/"),
            "/Applications/.maclean-staging"
        );
        assert_eq!(
            staging_dir_for("/Users/x/Applications"),
            "/Users/x/Applications/.maclean-staging"
        );
    }

    /// 真机：脚本本身在 sh 里语法正确（用 `sh -n` 只做语法检查，不执行）
    /// 真跑一遍脚本（不是字符串断言）：在本机真实文件系统上验证
    /// 删除成功 / 目标不存在 / 身份不符三条主路径，且 staging 里不留残余。
    #[cfg(target_os = "macos")]
    #[test]
    fn script_really_runs_against_real_files() {
        use std::os::unix::fs::MetadataExt;

        let root = std::env::temp_dir().join(format!("maclean_elev_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let run = |target: &str, expect: &str, staging: &str| -> ElevatedDeleteOutcome {
            let script = delete_script(target, expect, staging);
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .output()
                .expect("sh 应该能跑起来");
            assert!(
                out.status.success(),
                "脚本退出码非 0: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_script_result(&String::from_utf8_lossy(&out.stdout))
        };

        // 1) 正常删除：假的 .app 目录（里面有文件，必须递归删掉）
        let app = root.join("Fake.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/Fake"), b"x").unwrap();
        let md = std::fs::symlink_metadata(&app).unwrap();
        let id = identity_string(md.dev(), md.ino());
        let staging = staging_dir_for(root.to_str().unwrap());
        assert_eq!(
            run(app.to_str().unwrap(), &id, &staging),
            ElevatedDeleteOutcome::Deleted
        );
        assert!(!app.exists(), "目标应被删掉");
        let staging_entries = std::fs::read_dir(&staging).map(|d| d.count()).unwrap_or(0);
        assert_eq!(staging_entries, 0, "staging 里不该留残余");

        // 2) 目标不存在：不能当成删除成功
        assert_eq!(
            run(root.join("Ghost.app").to_str().unwrap(), &id, &staging),
            ElevatedDeleteOutcome::NotFound
        );

        // 3) 身份不符（换了对象）：必须原地不动，一个字节都不删
        let other = root.join("Other.app");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("keep.txt"), b"keep").unwrap();
        assert_eq!(
            run(other.to_str().unwrap(), &id, &staging),
            ElevatedDeleteOutcome::IdentityMismatch
        );
        assert!(other.join("keep.txt").exists(), "身份不符时绝不能动目标");

        // 4) staging 建不出来（父目录只读）→ 失败但目标仍在
        let ro = root.join("ro");
        std::fs::create_dir_all(ro.join("Victim.app")).unwrap();
        let victim = ro.join("Victim.app");
        let vmd = std::fs::symlink_metadata(&victim).unwrap();
        let vid = identity_string(vmd.dev(), vmd.ino());
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let staging_ro = ro.join(".maclean-staging");
        let outcome = run(victim.to_str().unwrap(), &vid, staging_ro.to_str().unwrap());
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // 只读父目录下建 staging 必然失败
        assert_eq!(outcome, ElevatedDeleteOutcome::StagingFailed);
        assert!(victim.exists(), "staging 失败必须保留目标");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn script_is_valid_posix_sh() {
        let script = delete_script("/tmp/nope.app", "1:2", "/tmp/.maclean-staging");
        let dir = std::env::temp_dir().join(format!("maclean_sh_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("del.sh");
        std::fs::write(&f, script).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-n")
            .arg(&f)
            .output();
        if let Ok(out) = out {
            assert!(
                out.status.success(),
                "脚本语法错误: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
