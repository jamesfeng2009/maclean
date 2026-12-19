//! Windows 应用扫描器
//!
//! 通过 Windows 注册表扫描已安装应用，支持：
//! - App 缓存扫描（%LOCALAPPDATA%/%APPDATA% 下的 Cache 目录）
//! - App 数据扫描（%LOCALAPPDATA%/%APPDATA% 下的应用数据目录）
//! - App 卸载扫描（注册表 Uninstall 键 + UWP 应用）
//!
//! 注册表位置：
//! - HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall (系统级 64位)
//! - HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall (系统级 32位)
//! - HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall (用户级)

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// C-12/F-03 · 统一的带超时 + 退出码检查的命令执行器（见 io_pool.rs）。
use super::io_pool::{command_output_checked, CommandOutcome};
// D-01/F-01 · 残留数据结构刻意放在无 cfg 的 residual_match，这里 pub use 出去，
// 保持 scanner::windows_apps::UninstallResidual 等既有公开路径不变（ops 侧在用）。
use super::residual_match::{
    bloatware_fuzzy_matches, decode_console_output, dedup_indices_by_app_id,
    derive_app_name_from_path, display_name_variants, install_dir_version_token,
    is_deletable_fs_path, is_residual_dir, is_residual_reg_key, parse_reg_value_line_strict,
    registry_output_fingerprint, version_scoped_subkey, EnvCleanupTransport, RegCommandResult,
    RegistryDeleteTransport, ResidualAction, MIN_MATCH_LEN,
};
pub use super::residual_match::{
    EnvVarResidual, FilesystemResidual, RegistryResidual, UninstallResidual,
};
// 保护分级已搬到 win_protection（无 cfg，开发机可测），这里只 re-export 使用。
// 详见 win_protection.rs 顶部注释：判定逻辑放进 cfg(windows) 模块会导致本机 0 覆盖。
use super::win_protection::{check_protection, WinProtectionLevel, WindowsAppInfo};
use super::windows_identity::{
    assert_uninstall_snapshot_unchanged, format_registry_id,
    is_supported_uninstall_registry_identity, normalize_registry_id, normalize_registry_key_path,
    select_app_by_key, select_uwp_by_package, uninstall_path_matches_app,
    valid_uwp_package_full_name, validate_directory_uninstall_target,
};
use super::{
    dir_size, finalize_scan_result, has_home, home_dir, Recommend, ScanItem, ScanResult, Scanner,
};
use crate::provenance::{register_windows_app_candidate, WindowsAppCandidateKind};

/// C-12/F-03 · 查询类命令超时（reg / powershell）。
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);
/// C-12 · 卸载/写入类命令超时：卸载器可能较慢，但不能无限期阻塞。
const ACTION_TIMEOUT: Duration = Duration::from_secs(180);

/// C-12/F-03 · 带超时、退出码检查与非 UTF-8 输出保留的命令执行。
/// 失败（非零退出）、未启动、超时分别记日志，均返回 None，调用方据此跳过，
/// 不再把「命令失败」和「确实没有结果」混为一谈。
fn checked_stdout(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    match command_output_checked(program, args, timeout) {
        CommandOutcome::Success(out) => Some(decode_console_output(&out.stdout)),
        CommandOutcome::Failed(out) => {
            let detail = decode_console_output(&out.stderr);
            crate::logger::warn(&format!("{} 命令执行失败: {}", program, detail.trim()));
            None
        }
        CommandOutcome::SpawnError(e) => {
            crate::logger::warn(&format!("{} 命令无法启动: {}", program, e));
            None
        }
        CommandOutcome::Timeout => {
            crate::logger::warn(&format!("{} 命令超时，跳过本次查询", program));
            None
        }
    }
}

/// C-12 · 写入/删除类命令：返回 (是否成功, 失败详情)。
fn checked_run(program: &str, args: &[&str], timeout: Duration) -> (bool, String) {
    match command_output_checked(program, args, timeout) {
        CommandOutcome::Success(_) => (true, String::new()),
        CommandOutcome::Failed(out) => {
            let detail = decode_console_output(&out.stderr);
            (false, format!("{} 失败: {}", program, detail.trim()))
        }
        CommandOutcome::SpawnError(e) => (false, format!("{} 无法启动: {}", program, e)),
        CommandOutcome::Timeout => (false, format!("{} 超时", program)),
    }
}

fn reg_command_result(outcome: CommandOutcome) -> RegCommandResult {
    match outcome {
        CommandOutcome::Success(output) => {
            RegCommandResult::Success(decode_console_output(&output.stdout))
        }
        CommandOutcome::Failed(output) => RegCommandResult::Failed {
            // 仅用于错误分类；上层不得把完整 output 写入日志。
            stdout: decode_console_output(&output.stdout),
            stderr: decode_console_output(&output.stderr),
        },
        CommandOutcome::SpawnError(error) => RegCommandResult::SpawnError(error),
        CommandOutcome::Timeout => RegCommandResult::Timeout,
    }
}

/// 扫描时读取目标键及全部子键并生成不含明文的子树指纹。
/// 失败/超时/无法解析均返回 None，由调用方把该项标为不可自动删除。
fn query_registry_value_fingerprint(key_path: &str) -> Option<String> {
    match command_output_checked("reg", &["query", key_path, "/s"], QUERY_TIMEOUT) {
        CommandOutcome::Success(output) => {
            let stdout = decode_console_output(&output.stdout);
            registry_output_fingerprint(&stdout, key_path).ok()
        }
        CommandOutcome::Failed(_) | CommandOutcome::SpawnError(_) | CommandOutcome::Timeout => None,
    }
}

// =========================================================================
//  UWP 预装应用数据库（bloatware 列表）
//
//  参考 Win11Debloat (https://github.com/Raphire/Win11Debloat) Config/Apps.json
//  收录 50+ 个常见预装 UWP 应用，带友好名称、推荐等级、卸载方式。
//  用于在 App 卸载 Tab 中高亮显示可安全清理的 bloatware。
// =========================================================================

/// UWP 预装应用条目
#[derive(Debug, Clone)]
pub struct BloatwareEntry {
    /// 友好显示名称
    pub friendly_name: &'static str,
    /// UWP 包名或 AppId（用于匹配 Get-AppxPackage / WinGet）
    pub app_id: &'static str,
    /// 描述
    pub description: &'static str,
    /// 是否默认选中（对应 Win11Debloat 的 SelectedByDefault）
    pub selected_by_default: bool,
    /// 推荐等级（对应 maclean 的 Recommend）
    pub recommend: Recommend,
    /// 卸载方式：Appx / WinGet / AppxOrWinGet
    pub removal_method: RemovalMethod,
}

/// 卸载方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RemovalMethod {
    /// 通过 Remove-AppxPackage 卸载
    Appx,
    /// 通过 winget uninstall 卸载
    WinGet,
    /// 优先 Appx，失败则尝试 WinGet
    AppxOrWinGet,
}

// =========================================================================
//  P2-1: 动态 bloatware 数据库（用户 apps.json 可覆盖内置 DB）
// =========================================================================

/// 可序列化的 bloatware 条目（owned 版本，兼容 Win11Debloat Apps.json 格式）
///
/// JSON 示例:
/// ```json
/// {
///   "FriendlyName": "Clipchamp",
///   "AppId": "Clipchamp.Clipchamp",
///   "Description": "Video editor from Microsoft",
///   "SelectedByDefault": true,
///   "Recommendation": "safe",
///   "RemovalMethod": "Appx"
/// }
/// ```
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BloatwareEntryOwned {
    pub friendly_name: String,
    pub app_id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub selected_by_default: bool,
    #[serde(
        rename = "Recommendation",
        with = "recommend_serde",
        default = "default_recommend"
    )]
    pub recommend: Recommend,
    #[serde(default = "default_removal_method")]
    pub removal_method: RemovalMethod,
}

fn default_recommend() -> Recommend {
    Recommend::Safe
}

fn default_removal_method() -> RemovalMethod {
    RemovalMethod::Appx
}

