//! 开发者缓存规则目录与风险披露（Task 16 P0-1 / P1-4）。
//!
//! 这里是开发者缓存风险文案与可清理路径的**唯一权威来源**：
//! - Rust 引擎产出的候选必须携带 `safety_level` / `requires_second_confirmation`
//!   / `risk_summary_key` / `rebuild_hint_key` / `source_tool`；
//! - GUI（maclean-pro）与 MAS（maclean-mas）的确认弹窗都通过 key 取文案，
//!   禁止在 UI 层自行猜测或拼接影响说明；
//! - MAS 引擎使用 `classify_dev_cache_path()` 识别只读缓存子目录，配置/登录态/
//!   会话/skills/项目源码目录永远不会被映射为可删候选。

use std::path::Path;

use super::{Recommend, ScanItem};

/// 风险披露文案版本（P0-6 审计日志记录，文案变更时递增）。
pub const DEV_RISK_COPY_VERSION: &str = "2026-12-dev-cache-v1";
pub const GENERIC_RISK_KEY: &str = "risk.dev.generic";
pub const GENERIC_REBUILD_KEY: &str = "rebuild.dev.generic";

/// 单条开发者缓存的不可变风险元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevRule {
    pub id: &'static str,
    pub source_tool: &'static str,
    pub safety_level: &'static str,
    pub requires_second_confirmation: bool,
    pub risk_summary_key: &'static str,
    pub rebuild_hint_key: &'static str,
    /// 中文风险说明（GUI 直接展示；MAS 从 Localizable.xcstrings 按 key 取）。
    pub zh_risk_summary: &'static str,
    pub zh_rebuild_hint: &'static str,
}

macro_rules! rule {
    (
        $id:literal, $tool:literal, $level:literal, $second:literal,
        $risk_key:literal, $rebuild_key:literal,
        $risk_zh:literal, $rebuild_zh:literal
    ) => {
        DevRule {
            id: $id,
            source_tool: $tool,
            safety_level: $level,
            requires_second_confirmation: $second,
            risk_summary_key: $risk_key,
            rebuild_hint_key: $rebuild_key,
            zh_risk_summary: $risk_zh,
            zh_rebuild_hint: $rebuild_zh,
        }
    };
}

