//! This CLI's own login profile: non-secret settings in a JSON file, the session token in the
//! OS credential store (macOS Keychain via `security`, Linux Secret Service via `secret-tool`).
//! The token is passed to those tools on stdin, never on the command line. Passwords are never
//! stored anywhere.

use std::io::Write;
use std::path::PathBuf;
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
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(x).join(SERVICE);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".config").join(SERVICE)
}

fn profile_path() -> PathBuf {
    config_dir().join("profile.json")
}

impl Profile {
    pub fn load() -> Result<Option<Self>> {
        let p = profile_path();
        if !p.exists() {
            return Ok(None);
        }
        let s = std::fs::read_to_string(&p)?;
        Ok(Some(
            serde_json::from_str(&s).with_context(|| format!("bad {}", p.display()))?,
        ))
    }

    pub fn save(&self) -> Result<PathBuf> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        let p = profile_path();
        std::fs::write(&p, serde_json::to_string_pretty(self)?)?;
        Ok(p)
    }

    pub fn account(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

pub fn delete_profile() -> Result<()> {
    let p = profile_path();
    if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

pub fn store_token(account: &str, token: &str) -> Result<()> {
    if token.chars().any(|c| !c.is_ascii_alphanumeric()) {
        bail!("unexpected characters in session token");
    }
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
