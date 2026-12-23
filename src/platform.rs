//! The few things that differ per operating system: where files go, opening things in the file
//! manager, file ids, the time zone and (Windows) the credential store.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The user's home folder (`$HOME`; `%USERPROFILE%` on Windows).
pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

#[cfg(windows)]
fn env_dir(var: &str, below_home: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| home().join(below_home), PathBuf::from)
}

/// Settings: `$XDG_CONFIG_HOME/<name>`, `~/.config/<name>`, or `%APPDATA%\<name>` on Windows.
pub fn config_base() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(x);
    }
    #[cfg(windows)]
    return env_dir("APPDATA", "AppData/Roaming");
    #[cfg(not(windows))]
    home().join(".config")
}

/// Per-machine application data (`%LOCALAPPDATA%`).
#[cfg(windows)]
pub fn local_data() -> PathBuf {
    env_dir("LOCALAPPDATA", "AppData/Local")
}

/// Do not flash a console window when the windowed app runs a command-line program.
pub fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    cmd
}

/// Open a file or folder with its usual app.
pub fn open_path(p: &Path) {
    let p = native(p);
    let prog = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if cfg!(windows) {
        "explorer.exe"
    } else {
        "xdg-open"
    };
    let _ = Command::new(prog).arg(p).spawn();
}

/// Open a web address in the default browser.
pub fn open_url(url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    let _ = if cfg!(windows) {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
    } else {
        Command::new(if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        })
        .arg(url)
        .spawn()
    };
}

/// Show a file selected in Finder or Explorer (elsewhere: open its folder).
pub fn reveal(p: &Path) {
    let p = native(p);
    #[cfg(target_os = "macos")]
    let _ = Command::new("/usr/bin/open").arg("-R").arg(p).spawn();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer has its own argument syntax: the quotes go around the path only.
        let _ = Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", p.display()))
            .spawn();
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = Command::new("xdg-open").arg(p.parent().unwrap_or(&p)).spawn();
}

/// A path as the system writes it: only backslashes on Windows, and no `\\?\` prefix.
pub fn native(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = match s.strip_prefix(r"\\?\UNC\") {
            Some(rest) => format!(r"\\{rest}"),
            None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned(),
        };
        PathBuf::from(s)
    }
    #[cfg(not(windows))]
    p.to_path_buf()
}

/// A number that stays with a file or folder when it is renamed (inode, NTFS file id); 0 when
/// unknown, which only means that a local rename is synced as delete + new.
pub fn file_id(path: &Path, meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        let _ = path;
        std::os::unix::fs::MetadataExt::ino(meta)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem as fs;
        let _ = meta;
        // No access rights asked: works on files other programs hold open. Backup semantics are
        // needed for folders; never follow a link.
        let Ok(f) = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(fs::FILE_FLAG_BACKUP_SEMANTICS | fs::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        else {
            return 0;
        };
        // SAFETY: a valid handle and a zeroed plain-data struct of the right type.
        unsafe {
            let mut i: fs::BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if fs::GetFileInformationByHandle(f.as_raw_handle(), &mut i) == 0 {
                return 0;
            }
            (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow)
        }
    }
}

/// Seconds east of UTC, now.
pub fn utc_offset() -> i64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        // SAFETY: fills a zeroed plain-data struct.
        unsafe {
            let mut z: TIME_ZONE_INFORMATION = std::mem::zeroed();
            let extra = match GetTimeZoneInformation(&mut z) {
                1 => z.StandardBias,
                2 => z.DaylightBias,
                _ => 0,
            };
            -i64::from(z.Bias + extra) * 60
        }
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("date").arg("+%z").output().ok();
        parse_offset(
            &out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default(),
        )
    }
}

/// `+0130` -> 5400.
#[cfg(not(windows))]
fn parse_offset(s: &str) -> i64 {
    let (sign, digits) = match s.as_bytes().first() {
        Some(b'-') => (-1, &s[1..]),
        Some(b'+') => (1, &s[1..]),
        _ => return 0,
    };
    let (h, m) = (
        digits.get(..2).and_then(|x| x.parse::<i64>().ok()),
        digits.get(2..4).and_then(|x| x.parse::<i64>().ok()),
    );
    match (h, m) {
        (Some(h), Some(m)) => sign * (h * 3600 + m * 60),
        _ => 0,
    }
}