pub static RULE_NODE_MODULES: DevRule = rule!(
    "node_modules",
    "node",
    "caution",
    true,
    "risk.dev.node_modules",
    "rebuild.dev.node_modules",
    "删除后会丢失项目内 node_modules 依赖目录；离线或私有 registry 可能无法重新安装；首次构建/安装变慢；原生依赖需重新编译。",
    "重新运行 npm/pnpm/yarn/bun install；原生依赖需重新编译。"
);
pub static RULE_NODE_BUILD_OUTPUT: DevRule = rule!(
    "node_build_output",
    "node",
    "caution",
    true,
    "risk.dev.node_build_output",
    "rebuild.dev.node_build_output",
    "删除后会丢失项目内构建/测试产物（dist/.next/cache/.turbo/.vite/.astro/.nuxt/.svelte-kit/coverage 等）；下次构建变慢；部分构建产物需重新部署。",
    "重新运行项目构建命令生成；部署物需重新发布。"
);
pub static RULE_NODE_PKG_CACHE: DevRule = rule!(
    "node_pkg_cache",
    "node",
    "caution",
    true,
    "risk.dev.node_pkg_cache",
    "rebuild.dev.node_pkg_cache",
    "删除 npm/pnpm/yarn/bun 包下载缓存；离线或私有 registry 环境可能无法重新下载；首次安装变慢。",
    "重新安装依赖或重新下载包缓存（npm/pnpm/yarn/bun install）。"
);
pub static RULE_RUST_TARGET: DevRule = rule!(
    "rust_target",
    "cargo",
    "caution",
    true,
    "risk.dev.rust_target",
    "rebuild.dev.rust_target",
    "删除项目内 target 编译产物；需重新 cargo build；离线/私有 registry 可能失败；增量缓存丢失导致构建变慢。",
    "重新运行 cargo build；确保依赖可访问 registry。"
);
pub static RULE_CARGO_CACHE: DevRule = rule!(
    "cargo_cache",
    "cargo",
    "caution",
    true,
    "risk.dev.cargo_cache",
    "rebuild.dev.cargo_cache",
    "删除 Cargo registry/git 下载缓存；离线构建可能失败，需要重新下载依赖。",
    "重新运行 cargo build 或 cargo fetch 以下载依赖。"
);
pub static RULE_GO_CACHE: DevRule = rule!(
    "go_cache",
    "go",
    "caution",
    true,
    "risk.dev.go_cache",
    "rebuild.dev.go_cache",
    "删除 Go 构建缓存或模块下载缓存；重新编译变慢；模块缓存删除后离线构建可能失败，需要重新下载依赖。",
    "重新运行 go build 或 go mod download。"
);
pub static RULE_PYTHON_CACHE: DevRule = rule!(
    "python_cache",
    "python",
    "caution",
    true,
    "risk.dev.python_cache",
    "rebuild.dev.python_cache",
    "删除 Python 字节码/测试/类型检查/工具缓存（__pycache__/.pytest_cache/.mypy_cache/.ruff_cache/.cache/uv/pip 缓存）；首次运行/测试变慢。",
    "重新运行 Python/pytest/mypy/ruff 或重新下载依赖缓存。"
);
pub static RULE_PYTHON_VENV: DevRule = rule!(
    "python_venv",
    "python",
    "advanced",
    true,
    "risk.dev.python_venv",
    "rebuild.dev.python_venv",
    "删除项目虚拟环境（.venv/venv）；需重新创建并安装全部依赖；离线环境可能失败；不会删除源码、pyproject.toml、requirements.txt、.env。",
    "重新创建虚拟环境并安装 requirements.txt / pyproject.toml 依赖。"
);
pub static RULE_XCODE: DevRule = rule!(
    "xcode",
    "xcode",
    "caution",
    true,
    "risk.dev.xcode",
    "rebuild.dev.xcode",
    "删除 Xcode DerivedData/DocumentationCache 等索引与构建缓存；重新索引和构建变慢；首次构建耗时增加；离线依赖可能需重新解析。",
    "在 Xcode 中重新打开项目并构建，系统会自动重建缓存。"
);
pub static RULE_XCODE_PODS: DevRule = rule!(
    "xcode_pods",
    "xcode",
    "caution",
    true,
    "risk.dev.xcode_pods",
    "rebuild.dev.xcode_pods",
    "删除项目内 CocoaPods 依赖目录（Pods）；下次构建前需重新运行 pod install；离线或私有 Pod 源可能无法恢复；首次构建变慢。",
    "重新运行 pod install（需要网络或本地 Pod 缓存）后再用 Xcode 构建。"
);
pub static RULE_XCODE_BUILD: DevRule = rule!(
    "xcode_build",
    "xcode",
    "caution",
    true,
    "risk.dev.xcode_build",
    "rebuild.dev.xcode_build",
    "删除 Xcode 项目内 build 构建产物目录；需重新编译，首次构建变慢；已导出的归档/签名安装包需重新生成。",
    "在 Xcode 或 xcodebuild 中重新构建即可重新生成。"
);
pub static RULE_GRADLE_PROJECT: DevRule = rule!(
    "android_gradle_project",
    "gradle",
    "caution",
    true,
    "risk.dev.gradle_project",
    "rebuild.dev.gradle_project",
    "删除项目 build/ 或 .gradle/ 构建产物；Gradle Sync/构建变慢；离线构建可能失败；不会删除 build.gradle/settings.gradle/SDK/签名文件。",
    "重新运行 Gradle Sync/Build 生成构建产物。"
);
pub static RULE_GRADLE_GLOBAL: DevRule = rule!(
    "android_gradle_global",
    "gradle",
    "caution",
    true,
    "risk.dev.android_gradle",
    "rebuild.dev.android_gradle",
    "删除 ~/.gradle/caches、Gradle Wrapper 或 Android Studio 缓存；Gradle Sync/构建变慢；离线构建可能失败；Android Studio 需重建索引/重新下载依赖。",
    "重新运行 Gradle Sync/Build 并等待依赖重新下载。"
);
pub static RULE_TRAE: DevRule = rule!(
    "trae",
    "trae",
    "caution",
    true,
    "risk.dev.trae",
    "rebuild.dev.trae",
    "删除 Trae/Trae CN 的 Cache、Code Cache、GPUCache、CachedData、CachedExtensionVSIXs、logs 等纯缓存；下次启动变慢并重建缓存，可能重新下载扩展 VSIX；不影响项目代码、登录态、设置和聊天/会话数据。",
    "重新启动应用会自动重建缓存；扩展可能重新下载。"
);
pub static RULE_TRAE_CN: DevRule = DevRule {
    source_tool: "trae_cn",
    ..RULE_TRAE
};
pub static RULE_WORKBUDDY: DevRule = rule!(
    "workbuddy",
    "workbuddy",
    "caution",
    true,
    "risk.dev.workbuddy",
    "rebuild.dev.workbuddy",
    "删除 WorkBuddy 的 Cache、Code Cache、GPUCache、CachedData、logs 等纯缓存；下次启动变慢、缓存重建；不影响项目、会话与账号数据。",
    "重新启动应用会自动重建缓存。"
);
pub static RULE_CODEX: DevRule = rule!(
    "codex",
    "codex",
    "caution",
    true,
    "risk.dev.codex",
    "rebuild.dev.codex",
    "删除 ~/.codex 下明确存在的缓存/日志子目录；缓存清理后首次响应/索引变慢；不会删除会话、认证与配置文件。",
    "重新启动 Codex 会自动重建缓存；会话与配置保留。"
);
pub static RULE_CLAUDE_CODE: DevRule = rule!(
    "claude_code",
    "claude_code",
    "caution",
    true,
    "risk.dev.claude_code",
    "rebuild.dev.claude_code",
    "删除 ~/.claude 下明确存在的缓存/日志子目录；首次启动/索引变慢；不会删除 skills、projects/会话、配置与认证。",
    "重新启动 Claude Code 会自动重建缓存；skills 与项目记录保留。"
);
pub static RULE_CODEBUDDY: DevRule = rule!(
    "codebuddy",
    "codebuddy",
    "caution",
    true,
    "risk.dev.codebuddy",
    "rebuild.dev.codebuddy",
    "删除 CodeBuddy/CodeBuddy CN 的 Electron 纯缓存子目录；应用启动变慢、缓存重建、扩展 VSIX 可能重新下载；不影响设置、登录态、项目与扩展源码。",
    "重新启动应用会自动重建缓存，扩展可能重新下载。"
);
pub static RULE_CODEBUDDY_CN: DevRule = DevRule {
    source_tool: "codebuddy_cn",
    ..RULE_CODEBUDDY
};
pub static RULE_VSCODE: DevRule = rule!(
    "vscode",
    "vscode",
    "caution",
    true,
    "risk.dev.vscode",
    "rebuild.dev.vscode",
    "删除 VS Code 的 Cache、Code Cache、GPUCache、CachedData、CachedExtensionVSIXs、logs；启动变慢、缓存重建；扩展 VSIX 可能重新下载；不会删除 User 配置、extensions、workspaceStorage 与登录态。",
    "重新启动 VS Code 会自动重建缓存，扩展可能重新下载。"
);
pub static RULE_GROK: DevRule = rule!(
    "grok",
    "grok",
    "caution",
    true,
    "risk.dev.grok",
    "rebuild.dev.grok",
    "删除本机审计确认的 Grok 纯缓存/日志子目录；首次响应/索引变慢；不会删除会话、登录态与配置。",
    "重新启动应用会自动重建缓存。"
);
pub static RULE_COCOAPODS_REPOS: DevRule = rule!(
    "cocoapods_repos",
    "cocoapods",
    "caution",
    true,
    "risk.dev.cocoapods_repos",
    "rebuild.dev.cocoapods_repos",
    "删除 CocoaPods Specs 仓库本地克隆；pod install / pod repo update 需联网重新克隆，离线环境可能无法解析新依赖。",
    "联网后运行 pod repo update 或 pod install 会自动重新克隆。"
);
pub static RULE_ANDROID_AVD: DevRule = rule!(
    "android_avd",
    "android",
    "caution",
    true,
    "risk.dev.android_avd",
    "rebuild.dev.android_avd",
    "删除 Android 模拟器（AVD）虚拟磁盘与快照；模拟器内的应用与数据将丢失，需在 Android Studio 重新创建。",
    "在 Android Studio Device Manager 中重新创建模拟器。"
);
pub static RULE_IOS_SIMULATOR_DEVICE: DevRule = rule!(
    "ios_simulator_device",
    "xcode",
    "caution",
    true,
    "risk.dev.ios_simulator_device",
    "rebuild.dev.ios_simulator_device",
    "删除 iOS 模拟器设备虚拟磁盘与数据；模拟器内的应用与数据将丢失，需在 Xcode 重新创建。",
    "在 Xcode Devices 或 simctl 中重新创建模拟器设备。"
);
pub static RULE_GENERIC: DevRule = rule!(
    "generic",
    "developer",
    "safe",
    false,
    "risk.dev.generic",
    "rebuild.dev.generic",
    "删除后该缓存需按需重建或重新下载，具体影响见候选说明。",
    "重新运行对应工具或构建命令可恢复。"
);

