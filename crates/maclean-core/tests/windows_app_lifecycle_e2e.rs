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

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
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
    find_app_by_key, uninstall_app_with_snapshot,
};
use maclean_core::scanner::windows_identity::format_registry_id;

static SEQ: AtomicU64 = AtomicU64::new(0);
static PRESERVE_PROFILE: AtomicU64 = AtomicU64::new(0);
const UNINSTALL_ROOT: &str = r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
const SETTINGS_ROOT: &str = r"HKCU\SOFTWARE";
const MATRIX_FORMAT: &str = "maclean-windows-installer-evidence-v1";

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
    let _ = run.cleanup_exact_nonce_keys();
    println!(
        "MACLEAN_APP_E2E_JSON {}",
        serde_json_like_summary(&run.token, "exe", "passed")
    );
    println!(
        "UWP_BLOCKED reason=no signed self-created package/certificate lifecycle implemented in this minimal target; no UWP success claimed"
    );

    // Keep the existing exact test filter meaningful: the manually dispatched
    // workflow names this test explicitly, so a separate #[test] would not run.
    run_msi_matrix_and_generate_deferred_scripts();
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
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // GitHub exposes RUNNER_TEMP and cleans the shared runner after the
        // job. Prefer it over the user's general TEMP, but always create a new
        // nonce child and remove only that child in Drop.
        let temp_parent = std::env::var_os("RUNNER_TEMP")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let base = temp_parent.join(format!(
            "maclean-app-e2e-profile-{}-{nanos}",
            std::process::id()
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
        if PRESERVE_PROFILE.load(Ordering::Relaxed) == 0 {
            let _ = std::fs::remove_dir_all(&self.base);
        } else {
            println!(
                "EVIDENCE_PROFILE_RETENTION exact_nonce_dir={}",
                self.base.display()
            );
        }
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
    adopted_msi: RefCell<Vec<AdoptedMsi>>,
    preserve_base: Cell<bool>,
}

#[derive(Clone)]
struct AdoptedMsi {
    product_code: String,
    key: String,
    root: PathBuf,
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
        Self {
            token,
            base,
            adopted_msi: RefCell::new(Vec::new()),
            preserve_base: Cell::new(false),
        }
    }

    fn adopt_msi(&self, product: AdoptedMsi) {
        let mut adopted = self.adopted_msi.borrow_mut();
        if !product.key.is_empty() {
            if let Some(placeholder) = adopted
                .iter_mut()
                .find(|item| item.product_code == product.product_code && item.key.is_empty())
            {
                placeholder.key = product.key;
                return;
            }
            if adopted.iter().any(|item| {
                item.product_code == product.product_code && same_reg_key(&item.key, &product.key)
            }) {
                return;
            }
        } else if adopted
            .iter()
            .any(|item| item.product_code == product.product_code && item.key.is_empty())
        {
            return;
        }
        adopted.push(product);
    }

    fn forget_msi(&self, key: &str) {
        self.adopted_msi
            .borrow_mut()
            .retain(|item| !same_reg_key(&item.key, key));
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
        let normalized = key.replace('/', "\\");
        let lower = normalized.to_ascii_lowercase();
        let token = self.token.to_ascii_lowercase();
        let nonce_leaf_allowed = [UNINSTALL_ROOT, SETTINGS_ROOT].iter().any(|root| {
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
        });
        nonce_leaf_allowed
            || self
                .adopted_msi
                .borrow()
                .iter()
                .any(|item| same_reg_key(&item.key, &normalized))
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

    fn cleanup_exact_nonce_keys(&self) -> bool {
        // Best-effort MSI removal uses only ProductCodes whose actual HKCU key
        // was adopted after exact production enumeration. No HKLM command or
        // broad MSI product enumeration is ever issued. Returns false if an
        // adopted product survives, so a successful test cannot hide it.
        let mut all_removed = true;
        let adopted = self.adopted_msi.borrow().clone();
        for product in adopted {
            if product.key.is_empty() {
                // Scope was never proven. Do not risk an HKLM uninstall by
                // guessing from a generated ProductCode.
                println!(
                    "CLEANUP_UNVERIFIED_SCOPE productCode={} root={}; no automatic msiexec /x",
                    product.product_code,
                    product.root.display()
                );
                all_removed = false;
                continue;
            }
            if !self.key_exists(&product.key) {
                self.forget_msi(&product.key);
                continue;
            }
            let _ = Command::new("msiexec")
                .args([
                    "/x",
                    &product.product_code,
                    "/quiet",
                    "/norestart",
                    "MSIINSTALLPERUSER=1",
                ])
                .status();
            if self.key_exists(&product.key) {
                // Never turn a failed MSI uninstall into "clean" state by
                // deleting ARP's registry leaf. Keep adoption for a retry and
                // make the cleanup failure visible to the test.
                println!(
                    "CLEANUP_BLOCKED productCode={} exactHkcuKey={}",
                    product.product_code, product.key
                );
                all_removed = false;
                continue;
            }
            self.forget_msi(&product.key);
        }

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
        if !self.preserve_base.get() {
            let _ = std::fs::remove_dir_all(&self.base);
        } else {
            println!("EVIDENCE_RETENTION exact_nonce_dir={}", self.base.display());
        }
        all_removed
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.cleanup_exact_nonce_keys();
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

// ---------------------------------------------------------------------------
// Real MSI matrix and explicitly deferred Inno/NSIS capability evidence.
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn run_msi_matrix_and_generate_deferred_scripts() {
    let run = Run::new("msi_lifecycle");
    run.preflight();
    let tools = InstallerTools::detect();
    generate_deferred_scripts(&run, &tools);

    if let Some(reason) = tools.msi_blocked_reason() {
        let evidence = MatrixEvidence::blocked("msi", &run.token, &reason, &tools);
        evidence.print_and_write(&run);
        panic!("BLOCKED MSI real-install matrix: {reason}; no MSI success claimed");
    }

    let wix_dir = tools.wix_dir.as_ref().expect("checked above").clone();
    let mut evidence = MatrixEvidence::new("msi", &run.token);
    evidence.tools = tools.as_map();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_msi_matrix(&run, &wix_dir, &mut evidence)
    }));
    if let Err(payload) = result {
        let reason = panic_message(&payload);
        evidence.status = "failed".into();
        evidence.blocked_reason = Some(reason);
        run.preserve_base.set(true);
        evidence.print_and_write(&run);
        std::panic::resume_unwind(payload);
    }
}

