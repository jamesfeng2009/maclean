//! Task 16 P1-5：使用隔离 fixture home 真实执行开发者缓存扫描与安全闸门验证。
//!
//! 运行方式：
//! `cargo test -p maclean-core --features e2e-fixtures --test dev_cache_task16_fixtures`
#![cfg(all(target_os = "macos", feature = "e2e-fixtures"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use maclean_core::provenance::{
    check_scan_candidate, register_scan_item_paths, CandidateAdmission,
};
use maclean_core::safety::check_path_safety_with_category;
use maclean_core::scanner::dev_cache::DevCacheScanner;
use maclean_core::scanner::dev_rules::DEV_RISK_COPY_VERSION;
use maclean_core::scanner::{ScanResult, Scanner};
use maclean_types::domain::Recommend;

static FIXTURE: OnceLock<(PathBuf, ScanResult)> = OnceLock::new();

fn write(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    fs::write(path, content).expect("write fixture file");
}

fn build_fixture_home() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!(
        "maclean-task16-fixture-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&home).expect("create fixture home");

    // --- 开发者工具纯缓存（应命中）---
    for leaf in [
        "Cache",
        "Code Cache",
        "GPUCache",
        "CachedData",
        "CachedExtensionVSIXs",
        "logs",
    ] {
        write(
            &home
                .join("Library/Application Support/Trae CN")
                .join(leaf)
                .join("cache.bin"),
            b"trae-cache",
        );
    }
    // 配置/会话/扩展源码（绝不能被纳入候选）
    write(
        &home.join("Library/Application Support/Trae CN/User/settings.json"),
        b"{\"secret\":true}",
    );
    write(
        &home.join("Library/Application Support/Trae CN/workspaceStorage/ws/state.json"),
        b"{}",
    );
    write(
        &home.join("Library/Application Support/Trae CN/History/hist.bin"),
        b"history",
    );
    write(
        &home.join("Library/Application Support/Trae CN/CachedProfilesData/profile"),
        b"profile",
    );
    write(
        &home.join("Library/Application Support/Trae CN/CachedConfigurations/cfg"),
        b"cfg",
    );

    write(
        &home.join("Library/Application Support/Code/Cache/cache.bin"),
        b"vscode-cache",
    );
    write(
        &home.join("Library/Application Support/Code/User/settings.json"),
        b"{}",
    );
    write(
        &home.join("Library/Application Support/Code/extensions/ext/index.js"),
        b"extension-source",
    );
    write(
        &home.join("Library/Application Support/Code/workspaceStorage/ws/state.json"),
        b"{}",
    );

    write(
        &home.join("Library/Application Support/CodeBuddy CN/Cache/cache.bin"),
        b"codebuddy-cache",
    );
    write(
        &home.join("Library/Application Support/CodeBuddy CN/User/settings.json"),
        b"{}",
    );
    write(
        &home.join("Library/Application Support/CodeBuddyExtension/Code Cache/cache.bin"),
        b"codebuddy-ext-cache",
    );
    write(
        &home.join("Library/Application Support/WorkBuddy/Cache/cache.bin"),
        b"workbuddy-cache",
    );
    write(
        &home.join("Library/Application Support/WorkBuddy/pending-telemetry/data.json"),
        b"{}",
    );

    write(
        &home.join("Library/Caches/cn.trae.app/cache.bin"),
        b"trae-bundle-cache",
    );
    write(
        &home.join("Library/Caches/Google/AndroidStudio2024.1/cache.bin"),
        b"android-studio-cache",
    );

    write(
        &home.join("Library/Developer/Xcode/DerivedData/Proj/derived.bin"),
        &vec![b'x'; 2 * 1024 * 1024],
    );
    write(
        &home.join("Library/Developer/Xcode/DocumentationCache/doc.bin"),
        b"doc",
    );
    write(
        &home.join("Library/Developer/Xcode/Archives/App.xcarchive/Info.plist"),
        b"archive",
    );

    // AI CLI：仅 cache/logs；sessions/auth/skills 绝不入候选
    write(&home.join(".codex/cache/c.bin"), b"codex-cache");
    write(&home.join(".codex/logs/l.log"), b"codex-log");
    write(&home.join(".codex/sessions/s.jsonl"), b"session");
    write(&home.join(".codex/auth.json"), b"secret");
    write(&home.join(".claude/cache/c.bin"), b"claude-cache");
    write(&home.join(".claude/logs/l.log"), b"claude-log");
    write(&home.join(".claude/skills/skill/SKILL.md"), b"skill");
    write(&home.join(".claude/projects/p.json"), b"project");
    write(&home.join(".grok/cache/c.bin"), b"grok-cache");
    write(&home.join(".grok/logs/l.log"), b"grok-log");
    write(&home.join(".grok/sessions/s.jsonl"), b"grok-session");

    // Rust / Node / Go / Gradle 全局缓存
    write(&home.join(".cargo/registry/c.bin"), b"registry");
    write(&home.join(".cargo/git/g.bin"), b"git-cache");
    write(&home.join(".cargo/config.toml"), b"[source]");
    write(&home.join(".npm/_cacache/x"), b"npm-cache");
    write(&home.join(".bun/install/cache/b.bin"), b"bun-cache");
    write(&home.join(".cache/go-build/g.bin"), b"go-build");
    write(&home.join("Library/Caches/go-build/g.bin"), b"go-build");
    write(
        &home.join("go/pkg/mod/cache/download/example.com/mod/@v/v1.zip"),
        b"module",
    );
    write(&home.join("go/pkg/mod/example.com/keep.txt"), b"keep");
    write(&home.join(".gradle/caches/c.bin"), b"gradle-cache");
    write(&home.join(".gradle/wrapper/dists/d.zip"), b"gradle-dist");
    write(&home.join(".gradle/gradle.properties"), b"prop");

    // --- 项目构建产物（放在 $HOME/workspace 下被现有项目搜索路径覆盖）---
    let project = home.join("workspace/demo-node");
    write(&project.join("package.json"), b"{\"name\":\"demo\"}");
    write(&project.join("node_modules/pkg/index.js"), b"dep");
    write(&project.join("dist/app.js"), b"dist");
    for cache in [".vite", "coverage", ".astro", ".nuxt", ".svelte-kit"] {
        write(&project.join(cache).join("cache.bin"), b"build-cache");
    }
    write(&project.join(".next/cache/cache.bin"), b"next-cache");
    write(&project.join(".next/server/page.js"), b"next-server");

    let py = home.join("workspace/demo-python");
    write(&py.join("pyproject.toml"), b"[project]");
    write(&py.join(".pytest_cache/state"), b"pytest");
    write(&py.join(".mypy_cache/state"), b"mypy");
    write(&py.join(".ruff_cache/state"), b"ruff");
    write(&py.join("src/__pycache__/a.pyc"), b"pyc");
    write(&py.join(".venv/pyvenv.cfg"), b"venv");
    write(&py.join(".venv/lib/site-packages/x.py"), b"site");
    write(&py.join(".env"), b"SECRET=1");

    // 伪造/普通目录：不应命中项目产物规则
    // Gradle / Android 项目构建输出
    let gradle = home.join("workspace/gradle-app");
    write(&gradle.join("build.gradle"), b"plugins {}");
    write(
        &gradle.join("settings.gradle"),
        b"rootProject.name = 'demo'",
    );
    write(&gradle.join("build/outputs/app.jar"), b"gradle-build");
    write(&gradle.join(".gradle/caches/local.bin"), b"gradle-local");
    write(&gradle.join("src/main/java/App.java"), b"class App {}");

    let forgery = home.join("workspace/forged-app");
    fs::create_dir_all(forgery.join("package.json")).expect("create forged manifest dir");
    fs::create_dir_all(forgery.join("build.gradle")).expect("create forged gradle manifest dir");
    write(&forgery.join("dist/forged.js"), b"not-node");
    write(&forgery.join("build/forged.jar"), b"not-gradle");

    let ordinary = home.join("workspace/ordinary");
    write(&ordinary.join("dist/readme.txt"), b"not-a-node-project");
    write(&ordinary.join("node_modules/fake.txt"), b"fake");
    write(
        &ordinary.join("build/not-gradle.txt"),
        b"not-a-gradle-project",
    );
    // 普通目录名为 Traefik 的缓存不能被当作 Trae
    write(
        &home.join("Library/Application Support/Traefik/Cache/data.bin"),
        b"not-trae",
    );

    home
}