/// Recommend 与 Win11Debloat 字符串格式的互转
///
/// JSON: "safe" | "caution" | "advanced" | "cacheonly"（大小写不敏感）
mod recommend_serde {
    use super::Recommend;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(r: &Recommend, s: S) -> Result<S::Ok, S::Error> {
        let text = match r {
            Recommend::Safe => "safe",
            Recommend::CacheOnly => "cacheonly",
            Recommend::Caution => "caution",
            Recommend::Advanced => "advanced",
        };
        s.serialize_str(text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Recommend, D::Error> {
        let text = String::deserialize(d)?.to_lowercase();
        Ok(match text.as_str() {
            "safe" => Recommend::Safe,
            "cacheonly" | "cache_only" | "cache" => Recommend::CacheOnly,
            "caution" => Recommend::Caution,
            "advanced" => Recommend::Advanced,
            // F-04 · 未知等级不再 fail-open 成 Safe（默认勾选档），
            // 收敛为最保守的 Advanced，避免写错等级就变成默认勾选。
            _ => Recommend::Advanced,
        })
    }
}

/// Win11Debloat Apps.json 顶层结构
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AppsJsonFile {
    #[serde(default)]
    #[allow(dead_code)]
    version: String,
    apps: Vec<BloatwareEntryOwned>,
}

/// 内置 DB 转 owned 版本
fn builtin_entries_owned() -> Vec<BloatwareEntryOwned> {
    BLOATWARE_DB
        .iter()
        .map(|e| BloatwareEntryOwned {
            friendly_name: e.friendly_name.to_string(),
            app_id: e.app_id.to_string(),
            description: e.description.to_string(),
            selected_by_default: e.selected_by_default,
            recommend: e.recommend,
            removal_method: e.removal_method,
        })
        .collect()
}

/// F-04 · 按 app_id 去重（忽略大小写，保留首次出现）并校验唯一性。
/// 内置 DB 里 Microsoft.BingWeather / WindowsSoundRecorder 各出现两次，
/// 不去重会让同一应用匹配到两条推荐等级不同的条目。
fn dedup_bloatware(entries: Vec<BloatwareEntryOwned>, source: &str) -> Vec<BloatwareEntryOwned> {
    let ids: Vec<String> = entries.iter().map(|e| e.app_id.clone()).collect();
    let keep = dedup_indices_by_app_id(&ids);
    if keep.len() != entries.len() {
        crate::logger::warn(&format!(
            "{} 存在 {} 个重复 app_id，已按首次出现去重",
            source,
            entries.len() - keep.len()
        ));
    }
    keep.into_iter().map(|i| entries[i].clone()).collect()
}

/// 加载 bloatware 条目（用户 apps.json 优先，内置 DB 兜底）
fn load_bloatware_entries() -> Vec<BloatwareEntryOwned> {
    let user_path = crate::config::apps_json_path();
    if let Ok(content) = std::fs::read_to_string(&user_path) {
        match serde_json::from_str::<AppsJsonFile>(&content) {
            Ok(cfg) if !cfg.apps.is_empty() => {
                crate::logger::info(&format!(
                    "已加载用户 bloatware 配置 ({}): {} 项",
                    user_path.display(),
                    cfg.apps.len()
                ));
                return dedup_bloatware(cfg.apps, "用户 apps.json");
            }
            Ok(_) => {
                crate::logger::error("用户 apps.json 为空，回退内置数据库");
            }
            Err(e) => {
                crate::logger::error(&format!("用户 apps.json 解析失败（回退内置）: {}", e));
            }
        }
    }
    dedup_bloatware(builtin_entries_owned(), "内置 bloatware DB")
}

/// 全局 bloatware 数据库（启动时加载一次）
static BLOATWARE_CACHE: std::sync::OnceLock<Vec<BloatwareEntryOwned>> = std::sync::OnceLock::new();

/// 获取 bloatware 数据库引用
pub fn bloatware_db() -> &'static [BloatwareEntryOwned] {
    BLOATWARE_CACHE.get_or_init(load_bloatware_entries)
}

/// 内置 bloatware 数据库（50+ 项）
///
/// 按类别分组：Microsoft 系 → OEM/第三方 → 游戏/娱乐 → 工具
pub const BLOATWARE_DB: &[BloatwareEntry] = &[
    // ===== Microsoft 系 =====
    BloatwareEntry {
        friendly_name: "Clipchamp",
        app_id: "Clipchamp.Clipchamp",
        description: "Video editor from Microsoft",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "3D Builder",
        app_id: "Microsoft.3DBuilder",
        description: "Basic 3D modeling software",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Cortana",
        app_id: "Microsoft.549981C3F5F10",
        description: "Microsoft Cortana voice assistant (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Finance",
        app_id: "Microsoft.BingFinance",
        description: "Finance news and tracking via Bing (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Food And Drink",
        app_id: "Microsoft.BingFoodAndDrink",
        description: "Recipes and food news via Bing (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Health And Fitness",
        app_id: "Microsoft.BingHealthAndFitness",
        description: "Health and fitness tracking/news via Bing (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing News",
        app_id: "Microsoft.BingNews",
        description: "News aggregator via Bing (Replaced by Microsoft News/Start)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Sports",
        app_id: "Microsoft.BingSports",
        description: "Sports news and scores via Bing (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Translator",
        app_id: "Microsoft.BingTranslator",
        description: "Translation service via Bing",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Travel",
        app_id: "Microsoft.BingTravel",
        description: "Travel planning and news via Bing (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Bing Weather",
        app_id: "Microsoft.BingWeather",
        description: "Weather forecast via Bing",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Copilot",
        app_id: "XP9CXNGPPJ97XX",
        description: "AI assistant integrated into Windows",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::WinGet,
    },
    BloatwareEntry {
        friendly_name: "Copilot+ AI Hub",
        app_id: "Microsoft.Windows.AIHub",
        description: "Copilot+ AI Hub app (Windows 11 24H2+)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft PC Manager",
        app_id: "Microsoft.PCManager",
        description: "Microsoft PC Manager system cleanup tool",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Get Started",
        app_id: "Microsoft.Getstarted",
        description: "Tips and introductory guide for Windows",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Messaging",
        app_id: "Microsoft.Messaging",
        description: "Messaging app (Largely discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "3D Viewer",
        app_id: "Microsoft.Microsoft3DViewer",
        description: "Viewer for 3D models",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Journal",
        app_id: "Microsoft.MicrosoftJournal",
        description: "Digital note-taking app optimized for pen input",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Office Hub",
        app_id: "Microsoft.MicrosoftOfficeHub",
        description: "Hub to access Microsoft Office apps and documents",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Power BI",
        app_id: "Microsoft.MicrosoftPowerBIForWindows",
        description: "Business analytics service client",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Solitaire Collection",
        app_id: "Microsoft.MicrosoftSolitaireCollection",
        description: "Collection of solitaire card games",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Sticky Notes",
        app_id: "Microsoft.MicrosoftStickyNotes",
        description: "Digital sticky notes app (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Mixed Reality Portal",
        app_id: "Microsoft.MixedReality.Portal",
        description: "Portal for Windows Mixed Reality headsets",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Network Speed Test",
        app_id: "Microsoft.NetworkSpeedTest",
        description: "Internet connection speed test utility",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft News",
        app_id: "Microsoft.News",
        description: "News aggregator (now part of Microsoft Start)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "OneNote",
        app_id: "Microsoft.Office.OneNote",
        description: "Digital note-taking app (UWP version)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Sway",
        app_id: "Microsoft.Office.Sway",
        description: "Presentation and storytelling app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "One Connect",
        app_id: "Microsoft.OneConnect",
        description: "Mobile Operator management app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Print 3D",
        app_id: "Microsoft.Print3D",
        description: "3D printing preparation software",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Power Automate",
        app_id: "Microsoft.PowerAutomateDesktop",
        description: "Desktop automation tool (RPA)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Skype (UWP)",
        app_id: "Microsoft.SkypeApp",
        description: "Skype communication app (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft To Do",
        app_id: "Microsoft.Todos",
        description: "To-do list and task management app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Dev Home",
        app_id: "Microsoft.Windows.DevHome",
        description: "Developer dashboard (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Alarms & Clock",
        app_id: "Microsoft.WindowsAlarms",
        description: "Alarms & Clock app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Feedback Hub",
        app_id: "Microsoft.WindowsFeedbackHub",
        description: "App for providing feedback to Microsoft",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Windows Maps",
        app_id: "Microsoft.WindowsMaps",
        description: "Mapping and navigation app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Sound Recorder",
        app_id: "Microsoft.WindowsSoundRecorder",
        description: "Basic audio recording app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Xbox Console Companion",
        app_id: "Microsoft.XboxApp",
        description: "Old Xbox Console Companion App (Discontinued)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Movies & TV",
        app_id: "Microsoft.ZuneVideo",
        description: "Movies & TV app (Films & TV)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Family Safety",
        app_id: "MicrosoftCorporationII.MicrosoftFamily",
        description: "Family Safety App for managing family accounts",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Quick Assist",
        app_id: "MicrosoftCorporationII.QuickAssist",
        description: "Remote assistance tool",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Teams (Old)",
        app_id: "MicrosoftTeams",
        description: "Old Microsoft Teams personal (MS Store)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Teams (New)",
        app_id: "MSTeams",
        description: "New Microsoft Teams app (Work/School/Personal)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    // ===== OEM/第三方 =====
    BloatwareEntry {
        friendly_name: "ACG Media Player",
        app_id: "ACGMediaPlayer",
        description: "Media player app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Actipro Software",
        app_id: "ActiproSoftwareLLC",
        description: "UI controls or software components, often bundled by OEMs",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Adobe Photoshop Express",
        app_id: "AdobeSystemsIncorporated.AdobePhotoshopExpress",
        description: "Basic photo editing app from Adobe",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Amazon",
        app_id: "Amazon.com.Amazon",
        description: "Amazon shopping app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Prime Video",
        app_id: "AmazonVideo.PrimeVideo",
        description: "Amazon Prime Video streaming service app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Autodesk SketchBook",
        app_id: "AutodeskSketchBook",
        description: "Digital drawing and sketching app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Candy Crush Saga",
        app_id: "CandyCrushSaga",
        description: "Popular puzzle game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Candy Crush Soda Saga",
        app_id: "CandyCrushSodaSaga",
        description: "Puzzle game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Disney Magic Kingdoms",
        app_id: "DisneyMagicKingdoms",
        description: "Disney-themed simulation game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Dolby Access",
        app_id: "DolbyLaboratories.DolbyAccess",
        description: "Dolby Atmos sound enhancement app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Dolby Audio",
        app_id: "DolbyLaboratories.DolbyAudio",
        description: "Dolby audio driver companion app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Dragon Mania Legends",
        app_id: "DragonManiaLegends",
        description: "Dragon breeding simulation game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Farm Heroes Saga",
        app_id: "FarmHeroesSaga",
        description: "Puzzle game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Hidden City",
        app_id: "HiddenCityMysteryofShadows",
        description: "Hidden object adventure game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "iHeartRadio",
        app_id: "iHeartRadio",
        description: "Radio and music streaming app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "LinkedIn",
        app_id: "LinkedInforWindows",
        description: "Professional networking app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "March of Empires",
        app_id: "MarchofEmpires",
        description: "Strategy game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Minecraft",
        app_id: "Minecraft",
        description: "Minecraft for Windows 10/11 (Bedrock Edition)",
        selected_by_default: true,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Netflix",
        app_id: "Netflix",
        description: "Streaming service app",
        selected_by_default: true,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Pandora",
        app_id: "PandoraMediaInc",
        description: "Music streaming app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Phototastic Collage",
        app_id: "PhototasticCollage",
        description: "Photo collage maker",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "PicsArt Photo Studio",
        app_id: "PicsArtPhotoStudio",
        description: "Photo editing app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Royal Revolt 2",
        app_id: "RoyalRevolt2",
        description: "Strategy game",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Shazam",
        app_id: "Shazam",
        description: "Music recognition app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Snapchat",
        app_id: "Snapchat",
        description: "Social media app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Speed Test by Ookla",
        app_id: "Ookla.Speedtest",
        description: "Internet speed test app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Spotify",
        app_id: "SpotifyAB.SpotifyMusic",
        description: "Music streaming app",
        selected_by_default: true,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "TikTok",
        app_id: "TikTok",
        description: "Short video app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "TripAdvisor",
        app_id: "TripAdvisor",
        description: "Travel reviews app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Twitter",
        app_id: "Twitter",
        description: "Social media app (X)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Viber",
        app_id: "Viber",
        description: "Messaging and calling app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Wikipedia",
        app_id: "Wikipedia",
        description: "Wikipedia app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Wunderlist",
        app_id: "Wunderlist",
        description: "To-do list app (Discontinued, replaced by Microsoft To Do)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Xbox Game Bar",
        app_id: "Microsoft.XboxGamingOverlay",
        description: "Game bar overlay for recording and sharing",
        selected_by_default: false,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Xbox Game Speech Window",
        app_id: "Microsoft.XboxSpeechToTextOverlay",
        description: "Speech-to-text overlay for gaming",
        selected_by_default: false,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Xbox Identity Provider",
        app_id: "Microsoft.XboxIdentityProvider",
        description: "Xbox authentication provider",
        selected_by_default: false,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Your Phone",
        app_id: "Microsoft.YourPhone",
        description: "Phone Link companion app",
        selected_by_default: false,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Groove Music",
        app_id: "Microsoft.ZuneMusic",
        description: "Music player (Discontinued, replaced by Media Player)",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Mail and Calendar",
        app_id: "microsoft.windowscommunicationsapps",
        description: "Built-in mail and calendar app",
        selected_by_default: false,
        recommend: Recommend::Caution,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft People",
        app_id: "Microsoft.People",
        description: "Contacts management app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Edge",
        app_id: "Microsoft.MicrosoftEdge",
        description: "Web browser (Stable)",
        selected_by_default: false,
        recommend: Recommend::Advanced,
        removal_method: RemovalMethod::AppxOrWinGet,
    },
    BloatwareEntry {
        friendly_name: "Microsoft Edge Dev",
        app_id: "Microsoft.MicrosoftEdgeDevToolsClient",
        description: "Edge developer tools",
        selected_by_default: false,
        recommend: Recommend::Advanced,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Paint 3D",
        app_id: "Microsoft.MSPaint",
        description: "3D painting app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Voice Recorder",
        app_id: "Microsoft.WindowsSoundRecorder",
        description: "Voice recording app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
    BloatwareEntry {
        friendly_name: "Weather",
        app_id: "Microsoft.BingWeather",
        description: "Weather app",
        selected_by_default: true,
        recommend: Recommend::Safe,
        removal_method: RemovalMethod::Appx,
    },
];

// =========================================================================
//  磁盘扫描配置
//
//  默认只扫描 C 盘（大部分应用安装在 C 盘）。
//  D-12 · 用户可通过 set_scan_all_disks(true) 或环境变量
//  MACLEAN_SCAN_ALL_DISKS=1 开启扫描全部磁盘；后者让 CLI/UI 无需改代码即可
//  接线，避免 SCAN_ALL_DISKS 恒 false、D–J 盘分支永不生效的死配置。
//  注册表扫描始终覆盖所有盘符的应用（UninstallString 含完整路径），
//  此配置仅影响 Program Files 直接目录扫描。
// =========================================================================

static SCAN_ALL_DISKS: AtomicBool = AtomicBool::new(false);

/// 设置是否扫描全部磁盘（程序内开关）
pub fn set_scan_all_disks(enabled: bool) {
    SCAN_ALL_DISKS.store(enabled, Ordering::Relaxed);
    crate::logger::info(&format!(
        "磁盘扫描配置: {}",
        if enabled { "全部磁盘" } else { "仅 C 盘" }
    ));
}

/// 获取当前磁盘扫描配置（外部开关经环境变量生效）
pub fn should_scan_all_disks() -> bool {
    if SCAN_ALL_DISKS.load(Ordering::Relaxed) {
        return true;
    }
    std::env::var("MACLEAN_SCAN_ALL_DISKS")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

/// 列出系统可用的磁盘盘符
pub fn list_available_disks() -> Vec<char> {
    let mut disks = vec!['C'];
    for drive in ['D', 'E', 'F', 'G', 'H', 'I', 'J'] {
        let path = format!("{}:\\", drive);
        if Path::new(&path).exists() {
            disks.push(drive);
        }
    }
    disks
}

// =========================================================================
//  应用保护规则（通用检测，非枚举具体应用名）
//
//  设计原则：
//  1. Critical（系统关键）：用注册表 SystemComponent 标志 + 系统安装路径 +
//     Microsoft 发布者 + 系统关键词，不枚举具体应用名
//  2. Security（安全软件）：用厂商关键词（稳定）+ 类别关键词（覆盖未列出厂商）
//  3. DataProtected（数据保护）：用功能类别关键词 + 数据目录大小启发式
//     （任何用户数据 >50MB 的应用自动标记，无需枚举 IM/云盘等应用）
// =========================================================================

/// Windows 系统级目录名称列表
///
/// 用于 App 残留扫描时跳过系统/共享目录，避免误删。
/// 名称统一使用小写，通过 `is_windows_system_name` 做不区分大小写匹配。
const WINDOWS_SYSTEM_NAMES: &[&str] = &[
    // 系统目录
    "microsoft",
    "windows",
    "packages",
    "programdata",
    "winsxs",
    "system32",
    "syswow64",
    // 系统组件
    "microsoftedge",
    "microsoftedgeupdate",
    "edge",
    "edgeupdate",
    "office",
    "teams",
    "onedrive",
    // 错误报告
    "crashdumps",
    "crashreports",
    "errorreports",
    "wer",
    "wermgr",
    // 系统服务
    "d3dscache",
    "vault",
    "identitycrl",
    "credentials",
    "wbem",
    "catroot",
    "catroot2",
    "driverstore",
    "drivers",
    "config",
    "logs",
    "fonts",
    "help",
    "ime",
    "inf",
    "migration",
    "debug",
    "diagnostics",
    "serviceprofiles",
    "servicing",
    "speech",
    "speech_onecore",
    "systemapps",
    "systemresources",
    "twain_32",
    "web",
    // 用户配置
    "roaming",
    "local",
    "locallow",
    "usertemplates",
    "network",
    "start menu",
    // 厂商共享目录（删除可能影响同厂商其他产品）
    "adobe",
    "macromedia",
    "common files",
    "common",
    "nvidia",
    "amd",
    "intel",
    "realtek",
    "synaptics",
    "logitech",
    "corsair",
    "razer",
    "steelseries",
    "msi",
    "gigabyte",
    "asrock",
    "creative",
    "dolby",
    "nahimic",
    "bangolufsen",
    "hp",
    "dell",
    "lenovo",
    "asus",
    "acer",
    "huawei",
    "xiaomi",
    "samsung",
    "lg",
    "sony",
];

/// 判断目录名是否为 Windows 系统级目录
fn is_windows_system_name(name: &str) -> bool {
    WINDOWS_SYSTEM_NAMES
        .iter()
        .any(|&sys| name.eq_ignore_ascii_case(sys))
}

/// 在 bloatware 数据库中查找匹配的应用
///
/// 匹配策略（按优先级）：
/// 1. 精确匹配 app_id（UWP 的 Name 字段即包名，如 Microsoft.BingWeather）
/// 2. 精确匹配 app_id 与 PackageFullName 的 Name 段（第一个 '_' 之前）
/// 3. 精确匹配 friendly_name（应用显示名，主要命中 Win32 DisplayName）
/// 4. 模糊匹配：**仅对 UWP 包全名**，且 app_id / friendly_name 须达 MIN_MATCH_LEN
///
/// A-11 · 返回 (条目, 是否精确匹配)。1-3 级才算精确，模糊档不参与
/// selected_by_default —— 否则 "Twitter" / "Weather" 这类短 app_id
/// 会把普通应用误配成预装应用并默认勾选。
fn find_bloatware_match(app: &WindowsAppInfo) -> Option<(&'static BloatwareEntryOwned, bool)> {
    let db = bloatware_db();

    // 1. 精确匹配 app_id（UWP 扫描时 name 字段存的就是包名）
    for entry in db {
        if entry.app_id.eq_ignore_ascii_case(&app.name) {
            return Some((entry, true));
        }
    }

    // 2. PackageFullName 的 Name 段匹配（格式: <Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>）
    if app.is_uwp {
        let pkg_name = app.key_name.split('_').next().unwrap_or("");
        if !pkg_name.is_empty() {
            for entry in db {
                if entry.app_id.eq_ignore_ascii_case(pkg_name) {
                    return Some((entry, true));
                }
            }
        }
    }

    // 3. 精确匹配 friendly_name（应用显示名）
    for entry in db {
        if entry.friendly_name.eq_ignore_ascii_case(&app.name) {
            return Some((entry, true));
        }
    }

    // 4. 模糊档：只认 UWP 包全名（is_uwp=true），且名字须达 MIN_MATCH_LEN。
    // Win32 注册表键名一概不走模糊档，避免短 app_id 误配普通应用。
    if app.is_uwp {
        let full_name_lower = app.key_name.to_lowercase();
        for entry in db {
            if bloatware_fuzzy_matches(&entry.app_id, &app.key_name, true) {
                return Some((entry, false));
            }
            let friendly_lower = entry.friendly_name.to_lowercase();
            if friendly_lower.len() >= MIN_MATCH_LEN && full_name_lower.contains(&friendly_lower) {
                return Some((entry, false));
            }
        }
    }

    None
}

// =========================================================================
//  注册表扫描
// =========================================================================

/// 查询注册表 Uninstall 键下所有应用
///
/// 使用 `reg query` 命令查询三个注册表位置。
fn scan_registry_uninstall() -> Vec<WindowsAppInfo> {
    let mut apps = Vec::new();

    let reg_paths = [
        (
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            "HKLM",
            "64",
        ),
        (
            r"HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            "HKLM",
            "32",
        ),
        (
            r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            "HKCU",
            "64",
        ),
        (
            r"HKCU\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            "HKCU",
            "32",
        ),
    ];

    for (reg_path, hive, view) in &reg_paths {
        // T-031：一次 `/s` 取回整棵子树，之后全在内存里遍历。
        // 旧实现对每个子键单独 `reg query`，300 个应用 = 300+ 次进程冷启动。
        let Some(stdout) = checked_stdout("reg", &["query", *reg_path, "/s"], QUERY_TIMEOUT) else {
            continue;
        };
        for key in crate::reg_tree::parse_reg_query_subtree(&stdout) {
            let key_name = key.path.rsplit('\\').next().unwrap_or("").to_string();
            if key_name.is_empty() || key_name.eq_ignore_ascii_case(reg_path) {
                continue;
            }
            if let Some(mut app) = app_info_from_reg_key(&key, &key_name) {
                app.registry_id = Some(format_registry_id(hive, view, &key.path));
                apps.push(app);
            }
        }
    }

    apps
}

/// T-031：从已解析的子树节点构造应用信息（纯逻辑，无进程）
fn app_info_from_reg_key(
    key: &crate::reg_tree::RegKeyValues,
    key_name: &str,
) -> Option<WindowsAppInfo> {
    let name = key.get_ci("DisplayName")?.to_string();
    // 跳过没有名称或名称为空的应用
    if name.trim().is_empty() {
        return None;
    }
    let install_location = key
        .get_ci("InstallLocation")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let estimated_size = key.get_ci("EstimatedSize").and_then(parse_reg_dword_or_dec);
    let system_component = key
        .get_ci("SystemComponent")
        .map(crate::reg_tree::value_is_true)
        .unwrap_or(false);

    Some(WindowsAppInfo {
        name,
        install_location,
        uninstall_string: key.get_ci("UninstallString").map(str::to_string),
        quiet_uninstall_string: key.get_ci("QuietUninstallString").map(str::to_string),
        estimated_size, // KB
        publisher: key.get_ci("Publisher").map(str::to_string),
        display_version: key.get_ci("DisplayVersion").map(str::to_string),
        key_name: key_name.to_string(),
        registry_id: None,
        is_uwp: false,
        system_component,
    })
}

/// `EstimatedSize` 可能是十进制也可能是 `0x1a00`
fn parse_reg_dword_or_dec(value: &str) -> Option<u64> {
    let v = value.trim();
    if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok();
    }
    v.parse::<u64>().ok()
}

// F-02/C-12 · 解析 reg query 输出行的纯函数来自 `residual_match`（无 cfg，
// 开发机可测）：精确比较第一个 token 字段名、DWORD 的 0x 值转十进制，
// 不再用 contains 把 QuietUninstallString 吞进 UninstallString 分支。

/// 扫描 UWP/Store 应用（通过 PowerShell）
fn scan_uwp_apps() -> Vec<WindowsAppInfo> {
    let ps_cmd =
        "Get-AppxPackage | Select-Object Name, PackageFullName, Version, InstallLocation | ConvertTo-Json";
    let mut apps = Vec::new();
    // C-12/F-03 · 超时 + 退出码检查 + 非 UTF-8 输出保留；中文包名不再被压成 U+FFFD。
    let Some(stdout) = checked_stdout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_cmd],
        QUERY_TIMEOUT,
    ) else {
        return apps;
    };
    // 解析 JSON（简化处理，PowerShell 可能返回数组或单对象）
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout) {
        let arr = if json.is_array() {
            json.as_array().unwrap().clone()
        } else {
            vec![json]
        };
        for item in arr {
            let name = item
                .get("Name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let full_name = item
                .get("PackageFullName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let install = item
                .get("InstallLocation")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if name.is_empty() {
                continue;
            }
            apps.push(WindowsAppInfo {
                name,
                install_location: install,
                uninstall_string: Some(format!("Remove-AppxPackage -Package {}", full_name)),
                quiet_uninstall_string: Some(format!("Remove-AppxPackage -Package {}", full_name)),
                estimated_size: None,
                publisher: None,
                display_version: item
                    .get("Version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                key_name: full_name,
                registry_id: None,
                is_uwp: true,
                system_component: false,
            });
        }
    }
    apps
}

/// 直接扫描 C:\Program Files\ 和 C:\Program Files (x86)\ 目录
///
/// 查找包含卸载程序（uninstall.exe、unins000.exe 等）的应用目录，
/// 补充注册表中未登记的应用（便携应用、手动解压安装的工具等）。
///
/// 默认只扫描 C 盘，开启 set_scan_all_disks(true) 后扫描所有盘符。
fn scan_program_files_dirs() -> Vec<WindowsAppInfo> {
    let mut apps = Vec::new();

    // 卸载程序文件名（按常见程度排序）
    let uninstaller_names = [
        "uninstall.exe",
        "uninst.exe",
        "unins000.exe",
        "unins001.exe",
        "uninstaller.exe",
        "uninstall-helper.exe",
    ];

    // 搜索目录：默认 C:\Program Files\、C:\Program Files (x86)\
    let mut search_dirs: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files"),
        PathBuf::from(r"C:\Program Files (x86)"),
    ];

    // 开启全盘扫描后，按实际存在的盘符枚举（D-12 · list_available_disks 接线）
    if should_scan_all_disks() {
        crate::logger::info("扫描全部磁盘的 Program Files 目录");
        for drive in list_available_disks() {
            if drive == 'C' {
                continue; // C 盘已在默认搜索目录中
            }
            let pf = PathBuf::from(format!("{}:\\Program Files", drive));
            let pf_x86 = PathBuf::from(format!("{}:\\Program Files (x86)", drive));
            if pf.is_dir() {
                search_dirs.push(pf);
            }
            if pf_x86.is_dir() {
                search_dirs.push(pf_x86);
            }
        }
    }

    for base in &search_dirs {
        let entries = match std::fs::read_dir(base) {
            Ok(e) => e,
            Err(_) => continue,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            let dir_name = entry.file_name().to_string_lossy().to_string();

            // 跳过系统目录
            let dir_lower = dir_name.to_lowercase();
            if dir_lower.starts_with("windows")
                || dir_lower.starts_with("microsoft")
                || dir_lower.starts_with("common files")
                || dir_lower == "internet explorer"
                || dir_lower == "windowsapps"
            {
                continue;
            }

            // 在应用目录中查找卸载程序
            for uninst_name in &uninstaller_names {
                let uninst_path = path.join(uninst_name);
                if uninst_path.exists() {
                    let size = dir_size(&path);
                    apps.push(WindowsAppInfo {
                        name: dir_name.clone(),
                        install_location: Some(path.to_string_lossy().to_string()),
                        uninstall_string: Some(uninst_path.to_string_lossy().to_string()),
                        quiet_uninstall_string: None,
                        estimated_size: Some(size / 1024),
                        publisher: None,
                        display_version: None,
                        // 完整安装路径是稳定身份；只用目录名会让 Program Files
                        // 与 Program Files (x86) 下的同名应用互相串用。
                        key_name: format!("dir:{}", path.display()),
                        registry_id: None,
                        is_uwp: false,
                        system_component: false,
                    });
                    break; // 每个目录只添加一个卸载入口
                }
            }
        }
    }

    apps
}

/// 获取所有已安装应用（注册表 + UWP + Program Files 直接扫描）
///
/// 三个数据源并行扫描，加速应用列表获取。
static UNINSTALL_SNAPSHOTS: std::sync::OnceLock<
    std::sync::RwLock<std::collections::HashMap<String, WindowsAppInfo>>,
> = std::sync::OnceLock::new();

fn uninstall_snapshots(
) -> &'static std::sync::RwLock<std::collections::HashMap<String, WindowsAppInfo>> {
    UNINSTALL_SNAPSHOTS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

/// 残留对象也必须来自本次 core 扫描。IPC 中的 `deletable`、指纹、路径和
/// `is_system` 都是不可信输入；只有与该表完全匹配的对象才允许进入删除
/// 出口。重新卸载/重新扫描会替换整个集合，避免旧应用的授权长期累积。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResidualAdmission {
    registry_fingerprint: Option<String>,
    env_value: String,
    env_type: Option<String>,
    env_system: bool,
    /// PATH 只允许删除扫描时已判定属于该应用的条目，而不是旧 PATH 中任意项。
    path_entries: Option<Vec<String>>,
}

#[derive(Default)]
struct ResidualAdmissionState {
    /// 每次新一轮盘点/卸载单调递增；旧轮次只能读取该值，不能修改新代。
    generation: u64,
    entries: std::collections::HashMap<String, ResidualAdmission>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResidualRoundToken(u64);

type ResidualAdmissionReadGuard = std::sync::RwLockReadGuard<'static, ResidualAdmissionState>;

static RESIDUAL_ADMISSIONS: std::sync::OnceLock<std::sync::RwLock<ResidualAdmissionState>> =
    std::sync::OnceLock::new();

fn residual_admissions() -> &'static std::sync::RwLock<ResidualAdmissionState> {
    RESIDUAL_ADMISSIONS.get_or_init(|| {
        std::sync::RwLock::new(ResidualAdmissionState {
            generation: 0,
            entries: std::collections::HashMap::new(),
        })
    })
}

fn read_residual_admissions() -> Result<ResidualAdmissionReadGuard, String> {
    residual_admissions()
        .read()
        .map_err(|_| "残留扫描快照不可读，请重新扫描".to_string())
}

fn residual_registry_key(key_path: &str) -> Option<String> {
    Some(format!(
        "registry:{}",
        crate::scanner::windows_identity::normalize_registry_key_path(key_path)?
    ))
}

fn residual_env_key(is_system: bool, name: &str) -> String {
    format!(
        "env:{}:{}",
        is_system as u8,
        name.trim().to_ascii_lowercase()
    )
}

fn residual_fs_key(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy().replace('/', "\\");
    let bytes = raw.as_bytes();
    let drive_rooted =
        raw.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    let unc = raw.starts_with("\\\\");
    // 非 Windows 单元测试使用真实临时目录（Unix 绝对路径）验证对象身份；
    // Windows 上仍只接受盘符/UNC，不能把 Unix 路径当成可删除的 Windows 项。
    #[cfg(not(target_os = "windows"))]
    let unix_absolute = path.is_absolute();
    #[cfg(target_os = "windows")]
    let unix_absolute = false;
    if (!drive_rooted && !unc && !unix_absolute) || raw.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for component in raw.split('\\').filter(|part| !part.is_empty()) {
        match component {
            "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other.to_string()),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut rendered = parts.join("\\");
    // 测试辅助函数在 macOS 上也处理 Windows 路径，因此不能用 cfg!(windows)
    // 决定是否忽略大小写；Windows 文件系统语义在这里始终不区分大小写。
    rendered.make_ascii_lowercase();
    Some(format!("filesystem:{rendered}"))
}

fn residual_admission_entries(
    residuals: &[UninstallResidual],
) -> std::collections::HashMap<String, ResidualAdmission> {
    let mut next = std::collections::HashMap::new();
    for residual in residuals {
        for item in &residual.registry {
            // 当前清理出口没有 HKLM 提权/系统还原能力。除了扫描侧的
            // deletable=false，这里再以规范化 hive 为权威做纵深防御：
            // 即使上层结果或 IPC 标志被伪造，系统键也不能取得删除授权。
            let normalized =
                crate::scanner::windows_identity::normalize_registry_key_path(&item.key_path);
            let is_hkcu = normalized
                .as_deref()
                .is_some_and(|key| key.starts_with("hkey_current_user\\"));
            if item.deletable && !item.is_system && is_hkcu {
                if let Some(key) = residual_registry_key(&item.key_path) {
                    next.insert(
                        key,
                        ResidualAdmission {
                            registry_fingerprint: item.value_fingerprint.clone(),
                            env_value: String::new(),
                            env_type: None,
                            env_system: item.is_system,
                            path_entries: None,
                        },
                    );
                }
            }
        }
        for item in &residual.env_vars {
            // 与注册表相同：系统环境变量需要 HKLM 写权限和显式提权通道，
            // 当前非提权出口只接受 HKCU 项，不能信任请求中的 is_system。
            if item.deletable && !item.is_system {
                next.insert(
                    residual_env_key(item.is_system, &item.var_name),
                    ResidualAdmission {
                        registry_fingerprint: None,
                        env_value: item.current_value.clone(),
                        env_type: item.value_type.clone(),
                        env_system: item.is_system,
                        path_entries: item
                            .var_name
                            .eq_ignore_ascii_case("Path")
                            .then(|| item.entries_to_remove.clone()),
                    },
                );
            }
        }
        for item in &residual.filesystem {
            if item.deletable {
                if let Some(key) = residual_fs_key(Path::new(&item.path)) {
                    if crate::provenance::register_windows_app_candidate(
                        Path::new(&item.path),
                        WindowsAppCandidateKind::Residual,
                    )
                    .is_ok()
                    {
                        next.insert(
                            key,
                            ResidualAdmission {
                                registry_fingerprint: None,
                                env_value: String::new(),
                                env_type: None,
                                env_system: false,
                                path_entries: None,
                            },
                        );
                    }
                }
            }
        }
    }
    next
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostUninstallPresence {
    Absent,
    Present,
    #[allow(dead_code)] // 非 Windows 复查实现使用；Windows 传输错误走 Err。
    Unknown,
}

fn confirm_uninstall_completed_with<FReg, FUwp>(
    expected: &WindowsAppInfo,
    needs_restart: bool,
    registry_presence: FReg,
    uwp_presence: FUwp,
) -> Result<(), String>
where
    FReg: FnOnce(&str) -> Result<PostUninstallPresence, String>,
    FUwp: FnOnce(&str) -> Result<PostUninstallPresence, String>,
{
    if needs_restart {
        return Err("卸载已返回待重启状态，请重启并重新扫描后再清理残留".into());
    }
    if expected.is_uwp {
        let package = expected.key_name.trim();
        if !valid_uwp_package_full_name(package) {
            return Err("UWP 包身份无效，无法确认卸载完成".into());
        }
        return match uwp_presence(package)? {
            PostUninstallPresence::Absent => Ok(()),
            PostUninstallPresence::Present => {
                Err("卸载器返回后 UWP 包仍安装，请确认卸载器交互结果后重新扫描".into())
            }
            PostUninstallPresence::Unknown => {
                Err("无法确认 UWP 包是否已消失，禁止清理残留；请重新扫描".into())
            }
        };
    }
    if let Some(id) = expected.registry_id.as_deref() {
        let id = crate::scanner::windows_identity::normalize_registry_id(id)
            .ok_or_else(|| "卸载注册表完整 ID 无效，无法复查".to_string())?;
        return match registry_presence(&id.storage_key())? {
            PostUninstallPresence::Absent => Ok(()),
            PostUninstallPresence::Present => {
                Err("卸载器返回后目标注册表项仍存在，不能确认应用已卸载".into())
            }
            PostUninstallPresence::Unknown => {
                Err("无法确认卸载后的注册表身份，禁止清理残留；请重新扫描".into())
            }
        };
    }
    Err("该目录发现项缺少可复查的卸载身份，请重新扫描确认应用已移除".into())
}

/// 卸载器退出码不是完成证明。3010/1641 要等重启；有唯一注册表/Package
/// 身份的项目必须在执行后重新查询并确认目标已消失。目录发现项没有可靠的
/// 卸载后身份查询，因此保守地要求重新扫描，不能仅凭退出 0 删除配置。
fn confirm_uninstall_completed(
    expected: &WindowsAppInfo,
    needs_restart: bool,
) -> Result<(), String> {
    confirm_uninstall_completed_with(
        expected,
        needs_restart,
        registry_key_presence_after_uninstall,
        uwp_package_presence_after_uninstall,
    )
}

#[cfg(target_os = "windows")]
fn registry_key_presence_after_uninstall(
    storage_id: &str,
) -> Result<PostUninstallPresence, String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG,
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_READ, KEY_WOW64_32KEY,
        KEY_WOW64_64KEY,
    };

    let id = crate::scanner::windows_identity::normalize_registry_id(storage_id)
        .ok_or_else(|| "完整注册表 ID 无效".to_string())?;
    let (root, subkey) = if let Some(rest) = id.full_key.strip_prefix("hkey_local_machine\\") {
        (HKEY_LOCAL_MACHINE, rest)
    } else if let Some(rest) = id.full_key.strip_prefix("hkey_current_user\\") {
        (HKEY_CURRENT_USER, rest)
    } else if let Some(rest) = id.full_key.strip_prefix("hkey_users\\") {
        (HKEY_USERS, rest)
    } else if let Some(rest) = id.full_key.strip_prefix("hkey_classes_root\\") {
        (HKEY_CLASSES_ROOT, rest)
    } else if let Some(rest) = id.full_key.strip_prefix("hkey_current_config\\") {
        (HKEY_CURRENT_CONFIG, rest)
    } else {
        return Err("不支持的卸载注册表 hive".into());
    };
    let view = if id.view == "32" {
        KEY_WOW64_32KEY
    } else {
        KEY_WOW64_64KEY
    };
    let mut wide: Vec<u16> = subkey.encode_utf16().collect();
    wide.push(0);
    let mut handle: HKEY = 0;
    // SAFETY: wide 以 NUL 结尾；handle 仅在成功时使用并立即关闭。
    let status = unsafe { RegOpenKeyExW(root, wide.as_ptr(), 0, KEY_READ | view, &mut handle) };
    match status {
        0 => {
            unsafe { RegCloseKey(handle) };
            Ok(PostUninstallPresence::Present)
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(PostUninstallPresence::Absent),
        other => Err(format!("RegOpenKeyExW 复查失败，Win32 错误 {other}")),
    }
}

#[cfg(not(target_os = "windows"))]
fn registry_key_presence_after_uninstall(
    _storage_id: &str,
) -> Result<PostUninstallPresence, String> {
    // 非 Windows 开发机不能把 reg/枚举空结果当成真实 Windows 键消失。
    Ok(PostUninstallPresence::Unknown)
}

fn uwp_presence_query(package: &str) -> Result<String, String> {
    if !valid_uwp_package_full_name(package) {
        return Err("UWP PackageFullName 格式无效，拒绝构造复查命令".into());
    }
    // 不用 `-Command ... $args[0] <path>`：powershell.exe 不会按预期填充
    // $args。包名已经过严格白名单，可安全嵌入单引号命令。
    // Get-AppxPackage 的参数名是 -Package（不是 -PackageFullName）。
    Ok(format!(
        "Get-AppxPackage -Package '{package}' | Select-Object -ExpandProperty PackageFullName"
    ))
}

fn uwp_package_presence_after_uninstall(package: &str) -> Result<PostUninstallPresence, String> {
    let command = uwp_presence_query(package)?;
    let outcome = crate::exec::command_with_timeout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", &command],
        QUERY_TIMEOUT,
    );
    if outcome.timed_out || outcome.status != Some(0) {
        return Err("UWP 包复查命令失败或超时".into());
    }
    let stdout = outcome.stdout_text();
    let found = stdout
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case(package));
    if found {
        Ok(PostUninstallPresence::Present)
    } else if stdout.trim().is_empty() {
        // PowerShell 成功且输出为空才表示当前用户查不到该包。其他用户/
        // provisioned 状态不在此断言范围内，残留清理仍需重新扫描确认。
        Ok(PostUninstallPresence::Absent)
    } else {
        Err("UWP 包复查输出无法与完整 PackageFullName 对应".into())
    }
}

fn disable_residual_cleanup_after_failed_uninstall(
    token: ResidualRoundToken,
    residual: &mut UninstallResidual,
    uninstall_message: &str,
) {
    revoke_residual_admissions(token, residual);
    let reason = format!(
        "卸载未确认完成（{uninstall_message}）；请先完成卸载并重新扫描，不要在软件可能仍安装或等待重启时删除配置"
    );
    for item in &mut residual.registry {
        item.deletable = false;
        item.reason = reason.clone();
    }
    for item in &mut residual.env_vars {
        item.deletable = false;
        item.reason = reason.clone();
    }
    for item in &mut residual.filesystem {
        item.deletable = false;
        item.reason = reason.clone();
    }
}

fn revoke_residual_admissions(token: ResidualRoundToken, residual: &UninstallResidual) {
    // 撤销必须覆盖本次显示的所有键，包括旧扫描时可删、本次被改为不可删的项；
    // 直接从原始对象计算，不调用会重新登记 FS provenance 的 admission entries。
    let mut all_keys = Vec::new();
    all_keys.extend(residual.registry.iter().filter_map(|item| {
        Some(format!(
            "registry:{}",
            crate::scanner::windows_identity::normalize_registry_key_path(&item.key_path)?
        ))
    }));
    all_keys.extend(
        residual
            .env_vars
            .iter()
            .map(|item| residual_env_key(item.is_system, &item.var_name)),
    );
    all_keys.extend(
        residual
            .filesystem
            .iter()
            .filter_map(|item| residual_fs_key(Path::new(&item.path))),
    );
    let mut state = residual_admissions()
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if state.generation != token.0 {
        // A 轮结束得再晚，也不能撤销 B 轮的新授权。
        return;
    }
    for key in all_keys {
        state.entries.remove(&key);
    }
    // 持续持有 residual 写锁直到撤销完成：B 轮不能在检查后、撤销前插入新登记。
    // 锁顺序与删除路径一致（residual → provenance），不要在此前 drop(state)。
    crate::provenance::revoke_candidates_for_paths(
        residual.filesystem.iter().map(|item| Path::new(&item.path)),
    );
}

/// 开启新一轮完整盘点或卸载：递增 generation 并清空旧表。
///
/// 写锁与删除生命周期共享同一把 RwLock：删除持有读守卫期间，新轮次会等待；
/// 一旦本函数取得写锁，所有旧删除都已结束，旧 token 也不能再写回授权。
fn begin_residual_admission_round() -> ResidualRoundToken {
    let mut state = residual_admissions()
        .write()
        .unwrap_or_else(|error| error.into_inner());
    state.generation = state
        .generation
        .checked_add(1)
        .expect("residual admission generation exhausted");
    state.entries.clear();
    ResidualRoundToken(state.generation)
}

#[cfg(feature = "e2e-fixtures")]
fn e2e_registry_fixture_within_prefix(
    residuals: &UninstallResidual,
    expected_hkcu_prefix: &str,
) -> Result<String, String> {
    let expected =
        crate::scanner::windows_identity::normalize_registry_key_path(expected_hkcu_prefix)
            .ok_or_else(|| "invalid E2E fixture prefix".to_string())?;
    if !expected.starts_with(r"hkey_current_user\software\macleane2e_")
        && !expected.starts_with(r"hkey_current_user\software\wow6432node\macleane2e_")
    {
        return Err("E2E admission only accepts its unique HKCU/WOW6432Node test subtree".into());
    }
    if residuals.registry.is_empty()
        || residuals.registry.iter().any(|item| {
            !crate::scanner::windows_identity::normalize_registry_key_path(&item.key_path)
                .is_some_and(|key| key == expected || key.starts_with(&(expected.clone() + "\\")))
        })
    {
        return Err("E2E fixture contains a key outside the isolated test subtree".into());
    }
    Ok(expected)
}

/// 仅用于隔离 E2E：开始一个新轮次并登记调用方刚刚查询到的唯一测试键。
/// 调用方必须先证明该键位于本次进程创建的 HKCU 临时子树；此函数不接受
/// 删除请求阶段的调用，也不绕过指纹、备份或删除前复查。
#[cfg(feature = "e2e-fixtures")]
#[doc(hidden)]
pub fn e2e_begin_registry_fixture_round(
    residuals: &UninstallResidual,
    expected_hkcu_prefix: &str,
) -> Result<(), String> {
    e2e_registry_fixture_within_prefix(residuals, expected_hkcu_prefix)?;
    if !cfg!(target_os = "windows") {
        return Err("registry fixture round requires Windows".into());
    }
    let token = begin_residual_admission_round();
    remember_residual_admissions(token, residuals);
    if residual_admission_entries(std::slice::from_ref(residuals)).is_empty() {
        return Err("E2E fixture residual was not admissible".into());
    }
    Ok(())
}

fn remember_residual_admissions(token: ResidualRoundToken, residual: &UninstallResidual) {
    let mut state = residual_admissions()
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if state.generation != token.0 {
        // A/B 轮次逆序完成时，A 的结果只能丢弃，也不产生新的 provenance 登记。
        return;
    }
    let next = residual_admission_entries(std::slice::from_ref(residual));
    // 只保留本轮、当前 residual 中可确认的项，不使用跨轮 extend。
    state.entries = next;
}

fn registry_admission_for_deletion(
    key_path: &str,
    fingerprint: Option<&str>,
) -> Result<ResidualAdmissionReadGuard, String> {
    let key =
        residual_registry_key(key_path).ok_or_else(|| "注册表键格式无效，拒绝删除".to_string())?;
    let state = read_residual_admissions()?;
    match state.entries.get(&key) {
        Some(expected) if expected.registry_fingerprint.as_deref() == fingerprint => Ok(state),
        Some(_) => Err("残留指纹与本次扫描不一致，请重新扫描".into()),
        None => Err("该注册表键不在本次可确认的残留扫描清单中，拒绝删除".into()),
    }
}

#[cfg(test)]
fn admit_registry_residual(key_path: &str, fingerprint: Option<&str>) -> Result<(), String> {
    let _guard = registry_admission_for_deletion(key_path, fingerprint)?;
    Ok(())
}

fn validate_path_selection(allowed: &[String], requested: &[String]) -> Result<(), String> {
    fn counts(
        entries: &[String],
        reject_empty: bool,
    ) -> Result<std::collections::BTreeMap<String, usize>, String> {
        let mut result = std::collections::BTreeMap::<String, usize>::new();
        for entry in entries {
            let key = entry.trim().to_ascii_lowercase();
            if key.is_empty() {
                if reject_empty {
                    return Err("Path 删除清单含空条目，已拒绝修改".into());
                }
                continue;
            }
            *result.entry(key).or_default() += 1;
        }
        Ok(result)
    }
    let allowed = counts(allowed, false)?;
    let requested = counts(requested, true)?;
    for (entry, wanted) in requested {
        if wanted > *allowed.get(&entry).unwrap_or(&0) {
            return Err(format!(
                "Path 条目不属于本次扫描确认的应用残留（或重复次数超出快照）：{entry}"
            ));
        }
    }
    Ok(())
}

fn env_admission_for_deletion(item: &EnvVarResidual) -> Result<ResidualAdmissionReadGuard, String> {
    let key = residual_env_key(item.is_system, &item.var_name);
    let state = read_residual_admissions()?;
    let Some(expected) = state.entries.get(&key) else {
        return Err("该环境变量不在本次可确认的残留扫描清单中，拒绝删除".into());
    };
    if expected.env_system != item.is_system
        || expected.env_value != item.current_value
        || expected.env_type != item.value_type
    {
        return Err("环境变量扫描快照与请求不一致，请重新扫描".into());
    }
    if let Some(allowed) = expected.path_entries.as_deref() {
        validate_path_selection(allowed, &item.entries_to_remove)?;
    }
    Ok(state)
}

#[cfg(test)]
fn admit_env_residual(item: &EnvVarResidual) -> Result<(), String> {
    let _guard = env_admission_for_deletion(item)?;
    Ok(())
}

fn fs_admission_for_deletion(path: &str) -> Result<ResidualAdmissionReadGuard, String> {
    let key = residual_fs_key(Path::new(path))
        .ok_or_else(|| "文件残留路径无法规范化，拒绝删除".to_string())?;
    // 读守卫一直返回到实际删除结束；provenance 检查也在该守卫内完成。
    let state = read_residual_admissions()?;
    if !state.entries.contains_key(&key) {
        return Err("该目录不在本次可确认的残留扫描清单中，拒绝删除".into());
    }
    match crate::provenance::check_scan_candidate(
        Path::new(path),
        Some(crate::provenance::ScanOperation::AppResidual),
    ) {
        crate::provenance::CandidateAdmission::Allowed => Ok(state),
        crate::provenance::CandidateAdmission::IdentityChanged => {
            Err("残留目录在扫描后被替换或成为链接，请重新扫描".into())
        }
        _ => Err("残留目录的扫描对象身份无法确认，请重新扫描".into()),
    }
}

#[cfg(test)]
fn admit_fs_residual(path: &str) -> Result<(), String> {
    let _guard = fs_admission_for_deletion(path)?;
    Ok(())
}

/// 扫描清单与执行请求之间保存原始快照。键必须是完整 hive/view/key 或
/// UWP PackageFullName；不能只按 DisplayName/裸 key_name 保存。
fn remember_uninstall_snapshots(apps: &[WindowsAppInfo]) {
    let mut snapshots = uninstall_snapshots()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    for app in apps {
        let key = if let Some(id) = app.registry_id.as_deref() {
            format!(
                "uninstall:{}",
                crate::scanner::windows_identity::normalize_registry_id(id)
                    .map(|id| id.storage_key())
                    .unwrap_or_else(|| id.to_string())
            )
        } else if app.is_uwp {
            format!("uwp:{}", app.key_name)
        } else if app.key_name.starts_with("dir:") {
            // 与 windows_inventory / uninstall_path_matches_app 使用同一
            // 完整目录 ID；不能在快照表里另用一套 install_location 键。
            app.key_name.clone()
        } else {
            continue;
        };
        snapshots.insert(key, app.clone());
    }
}

/// 取出扫描时快照。执行前仍需重新枚举并比较，不能把缓存快照当成当前状态。
pub fn stored_uninstall_snapshot(path: &str) -> Option<WindowsAppInfo> {
    let snapshots = uninstall_snapshots()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(app) = snapshots.get(path) {
        return Some(app.clone());
    }
    if let Some(id) = path.strip_prefix("uninstall:") {
        let normalized = crate::scanner::windows_identity::normalize_registry_id(id)?;
        return snapshots
            .get(&format!("uninstall:{}", normalized.storage_key()))
            .cloned();
    }
    if path.starts_with("dir:") {
        return snapshots.get(path).cloned();
    }
    None
}

/// E2E-only view of the production Win32 registry enumerator. Lifecycle
/// tests create only HKCU Uninstall entries; excluding UWP and Program Files
/// avoids unrelated host scanning timeouts being mistaken for identity loss.
#[cfg(all(target_os = "windows", feature = "app-lifecycle-e2e"))]
pub fn scan_registry_uninstall_for_lifecycle_e2e() -> Vec<WindowsAppInfo> {
    scan_registry_uninstall()
}

pub fn get_installed_apps() -> Vec<WindowsAppInfo> {
    crate::logger::info("应用列表并行扫描开始（注册表 + UWP + Program Files）");

    let (mut apps, uwp_apps, dir_apps) = std::thread::scope(|s| {
        let h_reg = s.spawn(scan_registry_uninstall);
        let h_uwp = s.spawn(scan_uwp_apps);
        let h_dir = s.spawn(scan_program_files_dirs);
        (
            h_reg.join().unwrap_or_default(),
            h_uwp.join().unwrap_or_default(),
            h_dir.join().unwrap_or_default(),
        )
    });

    apps.extend(uwp_apps);

    // 合并 Program Files 直接扫描结果（去重）
    for app in dir_apps {
        let already_exists = apps.iter().any(|a| {
            a.name.eq_ignore_ascii_case(&app.name)
                || a.install_location.as_deref() == app.install_location.as_deref()
        });
        if !already_exists {
            apps.push(app);
        }
    }

    // 只合并完全相同的来源身份。不同 hive/view 的同名键、同产品多版本和
    // 不同安装目录是不同卸载目标，不能按 DisplayName 去重丢掉。
    apps.sort_by(|a, b| {
        a.registry_id
            .as_deref()
            .unwrap_or("")
            .cmp(b.registry_id.as_deref().unwrap_or(""))
            .then_with(|| {
                a.key_name
                    .to_ascii_lowercase()
                    .cmp(&b.key_name.to_ascii_lowercase())
            })
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.install_location.cmp(&b.install_location))
    });
    apps.dedup_by(|a, b| {
        if let (Some(left), Some(right)) = (&a.registry_id, &b.registry_id) {
            return left.eq_ignore_ascii_case(right);
        }
        a.is_uwp == b.is_uwp
            && a.key_name.eq_ignore_ascii_case(&b.key_name)
            && a.install_location == b.install_location
    });