#[cfg(target_os = "windows")]
fn execute_msi_matrix(run: &Run, wix_dir: &Path, evidence: &mut MatrixEvidence) {
    use sha2::{Digest, Sha256};

    let v1 = MsiFixture::new(run, "v1", "1.0.100");
    let v2 = MsiFixture::new(run, "v2", "2.0.200");
    let sibling = MsiFixture::new(run, "sibling", "3.0.300");
    let other = MsiFixture::new(run, "other", "4.0.400");

    for product in [&v1, &v2, &sibling, &other] {
        product.build(run, wix_dir);
        let bytes = std::fs::read(&product.msi).expect("read built MSI for SHA-256");
        let digest = hex_lower(Sha256::digest(&bytes).as_slice());
        evidence
            .sha256
            .insert(product.kind.to_string(), digest.clone());
        evidence.packages.insert(
            product.kind.to_string(),
            PackageEvidence {
                file: product
                    .msi
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                sha256: digest,
                product_code: product.product_code_braced(),
                version: product.version.clone(),
            },
        );
    }

    for product in [&v1, &v2, &sibling, &other] {
        // Adopt every generated ProductCode before installation. If discovery
        // fails, Drop can still remove only this unique test product.
        run.adopt_msi(AdoptedMsi {
            product_code: product.product_code_braced(),
            key: String::new(),
            root: product.root.clone(),
        });
        product.install();
        // Discover the actual Windows Installer product leaf. Do not assume
        // the packed GUID equals the Uninstall key or its compressed form.
        // Adopt every HKCU record matching this unique nonce name/version
        // before stricter path assertions, so failures remain cleanable.
        let apps = enumerate_fixture_apps();
        for app in apps.iter().filter(|app| {
            app.name == product.display_name()
                && app.display_version.as_deref() == Some(product.version.as_str())
        }) {
            if let Some(id) = app.registry_id.as_deref() {
                if let Some(key) = id.splitn(3, '|').nth(2) {
                    if is_exact_hkcu_uninstall_key(key) {
                        run.adopt_msi(AdoptedMsi {
                            product_code: product.product_code_braced(),
                            key: key.to_string(),
                            root: product.root.clone(),
                        });
                    }
                }
            }
        }
        let found = product.find_exact(&apps);
        let id = found.registry_id.clone().expect("full HKCU registry ID");
        assert!(
            id.starts_with("HKCU|64|") || id.starts_with("HKCU|32|"),
            "MSI was not registered in a supported HKCU view: {id}"
        );
        let full_key = id.splitn(3, '|').nth(2).expect("full key").to_string();
        assert!(
            is_exact_hkcu_uninstall_key(&full_key)
                && (run.allowed_key(&full_key) || found.name == product.display_name()),
            "refusing to adopt non-fixture or out-of-scope MSI key: {full_key}"
        );
        run.adopt_msi(AdoptedMsi {
            product_code: product.product_code_braced(),
            key: full_key,
            root: product.root.clone(),
        });
        evidence.installed.push(id.clone());
        evidence.enumerated.push(id.clone());
        assert_eq!(
            found.display_version.as_deref(),
            Some(product.version.as_str())
        );
        assert_eq!(found.name, product.display_name());
        assert!(found
            .uninstall_string
            .as_deref()
            .is_some_and(|command| command.to_ascii_lowercase().contains("msiexec")));
        assert!(product.root.join("installed.txt").is_file());
    }

    let apps = enumerate_fixture_apps();
    let first = v1.find_exact(&apps);
    let second = v2.find_exact(&apps);
    let sibling_app = sibling.find_exact(&apps);
    let other_app = other.find_exact(&apps);
    assert_ne!(first.registry_id, second.registry_id);
    assert_eq!(first.name, second.name);
    assert_ne!(first.install_location, second.install_location);

    // Negative selectors cannot execute MSI. In particular, never substitute
    // HKLM in a live command: this is only a rejected selector string.
    let before = vec![
        first.registry_id.clone().unwrap(),
        second.registry_id.clone().unwrap(),
        sibling_app.registry_id.clone().unwrap(),
        other_app.registry_id.clone().unwrap(),
    ];
    let wrong_view = if before[0].starts_with("HKCU|64|") {
        "32"
    } else {
        "64"
    };
    for query in [
        format!(
            "uninstall:{}",
            before[0].replace("HKEY_CURRENT_USER", "HKEY_LOCAL_MACHINE")
        ),
        format!(
            "uninstall:HKCU|{wrong_view}|{}",
            before[0].splitn(3, '|').nth(2).unwrap()
        ),
        format!("uninstall:{}", before[3]),
    ] {
        let (ok, message) = uninstall_app_with_snapshot(&query, Some(&first));
        assert!(!ok, "MSI negative selector executed: {query}: {message}");
    }
    let wrong_pair = format!("uninstall:{}", before[3]);
    let (ok, message) = uninstall_app_with_snapshot(&wrong_pair, Some(&first));
    assert!(!ok && message.contains("不一致"), "{message}");
    let after_negative: BTreeSet<_> = enumerate_fixture_apps()
        .iter()
        .filter(|app| app.name.contains(&run.token))
        .filter_map(|app| app.registry_id.clone())
        .collect();
    for id in &before {
        assert!(after_negative.contains(id), "negative control removed {id}");
    }

    // Tamper with v2's actual quiet command after enumeration. No msiexec may
    // start and no sentinel may be created; restore the exact original value.
    let v2_id = second.registry_id.clone().unwrap();
    let v2_key = v2_id.splitn(3, '|').nth(2).unwrap().to_string();
    let original_quiet = second.quiet_uninstall_string.clone();
    run.reg(&v2_key)
        .args([
            "add",
            &v2_key,
            "/v",
            "QuietUninstallString",
            "/t",
            "REG_SZ",
            "/d",
            &format!(
                "cmd.exe /c echo tampered > \"{}\\msi-tampered.txt\"",
                v2.root.display()
            ),
            "/f",
        ])
        .success("tamper MSI QuietUninstallString");
    let (ok, message) = uninstall_app_with_snapshot(&format!("uninstall:{v2_id}"), Some(&second));
    assert!(!ok && message.contains("变化"), "{message}");
    assert!(!v2.root.join("msi-tampered.txt").exists());
    if let Some(original) = original_quiet {
        run.reg(&v2_key)
            .args([
                "add",
                &v2_key,
                "/v",
                "QuietUninstallString",
                "/t",
                "REG_SZ",
                "/d",
                &original,
                "/f",
            ])
            .success("restore MSI QuietUninstallString");
    } else {
        run.reg(&v2_key)
            .args(["delete", &v2_key, "/v", "QuietUninstallString", "/f"])
            .success("remove test-added QuietUninstallString");
    }

    // Positive: production code executes msiexec /x {v1} /quiet /norestart.
    let (ok, message, needs_restart) = uninstall_app_with_snapshot_detailed_for_test(
        &format!("uninstall:{}", before[0]),
        Some(&first),
    );
    assert!(
        ok && !needs_restart,
        "MSI uninstall failed/restart: {message}"
    );
    assert!(
        !v1.key_exists_via_msi(&first),
        "v1 HKCU key survived successful uninstall"
    );
    assert!(!v1.root.join("installed.txt").exists());
    let remaining_apps = enumerate_fixture_apps();
    assert!(
        !remaining_apps
            .iter()
            .any(|app| app.registry_id.as_deref() == Some(before[0].as_str())),
        "uninstalled v1 still appears in production enumeration"
    );
    for (product, app) in [
        (&v2, &second),
        (&sibling, &sibling_app),
        (&other, &other_app),
    ] {
        let id = app.registry_id.as_ref().unwrap();
        assert!(product.key_exists_via_msi(app), "sibling removed: {id}");
        assert!(product.root.join("installed.txt").exists());
        let remaining = product.find_exact(&remaining_apps);
        assert_eq!(remaining.registry_id.as_deref(), Some(id.as_str()));
        evidence.sibling_preserved.push(id.clone());
        if !evidence.enumerated.contains(id) {
            evidence.enumerated.push(id.clone());
        }
    }
    evidence.uninstalled.push(before[0].clone());
    // All surviving siblings stay adopted so Drop can remove them. v1's
    // product is already absent; forget only that exact key.
    run.forget_msi(&v1.adopted_key.borrow());
    evidence.production_enumeration = true;
    evidence.production_uninstall = true;
    evidence.uwp = "blocked".to_string();
    evidence.uwp_reason = Some(UWP_BLOCKED_REASON.to_string());
    run.preserve_base.set(true);
    let cleanup_ok = run.cleanup_exact_nonce_keys();
    if !cleanup_ok {
        evidence.status = "failed".to_string();
        evidence.blocked_reason = Some(
            "selective uninstall passed, but one or more adopted fixture products could not be cleaned; see CLEANUP_BLOCKED"
                .into(),
        );
        evidence.print_and_write(run);
        panic!("MSI fixture cleanup failed; test is not green");
    }
    evidence.status = "passed".to_string();
    evidence.blocked_reason = None;
    evidence.print_and_write(run);
    println!("UWP_BLOCKED reason={UWP_BLOCKED_REASON}");
    println!(
        "INSTALLER_SCRIPT_ONLY backend=inno installed=false enumerated=false uninstalled=false reason=compiler-detected-but-no-real-install-matrix-claimed"
    );
    println!(
        "INSTALLER_SCRIPT_ONLY backend=nsis installed=false enumerated=false uninstalled=false reason=generator-script-only-no-real-install-matrix-claimed"
    );
}

