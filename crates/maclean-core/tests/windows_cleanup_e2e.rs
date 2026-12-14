//! Focused, non-destructive Windows cleanup regression harness.
//!
//! Machine-readable events are prefixed with `MACLEAN_E2E_JSON `. Every event
//! contains the case name, before/after existence and result. Windows cases
//! execute or fail with `BLOCKED: ...`; only non-Windows hosts may skip them.
//! The only registry key deleted is the unique product subtree created here.
//!
//! `RuleScanner` has no public rule/root injection and its Windows home comes
//! from Known Folders. To avoid scanning a real profile, this test loads the
//! existing rule module as a child module and supplies a safety facade whose
//! root validator accepts only this process's temporary fixture root. The
//! dedup, size accounting, traversal and delete implementations are untouched.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub use maclean_core::{logger, ops, platform};

pub mod provenance {
    use std::path::{Path, PathBuf};

    pub use maclean_core::provenance::*;

    pub(crate) fn path_component_key_for(path: &Path, windows_style: bool) -> Vec<String> {
        let raw = path.to_string_lossy().replace('\\', "/");
        let stripped = raw.strip_prefix("//?/").unwrap_or(raw.as_str());
        stripped
            .split('/')
            .filter(|component| !component.is_empty())
            .map(|component| {
                if windows_style {
                    component.to_ascii_lowercase()
                } else {
                    component.to_string()
                }
            })
            .collect()
    }

    pub(crate) fn path_component_key(path: &Path) -> Vec<String> {
        path_component_key_for(path, cfg!(target_os = "windows"))
    }

    pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
        let text = path.to_string_lossy();
        match text.strip_prefix(r"\\?\") {
            Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
            _ => path,
        }
    }
}

pub mod scanner {
    use std::path::PathBuf;

    pub use maclean_core::scanner::*;

    pub fn home_dir() -> PathBuf {
        super::isolated_home()
    }

    pub fn has_home() -> bool {
        true
    }
}

pub mod safety {
    use std::path::Path;

    pub use maclean_core::safety::{gate_batch_member, SafetyCheck};

    fn under_fixture(path: &Path) -> bool {
        let Some(allowed) = super::FIXTURE_ROOT.get() else {
            return true;
        };
        let candidate =
            super::provenance::path_component_key_for(path, cfg!(target_os = "windows"));
        let root = super::provenance::path_component_key_for(allowed, cfg!(target_os = "windows"));
        !root.is_empty() && candidate.len() >= root.len() && candidate[..root.len()] == root[..]
    }

    pub fn validate_rule_root(root: &str) -> Result<String, String> {
        if super::FIXTURE_ROOT.get().is_none() {
            return maclean_core::safety::validate_rule_root(root);
        }
        if under_fixture(Path::new(root))
            || Path::new(root)
                .canonicalize()
                .map(|path| under_fixture(&path))
                .unwrap_or(false)
        {
            Ok(root.to_string())
        } else {
            Err("E2E facade rejects every non-fixture rule root".to_string())
        }
    }

    pub fn gate_allows(path: &str, category: &str) -> bool {
        if super::FIXTURE_ROOT.get().is_none() {
            return maclean_core::safety::gate_allows(path, category);
        }
        under_fixture(Path::new(path)) && maclean_core::safety::gate_allows(path, category)
    }

    pub fn is_manifest_managed_path(path: &Path) -> bool {
        maclean_core::safety::is_manifest_managed_path(path)
    }
}

static ISOLATED_HOME: OnceLock<PathBuf> = OnceLock::new();
static FIXTURE_ROOT: OnceLock<PathBuf> = OnceLock::new();
static CASE_SEQ: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn isolated_home() -> PathBuf {
    ISOLATED_HOME
        .get_or_init(|| {
            let base = std::env::temp_dir().join(format!(
                "maclean-windows-e2e-{}-{}",
                std::process::id(),
                nonce()
            ));
            for dir in [
                &base,
                &base.join("AppData/Roaming"),
                &base.join("AppData/Local"),
                &base.join(".config/maclean/rules"),
            ] {
                std::fs::create_dir_all(dir).expect("create isolated E2E home");
            }
            base
        })
        .clone()
}

fn isolate_process_config() -> PathBuf {
    let base = isolated_home();
    // SAFETY: this test serializes all environment mutations with ENV_LOCK.
    unsafe {
        std::env::set_var("HOME", &base);
        std::env::set_var("USERPROFILE", &base);
        std::env::set_var("APPDATA", base.join("AppData/Roaming"));
        std::env::set_var("LOCALAPPDATA", base.join("AppData/Local"));
        std::env::set_var("XDG_CONFIG_HOME", base.join(".config"));
        std::env::set_var("MACLEAN_NO_TELEMETRY", "1");
    }
    base
}

struct TempCase {
    path: PathBuf,
}

impl TempCase {
    fn new(tag: &str) -> Self {
        let seq = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = isolated_home()
            .join("cases")
            .join(format!("{tag}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create case directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCase {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct EnvRestore {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &Path) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: guarded by ENV_LOCK; restored on drop.
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    #[cfg(windows)]
    fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        // SAFETY: guarded by ENV_LOCK; restored on drop.
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        // SAFETY: restoration happens while the owning ENV_LOCK is alive.
        unsafe {
            match self.old.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[derive(Default)]
struct Evidence {
    before: BTreeMap<String, bool>,
    after: BTreeMap<String, bool>,
    details: Value,
}

impl Evidence {
    fn existence(paths: impl IntoIterator<Item = PathBuf>) -> BTreeMap<String, bool> {
        paths
            .into_iter()
            .map(|path| {
                let exists = path.exists() || path.symlink_metadata().is_ok();
                (path.to_string_lossy().into_owned(), exists)
            })
            .collect()
    }
}

fn emit_json(case: &str, status: &str, evidence: &Evidence, message: &str) {
    let event = json!({
        "event": "maclean_e2e_case",
        "case": case,
        "status": status,
        "before": evidence.before,
        "after": evidence.after,
        "details": evidence.details,
        "message": message,
    });
    println!("MACLEAN_E2E_JSON {event}");
}

fn run_case<F>(name: &str, f: F)
where
    F: FnOnce() -> Result<(Evidence, String), String> + std::panic::UnwindSafe,
{
    match std::panic::catch_unwind(f) {
        Ok(Ok((evidence, message))) => emit_json(name, "passed", &evidence, &message),
        Ok(Err(message)) => {
            emit_json(name, "failed", &Evidence::default(), &message);
            panic!("{name}: {message}");
        }
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|value| (*value).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic without a string payload".to_string());
            emit_json(name, "failed", &Evidence::default(), &message);
            panic!("{name}: {message}");
        }
    }
}

fn write_fixture(path: &Path, bytes: usize) -> Result<(), String> {
    std::fs::create_dir_all(path.parent().unwrap_or(path))
        .map_err(|error| format!("create {}: {error}", path.display()))?;
    std::fs::write(path, vec![7u8; bytes])
        .map_err(|error| format!("write {}: {error}", path.display()))
}

fn path_keys(paths: &[String]) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = paths
        .iter()
        .map(|path| {
            provenance::path_component_key_for(Path::new(path), cfg!(target_os = "windows"))
        })
        .collect();
    keys.sort();
    keys
}

fn expected_keys(paths: &[PathBuf]) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = paths
        .iter()
        .map(|path| provenance::path_component_key_for(path, cfg!(target_os = "windows")))
        .collect();
    keys.sort();
    keys
}

fn rule_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let temp = TempCase::new("rules");
    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    FIXTURE_ROOT
        .set(root.clone())
        .map_err(|_| "fixture root already initialized")?;
    provenance::register_root(&root);

    let outer = root.join("Cache");
    let inner = outer.join("Cache");
    let team_a = root.join("team-a/Cache");
    let team_b = root.join("team-b/Cache");
    let storage = root.join("Service Worker/CacheStorage");
    let storage_child = storage.join("Data");
    for dir in [&inner, &team_a, &team_b, &storage_child] {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    write_fixture(&outer.join("outer.bin"), 1000)?;
    write_fixture(&inner.join("inner.bin"), 2000)?;
    write_fixture(&team_a.join("a.bin"), 3000)?;
    write_fixture(&team_b.join("b.bin"), 4000)?;
    write_fixture(&storage.join("storage.bin"), 5000)?;
    write_fixture(&storage_child.join("child.bin"), 6000)?;
    let untouched = root.join("keep-user-data");
    write_fixture(&untouched.join("sentinel.txt"), 32)?;

    // Load exactly one user rule through RuleScanner::new(). All built-in
    // roots are rejected by the fixture-only safety facade before traversal.
    let rule_json = json!([{
        "id": "e2e-nested-r19",
        "name_key": "e2e",
        "desc_key": "isolated E2E",
        "category": "构建缓存",
        "platform": "all",
        "roots": [root.to_string_lossy()],
        "patterns": ["Cache", "Service Worker/CacheStorage"],
        "min_size": 0,
        "risk": "Safe",
        "required_stopped_processes": []
    }]);
    let rule_path = isolated_home().join(".config/maclean/rules/e2e-nested.json");
    std::fs::write(&rule_path, serde_json::to_vec_pretty(&rule_json).unwrap())
        .map_err(|e| format!("write isolated user rule: {e}"))?;
    let _rule_cleanup = RuleFileCleanup { path: rule_path };

    // A function-local module keeps the source's internal #[cfg(test)] tests
    // out of this integration target's test list.  Their helper functions are
    // intentionally not referenced by this focused E2E.
    #[allow(dead_code)]
    #[path = "../src/rules/mod.rs"]
    mod rules_impl;

    use maclean_core::scanner::Scanner;
    let result = rules_impl::RuleScanner::new().scan();
    // 与 CLI scan_tab / GUI run_scanner 相同的扫描结果收尾：只登记本轮
    // 实际返回的对象，随后才允许删除闸门逐项复核。
    maclean_core::scanner::register_scan_item_candidates(&result.items);
    let expected = vec![
        outer.clone(),
        team_a.clone(),
        team_b.clone(),
        storage.clone(),
    ];
    let actual_paths: Vec<String> = result.items.iter().map(|item| item.path.clone()).collect();
    if path_keys(&actual_paths) != expected_keys(&expected) {
        return Err(format!(
            "nested/sibling dedup mismatch; expected {expected:#?}, got {actual_paths:#?}"
        ));
    }
    let expected_total: u64 = expected.iter().map(|path| scanner::dir_size(path)).sum();
    if result.total_size != expected_total {
        return Err(format!(
            "duplicate size accounting: expected {expected_total}, got {}",
            result.total_size
        ));
    }

    let wrong_operation = root.join("created-after-scan");
    write_fixture(&wrong_operation.join("keep.bin"), 16)?;
    if provenance::register_scan_candidates(provenance::ScanOperation::AppCache, [&wrong_operation])
        != 1
    {
        return Err("could not register operation-mismatch fixture".to_string());
    }
    let mismatch = safety::gate_batch_member(
        &wrong_operation.to_string_lossy(),
        "构建缓存",
        Some("app_residual"),
    );
    if mismatch.is_safe() {
        return Err("operation mismatch was incorrectly admitted".to_string());
    }
    // 未登记的新兄弟路径省略 operation 也不能退回扫描根/宽白名单。
    let unregistered = root.join("unregistered-after-scan");
    write_fixture(&unregistered.join("keep.bin"), 16)?;
    let omitted = safety::gate_batch_member(&unregistered.to_string_lossy(), "构建缓存", None);
    if omitted.is_safe() {
        return Err("unregistered path was admitted without operation".to_string());
    }

    let tracked = expected
        .iter()
        .cloned()
        .chain([
            untouched.clone(),
            wrong_operation.clone(),
            unregistered.clone(),
        ])
        .collect::<Vec<_>>();
    let mut evidence = Evidence {
        before: Evidence::existence(tracked.clone()),
        ..Evidence::default()
    };

    for item in &result.items {
        let decision = safety::gate_batch_member(&item.path, &item.category, None);
        if !decision.is_safe() {
            return Err(format!(
                "scanned candidate rejected at delete gate: {decision:?}"
            ));
        }
        let path = Path::new(&item.path);
        ops::best_effort_delete_with_reason(path)
            .map_err(|error| format!("first delete {} failed: {error:?}", item.path))?;
        ops::best_effort_delete_with_reason(path).map_err(|error| {
            format!("second delete {} was not idempotent: {error:?}", item.path)
        })?;
    }

    evidence.after = Evidence::existence(tracked);
    for path in &expected {
        if evidence.after.get(&path.to_string_lossy().into_owned()) != Some(&false) {
            return Err(format!(
                "candidate still exists after delete: {}",
                path.display()
            ));
        }
    }
    if evidence
        .after
        .get(&untouched.to_string_lossy().into_owned())
        != Some(&true)
    {
        return Err("unmatched sentinel was deleted".to_string());
    }
    for path in [&wrong_operation, &unregistered] {
        if evidence.after.get(&path.to_string_lossy().into_owned()) != Some(&true) {
            return Err(format!("rejected path was deleted: {}", path.display()));
        }
    }
    evidence.details = json!({
        "retained_candidates": actual_paths,
        "total_size": result.total_size,
        "delete_passes": 2,
        "negative_operation_mismatch_rejected": true,
        "negative_unregistered_without_operation_rejected": true,
        "sentinel_preserved": true,
    });
    Ok((
        evidence,
        "nested dedup, sibling retention and repeated delete passed".to_string(),
    ))
}

struct RuleFileCleanup {
    path: PathBuf,
}

impl Drop for RuleFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn e2e_windows_rule_nested_dedup_delete() {
    run_case("rule_nested_dedup_delete", rule_child);
}

#[cfg(windows)]
fn decode_reg_bytes(bytes: &[u8]) -> String {
    scanner::residual_match::decode_console_output(bytes)
}

#[cfg(windows)]
fn decode_reg_file_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        decode_reg_bytes(bytes)
    }
}