    remember_uninstall_snapshots(&apps);
    crate::logger::info(&format!("应用列表扫描完成: {} 个应用", apps.len()));
    apps
}

/// 精确卸载身份查询不能排在可跳过的全 hive 残留扫描后面共享 IO 池名额。
/// 每次用户主动卸载最多启动一个单键 reg.exe；超时后拒绝执行，不把故障当缺失。
fn query_exact_uninstall_key(key_path: &str) -> Result<Option<String>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let owned_key = key_path.to_string();
    std::thread::spawn(move || {
        let output = std::process::Command::new("reg")
            .args(["query", &owned_key])
            .output();
        let _ = tx.send(output);
    });
    let output = match rx.recv_timeout(QUERY_TIMEOUT) {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(format!("无法启动精确卸载键查询: {error}")),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            return Err("精确卸载键查询超时；已拒绝把查询故障当作目标不存在".to_string());
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err("精确卸载键查询异常终止".to_string());
        }
    };
    if output.status.success() {
        return Ok(Some(decode_console_output(&output.stdout)));
    }
    let detail = format!(
        "{}\n{}",
        decode_console_output(&output.stdout),
        decode_console_output(&output.stderr)
    )
    .to_lowercase();
    const MISSING_MARKERS: &[&str] = &[
        "unable to find the specified registry key",
        "could not find the specified registry key",
        "error: the system was unable to find",
        "0x80070002",
        "0x80070003",
        "找不到指定的注册表项",
        "找不到指定的注册表键",
        "系统找不到指定的注册表项",
        "系统找不到指定的注册表键",
        "无法找到指定的注册表项",
    ];
    if MISSING_MARKERS.iter().any(|marker| detail.contains(marker)) {
        return Ok(None);
    }
    Err(format!(
        "精确卸载键查询失败（非“不存在”）: {}",
        detail.trim()
    ))
}

/// 完整 Win32 ID 只重查该产品键，避免为了一个已知身份反复枚举 UWP、
/// Program Files 和全部 Uninstall 根。查询范围由规范化 ID 严格限制。
fn find_win32_app_by_exact_id(
    candidate: &str,
    id: &super::windows_identity::RegistryIdentity,
) -> Result<Option<WindowsAppInfo>, String> {
    if !is_supported_uninstall_registry_identity(id) {
        return Err("卸载注册表 ID 不在受支持的 Uninstall 根或视图内，已拒绝精确查询".to_string());
    }
    let Some(stdout) = query_exact_uninstall_key(&id.full_key)? else {
        return Ok(None);
    };
    let tree = crate::reg_tree::parse_reg_query_subtree(&stdout);
    let Some(key) = tree.iter().find(|key| {
        normalize_registry_key_path(&key.path).as_deref() == Some(id.full_key.as_str())
    }) else {
        return Err("精确卸载键查询成功但未返回目标键；拒绝按不存在处理".to_string());
    };
    let key_name = key.path.rsplit('\\').next().unwrap_or("").to_string();
    let Some(mut app) = app_info_from_reg_key(key, &key_name) else {
        return Ok(None);
    };
    app.registry_id = Some(candidate.to_string());
    Ok(Some(app))
}

/// 通过注册表键名查找应用信息
///
/// 完整 ID 走单键精确重查；旧的裸键名没有足够身份信息，仍需全量枚举并
/// 要求全局唯一。UWP 不经过此 Win32 注册表路径。
pub fn find_app_by_key(key_name: &str) -> Result<Option<WindowsAppInfo>, String> {
    let candidate = key_name
        .trim()
        .strip_prefix("uninstall:")
        .unwrap_or(key_name)
        .trim();
    if candidate.contains('|') {
        let id = normalize_registry_id(candidate)
            .ok_or_else(|| "无效或不一致的 Windows 卸载注册表 ID".to_string())?;
        return find_win32_app_by_exact_id(candidate, &id);
    }
    let apps = get_installed_apps();
    select_app_by_key(&apps, key_name)
}

fn resolve_uwp_for_execution(expected: &WindowsAppInfo) -> Result<WindowsAppInfo, String> {
    let package = expected.key_name.trim();
    if !valid_uwp_package_full_name(package) {
        return Err("UWP PackageFullName 格式无效，已阻止执行".to_string());
    }
    let current = select_uwp_by_package(&scan_uwp_apps(), package)?;
    if expected.name.trim().is_empty() || expected.name != current.name {
        return Err("UWP 应用名称为空或在扫描后发生变化，已阻止执行；请重新扫描".to_string());
    }
    if expected.display_version != current.display_version {
        return Err("UWP 应用版本在扫描后发生变化，已阻止执行；请重新扫描".to_string());
    }
    if expected.install_location != current.install_location {
        return Err("UWP 包安装位置在扫描后发生变化，已阻止执行；请重新扫描".to_string());
    }
    Ok(current)
}

/// 卸载执行前按扫描快照重新查询；任何身份/命令变化都阻止执行。
pub fn resolve_uninstall_for_execution(
    expected: &WindowsAppInfo,
) -> Result<WindowsAppInfo, String> {
    if expected.is_uwp {
        return resolve_uwp_for_execution(expected);
    }
    if expected.registry_id.is_none() {
        // 目录发现项没有可重查的注册表命令；必须通过安装目录归属校验。
        validate_directory_uninstall_target(expected)?;
        return Ok(expected.clone());
    }
    let id = expected
        .registry_id
        .as_deref()
        .ok_or_else(|| "缺少完整卸载注册表 ID".to_string())?;
    let current = find_app_by_key(&format!("uninstall:{id}"))?
        .ok_or_else(|| "目标卸载注册表项已不存在，请重新扫描".to_string())?;
    assert_uninstall_snapshot_unchanged(expected, &current)?;
    Ok(current)
}

// =========================================================================
//  已安装应用名称收集
// =========================================================================

/// 收集所有已安装应用的名称变体集合
///
/// 基于 `get_installed_apps()` 返回的应用列表，生成小写、去空格/连字符/下划线
/// 以及去除常见后缀的变体，用于和 AppData 目录名做模糊匹配。
fn get_installed_app_names() -> HashSet<String> {
    let mut names = HashSet::new();

    for app in get_installed_apps() {
        let lower = app.name.to_lowercase();
        if lower.is_empty() {
            continue;
        }

        // 原始小写名
        names.insert(lower.clone());

        // 去除空格/连字符/下划线后的紧凑名
        let compact = lower.replace([' ', '-', '_'], "");
        if !compact.is_empty() && compact != lower {
            names.insert(compact);
        }

        // 去除常见后缀后的名称
        for suffix in [
            " for windows",
            " desktop",
            " (64-bit)",
            " (32-bit)",
            " beta",
        ] {
            if let Some(stripped) = lower.strip_suffix(suffix) {
                names.insert(stripped.to_string());
                let compact_stripped = stripped.replace([' ', '-', '_'], "");
                if !compact_stripped.is_empty() && compact_stripped != stripped {
                    names.insert(compact_stripped);
                }
            }
        }
    }

    names
}

/// 判断 AppData 下的目录是否对应某个已安装应用
///
/// 支持模糊匹配：
/// - 目录名与已安装应用名（小写）完全一致
/// - 目录名包含已安装应用名，或应用名包含目录名
/// - 去除空格/连字符/下划线后的紧凑名互相包含
fn is_windows_app_installed(dir_name: &str, installed_names: &HashSet<String>) -> bool {
    let dir_lower = dir_name.to_lowercase();
    if installed_names.contains(&dir_lower) {
        return true;
    }

    let dir_compact = dir_lower.replace([' ', '-', '_'], "");
    if installed_names.contains(&dir_compact) {
        return true;
    }

    for name in installed_names {
        if name.len() < 3 {
            continue;
        }

        // 原始小写名的互相包含
        if dir_lower.contains(name) || name.contains(&dir_lower) {
            return true;
        }

        // 紧凑名的互相包含
        let name_compact = name.replace([' ', '-', '_'], "");
        if name_compact.len() >= 3
            && (dir_compact.contains(&name_compact) || name_compact.contains(&dir_compact))
        {
            return true;
        }
    }

    false
}

// =========================================================================
//  Windows App 残留扫描
// =========================================================================

/// 扫描 %LOCALAPPDATA% 和 %APPDATA% 下已卸载应用的残留目录
///
/// 对每个一级目录：
/// - 跳过 `is_windows_system_name` 匹配的系统目录
/// - 跳过与已安装应用名匹配的目录
/// - 剩余目录作为独立的 `App残留` 项加入扫描结果
///
/// 对 `Programs` 目录特殊处理：遍历其子目录，逐个判断是否对应已安装应用。
fn scan_windows_app_leftovers(items: &mut Vec<ScanItem>) {
    let home = home_dir();
    let local_appdata = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Local"));
    let appdata = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Roaming"));

    let installed_names = get_installed_app_names();

    for base in [&local_appdata, &appdata] {
        if !base.is_dir() {
            continue;
        }

        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            let dir_name = entry.file_name().to_string_lossy().to_string();

            // 跳过系统级目录
            if is_windows_system_name(&dir_name) {
                continue;
            }

            // 对 Programs 目录做特殊处理：扫描子目录
            if dir_name.eq_ignore_ascii_case("Programs") {
                scan_programs_subdirs(&path, &installed_names, items);
                continue;
            }

            // 跳过已安装应用对应的目录
            if is_windows_app_installed(&dir_name, &installed_names) {
                continue;
            }

            let size = dir_size(&path);
            if size == 0 {
                continue;
            }

            items.push(ScanItem {
                batch_mtimes: vec![],
                path: path.to_string_lossy().to_string(),
                size_bytes: size,
                category: "App残留".to_string(),
                selected: false,
                deletable: true,
                undeletable_reason: String::new(),
                batch_paths: Vec::new(),
                recommend: Recommend::Caution,
                description: format!("{} 可能为已卸载应用的残留目录，删除前请确认", dir_name),
                ..Default::default()
            });
        }
    }
}