macro_rules! rules {
    ($($id:literal => $rule:ident),+ $(,)?) => {
        pub fn rule_by_id(id: &str) -> Option<&'static DevRule> {
            match id {
                $($id => Some(&$rule),)+
                _ => None,
            }
        }
        pub static ALL_RULES: &[&DevRule] = &[$( &$rule ),+];
        pub fn all_rules() -> &'static [&'static DevRule] {
            ALL_RULES
        }
    };
}

rules!(
    "node_modules" => RULE_NODE_MODULES,
    "node_build_output" => RULE_NODE_BUILD_OUTPUT,
    "node_pkg_cache" => RULE_NODE_PKG_CACHE,
    "rust_target" => RULE_RUST_TARGET,
    "cargo_cache" => RULE_CARGO_CACHE,
    "go_cache" => RULE_GO_CACHE,
    "python_cache" => RULE_PYTHON_CACHE,
    "python_venv" => RULE_PYTHON_VENV,
    "xcode" => RULE_XCODE,
    "xcode_pods" => RULE_XCODE_PODS,
    "xcode_build" => RULE_XCODE_BUILD,
    "android_gradle_project" => RULE_GRADLE_PROJECT,
    "android_gradle_global" => RULE_GRADLE_GLOBAL,
    "trae" => RULE_TRAE,
    "trae_cn" => RULE_TRAE_CN,
    "workbuddy" => RULE_WORKBUDDY,
    "codex" => RULE_CODEX,
    "claude_code" => RULE_CLAUDE_CODE,
    "codebuddy" => RULE_CODEBUDDY,
    "codebuddy_cn" => RULE_CODEBUDDY_CN,
    "vscode" => RULE_VSCODE,
    "grok" => RULE_GROK,
    "cocoapods_repos" => RULE_COCOAPODS_REPOS,
    "android_avd" => RULE_ANDROID_AVD,
    "ios_simulator_device" => RULE_IOS_SIMULATOR_DEVICE,
    "generic" => RULE_GENERIC,
);

