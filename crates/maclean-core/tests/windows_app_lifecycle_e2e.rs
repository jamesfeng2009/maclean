//! Real per-user Win32 install/uninstall lifecycle through production code.
//!
//! This target deliberately does NOT use `windows_cleanup_e2e.rs`'s module
//! facades. Enumeration and uninstallation are the real public production
//! functions. Only HKCU uninstall keys created by this process and directories
//! under `%LOCALAPPDATA%\Temp` with a unique nonce are touched.
//!
//! The helper is a real copied executable with its own uninstall entry. It is
//! not a simulated registry-only app and the test does not invoke the helper's
//! uninstall command directly: maclean parses and executes the registered
//! command after its own re-enumeration and snapshot checks.
//!
//! UWP: BLOCKED for this iteration. No test package is created, signed,
//! installed or removed; scripted Appx output must never be reported as UWP E2E.

// Keep the helper and harness type-checked on macOS; the sole lifecycle test
// is Windows-only and never reports a pass on another host.
#![cfg_attr(not(target_os = "windows"), allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use maclean_core::scanner::win_protection::WindowsAppInfo;
#[cfg(not(target_os = "windows"))]
use maclean_core::scanner::windows_apps::get_installed_apps;
#[cfg(target_os = "windows")]
use maclean_core::scanner::windows_apps::scan_registry_uninstall_for_lifecycle_e2e;
use maclean_core::scanner::windows_apps::{
    clean_all_residuals, clean_uninstall_with_details, delete_registry_residual_with_snapshot,
    find_app_by_key, scan_registry_residual, uninstall_app_with_snapshot,
};
use maclean_core::scanner::windows_identity::format_registry_id;

static SEQ: AtomicU64 = AtomicU64::new(0);
const UNINSTALL_ROOT: &str = r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
const SETTINGS_ROOT: &str = r"HKCU\SOFTWARE";