/// 扫描 Programs 目录下的子目录
///
/// 每个子目录单独判断是否对应已安装应用；未匹配到的作为 App残留 项。
fn scan_programs_subdirs(
    programs_dir: &Path,
    installed_names: &HashSet<String>,
    items: &mut Vec<ScanItem>,
) {
    let Ok(entries) = std::fs::read_dir(programs_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let dir_name = entry.file_name().to_string_lossy().to_string();

        if is_windows_system_name(&dir_name) {
            continue;
        }

        if is_windows_app_installed(&dir_name, installed_names) {
            continue;
        }

        let size = dir_size(&path);
        if size == 0 {
            continue;
        }

        items.push(ScanItem {
            batch_mtimes: vec![],
            path: path.to_string_lossy().to_string(),
            size_bytes: size,
            category: "App残留".to_string(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            batch_paths: Vec::new(),
            recommend: Recommend::Caution,
            description: format!(
                "{} 可能为已卸载应用的残留目录（位于 Programs），删除前请确认",
                dir_name
            ),
            ..Default::default()
        });
    }
}

// =========================================================================
//  App 缓存扫描器
// =========================================================================

/// Windows App 缓存扫描器
///
/// 扫描 %LOCALAPPDATA% 和 %APPDATA% 下的应用 Cache 目录
pub struct WindowsAppCacheScanner;

impl WindowsAppCacheScanner {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WindowsAppCacheScanner {
    fn default() -> Self {
        Self::new()
    }
}

/// 缓存目录名模式（%LOCALAPPDATA% / %APPDATA% 下）
const CACHE_DIR_NAMES: &[&str] = &[
    "Cache",
    "cache",
    "Caches",
    "caches",
    "GPUCache",
    "Code Cache",
    "Service Worker",
];

/// Program Files 下的日志/缓存目录名模式
const PF_CACHE_NAMES: &[&str] = &["logs", "log", "temp", "tmp", "Cache", "cache"];

/// 扫描用户 AppData 目录下的缓存（%LOCALAPPDATA% 或 %APPDATA%）
///
/// 遍历 base 下的每个应用目录，查找名为 Cache/GPUCache/Code Cache 等的子目录。
fn scan_user_appdata_cache(base: &Path) -> Vec<ScanItem> {
    let mut items = Vec::new();
    if !base.is_dir() {
        return items;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return items,
    };

    for entry in entries.flatten() {
        let app_dir = entry.path();
        if !app_dir.is_dir() {
            continue;
        }
        let app_name = entry.file_name().to_string_lossy().to_string();

        // W-22：缓存扫描器原本对 Microsoft / Packages 一视同仁地进去算体积，
        // 于是「Edge 的缓存」和「UWP 沙盒数据」被打成同一类可清理缓存，
        // 与同文件 Program Files 扫描器的口径正好相反。统一到同一判据。
        if should_skip_appdata_dir(&app_name) {
            continue;
        }

        if let Ok(sub_entries) = std::fs::read_dir(&app_dir) {
            for sub in sub_entries.flatten() {
                let sub_name = sub.file_name().to_string_lossy().to_string();
                if CACHE_DIR_NAMES
                    .iter()
                    .any(|&cn| sub_name.eq_ignore_ascii_case(cn))
                {
                    let cache_path = sub.path();
                    let size = dir_size(&cache_path);
                    if size > 0 {
                        items.push(ScanItem {
                            batch_mtimes: vec![],
                            path: cache_path.to_string_lossy().to_string(),
                            size_bytes: size,
                            category: format!("{} 缓存", app_name),
                            selected: false,
                            deletable: true,
                            undeletable_reason: String::new(),
                            batch_paths: Vec::new(),
                            recommend: Recommend::CacheOnly,
                            description: format!(
                                "{} 应用的缓存文件，删除后不影响使用，应用会自动重建",
                                app_name
                            ),
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }
    items
}

fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return true; // 无法确认身份时按不可跟随处理，宁可漏扫。
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn push_browser_cache_item(items: &mut Vec<ScanItem>, path: &Path, browser: &str) {
    if is_reparse_or_symlink(path) || !path.is_dir() {
        return;
    }
    // 只统计缓存根内部；dir_size 不跟随符号链接，入口再拒绝整个 reparse 根。
    let report = super::dir_size_report(path);
    if report.bytes == 0 {
        return;
    }
    items.push(ScanItem {
        batch_mtimes: vec![],
        path: path.to_string_lossy().into_owned(),
        size_bytes: report.bytes,
        category: format!("{} 浏览器缓存", browser),
        selected: false,
        deletable: true,
        undeletable_reason: if report.incomplete {
            "部分缓存文件正在使用或无法读取；仅已统计成员可清理".to_string()
        } else {
            String::new()
        },
        batch_paths: vec![],
        recommend: Recommend::CacheOnly,
        description: "仅浏览器 Cache/Code Cache/GPU/Shader 缓存；不包含 Cookie、密码、历史、书签、扩展或站点存储。运行中被占用的文件会保留".to_string(),
        ..Default::default()
    });
}

fn scan_chromium_profile(profile: &Path, browser: &str, items: &mut Vec<ScanItem>) {
    for relative in [
        &["Cache", "Cache_Data"][..],
        &["Code Cache", "js"][..],
        &["Code Cache", "wasm"][..],
        &["GPUCache"][..],
        &["DawnCache"][..],
        &["ShaderCache"][..],
    ] {
        let mut path = profile.to_path_buf();
        for component in relative {
            path.push(component);
        }
        push_browser_cache_item(items, &path, browser);
    }
}

fn scan_chromium_user_data(user_data: &Path, browser: &str, items: &mut Vec<ScanItem>) {
    if is_reparse_or_symlink(user_data) || !user_data.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(user_data) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        let profile = entry.path();
        let is_profile = lower == "default"
            || lower.starts_with("profile ")
            || lower == "guest profile"
            || lower == "system profile";
        if is_profile && !is_reparse_or_symlink(&profile) {
            scan_chromium_profile(&profile, browser, items);
        }
    }
}

/// 浏览器缓存的路径来源独立于通用 AppData 一层扫描：Edge 位于被通用扫描
/// 保守跳过的 Microsoft 下，Firefox 则位于 Mozilla\Firefox\Profiles 深层。
/// 这里不放开整个 Microsoft/Mozilla，只进入下面明确列出的缓存叶子。
fn scan_browser_caches(local_appdata: &Path, roaming_appdata: &Path) -> Vec<ScanItem> {
    let mut items = Vec::new();
    let chromium_roots = [
        (
            local_appdata
                .join("Google")
                .join("Chrome")
                .join("User Data"),
            "Chrome",
        ),
        (
            local_appdata
                .join("Microsoft")
                .join("Edge")
                .join("User Data"),
            "Edge",
        ),
        (
            local_appdata
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("User Data"),
            "Brave",
        ),
    ];
    for (root, browser) in chromium_roots {
        scan_chromium_user_data(&root, browser, &mut items);
    }

    // Firefox 磁盘缓存位于 LOCALAPPDATA，而不是存放 places.sqlite/logins.json
    // 的 Roaming profile。只枚举 Profiles\<profile>\cache2。
    let firefox_profiles = local_appdata
        .join("Mozilla")
        .join("Firefox")
        .join("Profiles");
    if !is_reparse_or_symlink(&firefox_profiles) && firefox_profiles.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&firefox_profiles) {
            for entry in entries.flatten() {
                let profile = entry.path();
                if is_reparse_or_symlink(&profile) {
                    continue;
                }
                push_browser_cache_item(&mut items, &profile.join("cache2"), "Firefox");
            }
        }
    }

    // 某些便携/重定向配置会把 Firefox local directory 放到 Roaming；仅当
    // Roaming profile 下确实存在 cache2 时才收，绝不收整个 profile。
    let roaming_firefox = roaming_appdata
        .join("Mozilla")
        .join("Firefox")
        .join("Profiles");
    if roaming_firefox != firefox_profiles
        && !is_reparse_or_symlink(&roaming_firefox)
        && roaming_firefox.is_dir()
    {
        if let Ok(entries) = std::fs::read_dir(&roaming_firefox) {
            for entry in entries.flatten() {
                let profile = entry.path();
                if !is_reparse_or_symlink(&profile) {
                    push_browser_cache_item(&mut items, &profile.join("cache2"), "Firefox");
                }
            }
        }
    }
    items
}

/// 扫描 Program Files 目录下的日志/缓存子目录
///
/// 跳过 Windows/Microsoft 系统目录，只显示 >1MB 的目录。
/// Program Files 下的目录需要管理员权限删除，标记为不可删除。
fn scan_program_files_cache_dir(base: &Path) -> Vec<ScanItem> {
    let mut items = Vec::new();
    if !base.is_dir() {
        return items;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return items,
    };

    for app_entry in entries.flatten() {
        let app_dir = app_entry.path();
        if !app_dir.is_dir() {
            continue;
        }
        let app_name = app_entry.file_name().to_string_lossy().to_string();

        // 跳过系统目录
        let dir_lower = app_name.to_lowercase();
        if dir_lower.starts_with("windows") || dir_lower.starts_with("microsoft") {
            continue;
        }

        if let Ok(sub_entries) = std::fs::read_dir(&app_dir) {
            for sub in sub_entries.flatten() {
                let sub_name = sub.file_name().to_string_lossy().to_string();
                if PF_CACHE_NAMES
                    .iter()
                    .any(|&cn| sub_name.eq_ignore_ascii_case(cn))
                {
                    let cache_path = sub.path();
                    let size = dir_size(&cache_path);
                    if size > 1024 * 1024 {
                        // 只显示 >1MB 的目录
                        items.push(ScanItem {
                            batch_mtimes: vec![],
                            path: cache_path.to_string_lossy().to_string(),
                            size_bytes: size,
                            category: format!("{} 缓存", app_name),
                            selected: false,
                            deletable: false, // Program Files 需要管理员权限
                            undeletable_reason: "需要管理员权限删除".to_string(),
                            batch_paths: Vec::new(),
                            recommend: Recommend::CacheOnly,
                            description: format!(
                                "{} 应用的日志/缓存目录（位于 Program Files，需管理员权限）",
                                app_name
                            ),
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }
    items
}

/// 收集需要扫描的 Program Files 目录列表（尊重磁盘扫描配置）
fn collect_program_files_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from(r"C:\Program Files"),
        PathBuf::from(r"C:\Program Files (x86)"),
    ];
    if should_scan_all_disks() {
        // D-12 · 与 scan_program_files_dirs 同口径，按实际存在盘符枚举
        for drive in list_available_disks() {
            if drive == 'C' {
                continue;
            }
            let pf = PathBuf::from(format!("{}:\\Program Files", drive));
            let pf_x86 = PathBuf::from(format!("{}:\\Program Files (x86)", drive));
            if pf.is_dir() {
                dirs.push(pf);
            }
            if pf_x86.is_dir() {
                dirs.push(pf_x86);
            }
        }
    }
    dirs
}

/// 把扫描器实际产出的缓存/残留成员登记到 core 的短期候选表。
/// 只有 deletable 的文件系统路径会被登记；卸载命令、UWP、注册表和环境
/// 变量伪路径不属于这里。任何成员无法取得稳定身份时，从批量集中移除；
/// 主路径失效则整项不可删，避免 UI 仍显示一个可删除的旧对象。
fn admit_windows_filesystem_items(items: &mut [ScanItem]) {
    for item in items {
        if !item.deletable {
            continue;
        }
        let kind = if item.category.contains("残留") {
            WindowsAppCandidateKind::Residual
        } else if item.category.contains("缓存") {
            WindowsAppCandidateKind::Cache
        } else {
            continue;
        };
        let mut admitted = Vec::new();
        for path in &item.batch_paths {
            if register_windows_app_candidate(Path::new(path), kind).is_ok() {
                admitted.push(path.clone());
            }
        }
        if item.batch_paths.is_empty() {
            if register_windows_app_candidate(Path::new(&item.path), kind).is_err() {
                item.deletable = false;
                item.undeletable_reason =
                    "扫描后路径已变化或无法确认对象身份，请重新扫描".to_string();
            }
            continue;
        }
        if register_windows_app_candidate(Path::new(&item.path), kind).is_ok() {
            if !admitted.iter().any(|p| p == &item.path) {
                admitted.insert(0, item.path.clone());
            }
        } else if let Some(first) = admitted.first() {
            item.path = first.clone();
        } else {
            item.deletable = false;
            item.undeletable_reason = "批量成员已变化或无法确认稳定身份，请重新扫描".to_string();
        }
        if admitted.is_empty() {
            item.deletable = false;
        } else {
            item.batch_paths = admitted;
        }
    }
}

impl Scanner for WindowsAppCacheScanner {
    fn scan(&self) -> ScanResult {
        let start = std::time::Instant::now();
        // C-17 · home 解析失败时不能退化成相对路径误扫，统一守卫。
        if !has_home() {
            crate::logger::warn("home 目录解析失败，App缓存扫描返回空结果");
            return finalize_scan_result(Vec::new(), start.elapsed().as_millis() as u64);
        }
        let home = home_dir();

        let local_appdata = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData/Local"));
        let appdata = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData/Roaming"));

        let pf_dirs = collect_program_files_dirs();

        crate::logger::info(&format!(
            "App缓存并行扫描开始: AppData 目录 2 个, Program Files 目录 {} 个 (磁盘配置: {})",
            pf_dirs.len(),
            if should_scan_all_disks() {
                "全部磁盘"
            } else {
                "仅 C 盘"
            }
        ));

        // 并行扫描：%LOCALAPPDATA%、%APPDATA%、Program Files 各一个线程
        // 使用 std::thread::scope 确保线程安全，无需 Arc/Mutex
        let (local_items, roaming_items, pf_items, browser_items) = std::thread::scope(|s| {
            let h_local = s.spawn(|| scan_user_appdata_cache(&local_appdata));
            let h_roaming = s.spawn(|| scan_user_appdata_cache(&appdata));
            let browser_local = local_appdata.clone();
            let browser_roaming = appdata.clone();
            let h_browser = s.spawn(move || scan_browser_caches(&browser_local, &browser_roaming));

            // Program Files 多目录顺序扫描（单线程，因为通常只有 2 个目录）
            let h_pf = s.spawn(|| {
                let mut all_pf_items = Vec::new();
                for dir in &pf_dirs {
                    let part = scan_program_files_cache_dir(dir);
                    all_pf_items.extend(part);
                }
                all_pf_items
            });

            (
                h_local.join().unwrap_or_default(),
                h_roaming.join().unwrap_or_default(),
                h_pf.join().unwrap_or_default(),
                h_browser.join().unwrap_or_default(),
            )
        });

        let mut items = local_items;
        items.extend(roaming_items);
        items.extend(pf_items);
        items.extend(browser_items);
        // 通用扫描与浏览器专用规则可能同时描述同一缓存目录；按精确路径去重，
        // 避免全选后父子/重复项互相删除。不同 profile 的不同路径不会被合并。
        let mut seen = std::collections::HashSet::new();
        items.retain(|item| seen.insert(item.path.to_lowercase()));
        admit_windows_filesystem_items(&mut items);

        let total_size: u64 = items.iter().map(|i| i.size_bytes).sum();
        crate::logger::info(&format!(
            "App缓存扫描完成: {} 项, {}, 耗时 {}ms",
            items.len(),
            super::format_size(total_size),
            start.elapsed().as_millis()
        ));

        // C-17 · 排序 / 去重 / 体积汇总统一走共享 helper
        finalize_scan_result(items, start.elapsed().as_millis() as u64)
    }
}

// =========================================================================
//  App 数据扫描器
// =========================================================================

/// Windows App 数据扫描器
///
/// 扫描 %LOCALAPPDATA% 和 %APPDATA% 下的应用数据目录
pub struct WindowsAppDataScanner;

impl WindowsAppDataScanner {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WindowsAppDataScanner {
    fn default() -> Self {
        Self::new()
    }
}

/// AppData 下不当作"用户应用缓存/数据"的目录
///
/// W-22：这些目录由系统托管 —— `Microsoft` 下是 Edge/Teams/Office 的运行时
/// 状态（删了会掉登录态甚至坏配置），`Packages` 是 UWP 的沙盒数据根，
/// 其余是图形驱动/崩溃转储。判据必须和 Program Files 那边同一个口径，
/// 否则同一台机器上"Program Files 里的 NVIDIA 不算、AppData 里的算"。
const APPDATA_SKIP_DIRS: &[&str] = &[
    "Microsoft",
    "Packages",
    "ConnectedDevicesPlatform",
    "Temp",
    "CrashDumps",
    "D3DSCache",
    "DXCache",
    "NVIDIA",
    "AMD",
    "IconCache.db",
    "cache",
    "Cache",
];

/// AppData 顶层目录是否该整棵跳过（纯函数，缓存/数据两个扫描器共用）
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn should_skip_appdata_dir(name: &str) -> bool {
    APPDATA_SKIP_DIRS
        .iter()
        .any(|&s| name.eq_ignore_ascii_case(s))
}

/// 扫描 AppData 目录下的应用数据（%LOCALAPPDATA% 或 %APPDATA%）
fn scan_user_appdata_data(base: &Path) -> Vec<ScanItem> {
    let mut items = Vec::new();
    if !base.is_dir() {
        return items;
    }
    let entries = match std::fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return items,
    };

    for entry in entries.flatten() {
        let app_dir = entry.path();
        if !app_dir.is_dir() {
            continue;
        }
        let app_name = entry.file_name().to_string_lossy().to_string();

        // 跳过系统目录（与缓存扫描器同一判据，见 should_skip_appdata_dir）
        if should_skip_appdata_dir(&app_name) {
            continue;
        }

        let size = dir_size(&app_dir);
        if size > 10 * 1024 * 1024 {
            // > 10MB
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: app_dir.to_string_lossy().to_string(),
                size_bytes: size,
                category: format!("{} 数据", app_name),
                selected: false,
                deletable: false, // App 数据默认不可删除（高风险）
                undeletable_reason: "应用数据删除可能导致应用配置丢失，请确认后手动删除"
                    .to_string(),
                batch_paths: Vec::new(),
                recommend: Recommend::Advanced,
                description: format!(
                    "{} 应用的本地数据目录。\n⚠️ 删除可能导致应用配置、登录状态丢失，建议先备份。",
                    app_name
                ),
                ..Default::default()
            });
        }
    }
    items
}

impl Scanner for WindowsAppDataScanner {
    fn scan(&self) -> ScanResult {
        let start = std::time::Instant::now();
        // C-17 · 统一 has_home() 守卫
        if !has_home() {
            crate::logger::warn("home 目录解析失败，App数据扫描返回空结果");
            return finalize_scan_result(Vec::new(), start.elapsed().as_millis() as u64);
        }
        let home = home_dir();

        let local_appdata = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData/Local"));
        let appdata = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData/Roaming"));

        crate::logger::info("App数据并行扫描开始");

        // 并行扫描 %LOCALAPPDATA% 和 %APPDATA%
        let (local_items, roaming_items) = std::thread::scope(|s| {
            let h_local = s.spawn(|| scan_user_appdata_data(&local_appdata));
            let h_roaming = s.spawn(|| scan_user_appdata_data(&appdata));
            (
                h_local.join().unwrap_or_default(),
                h_roaming.join().unwrap_or_default(),
            )
        });

        let mut items = local_items;
        items.extend(roaming_items);
        // 整应用目录仅用于展示占用，不证明其中每个文件都可删；不登记候选。
        for item in &mut items {
            item.deletable = false;
            item.selected = false;
        }

        let total_size: u64 = items.iter().map(|i| i.size_bytes).sum();
        crate::logger::info(&format!(
            "App数据扫描完成: {} 项, {}, 耗时 {}ms",
            items.len(),
            super::format_size(total_size),
            start.elapsed().as_millis()
        ));
        // C-17 · 排序 / 去重 / 体积汇总统一走共享 helper
        finalize_scan_result(items, start.elapsed().as_millis() as u64)
    }
}

// =========================================================================
//  App 卸载扫描器
// =========================================================================

/// Windows App 卸载扫描器
///
/// 扫描注册表中的已安装应用，支持卸载操作
pub struct WindowsUninstallScanner;

impl WindowsUninstallScanner {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WindowsUninstallScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner for WindowsUninstallScanner {
    fn scan(&self) -> ScanResult {
        let start = std::time::Instant::now();
        // C-17 · 统一 has_home() 守卫（AppData 残留枚举依赖 home）
        if !has_home() {
            crate::logger::warn("home 目录解析失败，App卸载扫描返回空结果");
            return finalize_scan_result(Vec::new(), start.elapsed().as_millis() as u64);
        }
        crate::logger::info("Windows 卸载扫描开始");
        let apps = get_installed_apps();
        crate::logger::info(&format!(
            "发现 {} 个已安装应用（注册表 + UWP + Program Files 直接扫描）",
            apps.len()
        ));
        let mut items = Vec::new();

        for app in apps {
            let protection = check_protection(&app);
            // A-11 · 拆出「是否精确匹配」：只有 1-3 级精确命中才允许默认勾选。
            let (bloatware_match, bloatware_exact) = match find_bloatware_match(&app) {
                Some((bw, exact)) => (Some(bw), exact),
                None => (None, false),
            };

            // 记录保护检测日志
            match protection {
                WinProtectionLevel::Critical => {
                    crate::logger::info(&format!("保护检测: {} -> Critical (系统关键)", app.name));
                }
                WinProtectionLevel::RequiresOfficialUninstaller => {
                    crate::logger::info(&format!(
                        "保护检测: {} -> RequiresOfficialUninstaller",
                        app.name
                    ));
                }
                WinProtectionLevel::DataProtected => {
                    crate::logger::info(&format!(
                        "保护检测: {} -> DataProtected (数据保护)",
                        app.name
                    ));
                }
                WinProtectionLevel::None => {}
            }

            // 记录 bloatware 匹配日志
            if let Some(bw) = bloatware_match {
                crate::logger::info(&format!(
                    "Bloatware 匹配: {} -> {} ({})",
                    app.name,
                    bw.friendly_name,
                    match bw.removal_method {
                        RemovalMethod::Appx => "Appx",
                        RemovalMethod::WinGet => "WinGet",
                        RemovalMethod::AppxOrWinGet => "AppxOrWinGet",
                    }
                ));
            }

            // H-01 · 删除出口必须调生产判定 allows_uninstall()/block_reason()，
            // 不再在这里独立 match 重写一份（改坏生产判定测试仍绿的假绿）。
            let deletable = protection.allows_uninstall();
            let reason = protection
                .block_reason()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let desc_suffix = match protection {
                WinProtectionLevel::Critical => " [系统保护]",
                WinProtectionLevel::RequiresOfficialUninstaller => " [需官方卸载工具]",
                WinProtectionLevel::DataProtected => " [⚠️ 数据保护]",
                WinProtectionLevel::None => "",
            };

            // 计算大小
            let size = if let Some(ref loc) = app.install_location {
                let p = Path::new(loc);
                if p.is_dir() {
                    dir_size(p)
                } else {
                    app.estimated_size.unwrap_or(0) * 1024
                }
            } else {
                app.estimated_size.unwrap_or(0) * 1024
            };

            // 卸载路径标记（删除时识别）
            let uninstall_path = if app.is_uwp {
                format!("uwp:{}", app.key_name)
            } else if app.uninstall_string.is_some() {
                format!("uninstall:{}", app.key_name)
            } else {
                continue; // 没有卸载命令的应用跳过
            };

            let display_size = if size > 0 {
                super::format_size(size)
            } else {
                "未知".to_string()
            };

            // 可卸载应用：拆为三项，让用户自主选择
            //   1. 应用卸载（Caution）：只运行卸载程序/删除安装目录
            //   2. 应用数据（Advanced）：删 AppData 中非缓存的数据/配置
            //   3. 应用缓存（CacheOnly）：删 AppData 中 Cache 类子目录
            let (data_paths, data_size, cache_paths, cache_size) = if deletable {
                scan_windows_app_data_and_cache(&app.name)
            } else {
                (Vec::new(), 0, Vec::new(), 0)
            };

            // 确定卸载项的推荐等级和描述
            // Bloatware 匹配优先，其次保护级别，默认 Caution
            let (uninstall_recommend, uninstall_desc) = if let Some(bw) = bloatware_match {
                let desc = format!(
                    "🗑️ {} ({}) - {} | {} | 大小: {}",
                    app.name,
                    if app.is_uwp { "UWP" } else { "Win32" },
                    bw.friendly_name,
                    bw.description,
                    display_size
                );
                (bw.recommend, desc)
            } else {
                let desc = format!(
                    "{} ({}){} - 大小: {} | 仅卸载应用本体，不会删除用户数据与缓存",
                    app.name,
                    if app.is_uwp { "UWP" } else { "Win32" },
                    desc_suffix,
                    display_size
                );
                (Recommend::Caution, desc)
            };

            // 1) 应用卸载项：只卸载应用本体
            items.push(ScanItem {
                batch_mtimes: vec![],
                path: uninstall_path,
                size_bytes: size,
                category: format!("{} (卸载)", app.name),
                // A-11 · 模糊命中绝不默认勾选
                selected: bloatware_exact
                    && bloatware_match
                        .as_ref()
                        .map(|bw| bw.selected_by_default)
                        .unwrap_or(false),
                deletable,
                undeletable_reason: reason,
                batch_paths: Vec::new(),
                recommend: uninstall_recommend,
                description: uninstall_desc,
                ..Default::default()
            });

            // 2) 应用数据只展示，不自动删除：枚举器把非缓存的所有子项都
            // 归入 data_paths，其中可能有数据库、登录状态与文档。即使用户
            // 勾选 Advanced，也不能把“应用名匹配”当成这些文件可删的证据。
            if deletable && data_size > 0 && !data_paths.is_empty() {
                let data_desc = format!(
                    "{} 的应用数据与配置（{} 项）。为保护登录状态、数据库和用户文件，本版本仅展示，不提供整组删除。",
                    app.name,
                    data_paths.len()
                );
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: data_paths[0].clone(),
                    size_bytes: data_size,
                    category: format!("{} 数据", app.name),
                    selected: false,
                    deletable: false,
                    undeletable_reason: "应用数据包含配置/数据库/用户文件，未逐项证明可安全删除"
                        .to_string(),
                    batch_paths: Vec::new(),
                    recommend: Recommend::Advanced,
                    description: data_desc,
                    ..Default::default()
                });
            }

            // 3) 缓存清理项（CacheOnly）：Cache / GPUCache / Code Cache 等
            if deletable && cache_size > 0 && !cache_paths.is_empty() {
                items.push(ScanItem {
                    batch_mtimes: vec![],
                    path: cache_paths[0].clone(),
                    size_bytes: cache_size,
                    category: format!("{} 缓存", app.name),
                    selected: false,
                    deletable: true,
                    undeletable_reason: String::new(),
                    batch_paths: cache_paths.clone(),
                    recommend: Recommend::CacheOnly,
                    description: format!(
                        "{} 的缓存/日志文件，删除后不影响使用，应用会自动重建",
                        app.name
                    ),
                    ..Default::default()
                });
            }

            if deletable && (!data_paths.is_empty() || !cache_paths.is_empty()) {
                crate::logger::info(&format!(
                    "{} 拆分完成: 数据 {} 项 ({}), 缓存 {} 项 ({})",
                    app.name,
                    data_paths.len(),
                    super::format_size(data_size),
                    cache_paths.len(),
                    super::format_size(cache_size)
                ));
            }
        }

        // 扫描已卸载应用留下的 AppData 目录残留
        scan_windows_app_leftovers(&mut items);
        // 卸载伪路径会被跳过；只有真实缓存/残留文件系统项获得精确候选。
        admit_windows_filesystem_items(&mut items);
        crate::logger::info(&format!(
            "Windows App残留扫描完成，当前共 {} 项",
            items.len()
        ));

        // C-17 · 排序 / 去重 / 体积汇总统一走共享 helper
        finalize_scan_result(items, start.elapsed().as_millis() as u64)
    }
}

/// 根据应用名扫描其数据目录和缓存目录
///
/// 在 %LOCALAPPDATA% 和 %APPDATA% 下查找与应用名匹配的目录，
/// 返回 (数据路径列表, 数据总大小, 缓存路径列表, 缓存总大小)。
/// 缓存子目录按 CACHE_DIR_NAMES 匹配，其余子目录/根文件视为数据。
fn scan_windows_app_data_and_cache(app_name: &str) -> (Vec<String>, u64, Vec<String>, u64) {
    let home = home_dir();
    let local_appdata = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Local"));
    let appdata = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Roaming"));

    let mut data_paths = Vec::new();
    let mut data_size = 0u64;
    let mut cache_paths = Vec::new();
    let mut cache_size = 0u64;

    for base in [&local_appdata, &appdata] {
        if !base.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };

        for entry in entries.flatten() {
            let app_dir = entry.path();
            if !app_dir.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();

            // A-04 · 删除方向必须走严格匹配：折叠后精确相等 + MIN_MATCH_LEN +
            // 共享容器保护。旧实现用「目录名小写后子串包含应用名变体」，卸载
            // Go/Git/Team 会把 Google/GitHub/TeamViewer 的 AppData 列进 batch_paths
            // 删除集，本函数不再复用保护方向的模糊匹配。
            if !is_residual_dir(&dir_name, app_name) {
                continue;
            }

            let Ok(subs) = std::fs::read_dir(&app_dir) else {
                continue;
            };

            for sub in subs.flatten() {
                let sub_path = sub.path();
                let sub_name = sub.file_name().to_string_lossy().to_string();

                if sub_path.is_dir()
                    && CACHE_DIR_NAMES
                        .iter()
                        .any(|&cn| sub_name.eq_ignore_ascii_case(cn))
                {
                    // 缓存子目录
                    let size = dir_size(&sub_path);
                    if size > 0 {
                        cache_paths.push(sub_path.to_string_lossy().to_string());
                        cache_size += size;
                    }
                } else {
                    // 数据文件或数据子目录
                    let size = if sub_path.is_dir() {
                        dir_size(&sub_path)
                    } else {
                        sub.metadata().map(|m| m.len()).unwrap_or(0)
                    };
                    if size > 0 {
                        data_paths.push(sub_path.to_string_lossy().to_string());
                        data_size += size;
                    }
                }
            }
        }
    }

    (data_paths, data_size, cache_paths, cache_size)
}

// A-04 · 生成 AppData 目录匹配变体的宽松函数已删除：删除方向的匹配统一
// 由 `residual_match::is_residual_dir`（折叠相等 + MIN_MATCH_LEN + 共享容器
// 保护）负责，保护方向的 `resembles_app_dir` 刻意保持宽松，两者不得复用。

// =========================================================================
//  应用卸载执行
// =========================================================================

/// 卸载 Windows 应用（无扫描快照的兼容入口）。
///
/// - `uwp:<PackageFullName>`：只接受完整、合法的 PackageFullName；没有版本/
///   名称快照可供比对，调用方应优先使用 [`uninstall_app_with_snapshot`]。
/// - `uninstall:<KeyName|完整 registry-id>`：重新枚举并精确重查；裸 key 仅在
///   全局唯一时接受，完整 ID 比较 hive+view+完整键。**此入口不能证明卸载命令
///   与用户上次扫描时一致**，因为没有 expected 快照。
/// - `dir:<DirName>`：按当前扫描结果重查，并校验卸载器目录归属。
///
/// 返回 (success, output_message)
pub fn uninstall_app(path: &str) -> (bool, String) {
    if let Some(package_full_name) = path.strip_prefix("uwp:") {
        if !valid_uwp_package_full_name(package_full_name) {
            return (
                false,
                "UWP PackageFullName 格式无效，已阻止执行".to_string(),
            );
        }
        return uninstall_uwp(package_full_name);
    }

    // D-11 · 把扫描时已解析的 WindowsAppInfo 传进卸载函数，优先用
    // quiet_uninstall_string / uninstall_string；dir: 应用的 key_name 不在注册表里，
    // 必须直接执行它自己的卸载 exe，否则 reg query 必然查不到、永远无法卸载。
    let key = if let Some(k) = path.strip_prefix("uninstall:") {
        k.to_string()
    } else if let Some(k) = path.strip_prefix("dir:") {
        format!("dir:{}", k)
    } else {
        return (false, "未知的卸载路径格式".to_string());
    };

    let app = match find_app_by_key(&key) {
        Ok(Some(app)) => app,
        Ok(None) if key.starts_with("dir:") => {
            return (false, format!("未找到应用 {} 的卸载程序", key));
        }
        Ok(None) => return (false, format!("未找到应用 {} 的卸载程序", key)),
        Err(error) => return (false, error),
    };
    if app.registry_id.is_none() {
        if let Err(error) = validate_directory_uninstall_target(&app) {
            return (false, error);
        }
    }
    // uninstall(path) 只有 key，没有扫描快照；精确重查可避免同名串用，
    // 但无法比对 UninstallString 是否在扫描后被改写。GUI 应优先调用
    // uninstall_app_with_snapshot，将扫描项一并传入。
    let (ok, message, _) = uninstall_win32_with_info_detailed(&app);
    (ok, message)
}

/// 携带扫描快照的安全卸载入口。
///
/// `expected` 必须与 `path` 指向同一应用；Win32 会在执行前重新查询并比对
/// 身份、名称、发布者、版本、安装位置和卸载命令，UWP 重查完整包名/版本，
/// 目录项校验卸载器路径。复核失败时**不会启动任何卸载命令**。
pub fn uninstall_app_with_snapshot(
    path: &str,
    expected: Option<&WindowsAppInfo>,
) -> (bool, String) {
    let (ok, message, _needs_restart) = uninstall_app_with_snapshot_detailed(path, expected);
    (ok, message)
}

/// 保留 `needs_restart` 给残留清理决策；不能把 3010/1641 仅留在展示文案里。
pub fn uninstall_app_with_snapshot_detailed(
    path: &str,
    expected: Option<&WindowsAppInfo>,
) -> (bool, String, bool) {
    let Some(expected) = expected else {
        let (ok, message) = uninstall_app(path);
        return (ok, message, false);
    };
    if let Err(error) = uninstall_path_matches_app(path, expected) {
        return (false, error, false);
    }
    let protection = check_protection(expected);
    if let Some(reason) = protection.block_reason() {
        return (false, reason.to_string(), false);
    }
    if !protection.allows_uninstall() {
        return (false, "该应用受保护，禁止自动卸载".to_string(), false);
    }

    let current = match resolve_uninstall_for_execution(expected) {
        Ok(current) => current,
        Err(error) => return (false, error, false),
    };
    if let Some(package_full_name) = path.strip_prefix("uwp:") {
        let (ok, message) = uninstall_uwp(package_full_name);
        return (ok, message, false);
    }
    uninstall_win32_with_info_detailed(&current)
}

/// D-11 · 用已解析的卸载串执行，Quiet 优先（该字段原先全仓只有赋值、零读取）。
fn uninstall_win32_with_info_detailed(app: &WindowsAppInfo) -> (bool, String, bool) {
    if let Some(cmd) = app
        .quiet_uninstall_string
        .as_deref()
        .or(app.uninstall_string.as_deref())
    {
        return execute_uninstall_command_detailed(cmd);
    }
    (false, format!("应用 {} 没有卸载命令", app.name), false)
}

/// 卸载 UWP/Store 应用
///
/// 根据 BLOATWARE_DB 中的 removal_method 决定卸载方式：
/// - Appx（默认）:   Remove-AppxPackage，失败尝试 -AllUsers
/// - WinGet:         优先 winget uninstall，失败回退 Appx
/// - AppxOrWinGet:   优先 Appx，失败回退 WinGet
/// - 未匹配条目:     默认 Appx
///
/// Appx 卸载成功后会尝试清理 provisioned package（防止新用户登录时重装）。
fn uninstall_uwp(package_full_name: &str) -> (bool, String) {
    // PackageFullName 格式: <Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>
    let package_name = package_full_name
        .split('_')
        .next()
        .unwrap_or(package_full_name);
    let entry = bloatware_db()
        .iter()
        .find(|e| e.app_id.eq_ignore_ascii_case(package_name));

    // W-23：AppLocker / WDAC 可以把 powershell.exe 整个禁掉。旧实现会一路走到
    // `checked_run("powershell", ...)` 得到"无法启动"，重试 AllUsers 再失败一次，
    // 最后给用户一句没头没尾的报错 —— 既不知道原因也不知道下一步做什么。
    // 这里先探一次（结果进程内缓存），不可用时优先试 winget，再不行给明确指引。
    if !powershell_available() {
        let winget = entry.map(uninstall_uwp_winget);
        return uwp_degraded_result(winget);
    }

    match entry.map(|e| e.removal_method) {
        Some(RemovalMethod::WinGet) => {
            let r = uninstall_uwp_winget(entry.unwrap());
            if r.0 {
                r
            } else {
                // winget 失败（可能未安装），回退 Appx
                let fallback = uninstall_uwp_appx(package_full_name);
                if fallback.0 {
                    fallback
                } else {
                    r
                }
            }
        }
        Some(RemovalMethod::AppxOrWinGet) => {
            let r = uninstall_uwp_appx(package_full_name);
            if r.0 {
                r
            } else {
                uninstall_uwp_winget(entry.unwrap())
            }
        }
        _ => uninstall_uwp_appx(package_full_name),
    }
}

/// PowerShell 被策略禁用时的用户可读结论
const UWP_NO_POWERSHELL: &str = "PowerShell 不可用（可能被 AppLocker/WDAC 策略禁用）：无法卸载 UWP 应用，请到「设置 > 应用 > 已安装的应用」手动卸载";

/// 探测 PowerShell 是否可用（进程内只探一次）
///
/// 用 `exit 0` 而不是 `Get-Command:` —— 只要解释器起得来且能执行命令就算可用；
/// 被策略禁用时进程会起不来（SpawnError）或被拒绝执行（非零退出）。
fn powershell_available() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        matches!(
            command_output_checked(
                "powershell",
                &["-NoProfile", "-NonInteractive", "-Command", "exit 0"],
                Duration::from_secs(15),
            ),
            CommandOutcome::Success(_)
        )
    })
}

/// PowerShell 不可用时的降级结论（纯函数，便于本机单测）
///
/// `winget` 为 `Some(结果)` 表示尝试过 winget。降级必须**如实说明走了哪条路**，
/// 不能把"winget 成功"说成"PowerShell 卸载成功"，也不能把失败说成成功。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn uwp_degraded_result(winget: Option<(bool, String)>) -> (bool, String) {
    match winget {
        Some((true, _)) => (
            true,
            format!(
                "已通过 winget 卸载（本机 PowerShell 不可用：{}）",
                UWP_NO_POWERSHELL
            ),
        ),
        Some((false, msg)) => (
            false,
            format!("{}；winget 也失败：{}", UWP_NO_POWERSHELL, msg),
        ),
        None => (false, UWP_NO_POWERSHELL.to_string()),
    }
}

fn uwp_all_users_command(package_full_name: &str) -> Result<String, String> {
    if !valid_uwp_package_full_name(package_full_name) {
        return Err("UWP PackageFullName 格式无效，拒绝构造 AllUsers 卸载命令".into());
    }
    let package_name = package_full_name
        .split('_')
        .next()
        .unwrap_or(package_full_name);
    // -Name 只用于缩小查询范围，真正进入 Remove 的对象必须再次精确匹配
    // PackageFullName。否则同名多版本/架构会被一次性全部卸载。
    Ok(format!(
        "$packages = @(Get-AppxPackage -AllUsers -Name '{package_name}' -ErrorAction Stop | \
         Where-Object {{ $_.PackageFullName -eq '{package_full_name}' }}); \
         if ($packages.Count -eq 0) {{ throw 'exact PackageFullName not found for AllUsers uninstall' }}; \
         $packages | Remove-AppxPackage -AllUsers -ErrorAction Stop"
    ))
}

/// 通过 PowerShell Remove-AppxPackage 卸载 UWP 应用
///
/// 1. 先按当前用户卸载（Remove-AppxPackage -Package）
/// 2. 失败则只对精确 PackageFullName 尝试 AllUsers（需管理员）
/// 3. 成功后清理 provisioned package（阻止重装后复活，失败不影响结果）
fn uninstall_uwp_appx(package_full_name: &str) -> (bool, String) {
    let ps_cmd = format!(
        "Remove-AppxPackage -Package '{}' -ErrorAction Stop",
        package_full_name
    );
    // C-12 · 带超时 + 退出码检查的统一执行器（失败与「没有结果」可区分）
    let (ok, _) = checked_run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_cmd.as_str()],
        ACTION_TIMEOUT,
    );
    if !ok {
        // 当前用户卸载失败，只重试扫描确认的精确 PackageFullName。
        let all_users_cmd = match uwp_all_users_command(package_full_name) {
            Ok(command) => command,
            Err(reason) => return (false, reason),
        };
        let (retry_ok, retry_msg) = checked_run(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                all_users_cmd.as_str(),
            ],
            ACTION_TIMEOUT,
        );
        if !retry_ok {
            return (
                false,
                format!("UWP 卸载失败（含 AllUsers 重试）: {}", retry_msg),
            );
        }
    }

    // 清理 provisioned package（阻止新用户登录时重装，需管理员，失败不影响结果）
    let package_name = package_full_name
        .split('_')
        .next()
        .unwrap_or(package_full_name);
    cleanup_provisioned_package(package_name);
    (true, format!("UWP 应用 {} 已卸载", package_full_name))
}

/// 清理 provisioned package（防止应用在新用户登录时自动重装）
///
/// 需要管理员权限，失败静默忽略（仅记日志），不影响卸载主流程。
fn cleanup_provisioned_package(package_name: &str) {
    let ps_cmd = format!(
        "Get-AppxProvisionedPackage -Online | Where-Object {{$_.DisplayName -eq '{}'}} | Remove-AppxProvisionedPackage -Online -ErrorAction SilentlyContinue | Out-Null",
        package_name
    );
    // C-12 · 统一执行器；失败静默忽略（仅记日志），不影响卸载主流程
    let (ok, _) = checked_run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_cmd.as_str()],
        ACTION_TIMEOUT,
    );
    if ok {
        crate::logger::info(&format!("已清理 provisioned package: {}", package_name));
    } else {
        crate::logger::info(&format!(
            "provisioned package 清理跳过（需管理员或不存在）: {}",
            package_name
        ));
    }
}

/// 通过 winget 卸载应用
///
/// 1. 优先 `winget uninstall --id <AppId>`（精确）
/// 2. 失败则 `winget uninstall --name "<FriendlyName>"`（按名称匹配）
fn uninstall_uwp_winget(entry: &BloatwareEntryOwned) -> (bool, String) {
    // C-12 · 带超时 + 退出码检查；失败继续尝试 --name
    let (id_ok, _) = checked_run(
        "winget",
        &[
            "uninstall",
            "--id",
            entry.app_id.as_str(),
            "--silent",
            "--accept-source-agreements",
            "--disable-interactivity",
        ],
        ACTION_TIMEOUT,
    );
    if id_ok {
        return (true, format!("{} 已通过 winget 卸载", entry.friendly_name));
    }

    // 回退：按名称卸载
    let (name_ok, name_msg) = checked_run(
        "winget",
        &[
            "uninstall",
            "--name",
            entry.friendly_name.as_str(),
            "--silent",
            "--accept-source-agreements",
            "--disable-interactivity",
        ],
        ACTION_TIMEOUT,
    );
    if name_ok {
        (true, format!("{} 已通过 winget 卸载", entry.friendly_name))
    } else {
        (
            false,
            format!("winget 卸载 {} 失败: {}", entry.friendly_name, name_msg),
        )
    }
}

