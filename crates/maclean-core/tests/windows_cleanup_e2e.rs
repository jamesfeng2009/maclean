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

#[cfg(not(windows))]
fn decode_reg_bytes(bytes: &[u8]) -> String {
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
}

impl Drop for RegCleanup {
    fn drop(&mut self) {
        if self.created && cfg!(target_os = "windows") {
            // Only this run's unique vendor subtree is removed.
            let _ = Command::new("reg")
                .args(["delete", &self.vendor_key, "/f"])
                .output();
        }
    }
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

    let tracked = [junction.clone(), sentinel.clone(), long_file.clone()];
    let evidence = Evidence {
        before: BTreeMap::from([
            (sentinel.to_string_lossy().into_owned(), true),
            (long_file.to_string_lossy().into_owned(), true),
        ]),
        after: Evidence::existence(tracked),
        details: json!({
            "junction_candidate_registrations": junction_registered,
            "junction_gate_safe": decision.is_safe(),
            "junction_target_preserved": sentinel.exists(),
            "special_characters": "Chinese spaces apostrophe dollar semicolon emoji",
            "long_nested_path_deleted": !long_file.exists(),
            "unc_tested": false,
        }),
    };
    if long_file.exists() || !sentinel.exists() {
        return Err("path boundary outcome mismatch".to_string());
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
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = isolate_process_config();
    let local = home.join("AppData/Local");
    let roaming = home.join("AppData/Roaming");
    let temp_root = local.join("Temp");
    let jetbrains_local = local.join("JetBrains");
    let jetbrains_roaming = roaming.join("JetBrains");
    let old_config = jetbrains_roaming.join("IntelliJIdea2024.1");
    struct FixtureCleanup(Vec<PathBuf>);
    impl Drop for FixtureCleanup {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
    let _cleanup = FixtureCleanup(vec![
        temp_root.clone(),
        jetbrains_local.clone(),
        jetbrains_roaming.clone(),
    ]);
    let sentinels = [
        temp_root.join("installer-state.ini"),
        jetbrains_local.join("IntelliJIdea2024.1/indexes/cache.bin"),
        old_config.join("options/jdk.table.xml"),
    ];
    for sentinel in &sentinels {
        write_fixture(sentinel, 64)?;
    }

    let roots = [temp_root, jetbrains_local, old_config];
    let mut registered = BTreeMap::new();
    let mut requests = Vec::new();
    for root in &roots {
        let count = provenance::register_scan_candidates(
            provenance::ScanOperation::General,
            [root.as_path()],
        );
        registered.insert(root.to_string_lossy().into_owned(), count);
        if count != 1 {
            return Err(format!(
                "fixture root was not registered; rejection would be vacuous: {root:?}"
            ));
        }
        requests.push(ops::BatchDeleteRequest {
            path: root.to_string_lossy().into_owned(),
            category: "开发缓存".to_string(),
            batch_paths: Vec::new(),
            operation: None,
        });
    }

    let admission = ops::admit_batch_delete_members(requests);
    if !admission.allowed.is_empty() || admission.rejected.len() != roots.len() {
        return Err(format!(
            "broad roots must all be rejected after real registration: allowed={} rejected={}",
            admission.allowed.len(),
            admission.rejected.len()
        ));
    }

    // TEMP 根本身被禁不等于其下所有精确文件都被禁。这里只做准入检查，
    // 不删除 sentinel，也不把它当作扫描器已经实现逐文件枚举的证据。
    let precise_temp_file = temp_root.join("precise-cache.tmp");
    write_fixture(&precise_temp_file, 32)?;
    let precise_registered = provenance::register_scan_candidates(
        provenance::ScanOperation::General,
        [precise_temp_file.as_path()],
    );
    let precise_decision = safety::gate_batch_member(
        &precise_temp_file.to_string_lossy(),
        "Windows临时文件",
        None,
    );
    if precise_registered != 1 || !precise_decision.is_safe() {
        return Err(format!(
            "precise TEMP child should remain admissible: registered={precise_registered}, decision={precise_decision:?}"
        ));
    }

    let after = Evidence::existence(sentinels.iter().cloned());
    if after.after.values().any(|exists| !exists) {
        return Err("admission-only test unexpectedly deleted a sentinel".to_string());
    }
    let evidence = Evidence {
        before: Evidence::existence(sentinels.iter().cloned()),
        after: after.after,
        details: json!({
            "registered": registered,
            "allowed_count": admission.allowed.len(),
            "rejected_count": admission.rejected.len(),
            "rejections": admission.rejected.iter().map(|(p, c, r)| json!({"path": p, "category": c, "reason": r})).collect::<Vec<_>>(),
            "precise_temp_child_registered": precise_registered,
            "precise_temp_child_gate_safe": precise_decision.is_safe(),
            "actual_delete_executed": false,
        }),
    };
    Ok((
        evidence,
        "registered TEMP/JetBrains broad roots rejected without deleting sentinels".to_string(),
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