fn fixture() -> &'static (PathBuf, ScanResult) {
    FIXTURE.get_or_init(|| {
        let home = build_fixture_home();
        maclean_core::scanner::set_scan_home_override_for_e2e(home.clone())
            .expect("set isolated scan home");
        let result = DevCacheScanner::new().scan();
        (home, result)
    })
}

fn has_path(result: &ScanResult, needle: &str) -> bool {
    result
        .items
        .iter()
        .any(|item| item.path == needle || item.batch_paths.iter().any(|path| path == needle))
}

fn item_for<'a>(
    result: &'a ScanResult,
    needle: &str,
) -> Option<&'a maclean_types::domain::ScanItem> {
    result
        .items
        .iter()
        .find(|item| item.path == needle || item.batch_paths.iter().any(|path| path == needle))
}

#[test]
fn task16_positive_fixture_detects_every_ecosystem_and_tool_cache() {
    let (home, result) = fixture();
    let expected_rel = [
        "Library/Application Support/Trae CN/Cache",
        "Library/Application Support/Trae CN/Code Cache",
        "Library/Application Support/Trae CN/GPUCache",
        "Library/Application Support/Trae CN/CachedData",
        "Library/Application Support/Trae CN/CachedExtensionVSIXs",
        "Library/Application Support/Trae CN/logs",
        "Library/Application Support/Code/Cache",
        "Library/Application Support/CodeBuddy CN/Cache",
        "Library/Application Support/CodeBuddyExtension/Code Cache",
        "Library/Application Support/WorkBuddy/Cache",
        "Library/Caches/cn.trae.app",
        "Library/Caches/Google/AndroidStudio2024.1",
        "Library/Developer/Xcode/DerivedData/Proj",
        "Library/Developer/Xcode/DocumentationCache",
        ".codex/cache",
        ".codex/logs",
        ".claude/cache",
        ".claude/logs",
        ".grok/cache",
        ".grok/logs",
        ".cargo/registry",
        ".cargo/git",
        ".npm",
        ".bun/install/cache",
        ".cache/go-build",
        "Library/Caches/go-build",
        "go/pkg/mod/cache/download",
        ".gradle/caches",
        ".gradle/wrapper/dists",
    ];
    for rel in expected_rel {
        let absolute = home.join(rel);
        let absolute = absolute.to_string_lossy();
        let Some(item) = item_for(result, &absolute) else {
            let paths: Vec<_> = result.items.iter().map(|i| i.path.clone()).collect();
            panic!("missing candidate {absolute}; got {paths:#?}");
        };
        assert!(
            item.requires_second_confirmation,
            "{rel} must require second confirmation"
        );
        assert!(
            !item.safety_level.is_empty(),
            "{rel} must carry safety_level"
        );
        assert!(
            item.risk_summary_key.starts_with("risk.dev."),
            "{rel} risk key: {}",
            item.risk_summary_key
        );
        assert!(
            item.rebuild_hint_key.starts_with("rebuild.dev."),
            "{rel} rebuild key: {}",
            item.rebuild_hint_key
        );
        assert!(
            !item.source_tool.is_empty() && item.source_tool != "developer",
            "{rel} source_tool: {}",
            item.source_tool
        );
        assert!(
            !matches!(item.recommend, Recommend::Safe | Recommend::CacheOnly),
            "{rel} must not be default-selected"
        );
        assert!(
            item.description.contains("删除"),
            "{rel} description must include authoritative risk copy"
        );
    }

    // 项目构建产物 / Python 缓存
    let project = home.join("workspace/demo-node");
    for rel in ["node_modules", "dist", ".vite", "coverage", ".next/cache"] {
        let path = project.join(rel).to_string_lossy().to_string();
        let item =
            item_for(result, &path).unwrap_or_else(|| panic!("missing project cache {path}"));
        assert!(item.requires_second_confirmation, "{path}");
        assert!(item.risk_summary_key.starts_with("risk.dev."));
        assert!(!matches!(
            item.recommend,
            Recommend::Safe | Recommend::CacheOnly
        ));
    }
    assert!(
        !has_path(result, &project.join(".next/server").to_string_lossy()),
        "Next.js must only delete .next/cache, not the entire .next"
    );
    let py = home.join("workspace/demo-python");
    for rel in [".pytest_cache", ".mypy_cache", ".ruff_cache"] {
        let path = py.join(rel).to_string_lossy().to_string();
        assert!(has_path(result, &path), "missing {path}");
    }
    // Gradle/Android 项目 build/ 与 .gradle/ 必须有 gradle manifest 证据
    let gradle = home.join("workspace/gradle-app");
    for rel in ["build", ".gradle"] {
        let path = gradle.join(rel).to_string_lossy().to_string();
        let item =
            item_for(result, &path).unwrap_or_else(|| panic!("missing gradle artifact {path}"));
        assert!(item.requires_second_confirmation, "{path}");
        assert_eq!(item.risk_summary_key, "risk.dev.gradle_project");
        assert!(!matches!(
            item.recommend,
            Recommend::Safe | Recommend::CacheOnly
        ));
    }
    assert!(
        !has_path(
            result,
            &gradle.join("src/main/java/App.java").to_string_lossy()
        ),
        "gradle source file must never be a candidate"
    );
    let pycache = py.join("src/__pycache__").to_string_lossy().to_string();
    assert!(has_path(result, &pycache), "missing __pycache__ {pycache}");
    let venv = py.join(".venv").to_string_lossy().to_string();
    let venv_item = item_for(result, &venv).expect("missing .venv candidate");
    assert_eq!(venv_item.safety_level, "advanced");
    assert!(venv_item.requires_second_confirmation);
    assert_eq!(venv_item.risk_summary_key, "risk.dev.python_venv");
}