/// 执行卸载命令
///
/// 解析 UninstallString 并执行，支持多种安装器类型：
/// - MSI: msiexec /x {ProductCode} -> 加 /quiet /norestart
/// - NSIS: uninstall.exe -> 加 /S
/// - Inno Setup: unins000.exe -> 加 /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
/// - InstallShield: setup.exe -> 加 /s /f1...
/// - 通用 exe: 尝试 /S，失败后用 PowerShell 提权重试
///
/// 注册表 UninstallString 包含完整路径，支持 C/D/E 任意盘符和自定义目录。
fn execute_uninstall_command_detailed(cmd_str: &str) -> (bool, String, bool) {
    let cmd_str = cmd_str.trim();

    // MSI 安装的应用: msiexec /x{ProductCode}
    if cmd_str.to_lowercase().contains("msiexec") {
        return execute_msi_uninstall_detailed(cmd_str);
    }

    // 普通 exe 卸载程序
    let (exe_path, args) = parse_command(cmd_str);
    if exe_path.is_empty() {
        return (false, "卸载命令为空".to_string(), false);
    }

    // 检测安装器类型，选择对应的静默参数
    let silent_flags = detect_silent_flags(&exe_path, &args);

    // 如果已有静默参数，直接使用原始参数
    let has_silent = args.iter().any(|a| {
        let lower = a.to_lowercase();
        lower == "/s"
            || lower == "/silent"
            || lower == "/quiet"
            || lower == "/verysilent"
            || lower == "--silent"
    });

    let full_args: Vec<String> = if has_silent {
        args.clone()
    } else {
        let mut combined = args.clone();
        combined.extend(silent_flags.iter().map(|s| s.to_string()));
        combined
    };

    // 尝试 1: 直接执行（可能因权限不足失败）
    crate::logger::info(&format!(
        "执行卸载命令: {} {}",
        exe_path,
        full_args.join(" ")
    ));
    // T-017：直接执行同样必须带超时 —— 这是"卸载挂死阻塞进程"最主要的入口
    // （卸载器弹了个没人看见的对话框，`.output()` 会一直等下去）。
    let direct_args: Vec<&str> = full_args.iter().map(String::as_str).collect();
    let direct = crate::exec::command_with_timeout(
        &exe_path,
        &direct_args,
        crate::uninstall_exit::UNINSTALL_TIMEOUT,
    );
    let direct_verdict = crate::uninstall_exit::UninstallVerdict::from_outcome(&direct, "卸载程序");
    match direct_verdict.ok {
        true => {
            crate::logger::info(&format!(
                "卸载成功: {}（{}）",
                exe_path, direct_verdict.detail
            ));
            (true, direct_verdict.detail, direct_verdict.needs_restart)
        }
        false => {
            crate::logger::warn(&format!(
                "直接执行失败（{}），尝试 PowerShell 提权",
                direct_verdict.detail
            ));
            // 尝试 2: 用 PowerShell Start-Process 提权执行
            let ps_result = try_powershell_elevated_detailed(&exe_path, &full_args);
            if ps_result.0 {
                return ps_result;
            }
            // 尝试 3: 原始命令（交互式，不加静默参数）
            crate::logger::info("尝试交互式卸载（不加静默参数）");
            let raw_args: Vec<&str> = args.iter().map(String::as_str).collect();
            let interactive = crate::exec::command_with_timeout(
                &exe_path,
                &raw_args,
                crate::uninstall_exit::UNINSTALL_TIMEOUT,
            );
            let v =
                crate::uninstall_exit::UninstallVerdict::from_outcome(&interactive, "交互式卸载");
            if v.ok {
                (true, v.detail, v.needs_restart)
            } else {
                (
                    false,
                    format!("{}；直接执行：{}", v.detail, direct_verdict.detail),
                    false,
                )
            }
        }
    }
}

/// 从注册表 UninstallString 提取唯一的 MSI ProductCode。
///
/// 只接受 `msiexec[.exe] /x {GUID}`（允许 `/X{GUID}` 和外层引号），不接受
/// 第二个 GUID、MSI 属性、URL、shell 操作符或任意可执行文件。执行前的
/// 产品身份复核仍是必要条件；此解析确保命令构造本身不能串到另一个产品。
pub(crate) fn parse_msi_uninstall_product_code(cmd_str: &str) -> Option<String> {
    let (program, tokens) = crate::uninstall_cmd::parse_uninstall_command(cmd_str);
    if program.is_empty() || tokens.is_empty() {
        return None;
    }
    let program_name = program
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()?
        .to_ascii_lowercase();
    if program_name != "msiexec" && program_name != "msiexec.exe" {
        return None;
    }
    let mut product_code: Option<String> = None;
    let mut mode_seen = false;
    for (index, token) in tokens.iter().enumerate() {
        let lower = token.to_ascii_lowercase();
        let compact = lower.trim_start_matches('/');
        if index == 0 {
            // ARP 既可能写 /x{GUID}，也可能写 /I{GUID}；实际执行统一改为 /x。
            if let Some(code) = lower
                .strip_prefix("/x")
                .or_else(|| lower.strip_prefix("/i"))
                .filter(|rest| !rest.is_empty())
            {
                if product_code.is_some() || !is_windows_guid(code) {
                    return None;
                }
                product_code = Some(code.trim_matches('"').to_string());
                mode_seen = true;
                continue;
            }
        }
        if matches!(
            compact,
            "x" | "i" | "qn" | "quiet" | "passive" | "qb" | "qb!" | "norestart"
        ) {
            if compact == "x" || compact == "i" {
                mode_seen = true;
            }
            continue;
        }
        let candidate = token.trim_matches('"');
        if is_windows_guid(candidate) {
            if product_code.is_some() {
                return None;
            }
            product_code = Some(candidate.to_string());
            continue;
        }
        // 不接受 PROPERTY=value、日志路径、transform、第二个包或 shell 文本。
        return None;
    }
    if !mode_seen {
        return None;
    }
    product_code.map(|code| code.to_ascii_uppercase())
}

fn is_windows_guid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
        return false;
    }
    bytes[1..37].iter().enumerate().all(|(index, byte)| {
        let position = index + 1;
        if matches!(position, 9 | 14 | 19 | 24) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// 执行 MSI 卸载
pub(crate) fn execute_msi_uninstall_detailed(cmd_str: &str) -> (bool, String, bool) {
    let Some(product_code) = parse_msi_uninstall_product_code(cmd_str) else {
        return (
            false,
            "MSI 卸载命令格式异常或包含额外产品/属性，已拒绝执行".to_string(),
            false,
        );
    };
    // 固定参数数组，不经过 shell，也不重新解析注册表中的额外文本。
    let quiet_args = ["/x", product_code.as_str(), "/quiet", "/norestart"];
    // T-017：3010/1641 是"成功但需重启"，必须在第一次就认下来，
    // 否则会再跑一次 /passive，用户看到第二次卸载/权限弹窗。
    let first = crate::exec::command_with_timeout(
        "msiexec",
        &quiet_args,
        crate::uninstall_exit::UNINSTALL_TIMEOUT,
    );
    let verdict = crate::uninstall_exit::UninstallVerdict::from_outcome(&first, "MSI 静默卸载");
    if verdict.ok {
        return (true, verdict.detail, verdict.needs_restart);
    }
    // 静默失败，尝试 /passive（显示进度条但无需交互）。第二次仍只允许
    // 同一个 ProductCode，不能继承第一次命令中的任何额外参数。
    let passive_args = ["/x", product_code.as_str(), "/passive", "/norestart"];
    let second = crate::exec::command_with_timeout(
        "msiexec",
        &passive_args,
        crate::uninstall_exit::UNINSTALL_TIMEOUT,
    );
    let second_verdict =
        crate::uninstall_exit::UninstallVerdict::from_outcome(&second, "MSI 交互卸载");
    if second_verdict.ok {
        (true, second_verdict.detail, second_verdict.needs_restart)
    } else {
        // 两次都失败时把第一次的原因也带上，便于用户/日志定位
        (
            false,
            format!("{}；重试后：{}", verdict.detail, second_verdict.detail),
            false,
        )
    }
}

/// 检测安装器类型，返回对应的静默卸载参数
///
/// 不同安装器的静默卸载参数：
/// - NSIS: /S
/// - Inno Setup: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
/// - InstallShield: /s /f2<logpath>（简化为 /s）
/// - WiX/MSI: 已由 msiexec 分支处理
/// - 通用: /S（NSIS 最常见）
fn detect_silent_flags(exe_path: &str, existing_args: &[String]) -> Vec<&'static str> {
    let path_lower = exe_path.to_lowercase();

    // Inno Setup: 卸载程序通常名为 unins000.exe / unins001.exe
    if path_lower.contains("unins0")
        || path_lower.contains("unins1")
        || path_lower.contains("unins2")
    {
        return vec!["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"];
    }

    // InstallShield: setup.exe 且带 -runfromtemp 或类似参数
    if (path_lower.ends_with("setup.exe") || path_lower.ends_with("_is1.exe"))
        && existing_args
            .iter()
            .any(|a| a.contains("-runfromtemp") || a.contains("-removeonly"))
    {
        return vec!["/s"];
    }

    // NSIS：卸载器名通常是 uninstall.exe / uninst.exe / Uninstall_<App>.exe
    let file = path_lower.rsplit(['\\', '/']).next().unwrap_or("");
    if file.starts_with("uninst") || file.contains("nsis") || file.contains("_uninstall") {
        return vec!["/S"];
    }

    // T-036（W-12）：认不出安装器就**不加任何参数**。
    // 旧实现无脑补 `/S`：对 7-Zip 这类只认 `-uninstall` 的卸载器、对
    // 会校验 /S 的 InstallShield 变体，加上去等于让卸载器报错退出，
    // 而用户看到的是"卸载失败"却不知道原因。宁可弹原厂界面，也不乱塞参数。
    Vec::new()
}

/// T-036：脚本拼装搬到无 cfg 的 `crate::uninstall_cmd`（跨平台可测）。
fn powershell_elevated_script(exe_path: &str, args: &[String]) -> String {
    crate::uninstall_cmd::powershell_elevated_script(exe_path, args)
}

/// 通过 PowerShell Start-Process 提权执行卸载
///
/// 使用 -Verb RunAs 触发 UAC 提权对话框，
/// -Wait 等待卸载完成。
fn try_powershell_elevated_detailed(exe_path: &str, args: &[String]) -> (bool, String, bool) {
    let args_str = args.join(" ");
    crate::logger::info(&format!("PowerShell 提权卸载: {} {}", exe_path, args_str));

    let ps_cmd = powershell_elevated_script(exe_path, args);

    // T-017：走统一执行器（180s 超时强杀），拿到的是**卸载器本身的退出码**
    // 而不是 powershell 包装层的退出码，3010/1641 才能被正确识别。
    let outcome = crate::exec::command_with_timeout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_cmd.as_str()],
        crate::uninstall_exit::UNINSTALL_TIMEOUT,
    );
    let verdict =
        crate::uninstall_exit::UninstallVerdict::from_outcome(&outcome, "PowerShell 提权卸载");
    if verdict.ok {
        crate::logger::info(&format!(
            "PowerShell 提权卸载成功: {}（{}）",
            exe_path, verdict.detail
        ));
        (true, verdict.detail, verdict.needs_restart)
    } else {
        crate::logger::warn(&format!(
            "PowerShell 提权卸载失败: {}（{}）",
            exe_path, verdict.detail
        ));
        (false, verdict.detail, false)
    }
}

/// 解析命令字符串为 (exe_path, args)
///
/// 处理带引号的路径：'"C:\Program Files\App\uninstall.exe" /S' -> ("C:\Program Files\App\uninstall.exe", ["/S"])
fn parse_command(cmd: &str) -> (String, Vec<String>) {
    parse_uninstall_command(cmd)
}

/// T-036：解析实现搬到无 cfg 的 `crate::uninstall_cmd`，本函数保留原调用点。
fn parse_uninstall_command(cmd: &str) -> (String, Vec<String>) {
    crate::uninstall_cmd::parse_uninstall_command(cmd)
}

// =========================================================================
//  干净卸载：残留扫描 + 用户选择的清理
//
//  设计原则（用户选择权）：
//  - clean_uninstall 只运行卸载程序 + 扫描残留，不自动清理任何残留
//  - 所有残留信息返回给调用方，由 UI 呈现给用户
//  - 用户确认后才调用 clean_all_residuals 或逐项删除函数
//  - 永远不替用户做选择
//
//  残留类型：
//  1. 注册表残留（HKCU\SOFTWARE\<AppName> 等）
//  2. 环境变量残留（PATH 条目 + JAVA_HOME 等应用专属变量）
//  3. 文件系统残留（%APPDATA%\<AppName> 等）
// =========================================================================

// D-01/F-01 · 四个残留数据结构与其计数/辅助方法统一放在无 cfg 的
// `residual_match`，本文件顶部 `pub use` 保持了 `windows_apps::*` 公开路径。
// 这样 ops 侧的类型引用不变，而纯逻辑与行为测试能在开发机真跑。

/// 扫描文件系统残留（只扫描，不删除）
///
/// 在 %APPDATA% 和 %LOCALAPPDATA% 下查找与应用名匹配的残留目录。
/// 所有找到的目录都标记为可删除（用户目录下无需管理员权限）。
/// 注意：这里列出的每一项在 UI 上都标记为 `deletable: true`，
/// 用户勾选后调用 `delete_filesystem_residual`（中心 safety 复检 + 回收站优先）。
pub fn scan_filesystem_residual(app_name: &str) -> Vec<FilesystemResidual> {
    let home = home_dir();
    let mut residuals = Vec::new();

    let local_appdata = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Local"));
    let appdata = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join("AppData/Roaming"));

    let name_lower = app_name.to_lowercase();
    if name_lower.is_empty() {
        return residuals;
    }

    for base in [&local_appdata, &appdata] {
        if !base.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(base) {
            for entry in entries.flatten() {
                let dir_name = entry.file_name().to_string_lossy().to_string();
                // 注意这里是旁路删除出口 delete_filesystem_residual 的唯一候选来源：
                // 那里有中心 safety 复检 + 回收站优先，但误判仍意味着用户数据被搬走，
                // 所以扫描侧继续走严格匹配。
                if is_residual_dir(&dir_name, &name_lower) {
                    let path = entry.path();
                    let size = dir_size(&path);
                    if size > 0 {
                        residuals.push(FilesystemResidual {
                            path: path.to_string_lossy().to_string(),
                            size,
                            deletable: true,
                            reason: String::new(),
                        });
                    }
                }
            }
        }
    }

    residuals
}

/// 删除单个文件系统残留目录
///
/// 返回 (是否成功, 消息)
pub fn delete_filesystem_residual(path: &str) -> (bool, String) {
    // 该守卫必须覆盖 safety 复查、回收站/删除的全过程；新一轮 begin 的写锁
    // 会等待这里释放，不能出现“admit 后放锁，再删除”的代际窗口。
    let _admission = match fs_admission_for_deletion(path) {
        Ok(guard) => guard,
        Err(reason) => return (false, reason),
    };
    let p = Path::new(path);
    if !p.exists() {
        return (true, format!("路径已不存在: {}", path));
    }

    // 删除出口自带闸门：扫描侧的判定不能直接代表删除时刻的状态。
    // 目录可能在扫描之后被替换成符号链接/重解析点，remove_dir_all 顺着
    // 链接就会删到目标之外。
    if !is_deletable_fs_path(path) {
        return (
            false,
            format!("拒绝删除（形状不合法或属于共享容器）: {}", path),
        );
    }
    if let Ok(meta) = std::fs::symlink_metadata(p) {
        if meta.file_type().is_symlink() {
            return (false, format!("拒绝删除符号链接: {}", path));
        }
    }

    // 中心 safety 复检：本函数是 ops::start_delete 之外的旁路删除出口，
    // 不在这里过 check_path_safety_with_category，第 4.6 层清单管理目录
    // 与 home 黑名单就整体失防（site-packages 事故同型：%APPDATA%\Python
    // 下挂着 pip 用户级 site-packages，卸载 "Python 3.11" 会连根删掉）。
    // A-07a：旁路删除出口同样走统一闸门，旧实现只判 `Danger`。
    let decision = crate::safety::gate_decision(path, "卸载残留");
    if !decision.is_safe() {
        let reason = decision
            .reason()
            .unwrap_or("路径未通过安全闸门")
            .to_string();
        crate::safety::log_deletion(path, "卸载残留", false, Some(&reason));
        return (false, reason);
    }

    // 回收站优先：残留判定是扫描时刻的名称启发式，误判即删用户数据，
    // 必须可挽回。回收站失败时保留文件并报错，绝不降级为直删（P0-3）。
    if crate::ops::move_to_trash(path) {
        crate::safety::log_deletion(path, "卸载残留", true, None);
        return (true, format!("已移入回收站: {}", path));
    }
    let msg = format!("移入回收站失败，已保留文件: {}", path);
    crate::safety::log_deletion(path, "卸载残留", false, Some(&msg));
    (false, msg)
}

/// 扫描注册表残留
///
/// 在以下位置搜索与应用名匹配的注册表键：
/// - HKCU\SOFTWARE\* — 用户级应用设置（无需管理员权限可删除）
/// - HKLM\SOFTWARE\* — 系统级应用设置（需要管理员权限）
/// - HKLM\SOFTWARE\WOW6432Node\* — 32 位应用设置
///
/// 匹配规则：键名折叠后与应用名变体精确相等（见 `is_residual_reg_key`）。
/// B 类共享容器不整棵删，改由版本化下钻（D-02）只删推得出版本号的单版本节点。
pub fn scan_registry_residual(
    app_name: &str,
    install_path: Option<&str>,
    publisher: Option<&str>,
) -> Vec<RegistryResidual> {
    let mut items = Vec::new();
    let name_lower = app_name.to_lowercase();

    let search_roots = [
        (r"HKCU\SOFTWARE", false),
        (r"HKLM\SOFTWARE", true),
        (r"HKLM\SOFTWARE\WOW6432Node", true),
    ];

    for (root, is_system) in &search_roots {
        // C-12/F-03 · 超时 + 退出码检查 + 非 UTF-8 输出保留；旧实现只判 Ok(out)。
        let Some(stdout) = checked_stdout("reg", &["query", *root], QUERY_TIMEOUT) else {
            continue;
        };
        for line in stdout.lines() {
            let line = line.trim();
            if !line.starts_with("HKEY") {
                continue;
            }
            let key_name = line.rsplit('\\').next().unwrap_or("");

            // 这里命中就直接 `reg delete <key> /f`，且 **/f 跳过确认并递归删除
            // 整个子树**，所以必须走严格匹配，绝不用双向子串 / 首词。
            if is_residual_reg_key(key_name, &name_lower) {
                let value_fingerprint = query_registry_value_fingerprint(line);
                let (mut deletable, mut reason) = if *is_system {
                    (false, "系统级注册表，需要管理员权限删除".to_string())
                } else {
                    (true, String::new())
                };
                if value_fingerprint.is_none() {
                    deletable = false;
                    reason = "无法取得注册表值快照，已禁止递归删除；请重新扫描".to_string();
                }

                items.push(RegistryResidual {
                    key_path: line.to_string(),
                    is_system: *is_system,
                    deletable,
                    reason,
                    value_fingerprint,
                });
            }
        }
    }

    // D-02 · 版本化下钻：B 类（JavaSoft / Microsoft 等共享容器）不能整棵删，
    // 但能推得出版本号的那一个叶子节点可以。版本证据来自安装方自填的
    // InstallLocation，归属明确；reg delete /f 的递归范围只剩单版本子树。
    // 用 reg query /s 枚举子树，version_scoped_subkey 只接受恰好一个无歧义命中。
    if let Some(version) = install_path.and_then(install_dir_version_token) {
        for (root, is_system) in &search_roots {
            let Some(stdout) = checked_stdout("reg", &["query", *root, "/s"], QUERY_TIMEOUT) else {
                continue;
            };
            let subkeys: Vec<String> = stdout
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("HKEY"))
                .map(|l| l.to_string())
                .collect();
            if let Some(target) = version_scoped_subkey(&subkeys, &version, app_name, publisher) {
                // version_scoped_subkey 内部已过 is_deletable_reg_path；这里把
                // 归一化分隔符还原成 reg.exe 需要的反斜杠。
                let key_path = target.replace('/', "\\");
                let value_fingerprint = query_registry_value_fingerprint(&key_path);
                let (mut deletable, mut reason) = if *is_system {
                    (false, "系统级注册表，需要管理员权限删除".to_string())
                } else {
                    (true, String::new())
                };
                if value_fingerprint.is_none() {
                    deletable = false;
                    reason = "无法取得注册表值快照，已禁止递归删除；请重新扫描".to_string();
                }
                items.push(RegistryResidual {
                    key_path,
                    is_system: *is_system,
                    deletable,
                    reason,
                    value_fingerprint,
                });
            }
        }
    }

    items
}

/// 扫描环境变量残留
///
/// 检查以下环境变量是否引用了应用的安装路径：
/// - 用户环境变量: HKCU\Environment
/// - 系统环境变量: HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment
///
/// 特别处理 Path 变量：分割为条目列表，找出引用应用路径的条目。
/// 其他变量（JAVA_HOME、PYTHON_HOME 等）：如果值引用应用路径，整个变量标记为可删除。
fn path_component_matches(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    haystack.split(['\\', '/']).any(|component| {
        let component = component.trim().trim_matches(['"', '\'']);
        component.eq_ignore_ascii_case(&needle)
    })
}

fn env_entry_below_install_path(entry: &str, install_path: &str) -> bool {
    let entry = entry.trim().trim_matches('"').trim_end_matches(['\\', '/']);
    let install = install_path
        .trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/']);
    if install.is_empty() {
        return false;
    }
    let entry = entry.replace('/', "\\");
    let install = install.replace('/', "\\");
    let entry = entry.to_ascii_lowercase();
    let install = install.to_ascii_lowercase();
    entry == install || entry.starts_with(&(install + "\\"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvEntryMatch {
    /// 位于 InstallLocation 之下，强归属；可按 HKCU/HKLM 权限决定能否清理。
    InstallRoot,
    /// 完整应用名组件 + 程序安装根，但与 InstallLocation 不一致。
    NameOnly,
    None,
}

fn classify_env_entry_match(
    entry: &str,
    install_path: Option<&str>,
    search_names: &[String],
) -> EnvEntryMatch {
    if let Some(install_path) = install_path.filter(|path| !path.trim().is_empty()) {
        if env_entry_below_install_path(entry, install_path) {
            return EnvEntryMatch::InstallRoot;
        }
    }
    let components: Vec<String> = entry
        .split(['\\', '/'])
        .map(|component| {
            component
                .trim()
                .trim_matches(['"', '\''])
                .to_ascii_lowercase()
        })
        .collect();
    // 名称回退要求完整目录组件位于程序安装根下，避免 AcmeOther、
    // ProgramData、任意 AppData 误命中。
    let under_program_root = components
        .iter()
        .any(|component| component == "program files" || component.starts_with("program files ("))
        || components
            .windows(3)
            .any(|window| window == ["appdata", "local", "programs"]);
    let name_matches = under_program_root
        && search_names
            .iter()
            .any(|name| path_component_matches(entry, name));
    if !name_matches {
        return EnvEntryMatch::None;
    }
    // 有 InstallLocation 时，调用方把 NameOnly 作为只读冲突；没有时沿用
    // 既有名称回退删除行为。
    EnvEntryMatch::NameOnly
}

fn scan_env_entry_matches_app(
    entry: &str,
    install_path: Option<&str>,
    search_names: &[String],
) -> bool {
    let matched = classify_env_entry_match(entry, install_path, search_names);
    if install_path
        .filter(|path| !path.trim().is_empty())
        .is_some()
    {
        matched == EnvEntryMatch::InstallRoot
    } else {
        matched != EnvEntryMatch::None
    }
}

fn partition_path_env_entries(
    value: &str,
    install_path: Option<&str>,
    search_names: &[String],
) -> (Vec<String>, Vec<String>) {
    let has_install_location = install_path
        .filter(|path| !path.trim().is_empty())
        .is_some();
    let mut strong = Vec::new();
    let mut review_only = Vec::new();
    for entry in value.split(';') {
        match classify_env_entry_match(entry, install_path, search_names) {
            EnvEntryMatch::InstallRoot => strong.push(entry.to_string()),
            EnvEntryMatch::NameOnly if has_install_location => review_only.push(entry.to_string()),
            EnvEntryMatch::NameOnly => strong.push(entry.to_string()),
            EnvEntryMatch::None => {}
        }
    }
    (strong, review_only)
}

pub fn scan_env_var_residual(app_name: &str, install_path: Option<&str>) -> Vec<EnvVarResidual> {
    let mut items = Vec::new();

    // 搜索名称用于匹配变量值中的路径关键词。
    // 不能用带首词提取的 generate_search_names：卸载 "Go" 时 "go" 会命中
    // `C:\Program Files\Google\Chrome\...`，把 Chrome 的 PATH 条目删掉。
    // display_name_variants 已带 MIN_MATCH_LEN，短名返回空表。
    let search_names = display_name_variants(app_name);
    if search_names.is_empty() {
        return items; // 应用名太短，无法安全匹配任何 PATH 条目
    }

    // D-15 · install_path 缺失（无 InstallLocation 的应用）不再直接 return：
    // 改用应用名变体回退匹配，否则这类应用的环境变量残留完全扫不到。

    let env_roots = [
        (r"HKCU\Environment", false),
        (
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            true,
        ),
    ];

    for (reg_key, is_system) in &env_roots {
        // C-12/F-03 · 超时 + 退出码检查 + 非 UTF-8 输出保留
        let Some(stdout) = checked_stdout("reg", &["query", *reg_key], QUERY_TIMEOUT) else {
            continue;
        };

        for line in stdout.lines() {
            let line = line.trim();
            if line.is_empty() || !line.contains("REG_") {
                continue;
            }

            // 解析环境变量名、实际 REG 类型和值
            if let Some((var_name, var_type, var_value)) = parse_env_var_line_with_type(line) {
                // Path 变量特殊处理：分割为条目
                if var_name.eq_ignore_ascii_case("Path") {
                    let (strong, review_only) =
                        partition_path_env_entries(&var_value, install_path, &search_names);

                    if !strong.is_empty() {
                        let (deletable, reason) = if *is_system {
                            (false, "系统级 PATH，需要管理员权限修改".to_string())
                        } else {
                            (true, String::new())
                        };
                        items.push(EnvVarResidual {
                            var_name: var_name.clone(),
                            current_value: var_value.clone(),
                            entries_to_remove: strong,
                            is_system: *is_system,
                            deletable,
                            reason,
                            value_type: Some(var_type.clone()),
                        });
                    }
                    if !review_only.is_empty() {
                        items.push(EnvVarResidual {
                            var_name: var_name.clone(),
                            current_value: var_value.clone(),
                            entries_to_remove: review_only,
                            is_system: *is_system,
                            deletable: false,
                            reason: if *is_system {
                                "系统级 PATH，且与 InstallLocation 不一致，需管理员和人工核对"
                                    .to_string()
                            } else {
                                "PATH 与 InstallLocation 不一致；仅发现同名安装目录，需人工核对，暂不直接删除"
                                    .to_string()
                            },
                            value_type: Some(var_type.clone()),
                        });
                    }
                } else {
                    // 非 Path 变量：检查值是否引用应用路径
                    let references_app =
                        scan_env_entry_matches_app(&var_value, install_path, &search_names);

                    if references_app {
                        let (deletable, reason) = if *is_system {
                            (false, "系统级环境变量，需要管理员权限修改".to_string())
                        } else {
                            (true, String::new())
                        };
                        items.push(EnvVarResidual {
                            var_name: var_name.clone(),
                            current_value: var_value.clone(),
                            entries_to_remove: vec![var_value.clone()],
                            is_system: *is_system,
                            deletable,
                            reason,
                            value_type: Some(var_type.clone()),
                        });
                    }
                }
            }
        }
    }

    items
}

/// 解析环境变量注册表行，同时保留实际 REG 类型。
///
/// 格式: `"    JAVA_HOME    REG_SZ    C:\Program Files\Java\jdk1.8.0_291"`。
/// 空数据也允许返回；调用方按变量语义决定是否忽略。
fn parse_env_var_line_with_type(line: &str) -> Option<(String, String, String)> {
    let value = parse_reg_value_line_strict(line.trim())?;
    if value.name.is_empty() {
        None
    } else {
        Some((value.name, value.value_type, value.data))
    }
}

/// 删除注册表残留键
///
/// 使用 `reg delete <key> /f` 静默删除。
/// HKLM 下的键需要管理员权限，会返回失败信息。
struct ProductionRegistryDelete;

impl RegistryDeleteTransport for ProductionRegistryDelete {
    fn query(&mut self, key_path: &str) -> RegCommandResult {
        reg_command_result(command_output_checked(
            "reg",
            &["query", key_path, "/s"],
            QUERY_TIMEOUT,
        ))
    }

    fn backup(&mut self, key_path: &str) -> bool {
        #[cfg(target_os = "windows")]
        {
            crate::platform::windows_backup::backup_registry_key(
                key_path,
                "uninstall-residual-before-delete",
            )
            .is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            // 非 Windows 上不存在可验证的 reg export/import。即使调用方手工
            // 传入快照，也不能假装备份成功并执行删除。
            let _ = key_path;
            false
        }
    }

    fn delete(&mut self, key_path: &str) -> RegCommandResult {
        reg_command_result(command_output_checked(
            "reg",
            &["delete", key_path, "/f"],
            ACTION_TIMEOUT,
        ))
    }
}

/// 旧入口没有扫描快照，一律 fail-closed。保留函数仅为兼容旧调用方/测试；
/// 当前扫描项请调用 [`delete_registry_residual_with_snapshot`]。
pub fn delete_registry_residual(key_path: &str) -> (bool, String) {
    delete_registry_residual_with_snapshot(key_path, None)
}

/// 删除携带扫描指纹的注册表残留。查询、备份、再次核对、删除全部通过
/// [`RegistryDeleteTransport`]，失败时不会进入下一步。
pub fn delete_registry_residual_with_snapshot(
    key_path: &str,
    value_fingerprint: Option<&str>,
) -> (bool, String) {
    // 本入口已持有读守卫，直接调用无准入的纯编排，不能再调会重复取读锁的
    // with_transport：等待写锁的读者可能被 RwLock 写者优先策略卡死。
    let _admission = match registry_admission_for_deletion(key_path, value_fingerprint) {
        Ok(guard) => guard,
        Err(reason) => return (false, reason),
    };
    let mut transport = ProductionRegistryDelete;
    super::residual_match::delete_registry_residual_with_transport(
        key_path,
        value_fingerprint,
        &mut transport,
    )
}

pub fn delete_registry_residual_with_transport<T: RegistryDeleteTransport>(
    key_path: &str,
    value_fingerprint: Option<&str>,
    transport: &mut T,
) -> (bool, String) {
    // 可注入 transport 与生产入口使用同一生命周期闸门；守卫存活到两次查询、
    // 备份、备份后复查和 delete 全部结束。
    let _admission = match registry_admission_for_deletion(key_path, value_fingerprint) {
        Ok(guard) => guard,
        Err(reason) => return (false, reason),
    };
    super::residual_match::delete_registry_residual_with_transport(
        key_path,
        value_fingerprint,
        transport,
    )
}

/// 清理环境变量残留
///
/// 对于 Path 变量：移除引用应用路径的条目，保留其他条目。
/// 对于独立变量（JAVA_HOME 等）：删除整个变量。
///
/// 修改后广播 WM_SETTINGCHANGE 通知其他应用更新环境变量。
struct ProductionEnvCleanup;

impl EnvCleanupTransport for ProductionEnvCleanup {
    fn query(&mut self, reg_key: &str) -> RegCommandResult {
        reg_command_result(command_output_checked(
            "reg",
            &["query", reg_key],
            QUERY_TIMEOUT,
        ))
    }

    fn backup(&mut self, reg_key: &str) -> bool {
        #[cfg(target_os = "windows")]
        {
            crate::platform::windows_backup::backup_registry_key(
                reg_key,
                "uninstall-env-before-delete",
            )
            .is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = reg_key;
            false
        }
    }

    fn set_path(
        &mut self,
        reg_key: &str,
        var_name: &str,
        value_type: &str,
        value: &str,
    ) -> RegCommandResult {
        reg_command_result(command_output_checked(
            "reg",
            &[
                "add", reg_key, "/v", var_name, "/t", value_type, "/d", value, "/f",
            ],
            ACTION_TIMEOUT,
        ))
    }

    fn delete_value(&mut self, reg_key: &str, var_name: &str) -> RegCommandResult {
        reg_command_result(command_output_checked(
            "reg",
            &["delete", reg_key, "/v", var_name, "/f"],
            ACTION_TIMEOUT,
        ))
    }
}

/// 清理环境变量残留。旧 IPC 若缺少 `value_type`，会在写之前 fail-closed。
pub fn clean_env_var_residual(residual: &EnvVarResidual) -> (bool, String) {
    let reg_key = if residual.is_system {
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment"
    } else {
        r"HKCU\Environment"
    };
    let mut transport = ProductionEnvCleanup;
    let (ok, message) = {
        // 与注册表相同：持锁直接进入纯编排，避免包装层重复获取读锁。
        let _admission = match env_admission_for_deletion(residual) {
            Ok(guard) => guard,
            Err(reason) => return (false, reason),
        };
        super::residual_match::clean_env_var_with_transport(residual, reg_key, &mut transport)
    };
    // 广播不是删除步骤，放到生命周期守卫释放之后，避免无意义延长写锁等待。
    if ok && !message.contains("已不存在") && !message.contains("无需修改") {
        broadcast_env_change();
    }
    (ok, message)
}

/// 可注入的环境变量清理入口，供 macOS 上的行为测试验证失败编排。
pub fn clean_env_var_residual_with_transport<T: EnvCleanupTransport>(
    residual: &EnvVarResidual,
    transport: &mut T,
) -> (bool, String) {
    let reg_key = if residual.is_system {
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment"
    } else {
        r"HKCU\Environment"
    };
    let _admission = match env_admission_for_deletion(residual) {
        Ok(guard) => guard,
        Err(reason) => return (false, reason),
    };
    super::residual_match::clean_env_var_with_transport(residual, reg_key, transport)
}

/// 广播环境变量变更通知
///
/// 通过 PowerShell 广播 WM_SETTINGCHANGE 消息，
/// 让其他运行中的应用感知到环境变量已更新。
fn broadcast_env_change() {
    let ps_cmd = r#"
        Add-Type -Namespace Win32 -Name NativeMethods -MemberDefinition @"
        [System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Auto)]
        public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);
"@
        $HWND_BROADCAST = [IntPtr]0xffff
        $WM_SETTINGCHANGE = 0x1A
        $result = [IntPtr]::Zero
        [Win32.NativeMethods]::SendMessageTimeout($HWND_BROADCAST, $WM_SETTINGCHANGE, [IntPtr]::Zero, "Environment", 2, 5000, [ref]$result) | Out-Null
"#;

    // C-12 · 广播只是通知，同样走带超时 + 退出码检查的统一执行器
    let _ = checked_run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_cmd],
        QUERY_TIMEOUT,
    );
}