const UWP_BLOCKED_REASON: &str =
    "no self-created signed MSIX package/certificate lifecycle; no UWP success claimed";

#[cfg(target_os = "windows")]
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PackageEvidence {
    file: String,
    sha256: String,
    product_code: String,
    version: String,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MatrixEvidence {
    format: &'static str,
    status: String,
    backend: String,
    token: String,
    sha256: BTreeMap<String, String>,
    packages: BTreeMap<String, PackageEvidence>,
    installed: Vec<String>,
    enumerated: Vec<String>,
    uninstalled: Vec<String>,
    sibling_preserved: Vec<String>,
    blocked_reason: Option<String>,
    uwp: String,
    uwp_reason: Option<String>,
    hklm_modified: bool,
    production_enumeration: bool,
    production_uninstall: bool,
    script_path: Option<String>,
    tools: BTreeMap<String, ToolEvidence>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolEvidence {
    available: bool,
    path: Option<String>,
    version: Option<String>,
    blocked_reason: Option<String>,
}

impl MatrixEvidence {
    fn new(backend: &str, token: &str) -> Self {
        Self {
            format: MATRIX_FORMAT,
            status: "running".into(),
            backend: backend.into(),
            token: token.into(),
            sha256: BTreeMap::new(),
            packages: BTreeMap::new(),
            installed: Vec::new(),
            enumerated: Vec::new(),
            uninstalled: Vec::new(),
            sibling_preserved: Vec::new(),
            blocked_reason: None,
            uwp: "blocked".into(),
            uwp_reason: Some(UWP_BLOCKED_REASON.into()),
            hklm_modified: false,
            production_enumeration: false,
            production_uninstall: false,
            script_path: None,
            tools: BTreeMap::new(),
        }
    }

    #[cfg(target_os = "windows")]
    fn blocked(backend: &str, token: &str, reason: &str, tools: &InstallerTools) -> Self {
        let mut evidence = Self::new(backend, token);
        evidence.status = "blocked".into();
        evidence.blocked_reason = Some(reason.into());
        evidence.tools = tools.as_map();
        evidence
    }

    fn to_json(&self) -> String {
        serde_json::to_string(self).expect("serialize installer evidence")
    }

    fn print_and_write(&self, run: &Run) {
        PRESERVE_PROFILE.fetch_add(1, Ordering::Relaxed);
        run.preserve_base.set(true);
        let json = self.to_json();
        println!("MACLEAN_INSTALLER_E2E_JSON {json}");
        let path = run
            .base
            .join(format!("installer-evidence-{}.json", self.backend));
        if let Err(error) = std::fs::write(&path, &json) {
            println!(
                "EVIDENCE_WRITE_BLOCKED path={} error={error}",
                path.display()
            );
        } else {
            println!("EVIDENCE_JSON_PATH {}", path.display());
        }
    }
}

#[cfg(target_os = "windows")]
struct InstallerTools {
    wix_dir: Option<PathBuf>,
    inno: Option<PathBuf>,
    nsis: Option<PathBuf>,
    reasons: BTreeMap<String, String>,
}

#[cfg(target_os = "windows")]
impl InstallerTools {
    fn detect() -> Self {
        let mut reasons = BTreeMap::new();
        let wix_dir = detect_wix()
            .inspect_err(|error| {
                reasons.insert("wix".into(), error.clone());
            })
            .ok();
        let inno = detect_inno();
        let nsis = detect_nsis();
        Self {
            wix_dir,
            inno,
            nsis,
            reasons,
        }
    }

    fn msi_blocked_reason(&self) -> Option<String> {
        if self.wix_dir.is_some() {
            None
        } else {
            Some(self.reasons.get("wix").cloned().unwrap_or_else(|| {
                "WiX v3 candle.exe/light.exe unavailable; no install attempted".into()
            }))
        }
    }

    fn as_map(&self) -> BTreeMap<String, ToolEvidence> {
        let mut map = BTreeMap::new();
        map.insert(
            "wix".into(),
            path_tool(self.wix_dir.as_deref(), self.reasons.get("wix")),
        );
        map.insert("inno".into(), path_tool(self.inno.as_deref(), None));
        map.insert("nsis".into(), path_tool(self.nsis.as_deref(), None));
        map.insert(
            "uwp".into(),
            ToolEvidence {
                available: false,
                path: None,
                version: None,
                blocked_reason: Some(UWP_BLOCKED_REASON.into()),
            },
        );
        map
    }
}

#[cfg(target_os = "windows")]
fn path_tool(path: Option<&Path>, reason: Option<&String>) -> ToolEvidence {
    ToolEvidence {
        available: path.is_some(),
        path: path.map(|path| path.display().to_string()),
        version: None,
        blocked_reason: reason.cloned().or_else(|| {
            if path.is_none() {
                Some("tool not found; no install attempted".into())
            } else {
                None
            }
        }),
    }
}

#[cfg(target_os = "windows")]
fn detect_wix() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(root) = std::env::var_os("WIX") {
        candidates.push(PathBuf::from(root).join("bin"));
    }
    if let Some(root) = std::env::var_os("WIX_TOOLSET_PATH") {
        let root = PathBuf::from(root);
        candidates.push(root.clone());
        candidates.push(root.join("bin"));
    }
    candidates.extend([
        PathBuf::from(r"C:\Program Files (x86)\WiX Toolset v3.14\bin"),
        PathBuf::from(r"C:\Program Files (x86)\WiX Toolset v3.11\bin"),
        PathBuf::from(r"C:\Program Files\WiX Toolset v3.14\bin"),
    ]);
    if let Some(path) = find_on_path("candle.exe") {
        candidates.push(path.parent().unwrap_or(Path::new(".")).to_path_buf());
    }
    for candidate in candidates {
        if candidate.join("candle.exe").is_file() && candidate.join("light.exe").is_file() {
            return Ok(candidate);
        }
    }
    Err("WiX v3 candle.exe/light.exe not found; set WIX or WIX_TOOLSET_PATH; test does not download tools".into())
}

#[cfg(target_os = "windows")]
fn detect_inno() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .or_else(|| find_on_path("ISCC.exe"))
}