#[test]
fn task16_negative_fixture_never_includes_config_sessions_or_unrelated_dirs() {
    let (home, result) = fixture();
    let forbidden = [
        "Library/Application Support/Trae CN/User/settings.json",
        "Library/Application Support/Trae CN/workspaceStorage/ws/state.json",
        "Library/Application Support/Trae CN/History/hist.bin",
        "Library/Application Support/Trae CN/CachedProfilesData/profile",
        "Library/Application Support/Trae CN/CachedConfigurations/cfg",
        "Library/Application Support/Code/User/settings.json",
        "Library/Application Support/Code/extensions/ext/index.js",
        "Library/Application Support/Code/workspaceStorage/ws/state.json",
        "Library/Application Support/CodeBuddy CN/User/settings.json",
        "Library/Application Support/WorkBuddy/pending-telemetry/data.json",
        "Library/Developer/Xcode/Archives/App.xcarchive/Info.plist",
        ".codex/sessions/s.jsonl",
        ".codex/auth.json",
        ".claude/skills/skill/SKILL.md",
        ".claude/projects/p.json",
        ".grok/sessions/s.jsonl",
        ".cargo/config.toml",
        "go/pkg/mod/example.com/keep.txt",
        ".gradle/gradle.properties",
        ".next/server/page.js",
        ".env",
        "Library/Application Support/Traefik/Cache/data.bin",
    ];
    for rel in forbidden {
        let path = home.join(rel).to_string_lossy().to_string();
        assert!(
            !has_path(result, &path),
            "forbidden config/session/unrelated path leaked into candidates: {path}"
        );
        // 任何可删候选路径也不能是其父目录（防止整目录误删）。
        // 只读信息项（如会话历史展示，deletable=false）不参与清理。
        let protected = Path::new(&path);
        for item in &result.items {
            if !item.deletable {
                continue;
            }
            let candidate = Path::new(&item.path);
            assert!(
                !(protected.starts_with(candidate) && candidate != protected),
                "candidate {} would delete protected path {path}",
                item.path
            );
        }
        assert!(
            !result.items.iter().any(|item| item.deletable
                && (item.path == path || item.batch_paths.iter().any(|p| p == &path))),
            "protected path must never be deletable candidate: {path}"
        );
    }
    // 普通目录/伪造清单目录里的 node_modules/dist/build 不因名字命中。
    let ordinary = home.join("workspace/ordinary");
    assert!(!has_path(
        result,
        &ordinary.join("node_modules").to_string_lossy()
    ));
    assert!(!has_path(result, &ordinary.join("dist").to_string_lossy()));
    assert!(!has_path(result, &ordinary.join("build").to_string_lossy()));
    let forgery = home.join("workspace/forged-app");
    assert!(!has_path(result, &forgery.join("dist").to_string_lossy()));
    assert!(!has_path(result, &forgery.join("build").to_string_lossy()));
}

