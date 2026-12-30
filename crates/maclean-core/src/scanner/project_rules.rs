//! 项目识别与构建产物规则表（GUI / MAS 共用）。
//!
//! 这里只放纯规则数据，不包含目录遍历或授权根处理；调用方（MAS 沙盒引擎
//! 或未来 GUI 项目页）负责按自己的访问边界执行扫描。

use std::collections::BTreeSet;
use std::path::Path;

/// 项目目录发现时需要跳过的版本控制目录。
pub const PROJECT_SKIP_DIRECTORIES: &[&str] = &[".git", ".hg", ".svn", ".bzr"];

/// 不应被识别为独立项目的依赖/产物目录（其字节仍计入所属项目与产物占用）。
pub const PROJECT_GENERATED_OR_DEPENDENCY_DIRECTORIES: &[&str] = &[
    "node_modules",
    ".pnpm-store",
    ".yarn",
    "Pods",
    "Carthage",
    "vendor",
    ".venv",
    "venv",
    "site-packages",
    ".build",
    "target",
    "DerivedData",
    ".next",
    ".turbo",
    ".cache",
    ".vite",
    ".astro",
    ".nuxt",
    ".svelte-kit",
    ".gradle",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "__pycache__",
    "coverage",
    "dist",
    "build",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectEcosystem {
    Cargo,
    Swift,
    Node,
    Python,
    Go,
    Gradle,
}

impl ProjectEcosystem {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Swift => "swift",
            Self::Node => "node",
            Self::Python => "python",
            Self::Go => "go",
            Self::Gradle => "gradle",
        }
    }

    pub fn evidence_files(&self) -> &'static [&'static str] {
        match self {
            Self::Cargo => &["Cargo.toml"],
            Self::Swift => &["Package.swift"],
            Self::Node => &["package.json"],
            Self::Python => &["pyproject.toml", "uv.lock", "requirements.txt"],
            Self::Go => &["go.mod"],
            Self::Gradle => &[
                "build.gradle",
                "build.gradle.kts",
                "settings.gradle",
                "settings.gradle.kts",
            ],
        }
    }

    pub const ALL: &'static [ProjectEcosystem] = &[
        Self::Cargo,
        Self::Swift,
        Self::Node,
        Self::Python,
        Self::Go,
        Self::Gradle,
    ];
}

#[derive(Debug, Clone, Copy)]
pub struct ProjectArtifactRule {
    pub kind: &'static str,
    pub name: &'static str,
    /// 相对项目根的路径组件。
    pub relative: &'static [&'static str],
    pub reason: &'static str,
    /// 对应 `scanner::dev_rules` 的风险规则 ID。
    pub dev_rule_id: &'static str,
}

pub const PROJECT_ARTIFACT_RULES: &[ProjectArtifactRule] = &[
    ProjectArtifactRule {
        kind: "cargo_target",
        name: "target",
        relative: &["target"],
        reason: "cargo_build_output",
        dev_rule_id: "rust_target",
    },
    ProjectArtifactRule {
        kind: "swift_derived_data",
        name: "DerivedData",
        relative: &["DerivedData"],
        reason: "xcode_derived_build_data",
        dev_rule_id: "xcode",
    },
    ProjectArtifactRule {
        kind: "swiftpm_build",
        name: ".build",
        relative: &[".build"],
        reason: "swiftpm_build_and_checkout_data",
        dev_rule_id: "xcode",
    },
    ProjectArtifactRule {
        kind: "xcode_pods",
        name: "Pods",
        relative: &["Pods"],
        reason: "cocoapods_dependency_directory",
        dev_rule_id: "xcode_pods",
    },
    ProjectArtifactRule {
        kind: "xcode_build",
        name: "build",
        relative: &["build"],
        reason: "xcode_build_output",
        dev_rule_id: "xcode_build",
    },
    ProjectArtifactRule {
        kind: "next_cache",
        name: ".next/cache",
        relative: &[".next", "cache"],
        reason: "next_build_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "turbo_cache",
        name: ".turbo",
        relative: &[".turbo"],
        reason: "turborepo_local_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "node_modules",
        name: "node_modules",
        relative: &["node_modules"],
        reason: "node_dependency_directory",
        dev_rule_id: "node_modules",
    },
    ProjectArtifactRule {
        kind: "node_dist",
        name: "dist",
        relative: &["dist"],
        reason: "node_build_output",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "python_uv_cache",
        name: ".cache/uv",
        relative: &[".cache", "uv"],
        reason: "uv_download_cache",
        dev_rule_id: "python_cache",
    },
    ProjectArtifactRule {
        kind: "vite_cache",
        name: ".vite",
        relative: &[".vite"],
        reason: "vite_build_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "astro_cache",
        name: ".astro",
        relative: &[".astro"],
        reason: "astro_build_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "nuxt_cache",
        name: ".nuxt",
        relative: &[".nuxt"],
        reason: "nuxt_build_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "sveltekit_cache",
        name: ".svelte-kit",
        relative: &[".svelte-kit"],
        reason: "sveltekit_build_cache",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "node_coverage",
        name: "coverage",
        relative: &["coverage"],
        reason: "test_coverage_output",
        dev_rule_id: "node_build_output",
    },
    ProjectArtifactRule {
        kind: "python_pycache",
        name: "__pycache__",
        relative: &["__pycache__"],
        reason: "python_bytecode_cache",
        dev_rule_id: "python_cache",
    },
    ProjectArtifactRule {
        kind: "python_pytest_cache",
        name: ".pytest_cache",
        relative: &[".pytest_cache"],
        reason: "pytest_cache",
        dev_rule_id: "python_cache",
    },
    ProjectArtifactRule {
        kind: "python_mypy_cache",
        name: ".mypy_cache",
        relative: &[".mypy_cache"],
        reason: "mypy_cache",
        dev_rule_id: "python_cache",
    },
    ProjectArtifactRule {
        kind: "python_ruff_cache",
        name: ".ruff_cache",
        relative: &[".ruff_cache"],
        reason: "ruff_cache",
        dev_rule_id: "python_cache",
    },
    ProjectArtifactRule {
        kind: "python_venv",
        name: ".venv",
        relative: &[".venv"],
        reason: "python_virtualenv",
        dev_rule_id: "python_venv",
    },
    ProjectArtifactRule {
        kind: "python_venv_dir",
        name: "venv",
        relative: &["venv"],
        reason: "python_virtualenv",
        dev_rule_id: "python_venv",
    },
    ProjectArtifactRule {
        kind: "gradle_build",
        name: "build",
        relative: &["build"],
        reason: "gradle_build_output",
        dev_rule_id: "android_gradle_project",
    },
    ProjectArtifactRule {
        kind: "gradle_project_cache",
        name: ".gradle",
        relative: &[".gradle"],
        reason: "gradle_project_cache",
        dev_rule_id: "android_gradle_project",
    },
];