#[cfg(target_os = "windows")]
#[test]
fn isolated_exe_two_versions_selective_uninstall_and_negative_controls() {
    let _env = IsolatedProfile::install();
    let run = Run::new("exe_lifecycle");
    run.preflight();
    println!(
        "UWP_BLOCKED reason=no signed self-created package/certificate lifecycle is implemented in this minimal target; no UWP installation, removal or success is claimed"
    );
    let helper = build_helper(&run);

    let family_name = format!("{} Product", run.token);
    let mut v1 = Product::new(&run, &helper, "v1", "1.0.0.100");
    let mut v2 = Product::new(&run, &helper, "v2", "2.0.0.200");
    v1.name = family_name.clone();
    v2.name = family_name;
    let sibling = Product::new(&run, &helper, "sibling", "3.0.0.300");
    let other = Product::new(&run, &helper, "other", "4.0.0.400");

    for product in [&v1, &v2, &sibling, &other] {
        product.install();
    }

    let apps = enumerate_fixture_apps();
    let first = v1.find(&apps);
    let second = v2.find(&apps);
    let sibling_app = sibling.find(&apps);
    let other_app = other.find(&apps);
    assert_eq!(first.display_version.as_deref(), Some(v1.version.as_str()));
    assert_eq!(
        second.display_version.as_deref(),
        Some(v2.version.as_str()),
        "two versions of one display name must both be enumerated"
    );
    assert_ne!(first.registry_id, second.registry_id);
    assert_eq!(first.registry_id, Some(v1.registry_id()));
    assert_eq!(second.registry_id, Some(v2.registry_id()));
    assert!(first
        .uninstall_string
        .as_deref()
        .is_some_and(|command| command.contains("maclean_e2e_uninstall.exe")));
    assert!(first.install_location.is_some());

    // Unknown, malformed, other-product and tampered identities cannot select
    // a real target. In particular, a full ID never falls back to a bare leaf.
    let before_negative = snapshot_products(&[&v1, &v2, &sibling, &other]);
    for query in [
        format!(
            "uninstall:HKCU|64|{}",
            v1.full_key()
                .replacen("HKEY_CURRENT_USER", "HKEY_LOCAL_MACHINE", 1)
        ),
        format!("uninstall:HKCU|32|{}", v1.full_key()),
        format!("uninstall:HKCU|64|{}", other.full_key()),
        format!(
            "uninstall:HKCU|64|{}",
            v1.full_key().replace("Uninstall", "Other")
        ),
    ] {
        let (ok, message) = uninstall_app_with_snapshot(&query, Some(&first));
        assert!(
            !ok,
            "negative selector unexpectedly ran: {query}: {message}"
        );
    }
    let unknown = format!(
        "uninstall:HKCU|64|HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{}_missing",
        run.token
    );
    let (ok, _) = uninstall_app_with_snapshot(&unknown, None);
    assert!(!ok, "nonexistent identity must not uninstall anything");
    assert_eq!(
        before_negative,
        snapshot_products(&[&v1, &v2, &sibling, &other])
    );

    // A valid full ID paired with another product's snapshot is rejected
    // before any command starts.
    let wrong_pair = format!("uninstall:{}", other.registry_id());
    let (ok, message) = uninstall_app_with_snapshot(&wrong_pair, Some(&v1.app_for_pairing()));
    assert!(!ok && message.contains("不一致"), "{message}");

    // Tamper with v2 after scanning. Execution must re-enumerate and refuse the
    // changed UninstallString; restore it before the real positive uninstall.
    let original_command = second.uninstall_string.clone().expect("uninstall command");
    run.reg(&v2.key)
        .args([
            "add",
            &v2.key,
            "/v",
            "UninstallString",
            "/t",
            "REG_SZ",
            "/d",
            &format!(
                "cmd.exe /c echo tampered > \"{}\\tampered-executed.txt\"",
                v2.root.display()
            ),
            "/f",
        ])
        .success("tamper UninstallString");
    let v2_path = format!("uninstall:{}", v2.registry_id());
    let (ok, message) = uninstall_app_with_snapshot(&v2_path, Some(&second));
    assert!(!ok && message.contains("变化"), "{message}");
    assert!(v2.key_exists());
    assert!(!v2.root.join("tampered-executed.txt").exists());
    run.reg(&v2.key)
        .args([
            "add",
            &v2.key,
            "/v",
            "UninstallString",
            "/t",
            "REG_SZ",
            "/d",
            &original_command,
            "/f",
        ])
        .success("restore UninstallString");

    // Positive: remove exactly v1. v2, the shared-name sibling and the other
    // product must survive, including their files and registry identities.
    let v1_path = format!("uninstall:{}", v1.registry_id());
    let (ok, message, needs_restart) =
        uninstall_app_with_snapshot_detailed_for_test(&v1_path, Some(&first));
    assert!(
        ok && !needs_restart,
        "production uninstall failed or requires restart: {message}"
    );
    assert!(!v1.key_exists(), "target uninstall key must disappear");
    assert!(!v1.root.join("installed.txt").exists());
    assert!(v2.key_exists(), "the other version was removed");
    assert!(sibling.key_exists(), "shared/control sibling was removed");
    assert!(other.key_exists(), "other product was removed");
    assert!(v2.root.join("installed.txt").exists());
    assert!(sibling.root.join("installed.txt").exists());
    assert!(other.root.join("installed.txt").exists());
    assert_eq!(
        v2.find_exact().display_version.as_deref(),
        Some("2.0.0.200")
    );
    let _ = sibling_app;
    let _ = other_app;

    // Failed-completion control: the helper exits successfully but keeps its
    // exact uninstall key. clean_uninstall_with_details must mark every
    // residual non-deletable and the production cleanup loop must not delete
    // the test settings key. No forced/manual registry deletion is allowed as
    // a substitute for this assertion.
    let mut stale = Product::new(&run, &helper, "stale", "5.0.0.500");
    stale.install();
    let settings_key = format!(r"{SETTINGS_ROOT}\{}", stale.settings_name());

    run.reg(&settings_key)
        .args([
            "add",
            &settings_key,
            "/v",
            "FixtureValue",
            "/t",
            "REG_SZ",
            "/d",
            &run.token,
            "/f",
        ])
        .success("create isolated residual settings key");
    assert!(
        run.key_exists(&settings_key),
        "fixture residual key was not actually created: {settings_key}"
    );
    let before_uninstall_scan = scan_registry_residual(
        &stale.name,
        Some(&stale.install_location()),
        Some(&stale.publisher),
    );
    assert!(
        before_uninstall_scan
            .iter()
            .any(|item| same_reg_key(&item.key_path, &settings_key)),
        "production pre-uninstall residual scan missed {settings_key}; app_name={:?}; scanned={:?}",
        stale.name,
        before_uninstall_scan
            .iter()
            .map(|item| &item.key_path)
            .collect::<Vec<_>>()
    );

    stale.set_leave_key(true);
    // The snapshot must be taken AFTER the test-only command rewrite, so the
    // production pre-execution comparison exercises the intended control.
    let stale_app = stale.find_exact();

    let stale_path = format!("uninstall:{}", stale.registry_id());
    let (ok, message, residual) = clean_uninstall_with_details(
        &stale_path,
        &stale.name,
        Some(&stale.install_location()),
        Some(&stale.publisher),
        Some(&stale_app),
    );
    assert!(
        !ok,
        "registry still present cannot count as uninstalled: {message}"
    );
    assert!(message.contains("仍存在"), "{message}");
    assert!(
        !residual.registry.is_empty(),
        "the exact isolated settings key should have been scanned"
    );
    let ours: Vec<_> = residual
        .registry
        .iter()
        .filter(|item| same_reg_key(&item.key_path, &settings_key))
        .collect();
    assert_eq!(
        ours.len(),
        1,
        "fixture residual must be found exactly once; expected={settings_key}; app_name={:?}; registry={:?}; message={message}",
        stale.name,
        residual.registry.iter().map(|item| &item.key_path).collect::<Vec<_>>()
    );
    assert!(
        residual.registry.iter().all(|item| !item.deletable),
        "all residuals must lose admission after unconfirmed uninstall"
    );
    let (reg_deleted, _, _) = clean_all_residuals(&residual);
    assert_eq!(reg_deleted, 0);
    assert!(run.key_exists(&settings_key));
    // Even the exact fingerprint from the pre-revocation scan must not restore
    // admission after unconfirmed uninstall.
    let direct = delete_registry_residual_with_snapshot(
        &ours[0].key_path,
        ours[0].value_fingerprint.as_deref(),
    );
    assert!(
        !direct.0,
        "revoked stale residual was deleted: {}",
        direct.1
    );
    assert!(run.key_exists(&settings_key));

    // Cleanup by the test harness only after all assertions. This uses the
    // exact nonce root, never Uninstall root or HKLM.
    run.cleanup_exact_nonce_keys();
    println!(
        "MACLEAN_APP_E2E_JSON {}",
        serde_json_like_summary(&run.token, "exe", "passed")
    );
    println!(
        "UWP_BLOCKED reason=no signed self-created package/certificate lifecycle implemented in this minimal target; no UWP success claimed"
    );
}