#[cfg(target_os = "windows")]
fn detect_nsis() -> Option<PathBuf> {
    [
        r"C:\Program Files (x86)\NSIS\makensis.exe",
        r"C:\Program Files\NSIS\makensis.exe",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
    .or_else(|| find_on_path("makensis.exe"))
}

#[cfg(target_os = "windows")]
fn find_on_path(file: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(file))
        .find(|path| path.is_file())
}

#[cfg(target_os = "windows")]
struct MsiFixture {
    token: String,
    kind: &'static str,
    version: String,
    upgrade_code: String,
    product_code: String,
    component_code: String,
    root: PathBuf,
    source_root: PathBuf,
    msi: PathBuf,
    adopted_key: RefCell<String>,
}

#[cfg(target_os = "windows")]
impl MsiFixture {
    fn new(run: &Run, kind: &'static str, version: &str) -> Self {
        let product_code = deterministic_guid(&run.token, kind, "product");
        let upgrade_family = if kind == "other" { "other" } else { "family" };
        Self {
            token: run.token.clone(),
            kind,
            version: version.into(),
            upgrade_code: deterministic_guid(&run.token, upgrade_family, "upgrade"),
            product_code: product_code.clone(),
            component_code: deterministic_guid(&run.token, kind, "component"),
            root: run.base.join(format!("installed-msi-{kind}-{version}")),
            source_root: run.base.join(format!("payload-{kind}")),
            msi: run.base.join(format!("{kind}.msi")),
            adopted_key: RefCell::new(String::new()),
        }
    }