#[test]
fn task16_all_second_confirmation_candidates_pass_safety_gate() {
    let (_, result) = fixture();
    // GUI 扫描出口 post_check 在 register_scan_item_candidates 之前运行：
    // 聚合项成员必须在扫描期就通过安全闸门，否则会被剔除。
    for item in &result.items {
        if !item.deletable || !item.requires_second_confirmation || item.batch_paths.is_empty() {
            continue;
        }
        for path in &item.batch_paths {
            assert!(
                maclean_core::safety::gate_allows(path, &item.category),
                "batch member rejected at scan post_check: {path} ({})",
                item.category
            );
        }
    }
    // 模拟 GUI 扫描出口：注册全部候选后，删除期安全闸门必须放行每个候选。
    maclean_core::scanner::register_scan_item_candidates(&result.items);
    let mut checked = 0usize;
    for item in &result.items {
        if !item.deletable || !item.requires_second_confirmation {
            continue;
        }
        let paths: Vec<&str> = if item.batch_paths.is_empty() {
            vec![item.path.as_str()]
        } else {
            item.batch_paths.iter().map(String::as_str).collect()
        };
        for path in paths {
            let check = check_path_safety_with_category(path, &item.category);
            assert!(
                check.is_safe(),
                "safety gate rejected candidate path={path} category={} -> {check:?}",
                item.category
            );
            checked += 1;
        }
    }
    assert!(
        checked > 20,
        "expected many Task16 candidates, checked={checked}"
    );
}