fn uninstall_app_with_snapshot_detailed_for_test(
    path: &str,
    expected: Option<&WindowsAppInfo>,
) -> (bool, String, bool) {
    maclean_core::scanner::windows_apps::uninstall_app_with_snapshot_detailed(path, expected)
}

fn enumerate_fixture_apps() -> Vec<WindowsAppInfo> {
    #[cfg(target_os = "windows")]
    {
        scan_registry_uninstall_for_lifecycle_e2e()
    }
    #[cfg(not(target_os = "windows"))]
    {
        get_installed_apps()
    }
}

fn same_reg_key(left: &str, right: &str) -> bool {
    fn normalize(value: &str) -> String {
        let value = value.replace('/', "\\");
        let value = value.trim_end_matches('\\').to_ascii_lowercase();
        let value = value
            .strip_prefix("hkey_current_user")
            .map(|suffix| format!("hkcu{suffix}"))
            .or_else(|| {
                value
                    .strip_prefix("hkey_local_machine")
                    .map(|suffix| format!("hklm{suffix}"))
            })
            .unwrap_or(value);
        value
    }
    normalize(left) == normalize(right)
}

fn snapshot_products(products: &[&Product]) -> Vec<bool> {
    products.iter().map(|p| p.key_exists()).collect()
}

fn serde_json_like_summary(token: &str, backend: &str, status: &str) -> String {
    format!(
        "{{\"status\":\"{status}\",\"backend\":\"{backend}\",\"token\":\"{token}\",\"production_enumeration\":true,\"production_uninstall\":true,\"hklm_modified\":false,\"uwp\":\"blocked\"}}"
    )
}