/// 执行干净卸载（只卸载 + 扫描残留，不自动清理）
///
/// 完整流程：
/// 1. 运行应用自带的卸载程序
/// 2. 扫描注册表残留（不删除）
/// 3. 扫描环境变量残留（不删除）
/// 4. 扫描文件系统残留（不删除）
///
/// **用户选择权**：本函数只扫描残留，不自动清理。
/// 残留信息返回给调用方，由 UI 呈现给用户，
/// 用户确认后调用 `clean_all_residuals` 执行清理。
///
/// 返回 (卸载是否成功, 详细信息, 残留扫描结果)
pub fn clean_uninstall(
    uninstall_path: &str,
    app_name: &str,
    install_path: Option<&str>,
) -> (bool, String, UninstallResidual) {
    // 旧入口没有 publisher/扫描快照；这里不得根据 path 或名称伪造 expected。
    clean_uninstall_with_details(uninstall_path, app_name, install_path, None, None)
}

/// 仅补 publisher、不带卸载快照的兼容变体。
pub fn clean_uninstall_with_publisher(
    uninstall_path: &str,
    app_name: &str,
    install_path: Option<&str>,
    publisher: Option<&str>,
) -> (bool, String, UninstallResidual) {
    clean_uninstall_with_details(uninstall_path, app_name, install_path, publisher, None)
}

/// GUI/调用方持有扫描项时使用：卸载前复核 expected，并把 publisher 用于
/// 版本化残留归属判断。`expected=None` 时与旧 [`clean_uninstall`] 完全相同。
pub fn clean_uninstall_with_details(
    uninstall_path: &str,
    app_name: &str,
    install_path: Option<&str>,
    publisher: Option<&str>,
    expected: Option<&WindowsAppInfo>,
) -> (bool, String, UninstallResidual) {
    // 公开入口只领取一次 token，并把它贯穿本轮；内部不得再次 begin。
    let token = begin_residual_admission_round();
    clean_uninstall_with_details_with(
        token,
        uninstall_path,
        app_name,
        install_path,
        publisher,
        expected,
        uninstall_app_with_snapshot_detailed,
        confirm_uninstall_completed,
        scan_registry_residual,
        scan_env_var_residual,
        scan_filesystem_residual,
    )
}

/// 卸载轮次的可注入编排。测试可验证入口失效、成功后重新登记以及失败时
/// 不登记，而不执行卸载器、reg、PowerShell 或真实删除。
#[allow(clippy::too_many_arguments)]
fn clean_uninstall_with_details_with<FUninstall, FConfirm, FReg, FEnv, FFs>(
    token: ResidualRoundToken,
    uninstall_path: &str,
    app_name: &str,
    install_path: Option<&str>,
    publisher: Option<&str>,
    expected: Option<&WindowsAppInfo>,
    run_uninstall: FUninstall,
    confirm_uninstall: FConfirm,
    mut scan_registry: FReg,
    mut scan_env: FEnv,
    mut scan_fs: FFs,
) -> (bool, String, UninstallResidual)
where
    FUninstall: FnOnce(&str, Option<&WindowsAppInfo>) -> (bool, String, bool),
    FConfirm: FnOnce(&WindowsAppInfo, bool) -> Result<(), String>,
    FReg: FnMut(&str, Option<&str>, Option<&str>) -> Vec<RegistryResidual>,
    FEnv: FnMut(&str, Option<&str>) -> Vec<EnvVarResidual>,
    FFs: FnMut(&str) -> Vec<FilesystemResidual>,
{
    // token 已由公开入口/测试编排领取；即使中途提前返回，旧授权也已在
    // begin 时清空。末尾的 revoke/remember 会再次核对 generation。
    if let Some(expected) = expected {
        if let Err(error) =
            super::windows_identity::uninstall_path_matches_app(uninstall_path, expected)
        {
            let residual = UninstallResidual {
                registry: Vec::new(),
                env_vars: Vec::new(),
                filesystem: Vec::new(),
            };
            return (false, error, residual);
        }
        if !app_name.trim().is_empty() && app_name.trim() != expected.name.trim() {
            let residual = UninstallResidual {
                registry: Vec::new(),
                env_vars: Vec::new(),
                filesystem: Vec::new(),
            };
            return (
                false,
                "app_name 与卸载快照不一致，已阻止卸载和残留扫描".to_string(),
                residual,
            );
        }
        if let (Some(requested), Some(expected_location)) =
            (install_path, expected.install_location.as_deref())
        {
            if requested.trim().replace('/', "\\") != expected_location.trim().replace('/', "\\") {
                let residual = UninstallResidual {
                    registry: Vec::new(),
                    env_vars: Vec::new(),
                    filesystem: Vec::new(),
                };
                return (
                    false,
                    "install_path 与卸载快照不一致，已阻止卸载和残留扫描".to_string(),
                    residual,
                );
            }
        }
    }
    let publisher = publisher.or_else(|| expected.and_then(|app| app.publisher.as_deref()));
    let mut residual = UninstallResidual {
        registry: Vec::new(),
        env_vars: Vec::new(),
        filesystem: Vec::new(),
    };

    // D-14 · ops 侧对 UWP 传进来的 app_name 恒为空（路径是 uwp: 前缀，
    // key_name 取 ""），必须从包全名推回可用名；否则三个 scan_*_residual
    // 会在 name_lower.is_empty() 处静默返回空，残留扫描等于没做。
    let derived_name = if app_name.trim().is_empty() {
        derive_app_name_from_path(uninstall_path)
    } else {
        None
    };
    let app_name = match &derived_name {
        Some(name) => name.as_str(),
        None => app_name,
    };
    if app_name.is_empty() {
        let msg = format!(
            "无法从卸载路径 {} 推导应用名，残留扫描已跳过（不是「没有残留」）",
            uninstall_path
        );
        crate::logger::warn(&msg);
        return (false, msg, residual);
    }

    crate::logger::info(&format!(
        "开始干净卸载: {} (路径: {}, 安装位置: {})",
        app_name,
        uninstall_path,
        install_path.unwrap_or("未知")
    ));

    // 1. 运行卸载程序
    crate::logger::info("步骤 1/4: 运行卸载程序");
    let (mut uninstall_ok, mut uninstall_msg, needs_restart) =
        run_uninstall(uninstall_path, expected);
    if uninstall_ok {
        crate::logger::info(&format!("卸载程序执行成功: {}", uninstall_msg));
    } else {
        crate::logger::warn(&format!("卸载程序执行失败: {}", uninstall_msg));
    }

    // 无论卸载程序是否成功，都扫描残留
    // （有些卸载程序会失败但仍然删除了大部分文件）

    // 2. 扫描注册表残留（只扫描，不删除）
    crate::logger::info("步骤 2/4: 扫描注册表残留");
    residual.registry = scan_registry(app_name, install_path, publisher);
    let reg_count = residual.registry.len();
    if reg_count > 0 {
        crate::logger::info(&format!(
            "发现 {} 个注册表残留项 (可删除 {} 个, 需管理员 {} 个)",
            reg_count,
            residual.registry.iter().filter(|r| r.deletable).count(),
            residual.registry.iter().filter(|r| !r.deletable).count()
        ));
    }

    // 3. 扫描环境变量残留（只扫描，不删除）
    crate::logger::info("步骤 3/4: 扫描环境变量残留");
    residual.env_vars = scan_env(app_name, install_path);
    let env_count = residual.env_vars.len();
    if env_count > 0 {
        crate::logger::info(&format!(
            "发现 {} 个环境变量残留项 (可删除 {} 个, 需管理员 {} 个)",
            env_count,
            residual.env_vars.iter().filter(|e| e.deletable).count(),
            residual.env_vars.iter().filter(|e| !e.deletable).count()
        ));
    }

    // 4. 扫描文件系统残留（只扫描，不删除）
    crate::logger::info("步骤 4/4: 扫描文件系统残留");
    residual.filesystem = scan_fs(app_name);
    let fs_count = residual.filesystem.len();
    if fs_count > 0 {
        let fs_size: u64 = residual.filesystem.iter().map(|f| f.size).sum();
        crate::logger::info(&format!(
            "发现 {} 个文件系统残留项, 总计 {}",
            fs_count,
            super::format_size(fs_size)
        ));
    }

    if !uninstall_ok {
        disable_residual_cleanup_after_failed_uninstall(token, &mut residual, &uninstall_msg);
    } else if let Some(expected) = expected {
        if let Err(reason) = confirm_uninstall(expected, needs_restart) {
            // 退出码 0 不等于目标已消失。调用方必须看到 failed/blocked，
            // 不能仍显示“卸载成功，可清理残留”。
            uninstall_ok = false;
            uninstall_msg = reason.clone();
            disable_residual_cleanup_after_failed_uninstall(token, &mut residual, &reason);
        }
    } else {
        disable_residual_cleanup_after_failed_uninstall(
            token,
            &mut residual,
            "缺少扫描时的应用身份，无法确认卸载完成",
        );
    }
    remember_residual_admissions(token, &residual);

    // 不自动清理！返回残留信息让用户决定
    let summary = format!(
        "{} | 残留扫描: 注册表 {} 项, 环境变量 {} 项, 文件 {} 项 (等待用户确认清理)",
        uninstall_msg, reg_count, env_count, fs_count
    );

    crate::logger::info(&format!(
        "干净卸载完成: 卸载={}, 残留 {} 项 (可删除 {} 项)",
        if uninstall_ok { "成功" } else { "失败" },
        residual.total_count(),
        residual.deletable_count()
    ));

    (uninstall_ok, summary, residual)
}

/// 清理所有可删除的残留（用户确认后调用）
///
/// 遍历残留列表，删除所有标记为 deletable=true 的项目。
/// 需要管理员权限的项（deletable=false）会被跳过。
///
/// 返回 (注册表已清理数, 环境变量已清理数, 文件系统已清理数)
pub fn clean_all_residuals(residual: &UninstallResidual) -> (usize, usize, usize) {
    clean_all_residuals_with(
        residual,
        |key_path, fingerprint| {
            delete_registry_residual_with_snapshot(key_path, fingerprint.as_deref())
        },
        clean_env_var_residual,
        delete_filesystem_residual,
    )
}

/// 批量清理的可注入编排。三个闭包分别是带闸门的注册表/环境变量/文件系统
/// 出口；测试可在不启动真实命令的情况下验证可删标志与成功计数。
pub fn clean_all_residuals_with<FReg, FEnv, FFs>(
    residual: &UninstallResidual,
    mut clean_registry: FReg,
    mut clean_env: FEnv,
    mut clean_fs: FFs,
) -> (usize, usize, usize)
where
    FReg: FnMut(&str, &Option<String>) -> (bool, String),
    FEnv: FnMut(&EnvVarResidual) -> (bool, String),
    FFs: FnMut(&str) -> (bool, String),
{
    crate::logger::info(&format!(
        "开始清理残留: 注册表 {} 项, 环境变量 {} 项, 文件 {} 项",
        residual.registry.len(),
        residual.env_vars.len(),
        residual.filesystem.len()
    ));

    // 1. 清理注册表残留
    let mut reg_cleaned = 0;
    for reg in &residual.registry {
        if reg.deletable {
            crate::logger::info(&format!("删除注册表键: {}", reg.key_path));
            let (ok, msg) = clean_registry(&reg.key_path, &reg.value_fingerprint);
            if ok {
                reg_cleaned += 1;
                crate::logger::info(&format!("注册表键已删除: {}", reg.key_path));
            } else {
                crate::logger::warn(&format!("注册表键删除失败: {}", msg));
            }
        } else {
            crate::logger::warn(&format!("跳过注册表键（需管理员权限）: {}", reg.key_path));
        }
    }

    // 2. 清理环境变量残留
    let mut env_cleaned = 0;
    for env in &residual.env_vars {
        if env.deletable {
            crate::logger::info(&format!("清理环境变量: {}", env.var_name));
            let (ok, msg) = clean_env(env);
            if ok {
                env_cleaned += 1;
                crate::logger::info(&format!("环境变量已清理: {} ({})", env.var_name, msg));
            } else {
                crate::logger::warn(&format!("环境变量清理失败: {} ({})", env.var_name, msg));
            }
        } else {
            crate::logger::warn(&format!("跳过环境变量（需管理员权限）: {}", env.var_name));
        }
    }

    // 3. 清理文件系统残留
    let mut fs_cleaned = 0;
    for fs in &residual.filesystem {
        if fs.deletable {
            crate::logger::info(&format!(
                "删除文件系统残留: {} ({})",
                fs.path,
                super::format_size(fs.size)
            ));
            let (ok, msg) = clean_fs(&fs.path);
            if ok {
                fs_cleaned += 1;
                crate::logger::info(&format!("文件系统残留已删除: {}", msg));
            } else {
                crate::logger::warn(&format!("文件系统残留删除失败: {}", msg));
            }
        } else {
            crate::logger::warn(&format!("跳过文件系统残留（{}）: {}", fs.reason, fs.path));
        }
    }

    crate::logger::info(&format!(
        "残留清理完成: 注册表 {}/{} 项, 环境变量 {}/{} 项, 文件 {}/{} 项",
        reg_cleaned,
        residual.registry.len(),
        env_cleaned,
        residual.env_vars.len(),
        fs_cleaned,
        residual.filesystem.len()
    ));

    (reg_cleaned, env_cleaned, fs_cleaned)
}

/// 已安装应用的同名数据只能只读展示，不能进入卸载残留删除准入。
fn disable_installed_app_residuals(token: ResidualRoundToken, residuals: &mut [UninstallResidual]) {
    for residual in residuals {
        disable_residual_cleanup_after_failed_uninstall(
            token,
            residual,
            "应用仍安装，尚未确认卸载成功",
        );
    }
}

/// CORE-U01 · 只读盘点当前仍安装应用可能相关的数据。
/// 不运行卸载程序、不删除任何东西；所有项均不可作为“卸载残留”直接清理。
pub fn scan_installed_residuals() -> Vec<UninstallResidual> {
    // 必须在 get_installed_apps/reg query 之前领取 token；begin 已清空旧表，
    // 不能等枚举结束后只撤销本轮看到的键。公开入口不得重复 begin。
    let token = begin_residual_admission_round();
    scan_installed_residuals_with(
        token,
        get_installed_apps,
        scan_registry_residual,
        scan_env_var_residual,
        scan_filesystem_residual,
    )
}

/// 完整盘点的可注入编排；测试用闭包证明失效发生在应用枚举之前，且无需
/// 启动 reg/PowerShell。生产入口始终绑定真实扫描函数。
fn scan_installed_residuals_with<FApps, FReg, FEnv, FFs>(
    token: ResidualRoundToken,
    enumerate_apps: FApps,
    mut scan_registry: FReg,
    mut scan_env: FEnv,
    mut scan_fs: FFs,
) -> Vec<UninstallResidual>
where
    FApps: FnOnce() -> Vec<WindowsAppInfo>,
    FReg: FnMut(&str, Option<&str>, Option<&str>) -> Vec<RegistryResidual>,
    FEnv: FnMut(&str, Option<&str>) -> Vec<EnvVarResidual>,
    FFs: FnMut(&str) -> Vec<FilesystemResidual>,
{
    // token 在枚举前由公开入口或测试编排领取，此处不得再次递增 generation。
    let mut residuals = enumerate_apps()
        .iter()
        .filter(|app| !app.name.trim().is_empty())
        .map(|app| UninstallResidual {
            registry: scan_registry(
                &app.name,
                app.install_location.as_deref(),
                app.publisher.as_deref(),
            ),
            env_vars: scan_env(&app.name, app.install_location.as_deref()),
            filesystem: scan_fs(&app.name),
        })
        .filter(|r| !r.is_empty())
        .collect::<Vec<_>>();
    // 这些应用仍安装在系统中。名称匹配到的 AppData / 注册表 / 环境变量
    // 可能正是正在使用的配置，不能因用户传了 --yes 就当作“卸载残留”。
    disable_installed_app_residuals(token, &mut residuals);
    residuals
}

/// D-01 · 「清理选中残留」的公开入口（ops 侧在 `clean_uninstall` 之后调用）。
/// 返回 (成功, 失败, 跳过) 三个计数。
///
/// 派发与计数逻辑刻意放在无 cfg 的 `residual_match::clean_selected_residuals_with`，
/// 开发机上的行为测试能真跑整条链（见 residual_match.rs 的 `d01_*` 用例：
/// 把派发核心改成不调用 exec 或不派发可删项，用例必红）。这里只是把三个
/// 带闸门的真实删除函数注入进去，不再把约 600 行删除链留成死代码。
pub fn clean_selected_residuals(residuals: &[UninstallResidual]) -> (usize, usize, usize) {
    clean_selected_residuals_detailed(residuals).0
}

/// 与批量计数共用派发顺序，同时返回每个失败项的稳定标识和真实原因。
pub fn clean_selected_residuals_detailed(
    residuals: &[UninstallResidual],
) -> ((usize, usize, usize), Vec<(String, String)>) {
    super::residual_match::clean_selected_residuals_detailed(residuals, |action| {
        let (ok, message) = match action {
            ResidualAction::Registry(key_path) => delete_registry_residual(&key_path),
            ResidualAction::RegistrySnapshot {
                key_path,
                value_fingerprint,
            } => delete_registry_residual_with_snapshot(&key_path, value_fingerprint.as_deref()),
            ResidualAction::EnvVar(env) => clean_env_var_residual(&env),
            ResidualAction::Filesystem(path) => delete_filesystem_residual(&path),
        };
        if ok {
            Ok(())
        } else {
            Err(message)
        }
    })
}

#[cfg(test)]
mod tests {
    // 这两个只在测试里直接调用（生产路径统一走 check_protection）
    use crate::scanner::win_protection::{is_critical_system_app, is_security_app};

    use super::*;

    #[test]
    fn msi_uninstall_parser_accepts_only_one_exact_product_code() {
        const A: &str = "{11111111-2222-3333-4444-555555555555}";
        const B: &str = "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}";
        assert_eq!(
            parse_msi_uninstall_product_code(&format!("msiexec /x {A}")).as_deref(),
            Some(A)
        );
        assert_eq!(
            parse_msi_uninstall_product_code(&format!(
                r#""C:\Windows\System32\msiexec.exe" /X{A}"#
            ))
            .as_deref(),
            Some(A)
        );
        for accepted in [
            format!("MsiExec.exe /x {A} /qn /norestart"),
            format!("msiexec /I{A}"),
            format!("msiexec /i {A} /quiet"),
        ] {
            assert_eq!(
                parse_msi_uninstall_product_code(&accepted).as_deref(),
                Some(A),
                "{accepted}"
            );
        }
        for rejected in [
            format!("msiexec /x {A} {B}"),
            format!("msiexec /x {A} PROPERTY=value"),
            format!("cmd.exe /c msiexec /x {A}"),
            format!("msiexec /x {A} & del /q C:\\Windows"),
            format!("msiexec /x {}", A.to_ascii_lowercase().replace('{', "")),
            "msiexec /x not-a-guid".to_string(),
        ] {
            assert_eq!(
                parse_msi_uninstall_product_code(&rejected),
                None,
                "{rejected}"
            );
        }
    }