pub fn artifact_rule(kind: &str) -> Option<&'static ProjectArtifactRule> {
    PROJECT_ARTIFACT_RULES.iter().find(|rule| rule.kind == kind)
}

pub fn artifact_dev_rule(kind: &str) -> &'static super::dev_rules::DevRule {
    use super::dev_rules::*;
    artifact_rule(kind)
        .and_then(|rule| rule_by_id(rule.dev_rule_id))
        .unwrap_or(&RULE_GENERIC)
}

/// 读取单个目录的 manifest 证据，返回（生态集合, 证据文件名集合）。
///
/// 只认真实文件（forge 同名目录不会命中）；Xcode 的 `.xcodeproj/.xcworkspace`
/// 认目录。空生态返回 `None`。
pub fn detect_project_ecosystems(dir: &Path) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    let mut ecosystems = BTreeSet::new();
    let mut evidence = BTreeSet::new();
    for ecosystem in ProjectEcosystem::ALL {
        for file in ecosystem.evidence_files() {
            let path = dir.join(file);
            if path.is_file() {
                ecosystems.insert(ecosystem.as_str().to_string());
                evidence.insert((*file).to_string());
                break;
            }
        }
    }
    if let Ok(reader) = std::fs::read_dir(dir) {
        for entry in reader.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.ends_with(".xcodeproj") || name.ends_with(".xcworkspace"))
                && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            {
                ecosystems.insert("xcode".to_string());
                evidence.insert(name.into_owned());
            }
        }
    }
    (!ecosystems.is_empty()).then_some((ecosystems, evidence))
}

/// 产物规则 kind 是否由给定生态集合支持（与规则表同源）。
pub fn ecosystem_supports_rule(ecosystems: &BTreeSet<String>, kind: &str) -> bool {
    match kind {
        "cargo_target" => ecosystems.contains("cargo"),
        "swift_derived_data" => ecosystems.contains("swift") || ecosystems.contains("xcode"),
        "swiftpm_build" => ecosystems.contains("swift"),
        "xcode_pods" | "xcode_build" => ecosystems.contains("xcode"),
        "next_cache" | "turbo_cache" | "node_modules" | "node_dist" | "vite_cache"
        | "astro_cache" | "nuxt_cache" | "sveltekit_cache" | "node_coverage" => {
            ecosystems.contains("node")
        }
        "python_uv_cache"
        | "python_pycache"
        | "python_pytest_cache"
        | "python_mypy_cache"
        | "python_ruff_cache"
        | "python_venv"
        | "python_venv_dir" => ecosystems.contains("python"),
        "gradle_build" | "gradle_project_cache" => ecosystems.contains("gradle"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_rules_are_unique_and_reference_known_dev_rules() {
        let mut kinds = std::collections::HashSet::new();
        for rule in PROJECT_ARTIFACT_RULES {
            assert!(
                kinds.insert(rule.kind),
                "duplicate artifact kind {}",
                rule.kind
            );
            assert!(!rule.relative.is_empty());
            assert!(super::super::dev_rules::rule_by_id(rule.dev_rule_id).is_some());
        }
        assert_eq!(ProjectEcosystem::ALL.len(), 6);
    }

    #[test]
    fn xcode_ecosystem_supports_pods_and_build_rules() {
        let xcode: BTreeSet<String> = ["xcode".to_string()].into_iter().collect();
        assert!(ecosystem_supports_rule(&xcode, "xcode_pods"));
        assert!(ecosystem_supports_rule(&xcode, "xcode_build"));
        // SwiftPM 项目（Package.swift）没有 Podfile / xcodeproj，不应产出这两类规则
        let swift: BTreeSet<String> = ["swift".to_string()].into_iter().collect();
        assert!(!ecosystem_supports_rule(&swift, "xcode_pods"));
        assert!(!ecosystem_supports_rule(&swift, "xcode_build"));
        let pods = artifact_rule("xcode_pods").expect("xcode_pods rule");
        assert_eq!(pods.relative, &["Pods"]);
        assert_eq!(pods.dev_rule_id, "xcode_pods");
        let build = artifact_rule("xcode_build").expect("xcode_build rule");
        assert_eq!(build.relative, &["build"]);
        assert_eq!(build.dev_rule_id, "xcode_build");
    }
}