    fn display_name(&self) -> String {
        if self.kind == "other" {
            format!("{} Other MSI Product", self.token)
        } else {
            format!("{} MSI Product", self.token)
        }
    }

    fn product_code_braced(&self) -> String {
        format!("{{{}}}", self.product_code.to_ascii_uppercase())
    }

    fn build(&self, run: &Run, wix_dir: &Path) {
        std::fs::create_dir_all(&self.source_root).expect("create MSI build payload root");
        assert!(
            !self.root.exists(),
            "install target must start absent: {}",
            self.root.display()
        );
        std::fs::write(
            self.source_root.join("installed.txt"),
            format!("version={}\n", self.version),
        )
        .expect("write MSI payload marker");
        let source = include_str!("fixtures/msi_per_user.wxs")
            .replace("__TOKEN__", &self.token)
            .replace("__KIND__", self.kind)
            .replace("__VERSION__", &self.version)
            .replace("__UPGRADE_CODE__", &self.upgrade_code)
            .replace("__PRODUCT_CODE__", &self.product_code)
            .replace("__COMPONENT_CODE__", &self.component_code)
            .replace("__ROOT__", &xml_escape(&self.source_root.to_string_lossy()));
        let wxs = run.base.join(format!("{kind}.wxs", kind = self.kind));
        let wixobj = run.base.join(format!("{kind}.wixobj", kind = self.kind));
        std::fs::write(&wxs, source).expect("write generated WiX source");
        run.command_checked(
            wix_dir.join("candle.exe"),
            &[
                "-nologo",
                "-out",
                &wixobj.to_string_lossy(),
                &wxs.to_string_lossy(),
            ],
            "candle MSI fixture",
        );
        run.command_checked(
            wix_dir.join("light.exe"),
            &[
                "-nologo",
                "-sval",
                "-out",
                &self.msi.to_string_lossy(),
                &wixobj.to_string_lossy(),
            ],
            "light MSI fixture",
        );
        assert!(
            self.msi.is_file(),
            "MSI was not produced: {}",
            self.msi.display()
        );
    }