/// 通过文案 key 取中文文本（供 GUI 与测试复用，禁止 UI 自行猜测）。
pub fn zh_text(key: &str) -> Option<&'static str> {
    if key == GENERIC_RISK_KEY {
        return Some(RULE_GENERIC.zh_risk_summary);
    }
    if key == GENERIC_REBUILD_KEY {
        return Some(RULE_GENERIC.zh_rebuild_hint);
    }
    all_rules().iter().find_map(|rule| {
        if rule.risk_summary_key == key {
            Some(rule.zh_risk_summary)
        } else if rule.rebuild_hint_key == key {
            Some(rule.zh_rebuild_hint)
        } else {
            None
        }
    })
}

fn safety_level_for_recommend(recommend: Recommend) -> &'static str {
    match recommend {
        Recommend::Safe | Recommend::CacheOnly => "safe",
        Recommend::Caution => "caution",
        Recommend::Advanced => "advanced",
    }
}

/// 将风险元数据写入扫描项（P0-1）。
pub fn annotate_item(item: &mut ScanItem, rule: &DevRule) {
    item.safety_level = rule.safety_level.to_string();
    item.requires_second_confirmation = rule.requires_second_confirmation;
    item.risk_summary_key = rule.risk_summary_key.to_string();
    item.rebuild_hint_key = rule.rebuild_hint_key.to_string();
    item.source_tool = rule.source_tool.to_string();
}

/// 按分类/路径为开发者缓存扫描项补齐风险元数据。
/// 命中的 Task 16 规则一律要求二次确认；其余既有缓存仅补元数据，不改变原有交互。
pub fn annotate_dev_cache_item(item: &mut ScanItem) {
    if !item.deletable {
        // 只读信息项（如会话历史展示）不是删除候选，不标二次确认。
        item.safety_level = safety_level_for_recommend(item.recommend).to_string();
        item.requires_second_confirmation = false;
        if item.risk_summary_key.is_empty() {
            item.risk_summary_key = GENERIC_RISK_KEY.to_string();
        }
        if item.rebuild_hint_key.is_empty() {
            item.rebuild_hint_key = GENERIC_REBUILD_KEY.to_string();
        }
        if item.source_tool.is_empty() {
            item.source_tool = "read_only".to_string();
        }
        return;
    }
    let rule = rule_for_item(item);
    item.safety_level = rule.safety_level.to_string();
    item.requires_second_confirmation = rule.requires_second_confirmation;
    item.risk_summary_key = rule.risk_summary_key.to_string();
    item.rebuild_hint_key = rule.rebuild_hint_key.to_string();
    item.source_tool = rule.source_tool.to_string();
    // P0-2：需二次确认的开发者缓存不允许被“智能选择/全选”默认纳入。
    if rule.requires_second_confirmation {
        item.recommend = if rule.safety_level == "advanced" {
            Recommend::Advanced
        } else {
            Recommend::Caution
        };
        // 确认弹窗直接把引擎权威文案交给 GUI，禁止前端自行猜测。
        item.description = format!("{} {}", rule.zh_risk_summary, rule.zh_rebuild_hint);
    }
}

fn rule_for_item(item: &ScanItem) -> &'static DevRule {
    let category = item.category.as_str();
    let lower = category.to_lowercase();
    let path = item.path.to_lowercase();

    if lower.contains("node依赖")
        || lower.contains("node_modules")
        || path.ends_with("/node_modules")
    {
        return &RULE_NODE_MODULES;
    }
    if lower.contains("trae") {
        return if lower.contains("cn") || path.contains("/trae cn/") {
            &RULE_TRAE_CN
        } else {
            &RULE_TRAE
        };
    }
    if lower.contains("codebuddy") {
        return if lower.contains("cn") || path.contains("/codebuddy cn/") {
            &RULE_CODEBUDDY_CN
        } else {
            &RULE_CODEBUDDY
        };
    }
    if lower.contains("workbuddy") {
        return &RULE_WORKBUDDY;
    }
    if lower.contains("codex") {
        return &RULE_CODEX;
    }
    if lower.contains("claude") {
        return &RULE_CLAUDE_CODE;
    }
    if lower.contains("vscode") || lower.contains("vs code") {
        return &RULE_VSCODE;
    }
    if lower.contains("grok") {
        return &RULE_GROK;
    }
    if lower.contains("xcode") {
        return &RULE_XCODE;
    }
    if lower.contains("gradle") || lower.contains("maven") || lower.contains("java编译") {
        if lower.contains("项目") || lower.contains("java编译") {
            return &RULE_GRADLE_PROJECT;
        }
        return &RULE_GRADLE_GLOBAL;
    }
    if lower.contains("go模块")
        || lower.contains("go构建")
        || lower.starts_with("go缓存")
        || lower.contains("golang")
        || path.contains("go-build")
        || path.contains("/go/pkg/mod")
    {
        return &RULE_GO_CACHE;
    }
    if lower.contains("python") || lower.contains("uv缓存") {
        if path.contains("/.venv") || path.contains("/venv/") || lower.contains("虚拟环境") {
            return &RULE_PYTHON_VENV;
        }
        return &RULE_PYTHON_CACHE;
    }
    if lower.contains("pip") || lower.contains("conda") || lower.contains("poetry") {
        return &RULE_PYTHON_CACHE;
    }
    if lower.contains("rust") || lower.contains("cargo") {
        if path.contains("/.cargo/") || path.contains("cargo") && !path.ends_with("/target") {
            return &RULE_CARGO_CACHE;
        }
        return &RULE_RUST_TARGET;
    }
    if lower.contains("npm")
        || lower.contains("pnpm")
        || lower.contains("yarn")
        || lower.starts_with("bun缓存")
        || lower == "bun"
    {
        return &RULE_NODE_PKG_CACHE;
    }
    if lower.contains("next.js")
        || lower.contains("nuxt")
        || lower.contains("turborepo")
        || lower.contains("sveltekit")
        || lower.contains("astro")
        || lower.contains("remix")
        || lower.contains("构建产物")
        || lower.contains("vite")
        || lower.contains("coverage")
    {
        return &RULE_NODE_BUILD_OUTPUT;
    }

    // 既有其它 dev_cache 项（Homebrew / JetBrains / Docker 等）：保留原推荐等级，
    // 仅补齐元数据；不强制二次确认以免扩大本次变更的交互范围。
    &RULE_GENERIC
}

