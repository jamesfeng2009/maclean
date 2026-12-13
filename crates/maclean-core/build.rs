use std::path::{Path, PathBuf};

/// Cargo 不会把 git source 的完整 URL/revision 传给 crate 构建脚本，但
/// `$CARGO_MANIFEST_DIR` 对 git 依赖位于：
/// `~/.cargo/git/checkouts/<repo>/<short-rev>/crates/maclean-core`。
/// 只读取该固定目录名，不执行 git，也不读取安装包中不存在的 `.git`。
fn valid_revision(revision: &str) -> bool {
    (7..=40).contains(&revision.len()) && revision.chars().all(|c| c.is_ascii_hexdigit())
}

fn detected_git_checkout_revision(manifest_dir: &Path) -> Option<String> {
    let components: Vec<String> = manifest_dir
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .map(str::to_string)
        .collect();
    let checkout = components.iter().position(|part| part == "checkouts")?;
    let revision = components.get(checkout + 2)?;
    if valid_revision(revision) {
        Some(revision.clone())
    } else {
        None
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=MACLEAN_CORE_GIT_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");

    let explicit = std::env::var("MACLEAN_CORE_GIT_COMMIT")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let detected = explicit.or_else(|| {
        detected_git_checkout_revision(&PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?))
    });
    if let Some(revision) = detected {
        println!("cargo:rustc-env=MACLEAN_CORE_GIT_COMMIT={revision}");
    }
}

#[cfg(test)]
mod tests {
    use super::valid_revision;

    #[test]
    fn revision_accepts_only_short_or_full_hex() {
        assert!(valid_revision("162f2ef"));
        assert!(valid_revision("162f2eff8ee513e1c95cc90a37f4ab53331762f7"));
        assert!(!valid_revision("not-a-revision"));
        assert!(!valid_revision("abc"));
        assert!(!valid_revision("z".repeat(7).as_str()));
    }
}