struct IsolatedProfile {
    base: PathBuf,
    old_local: Option<std::ffi::OsString>,
    old_roaming: Option<std::ffi::OsString>,
    old_home: Option<std::ffi::OsString>,
    old_userprofile: Option<std::ffi::OsString>,
    old_tmp: Option<std::ffi::OsString>,
    old_temp: Option<std::ffi::OsString>,
}

impl IsolatedProfile {
    fn install() -> Self {
        let base = std::env::temp_dir().join(format!(
            "maclean-app-e2e-profile-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let local = base.join("AppData/Local");
        let roaming = base.join("AppData/Roaming");
        std::fs::create_dir_all(local.join("Temp")).expect("create isolated LOCALAPPDATA");
        std::fs::create_dir_all(&roaming).expect("create isolated APPDATA");
        let old_local = std::env::var_os("LOCALAPPDATA");
        let old_roaming = std::env::var_os("APPDATA");
        // 不重定向 USERPROFILE/HOME：Windows reg.exe 仍需要真实交互式用户
        // profile 来解析 HKCU。注册表安全由唯一键前缀与 allowed_key 保证。
        let old_home = None;
        let old_userprofile = None;
        let old_tmp = std::env::var_os("TMP");
        let old_temp = std::env::var_os("TEMP");
        // SAFETY: this integration target has one lifecycle test; values are
        // restored on drop and no other test thread reads them in this process.
        unsafe {
            std::env::set_var("LOCALAPPDATA", &local);
            std::env::set_var("APPDATA", roaming);
            std::env::set_var("TMP", local.join("Temp"));
            std::env::set_var("TEMP", local.join("Temp"));
        }
        Self {
            base,
            old_local,
            old_roaming,
            old_home,
            old_userprofile,
            old_tmp,
            old_temp,
        }
    }
}

impl Drop for IsolatedProfile {
    fn drop(&mut self) {
        // SAFETY: restoration occurs after the fixture Run has been dropped.
        unsafe {
            restore_var("LOCALAPPDATA", self.old_local.take());
            restore_var("APPDATA", self.old_roaming.take());
            restore_var("HOME", self.old_home.take());
            restore_var("USERPROFILE", self.old_userprofile.take());
            restore_var("TMP", self.old_tmp.take());
            restore_var("TEMP", self.old_temp.take());
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

unsafe fn restore_var(key: &str, old: Option<std::ffi::OsString>) {
    match old {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
    }
}

struct Run {
    token: String,
    base: PathBuf,
}

impl Run {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("MacLeanE2E_{tag}_{}_{nanos}_{seq}", std::process::id());
        let temp = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir());
        let base = temp.join("Temp").join(&token);
        std::fs::create_dir_all(&base).expect("create nonce TEMP root");
        Self { token, base }
    }

    fn preflight(&self) {
        assert!(cfg!(target_os = "windows"));
        assert!(
            self.base
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase()
                .contains("\\appdata\\local\\temp\\"),
            "fixture root must be under %LOCALAPPDATA%\\Temp: {}",
            self.base.display()
        );
        let output = Command::new("reg")
            .args([
                "query",
                r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            ])
            .output()
            .expect("reg.exe must be available");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let missing_root = !output.status.success()
            && (stderr.contains("unable to find the specified registry key or value")
                || stderr.contains("找不到指定的注册表项或值"));
        assert!(
            output.status.success() || missing_root,
            "HKCU Uninstall root query failed for a reason other than missing root: status={:?}, stderr={stderr}",
            output.status.code()
        );
        assert!(!self.key_exists(&format!(r"{UNINSTALL_ROOT}\{}", self.token)));
    }

    fn reg(&self, key: &str) -> RegCommand {
        assert!(self.allowed_key(key), "refusing non-fixture key: {key}");
        RegCommand {
            command: Command::new("reg"),
            key: key.to_string(),
        }
    }

    fn allowed_key(&self, key: &str) -> bool {
        let lower = key.replace('/', "\\").to_ascii_lowercase();
        let token = self.token.to_ascii_lowercase();
        [UNINSTALL_ROOT, SETTINGS_ROOT].iter().any(|root| {
            let prefix = format!("{}\\{token}", root.to_ascii_lowercase());
            let Some(leaf) = lower.strip_prefix(&prefix) else {
                return false;
            };
            // DisplayName includes a space (for example "<nonce> stale"), while
            // Uninstall product keys use an underscore. Never allow a subtree
            // below either unique direct test leaf.
            !leaf.is_empty()
                && !leaf.contains('\\')
                && (leaf.starts_with('_') || leaf.starts_with(' '))
        })
    }

    fn key_exists(&self, key: &str) -> bool {
        if !self.allowed_key(key) {
            return false;
        }
        Command::new("reg")
            .args(["query", key])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn cleanup_exact_nonce_keys(&self) {
        // Enumerate only direct children of the two roots and delete leaves
        // whose names start with this run's nonce. Never recursive-delete the
        // root or any shared vendor key.
        for root in [UNINSTALL_ROOT, SETTINGS_ROOT] {
            let Ok(output) = Command::new("reg").args(["query", root]).output() else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines().map(str::trim) {
                if !line.starts_with("HKEY") {
                    continue;
                }
                let leaf = line.rsplit('\\').next().unwrap_or("");
                if leaf.starts_with(&self.token) {
                    let _ = Command::new("reg").args(["delete", line, "/f"]).status();
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.cleanup_exact_nonce_keys();
    }
}

struct RegCommand {
    command: Command,
    key: String,
}

impl RegCommand {
    fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.command.args(args);
        self
    }

    fn success(&mut self, action: &str) -> Output {
        let output = self
            .command
            .output()
            .unwrap_or_else(|error| panic!("{action}: failed to start reg: {error}"));
        assert!(
            output.status.success(),
            "{action} failed for {}: {}",
            self.key,
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

struct Product {
    token: String,
    name: String,
    version: String,
    publisher: String,
    key: String,
    root: PathBuf,
    helper: PathBuf,
    leave_key: bool,
}

impl Product {
    fn new(run: &Run, helper: &Path, kind: &str, version: &str) -> Self {
        let name = format!("{} {}", run.token, kind);
        let key = format!(r"{UNINSTALL_ROOT}\{}_{kind}", run.token);
        let root = run.base.join(format!("{}_{kind}-{}", run.token, version));
        Self {
            token: run.token.clone(),
            name: name.clone(),
            version: version.to_string(),
            publisher: format!("{} Publisher", run.token),
            key,
            root,
            helper: helper.to_path_buf(),
            leave_key: false,
        }
    }

    fn full_key(&self) -> String {
        self.key.replacen("HKCU", "HKEY_CURRENT_USER", 1)
    }

    fn registry_id(&self) -> String {
        format_registry_id("HKCU", "64", &self.full_key())
    }

    fn settings_name(&self) -> String {
        // scan_registry_residual only matches direct HKCU\SOFTWARE children
        // whose normalized key equals the full unique DisplayName.
        self.name.clone()
    }

    fn install_location(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    fn install(&self) {
        let output = Command::new(&self.helper)
            .arg("install")
            .args(["--token", &self.token])
            .args(["--key", &self.key])
            .args(["--root", self.root.to_str().expect("UTF-8 TEMP")])
            .args(["--name", &self.name])
            .args(["--version", &self.version])
            .args(["--publisher", &self.publisher])
            .output()
            .expect("run fixture installer");
        assert!(
            output.status.success(),
            "fixture installer failed for {}: status={:?}\nstdout={}\nstderr={}",
            self.key,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(self.key_exists());
    }

    fn set_leave_key(&mut self, value: bool) {
        self.leave_key = value;
        // Rewrite QuietUninstallString/UninstallString to include the control
        // flag through a tiny wrapper argument accepted by the same signed-by-
        // nothing local test exe. Snapshot is taken only after this rewrite.
        if value {
            let command = format!(
                "\"{}\" uninstall --token {} --key \"{}\" --root \"{}\" --silent --leave-key",
                self.root.join("maclean_e2e_uninstall.exe").display(),
                self.token,
                self.key,
                self.root.display()
            );
            Command::new("reg")
                .args([
                    "add",
                    &self.key,
                    "/v",
                    "UninstallString",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &command,
                    "/f",
                ])
                .status()
                .expect("set leave-key control");
            Command::new("reg")
                .args([
                    "add",
                    &self.key,
                    "/v",
                    "QuietUninstallString",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &command,
                    "/f",
                ])
                .status()
                .expect("set leave-key quiet control");
        }
    }

    fn key_exists(&self) -> bool {
        Command::new("reg")
            .args(["query", &self.key])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn find(&self, apps: &[WindowsAppInfo]) -> WindowsAppInfo {
        let id = self.registry_id();
        let matches: Vec<_> = apps
            .iter()
            .filter(|app| app.registry_id.as_deref() == Some(id.as_str()))
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly one production-enumerated record for {}; got {} (all test names: {:?})",
            id,
            matches.len(),
            apps.iter()
                .filter(|app| app.name.contains(&self.token))
                .map(|app| (&app.name, &app.registry_id))
                .collect::<Vec<_>>()
        );
        matches[0].clone()
    }

    fn find_exact(&self) -> WindowsAppInfo {
        let id = self.registry_id();
        let app = find_app_by_key(&format!("uninstall:{id}"))
            .unwrap_or_else(|error| panic!("exact lookup failed for {id}: {error}"))
            .unwrap_or_else(|| panic!("exact lookup found no app for {id}"));
        assert_eq!(app.registry_id.as_deref(), Some(id.as_str()));
        assert_eq!(app.name, self.name);
        app
    }

    fn app_for_pairing(&self) -> WindowsAppInfo {
        self.find_exact()
    }
}

fn build_helper(run: &Run) -> PathBuf {
    // Cargo builds test helpers as separate binaries only with an explicit
    // [[bin]] target. To keep this target self-contained, compile the helper
    // source with rustc directly into the nonce TEMP directory. No crates or
    // network access are needed by helper.rs.
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/windows_app_lifecycle_e2e/helper.rs");
    let output = run.base.join("maclean_e2e_installer.exe");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let result = Command::new(rustc)
        .arg("--edition=2021")
        .arg("-O")
        .arg("-o")
        .arg(&output)
        .arg(&source)
        .output()
        .expect("compile test helper with rustc");
    assert!(
        result.status.success(),
        "rustc helper failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    output
}