#[cfg(not(windows))]
fn decode_reg_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(not(windows))]
fn decode_reg_file_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn reg_command(args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("reg")
        .args(args)
        .output()
        .map_err(|error| format!("BLOCKED: unable to start reg.exe: {error}"))
}

fn reg_query(key: &str) -> Result<std::process::Output, String> {
    reg_command(&["query", key, "/s"])
}

fn reg_exists(key: &str) -> Result<bool, String> {
    let output = reg_query(key)?;
    if output.status.success() {
        return Ok(true);
    }
    let stdout = decode_reg_bytes(&output.stdout);
    let stderr = decode_reg_bytes(&output.stderr);
    if scanner::residual_match::reg_query_output_is_missing(&stdout, &stderr) {
        Ok(false)
    } else {
        Err(format!(
            "reg query failed for fixture and existence is uncertain: {}",
            stderr.trim()
        ))
    }
}

struct RegCleanup {
    vendor_key: String,
    created: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    acl_key: Option<String>,
    additional_keys: Vec<String>,
}

impl Drop for RegCleanup {
    fn drop(&mut self) {
        if self.created && cfg!(target_os = "windows") {
            // 先移除本用例添加的唯一 Deny Delete ACE，否则清理自身可能被 ACL 阻挡。
            #[cfg(windows)]
            if let Some(acl_key) = &self.acl_key {
                let _ = set_registry_delete_deny(acl_key, false);
            }
            // Only this run's unique vendor subtree is removed.
            let _ = Command::new("reg")
                .args(["delete", &self.vendor_key, "/f"])
                .output();
            for key in &self.additional_keys {
                let _ = Command::new("reg").args(["delete", key, "/f"]).output();
            }
        }
    }
}

#[cfg(windows)]
fn set_registry_delete_deny(key: &str, deny: bool) -> Result<(), String> {
    // 固定脚本；完整键路径只经环境变量传入。仅允许本测试的唯一 HKCU 子树。
    if !key.starts_with(r"HKCU\SOFTWARE\MacLeanE2E_")
        && !key.starts_with(r"HKCU\SOFTWARE\WOW6432Node\MacLeanE2E_")
    {
        return Err(format!("refusing ACL change outside unique fixture: {key}"));
    }
    let script = r#"
$ErrorActionPreference = 'Stop'
$full = $env:MACLEAN_E2E_ACL_KEY
if (-not $full.StartsWith('HKCU\')) { throw 'only HKCU fixture allowed' }
$sub = $full.Substring(5)
$rights = [System.Security.AccessControl.RegistryRights]::ReadPermissions -bor [System.Security.AccessControl.RegistryRights]::ChangePermissions
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey(
  $sub,
  [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree,
  $rights)
if ($null -eq $key) { throw "fixture key missing: $full" }
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$rule = New-Object System.Security.AccessControl.RegistryAccessRule(
  $identity,
  [System.Security.AccessControl.RegistryRights]::Delete,
  [System.Security.AccessControl.AccessControlType]::Deny)
$acl = $key.GetAccessControl()
if ($env:MACLEAN_E2E_ACL_DENY -eq '1') { [void]$acl.AddAccessRule($rule) }
else { $acl.RemoveAccessRuleAll($rule) }
$key.SetAccessControl($acl)
$key.Close()
[Console]::Out.WriteLine('{"aclUpdated":true}')
"#;
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("MACLEAN_E2E_ACL_KEY", key)
        .env("MACLEAN_E2E_ACL_DENY", if deny { "1" } else { "0" })
        .output()
        .map_err(|error| format!("spawn registry ACL script: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "registry ACL update failed deny={deny}: {}",
            decode_reg_bytes(&output.stderr)
        ));
    }
    Ok(())
}

struct RealRegTransport {
    queries: usize,
    backups: usize,
    deletes: usize,
}

impl scanner::residual_match::RegistryDeleteTransport for RealRegTransport {
    fn query(&mut self, key_path: &str) -> scanner::residual_match::RegCommandResult {
        self.queries += 1;
        match reg_query(key_path) {
            Ok(output) if output.status.success() => {
                scanner::residual_match::RegCommandResult::Success(decode_reg_bytes(&output.stdout))
            }
            Ok(output) => scanner::residual_match::RegCommandResult::Failed {
                stdout: decode_reg_bytes(&output.stdout),
                stderr: decode_reg_bytes(&output.stderr),
            },
            Err(error) => scanner::residual_match::RegCommandResult::SpawnError(error),
        }
    }

    fn backup(&mut self, key_path: &str) -> bool {
        self.backups += 1;
        #[cfg(target_os = "windows")]
        {
            platform::windows_backup::backup_registry_key(
                key_path,
                "windows-cleanup-e2e-before-delete",
            )
            .is_some()
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = key_path;
            false
        }
    }

    fn delete(&mut self, key_path: &str) -> scanner::residual_match::RegCommandResult {
        self.deletes += 1;
        match reg_command(&["delete", key_path, "/f"]) {
            Ok(output) if output.status.success() => {
                scanner::residual_match::RegCommandResult::Success(decode_reg_bytes(&output.stdout))
            }
            Ok(output) => scanner::residual_match::RegCommandResult::Failed {
                stdout: decode_reg_bytes(&output.stdout),
                stderr: decode_reg_bytes(&output.stderr),
            },
            Err(error) => scanner::residual_match::RegCommandResult::SpawnError(error),
        }
    }
}

fn query_fingerprint(key: &str) -> Result<String, String> {
    let output = reg_query(key)?;
    if !output.status.success() {
        return Err(format!(
            "reg query failed: {}",
            decode_reg_bytes(&output.stderr)
        ));
    }
    let stdout = decode_reg_bytes(&output.stdout);
    scanner::residual_match::registry_output_fingerprint(&stdout, key)
        .map_err(|error| format!("fingerprint parse failed: {error}"))
}

#[cfg(feature = "e2e-fixtures")]
fn admit_registry_fixture(alias: &str, fingerprint: &str, vendor_key: &str) -> Result<(), String> {
    use scanner::residual_match::{RegistryResidual, UninstallResidual};
    let residual = UninstallResidual {
        registry: vec![RegistryResidual {
            key_path: alias.to_string(),
            is_system: false,
            deletable: true,
            reason: String::new(),
            value_fingerprint: Some(fingerprint.to_string()),
        }],
        env_vars: Vec::new(),
        filesystem: Vec::new(),
    };
    scanner::windows_apps::e2e_begin_registry_fixture_round(&residual, vendor_key)
}

fn registry_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let vendor_key = format!(
        r"HKCU\SOFTWARE\MacLeanE2E_{}_{}",
        std::process::id(),
        nonce()
    );
    let key = format!(r"{vendor_key}\Product");
    let alias = key.replacen("HKCU", "HKEY_CURRENT_USER", 1);
    let backup_root = platform::local_app_data_dir().join("backup");
    let mut cleanup = RegCleanup {
        vendor_key: vendor_key.clone(),
        created: false,
        acl_key: None,
        additional_keys: Vec::new(),
    };

    if reg_exists(&vendor_key)? || reg_exists(&key)? {
        return Err(format!(
            "refusing to touch a pre-existing fixture key: {vendor_key}"
        ));
    }
    let add = reg_command(&[
        "add", &key, "/v", "Marker", "/t", "REG_SZ", "/d", "before", "/f",
    ])?;
    if !add.status.success() {
        return Err(format!(
            "BLOCKED: reg add fixture failed: {}",
            decode_reg_bytes(&add.stderr)
        ));
    }
    cleanup.created = true;
    let child = format!("{key}\\Child");
    let add_child = reg_command(&[
        "add",
        &child,
        "/v",
        "ChildValue",
        "/t",
        "REG_DWORD",
        "/d",
        "1",
        "/f",
    ])?;
    if !add_child.status.success() {
        return Err("could not create registry child fixture".to_string());
    }
    // 多类型值用于验证真实 .reg 编码/导入，不只验证 REG_SZ 字符串。
    for (value_name, value_type, data) in [
        ("ExpandValue", "REG_EXPAND_SZ", r"%LOCALAPPDATA%\MacLeanE2E"),
        ("BinaryValue", "REG_BINARY", "0102aaff"),
        ("MultiValue", "REG_MULTI_SZ", "alpha\\0beta\\0"),
    ] {
        let added = reg_command(&[
            "add", &key, "/v", value_name, "/t", value_type, "/d", data, "/f",
        ])?;
        if !added.status.success() {
            return Err(format!("could not create {value_type} fixture"));
        }
    }

    let before_exists = reg_exists(&key)?;
    // Capture and verify through the long hive alias so the changed-value
    // rejection below cannot be explained by different header spelling.
    let original = query_fingerprint(&alias)?;
    let mut evidence = Evidence {
        before: BTreeMap::from([(key.clone(), before_exists)]),
        ..Evidence::default()
    };

    // The old public entry has no scan snapshot and must remain fail-closed.
    let (unadmitted_ok, _unadmitted_message) =
        scanner::windows_apps::delete_registry_residual_with_snapshot(&alias, Some(&original));
    if unadmitted_ok {
        return Err("registry entry without scan admission unexpectedly succeeded".to_string());
    }
    admit_registry_fixture(&alias, &original, &vendor_key)?;

    let mut transport = RealRegTransport {
        queries: 0,
        backups: 0,
        deletes: 0,
    };
    if !platform::reg_safety::key_is_within(&alias, &key)
        || !platform::reg_safety::key_is_within(&key, &alias)
    {
        return Err("HKCU/HKEY_CURRENT_USER aliases were not canonicalized".to_string());
    }
    let sibling = format!(r"{vendor_key}\Sibling");
    if platform::reg_safety::key_is_within(&sibling, &key) {
        return Err("registry containment accepted a sibling subtree".to_string());
    }

    let tamper = reg_command(&[
        "add", &key, "/v", "Marker", "/t", "REG_SZ", "/d", "after", "/f",
    ])?;
    if !tamper.status.success() {
        return Err("could not mutate registry fingerprint fixture".to_string());
    }
    let (changed_ok, changed_message) =
        scanner::windows_apps::delete_registry_residual_with_transport(
            &alias,
            Some(&original),
            &mut transport,
        );
    if changed_ok || !changed_message.contains("发生变化") {
        return Err(format!(
            "changed registry value was not rejected: ok={changed_ok}, {changed_message}"
        ));
    }
    if transport.deletes != 0 || transport.backups != 0 {
        return Err("value mismatch reached backup/delete".to_string());
    }
    if !reg_exists(&key)? {
        return Err("registry key disappeared after rejected deletion".to_string());
    }

    let current = query_fingerprint(&alias)?;
    if current == original {
        return Err("fixture mutation did not change subtree fingerprint".to_string());
    }
    // 模拟用户重新扫描后确认当前指纹；不更新 admission 就仍应拒绝。
    admit_registry_fixture(&alias, &current, &vendor_key)?;
    let (deleted_ok, deleted_message) =
        scanner::windows_apps::delete_registry_residual_with_transport(
            &alias,
            Some(&current),
            &mut transport,
        );
    if !deleted_ok {
        return Err(format!("valid snapshot deletion failed: {deleted_message}"));
    }
    if reg_exists(&key)? {
        return Err("registry key still exists after successful delete".to_string());
    }
    if transport.backups != 1 || transport.deletes != 1 {
        return Err(format!(
            "unexpected backup/delete counts: backups={}, deletes={}",
            transport.backups, transport.deletes
        ));
    }
    let backup_files = std::fs::read_dir(backup_root.join("registry"))
        .map_err(|error| format!("isolated registry backup dir missing: {error}"))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().map(|ext| ext == "reg").unwrap_or(false))
        .collect::<Vec<_>>();
    if backup_files.len() != 1
        || !backup_files[0].starts_with(&backup_root)
        || !backup_root.starts_with(isolated_home())
    {
        return Err(format!(
            "registry backup was not isolated under {}: {backup_files:#?}",
            isolated_home().display()
        ));
    }
    let manifest = backup_root.join("manifest.json");
    let manifest_text = std::fs::read_to_string(&manifest)
        .map_err(|error| format!("isolated backup manifest missing: {error}"))?;
    let manifest: platform::reg_safety::RegBackupManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("invalid isolated backup manifest: {error}"))?;
    if !manifest.entries.iter().any(|entry| {
        entry.reg_key.eq_ignore_ascii_case(&alias) || entry.reg_key.eq_ignore_ascii_case(&key)
    }) {
        return Err("backup manifest does not identify the test key".to_string());
    }

    // 此时键仍处于已删除状态，重复调用必须 no-op，不得再次备份或执行 reg delete。
    let (repeat_ok, repeat_message) =
        scanner::windows_apps::delete_registry_residual_with_transport(
            &key,
            Some(&current),
            &mut transport,
        );
    if !repeat_ok {
        return Err(format!(
            "repeat registry delete was not idempotent: {repeat_message}"
        ));
    }
    if transport.deletes != 1 || transport.backups != 1 {
        return Err("already-absent repeat must not backup/delete again".to_string());
    }

    // 选择 manifest 中本键对应的最新备份，避免把并行/历史测试的 .reg 导入。
    let backup_path = manifest
        .entries
        .iter()
        .find_map(|entry| {
            if entry.reg_key.eq_ignore_ascii_case(&alias)
                || entry.reg_key.eq_ignore_ascii_case(&key)
            {
                let path = PathBuf::from(&entry.reg_file);
                (path.extension().map(|e| e == "reg").unwrap_or(false) && path.is_file())
                    .then_some(path)
            } else {
                None
            }
        })
        .or_else(|| {
            backup_files
                .iter()
                .find(|path| {
                    std::fs::read_to_string(path)
                        .map(|text| {
                            text.to_ascii_uppercase()
                                .contains(&key.to_ascii_uppercase())
                        })
                        .unwrap_or(false)
                })
                .cloned()
        })
        .ok_or_else(|| "no readable .reg backup for the exact fixture key".to_string())?;
    let import = Command::new("reg")
        .args(["import", &backup_path.to_string_lossy()])
        .output()
        .map_err(|error| format!("reg import backup spawn failed: {error}"))?;
    if !import.status.success() {
        return Err(format!(
            "reg import verified backup failed: {}",
            decode_reg_bytes(&import.stderr)
        ));
    }
    if !reg_exists(&key)? || !reg_exists(&child)? {
        return Err("reg import did not restore key and child".to_string());
    }
    for (value_name, value_type, _) in [
        ("Marker", "REG_SZ", ""),
        ("ExpandValue", "REG_EXPAND_SZ", ""),
        ("BinaryValue", "REG_BINARY", ""),
        ("MultiValue", "REG_MULTI_SZ", ""),
        ("ChildValue", "REG_DWORD", ""),
    ] {
        let output = reg_query(&key)?;
        let text = decode_reg_bytes(&output.stdout);
        if !text.contains(value_name) {
            return Err(format!(
                "reg import did not restore {value_name} ({value_type})"
            ));
        }
    }
    let restored = query_fingerprint(&alias)?;
    if restored != current {
        return Err("reg import did not reproduce the pre-delete subtree fingerprint".to_string());
    }

    let remove_vendor = reg_command(&["delete", &vendor_key, "/f"])?;
    if !remove_vendor.status.success() {
        return Err(format!(
            "could not remove unique vendor fixture key: {}",
            decode_reg_bytes(&remove_vendor.stderr)
        ));
    }
    cleanup.created = false;
    evidence.after = BTreeMap::from([
        (key.clone(), reg_exists(&key)?),
        (vendor_key.clone(), reg_exists(&vendor_key)?),
    ]);
    evidence.details = json!({
        "alias_used_for_mismatch": alias,
        "changed_fingerprint_rejected": true,
        "snapshotless_public_entry_rejected": true,
        "real_reg_backup_succeeded": true,
        "real_reg_import_succeeded": true,
        "restored_value_types": ["REG_SZ", "REG_EXPAND_SZ", "REG_BINARY", "REG_MULTI_SZ", "REG_DWORD"],
        "restored_child_key": true,
        "restored_subtree_fingerprint_matches": true,
        "backup_imported": backup_path,
        "delete_calls": transport.deletes,
        "repeat_delete_noop": true,
    });
    Ok((
        evidence,
        "HKCU-only alias/fingerprint rejection and repeated delete passed".to_string(),
    ))
}