    static RESIDUAL_ADMISSION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static RESIDUAL_FIXTURE_SEQ: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    fn residual_fixture_dir(tag: &str) -> PathBuf {
        let seq = RESIDUAL_FIXTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("maclean-{tag}-{}-{seq}", std::process::id()))
    }

    struct BrowserFixture(PathBuf);

    impl BrowserFixture {
        fn new() -> Self {
            let seq = RESIDUAL_FIXTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "maclean-browser-cache-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, rel: &str) -> PathBuf {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, b"cache-fixture").unwrap();
            path
        }
    }

    impl Drop for BrowserFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn browser_cache_scan_includes_deep_profiles_and_excludes_profile_data() {
        let f = BrowserFixture::new();
        let local = f.0.join("Local");
        let roaming = f.0.join("Roaming");
        let chrome_a = f.write("Local/Google/Chrome/User Data/Default/Cache/Cache_Data/data_0");
        let chrome_b = f.write("Local/Google/Chrome/User Data/Profile 1/Code Cache/js/1_0");
        let chrome_gpu = f.write("Local/Google/Chrome/User Data/Default/GPUCache/data_1");
        let edge = f.write("Local/Microsoft/Edge/User Data/Default/Cache/Cache_Data/data_0");
        let brave =
            f.write("Local/BraveSoftware/Brave-Browser/User Data/Profile 2/DawnCache/data_0");
        let firefox =
            f.write("Local/Mozilla/Firefox/Profiles/abc.default-release/cache2/entries/ABC");

        // 这些文件位于 profile 或非缓存目录，任何一个成为扫描项都可能泄露/破坏登录态。
        for rel in [
            "Local/Google/Chrome/User Data/Default/Cookies",
            "Local/Google/Chrome/User Data/Default/Login Data",
            "Local/Google/Chrome/User Data/Default/History",
            "Local/Google/Chrome/User Data/Default/Bookmarks",
            "Local/Google/Chrome/User Data/Default/Local Storage/leveldb/0001.log",
            "Local/Google/Chrome/User Data/Default/Extensions/fake/1/manifest.json",
            "Local/Google/Chrome/User DataEvil/Default/Cache/Cache_Data/evil",
            "Local/Microsoft/Edge/User Data/Default/Login Data",
            "Roaming/Mozilla/Firefox/Profiles/abc.default-release/places.sqlite",
            "Roaming/Mozilla/Firefox/Profiles/abc.default-release/logins.json",
        ] {
            f.write(rel);
        }

        let mut items = scan_browser_caches(&local, &roaming);
        admit_windows_filesystem_items(&mut items);
        assert!(
            items.iter().all(|item| item.deletable),
            "浏览器缓存必须通过扫描后安全准入，避免扫得到删不掉: {:?}",
            items
                .iter()
                .filter(|i| !i.deletable)
                .map(|i| (&i.path, &i.undeletable_reason))
                .collect::<Vec<_>>()
        );
        let paths: HashSet<String> = items.iter().map(|i| i.path.clone()).collect();
        let firefox_root = firefox.parent().unwrap().parent().unwrap();
        for expected in [
            chrome_a.parent().unwrap(),
            chrome_b.parent().unwrap(),
            chrome_gpu.parent().unwrap(),
            edge.parent().unwrap(),
            brave.parent().unwrap(),
            firefox_root,
        ] {
            assert!(
                paths.iter().any(|p| Path::new(p) == expected),
                "应发现精确缓存目录 {}，实际 {:?}",
                expected.display(),
                paths
            );
        }
        for item in &items {
            let lower = item.path.to_ascii_lowercase();
            assert!(!lower.contains("user dataevil"), "相似 User Data 不得扫描");
            assert!(!lower.ends_with("\\profiles") && !lower.ends_with("/profiles"));
            assert!(!lower.ends_with("default"), "不能把整个 profile 当缓存");
            assert!(item.deletable && item.recommend == Recommend::CacheOnly);
        }
        assert_eq!(paths.len(), items.len(), "同一缓存路径不得重复");
    }

    #[test]
    fn browser_cache_scan_does_not_follow_cache_root_symlink() {
        let f = BrowserFixture::new();
        let local = f.0.join("Local");
        let roaming = f.0.join("Roaming");
        let outside = f.write("outside/keep.bin");
        let cache = local.join("Google/Chrome/User Data/Default/Cache/Cache_Data");
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.parent().unwrap(), &cache).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(outside.parent().unwrap(), &cache).unwrap();

        let items = scan_browser_caches(&local, &roaming);
        assert!(items.is_empty(), "链接/重解析缓存根必须跳过: {:?}", items);
        assert!(outside.exists(), "链接目标不得被扫描或删除");
    }

    fn sample_residual(fs_path: &str) -> UninstallResidual {
        UninstallResidual {
            registry: vec![RegistryResidual {
                key_path: r"HKCU\SOFTWARE\Acme".into(),
                is_system: false,
                deletable: true,
                reason: String::new(),
                value_fingerprint: Some("snapshot".into()),
            }],
            env_vars: vec![EnvVarResidual {
                var_name: "ACME_HOME".into(),
                current_value: r"C:\Acme".into(),
                entries_to_remove: Vec::new(),
                is_system: false,
                deletable: true,
                reason: String::new(),
                value_type: Some("REG_SZ".into()),
            }],
            filesystem: vec![FilesystemResidual {
                path: fs_path.into(),
                size: 1,
                deletable: true,
                reason: String::new(),
            }],
        }
    }

    #[cfg(feature = "e2e-fixtures")]
    #[test]
    fn e2e_fixture_admission_rejects_outside_and_sibling_subtrees() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut residual = sample_residual(r"C:\fixture\cache");
        residual.registry[0].key_path =
            r"HKEY_CURRENT_USER\SOFTWARE\MacLeanE2E_1_abc\Product".into();
        // 规范化保留完整 hive 全称并小写其余组件；全称/缩写和大小写均须通过。
        let admitted =
            e2e_registry_fixture_within_prefix(&residual, r"HKCU\SOFTWARE\MacLeanE2E_1_abc");
        assert!(admitted.is_ok(), "合法 HKCU 夹具被误拒: {admitted:?}");
        residual.registry[0].key_path = r"HKCU\software\macleane2e_1_ABC\Product\Child".into();
        assert!(e2e_registry_fixture_within_prefix(
            &residual,
            r"HKEY_CURRENT_USER\Software\MacLeanE2E_1_abc"
        )
        .is_ok());

        residual.registry[0].key_path =
            r"HKEY_CURRENT_USER\SOFTWARE\MacLeanE2E_1_abc\Product".into();
        let rejected =
            e2e_registry_fixture_within_prefix(&residual, r"HKCU\SOFTWARE\MacLeanE2E_1_ab");
        assert!(rejected.is_err(), "兄弟前缀不能覆盖目标键");
        let arbitrary = e2e_registry_fixture_within_prefix(&residual, r"HKCU\SOFTWARE");
        assert!(arbitrary.is_err(), "不能把任意 SOFTWARE 子树作为夹具");
        residual.registry[0].key_path = r"HKCU\SOFTWARE\OtherVendor\Product".into();
        assert!(
            e2e_registry_fixture_within_prefix(&residual, r"HKCU\SOFTWARE\MacLeanE2E_1_abc")
                .is_err()
        );

        let wow_root = r"HKCU\SOFTWARE\WOW6432Node\MacLeanE2E_1_abc";
        residual.registry[0].key_path = format!(r"{wow_root}\Product");
        assert!(
            e2e_registry_fixture_within_prefix(&residual, wow_root).is_ok(),
            "独立的唯一 WOW6432Node 测试子树应可用于 E2E"
        );
        assert!(
            e2e_registry_fixture_within_prefix(&residual, r"HKCU\SOFTWARE\WOW6432Node").is_err(),
            "不能把整个 WOW6432Node 作为测试前缀"
        );
        residual.registry[0].key_path = r"HKCU\SOFTWARE\WOW6432Node\OtherVendor\Product".into();
        assert!(e2e_registry_fixture_within_prefix(&residual, wow_root).is_err());
        residual.registry[0].key_path = r"HKLM\SOFTWARE\MacLeanE2E_1_abc\Product".into();
        assert!(
            e2e_registry_fixture_within_prefix(&residual, r"HKLM\SOFTWARE\MacLeanE2E_1_abc")
                .is_err()
        );
    }

    #[test]
    fn failed_uninstall_marks_every_residual_non_deletable() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut residual = sample_residual(r"C:\Users\tester\AppData\Local\Acme");
        let token = begin_residual_admission_round();
        disable_residual_cleanup_after_failed_uninstall(token, &mut residual, "UAC 已取消");
        assert!(residual.registry.iter().all(|item| !item.deletable));
        assert!(residual.env_vars.iter().all(|item| !item.deletable));
        assert!(residual.filesystem.iter().all(|item| !item.deletable));
        assert!(residual
            .filesystem
            .iter()
            .all(|item| item.reason.contains("UAC 已取消")));
    }

    #[test]
    fn failed_uninstall_revokes_old_admissions_even_if_ipc_forges_deletable() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fs_dir = residual_fixture_dir("revoke-admission");
        let _ = std::fs::remove_dir_all(&fs_dir);
        std::fs::create_dir_all(&fs_dir).unwrap();
        let fs_path = fs_dir.to_string_lossy().into_owned();
        let mut residual = sample_residual(&fs_path);
        let token = begin_residual_admission_round();
        remember_residual_admissions(token, &residual);
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_ok());
        assert!(admit_env_residual(&residual.env_vars[0]).is_ok());
        admit_fs_residual(&fs_path).unwrap();

        disable_residual_cleanup_after_failed_uninstall(token, &mut residual, "卸载仍待重启");
        // 模拟恶意/陈旧客户端把 false 改回 true；授权已撤销，不能恢复删除资格。
        for item in &mut residual.registry {
            item.deletable = true;
        }
        for item in &mut residual.env_vars {
            item.deletable = true;
        }
        for item in &mut residual.filesystem {
            item.deletable = true;
        }
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err());
        assert!(admit_env_residual(&residual.env_vars[0]).is_err());
        assert!(admit_fs_residual(&fs_path).is_err());
        // 实际批量清理出口也必须逐项失败，且不能删掉被撤销授权的目录。
        let ((reg, env, fs), failures) =
            clean_selected_residuals_detailed(std::slice::from_ref(&residual));
        assert_eq!((reg, env, fs), (0, 3, 0));
        assert_eq!(failures.len(), 3, "每个伪造可删项都应返回失败原因");
        assert!(Path::new(&fs_path).exists());
        std::fs::remove_dir_all(&fs_dir).unwrap();
    }

    #[test]
    fn installed_app_inventory_is_never_admitted_as_uninstall_residual() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fs_dir = residual_fixture_dir("installed-inventory");
        let _ = std::fs::remove_dir_all(&fs_dir);
        std::fs::create_dir_all(&fs_dir).unwrap();
        let fs_path = fs_dir.to_string_lossy().into_owned();
        let mut residual = sample_residual(&fs_path);
        let token = begin_residual_admission_round();
        remember_residual_admissions(token, &residual);
        for item in &mut residual.registry {
            item.deletable = false;
        }
        for item in &mut residual.env_vars {
            item.deletable = false;
        }
        for item in &mut residual.filesystem {
            item.deletable = false;
        }
        disable_installed_app_residuals(token, std::slice::from_mut(&mut residual));
        assert!(residual.registry.iter().all(|item| !item.deletable));
        assert!(residual.env_vars.iter().all(|item| !item.deletable));
        assert!(residual.filesystem.iter().all(|item| !item.deletable));
        // 即使客户端把只读盘点项重新伪造成可删，也不能恢复授权。
        for item in &mut residual.registry {
            item.deletable = true;
        }
        for item in &mut residual.env_vars {
            item.deletable = true;
        }
        for item in &mut residual.filesystem {
            item.deletable = true;
        }
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err());
        assert!(admit_env_residual(&residual.env_vars[0]).is_err());
        assert!(admit_fs_residual(&fs_path).is_err());
        let ((reg, env, fs), failures) =
            clean_selected_residuals_detailed(std::slice::from_ref(&residual));
        assert_eq!((reg, env, fs), (0, 3, 0));
        assert_eq!(failures.len(), 3);
        assert!(Path::new(&fs_path).exists());
        std::fs::remove_dir_all(&fs_dir).unwrap();
    }

    #[test]
    fn residual_round_inventory_invalidates_old_keys_missed_by_failed_enumeration() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fs_dir = residual_fixture_dir("round-inventory-revoke");
        let _ = std::fs::remove_dir_all(&fs_dir);
        std::fs::create_dir_all(&fs_dir).unwrap();
        let fs_path = fs_dir.to_string_lossy().into_owned();
        let mut old = sample_residual(&fs_path);
        let old_token = begin_residual_admission_round();
        remember_residual_admissions(old_token, &old);
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_ok());

        // 模拟本轮 reg query 失败/超时后一个应用都没有枚举出来：K 不在新
        // residual 中，但入口失效仍必须在 get_installed_apps 前发生。
        let token = begin_residual_admission_round();
        let residuals = scan_installed_residuals_with(
            token,
            || {
                assert!(
                    admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err(),
                    "应用枚举开始前必须已清空旧授权"
                );
                Vec::new()
            },
            |_, _, _| Vec::new(),
            |_, _| Vec::new(),
            |_| Vec::new(),
        );
        assert!(residuals.is_empty());
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err());

        // 客户端仍持有上一轮对象并把全部 deletable 伪造成 true，也不能恢复
        // 旧 K 的授权或删掉文件。
        for item in &mut old.registry {
            item.deletable = true;
        }
        for item in &mut old.env_vars {
            item.deletable = true;
        }
        for item in &mut old.filesystem {
            item.deletable = true;
        }
        let ((succeeded, failed, skipped), failures) =
            clean_selected_residuals_detailed(std::slice::from_ref(&old));
        assert_eq!((succeeded, failed, skipped), (0, 3, 0));
        assert_eq!(failures.len(), 3);
        assert!(Path::new(&fs_path).exists());
        std::fs::remove_dir_all(&fs_dir).unwrap();
    }

    #[test]
    fn residual_round_uninstall_invalidates_at_entry_even_when_validation_returns_early() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let fs_dir = residual_fixture_dir("round-uninstall-entry");
        let _ = std::fs::remove_dir_all(&fs_dir);
        std::fs::create_dir_all(&fs_dir).unwrap();
        let fs_path = fs_dir.to_string_lossy().into_owned();
        let mut old = sample_residual(&fs_path);
        let old_token = begin_residual_admission_round();
        remember_residual_admissions(old_token, &old);

        // expected 与 path 不匹配会在运行卸载器和扫描之前返回；失效仍必须
        // 发生在函数入口，不能依赖末尾 remember/revoke。
        let expected = make_app("Different", None, None, false);
        // 公开入口在路径快照校验失败时立即返回；该分支位于所有外部命令之前。
        let (ok, _, returned) =
            clean_uninstall_with_details("uninstall:Acme", "Acme", None, None, Some(&expected));
        assert!(!ok);
        assert!(returned.is_empty());
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err());
        assert!(admit_env_residual(&old.env_vars[0]).is_err());
        assert!(admit_fs_residual(&fs_path).is_err());

        for item in &mut old.registry {
            item.deletable = true;
        }
        for item in &mut old.env_vars {
            item.deletable = true;
        }
        for item in &mut old.filesystem {
            item.deletable = true;
        }
        let ((succeeded, failed, skipped), failures) =
            clean_selected_residuals_detailed(std::slice::from_ref(&old));
        assert_eq!((succeeded, failed, skipped), (0, 3, 0));
        assert_eq!(failures.len(), 3);
        assert!(Path::new(&fs_path).exists());
        std::fs::remove_dir_all(&fs_dir).unwrap();
    }

    #[test]
    fn residual_round_successful_uninstall_readmits_only_current_confirmed_items() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let old_fs = residual_fixture_dir("round-old-fs");
        let current_fs = residual_fixture_dir("round-current-fs");
        for dir in [&old_fs, &current_fs] {
            let _ = std::fs::remove_dir_all(dir);
            std::fs::create_dir_all(dir).unwrap();
        }
        let old_path = old_fs.to_string_lossy().into_owned();
        let current_path = current_fs.to_string_lossy().into_owned();
        let old = sample_residual(&old_path);
        let old_token = begin_residual_admission_round();
        remember_residual_admissions(old_token, &old);

        let mut current = sample_residual(&current_path);
        current.registry[0].key_path = r"HKCU\SOFTWARE\Current".into();
        current.registry[0].value_fingerprint = Some("current-snapshot".into());
        current.env_vars[0].var_name = "CURRENT_HOME".into();
        current.env_vars[0].current_value = r"C:\Current".into();
        let mut expected = make_app("Current", None, None, false);
        expected.key_name = "Current".into();
        let token = begin_residual_admission_round();
        let (ok, _, returned) = clean_uninstall_with_details_with(
            token,
            "uninstall:Current",
            "Current",
            None,
            None,
            Some(&expected),
            |_, _| (true, "uninstaller ok".into(), false),
            |_, _| Ok(()),
            {
                let current = current.clone();
                move |_, _, _| current.registry.clone()
            },
            {
                let current = current.clone();
                move |_, _| current.env_vars.clone()
            },
            {
                let current = current.clone();
                move |_| current.filesystem.clone()
            },
        );
        assert!(ok, "注入的卸载成功与身份复查通过应返回成功");
        assert_eq!(returned.registry.len(), 1);
        assert_eq!(returned.env_vars.len(), 1);
        assert_eq!(returned.filesystem.len(), 1);
        assert_eq!(returned.registry[0].key_path, current.registry[0].key_path);
        assert_eq!(returned.filesystem[0].path, current_path);

        // 旧 K/旧文件没有出现在本轮，不能借 extend 残留。
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Acme", Some("snapshot")).is_err());
        assert!(admit_env_residual(&old.env_vars[0]).is_err());
        assert!(admit_fs_residual(&old_path).is_err());

        // 当前成功轮次的 registry/env/fs 已重新登记；不是永久禁用清理。
        assert!(
            admit_registry_residual(r"HKCU\SOFTWARE\Current", Some("current-snapshot")).is_ok()
        );
        assert!(admit_env_residual(&current.env_vars[0]).is_ok());
        admit_fs_residual(&current_path)
            .unwrap_or_else(|error| panic!("当前成功扫描的文件应通过身份与授权检查: {error}"));

        std::fs::remove_dir_all(&old_fs).unwrap();
        std::fs::remove_dir_all(&current_fs).unwrap();
    }

    const GENERATION_REGISTRY_KEY_A: &str = r"HKCU\SOFTWARE\Acme\GenerationA";
    const GENERATION_REGISTRY_KEY_B: &str = r"HKCU\SOFTWARE\Acme\GenerationB";

    fn generation_registry_residual(key: &str, fingerprint: &str) -> UninstallResidual {
        UninstallResidual {
            registry: vec![RegistryResidual {
                key_path: key.into(),
                is_system: false,
                deletable: true,
                reason: String::new(),
                value_fingerprint: Some(fingerprint.into()),
            }],
            env_vars: Vec::new(),
            filesystem: Vec::new(),
        }
    }

    fn generation_registry_output(key: &str) -> String {
        format!(
            "\r\n{key}\r\n    Version    REG_SZ    1.0\r\n    DisplayName    REG_SZ    Acme Widget\r\n"
        )
    }

    #[test]
    fn residual_generation_late_a_round_cannot_restore_or_revoke_b() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let residual_a = generation_registry_residual(GENERATION_REGISTRY_KEY_A, &"a".repeat(64));
        let mut residual_b =
            generation_registry_residual(GENERATION_REGISTRY_KEY_B, &"b".repeat(64));

        let token_a = begin_residual_admission_round();
        remember_residual_admissions(token_a, &residual_a);
        let token_b = begin_residual_admission_round();
        remember_residual_admissions(token_b, &residual_b);

        // A 的卸载器在 B 已开始并登记后才结束；注入器保证不执行真实命令。
        let mut expected_a = make_app("GenerationA", None, None, false);
        expected_a.key_name = "GenerationA".into();
        let late_registry = residual_a.registry.clone();
        let (ok, _, _) = clean_uninstall_with_details_with(
            token_a,
            "uninstall:GenerationA",
            "GenerationA",
            None,
            None,
            Some(&expected_a),
            |_, _| (true, "late A finished".into(), false),
            |_, _| Ok(()),
            move |_, _, _| late_registry.clone(),
            |_, _| Vec::new(),
            |_| Vec::new(),
        );
        assert!(ok);

        // 旧 token 的 disable/revoke 即使携带 B 的对象，也不能撤销 B。
        disable_residual_cleanup_after_failed_uninstall(
            token_a,
            &mut residual_b,
            "late A failure must not revoke B",
        );
        revoke_residual_admissions(token_a, &residual_b);
        remember_residual_admissions(token_a, &residual_a);

        assert!(admit_registry_residual(GENERATION_REGISTRY_KEY_A, Some(&"a".repeat(64))).is_err());
        assert!(admit_registry_residual(GENERATION_REGISTRY_KEY_B, Some(&"b".repeat(64))).is_ok());
        let state = residual_admissions().read().unwrap();
        assert_eq!(state.generation, token_b.0);
        assert_eq!(state.entries.len(), 1, "A 不得恢复自己的旧 K 或覆盖 B");
    }

    struct BarrierRegistryTransport {
        output: String,
        entered_backup: std::sync::Arc<std::sync::Barrier>,
        release_backup: std::sync::Arc<std::sync::Barrier>,
        events: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        query_calls: usize,
        backup_calls: usize,
        delete_calls: usize,
    }

    impl RegistryDeleteTransport for BarrierRegistryTransport {
        fn query(&mut self, _key_path: &str) -> RegCommandResult {
            self.query_calls += 1;
            RegCommandResult::Success(self.output.clone())
        }

        fn backup(&mut self, _key_path: &str) -> bool {
            self.backup_calls += 1;
            self.entered_backup.wait();
            self.release_backup.wait();
            true
        }

        fn delete(&mut self, _key_path: &str) -> RegCommandResult {
            self.delete_calls += 1;
            self.events.lock().unwrap().push("delete");
            RegCommandResult::Success(String::new())
        }
    }

    #[test]
    fn residual_generation_invalidation_waits_for_registry_backup_and_delete() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = GENERATION_REGISTRY_KEY_B;
        let output = generation_registry_output(key);
        let fingerprint = registry_output_fingerprint(&output, key).unwrap();
        let residual = generation_registry_residual(key, &fingerprint);
        let token = begin_residual_admission_round();
        remember_residual_admissions(token, &residual);

        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = BarrierRegistryTransport {
            output: output.clone(),
            entered_backup: entered.clone(),
            release_backup: release.clone(),
            events: events.clone(),
            query_calls: 0,
            backup_calls: 0,
            delete_calls: 0,
        };

        let deleter = std::thread::spawn(move || {
            let mut transport = transport;
            let result = delete_registry_residual_with_transport(
                GENERATION_REGISTRY_KEY_B,
                Some(&fingerprint),
                &mut transport,
            );
            (result, transport)
        });

        // 精确停在 backup 内。此时没有其它写者，try_write 为 WouldBlock
        // 才能证明删除读守卫仍覆盖备份，而非 admit 后已经放锁。
        entered.wait();
        let write_while_backup = residual_admissions().try_write();
        let write_blocked_by_delete = match write_while_backup {
            Ok(guard) => {
                drop(guard);
                false
            }
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(error)) => {
                panic!("admission 锁中毒: {error}")
            }
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let invalidator_events = events.clone();
        let invalidator = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let new_token = begin_residual_admission_round();
            invalidator_events.lock().unwrap().push("begin");
            new_token
        });
        started_rx.recv().unwrap();
        release.wait();

        let ((ok, message), transport) = deleter.join().unwrap();
        assert!(ok, "注入的当前轮 registry 删除应成功: {message}");
        assert_eq!(transport.query_calls, 2);
        assert_eq!(transport.backup_calls, 1);
        assert_eq!(transport.delete_calls, 1);
        let new_token = invalidator.join().unwrap();
        assert!(new_token.0 > token.0);
        assert!(write_blocked_by_delete, "备份期间不得取得失效写锁");
        let events = events.lock().unwrap().clone();
        assert_eq!(events, vec!["delete", "begin"], "删除必须先于新代生效");

        // 新代已清空旧 K；即使客户端重放同一指纹，也不能触发任何查询/备份。
        let mut rejected = BarrierRegistryTransport {
            output,
            entered_backup: entered,
            release_backup: release,
            events: std::sync::Arc::new(std::sync::Mutex::new(events)),
            query_calls: 0,
            backup_calls: 0,
            delete_calls: 0,
        };
        let (ok, _) = delete_registry_residual_with_transport(
            key,
            residual.registry[0].value_fingerprint.as_deref(),
            &mut rejected,
        );
        assert!(!ok);
        assert_eq!(
            (
                rejected.query_calls,
                rejected.backup_calls,
                rejected.delete_calls
            ),
            (0, 0, 0)
        );
        assert!(
            admit_registry_residual(key, residual.registry[0].value_fingerprint.as_deref())
                .is_err()
        );
    }

    fn production_function_body<'a>(source: &'a str, declaration: &str) -> &'a str {
        let start = source
            .find(declaration)
            .unwrap_or_else(|| panic!("找不到生产函数声明: {declaration}"));
        let open = start + source[start..].find('{').expect("函数体开始");
        let mut depth = 0usize;
        let mut end = None;
        for (offset, ch) in source[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(open + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.expect("函数体右括号");
        &source[start..=end]
    }

    #[test]
    fn residual_round_public_entrypoints_wire_generation_and_delete_lifetimes() {
        // 只切出被断言的生产函数，不在全文件里搜索一个恰好存在的字符串。
        let source = include_str!("windows_apps.rs");
        let scan_entry = production_function_body(source, "pub fn scan_installed_residuals(");
        let public_begin = scan_entry
            .find("begin_residual_admission_round()")
            .expect("公开盘点入口必须领取 token");
        let delegated_scan = scan_entry
            .find("scan_installed_residuals_with(")
            .expect("盘点编排接线");
        assert!(public_begin < delegated_scan);
        assert_eq!(
            scan_entry
                .matches("begin_residual_admission_round()")
                .count(),
            1
        );
        assert!(!scan_entry.contains("invalidate_all_residual_admissions"));
        assert!(scan_entry.contains("get_installed_apps"));
        let scan_impl = production_function_body(source, "fn scan_installed_residuals_with<");
        let body_start = scan_impl.find('{').expect("编排函数体");
        let enumerate = scan_impl[body_start..]
            .find("enumerate_apps()")
            .map(|offset| body_start + offset)
            .expect("应用枚举调用");
        let token_param = scan_impl
            .find("token: ResidualRoundToken")
            .expect("token 参数");
        assert!(token_param < body_start && body_start < enumerate);
        assert!(!scan_impl.contains("begin_residual_admission_round()"));
        assert!(scan_impl.contains("disable_installed_app_residuals(token, &mut residuals)"));

        let uninstall_entry =
            production_function_body(source, "pub fn clean_uninstall_with_details(");
        let public_begin = uninstall_entry
            .find("begin_residual_admission_round()")
            .expect("公开卸载入口必须领取 token");
        let delegated_uninstall = uninstall_entry
            .find("clean_uninstall_with_details_with(")
            .expect("卸载编排接线");
        assert!(public_begin < delegated_uninstall);
        assert_eq!(
            uninstall_entry
                .matches("begin_residual_admission_round()")
                .count(),
            1
        );
        assert!(!uninstall_entry.contains("invalidate_all_residual_admissions"));
        let uninstall_impl =
            production_function_body(source, "fn clean_uninstall_with_details_with<");
        let first_validation = uninstall_impl
            .find("if let Some(expected) = expected")
            .expect("入口身份校验");
        assert!(uninstall_impl.contains("token: ResidualRoundToken"));
        assert!(first_validation > 0);
        let uninstall_body = uninstall_impl
            .find('{')
            .map(|start| &uninstall_impl[start..])
            .expect("卸载编排函数体");
        assert!(!uninstall_body.contains("let token = begin_residual_admission_round()"));
        assert!(uninstall_impl.contains("remember_residual_admissions(token, &residual)"));
        assert!(uninstall_impl.contains("disable_residual_cleanup_after_failed_uninstall(token"));

        // 三条真实删除链都必须把 admission 守卫绑定到局部变量，并直接调用
        // 底层纯编排；不得在备份/删除前 drop，也不得重复取读锁。
        let registry =
            production_function_body(source, "pub fn delete_registry_residual_with_snapshot(");
        let guard = registry
            .find("let _admission")
            .expect("注册表生产入口缺少生命周期守卫");
        let pure_call = registry
            .find("delete_registry_residual_with_transport(")
            .expect("底层注册表编排");
        assert!(guard < pure_call);
        assert!(!registry.contains("delete_registry_residual_with_transport(key_path"));
        let registry_transport =
            production_function_body(source, "pub fn delete_registry_residual_with_transport(");
        assert!(registry_transport.contains("let _admission"));
        assert!(registry_transport.contains("registry_admission_for_deletion"));

        let env = production_function_body(source, "pub fn clean_env_var_residual(")
            .replace("\r\n", "\n");
        let env_guard = env.find("let _admission").expect("env 生命周期守卫");
        let env_call = env
            .find("clean_env_var_with_transport")
            .expect("env 底层编排");
        assert!(env_guard < env_call);
        assert!(env.contains("broadcast_env_change"));
        assert!(env.find("};\n    // 广播").is_some(), "广播须在守卫块之后");
        let env_transport =
            production_function_body(source, "pub fn clean_env_var_residual_with_transport(");
        assert!(env_transport.contains("let _admission"));

        let fs = production_function_body(source, "pub fn delete_filesystem_residual(");
        let fs_guard = fs.find("let _admission").expect("FS 生命周期守卫");
        let safety = fs.find("gate_decision").expect("FS safety 检查");
        let trash = fs.find("move_to_trash").expect("FS 实际删除");
        assert!(fs_guard < safety && safety < trash);
    }

    #[test]
    fn uwp_post_uninstall_query_uses_package_parameter_and_rejects_injection() {
        let package = "Acme_1.0.0.0_x64__publisher";
        let query = uwp_presence_query(package).unwrap();
        assert!(query.contains("Get-AppxPackage -Package 'Acme_1.0.0.0_x64__publisher'"));
        assert!(!query.contains("-PackageFullName"));
        assert!(uwp_presence_query("Acme'; Remove-Item C:\\ -Recurse; '").is_err());
    }

    #[test]
    fn post_uninstall_requires_absent_identity_not_exit_code_zero() {
        let mut app = make_app("Acme", Some("Acme"), Some(r"C:\Program Files\Acme"), false);
        app.registry_id = Some(format_registry_id(
            "HKCU",
            "64",
            r"HKEY_CURRENT_USER\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Acme",
        ));
        let absent = |_: &str| Ok(PostUninstallPresence::Absent);
        let present = |_: &str| Ok(PostUninstallPresence::Present);
        let unknown = |_: &str| Ok(PostUninstallPresence::Unknown);
        let no_uwp = |_: &str| panic!("Win32 身份不应查询 UWP");

        assert!(confirm_uninstall_completed_with(&app, false, absent, no_uwp).is_ok());
        assert!(confirm_uninstall_completed_with(&app, true, absent, no_uwp).is_err());
        assert!(confirm_uninstall_completed_with(&app, false, present, no_uwp).is_err());
        assert!(confirm_uninstall_completed_with(&app, false, unknown, no_uwp).is_err());
        assert!(confirm_uninstall_completed_with(
            &app,
            false,
            |_| Err("reg access denied".into()),
            no_uwp
        )
        .is_err());

        app.registry_id = None;
        assert!(confirm_uninstall_completed_with(&app, false, absent, no_uwp).is_err());

        let mut uwp = make_app("Acme", None, None, false);
        uwp.is_uwp = true;
        uwp.key_name = "Acme_1.0.0.0_x64__publisher".into();
        assert!(confirm_uninstall_completed_with(
            &uwp,
            false,
            |_| panic!("UWP 不应查注册表"),
            |_| Ok(PostUninstallPresence::Absent)
        )
        .is_ok());
        assert!(confirm_uninstall_completed_with(
            &uwp,
            false,
            |_| panic!("UWP 不应查注册表"),
            |_| Ok(PostUninstallPresence::Present)
        )
        .is_err());
        assert!(confirm_uninstall_completed_with(
            &uwp,
            false,
            |_| panic!("UWP 不应查注册表"),
            |_| Err("query failed".into())
        )
        .is_err());
    }

    #[test]
    fn residual_ipc_objects_require_matching_core_scan_admission() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let registry = RegistryResidual {
            key_path: r"HKCU\SOFTWARE\Acme\Cache".into(),
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_fingerprint: Some("sha256:scan".into()),
        };
        let env = EnvVarResidual {
            var_name: "ACME_CACHE".into(),
            current_value: r"C:\Users\tester\AppData\Local\Acme".into(),
            entries_to_remove: Vec::new(),
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_type: Some("REG_SZ".into()),
        };
        let fixture_root = residual_fixture_dir("ipc-admission");
        let filesystem = FilesystemResidual {
            path: fixture_root
                .join("AppData")
                .join("Local")
                .join("Cache")
                .to_string_lossy()
                .into_owned(),
            size: 1,
            deletable: true,
            reason: String::new(),
        };
        std::fs::create_dir_all(&filesystem.path).unwrap();
        let residual = UninstallResidual {
            registry: vec![registry.clone()],
            env_vars: vec![env.clone()],
            filesystem: vec![filesystem.clone()],
        };

        // 反向：没有本次扫描登记时，伪造 IPC 对象不能进入任何真实删除出口。
        let token = begin_residual_admission_round();
        assert!(
            admit_registry_residual(&registry.key_path, registry.value_fingerprint.as_deref())
                .is_err()
        );
        assert!(admit_env_residual(&env).is_err());
        assert!(admit_fs_residual(&filesystem.path).is_err());

        remember_residual_admissions(token, &residual);
        // 正向：扫描后原样回传的对象通过来源/快照核对。
        assert!(
            admit_registry_residual(&registry.key_path, registry.value_fingerprint.as_deref())
                .is_ok()
        );
        assert!(admit_env_residual(&env).is_ok());
        admit_fs_residual(&filesystem.path).unwrap_or_else(|e| panic!("{}: {e}", filesystem.path));

        // 反向：修改指纹、变量值/类型/ hive、路径或把系统项提权均拒绝。
        assert!(admit_registry_residual(&registry.key_path, Some("sha256:forged")).is_err());
        let mut changed_env = env.clone();
        changed_env.current_value = r"C:\Windows\System32".into();
        assert!(admit_env_residual(&changed_env).is_err());
        let mut changed_env = env.clone();
        changed_env.is_system = true;
        assert!(admit_env_residual(&changed_env).is_err());
        let mut changed_env = env;
        changed_env.value_type = Some("REG_EXPAND_SZ".into());
        assert!(admit_env_residual(&changed_env).is_err());
        assert!(admit_fs_residual(r"C:\Users\tester\AppData\Local\Other").is_err());
        assert!(admit_registry_residual(r"HKCU\SOFTWARE\Other", Some("sha256:scan")).is_err());

        // 反向：扫描快照只含 HKCU 可删项。即使 IPC 把同一指纹嫁接到 HKLM，
        // 也不能因 fingerprint 相同或伪造 is_system=false 获得系统键授权。
        assert!(admit_registry_residual(r"HKLM\SOFTWARE\Acme\Cache", Some("sha256:scan")).is_err());
        // 反向：同名目录被替换后，即使路径仍在授权表中也拒绝。
        std::fs::remove_dir_all(&filesystem.path).unwrap();
        std::fs::create_dir_all(&filesystem.path).unwrap();
        assert!(admit_fs_residual(&filesystem.path).is_err());
        std::fs::remove_dir_all(&filesystem.path).unwrap();
    }

    #[test]
    fn system_registry_and_env_cannot_enter_non_elevated_cleanup() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let token = begin_residual_admission_round();
        let mislabeled_hklm = RegistryResidual {
            key_path: r"HKLM\SOFTWARE\Acme\SystemOnly".into(),
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_fingerprint: Some("sha256:system".into()),
        };
        let system_env = EnvVarResidual {
            var_name: "ACME_SYSTEM_ONLY".into(),
            current_value: r"C:\Acme".into(),
            entries_to_remove: Vec::new(),
            is_system: true,
            deletable: true,
            reason: String::new(),
            value_type: Some("REG_SZ".into()),
        };
        remember_residual_admissions(
            token,
            &UninstallResidual {
                registry: vec![mislabeled_hklm],
                env_vars: vec![system_env.clone()],
                filesystem: Vec::new(),
            },
        );
        assert!(
            admit_registry_residual(r"HKLM\SOFTWARE\Acme\SystemOnly", Some("sha256:system"))
                .is_err()
        );
        assert!(admit_env_residual(&system_env).is_err());
        let mut forged_user_env = system_env;
        forged_user_env.is_system = false;
        assert!(admit_env_residual(&forged_user_env).is_err());
    }

    #[test]
    fn win_r09_env_scan_requires_install_path_boundary_or_exact_name_component() {
        let names = vec!["Acme".to_string()];
        let install = r"C:\Program Files\Acme";
        assert!(scan_env_entry_matches_app(
            r"C:\Program Files\Acme\bin",
            Some(install),
            &names
        ));
        assert!(scan_env_entry_matches_app(
            r"C:\Program Files\Acme",
            Some(install),
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"C:\Program Files\AcmeOther\bin",
            Some(install),
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"D:\Mirrors\Acme\bin",
            Some(install),
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"C:\Program Files\Acme\bin",
            Some(r"C:\Program Files\Acme\App"),
            &names
        ));

        assert!(scan_env_entry_matches_app(
            r"C:\Program Files (x86)\Acme\bin",
            None,
            &names
        ));
        assert!(scan_env_entry_matches_app(
            r"C:\Program Files\Acme\bin",
            None,
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"C:\Program Files\AcmeOther\bin",
            None,
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"C:\ProgramData\AcmeShared\bin",
            None,
            &names
        ));
        assert!(scan_env_entry_matches_app(
            r"C:\Users\me\AppData\Local\Programs\Acme\bin",
            None,
            &names
        ));
        assert!(!scan_env_entry_matches_app(
            r"C:\Users\me\AppData\Local\Acme\bin",
            None,
            &names,
        ));
    }

    #[test]
    fn path_install_location_mismatch_is_visible_but_not_deletable() {
        let names = vec!["Acme".to_string()];
        let install = r"C:\Program Files\Acme";
        let mismatch = r"C:\Program Files (x86)\Acme\bin";
        assert_eq!(
            classify_env_entry_match(mismatch, Some(install), &names),
            EnvEntryMatch::NameOnly
        );
        assert!(
            !scan_env_entry_matches_app(mismatch, Some(install), &names),
            "InstallLocation 不一致时名称回退不得进入可删强匹配组"
        );
        assert_eq!(
            classify_env_entry_match(r"C:\Program Files\Acme\bin", Some(install), &names),
            EnvEntryMatch::InstallRoot
        );
        for negative in [
            r"C:\Program Files\AcmeOther\bin",
            r"D:\Mirrors\Acme\bin",
            r"C:\ProgramData\Acme\bin",
            r"C:\Users\me\AppData\Local\Acme\bin",
        ] {
            assert_eq!(
                classify_env_entry_match(negative, Some(install), &names),
                EnvEntryMatch::None,
                "negative must stay invisible rather than becoming review-only: {negative}"
            );
        }
        assert!(
            scan_env_entry_matches_app(mismatch, None, &names),
            "缺少 InstallLocation 时保留既有名称回退"
        );

        let mixed = format!(
            r"C:\Windows\System32;{};{};C:\Program Files\AcmeOther\bin;C:\ProgramData\Acme\bin",
            r"C:\Program Files\Acme\bin", mismatch
        );
        let (strong, review) = partition_path_env_entries(&mixed, Some(install), &names);
        assert_eq!(strong, vec![r"C:\Program Files\Acme\bin".to_string()]);
        assert_eq!(review, vec![mismatch.to_string()]);
        let (fallback_strong, fallback_review) = partition_path_env_entries(&mixed, None, &names);
        assert_eq!(fallback_strong.len(), 2);
        assert!(fallback_review.is_empty());
    }

    #[test]
    fn path_review_entries_cannot_borrow_strong_path_admission() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current =
            r"C:\Windows\System32;C:\Program Files\Acme\bin;C:\Program Files (x86)\Acme\bin";
        let strong = EnvVarResidual {
            var_name: "Path".into(),
            current_value: current.into(),
            entries_to_remove: vec![r"C:\Program Files\Acme\bin".into()],
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_type: Some("REG_EXPAND_SZ".into()),
        };
        let review = EnvVarResidual {
            entries_to_remove: vec![r"C:\Program Files (x86)\Acme\bin".into()],
            deletable: false,
            reason: "mismatch".into(),
            ..strong.clone()
        };
        let token = begin_residual_admission_round();
        remember_residual_admissions(
            token,
            &UninstallResidual {
                registry: Vec::new(),
                env_vars: vec![strong.clone(), review.clone()],
                filesystem: Vec::new(),
            },
        );
        assert!(admit_env_residual(&strong).is_ok());
        assert!(
            admit_env_residual(&review).is_err(),
            "只读冲突条目不得借用同一 PATH 变量的强匹配授权"
        );
        let mut forged = review.clone();
        forged.deletable = true;
        assert!(admit_env_residual(&forged).is_err());
        let mut changed_value = review;
        changed_value.current_value = r"C:\Windows\System32".into();
        assert!(admit_env_residual(&changed_value).is_err());
    }

    #[test]
    fn win_r09_path_selection_is_limited_to_scanned_app_entries() {
        let allowed = vec![r"C:\Acme\bin".to_string(), r"C:\Acme\tools".to_string()];
        validate_path_selection(&allowed, &[r"c:\acme\BIN".into()])
            .expect("大小写/首尾空白不改变同一条目的合法子集");
        validate_path_selection(&allowed, &allowed).expect("全选扫描候选应通过");
        validate_path_selection(&allowed, &[r"C:\Windows\System32".to_string()])
            .expect_err("不在扫描残留候选中的 PATH 项必须拒绝，即使它存在于旧 PATH");
        validate_path_selection(&allowed, &[r"C:\Acme\bin".into(), r"C:\Acme\bin".into()])
            .expect_err("重复请求次数不能超过扫描候选");
        validate_path_selection(&allowed, &[" ".into()]).expect_err("空删除条目必须拒绝");
    }

    #[test]
    fn win_r09_env_admission_rejects_expanded_path_selection_from_ipc() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let env = EnvVarResidual {
            var_name: "Path".into(),
            current_value: r"C:\Acme\bin;C:\Windows\System32;C:\Acme\tools".into(),
            entries_to_remove: vec![r"C:\Acme\bin".into()],
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_type: Some("REG_EXPAND_SZ".into()),
        };
        let residual = UninstallResidual {
            registry: Vec::new(),
            env_vars: vec![env.clone()],
            filesystem: Vec::new(),
        };
        let token = begin_residual_admission_round();
        remember_residual_admissions(token, &residual);
        assert!(admit_env_residual(&env).is_ok());

        let mut forged = env.clone();
        forged.entries_to_remove = vec![r"C:\Acme\bin".into(), r"C:\Windows\System32".into()];
        assert!(
            admit_env_residual(&forged).is_err(),
            "旧 PATH 中存在并不代表用户勾选/扫描判定可删除"
        );
        let mut forged = env;
        forged.entries_to_remove.push(r"C:\Acme\bin".into());
        assert!(admit_env_residual(&forged).is_err());
    }

    #[test]
    fn win_r10_failed_uninstall_revokes_all_legacy_path_operations() {
        let _guard = RESIDUAL_ADMISSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let root = std::env::temp_dir().join(format!(
            "maclean-failed-uninstall-revoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = root.join("AcmeCache");
        std::fs::create_dir_all(&path).unwrap();
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::AppResidual,
            [&path],
        );
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::General,
            [&path],
        );
        assert!(crate::provenance::registered_candidate_present(&path));

        let mut residual = UninstallResidual {
            registry: Vec::new(),
            env_vars: Vec::new(),
            filesystem: vec![FilesystemResidual {
                path: path.to_string_lossy().into_owned(),
                size: 1,
                deletable: true,
                reason: String::new(),
            }],
        };
        let token = begin_residual_admission_round();
        remember_residual_admissions(token, &residual);
        disable_residual_cleanup_after_failed_uninstall(token, &mut residual, "uninstall failed");
        assert!(
            !crate::provenance::registered_candidate_present(&path),
            "旧 General/AppCache 域不能在失败卸载后继续供通用出口重放"
        );
        assert!(
            !crate::safety::gate_batch_member(&path.to_string_lossy(), "应用残留", None).is_safe()
        );

        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::AppResidual,
            [&path],
        );
        assert!(
            crate::provenance::check_scan_candidate(
                &path,
                Some(crate::provenance::ScanOperation::AppResidual)
            ) == crate::provenance::CandidateAdmission::Allowed,
            "下一次真实扫描可重新建立授权"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_path_multiple_operations_remains_admissible_without_forged_domain() {
        let root = std::env::temp_dir().join(format!(
            "maclean-multi-operation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = root.join("Cache");
        std::fs::create_dir_all(&path).unwrap();
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::AppCache,
            [&path],
        );
        crate::provenance::register_scan_candidates(
            crate::provenance::ScanOperation::LargeDirectory,
            [&path],
        );
        assert_eq!(
            crate::provenance::operation_for_registered_candidate(&path),
            None,
            "多域无法唯一选择时不得伪造其中一个 operation"
        );
        assert!(
            crate::safety::gate_batch_member(&path.to_string_lossy(), "大目录", None).is_safe(),
            "None 表示任意已登记且身份未变的域，不应误拒合法路径"
        );
        assert!(!crate::safety::gate_batch_member(
            &path.to_string_lossy(),
            "大目录",
            Some("app_residual")
        )
        .is_safe());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn win_r10_uwp_all_users_retry_is_bound_to_package_full_name() {
        let full = "Microsoft.WindowsCalculator_11.0.0.0_x64__8wekyb3d8bbwe";
        let command = uwp_all_users_command(full).expect("合法 PackageFullName");
        assert!(command.contains("Get-AppxPackage -AllUsers -Name 'Microsoft.WindowsCalculator'"));
        assert!(command.contains(&format!(
            "Where-Object {{ $_.PackageFullName -eq '{full}' }}"
        )));
        assert!(command.contains("if ($packages.Count -eq 0)"));
        assert!(command.contains("$packages | Remove-AppxPackage -AllUsers"));
        assert!(!command.contains(
            "Get-AppxPackage -AllUsers -Name 'Microsoft.WindowsCalculator' | Remove-AppxPackage"
        ));
        assert!(!command.contains("} | Remove-AppxPackage -AllUsers"));
        for forged in [
            "Microsoft.WindowsCalculator'; Remove-Item C:\\ -Recurse; '",
            "Microsoft.WindowsCalculator",
            "",
            "a_b_c_d",
        ] {
            assert!(uwp_all_users_command(forged).is_err(), "必须拒绝: {forged}");
        }
    }

    #[test]
    fn test_parse_command_quoted() {
        let (exe, args) = parse_command(r#""C:\Program Files\App\uninstall.exe" /S"#);
        assert_eq!(exe, r"C:\Program Files\App\uninstall.exe");
        assert_eq!(args, vec!["/S"]);
    }

    #[test]
    fn test_parse_command_unquoted() {
        let (exe, args) = parse_command("uninstall.exe /quiet");
        assert_eq!(exe, "uninstall.exe");
        assert_eq!(args, vec!["/quiet"]);
    }

    /// 构建测试用 WindowsAppInfo
    fn make_app(
        name: &str,
        publisher: Option<&str>,
        install_loc: Option<&str>,
        system_component: bool,
    ) -> WindowsAppInfo {
        WindowsAppInfo {
            name: name.to_string(),
            install_location: install_loc.map(|s| s.to_string()),
            uninstall_string: None,
            quiet_uninstall_string: None,
            estimated_size: None,
            publisher: publisher.map(|s| s.to_string()),
            display_version: None,
            key_name: "test".to_string(),
            registry_id: None,
            is_uwp: false,
            system_component,
        }
    }

    #[test]
    fn test_protection_critical() {
        // 规则 1: SystemComponent 标志
        assert_eq!(
            check_protection(&make_app(
                "Hidden System Update",
                Some("Microsoft"),
                None,
                true
            )),
            WinProtectionLevel::Critical
        );
        // 规则 2: 系统安装路径
        assert_eq!(
            check_protection(&make_app(
                "Some App",
                None,
                Some(r"C:\Windows\System32\app"),
                false
            )),
            WinProtectionLevel::Critical
        );
        assert_eq!(
            check_protection(&make_app(
                "Some App",
                None,
                Some(r"C:\Program Files\WindowsApps\test"),
                false
            )),
            WinProtectionLevel::Critical
        );
        // 规则 3: Microsoft 发布 + 系统关键词
        assert_eq!(
            check_protection(&make_app(
                "Windows Defender",
                Some("Microsoft Corporation"),
                None,
                false
            )),
            WinProtectionLevel::Critical
        );
        assert_eq!(
            check_protection(&make_app(
                "Microsoft Edge",
                Some("Microsoft Corporation"),
                None,
                false
            )),
            WinProtectionLevel::Critical
        );
        assert_eq!(
            check_protection(&make_app(
                "Microsoft .NET Framework 4.8",
                Some("Microsoft Corporation"),
                None,
                false
            )),
            WinProtectionLevel::Critical
        );
    }

    #[test]
    fn test_protection_official_uninstaller() {
        // 厂商关键词匹配应用名
        assert_eq!(
            check_protection(&make_app(
                "CrowdStrike Falcon",
                Some("CrowdStrike Inc."),
                None,
                false
            )),
            WinProtectionLevel::RequiresOfficialUninstaller
        );
        // 厂商关键词匹配发布者
        assert_eq!(
            check_protection(&make_app(
                "Falcon Sensor",
                Some("CrowdStrike Inc."),
                None,
                false
            )),
            WinProtectionLevel::RequiresOfficialUninstaller
        );
        // 安全类别关键词
        assert_eq!(
            check_protection(&make_app(
                "Acme Antivirus Pro",
                Some("Acme Corp"),
                None,
                false
            )),
            WinProtectionLevel::RequiresOfficialUninstaller
        );
        assert_eq!(
            check_protection(&make_app(
                "Endpoint Protection Agent",
                Some("Unknown"),
                None,
                false
            )),
            WinProtectionLevel::RequiresOfficialUninstaller
        );
    }

    #[test]
    fn test_protection_data_protected() {
        // 密码管理器（类别关键词）
        assert_eq!(
            check_protection(&make_app("1Password", Some("AgileBits"), None, false)),
            WinProtectionLevel::DataProtected
        );
        assert_eq!(
            check_protection(&make_app(
                "KeePass Password Safe",
                Some("Dominik Reichl"),
                None,
                false
            )),
            WinProtectionLevel::DataProtected
        );
        // 输入法（类别关键词）
        assert_eq!(
            check_protection(&make_app("搜狗输入法", Some("Sogou"), None, false)),
            WinProtectionLevel::DataProtected
        );
        assert_eq!(
            check_protection(&make_app("小狼毫输入法", Some("RIME"), None, false)),
            WinProtectionLevel::DataProtected
        );
    }

    #[test]
    fn test_protection_none() {
        assert_eq!(
            check_protection(&make_app(
                "Visual Studio Code",
                Some("Microsoft Corporation"),
                None,
                false
            )),
            WinProtectionLevel::None
        );
        // 注意：VS Code 虽然是 Microsoft 发布，但名称不含系统关键词，所以不是 Critical
        assert_eq!(
            check_protection(&make_app(
                "Spotify",
                Some("Spotify AB"),
                Some(r"C:\Users\test\AppData\Local\Spotify"),
                false
            )),
            WinProtectionLevel::None
        );
    }

    #[test]
    fn test_is_security_app_vendor_in_publisher() {
        // 厂商名在 publisher 中但不在应用名中
        let app = make_app(
            "Falcon Platform",
            Some("CrowdStrike Holdings, Inc."),
            None,
            false,
        );
        assert!(is_security_app(&app));
    }

    #[test]
    fn test_is_critical_non_microsoft_app() {
        // 非 Microsoft 发布的应用即使名称含 "windows" 也不是 Critical
        let app = make_app(
            "Windows Media Player Classic",
            Some("Some Random Corp"),
            None,
            false,
        );
        assert!(!is_critical_system_app(&app));
    }

    #[test]
    fn test_critical_windows_subdir_in_program_files() {
        // C:\Program Files\Windows Defender\ 应被识别为系统路径
        assert_eq!(
            check_protection(&make_app(
                "Windows Defender",
                None,
                Some(r"C:\Program Files\Windows Defender"),
                false
            )),
            WinProtectionLevel::Critical
        );
        // C:\Program Files\Windows NT\Accessories\ 应被识别为系统路径
        assert_eq!(
            check_protection(&make_app(
                "WordPad",
                None,
                Some(r"C:\Program Files\Windows NT\Accessories"),
                false
            )),
            WinProtectionLevel::Critical
        );
        // 32 位路径
        assert_eq!(
            check_protection(&make_app(
                "Some Tool",
                None,
                Some(r"C:\Program Files (x86)\Windows Kits\10"),
                false
            )),
            WinProtectionLevel::Critical
        );
    }

    #[test]
    fn test_d_drive_app_not_critical() {
        // D 盘安装的应用不应被识别为系统关键
        let app = make_app("My App", Some("Some Corp"), Some(r"D:\Apps\MyApp"), false);
        assert!(!is_critical_system_app(&app));
        assert_eq!(check_protection(&app), WinProtectionLevel::None);

        // E 盘同理
        let app = make_app("Game", Some("Game Studio"), Some(r"E:\Games\Game"), false);
        assert!(!is_critical_system_app(&app));

        // 自定义路径
        let app = make_app("Tool", Some("Tool Inc"), Some(r"C:\MyTools\Tool"), false);
        assert!(!is_critical_system_app(&app));
    }

    #[test]
    fn test_program_files_not_all_critical() {
        // C:\Program Files\ 下的普通第三方应用不应是 Critical
        let app = make_app(
            "Spotify",
            Some("Spotify AB"),
            Some(r"C:\Program Files\Spotify"),
            false,
        );
        assert!(!is_critical_system_app(&app));
        assert_eq!(check_protection(&app), WinProtectionLevel::None);
    }

    #[test]
    fn test_detect_silent_flags_inno_setup() {
        // Inno Setup 卸载程序通常名为 unins000.exe
        let flags = detect_silent_flags(r"C:\Program Files\App\unins000.exe", &[]);
        assert!(flags.contains(&"/VERYSILENT"));
        assert!(flags.contains(&"/SUPPRESSMSGBOXES"));
    }

    #[test]
    fn test_detect_silent_flags_nsis_default() {
        // 默认使用 NSIS 的 /S
        let flags = detect_silent_flags(r"C:\Program Files\App\uninstall.exe", &[]);
        assert_eq!(flags, vec!["/S"]);
    }

    #[test]
    fn test_detect_silent_flags_d_drive() {
        // D 盘的 Inno Setup 卸载程序也能正确检测
        let flags = detect_silent_flags(r"D:\Apps\MyApp\unins000.exe", &[]);
        assert!(flags.contains(&"/VERYSILENT"));
    }

    #[test]
    fn test_parse_command_d_drive() {
        // D 盘带空格路径
        let (exe, args) = parse_command(r#""D:\My Apps\Test\uninstall.exe" /S"#);
        assert_eq!(exe, r"D:\My Apps\Test\uninstall.exe");
        assert_eq!(args, vec!["/S"]);
    }

    #[test]
    fn test_parse_env_var_line() {
        // 标准格式必须同时保留 REG 类型，供删除前复查，不能只取名称和值。
        let (name, value_type, value) = parse_env_var_line_with_type(
            "    JAVA_HOME    REG_SZ    C:\\Program Files\\Java\\jdk1.8.0_291",
        )
        .unwrap();
        assert_eq!(name, "JAVA_HOME");
        assert_eq!(value_type, "REG_SZ");
        assert_eq!(value, r"C:\Program Files\Java\jdk1.8.0_291");

        let (name, value_type, value) = parse_env_var_line_with_type(
            "    Path    REG_EXPAND_SZ    %SystemRoot%\\system32;C:\\Python39",
        )
        .unwrap();
        assert_eq!(name, "Path");
        assert_eq!(value_type, "REG_EXPAND_SZ");
        assert_eq!(value, r"%SystemRoot%\system32;C:\Python39");
    }

    #[test]
    fn test_parse_env_var_line_invalid() {
        assert!(parse_env_var_line_with_type("").is_none());
        assert!(parse_env_var_line_with_type("JAVA_HOME    value").is_none());
    }

    #[test]
    fn test_uninstall_residual_empty() {
        let residual = UninstallResidual {
            registry: Vec::new(),
            env_vars: Vec::new(),
            filesystem: Vec::new(),
        };
        assert!(residual.is_empty());
        assert_eq!(residual.total_count(), 0);
    }

    #[test]
    fn test_uninstall_residual_non_empty() {
        let residual = UninstallResidual {
            registry: vec![RegistryResidual {
                key_path: "HKCU\\SOFTWARE\\TestApp".to_string(),
                is_system: false,
                deletable: true,
                reason: String::new(),
                value_fingerprint: Some("0".repeat(64)),
            }],
            env_vars: vec![EnvVarResidual {
                var_name: "TEST_HOME".to_string(),
                current_value: "C:\\Test".to_string(),
                entries_to_remove: vec!["C:\\Test".to_string()],
                is_system: false,
                deletable: true,
                reason: String::new(),
                value_type: Some("REG_SZ".to_string()),
            }],
            filesystem: vec![FilesystemResidual {
                path: "C:\\Test".to_string(),
                size: 1024,
                deletable: true,
                reason: String::new(),
            }],
        };
        assert!(!residual.is_empty());
        assert_eq!(residual.total_count(), 3);
        assert_eq!(residual.deletable_count(), 3);
    }

    #[test]
    fn test_registry_residual_system_not_deletable() {
        // HKLM 下的注册表键标记为不可删除（需要管理员权限）
        // 这里只测试数据结构，不实际调用 reg query
        let residual = RegistryResidual {
            key_path: r"HKLM\SOFTWARE\TestApp".to_string(),
            is_system: true,
            deletable: false,
            reason: "系统级注册表，需要管理员权限删除".to_string(),
            value_fingerprint: None,
        };
        assert!(!residual.deletable);
        assert!(residual.is_system);
    }

    #[test]
    fn test_env_var_residual_path_type() {
        // Path 类型的环境变量残留：只移除特定条目
        let residual = EnvVarResidual {
            var_name: "Path".to_string(),
            current_value: r"C:\Windows\system32;C:\Python39;C:\Other".to_string(),
            entries_to_remove: vec![r"C:\Python39".to_string()],
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_type: Some("REG_EXPAND_SZ".to_string()),
        };
        assert_eq!(residual.entries_to_remove.len(), 1);
        // 验证清理后保留的条目
        let entries: Vec<&str> = residual.current_value.split(';').collect();
        let to_remove_lower: Vec<String> = residual
            .entries_to_remove
            .iter()
            .map(|e| e.to_lowercase())
            .collect();
        let cleaned: Vec<&str> = entries
            .iter()
            .copied()
            .filter(|e| !to_remove_lower.contains(&e.to_lowercase()))
            .collect();
        assert_eq!(cleaned.join(";"), r"C:\Windows\system32;C:\Other");
    }

    #[test]
    fn test_is_windows_system_name() {
        assert!(is_windows_system_name("Microsoft"));
        assert!(is_windows_system_name("microsoft"));
        assert!(is_windows_system_name("Windows"));
        assert!(is_windows_system_name("Packages"));
        assert!(is_windows_system_name("CrashDumps"));
        assert!(is_windows_system_name("Adobe"));
        assert!(is_windows_system_name("Macromedia"));
        assert!(!is_windows_system_name("MyUninstalledApp"));
        assert!(!is_windows_system_name("Spotify"));
    }

    #[test]
    fn test_is_windows_app_installed() {
        let mut installed = HashSet::new();
        installed.insert("spotify".to_string());
        installed.insert("mozilla firefox".to_string());
        installed.insert("visual studio code".to_string());
        installed.insert("epic games launcher".to_string());

        // 精确匹配
        assert!(is_windows_app_installed("Spotify", &installed));
        // 目录名是已安装应用名的子串
        assert!(is_windows_app_installed("Mozilla", &installed));
        assert!(is_windows_app_installed("Firefox", &installed));
        // 紧凑名匹配
        assert!(is_windows_app_installed("VisualStudioCode", &installed));
        assert!(is_windows_app_installed("EpicGamesLauncher", &installed));
        // 未安装应用不匹配
        assert!(!is_windows_app_installed("UnknownApp", &installed));
        assert!(!is_windows_app_installed("FooBar", &installed));
    }

    /// W-22：AppData 跳过判据必须和 Program Files 那边同一个口径
    #[test]
    fn appdata_skip_list_is_case_insensitive_and_shared() {
        for name in [
            "Microsoft",
            "microsoft",
            "MICROSOFT",
            "Packages",
            "Temp",
            "NVIDIA",
        ] {
            assert!(should_skip_appdata_dir(name), "{name} 必须跳过");
        }
        for name in ["Slack", "Code", "Google", "MicrosoftTeams"] {
            assert!(!should_skip_appdata_dir(name), "{name} 是普通应用目录");
        }
    }

    /// W-23：PowerShell 不可用时的结论要么"winget 成功"、要么"明确指引"，
    /// 绝不能报成功却什么都没做
    #[test]
    fn uwp_degraded_result_is_honest() {
        let (ok, msg) = uwp_degraded_result(Some((true, String::new())));
        assert!(ok, "winget 成功就算成功");
        assert!(msg.contains("winget"), "必须说明走的哪条路: {msg}");

        let (ok, msg) = uwp_degraded_result(Some((false, "winget 不可用".into())));
        assert!(!ok, "两条路都失败时不能报成功");
        assert!(msg.contains("设置"), "要给出可执行的手动路径: {msg}");

        let (ok, msg) = uwp_degraded_result(None);
        assert!(!ok);
        assert!(msg.contains("PowerShell"), "要点明根因: {msg}");
    }
}