/// This computer's name, as the system gives it.
pub fn host_name() -> String {
    if cfg!(windows) {
        return std::env::var("COMPUTERNAME").unwrap_or_default();
    }
    Command::new("hostname")
        .arg("-s")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// Why Windows cannot store a file or folder of this name, if so. Such names are legal on the
/// NAS; writing them anyway would fail, land somewhere else (`a:b` is a stream of `a`, `\` is a
/// folder separator) or silently get another name (trailing dots and spaces are dropped).
pub fn bad_windows_name(name: &str) -> Option<&'static str> {
    if name.chars().any(|c| c < ' ' || "<>:\"/\\|?*".contains(c)) {
        return Some("a character Windows does not allow in names");
    }
    if name.ends_with(['.', ' ']) {
        return Some("a dot or space at the end, which Windows drops");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    let numbered = |p: &str| {
        stem.strip_prefix(p)
            .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
    };
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT")
    {
        return Some("a name Windows reserves for devices");
    }
    None
}

/// Windows Credential Manager: generic credentials named `<service>:<account>`.
#[cfg(windows)]
pub mod credentials {
    use anyhow::{Result, bail};
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub fn store(target: &str, user: &str, secret: &str) -> Result<()> {
        let (mut t, mut u, mut blob) = (wide(target), wide(user), secret.as_bytes().to_vec());
        // SAFETY: every pointer refers to a buffer that outlives the call.
        unsafe {
            let mut c: CREDENTIALW = std::mem::zeroed();
            c.Type = CRED_TYPE_GENERIC;
            c.TargetName = t.as_mut_ptr();
            c.UserName = u.as_mut_ptr();
            c.CredentialBlob = blob.as_mut_ptr();
            c.CredentialBlobSize = u32::try_from(blob.len())?;
            c.Persist = CRED_PERSIST_LOCAL_MACHINE;
            if CredWriteW(&c, 0) == 0 {
                bail!(
                    "Credential Manager refused to store the session (error {})",
                    GetLastError()
                );
            }
        }
        Ok(())
    }

    pub fn load(target: &str) -> Result<Option<String>> {
        let t = wide(target);
        // SAFETY: on success the system hands out one CREDENTIALW, freed after copying the blob.
        unsafe {
            let mut p: *mut CREDENTIALW = std::ptr::null_mut();
            if CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut p) == 0 {
                return match GetLastError() {
                    ERROR_NOT_FOUND => Ok(None),
                    e => bail!("cannot read Credential Manager (error {e})"),
                };
            }
            let c = &*p;
            let bytes = if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(p.cast());
            Ok(String::from_utf8(bytes).ok().filter(|s| !s.is_empty()))
        }
    }

    pub fn delete(target: &str) {
        let t = wide(target);
        // SAFETY: a valid nul-terminated name.
        unsafe {
            CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_windows_cannot_store() {
        for bad in [
            "a:b", "what?", "a\\b", "x*", "tab\t", "end.", "end ", "CON", "con.txt", "nul", "COM1", "lpt9.log",
        ] {
            assert!(bad_windows_name(bad).is_some(), "{bad:?}");
        }
        for ok in [
            "a.b",
            ".hidden",
            "console",
            "com10",
            "COM",
            "null.txt",
            "é ü.txt",
            "a b",
        ] {
            assert!(bad_windows_name(ok).is_none(), "{ok:?}");
        }
    }

    #[test]
    fn file_id_survives_a_rename() {
        let d = std::env::temp_dir().join(format!("sdrive-id-{}", std::process::id()));
        std::fs::create_dir_all(d.join("dir")).unwrap();
        std::fs::write(d.join("a"), "1").unwrap();
        std::fs::write(d.join("other"), "1").unwrap();
        let id = |n: &str| file_id(&d.join(n), &std::fs::symlink_metadata(d.join(n)).unwrap());
        let (a, dir) = (id("a"), id("dir"));
        assert!(a != 0 && dir != 0 && a != dir && a != id("other"));
        std::fs::rename(d.join("a"), d.join("b")).unwrap();
        std::fs::rename(d.join("dir"), d.join("dir2")).unwrap();
        assert_eq!((id("b"), id("dir2")), (a, dir));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn credentials_round_trip() {
        let t = format!("sdrive-test:{}", std::process::id());
        assert_eq!(credentials::load(&t).unwrap(), None);
        credentials::store(&t, "me", "abc123").unwrap();
        assert_eq!(credentials::load(&t).unwrap().as_deref(), Some("abc123"));
        credentials::delete(&t);
        assert_eq!(credentials::load(&t).unwrap(), None);
    }
}