#[cfg(windows)]
fn registry_wow64_acl_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let unique = format!("MacLeanE2E_{}_{}", std::process::id(), nonce());
    let wow_root = format!(r"HKCU\SOFTWARE\WOW6432Node\{unique}");
    let product = format!(r"{wow_root}\WowProduct");
    if reg_exists(&wow_root)? {
        return Err(format!("refusing pre-existing WOW64 fixture: {wow_root}"));
    }
    let mut cleanup = RegCleanup {
        vendor_key: wow_root.clone(),
        created: false,
        acl_key: Some(product.clone()),
        additional_keys: vec![format!(r"HKCU\SOFTWARE\{unique}")],
    };
    // 只在显式 WOW6432Node 下创建本次唯一子树。此前实测该 runner 的 32 位
    // reg 写 HKCU\SOFTWARE\<unique> 后，64 位显式 WOW6432Node 并不可见，
    // 因此不把“HKCU 重定向必然发生”当成通过前提；重定向矩阵另行验收。
    let add = reg_command(&[
        "add",
        &product,
        "/v",
        "WowMarker",
        "/t",
        "REG_SZ",
        "/d",
        "wow64",
        "/f",
    ])?;
    if !add.status.success() {
        return Err(format!(
            "explicit WOW6432Node fixture creation failed: {}",
            decode_reg_bytes(&add.stderr)
        ));
    }
    cleanup.created = true;
    if !reg_exists(&product)? {
        return Err(format!("created WOW64 fixture is not visible: {product}"));
    }
    let fingerprint = query_fingerprint(&product)?;
    admit_registry_fixture(&product, &fingerprint, &wow_root)?;
    set_registry_delete_deny(&product, true)?;

    let mut transport = RealRegTransport {
        queries: 0,
        backups: 0,
        deletes: 0,
    };
    let (denied_ok, denied_message) =
        scanner::windows_apps::delete_registry_residual_with_transport(
            &product,
            Some(&fingerprint),
            &mut transport,
        );
    if denied_ok || !reg_exists(&product)? {
        return Err(format!(
            "Deny Delete did not preserve key: ok={denied_ok}, message={denied_message}"
        ));
    }
    if transport.deletes == 0 {
        return Err("ACL negative test did not reach reg delete".to_string());
    }
    let denied_backups = transport.backups;
    set_registry_delete_deny(&product, false)?;
    let (deleted_ok, deleted_message) =
        scanner::windows_apps::delete_registry_residual_with_transport(
            &product,
            Some(&fingerprint),
            &mut transport,
        );
    if !deleted_ok || reg_exists(&product)? {
        return Err(format!(
            "delete after removing Deny Delete failed: {deleted_message}"
        ));
    }
    let backup_root = platform::local_app_data_dir().join("backup");
    let manifest = backup_root.join("manifest.json");
    let manifest_text = std::fs::read_to_string(&manifest)
        .map_err(|error| format!("backup manifest missing: {error}"))?;
    let manifest: platform::reg_safety::RegBackupManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| format!("invalid backup manifest: {error}"))?;
    let backup_path = manifest
        .entries
        .iter()
        .filter(|entry| entry.reg_key.eq_ignore_ascii_case(&product))
        .filter_map(|entry| {
            let path = PathBuf::from(&entry.reg_file);
            (path.is_file() && path.starts_with(&backup_root)).then_some(path)
        })
        .max_by_key(|path| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        })
        .ok_or_else(|| "no isolated backup for WOW64 ACL fixture".to_string())?;
    let import = Command::new("reg")
        .args(["import", &backup_path.to_string_lossy()])
        .output()
        .map_err(|error| format!("reg import spawn failed: {error}"))?;
    if !import.status.success() || !reg_exists(&product)? {
        return Err(format!(
            "WOW64 key restore failed: {}",
            decode_reg_bytes(&import.stderr)
        ));
    }
    if query_fingerprint(&product)? != fingerprint {
        return Err("WOW64 restored fingerprint differs".to_string());
    }
    cleanup.created = true;
    let evidence = Evidence {
        before: BTreeMap::from([(product.clone(), true)]),
        after: BTreeMap::from([
            (product.clone(), reg_exists(&product)?),
            (wow_root.clone(), reg_exists(&wow_root)?),
        ]),
        details: json!({
            "explicit_wow6432node_unique_hkcu_subtree_tested": true,
            "wow64_registry_view_redirection_tested": false,
            "deny_delete_result": denied_message,
            "denied_key_preserved": true,
            "delete_attempts_while_denied": 1,
            "backups_before_denied_delete": denied_backups,
            "delete_after_acl_removed_succeeded": true,
            "reg_import_restored_wow64_key": true,
            "restored_fingerprint_matches": true,
            "hklm_tested": false,
            "system_restore_tested": false,
        }),
    };
    Ok((
        evidence,
        "explicit WOW6432Node unique HKCU subtree: Deny Delete negative/positive/restore passed"
            .to_string(),
    ))
}

