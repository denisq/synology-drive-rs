//! This CLI's own logins ("NAS connections"): non-secret settings in a JSON file per connection,
//! the session token in the
//! OS credential store (macOS Keychain via `security`, Linux Secret Service via `secret-tool`).
//! The token is passed to those tools on stdin, never on the command line. Passwords are never
//! stored anywhere.

#[cfg(not(windows))]
use std::io::Write;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const SERVICE: &str = "synology-drive-rs";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Profile {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub device_uuid: String,
    /// Signature of the NAS certificate accepted at login (pinned afterwards), colon hex.
    pub cert_signature: String,
    /// QuickConnect ID, used to find the NAS when `host` does not answer (away from home).
    #[serde(default)]
    pub quickconnect: Option<String>,
}

pub fn config_dir() -> PathBuf {
    crate::platform::config_base().join(SERVICE)
}

/// The connection used when none is named (`profile.json`, the only one before named connections).
pub const DEFAULT: &str = "default";

/// `default` -> `profile.json`; any other name -> `nas/<name>.json`.
fn profile_path_of(name: &str) -> PathBuf {
    if name.is_empty() || name == DEFAULT {
        config_dir().join("profile.json")
    } else {
        config_dir().join("nas").join(format!("{name}.json"))
    }
}

/// A connection name: letters, digits, `-` and `_` (it becomes a file name).
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 40 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("bad connection name {name:?}: use letters, digits, '-' or '_'");
    }
    Ok(())
}

/// Names of the saved connections (`default` first when it exists).
pub fn list_names() -> Vec<String> {
    let mut names = Vec::new();
    if profile_path_of(DEFAULT).exists() {
        names.push(DEFAULT.to_owned());
    }
    let mut more: Vec<String> = std::fs::read_dir(config_dir().join("nas"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_owned))
        .collect();
    more.sort();
    names.extend(more);
    names
}

impl Profile {
    /// The default connection.
    pub fn load() -> Result<Option<Self>> {
        Self::load_named(DEFAULT)
    }

    pub fn load_named(name: &str) -> Result<Option<Self>> {
        let p = profile_path_of(name);
        if !p.exists() {
            return Ok(None);
        }
        let s = std::fs::read_to_string(&p)?;
        Ok(Some(
            serde_json::from_str(&s).with_context(|| format!("bad {}", p.display()))?,
        ))
    }

    pub fn save(&self) -> Result<PathBuf> {
        self.save_named(DEFAULT)
    }

    pub fn save_named(&self, name: &str) -> Result<PathBuf> {
        check_name(name)?;
        let p = profile_path_of(name);
        std::fs::create_dir_all(p.parent().context("no parent")?)?;
        std::fs::write(&p, serde_json::to_string_pretty(self)?)?;
        Ok(p)
    }

    pub fn account(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

pub fn delete_profile() -> Result<()> {
    delete_named(DEFAULT)
}

pub fn delete_named(name: &str) -> Result<()> {
    let p = profile_path_of(name);
    if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

pub fn store_token(account: &str, token: &str) -> Result<()> {
    if token.chars().any(|c| !c.is_ascii_alphanumeric()) {
        bail!("unexpected characters in session token");
    }
    #[cfg(windows)]
    return crate::platform::credentials::store(&credential(account), account, token);
    #[cfg(not(windows))]
    if cfg!(target_os = "macos") {
        // `security -i` reads commands from stdin, so the token is not visible in `ps`.
        let cmd = format!("add-generic-password -U -s {SERVICE} -a \"{account}\" -w {token}\n");
        run_with_stdin("security", &["-i"], &cmd)
    } else if cfg!(target_os = "linux") {
        run_with_stdin(
            "secret-tool",
            &[
                "store",
                "--label",
                "Synology Drive CLI session",
                "service",
                SERVICE,
                "account",
                account,
            ],
            token,
        )
    } else {
        bail!("no credential store support on this OS yet")
    }
}

/// Name of an account's entry in Windows Credential Manager.
#[cfg(windows)]
fn credential(account: &str) -> String {
    format!("{SERVICE}:{account}")
}

#[cfg(windows)]
pub fn load_token(account: &str) -> Result<Option<String>> {
    crate::platform::credentials::load(&credential(account))
}

#[cfg(windows)]
pub fn delete_token(account: &str) -> Result<()> {
    crate::platform::credentials::delete(&credential(account));
    Ok(())
}

#[cfg(not(windows))]
pub fn load_token(account: &str) -> Result<Option<String>> {
    let out = if cfg!(target_os = "macos") {
        Command::new("security")
            .args(["find-generic-password", "-s", SERVICE, "-a", account, "-w"])
            .output()?
    } else if cfg!(target_os = "linux") {
        Command::new("secret-tool")
            .args(["lookup", "service", SERVICE, "account", account])
            .output()?
    } else {
        return Ok(None);
    };
    if !out.status.success() {
        return Ok(None);
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok((!t.is_empty()).then_some(t))
}

#[cfg(not(windows))]
pub fn delete_token(account: &str) -> Result<()> {
    let _ = if cfg!(target_os = "macos") {
        Command::new("security")
            .args(["delete-generic-password", "-s", SERVICE, "-a", account])
            .output()
    } else {
        Command::new("secret-tool")
            .args(["clear", "service", SERVICE, "account", account])
            .output()
    };
    Ok(())
}

#[cfg(not(windows))]
fn run_with_stdin(prog: &str, args: &[&str], input: &str) -> Result<()> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {prog}"))?;
    child.stdin.take().context("stdin")?.write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("{prog} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}