/// 按类别名反查 Task 16 风险规则（审计日志等只有 category 的场景）。
/// 返回 None 表示不是本次 Task 16 开发者缓存类别。
pub fn rule_for_category(category: &str) -> Option<&'static DevRule> {
    if category.trim().is_empty() {
        return None;
    }
    let item = ScanItem {
        category: category.to_string(),
        ..Default::default()
    };
    let rule = rule_for_item(&item);
    if std::ptr::eq(rule, &RULE_GENERIC) {
        None
    } else {
        Some(rule)
    }
}

/// 对 DevCacheScanner 的全部产出统一补齐风险元数据。
pub fn annotate_dev_cache_items(items: &mut [ScanItem]) {
    for item in items {
        annotate_dev_cache_item(item);
        // 未命中 Task 16 规则的既有缓存沿用自身 recommend 推导的等级。
        if item.source_tool == RULE_GENERIC.source_tool && !item.requires_second_confirmation {
            item.safety_level = safety_level_for_recommend(item.recommend).to_string();
        }
    }
}

/// 开发者缓存路径分类结果（供 MAS 引擎构建候选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevCachePathMatch {
    pub rule_id: &'static str,
    pub category: &'static str,
    pub reason_code: &'static str,
}

impl DevCachePathMatch {
    pub fn rule(&self) -> &'static DevRule {
        rule_by_id(self.rule_id).unwrap_or(&RULE_GENERIC)
    }
}

const APP_CACHE_LEAVES: &[&str] = &[
    "cache",
    "code cache",
    "gpucache",
    "cacheddata",
    "cachedextensionvsixs",
    "logs",
];