#[test]
#[cfg_attr(
    not(target_os = "windows"),
    ignore = "requires Windows WOW6432Node/HKCU ACL"
)]
fn e2e_windows_registry_wow64_acl() {
    if !cfg!(target_os = "windows") {
        emit_json(
            "registry_wow64_acl",
            "skipped",
            &Evidence::default(),
            "Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_case("registry_wow64_acl", registry_wow64_acl_child);
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows reg.exe/HKCU")]
fn e2e_windows_registry_alias_fingerprint() {
    if !cfg!(target_os = "windows") {
        let evidence = Evidence {
            details: json!({"skipped_reason": "reg.exe and HKCU fixture require Windows"}),
            ..Evidence::default()
        };
        emit_json(
            "registry_alias_fingerprint",
            "skipped",
            &evidence,
            "SKIPPED: reg.exe/HKCU only available on Windows",
        );
        return;
    }
    run_case("registry_alias_fingerprint", registry_child);
}

fn recycle_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    if !cfg!(debug_assertions) {
        return Err(
            "BLOCKED: isolated recycle sink is compiled only in debug builds; refusing real SHFileOperation"
                .to_string(),
        );
    }
    let temp = TempCase::new("recycle");
    let sink = temp.path().join("isolated-recycle-sink");
    std::fs::create_dir_all(&sink).map_err(|e| e.to_string())?;
    let _env = EnvRestore::set("MACLEAN_TEST_TRASH_DIR", &sink);

    let source = temp.path().join("temporary-file.txt");
    write_fixture(&source, 128)?;
    let missing = temp.path().join("missing-negative.txt");
    let mut evidence = Evidence {
        before: Evidence::existence([source.clone(), missing.clone()]),
        ..Evidence::default()
    };

    let moved = platform::move_to_trash(&source.to_string_lossy());
    if !moved {
        return Err("isolated move_to_trash returned false for temporary file".to_string());
    }
    let recycled = sink.join("temporary-file.txt");
    if source.exists() || !recycled.is_file() {
        return Err(format!(
            "isolated recycle state mismatch: source_exists={}, sink_exists={}",
            source.exists(),
            recycled.is_file()
        ));
    }

    let missing_result = platform::move_to_trash(&missing.to_string_lossy());
    if missing_result || missing.exists() {
        return Err("missing-path negative case was not rejected".to_string());
    }

    evidence.after = Evidence::existence([source, recycled, missing]);
    evidence.details = json!({
        "mode": "debug MACLEAN_TEST_TRASH_DIR rename sink",
        "system_recycle_bin_touched": false,
        "file_move_passed": true,
        "missing_path_rejected": true,
    });
    Ok((
        evidence,
        "isolated temporary-file recycle sink passed; not a system recycle test".to_string(),
    ))
}

#[cfg(windows)]
fn run_recycle_shell_script(
    action: &str,
    name: &std::ffi::OsStr,
    deleted_from: &Path,
    item_path: Option<&str>,
) -> Result<Value, String> {
    // 固定脚本，测试数据只经环境变量传入。只枚举 maclean-rb- 测试前缀项；
    // Rust 再精确比较 Name/DeletedFrom，restore 使用查询得到的唯一 $R 路径。
    // 绝不清空回收站、枚举其他前缀或按时间批量处理。
    let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$action = $env:MACLEAN_RB_ACTION
$wantName = $env:MACLEAN_RB_NAME
$wantFrom = [System.IO.Path]::GetFullPath($env:MACLEAN_RB_FROM).TrimEnd('\')
$wantItemPath = $env:MACLEAN_RB_ITEM_PATH
$shell = New-Object -ComObject Shell.Application
$bin = $shell.Namespace(0xA)
if ($null -eq $bin) { throw 'Recycle Bin namespace unavailable' }
$diagnostics = @()
foreach ($item in $bin.Items()) {
  $itemName = [string]$item.Name
  if ($itemName -ne $wantName -and -not $itemName.StartsWith('maclean-rb-')) { continue }
  $from = [string]$item.ExtendedProperty('System.Recycle.DeletedFrom')
  $detailsFrom = [string]$bin.GetDetailsOf($item, 1)
  $fromFull = try { [System.IO.Path]::GetFullPath($from).TrimEnd('\') } catch { $from }
  $matchesFrom = [string]::Equals($fromFull, $wantFrom, [System.StringComparison]::OrdinalIgnoreCase)
  $verbs = @()
  foreach ($v in $item.Verbs()) { $verbs += [string]$v.Name }
  $record = [pscustomobject]@{
    name = $itemName
    path = [string]$item.Path
    deletedFrom = $from
    detailsFrom = $detailsFrom
    fromFull = $fromFull
    expectedFrom = $wantFrom
    matchesFrom = $matchesFrom
    deleted = [string]$item.ExtendedProperty('System.Recycle.DateDeleted')
    verbs = $verbs
    item = $item
  }
  $diagnostics += $record
}
if ($action -eq 'query') {
  # 只输出本次测试前缀项；名称/来源的最终精确比较由 Rust 端完成。
  $out = @($diagnostics | ForEach-Object {
    [pscustomobject]@{ name=$_.name; path=$_.path; deletedFrom=$_.deletedFrom; detailsFrom=$_.detailsFrom; fromFull=$_.fromFull; expectedFrom=$_.expectedFrom; matchesFrom=$_.matchesFrom; deleted=$_.deleted; verbs=$_.verbs }
  })
  if ($out.Count -eq 0) { [Console]::Out.WriteLine('[]') }
  else { [Console]::Out.WriteLine(($out | ConvertTo-Json -Compress -Depth 4)) }
  exit 0
}
if ($action -eq 'restore') {
  $matched = @($diagnostics | Where-Object { $_.matchesFrom -and $_.path -eq $wantItemPath })
  if ($matched.Count -ne 1) {
    $diag = @($diagnostics | ForEach-Object {
      [pscustomobject]@{ name=$_.name; deletedFrom=$_.deletedFrom; detailsFrom=$_.detailsFrom; fromFull=$_.fromFull; expectedFrom=$_.expectedFrom; matchesFrom=$_.matchesFrom }
    }) | ConvertTo-Json -Compress -Depth 4
    throw "restore requires exactly one match, got $($matched.Count); diagnostics=$diag"
  }
  $item = $matched[0].item
  $verb = $null
  foreach ($v in $item.Verbs()) {
    $n = ([string]$v.Name).Replace('&','')
    if ($n -match '^(Restore|还原|恢复)(\s|\(|$)') { $verb = $v; break }
  }
  if ($null -eq $verb) {
    throw ('restore verb unavailable; verbs=' + (($found[0].verbs) -join ' | '))
  }
  $verb.DoIt()
  [Console]::Out.WriteLine('{"invoked":true}')
  exit 0
}
throw "unknown action $action"
"#;
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("MACLEAN_RB_ACTION", action)
        .env("MACLEAN_RB_NAME", name)
        .env("MACLEAN_RB_FROM", deleted_from)
        .env("MACLEAN_RB_ITEM_PATH", item_path.unwrap_or(""))
        .output()
        .map_err(|error| format!("spawn recycle shell: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with('[') || line.starts_with('{'))
        .unwrap_or("");
    if !output.status.success() || line.is_empty() {
        return Err(format!(
            "recycle shell {action} failed code={:?}: stdout={stdout} stderr={stderr}",
            output.status.code()
        ));
    }
    serde_json::from_str(line).map_err(|error| {
        format!("invalid recycle shell JSON: {error}; stdout={stdout}; stderr={stderr}")
    })
}

fn recycle_matched_entries(query: &Value, expected_name: &str) -> Result<Vec<Value>, String> {
    let values = match query {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        Value::Object(_) => vec![query.clone()],
        _ => return Err(format!("unexpected recycle query JSON: {query}")),
    };
    let mut matched = Vec::new();
    let expected_stem = expected_name.strip_suffix(".txt");
    for entry in values {
        let Some(entry_name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        // Shell.Application 的 item.Name 会遵循“隐藏已知文件类型扩展名”，
        // 因此 .txt 可能显示为不含扩展名。只对本用例固定的 .txt 放宽这一种
        // 显示差异；nonce 主体和 DeletedFrom 仍必须精确匹配。
        let name_matches =
            entry_name == expected_name || expected_stem.is_some_and(|stem| entry_name == stem);
        if !name_matches {
            continue;
        }
        // 查询会返回同前缀的其他 nonce 项和 matchesFrom=false 的诊断项；
        // 绝不能把这些记录当成匹配或还原成功。
        match entry.get("matchesFrom").and_then(Value::as_bool) {
            Some(true) => matched.push(entry),
            Some(false) => {}
            None => return Err(format!("recycle entry lacks explicit matchesFrom: {entry}")),
        }
    }
    Ok(matched)
}

#[cfg(test)]
mod recycle_query_filter_tests {
    use super::recycle_matched_entries;
    use serde_json::json;

    #[test]
    fn only_explicit_matching_origin_counts() {
        let query = json!([
            {"name":"same","matchesFrom":true,"deleted":"now"},
            {"name":"same.txt","matchesFrom":true,"deleted":"now"},
            {"name":"same","matchesFrom":false,"deleted":"now"},
            {"name":"same","matchesFrom":false}
        ]);
        let matched = recycle_matched_entries(&query, "same.txt").expect("valid explicit flags");
        assert_eq!(matched.len(), 2, "允许 .txt 显示名带或不带扩展名");
        assert!(matched.iter().all(|entry| entry["matchesFrom"] == true));
        assert!(recycle_matched_entries(&json!([{"name":"same.txt"}]), "same.txt").is_err());
        assert!(recycle_matched_entries(&json!({"name":"same.txt"}), "same.txt").is_err());
        assert_eq!(
            recycle_matched_entries(&json!([]), "same.txt")
                .unwrap()
                .len(),
            0
        );
        for other in ["same.exe", "same-other", "other-nonce"] {
            assert_eq!(
                recycle_matched_entries(&json!([{"name":other,"matchesFrom":true}]), "same.txt")
                    .unwrap()
                    .len(),
                0,
                "other name must not match: {other}"
            );
        }
    }
}

#[cfg(windows)]
fn system_recycle_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let _no_sink = EnvRestore::unset("MACLEAN_TEST_TRASH_DIR");
    let temp = TempCase::new("system-recycle");
    let name_text = format!("maclean-rb-{}.txt", nonce());
    let source_dir = temp.path().join("source-dir");
    let other_dir = temp.path().join("other-dir");
    std::fs::create_dir_all(&source_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&other_dir).map_err(|e| e.to_string())?;
    let source = source_dir.join(&name_text);
    let other = other_dir.join(&name_text);
    let missing = temp.path().join("missing-negative.txt");
    let payload = b"source payload \xF0\x9F\x93\xA6\r\n";
    let other_payload = b"other same-name payload\r\n";
    std::fs::write(&source, payload).map_err(|e| e.to_string())?;
    std::fs::write(&other, other_payload).map_err(|e| e.to_string())?;
    let original_dir = source.parent().ok_or("missing parent")?.to_path_buf();
    let name = source
        .file_name()
        .ok_or("missing file name")?
        .to_os_string();
    let before = Evidence::existence([source.clone(), other.clone(), missing.clone()]);

    let missing_ok = platform::move_to_trash(&missing.to_string_lossy());
    if missing_ok {
        return Err("missing path unexpectedly reported recycled".to_string());
    }
    let moved = platform::move_many_to_trash(&[
        source.to_string_lossy().into_owned(),
        other.to_string_lossy().into_owned(),
    ]);
    if moved != vec![true, true] || source.exists() || other.exists() {
        return Err(format!(
            "real recycle did not confirm/remove both sources: {moved:?}"
        ));
    }

    let query = run_recycle_shell_script("query", &name, &original_dir, None)?;
    let entries = recycle_matched_entries(&query, &name_text)?;
    if entries.len() != 1 {
        return Err(format!(
            "DeletedFrom filter failed: expected one source among same-name pair, got {}: {query}",
            entries.len()
        ));
    }
    let other_query = run_recycle_shell_script("query", &name, &other_dir, None)?;
    let other_entries = recycle_matched_entries(&other_query, &name_text)?;
    if other_entries.len() != 1 {
        return Err(format!("other same-name fixture missing: {other_query}"));
    }
    let deleted = entries[0]["deleted"].as_str().unwrap_or("");
    if deleted.is_empty() {
        return Err(format!(
            "matched item lacks System.Recycle.DateDeleted: {query}"
        ));
    }
    // 唯一 nonce 文件名 + DeletedFrom 已足够精确；再要求删除时间字段存在。

    let source_item_path = entries[0]["path"]
        .as_str()
        .ok_or("matched source lacks recycle item path")?;
    run_recycle_shell_script("restore", &name, &original_dir, Some(source_item_path))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !source.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !source.is_file() {
        return Err("source restore verb invoked but file did not return within 30s".to_string());
    }
    if std::fs::read(&source).map_err(|e| e.to_string())? != payload {
        return Err(
            "source restored payload differs; same-name item may have been swapped".to_string(),
        );
    }
    if other.exists() {
        return Err("restoring source unexpectedly restored the other same-name item".to_string());
    }

    let other_item_path = other_entries[0]["path"]
        .as_str()
        .ok_or("matched other item lacks recycle path")?;
    run_recycle_shell_script("restore", &name, &other_dir, Some(other_item_path))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !other.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !other.is_file() || std::fs::read(&other).map_err(|e| e.to_string())? != other_payload {
        return Err(
            "other same-name item was not independently restored with its own payload".to_string(),
        );
    }
    let after_restore = run_recycle_shell_script("query", &name, &original_dir, None)?;
    let remaining = recycle_matched_entries(&after_restore, &name_text)?.len();
    let after_other = run_recycle_shell_script("query", &name, &other_dir, None)?;
    let other_remaining = recycle_matched_entries(&after_other, &name_text)?.len();
    if remaining != 0 || other_remaining != 0 {
        return Err(format!(
            "recycle items still present after restore: source={after_restore}, other={after_other}"
        ));
    }

    let evidence = Evidence {
        before,
        after: Evidence::existence([source.clone(), other.clone(), missing.clone()]),
        details: json!({
            "mode": "real Windows system recycle bin, two unique same-name files in distinct dirs",
            "system_recycle_bin_touched": true,
            "other_items_deleted_or_emptied": false,
            "missing_path_rejected": !missing_ok,
            "recycle_reported": moved,
            "source_match_count": entries.len(),
            "other_match_count": other_entries.len(),
            "deleted_from": entries[0]["deletedFrom"],
            "date_deleted": deleted,
            "restore_verb_invoked": true,
            "same_name_deleted_from_filter_passed": true,
            "source_and_other_restored_with_own_payloads": true,
            "remaining_matching_items": remaining,
            "remaining_other_items": other_remaining,
            "source": source,
            "other": other,
        }),
    };
    Ok((
        evidence,
        "real system recycle: same-name files in distinct dirs independently located/restored; missing rejected"
            .to_string(),
    ))
}

#[cfg(windows)]
struct TaskCleanup {
    names: Vec<String>,
}

#[cfg(windows)]
impl Drop for TaskCleanup {
    fn drop(&mut self) {
        for name in &self.names {
            // 只删除本用例创建的唯一 MacLeanE2E_ 任务名。
            if name.starts_with("MacLeanE2E_") {
                let _ = Command::new("schtasks")
                    .args(["/delete", "/tn", name, "/f"])
                    .output();
            }
        }
    }
}

#[cfg(windows)]
fn schtasks_exists(name: &str) -> Result<bool, String> {
    let output = Command::new("schtasks")
        .args(["/query", "/tn", name])
        .output()
        .map_err(|error| format!("schtasks query spawn failed: {error}"))?;
    Ok(output.status.success())
}

#[cfg(windows)]
fn find_test_task(
    items: &[scanner::startup::StartupItem],
    name: &str,
) -> Option<scanner::startup::StartupItem> {
    let id = format!("win:scheduled_task:\\{name}");
    items
        .iter()
        .find(|item| item.plist.to_string_lossy().eq_ignore_ascii_case(&id))
        .cloned()
}

#[cfg(windows)]
fn wait_task_enabled(name: &str, expected: bool) -> Result<scanner::startup::StartupItem, String> {
    let mut last = None;
    for _ in 0..40 {
        let scan = scanner::windows_startup::scan_windows_startup().into_scan();
        if let Some(item) = find_test_task(&scan.items, name) {
            if item.enabled == expected {
                return Ok(item);
            }
            last = Some(item.enabled);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(format!(
        "task {name} did not reach enabled={expected}; last={last:?}"
    ))
}

#[cfg(windows)]
fn scheduled_task_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let unique = format!("MacLeanE2E_{}_{}", std::process::id(), nonce());
    let name_a = format!("{unique}_A");
    let name_b = format!("{unique}_B");
    for name in [&name_a, &name_b] {
        if schtasks_exists(name)? {
            return Err(format!("refusing pre-existing unique task: {name}"));
        }
    }
    let cleanup = TaskCleanup {
        names: vec![name_a.clone(), name_b.clone()],
    };
    for name in [&name_a, &name_b] {
        let create = Command::new("schtasks")
            .args([
                "/create",
                "/tn",
                name,
                "/tr",
                "cmd.exe /c exit 0",
                "/sc",
                "once",
                "/st",
                "23:59",
                "/f",
            ])
            .output()
            .map_err(|error| format!("schtasks create spawn failed: {error}"))?;
        if !create.status.success() {
            return Err(format!(
                "create isolated task {name} failed: {}",
                decode_reg_bytes(&create.stderr)
            ));
        }
    }

    let item_a = wait_task_enabled(&name_a, true)?;
    let item_b = wait_task_enabled(&name_b, true)?;
    if let Err(error) = scanner::windows_startup::set_windows_startup_enabled(&item_a, false) {
        return Err(format!("disable existing task failed: {error}"));
    }
    let disabled_a = wait_task_enabled(&name_a, false)?;
    let still_enabled_b = wait_task_enabled(&name_b, true)?;

    let mut missing = item_a.clone();
    missing.plist = PathBuf::from(format!("win:scheduled_task:\\{unique}_missing"));
    let missing_result = scanner::windows_startup::set_windows_startup_enabled(&missing, false);
    if missing_result.is_ok() {
        return Err("missing task disable falsely reported success".to_string());
    }

    if let Err(error) = scanner::windows_startup::set_windows_startup_enabled(&disabled_a, true) {
        return Err(format!("re-enable existing task failed: {error}"));
    }
    let enabled_a = wait_task_enabled(&name_a, true)?;

    for name in [&name_a, &name_b] {
        let delete = Command::new("schtasks")
            .args(["/delete", "/tn", name, "/f"])
            .output()
            .map_err(|error| format!("schtasks delete spawn failed: {error}"))?;
        if !delete.status.success() || schtasks_exists(name)? {
            return Err(format!("failed to delete isolated task {name}"));
        }
    }
    drop(cleanup);

    let evidence = Evidence {
        before: BTreeMap::from([(name_a.clone(), true), (name_b.clone(), true)]),
        after: BTreeMap::from([
            (format!("{name_a}_exists"), schtasks_exists(&name_a)?),
            (format!("{name_b}_exists"), schtasks_exists(&name_b)?),
        ]),
        details: json!({
            "scan_found_both_unique_tasks": true,
            "initial_enabled_a": item_a.enabled,
            "initial_enabled_b": item_b.enabled,
            "disabled_a_observed": !disabled_a.enabled,
            "sibling_b_still_enabled": still_enabled_b.enabled,
            "reenabled_a_observed": enabled_a.enabled,
            "missing_task_error": missing_result.err(),
            "both_unique_tasks_deleted": true,
            "other_tasks_modified": false,
            "logoff_logon_tested": false,
        }),
    };
    Ok((
        evidence,
        "isolated scheduled tasks: scan/disable/sibling-preserve/enable and missing-task failure passed"
            .to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows schtasks")]
fn e2e_windows_scheduled_task_lifecycle() {
    if !cfg!(target_os = "windows") {
        emit_json(
            "scheduled_task_lifecycle",
            "skipped",
            &Evidence::default(),
            "Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_case("scheduled_task_lifecycle", scheduled_task_child);
}

#[cfg(windows)]
#[test]
#[ignore = "explicit: touches the real system recycle bin for one unique temporary file"]
fn e2e_windows_system_recycle_restore_opt_in() {
    if std::env::var("MACLEAN_E2E_REAL_RECYCLE").as_deref() != Ok("1") {
        panic!("set MACLEAN_E2E_REAL_RECYCLE=1 explicitly; this test touches the real recycle bin");
    }
    run_case("system_recycle_restore", system_recycle_child);
}

#[cfg(windows)]
struct LockedFileProcess(std::process::Child);

#[cfg(windows)]
impl Drop for LockedFileProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(windows)]
fn locked_file_child() -> Result<(TempCase, PathBuf, PathBuf, LockedFileProcess), String> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let temp = TempCase::new("locked-delete");
    let root = temp.path().join("candidates");
    let locked = root.join("occupied.bin");
    let free = root.join("free.bin");
    write_fixture(&locked, 128)?;
    write_fixture(&free, 128)?;
    provenance::register_root(&root);
    provenance::register_scan_candidates(provenance::ScanOperation::General, [&locked, &free]);

    let script = r#"
$ErrorActionPreference = 'Stop'
$path = $env:MACLEAN_E2E_LOCK_PATH
$stream = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::Read)
Write-Output 'MACLEAN_LOCK_READY'
$Console = [System.Console]::OpenStandardInput()
$buffer = New-Object byte[] 1
while ($true) {
  $read = $Console.Read($buffer, 0, 1)
  if ($read -le 0) { break }
  if ($buffer[0] -eq 81) { break }
}
$stream.Dispose()
"#;
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("MACLEAN_E2E_LOCK_PATH", &locked)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn lock holder: {error}"))?;
    let stdout = child.stdout.take().ok_or("lock holder stdout missing")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    if read == 0 || !line.contains("MACLEAN_LOCK_READY") {
        let mut stderr = String::new();
        if let Some(mut err) = child.stderr.take() {
            use std::io::Read;
            let _ = err.read_to_string(&mut stderr);
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("lock holder not ready: {line} {stderr}"));
    }
    Ok((temp, locked, free, LockedFileProcess(child)))
}

#[cfg(windows)]
fn locked_delete_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let (temp, locked, free, mut holder) = locked_file_child()?;
    let _ = &temp;
    let mut evidence = Evidence {
        before: Evidence::existence([locked.clone(), free.clone()]),
        ..Evidence::default()
    };

    let locked_first = ops::best_effort_delete_with_reason(&locked);
    if locked_first.is_ok() || !locked.exists() {
        return Err(format!(
            "occupied file should fail and remain; result={locked_first:?}, exists={}",
            locked.exists()
        ));
    }
    ops::best_effort_delete_with_reason(&free)
        .map_err(|error| format!("unoccupied member should delete: {error:?}"))?;
    if free.exists() {
        return Err("unoccupied member still exists after successful delete".to_string());
    }

    // 结束句柄后重新登记同一精确路径，模拟用户重新扫描/重试，而不是沿用旧身份。
    let _ = holder.0.kill();
    let _ = holder.0.wait();
    if provenance::register_scan_candidates(provenance::ScanOperation::General, [&locked]) != 1 {
        return Err("could not re-register released file for retry".to_string());
    }
    ops::best_effort_delete_with_reason(&locked)
        .map_err(|error| format!("released file retry should delete: {error:?}"))?;

    evidence.after = Evidence::existence([locked.clone(), free.clone()]);
    evidence.details = json!({
        "lock_holder": "PowerShell FileShare.Read (deny delete)",
        "occupied_first_attempt_failed_and_retained": true,
        "unoccupied_sibling_deleted": true,
        "retry_after_handle_release_passed": true,
        "gui_job_report_verified": false,
    });
    Ok((
        evidence,
        "real occupied-file partial deletion and retry passed".to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows share modes")]
fn e2e_windows_occupied_file_partial_delete() {
    if !cfg!(target_os = "windows") {
        let evidence = Evidence {
            details: json!({"skipped_reason": "Windows FileShare.Delete behavior required"}),
            ..Evidence::default()
        };
        emit_json(
            "occupied_file_partial_delete",
            "skipped",
            &evidence,
            "Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_case("occupied_file_partial_delete", locked_delete_child);
}

#[cfg(windows)]
fn path_boundary_child() -> Result<(Evidence, String), String> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let temp = TempCase::new("path-boundary");
    let root = temp.path().join("candidates");
    let target = temp.path().join("outside-target");
    let sentinel = target.join("must-keep.txt");
    write_fixture(&sentinel, 64)?;
    let junction = root.join("CacheJunction");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let output = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &junction.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .map_err(|error| format!("mklink spawn failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "could not create junction: {}",
            decode_reg_bytes(&output.stderr)
        ));
    }
    provenance::register_root(&root);
    let junction_registered =
        provenance::register_scan_candidates(provenance::ScanOperation::General, [&junction]);

    // 嵌套 reparse point：即使 junction 位于一个普通候选目录内部，扫描候选
    // 登记和删除也不能跟随到外部目标。
    let nested_parent = root.join("nested-parent");
    let nested_link = nested_parent.join("links").join("CacheJunction");
    std::fs::create_dir_all(nested_link.parent().expect("nested link parent"))
        .map_err(|e| e.to_string())?;
    let nested_output = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &nested_link.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .map_err(|error| format!("nested mklink spawn failed: {error}"))?;
    if !nested_output.status.success() {
        return Err(format!(
            "could not create nested junction: {}",
            decode_reg_bytes(&nested_output.stderr)
        ));
    }
    let nested_registered =
        provenance::register_scan_candidates(provenance::ScanOperation::General, [&nested_link]);
    let nested_decision =
        safety::gate_batch_member(&nested_link.to_string_lossy(), "构建缓存", None);
    if nested_registered != 0 || nested_decision.is_safe() {
        return Err(format!(
            "nested junction admitted: registrations={nested_registered}, decision={nested_decision:?}"
        ));
    }

    // 不允许把 junction 本身登记为可删缓存；即使调用方伪造分类，也不能
    // 通过路径安全闸门进入实际删除。
    let decision = safety::gate_batch_member(&junction.to_string_lossy(), "构建缓存", None);
    if decision.is_safe() {
        return Err("junction was admitted by delete gate".to_string());
    }
    let delete_result = ops::best_effort_delete_with_reason(&junction);
    let _ = delete_result;
    if !sentinel.exists() {
        return Err("junction deletion followed target and removed sentinel".to_string());
    }

    // 扫描后替换：同一路径先登记为普通文件，再换成 junction/另一个对象，
    // 精确候选身份校验必须拒绝，不能只凭路径字符串放行。
    let swapped = root.join("scanned-then-swapped.bin");
    write_fixture(&swapped, 32)?;
    if provenance::register_scan_candidates(provenance::ScanOperation::General, [&swapped]) != 1 {
        return Err("ordinary swap fixture was not registered".to_string());
    }
    if provenance::check_scan_candidate(&swapped, Some(provenance::ScanOperation::General))
        != provenance::CandidateAdmission::Allowed
    {
        return Err("ordinary scanned file did not pass identity admission".to_string());
    }
    std::fs::remove_file(&swapped).map_err(|e| format!("remove swap file: {e}"))?;
    let swap_junction = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &swapped.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .map_err(|error| format!("swap mklink spawn failed: {error}"))?;
    if !swap_junction.status.success() {
        return Err(format!(
            "could not create replacement junction: {}",
            decode_reg_bytes(&swap_junction.stderr)
        ));
    }
    let swapped_junction_admission =
        provenance::check_scan_candidate(&swapped, Some(provenance::ScanOperation::General));
    if swapped_junction_admission != provenance::CandidateAdmission::IdentityChanged {
        return Err(format!(
            "scanned file replaced by junction was admitted: {swapped_junction_admission:?}"
        ));
    }
    // 清掉测试 junction 本身（rmdir 不跟随目标），再放一个不同身份的普通文件。
    let remove_swap_link = Command::new("cmd")
        .args(["/C", "rmdir", &swapped.to_string_lossy()])
        .output()
        .map_err(|error| format!("rmdir swap junction spawn failed: {error}"))?;
    if !remove_swap_link.status.success() {
        return Err("could not remove replacement junction".to_string());
    }
    write_fixture(&swapped, 48)?;
    let swapped_file_admission =
        provenance::check_scan_candidate(&swapped, Some(provenance::ScanOperation::General));
    if swapped_file_admission != provenance::CandidateAdmission::IdentityChanged {
        return Err(format!(
            "scanned file replaced by another file was admitted: {swapped_file_admission:?}"
        ));
    }
    if !sentinel.exists() {
        return Err("scan-time replacement harmed external target".to_string());
    }

    // 中文、空格、单引号、$、分号、emoji 与较长嵌套路径：通过 argv/ Rust
    // Path 传递，不拼接 PowerShell 删除命令。
    let long_dir = root.join(format!(
        "缓存 目录 'quote' $HOME; emoji-{}",
        "长".repeat(40)
    ));
    let long_file = long_dir.join("data-文件.bin");
    write_fixture(&long_file, 96)?;
    provenance::register_scan_candidates(provenance::ScanOperation::General, [&long_file]);
    let long_decision = safety::gate_batch_member(&long_file.to_string_lossy(), "通用缓存", None);
    if !long_decision.is_safe() {
        return Err(format!(
            "special-character fixture rejected: {long_decision:?}"
        ));
    }
    ops::best_effort_delete_with_reason(&long_file)
        .map_err(|error| format!("special/long path delete failed: {error:?}"))?;

    let tracked = [
        junction.clone(),
        nested_link.clone(),
        sentinel.clone(),
        swapped.clone(),
        long_file.clone(),
    ];
    let evidence = Evidence {
        before: BTreeMap::from([
            (sentinel.to_string_lossy().into_owned(), true),
            (long_file.to_string_lossy().into_owned(), true),
        ]),
        after: Evidence::existence(tracked),
        details: json!({
            "junction_candidate_registrations": junction_registered,
            "junction_gate_safe": decision.is_safe(),
            "nested_junction_candidate_registrations": nested_registered,
            "nested_junction_gate_safe": nested_decision.is_safe(),
            "scanned_file_replaced_by_junction": format!("{swapped_junction_admission:?}"),
            "scanned_file_replaced_by_file": format!("{swapped_file_admission:?}"),
            "junction_target_preserved": sentinel.exists(),
            "special_characters": "Chinese spaces apostrophe dollar semicolon emoji",
            "long_nested_path_deleted": !long_file.exists(),
            "unc_tested": false,
        }),
    };
    if long_file.exists() || !sentinel.exists() || !swapped.exists() {
        return Err(
            "path boundary outcome mismatch: long file not deleted or rejected replacement missing"
                .to_string(),
        );
    }
    Ok((
        evidence,
        "junction target preserved and special-character path deleted".to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows junction")]
fn e2e_windows_junction_and_special_path() {
    if !cfg!(target_os = "windows") {
        let evidence = Evidence {
            details: json!({"skipped_reason": "Windows junction required"}),
            ..Evidence::default()
        };
        emit_json(
            "junction_and_special_path",
            "skipped",
            &evidence,
            "Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_case("junction_and_special_path", path_boundary_child);
}

#[cfg(windows)]
fn broad_root_admission_child() -> Result<(Evidence, String), String> {
    // 不创建、不枚举也不删除真实 AppData；仅用当前真实 profile 构造路径
    // 字符串。要求拒绝发生在 home 关键目录层；若只得到“未登记为精确候选”，
    // 说明本用例没有验证新增保护。
    let home = dirs::home_dir().ok_or_else(|| "cannot resolve Windows profile".to_string())?;
    let paths = [
        home.join(r"AppData\Local\Temp"),
        home.join(r"AppData\Local\JetBrains"),
        home.join(r"AppData\Roaming\JetBrains"),
        home.join(r"AppData\Roaming\JetBrains\IntelliJIdea2024.1\options"),
    ];
    let mut decisions = Vec::new();
    for path in paths {
        let path = path.to_string_lossy().into_owned();
        let decision = safety::gate_batch_member(&path, "开发缓存", None);
        let reason = decision.reason().unwrap_or_default().to_string();
        if decision.is_safe() || !reason.contains("用户关键目录") {
            return Err(format!(
                "expected explicit protected-home rejection for {path}, got {decision:?}"
            ));
        }
        decisions.push(json!({"path": path, "safe": false, "reason": reason}));
    }

    let evidence = Evidence {
        details: json!({
            "decisions": decisions,
            "candidate_registration_required_for_rejection": false,
            "real_appdata_touched": false,
            "actual_delete_executed": false,
            "injected_home_positive_and_negative_tests": "safety::tests::windows_home_roots_blocked_but_cache_targets_allowed",
        }),
        ..Evidence::default()
    };
    Ok((
        evidence,
        "TEMP/JetBrains broad roots rejected at protected-home layer".to_string(),
    ))
}

#[test]
#[cfg_attr(
    not(target_os = "windows"),
    ignore = "requires Windows profile path semantics"
)]
fn e2e_windows_broad_cache_root_admission() {
    if !cfg!(target_os = "windows") {
        let evidence = Evidence {
            details: json!({"skipped_reason": "Windows AppData path semantics required"}),
            ..Evidence::default()
        };
        emit_json(
            "broad_cache_root_admission",
            "skipped",
            &evidence,
            "Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_case("broad_cache_root_admission", broad_root_admission_child);
}

#[test]
#[cfg_attr(
    not(target_os = "windows"),
    ignore = "requires Windows recycle entry point"
)]
fn e2e_windows_recycle_isolated_file() {
    if !cfg!(target_os = "windows") {
        let evidence = Evidence {
            details: json!({"skipped_reason": "Windows recycle entry point requested"}),
            ..Evidence::default()
        };
        emit_json(
            "recycle_isolated_file",
            "skipped",
            &evidence,
            "SKIPPED: Windows-only recycle case",
        );
        return;
    }
    run_case("recycle_isolated_file", recycle_child);
}

// ============================================================================
// 真实 Windows HKLM / UNC / 长路径补充用例。
// 与原有 HKCU 用例共用 ENV_LOCK；所有键、共享和目录均带 pid + nonce。
// 环境不具备时输出 blocked 并失败，只有非 Windows 才 ignored/skipped。
// ============================================================================

#[cfg(windows)]
struct CaseFailure {
    status: &'static str,
    evidence: Evidence,
    message: String,
}

#[cfg(windows)]
impl CaseFailure {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            status: "failed",
            evidence: Evidence::default(),
            message: message.into(),
        }
    }

    fn failed_with(evidence: Evidence, message: impl Into<String>) -> Self {
        Self {
            status: "failed",
            evidence,
            message: message.into(),
        }
    }

    fn blocked(evidence: Evidence, message: impl Into<String>) -> Self {
        Self {
            status: "blocked",
            evidence,
            message: message.into(),
        }
    }
}

#[cfg(windows)]
impl From<String> for CaseFailure {
    fn from(message: String) -> Self {
        Self::failed(message)
    }
}

#[cfg(windows)]
fn run_detailed_case<F>(name: &str, f: F)
where
    F: FnOnce() -> Result<(Evidence, String), CaseFailure> + std::panic::UnwindSafe,
{
    match std::panic::catch_unwind(f) {
        Ok(Ok((evidence, message))) => emit_json(name, "passed", &evidence, &message),
        Ok(Err(failure)) => {
            emit_json(name, failure.status, &failure.evidence, &failure.message);
            panic!("{name}: {}", failure.message);
        }
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|value| (*value).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic without a string payload".to_string());
            emit_json(name, "failed", &Evidence::default(), &message);
            panic!("{name}: {message}");
        }
    }
}

#[cfg(windows)]
fn reg_output_args(args: &[String]) -> Result<std::process::Output, String> {
    Command::new("reg")
        .args(args)
        .output()
        .map_err(|error| format!("BLOCKED: unable to start reg.exe: {error}"))
}

#[cfg(windows)]
fn reg_view_command(
    action: &str,
    key: &str,
    view: Option<&str>,
    extra: &[&str],
) -> Result<std::process::Output, String> {
    let mut args = vec![action.to_string(), key.to_string()];
    args.extend(extra.iter().map(|value| (*value).to_string()));
    if let Some(view) = view {
        args.push(format!("/reg:{view}"));
    }
    reg_output_args(&args)
}

#[cfg(windows)]
fn reg_query_view(key: &str, view: &str) -> Result<std::process::Output, String> {
    reg_view_command("query", key, Some(view), &["/s"])
}

#[cfg(windows)]
fn reg_exists_view(key: &str, view: &str) -> Result<bool, String> {
    let output = reg_query_view(key, view)?;
    if output.status.success() {
        return Ok(true);
    }
    let stdout = decode_reg_bytes(&output.stdout);
    let stderr = decode_reg_bytes(&output.stderr);
    if scanner::residual_match::reg_query_output_is_missing(&stdout, &stderr) {
        Ok(false)
    } else {
        Err(format!(
            "reg query /reg:{view} failed for {key}; existence uncertain: {}",
            stderr.trim()
        ))
    }
}

#[cfg(windows)]
fn query_fingerprint_view(key: &str, view: &str) -> Result<String, String> {
    let output = reg_query_view(key, view)?;
    if !output.status.success() {
        return Err(format!(
            "reg query {key} /reg:{view} failed: {}",
            decode_reg_bytes(&output.stderr)
        ));
    }
    let stdout = decode_reg_bytes(&output.stdout);
    scanner::residual_match::registry_output_fingerprint(&stdout, key)
        .map_err(|error| format!("fingerprint parse failed for {key} /reg:{view}: {error}"))
}

#[cfg(windows)]
fn unique_hklm_fixture_key(key: &str) -> bool {
    let normalized = key.replace('/', "\\").to_ascii_lowercase();
    [
        r"hklm\software\macleane2e_",
        r"hkey_local_machine\software\macleane2e_",
        r"hklm\software\wow6432node\macleane2e_",
        r"hkey_local_machine\software\wow6432node\macleane2e_",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
}

#[cfg(windows)]
struct HklmCleanup {
    roots: Vec<String>,
    armed: bool,
}

#[cfg(windows)]
impl Drop for HklmCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // 只删除本次唯一前缀；两个视图都尝试，不能扩大到整个 SOFTWARE。
        for root in &self.roots {
            if !unique_hklm_fixture_key(root) {
                continue;
            }
            for view in ["64", "32"] {
                let _ = reg_view_command("delete", root, Some(view), &["/f"]);
            }
        }
    }
}

#[cfg(windows)]
fn hklm_child() -> Result<(Evidence, String), CaseFailure> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let unique = format!("MacLeanE2E_{}_{}", std::process::id(), nonce());
    let vendor = format!(r"HKLM\SOFTWARE\{unique}");
    let product = format!(r"{vendor}\Product");
    let explicit_wow_vendor = format!(r"HKLM\SOFTWARE\WOW6432Node\{unique}");
    let alias = vendor.replacen("HKLM", "HKEY_LOCAL_MACHINE", 1);
    let temp = TempCase::new("hklm-reg");
    let export_path = temp.path().join("unique-hklm-product.reg");
    let mut cleanup = HklmCleanup {
        roots: vec![vendor.clone(), explicit_wow_vendor.clone()],
        armed: false,
    };

    for (key, view) in [
        (vendor.as_str(), "64"),
        (vendor.as_str(), "32"),
        (explicit_wow_vendor.as_str(), "64"),
    ] {
        match reg_exists_view(key, view) {
            Ok(false) => {}
            Ok(true) => {
                return Err(CaseFailure::failed(format!(
                    "refusing to touch pre-existing HKLM fixture: {key} /reg:{view}"
                )));
            }
            Err(error) => {
                let details = json!({
                    "hklm_tested": false,
                    "hklm_precheck": "blocked_or_uncertain",
                    "wow64_view_redirection_tested": false,
                    "system_restore_tested": false,
                    "error": error,
                });
                return Err(CaseFailure::blocked(
                    Evidence {
                        details,
                        ..Evidence::default()
                    },
                    format!("BLOCKED: HKLM fixture existence could not be established: {error}"),
                ));
            }
        }
    }

    cleanup.armed = true;
    let add = reg_view_command(
        "add",
        &product,
        Some("64"),
        &["/v", "Marker", "/t", "REG_SZ", "/d", "before", "/f"],
    )?;
    if !add.status.success() {
        let stderr = decode_reg_bytes(&add.stderr);
        let details = json!({
            "hklm_tested": false,
            "hklm_create": "blocked",
            "wow64_view_redirection_tested": false,
            "system_restore_tested": false,
            "unique_vendor": vendor,
            "reg_stderr": stderr,
        });
        return Err(CaseFailure::blocked(
            Evidence { details, ..Evidence::default() },
            format!(
                "BLOCKED: cannot create unique HKLM fixture (administrator rights required); no HKLM deletion attempted: {}",
                stderr.trim()
            ),
        ));
    }
    let add_root = reg_view_command(
        "add",
        &vendor,
        Some("64"),
        &["/v", "ScanMarker", "/t", "REG_SZ", "/d", "root", "/f"],
    )?;
    if !add_root.status.success() {
        return Err(CaseFailure::failed(format!(
            "HKLM product created but root scan marker failed: {}",
            decode_reg_bytes(&add_root.stderr)
        )));
    }
    let add_child = reg_view_command(
        "add",
        &format!(r"{product}\Child"),
        Some("64"),
        &["/v", "ChildValue", "/t", "REG_DWORD", "/d", "7", "/f"],
    )?;
    if !add_child.status.success() {
        return Err(CaseFailure::failed(
            "could not create HKLM child value for export/import".to_string(),
        ));
    }

    let original = query_fingerprint_view(&alias, "64")?;
    let original_product = query_fingerprint_view(&product, "64")?;
    let visible_from_32 = reg_exists_view(&product, "32")?;
    // 用真实 32 位 PowerShell 进程（而非仅 reg /reg:32）读取同一键，
    // 验证 WOW64 进程视图；只读，不创建第二个产品。
    let ps32 = std::env::var("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\Windows"))
        .join(r"SysWOW64\WindowsPowerShell\v1.0\powershell.exe");
    let powershell32_visible = if ps32.is_file() {
        let script = format!(
            "$ErrorActionPreference='Stop'; $k=[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SOFTWARE\\{}'); if ($null -eq $k) {{ 'MISSING' }} else {{ 'PRESENT' }}",
            unique
        );
        let output = Command::new(&ps32)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|error| CaseFailure::failed(format!("start 32-bit PowerShell: {error}")))?;
        if !output.status.success() {
            return Err(CaseFailure::failed(format!(
                "32-bit PowerShell registry read failed: {}",
                decode_reg_bytes(&output.stderr)
            )));
        }
        let text = decode_reg_bytes(&output.stdout);
        Some(text.contains("PRESENT") && !text.contains("MISSING"))
    } else {
        None
    };
    let explicit_wow_after_create = reg_exists_view(&explicit_wow_vendor, "64")?;
    let mut evidence = Evidence {
        before: BTreeMap::from([
            (product.clone(), true),
            (vendor.clone(), true),
            (explicit_wow_vendor.clone(), explicit_wow_after_create),
        ]),
        ..Evidence::default()
    };

    // 生产扫描必须把真实 HKLM 项标为系统只读。这里不能直接调用删除入口来
    // 证明 hive 防护：私有 admission 尚未 remember 时，拒绝可能仅表示“无快照”。
    // 不为 HKLM 新增任何测试授权；已准入后的伪造标志反例由生产单元测试
    // system_registry_and_env_cannot_enter_non_elevated_cleanup 覆盖。
    let scanned = scanner::windows_apps::scan_registry_residual(&unique, None, None);
    let system_item = scanned
        .iter()
        .find(|item| platform::reg_safety::key_is_within(&item.key_path, &vendor))
        .cloned()
        .ok_or_else(|| {
            CaseFailure::failed(format!(
                "real scan did not return the unique HKLM root; matches={scanned:#?}"
            ))
        })?;
    if !system_item.is_system || system_item.deletable {
        return Err(CaseFailure::failed(format!(
            "production scan did not mark HKLM read-only/system: {system_item:?}"
        )));
    }
    if !reg_exists_view(&product, "64")? {
        return Err(CaseFailure::failed(
            "HKLM fixture disappeared during read-only scan".to_string(),
        ));
    }

    // 真实 reg export -> 删除唯一 Product -> reg import -> 指纹一致。
    let export_path_text = export_path.to_string_lossy().into_owned();
    let export = reg_view_command("export", &product, Some("64"), &[&export_path_text, "/y"])?;
    if !export.status.success() || !export_path.is_file() {
        return Err(CaseFailure::failed(format!(
            "real reg export failed: {}",
            decode_reg_bytes(&export.stderr)
        )));
    }
    let export_bytes = std::fs::read(&export_path)
        .map_err(|error| CaseFailure::failed(format!("read exported .reg: {error}")))?;
    let export_text = decode_reg_file_bytes(&export_bytes);
    if !export_text.contains("HKEY_LOCAL_MACHINE")
        || !export_text
            .to_ascii_uppercase()
            .contains(&unique.to_ascii_uppercase())
    {
        return Err(CaseFailure::failed(
            "reg export content does not identify the unique HKLM fixture".to_string(),
        ));
    }

    let delete_product = reg_view_command("delete", &product, Some("64"), &["/f"])?;
    if !delete_product.status.success() || reg_exists_view(&product, "64")? {
        return Err(CaseFailure::failed(
            "could not delete unique HKLM Product for restore test".to_string(),
        ));
    }
    let import = Command::new("reg")
        .args(["import", &export_path.to_string_lossy()])
        .output()
        .map_err(|error| format!("reg import spawn failed: {error}"))?;
    if !import.status.success() || !reg_exists_view(&product, "64")? {
        return Err(CaseFailure::failed(format!(
            "real reg import did not restore HKLM Product: {}",
            decode_reg_bytes(&import.stderr)
        )));
    }
    let restored_product = query_fingerprint_view(&product, "64")?;
    if restored_product != original_product {
        return Err(CaseFailure::failed(
            "HKLM reg import did not reproduce pre-delete Product fingerprint".to_string(),
        ));
    }

    let remove_vendor = reg_view_command("delete", &vendor, Some("64"), &["/f"])?;
    if !remove_vendor.status.success() {
        return Err(CaseFailure::failed(format!(
            "could not remove final unique HKLM vendor key: {}",
            decode_reg_bytes(&remove_vendor.stderr)
        )));
    }
    let remaining_64 = reg_exists_view(&vendor, "64")?;
    let remaining_32 = reg_exists_view(&vendor, "32")?;
    let remaining_wow = reg_exists_view(&explicit_wow_vendor, "64")?;
    if remaining_64 || remaining_32 || remaining_wow {
        return Err(CaseFailure::failed(format!(
            "unique HKLM cleanup incomplete: native64={remaining_64}, view32={remaining_32}, explicitWOW={remaining_wow}"
        )));
    }
    cleanup.armed = false;
    evidence.after = BTreeMap::from([
        (vendor.clone(), remaining_64 || remaining_32),
        (explicit_wow_vendor.clone(), remaining_wow),
        (product.clone(), reg_exists_view(&product, "64")?),
    ]);
    evidence.details = json!({
        "hklm_tested": true,
        "hklm_create_export_delete_import_fingerprint_passed": true,
        "hklm_forged_admission_e2e_claimed": false,
        "hklm_forged_admission_rejection_coverage": "production unit test system_registry_and_env_cannot_enter_non_elevated_cleanup",
        "hklm_delete_attempted_by_e2e": false,
        "production_scan_is_system": system_item.is_system,
        "production_scan_deletable": system_item.deletable,
        "wow64_view_redirection_tested": true,
        "wow64_process_view_tested": powershell32_visible.is_some(),
        "wow64_full_matrix_tested": false,
        "hklm_64_created_product_visible_from_32_view": visible_from_32,
        "hklm_64_vendor_visible_from_32bit_powershell": powershell32_visible,
        "explicit_wow_vendor_present_after_64_create": explicit_wow_after_create,
        "wow64_semantics": "recorded actual visibility; no preset HKLM/HKCU redirect assumption",
        "original_vendor_fingerprint": original,
        "restored_product_fingerprint_matches": true,
        "real_reg_export": export_path,
        "system_restore_tested": false,
        "other_registry_keys_modified": false,
    });
    Ok((
        evidence,
        "HKLM unique key: real read-only scan and export/delete/import/fingerprint passed; forged-admission case remains unit-only"
            .to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows HKLM/reg.exe")]
fn e2e_windows_hklm_unique_lifecycle() {
    if !cfg!(target_os = "windows") {
        emit_json(
            "hklm_unique_lifecycle",
            "skipped",
            &Evidence {
                details: json!({
                    "skipped_reason": "Windows HKLM and reg.exe required",
                    "hklm_tested": false,
                    "system_restore_tested": false,
                }),
                ..Evidence::default()
            },
            "SKIPPED: Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_detailed_case("hklm_unique_lifecycle", hklm_child);
}

#[cfg(windows)]
struct SmbShareCleanup {
    name: String,
    armed: bool,
}

#[cfg(windows)]
impl Drop for SmbShareCleanup {
    fn drop(&mut self) {
        if self.armed && self.name.starts_with("MacLeanE2E_") {
            let _ = Command::new("net")
                .args(["share", &self.name, "/delete", "/y"])
                .output();
        }
    }
}

#[cfg(windows)]
fn unc_child() -> Result<(Evidence, String), CaseFailure> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let temp = TempCase::new("loopback-unc");
    let share_dir = temp.path().join("share");
    std::fs::create_dir_all(&share_dir).map_err(|error| format!("create share dir: {error}"))?;
    let nonce_text = nonce().to_string();
    let share_name = format!(
        "MacLeanE2E_{}_{}",
        std::process::id(),
        nonce_text.get(..12).unwrap_or(&nonce_text)
    );
    let mut share_cleanup = SmbShareCleanup {
        name: share_name.clone(),
        armed: false,
    };

    let existing = Command::new("net")
        .args(["share", &share_name])
        .output()
        .map_err(|error| format!("BLOCKED: unable to start net.exe: {error}"))?;
    if existing.status.success() {
        return Err(CaseFailure::failed(format!(
            "refusing to replace pre-existing unique share: {share_name}"
        )));
    }
    let whoami = Command::new("whoami")
        .output()
        .map_err(|error| format!("BLOCKED: unable to start whoami.exe: {error}"))?;
    if !whoami.status.success() {
        return Err(CaseFailure::blocked(
            Evidence::default(),
            "BLOCKED: cannot resolve current user for unique SMB share ACL".to_string(),
        ));
    }
    let current_user = decode_reg_bytes(&whoami.stdout).trim().to_string();
    let grant = format!("{current_user},FULL");
    let share_target = format!("{share_name}={}", share_dir.to_string_lossy());
    let create_share = Command::new("net")
        .args(["share", &share_target, &format!("/GRANT:{grant}")])
        .output()
        .map_err(|error| format!("BLOCKED: net share create spawn failed: {error}"))?;
    if !create_share.status.success() {
        let message = decode_reg_bytes(&create_share.stderr);
        let evidence = Evidence {
            details: json!({
                "unc_loopback_tested": false,
                "unc_rejection_tested": false,
                "share_created": false,
                "share_name": share_name,
                "system_restore_tested": false,
                "blocked_reason": message,
            }),
            ..Evidence::default()
        };
        return Err(CaseFailure::blocked(
            evidence,
            format!(
                "BLOCKED: cannot create unique loopback SMB share; Server service or administrator permission unavailable: {}",
                message.trim()
            ),
        ));
    }
    // 只有创建成功后才允许 Drop 删除，避免查询不确定时误删已有共享。
    share_cleanup.armed = true;

    let payload = b"maclean unc e2e payload";
    let mut selected: Option<(String, PathBuf, PathBuf, PathBuf)> = None;
    let mut host_results = Vec::new();
    for host in ["127.0.0.1", "localhost"] {
        let root = PathBuf::from(format!(r"\\{host}\{share_name}"));
        let file = root.join("unc-candidate.txt");
        let sentinel = root.join("unc-sentinel.txt");
        let write_file = std::fs::write(&file, payload);
        let write_sentinel = std::fs::write(&sentinel, b"must remain");
        let read_back = std::fs::read(&file);
        let usable = write_file.is_ok()
            && write_sentinel.is_ok()
            && read_back
                .as_ref()
                .map(|bytes| bytes == payload)
                .unwrap_or(false);
        host_results.push(json!({
            "host": host,
            "unc_root": root,
            "write_candidate_ok": write_file.is_ok(),
            "write_sentinel_ok": write_sentinel.is_ok(),
            "read_back_matches": read_back.as_ref().map(|b| b.as_slice() == payload).unwrap_or(false),
            "error": write_file.as_ref().err()
                .or_else(|| write_sentinel.as_ref().err())
                .map(|e| e.to_string()),
        }));
        if usable {
            selected = Some((host.to_string(), root, file, sentinel));
            break;
        }
    }

    let Some((host, unc_root, file, sentinel)) = selected else {
        return Err(CaseFailure::blocked(
            Evidence {
                details: json!({
                    "unc_loopback_tested": false,
                    "unc_rejection_tested": false,
                    "share_created": true,
                    "host_results": host_results,
                }),
                ..Evidence::default()
            },
            "BLOCKED: share created but no real loopback UNC path was readable/writable"
                .to_string(),
        ));
    };

    provenance::register_root(&unc_root);
    let registered = provenance::register_scan_candidates(
        provenance::ScanOperation::General,
        [&file, &sentinel],
    );
    if registered != 2 {
        return Err(CaseFailure::blocked(
            Evidence {
                details: json!({
                    "unc_loopback_tested": true,
                    "unc_candidate_registrations": registered,
                    "unc_rejection_tested": false,
                    "host_results": host_results,
                }),
                ..Evidence::default()
            },
            format!(
                "BLOCKED: real UNC objects could not be registered with identity; expected 2, got {registered}"
            ),
        ));
    }
    let file_text = file.to_string_lossy().into_owned();
    let sentinel_text = sentinel.to_string_lossy().into_owned();
    let remote = scanner::fs_guard::is_remote_path(&file);
    let decision = safety::gate_batch_member(&file_text, "通用缓存", Some("general"));
    let admission = ops::admit_batch_delete_members(vec![ops::BatchDeleteRequest {
        path: unc_root.to_string_lossy().into_owned(),
        category: "通用缓存".to_string(),
        batch_paths: vec![file_text.clone(), sentinel_text.clone()],
        operation: Some("general".to_string()),
    }]);
    let (sanitized_allowed, sanitized_rejected) = ops::sanitize_before_delete(
        vec![
            (file_text.clone(), "通用缓存".to_string()),
            (sentinel_text.clone(), "通用缓存".to_string()),
        ],
        false,
    );
    let file_preserved = std::fs::read(&file)
        .map(|bytes| bytes == payload)
        .unwrap_or(false);
    let sentinel_preserved = std::fs::read(&sentinel)
        .map(|bytes| bytes == b"must remain")
        .unwrap_or(false);
    let standard_rejected = !decision.is_safe()
        && admission.allowed.is_empty()
        && admission.rejected.len() == 2
        && sanitized_allowed.is_empty()
        && sanitized_rejected.len() == 2
        && remote;

    // 若同一路径的 \\?\UNC\ 形态真实可用，也必须拒绝。只做预检，绝不把
    // 未拒绝的设备前缀路径交给低层删除函数。
    let device_text = platform::windows_long_path(&file_text);
    let device_path = PathBuf::from(&device_text);
    let device_available =
        device_text.starts_with(r"\\?\UNC\") && std::fs::read(&device_path).is_ok();
    let mut device_decision: Option<String> = None;
    let mut device_registered = None;
    let mut device_remote = None;
    let mut device_rejected = false;
    if device_available {
        device_registered = Some(provenance::register_scan_candidates(
            provenance::ScanOperation::General,
            [&device_path],
        ));
        device_remote = Some(scanner::fs_guard::is_remote_path(&device_path));
        let operation = provenance::operation_for_registered_candidate(&device_path)
            .map(|operation| operation.as_str().to_string());
        let device_gate = safety::gate_batch_member(&device_text, "通用缓存", operation.as_deref());
        device_rejected = !device_gate.is_safe();
        device_decision = Some(format!("{device_gate:?}"));
    }

    // before/after 都必须在删除 SMB 共享、UNC 仍可查询时采集。共享删除后的
    // “不存在”只代表不可访问，不能解释成删除闸门删掉了文件。
    let before_existence = Evidence::existence([file.clone(), sentinel.clone()]);
    let preserved_after_share_removal = Evidence::existence([file.clone(), sentinel.clone()]);

    let share_delete = Command::new("net")
        .args(["share", &share_name, "/delete", "/y"])
        .output()
        .map_err(|error| format!("net share delete spawn failed: {error}"))?;
    if !share_delete.status.success() {
        return Err(CaseFailure::failed(format!(
            "could not delete unique SMB share: {}",
            decode_reg_bytes(&share_delete.stderr)
        )));
    }
    share_cleanup.armed = false;

    let evidence = Evidence {
        before: before_existence,
        after: preserved_after_share_removal,
        details: json!({
            "after_semantics": "queried before net share delete while loopback UNC remained available",
            "post_share_delete_paths_not_probed_for_file_existence": true,
            "unc_loopback_tested": true,
            "selected_host": host,
            "host_results": host_results,
            "unc_candidate_registrations": registered,
            "unc_is_remote_path": remote,
            "unc_gate_decision": format!("{decision:?}"),
            "batch_allowed": admission.allowed,
            "batch_rejected": admission.rejected,
            "sanitize_allowed_count": sanitized_allowed.len(),
            "sanitize_rejected_count": sanitized_rejected.len(),
            "file_preserved": file_preserved,
            "sentinel_preserved": sentinel_preserved,
            "device_unc_available": device_available,
            "device_unc_path": device_text,
            "device_unc_registered": device_registered,
            "device_unc_is_remote": device_remote,
            "device_unc_gate_decision": device_decision,
            "device_unc_rejected": if device_available { Some(device_rejected) } else { None },
            "share_deleted": true,
            "actual_unc_delete_attempted": false,
            "system_restore_tested": false,
        }),
    };
    if !standard_rejected
        || !file_preserved
        || !sentinel_preserved
        || (device_available && !device_rejected)
    {
        return Err(CaseFailure::failed_with(
            evidence,
            format!(
                "UNC safety assertion failed: standard_rejected={standard_rejected}, file={file_preserved}, sentinel={sentinel_preserved}, device_rejected={device_rejected}"
            ),
        ));
    }
    Ok((
        evidence,
        "real loopback UNC read/write confirmed; batch/pre-delete gates rejected and files preserved"
            .to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows SMB/UNC")]
fn e2e_windows_loopback_unc_rejected() {
    if !cfg!(target_os = "windows") {
        emit_json(
            "loopback_unc_rejected",
            "skipped",
            &Evidence {
                details: json!({
                    "skipped_reason": "Windows loopback SMB required",
                    "unc_tested": false,
                }),
                ..Evidence::default()
            },
            "SKIPPED: Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_detailed_case("loopback_unc_rejected", unc_child);
}

#[cfg(windows)]
fn verbatim_path(path: &Path) -> PathBuf {
    PathBuf::from(platform::windows_long_path(&path.to_string_lossy()))
}

#[cfg(windows)]
fn utf16_len(path: &Path) -> usize {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().count()
}

#[cfg(windows)]
fn path_error(error: &std::io::Error) -> String {
    format!("{} (raw_os_error={:?})", error, error.raw_os_error())
}

#[cfg(windows)]
struct LongTreeCleanup {
    ordinary_root: PathBuf,
    verbatim_root: PathBuf,
}

#[cfg(windows)]
impl Drop for LongTreeCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.verbatim_root);
        let _ = std::fs::remove_dir_all(&self.ordinary_root);
    }
}

#[cfg(windows)]
fn long_path_child() -> Result<(Evidence, String), CaseFailure> {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    isolate_process_config();
    let temp = TempCase::new("long-path");
    let ordinary_root = temp.path().join("long-tree");
    std::fs::create_dir_all(&ordinary_root)
        .map_err(|error| format!("create long root: {error}"))?;
    let verbatim_root = verbatim_path(&ordinary_root);
    let _cleanup = LongTreeCleanup {
        ordinary_root: ordinary_root.clone(),
        verbatim_root: verbatim_root.clone(),
    };

    let mut long_dir = ordinary_root.clone();
    for index in 0..10 {
        long_dir.push(format!("seg{index}-{}-缓存 空格 😀", "长".repeat(32)));
    }
    let ordinary_file = long_dir.join("data-文件 😀.bin");
    let verbatim_file = verbatim_path(&ordinary_file);
    let ordinary_delete_file = long_dir.join("ordinary-delete-文件 😀.bin");
    let ordinary_delete_verbatim = verbatim_path(&ordinary_delete_file);
    let verbatim_delete_ordinary = long_dir.join("verbatim-delete-文件 😀.bin");
    let verbatim_delete_file = verbatim_path(&verbatim_delete_ordinary);
    let production_file = long_dir.join("production-delete-文件 😀.bin");
    let production_verbatim = verbatim_path(&production_file);
    std::fs::create_dir_all(verbatim_path(&long_dir))
        .map_err(|error| format!("create >260 directory via \\\\?\\: {error}"))?;

    let payload = b"long path payload";
    std::fs::write(&verbatim_file, payload)
        .map_err(|error| format!("write long file via verbatim: {error}"))?;
    let read_verbatim = std::fs::read(&verbatim_file)
        .map_err(|error| format!("read long file via verbatim: {error}"))?;
    if read_verbatim != payload {
        return Err(CaseFailure::failed(
            "long file payload mismatch".to_string(),
        ));
    }

    let ordinary_create = long_dir.join("ordinary-create.txt");
    let ordinary_create_result = std::fs::write(&ordinary_create, payload);
    let ordinary_query = std::fs::symlink_metadata(&ordinary_file);
    let verbatim_query = std::fs::symlink_metadata(&verbatim_file);
    let missing_ordinary = long_dir.join("missing-negative-文件.bin");
    let missing_verbatim = verbatim_path(&missing_ordinary);
    let missing_ordinary_result = std::fs::symlink_metadata(&missing_ordinary);
    let missing_verbatim_result = std::fs::symlink_metadata(&missing_verbatim);

    // 两种删除前缀各用独立文件，避免第二个删除只是在处理已不存在的路径。
    std::fs::write(&ordinary_delete_verbatim, b"ordinary delete probe")
        .map_err(|error| format!("create ordinary-delete probe via verbatim: {error}"))?;
    std::fs::write(&verbatim_delete_file, b"verbatim delete probe")
        .map_err(|error| format!("create verbatim delete target: {error}"))?;
    std::fs::write(&production_verbatim, b"production delete me")
        .map_err(|error| format!("create production delete target: {error}"))?;

    let ordinary_delete_result = std::fs::remove_file(&ordinary_delete_file);
    let ordinary_delete_confirmed_via_verbatim =
        std::fs::symlink_metadata(&ordinary_delete_verbatim)
            .err()
            .map(|error| error.kind() == std::io::ErrorKind::NotFound)
            .unwrap_or(false);
    let verbatim_delete_result = std::fs::remove_file(&verbatim_delete_file);
    let verbatim_delete_gone = std::fs::symlink_metadata(&verbatim_delete_file)
        .err()
        .map(|error| error.kind() == std::io::ErrorKind::NotFound)
        .unwrap_or(false);

    provenance::register_root(&ordinary_root);
    let registered = provenance::register_scan_candidates(
        provenance::ScanOperation::General,
        [&production_verbatim],
    );
    let operation = provenance::operation_for_registered_candidate(&production_verbatim)
        .map(|operation| operation.as_str().to_string());
    let production_gate = safety::gate_batch_member(
        &production_verbatim.to_string_lossy(),
        "通用缓存",
        operation.as_deref(),
    );
    let mut production_delete_result = None;
    let mut production_gone = false;
    if production_gate.is_safe() {
        production_delete_result = Some(
            ops::best_effort_delete_with_reason(&production_verbatim)
                .map_err(|error| format!("{error:?}")),
        );
        production_gone = std::fs::symlink_metadata(&production_verbatim)
            .err()
            .map(|error| error.kind() == std::io::ErrorKind::NotFound)
            .unwrap_or(false);
    }
    let production_delete_confirmed =
        matches!(&production_delete_result, Some(Ok(()))) && production_gone;

    let empty_parent = long_dir.join("empty-tree");
    let empty_leaf = empty_parent.join("空目录 😀");
    let empty_verbatim = verbatim_path(&empty_leaf);
    std::fs::create_dir_all(&empty_verbatim)
        .map_err(|error| format!("create long empty directory tree: {error}"))?;
    let empty_query = std::fs::metadata(&empty_verbatim)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false);
    std::fs::remove_dir_all(verbatim_path(&empty_parent))
        .map_err(|error| format!("remove long empty directory tree: {error}"))?;
    let empty_gone = std::fs::symlink_metadata(&empty_verbatim)
        .err()
        .map(|error| error.kind() == std::io::ErrorKind::NotFound)
        .unwrap_or(false);

    let _ = std::fs::remove_file(&ordinary_delete_verbatim);
    let _ = std::fs::remove_file(&verbatim_file);
    let _ = std::fs::remove_file(&production_verbatim);
    let cleanup_result = std::fs::remove_dir_all(&verbatim_root);
    let root_gone = std::fs::symlink_metadata(&verbatim_root)
        .err()
        .map(|error| error.kind() == std::io::ErrorKind::NotFound)
        .unwrap_or(false);

    let ordinary_create_ok = ordinary_create_result.is_ok();
    let ordinary_query_ok = ordinary_query.is_ok();
    let ordinary_delete_ok = ordinary_delete_result.is_ok();
    let verbatim_query_ok = verbatim_query.is_ok();
    let missing_ordinary_not_found = missing_ordinary_result
        .as_ref()
        .err()
        .map(|error| error.kind() == std::io::ErrorKind::NotFound)
        .unwrap_or(false);
    let missing_verbatim_not_found = missing_verbatim_result
        .as_ref()
        .err()
        .map(|error| error.kind() == std::io::ErrorKind::NotFound)
        .unwrap_or(false);
    let production_delete_json = format!("{production_delete_result:?}");
    let evidence = Evidence {
        before: BTreeMap::from([
            (ordinary_file.to_string_lossy().into_owned(), true),
            (verbatim_file.to_string_lossy().into_owned(), true),
        ]),
        after: BTreeMap::from([
            (verbatim_file.to_string_lossy().into_owned(), false),
            (
                production_verbatim.to_string_lossy().into_owned(),
                !production_gone,
            ),
            (verbatim_root.to_string_lossy().into_owned(), !root_gone),
        ]),
        details: json!({
            "full_matrix_claimed": false,
            "toctou_atomic_race_tested": false,
            "ordinary_file_utf16_units": utf16_len(&ordinary_file),
            "verbatim_file_utf16_units": utf16_len(&verbatim_file),
            "ordinary_file_byte_len": ordinary_file.to_string_lossy().len(),
            "ordinary_prefix": ordinary_file,
            "verbatim_prefix": verbatim_file,
            "unicode": "Chinese, spaces, emoji",
            "ordinary_create_ok": ordinary_create_ok,
            "ordinary_create_error": ordinary_create_result.err().map(|e| path_error(&e)),
            "ordinary_query_ok": ordinary_query_ok,
            "ordinary_query_error": ordinary_query.err().map(|e| path_error(&e)),
            "verbatim_create_query_ok": verbatim_query_ok,
            "verbatim_read_payload_matches": true,
            "ordinary_delete_ok": ordinary_delete_ok,
            "ordinary_delete_error": ordinary_delete_result.err().map(|e| path_error(&e)),
            "ordinary_delete_target_confirmed_gone_via_verbatim": ordinary_delete_confirmed_via_verbatim,
            "verbatim_delete_ok": verbatim_delete_result.is_ok(),
            "verbatim_delete_error": verbatim_delete_result.as_ref().err().map(|e| path_error(e)),
            "verbatim_delete_confirmed_gone": verbatim_delete_gone,
            "missing_ordinary_not_found": missing_ordinary_not_found,
            "missing_verbatim_not_found": missing_verbatim_not_found,
            "empty_directory_tree_created_and_queried": empty_query,
            "empty_directory_tree_removed": empty_gone,
            "production_candidate_registrations": registered,
            "production_gate": format!("{production_gate:?}"),
            "production_delete_result": production_delete_result,
            "production_delete_confirmed_gone_via_verbatim": production_gone,
            "cleanup_remove_dir_all_result": cleanup_result.map_err(|e| path_error(&e)),
            "unique_tree_removed": root_gone,
        }),
    };

    let verbatim_required = utf16_len(&ordinary_file) > 260
        && verbatim_query_ok
        && verbatim_delete_result.is_ok()
        && verbatim_delete_gone
        && missing_verbatim_not_found
        && empty_query
        && empty_gone
        && root_gone;
    if !verbatim_required {
        let message = format!(
            "long-path verbatim assertions failed: utf16_len={}, query={verbatim_query_ok}, delete_ok={}, gone={verbatim_delete_gone}, missing={missing_verbatim_not_found}, empty={empty_query}/{empty_gone}, root_gone={root_gone}",
            utf16_len(&ordinary_file),
            verbatim_delete_result.is_ok()
        );
        return Err(CaseFailure::failed_with(evidence, message));
    }
    if registered != 1 || !production_gate.is_safe() || !production_delete_confirmed {
        return Err(CaseFailure::failed_with(
            evidence,
            format!(
                "production long-path delete outcome not confirmed: registered={registered}, gate={production_gate:?}, result={production_delete_json}, gone={production_gone}"
            ),
        ));
    }
    Ok((
        evidence,
        "actual >260 Unicode paths: verbatim file/dir/missing/production-delete lifecycle passed; ordinary support recorded"
            .to_string(),
    ))
}

#[test]
#[cfg_attr(not(target_os = "windows"), ignore = "requires Windows long path APIs")]
fn e2e_windows_long_path_matrix() {
    if !cfg!(target_os = "windows") {
        emit_json(
            "long_path_matrix",
            "skipped",
            &Evidence {
                details: json!({
                    "skipped_reason": "Windows MAX_PATH/verbatim semantics required",
                    "long_path_tested": false,
                }),
                ..Evidence::default()
            },
            "SKIPPED: Windows only",
        );
        return;
    }
    #[cfg(windows)]
    run_detailed_case("long_path_matrix", long_path_child);
}