#[test]
fn task16_safety_gate_allows_only_second_confirmed_dev_cache_categories() {
    let (home, _) = fixture();
    let trae_cache = home.join("Library/Application Support/Trae CN/Cache");
    assert!(
        check_path_safety_with_category(&trae_cache.to_string_lossy(), "Trae CN缓存").is_safe(),
        "Trae cache should pass safety gate"
    );
    let trae_user = home.join("Library/Application Support/Trae CN/User");
    assert!(
        !check_path_safety_with_category(&trae_user.to_string_lossy(), "Trae CN缓存").is_safe(),
        "Trae User config must remain blocked"
    );
    let claude_skills = home.join(".claude/skills");
    assert!(
        !check_path_safety_with_category(&claude_skills.to_string_lossy(), "Claude Code缓存")
            .is_safe(),
        ".claude/skills must remain blocked"
    );

    // node_modules / .venv 只在精确目标本身且对应风险分类下放行。
    let project = home.join("workspace/demo-node");
    let node_modules = project.join("node_modules");
    assert!(check_path_safety_with_category(&node_modules.to_string_lossy(), "Node依赖").is_safe());
    let nested = node_modules.join("pkg");
    assert!(
        !check_path_safety_with_category(&nested.to_string_lossy(), "Node依赖").is_safe(),
        "nested node_modules content must not be treated as target"
    );
    assert!(
        !check_path_safety_with_category(&node_modules.to_string_lossy(), "其他").is_safe(),
        "node_modules without the Node依赖 category must stay blocked"
    );
    let venv = home.join("workspace/demo-python/.venv");
    assert!(check_path_safety_with_category(&venv.to_string_lossy(), "Python虚拟环境").is_safe());
    assert!(!check_path_safety_with_category(
        &venv.join("lib").to_string_lossy(),
        "Python虚拟环境"
    )
    .is_safe());
    assert!(!check_path_safety_with_category(&venv.to_string_lossy(), "其他").is_safe());
}

#[test]
fn task16_provenance_rejects_unregistered_and_accepts_registered_candidates() {
    let (home, _) = fixture();
    let cache = home.join("Library/Application Support/Trae CN/Cache");
    assert_eq!(
        check_scan_candidate(&cache, None),
        CandidateAdmission::NotRegistered,
        "unregistered cache path must not be deletable"
    );
    register_scan_item_paths([cache.clone()]);
    assert_eq!(
        check_scan_candidate(&cache, None),
        CandidateAdmission::Allowed
    );
    let config = home.join("Library/Application Support/Trae CN/User/settings.json");
    assert_eq!(
        check_scan_candidate(&config, None),
        CandidateAdmission::NotRegistered,
        "config path must never be admitted"
    );
}

#[test]
fn task16_risk_copy_version_is_stable() {
    assert_eq!(DEV_RISK_COPY_VERSION, "2026-12-dev-cache-v1");
}