fn normalize_components(path: &Path) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(
                value
                    .to_string_lossy()
                    .nfc()
                    .flat_map(char::to_lowercase)
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

fn wildcard_component(component: &str, prefix: &str) -> bool {
    if component == prefix {
        return true;
    }
    match component.strip_prefix(prefix) {
        Some(rest) => rest
            .chars()
            .next()
            .map(|ch| !ch.is_ascii_alphabetic())
            .unwrap_or(true),
        None => false,
    }
}

#[cfg(test)]
fn tail_is(components: &[String], tail: &[&str]) -> bool {
    if components.len() < tail.len() {
        return false;
    }
    let start = components.len() - tail.len();
    tail.iter()
        .enumerate()
        .all(|(index, expected)| match expected.strip_suffix('*') {
            Some(prefix) => wildcard_component(&components[start + index], prefix),
            None => components[start + index] == *expected,
        })
}

fn is_app_cache_leaf(component: &str) -> bool {
    APP_CACHE_LEAVES.contains(&component)
}

/// 判断绝对/相对路径是否属于 Task 16 允许清理的开发者缓存子目录。
/// 只做路径尾段匹配；项目构建产物需由项目分析层用 manifest 证据判定。
pub fn classify_dev_cache_path(path: &Path) -> Option<DevCachePathMatch> {
    let components = normalize_components(path);
    if components.is_empty() {
        return None;
    }
    let len = components.len();
    let last = components[len - 1].as_str();
    let make = |rule_id, category, reason_code| {
        Some(DevCachePathMatch {
            rule_id,
            category,
            reason_code,
        })
    };

    // 1. Claude Code / Codex / Grok：只允许明确存在的 cache/logs 子目录。
    if len >= 2 && (last == "cache" || last == "logs") {
        let parent = components[len - 2].as_str();
        match parent {
            ".claude" => return make("claude_code", "Claude Code缓存", "dev_cache.claude_code"),
            ".codex" => return make("codex", "Codex缓存", "dev_cache.codex"),
            ".grok" => return make("grok", "Grok缓存", "dev_cache.grok"),
            _ => {}
        }
    }

    // 2. Electron 编辑器的 Application Support 纯缓存叶子目录。
    if is_app_cache_leaf(last) && len >= 3 && components[len - 3] == "application support" {
        let app = components[len - 2].as_str();
        if wildcard_component(app, "trae") {
            return if app.contains("cn") {
                make("trae_cn", "Trae CN缓存", "dev_cache.trae")
            } else {
                make("trae", "Trae缓存", "dev_cache.trae")
            };
        }
        if wildcard_component(app, "codebuddy") || app == "codebuddyextension" {
            return if app.contains("cn") {
                make("codebuddy_cn", "CodeBuddy CN缓存", "dev_cache.codebuddy")
            } else {
                make("codebuddy", "CodeBuddy缓存", "dev_cache.codebuddy")
            };
        }
        if app == "workbuddy" || app == "com.tencent.workbuddy.mac" {
            return make("workbuddy", "WorkBuddy缓存", "dev_cache.workbuddy");
        }
        if app == "code" {
            return make("vscode", "VSCode缓存", "dev_cache.vscode");
        }
    }

    // 3. Trae 的系统缓存 bundle（~/Library/Caches/cn.trae.app*）。
    if len >= 3
        && components[len - 3] == "library"
        && components[len - 2] == "caches"
        && wildcard_component(last, "cn.trae.app")
    {
        return make("trae_cn", "Trae CN缓存", "dev_cache.trae");
    }

    // 4. Android Studio 全局缓存。
    if len >= 4
        && components[len - 4] == "library"
        && components[len - 3] == "caches"
        && components[len - 2] == "google"
        && wildcard_component(last, "androidstudio")
    {
        return make(
            "android_gradle_global",
            "Gradle缓存",
            "dev_cache.gradle_global",
        );
    }

    // 5. Xcode 全局 DerivedData / DocumentationCache。
    if len >= 4
        && components[len - 4] == "library"
        && components[len - 3] == "developer"
        && components[len - 2] == "xcode"
        && matches!(
            last,
            "deriveddata" | "documentationcache" | "documentation cache"
        )
    {
        return make("xcode", "Xcode编译", "dev_cache.xcode");
    }

    // 6. Go 全局构建/模块下载缓存。
    if (len >= 2 && components[len - 2] == ".cache" && last == "go-build")
        || (len >= 3
            && components[len - 3] == "library"
            && components[len - 2] == "caches"
            && last == "go-build")
        || (len >= 5
            && components[len - 5] == "go"
            && components[len - 4] == "pkg"
            && components[len - 3] == "mod"
            && components[len - 2] == "cache"
            && last == "download")
    {
        return make("go_cache", "Go缓存", "dev_cache.go_cache");
    }

    // 7. Cargo registry/git 下载缓存。
    if len >= 2 && components[len - 2] == ".cargo" && (last == "registry" || last == "git") {
        return make("cargo_cache", "Cargo缓存", "dev_cache.cargo_cache");
    }

    // 8. Node 包管理器全局缓存。
    if last == ".npm"
        || (len >= 3
            && components[len - 3] == ".bun"
            && components[len - 2] == "install"
            && last == "cache")
        || (len >= 3
            && components[len - 3] == "library"
            && components[len - 2] == "pnpm"
            && last == "store")
        || (len >= 4
            && components[len - 4] == ".local"
            && components[len - 3] == "share"
            && components[len - 2] == "pnpm"
            && last == "store")
    {
        return make("node_pkg_cache", "Node包缓存", "dev_cache.node_pkg_cache");
    }

    // 9. Gradle 全局缓存。
    if (len >= 2 && components[len - 2] == ".gradle" && last == "caches")
        || (len >= 3
            && components[len - 3] == ".gradle"
            && components[len - 2] == "wrapper"
            && last == "dists")
    {
        return make(
            "android_gradle_global",
            "Gradle缓存",
            "dev_cache.gradle_global",
        );
    }

    // 10. Python 工具缓存（pip / uv）。~/.cache/uv 与 ~/Library/Caches/pip。
    if (len >= 2 && components[len - 2] == ".cache" && last == "uv")
        || (len >= 3
            && components[len - 3] == "library"
            && components[len - 2] == "caches"
            && last == "pip")
        || (len >= 2 && components[len - 2] == ".cache" && last == "pip")
    {
        return make("python_cache", "Python缓存", "dev_cache.python_cache");
    }

    // 11. CocoaPods Specs 仓库本地克隆与 Android AVD。
    if len >= 2 && components[len - 2] == ".cocoapods" && last == "repos" {
        return make(
            "cocoapods_repos",
            "CocoaPods仓库",
            "dev_cache.cocoapods_repos",
        );
    }
    if len >= 2 && components[len - 2] == ".android" && last == "avd" {
        return make("android_avd", "Android模拟器镜像", "dev_cache.android_avd");
    }

    // 12. iOS 模拟器设备（~/Library/Developer/CoreSimulator/Devices/<UDID>）。
    if len >= 5
        && components[len - 5] == "library"
        && components[len - 4] == "developer"
        && components[len - 3] == "coresimulator"
        && components[len - 2] == "devices"
        && !last.is_empty()
        && !last.contains('.')
    {
        return make(
            "ios_simulator_device",
            "iOS模拟器设备",
            "dev_cache.ios_simulator_device",
        );
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(value: &str) -> Vec<String> {
        value
            .split('/')
            .filter(|part| !part.is_empty())
            .map(|part| part.to_lowercase())
            .collect()
    }

    #[test]
    fn every_rule_carries_keys_and_risk_copy() {
        for rule in all_rules() {
            assert!(!rule.id.is_empty());
            assert!(!rule.source_tool.is_empty());
            assert!(
                matches!(rule.safety_level, "safe" | "caution" | "advanced"),
                "{}",
                rule.id
            );
            assert!(rule.risk_summary_key.starts_with("risk.dev."));
            assert!(rule.rebuild_hint_key.starts_with("rebuild.dev."));
            assert!(!rule.zh_risk_summary.is_empty());
            assert!(!rule.zh_rebuild_hint.is_empty());
            assert_eq!(zh_text(rule.risk_summary_key), Some(rule.zh_risk_summary));
            assert_eq!(zh_text(rule.rebuild_hint_key), Some(rule.zh_rebuild_hint));
        }
    }

    #[test]
    fn task16_category_rule_mapping_does_not_misclassify_bundler_or_cargo() {
        let mut cargo = ScanItem {
            path: "/Users/x/.cargo/registry".into(),
            category: "Cargo缓存".into(),
            recommend: Recommend::Safe,
            deletable: true,
            ..Default::default()
        };
        annotate_dev_cache_item(&mut cargo);
        assert_eq!(cargo.risk_summary_key, "risk.dev.cargo_cache");
        assert_eq!(cargo.source_tool, "cargo");
        assert!(cargo.requires_second_confirmation);

        let mut go = ScanItem {
            path: "/Users/x/go/pkg/mod/cache/download".into(),
            category: "Go模块".into(),
            recommend: Recommend::Safe,
            deletable: true,
            ..Default::default()
        };
        annotate_dev_cache_item(&mut go);
        assert_eq!(go.risk_summary_key, "risk.dev.go_cache");
        assert_eq!(go.source_tool, "go");

        let mut bundler = ScanItem {
            path: "/Users/x/.bundle/cache".into(),
            category: "Bundler".into(),
            recommend: Recommend::Safe,
            deletable: true,
            ..Default::default()
        };
        annotate_dev_cache_item(&mut bundler);
        assert!(
            !bundler.requires_second_confirmation,
            "Bundler 不能被 bun 子串误判为 Node 包缓存"
        );
        assert_ne!(bundler.risk_summary_key, "risk.dev.node_pkg_cache");
    }

    #[test]
    fn task16_rules_require_second_confirmation() {
        for id in [
            "node_modules",
            "node_build_output",
            "node_pkg_cache",
            "rust_target",
            "cargo_cache",
            "go_cache",
            "python_cache",
            "python_venv",
            "xcode",
            "android_gradle_project",
            "android_gradle_global",
            "trae",
            "trae_cn",
            "workbuddy",
            "codex",
            "claude_code",
            "codebuddy",
            "codebuddy_cn",
            "vscode",
            "grok",
            "cocoapods_repos",
            "android_avd",
            "ios_simulator_device",
        ] {
            let rule = rule_by_id(id).unwrap();
            assert!(rule.requires_second_confirmation, "{id}");
        }
        assert!(!RULE_GENERIC.requires_second_confirmation);
    }

    #[test]
    fn classifies_blind_spot_dev_paths() {
        let cases: &[(&str, &str)] = &[
            ("/Users/x/.cocoapods/repos", "cocoapods_repos"),
            ("/Users/x/.android/avd", "android_avd"),
            (
                "/Users/x/Library/Developer/CoreSimulator/Devices/BC0BDB96-CD89-4316-AF87-2FF3BC4E5C3D",
                "ios_simulator_device",
            ),
        ];
        for (path, expected) in cases {
            let m = classify_dev_cache_path(Path::new(path)).unwrap_or_else(|| panic!("{path}"));
            assert_eq!(m.rule_id, *expected, "{path}");
        }
        // 配置/用户数据不误判
        assert!(classify_dev_cache_path(Path::new("/Users/x/.cocoapods/config")).is_none());
        assert!(classify_dev_cache_path(Path::new("/Users/x/.android/debug.keystore")).is_none());
        assert!(classify_dev_cache_path(Path::new(
            "/Users/x/Library/Developer/CoreSimulator/Devices/device_set.plist"
        ))
        .is_none());
    }

    #[test]
    fn classifies_allowed_tool_caches_and_never_config_dirs() {
        let cases: &[(&str, &str)] = &[
            (
                "/Users/x/Library/Application Support/Trae CN/Cache",
                "trae_cn",
            ),
            (
                "/Users/x/Library/Application Support/Trae CN/Code Cache",
                "trae_cn",
            ),
            (
                "/Users/x/Library/Application Support/Trae CN/GPUCache",
                "trae_cn",
            ),
            (
                "/Users/x/Library/Application Support/Trae CN/CachedData",
                "trae_cn",
            ),
            (
                "/Users/x/Library/Application Support/Trae CN/CachedExtensionVSIXs",
                "trae_cn",
            ),
            (
                "/Users/x/Library/Application Support/Trae CN/logs",
                "trae_cn",
            ),
            ("/Users/x/Library/Application Support/Code/Cache", "vscode"),
            (
                "/Users/x/Library/Application Support/CodeBuddy CN/Cache",
                "codebuddy_cn",
            ),
            (
                "/Users/x/Library/Application Support/CodeBuddyExtension/Cache",
                "codebuddy",
            ),
            ("/Users/x/Library/Caches/cn.trae.app", "trae_cn"),
            ("/Users/x/Library/Caches/cn.trae.app.helper", "trae_cn"),
            (
                "/Users/x/Library/Caches/Google/AndroidStudio2024.1",
                "android_gradle_global",
            ),
            ("/Users/x/Library/Developer/Xcode/DerivedData", "xcode"),
            (
                "/Users/x/Library/Developer/Xcode/DocumentationCache",
                "xcode",
            ),
            ("/Users/x/.cache/go-build", "go_cache"),
            ("/Users/x/Library/Caches/go-build", "go_cache"),
            ("/Users/x/go/pkg/mod/cache/download", "go_cache"),
            ("/Users/x/.cargo/registry", "cargo_cache"),
            ("/Users/x/.cargo/git", "cargo_cache"),
            ("/Users/x/.npm", "node_pkg_cache"),
            ("/Users/x/.bun/install/cache", "node_pkg_cache"),
            ("/Users/x/.gradle/caches", "android_gradle_global"),
            ("/Users/x/Library/Caches/pip", "python_cache"),
            ("/Users/x/.cache/uv", "python_cache"),
            ("/Users/x/.codex/cache", "codex"),
            ("/Users/x/.codex/logs", "codex"),
            ("/Users/x/.claude/cache", "claude_code"),
            ("/Users/x/.claude/logs", "claude_code"),
            ("/Users/x/.grok/cache", "grok"),
            ("/Users/x/.grok/logs", "grok"),
        ];
        for (path, expected) in cases {
            let matched = classify_dev_cache_path(Path::new(path))
                .unwrap_or_else(|| panic!("expected match for {path}"));
            assert_eq!(matched.rule_id, *expected, "{path}");
            assert!(matched.rule().requires_second_confirmation, "{path}");
        }

        let rejected = [
            "/Users/x/Library/Application Support/Trae CN/User",
            "/Users/x/Library/Application Support/Trae CN/workspaceStorage",
            "/Users/x/Library/Application Support/Trae CN/History",
            "/Users/x/Library/Application Support/Trae CN/Cookies",
            "/Users/x/Library/Application Support/Trae CN/CachedConfigurations",
            "/Users/x/Library/Application Support/Trae CN/CachedProfilesData",
            "/Users/x/Library/Application Support/Trae CN",
            "/Users/x/Library/Application Support/Code/User",
            "/Users/x/Library/Application Support/Code/extensions",
            "/Users/x/Library/Application Support/Code/workspaceStorage",
            "/Users/x/Library/Application Support/Code/Local Storage",
            "/Users/x/Library/Application Support/Code/logs/../User",
            "/Users/x/.claude/skills",
            "/Users/x/.claude/projects",
            "/Users/x/.claude/config.json",
            "/Users/x/.claude",
            "/Users/x/.codex/sessions",
            "/Users/x/.codex/auth.json",
            "/Users/x/.codex",
            "/Users/x/.grok/sessions",
            "/Users/x/.grok",
            "/Users/x/.cargo/config.toml",
            "/Users/x/.gradle/daemon",
            "/Users/x/.gradle/init.gradle.kts",
            "/Users/x/go/pkg/mod",
            "/Users/x/project/node_modules",
            "/Users/x/project/dist",
            "/Users/x/project/__pycache__",
            "/Users/x/project/.venv",
            "/Users/x/Library/Application Support/Traefik/Cache",
            "/Users/x/Library/Caches/com.apple.Safari",
        ];
        for path in rejected {
            assert!(
                classify_dev_cache_path(Path::new(path)).is_none(),
                "{path} must not be classified as removable developer cache"
            );
        }
    }

    #[test]
    fn tail_matching_is_case_insensitive_and_requires_full_component() {
        assert_eq!(
            classify_dev_cache_path(Path::new(
                "/Users/x/library/application support/code cache/"
            ))
            .map(|m| m.rule_id),
            None // missing app component
        );
        let matched = classify_dev_cache_path(Path::new(
            "/Users/x/LIBRARY/APPLICATION SUPPORT/CODE/CODE CACHE",
        ))
        .unwrap();
        assert_eq!(matched.rule_id, "vscode");
        let p = p("/a/b");
        assert!(tail_is(&p, &["a", "b"]));
        assert!(!tail_is(&p, &["a", "bc"]));
    }
}