    fn install(&self) {
        let log = self.msi.with_extension("install.log");
        let install_dir = format!("INSTALLDIR={}", self.root.display());
        let msi_path = self.msi.to_string_lossy().into_owned();
        let log_path = log.to_string_lossy().into_owned();
        let output = Command::new("msiexec")
            .args([
                "/i",
                &msi_path,
                "/quiet",
                "/norestart",
                &install_dir,
                "/L*v",
                &log_path,
            ])
            .output()
            .expect("start msiexec install");
        assert!(
            output.status.success(),
            "MSI install failed kind={} status={:?}; log={}\n{}",
            self.kind,
            output.status.code(),
            log.display(),
            msi_log_tail(&log)
        );
    }

    fn find_exact(&self, apps: &[WindowsAppInfo]) -> WindowsAppInfo {
        let matches: Vec<_> =
            apps.iter()
                .filter(|app| {
                    app.name == self.display_name()
                        && app.display_version.as_deref() == Some(self.version.as_str())
                        && app.install_location.as_deref().is_some_and(|location| {
                            same_path(location, &self.root.to_string_lossy())
                        })
                })
                .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected one exact MSI {} record; got {:?}",
            self.kind,
            apps.iter()
                .filter(|app| app.name.contains(&self.token))
                .map(|app| (
                    &app.name,
                    &app.display_version,
                    &app.registry_id,
                    &app.install_location
                ))
                .collect::<Vec<_>>()
        );
        let app = matches[0].clone();
        let id = app.registry_id.clone().expect("MSI full registry ID");
        let key = id.splitn(3, '|').nth(2).expect("full key").to_string();
        *self.adopted_key.borrow_mut() = key;
        app
    }

    fn key_exists_via_msi(&self, app: &WindowsAppInfo) -> bool {
        let id = app.registry_id.as_deref().unwrap();
        let key = id.splitn(3, '|').nth(2).unwrap();
        Command::new("reg")
            .args(["query", key])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(target_os = "windows")]
