//! Test-only exe installer/uninstaller. No production code is linked here.
//! Every registry mutation is confined to the unique MacLeanE2E nonce subtree
//! under HKCU Uninstall; every filesystem path is checked against the same
//! nonce directory under the current user's TEMP.

use std::path::{Path, PathBuf};
use std::process::Command;

const UNINSTALL_ROOT: &str = r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\";

fn main() {
    if let Err(error) = run() {
        eprintln!("maclean-e2e-helper: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = Args::parse()?;
    match args.command.as_str() {
        "install" => install(&args),
        "uninstall" => uninstall(&args),
        other => Err(format!("unknown command: {other}")),
    }
}

fn install(args: &Args) -> Result<(), String> {
    let token = args.required("token")?;
    let key = args.required("key")?;
    let root = PathBuf::from(args.required("root")?);
    let name = args.required("name")?;
    let version = args.required("version")?;
    let publisher = args.required("publisher")?;
    validate_token(token)?;
    validate_uninstall_key(token, key)?;
    validate_root(token, &root)?;

    std::fs::create_dir_all(&root).map_err(io)?;
    let uninstaller = root.join("maclean_e2e_uninstall.exe");
    std::fs::copy(std::env::current_exe().map_err(io)?, &uninstaller).map_err(io)?;
    std::fs::write(root.join("installed.txt"), format!("version={version}\n")).map_err(io)?;

    let command = format!(
        "\"{}\" uninstall --token {token} --key \"{key}\" --root \"{}\" --silent",
        uninstaller.display(),
        root.display()
    );
    reg(key, "DisplayName", name)?;
    reg(key, "DisplayVersion", version)?;
    reg(key, "Publisher", publisher)?;
    reg(key, "InstallLocation", &root.to_string_lossy())?;
    reg(key, "UninstallString", &command)?;
    reg(key, "QuietUninstallString", &command)?;
    reg_dword(key, "NoModify", 1)?;
    reg_dword(key, "NoRepair", 1)?;
    reg_dword(key, "SystemComponent", 0)?;
    Ok(())
}

fn uninstall(args: &Args) -> Result<(), String> {
    let token = args.required("token")?;
    let key = args.required("key")?;
    let root = PathBuf::from(args.required("root")?);
    validate_token(token)?;
    validate_uninstall_key(token, key)?;
    validate_root(token, &root)?;

    // Never trust the command line alone: the exact key must still be one of
    // this test's installed products and point at this exact version root.
    let output = Command::new("reg")
        .args(["query", key, "/v", "InstallLocation"])
        .output()
        .map_err(io)?;
    if !output.status.success() {
        return Err("refusing to uninstall: exact test key is absent".into());
    }
    let location = String::from_utf8_lossy(&output.stdout).replace('/', "\\");
    let expected = root.to_string_lossy().replace('/', "\\");
    let expected = expected.trim_end_matches('\\').to_ascii_lowercase();
    let exact_location = location.lines().map(str::trim).any(|line| {
        let Some((name, value)) = line.split_once("REG_SZ") else {
            return false;
        };
        if !name.trim().eq_ignore_ascii_case("InstallLocation") {
            return false;
        }
        value.trim().trim_end_matches('\\').to_ascii_lowercase() == expected
    });
    if !exact_location {
        return Err(
            "refusing to uninstall: InstallLocation does not exactly match fixture root".into(),
        );
    }

    if args.has_flag("leave-key") {
        std::fs::write(
            root.join("leave-key-ran.txt"),
            "uninstall returned 0 but kept registry\n",
        )
        .map_err(io)?;
        return Ok(());
    }

    let status = Command::new("reg")
        .args(["delete", key, "/f"])
        .status()
        .map_err(io)?;
    if !status.success() {
        return Err(format!("reg delete failed: {status}"));
    }
    let _ = std::fs::remove_file(root.join("installed.txt"));
    std::fs::write(root.join("uninstalled.txt"), "registry key removed\n").map_err(io)?;
    Ok(())
}

fn reg(key: &str, name: &str, value: &str) -> Result<(), String> {
    let status = Command::new("reg")
        .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])
        .status()
        .map_err(io)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("reg add {name} failed: {status}"))
    }
}

fn reg_dword(key: &str, name: &str, value: u32) -> Result<(), String> {
    let status = Command::new("reg")
        .args([
            "add",
            key,
            "/v",
            name,
            "/t",
            "REG_DWORD",
            "/d",
            &value.to_string(),
            "/f",
        ])
        .status()
        .map_err(io)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("reg add {name} failed: {status}"))
    }
}

fn validate_token(token: &str) -> Result<(), String> {
    let valid = token.starts_with("MacLeanE2E_")
        && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(())
    } else {
        Err("refusing non-MacLeanE2E nonce token".into())
    }
}

fn validate_uninstall_key(token: &str, key: &str) -> Result<(), String> {
    let rest = key
        .strip_prefix(UNINSTALL_ROOT)
        .ok_or_else(|| "refusing key outside HKCU Uninstall root".to_string())?;
    if !rest.starts_with(&(token.to_string() + "_"))
        || !rest[token.len()..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("refusing key outside this exact nonce product".into());
    }
    Ok(())
}

fn validate_root(token: &str, root: &Path) -> Result<(), String> {
    let temp = std::env::temp_dir();
    let raw = root.to_string_lossy().replace('/', "\\");
    let temp_raw = temp.to_string_lossy().replace('/', "\\");
    let lower = raw.to_ascii_lowercase();
    if root
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("refusing non-normalized fixture root".into());
    }
    if !lower.starts_with(&(temp_raw.trim_end_matches('\\').to_ascii_lowercase() + "\\")) {
        return Err("refusing install root outside current user's TEMP".into());
    }
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid fixture root".to_string())?;
    if !name.starts_with(token) {
        return Err("refusing install root without unique nonce leaf".into());
    }
    Ok(())
}

fn io(error: std::io::Error) -> String {
    error.to_string()
}

struct Args {
    command: String,
    pairs: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut raw = std::env::args().skip(1);
        let command = raw.next().ok_or_else(|| "missing command".to_string())?;
        let mut pairs = Vec::new();
        let mut flags = Vec::new();
        while let Some(arg) = raw.next() {
            if arg == "--silent" || arg == "--leave-key" {
                flags.push(arg.trim_start_matches('-').to_string());
            } else if arg.starts_with("--") {
                let value = raw
                    .next()
                    .ok_or_else(|| format!("missing value after {arg}"))?;
                if value.starts_with("--") {
                    return Err(format!("flag {arg} requires a value"));
                }
                pairs.push((arg.trim_start_matches('-').to_string(), value));
            }
        }
        Ok(Self {
            command,
            pairs,
            flags,
        })
    }

    fn required(&self, name: &str) -> Result<&str, String> {
        self.pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .ok_or_else(|| format!("missing {name}"))
    }

    fn has_flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
            || self.pairs.iter().any(|(flag, _)| flag == name)
    }
}

#[allow(dead_code)]
fn _path_must_exist_for_type_check(path: &Path) -> bool {
    path.exists()
}