impl Run {
    fn command_checked<I, S>(&self, program: PathBuf, args: I, action: &str)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let output = Command::new(program)
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("{action}: failed to start: {error}"));
        assert!(
            output.status.success(),
            "{action} failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(target_os = "windows")]
fn is_exact_hkcu_uninstall_key(key: &str) -> bool {
    let normalized = key.replace('/', "\\").to_ascii_lowercase();
    let prefixes = [
        "hkey_current_user\\software\\microsoft\\windows\\currentversion\\uninstall\\",
        "hkey_current_user\\software\\wow6432node\\microsoft\\windows\\currentversion\\uninstall\\",
    ];
    prefixes.iter().any(|prefix| {
        normalized
            .strip_prefix(prefix)
            .is_some_and(|leaf| !leaf.is_empty() && !leaf.contains('\\'))
    })
}

#[cfg(target_os = "windows")]
fn same_path(left: &str, right: &str) -> bool {
    let normalize = |value: &str| {
        value
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    normalize(left) == normalize(right)
}

#[cfg(target_os = "windows")]
fn msi_log_tail(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return "<log unavailable>".into();
    };
    text.lines()
        .rev()
        .take(30)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(target_os = "windows")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(target_os = "windows")]
fn deterministic_guid(token: &str, kind: &str, namespace: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("maclean-e2e\0{token}\0{kind}\0{namespace}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:08X}-{:04X}-{:04X}-{:04X}-{:012X}",
        u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
        u16::from_be_bytes(bytes[6..8].try_into().unwrap()),
        u16::from_be_bytes(bytes[8..10].try_into().unwrap()),
        u64::from_be_bytes([
            0, 0, bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        ])
    )
}

#[cfg(target_os = "windows")]
fn generate_deferred_scripts(run: &Run, tools: &InstallerTools) {
    let dir = run.base.join("deferred-installers");
    std::fs::create_dir_all(&dir).expect("create deferred fixture directory");
    for backend in ["inno", "nsis"] {
        let source = if backend == "inno" {
            include_str!("fixtures/inno_per_user.iss")
        } else {
            include_str!("fixtures/nsis_per_user.nsi")
        };
        let payload_root = run.base.join(format!("{backend}-payload"));
        std::fs::create_dir_all(&payload_root).expect("create deferred payload directory");
        let payload = payload_root.join("source-installed.txt");
        std::fs::write(&payload, "script only; not installed\n")
            .expect("write deferred source payload");
        let rendered = source
            .replace("__TOKEN__", &run.token)
            .replace("__ROOT__", &payload_root.to_string_lossy())
            .replace("__PAYLOAD__", &payload.to_string_lossy());
        let extension = if backend == "inno" { "iss" } else { "nsi" };
        let path = dir.join(format!("{backend}_script_only.{extension}"));
        std::fs::write(&path, rendered).expect("write deferred installer source");
        let tool = if backend == "inno" {
            &tools.inno
        } else {
            &tools.nsis
        };
        println!(
            "INSTALLER_CAPABILITY backend={backend} compiler={} script={} realInstall=false blockedReason=no-asserted-real-{backend}-lifecycle",
            tool.as_ref().map(|path| path.display().to_string()).unwrap_or_else(|| "not-found".into()),
            path.display()
        );
        let reason = format!(
            "script-only deferred backend; no real {backend} build/install/uninstall attempted in this iteration"
        );
        let mut evidence = MatrixEvidence::blocked(backend, &run.token, &reason, tools);
        evidence.script_path = Some(path.display().to_string());
        evidence.print_and_write(run);
    }
    let readme = dir.join("NOT_EXECUTED.txt");
    std::fs::write(readme, "Script-only deferred fixtures. No installer was built or run for Inno/NSIS. No installed/enumerated/uninstalled/siblingPreserved success is claimed.\n")
        .expect("write deferred evidence marker");
    run.preserve_base.set(true);
}

#[test]
fn installer_evidence_json_contract_has_required_fields() {
    let mut evidence = MatrixEvidence::new("schema-only", "nonce");
    evidence.sha256.insert("fixture".into(), "a".repeat(64));
    let value: serde_json::Value =
        serde_json::from_str(&evidence.to_json()).expect("valid evidence JSON");
    assert_eq!(value["format"], MATRIX_FORMAT);
    assert_eq!(value["sha256"]["fixture"], "a".repeat(64));
    for field in [
        "format",
        "sha256",
        "installed",
        "enumerated",
        "uninstalled",
        "siblingPreserved",
        "blockedReason",
    ] {
        assert!(value.get(field).is_some(), "missing {field}");
    }
    for field in ["installed", "enumerated", "uninstalled", "siblingPreserved"] {
        assert!(value[field].is_array(), "{field} must be an array");
    }
    assert!(value["blockedReason"].is_null());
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
