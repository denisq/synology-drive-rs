//! Read-only access to the official Synology Drive Client's local state.
//!
//! Nothing in the official client's folder is ever opened for writing: the SQLite files (with
//! their `-wal`/`-shm` companions) and the logs are first copied to a private temporary folder,
//! and the copies are opened read-only. The copies are deleted when the snapshot is dropped.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    return crate::platform::local_data().join("SynologyDrive");
    #[cfg(not(windows))]
    crate::platform::home().join("Library/Application Support/SynologyDrive")
}

pub struct Snapshot {
    dir: PathBuf,
    src: PathBuf,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Snapshot {
    pub fn take() -> Result<Self> {
        let src = data_dir();
        if !src.join("data/db/sys.sqlite").exists() {
            bail!("official client data not found at {}", src.display());
        }
        let mut rnd = [0u8; 6];
        getrandom::fill(&mut rnd).ok();
        let tag: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("synology-drive-rs-{tag}"));
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { dir, src })
    }

    /// Copy `rel` (and its `-wal`/`-shm` files) and open the copy read-only.
    fn open_db(&self, rel: &str) -> Result<Option<Connection>> {
        let from = self.src.join(rel);
        if !from.exists() {
            return Ok(None);
        }
        let flat = rel.replace('/', "_");
        let to = self.dir.join(&flat);
        for suffix in ["", "-wal", "-shm"] {
            let f = PathBuf::from(format!("{}{suffix}", from.display()));
            if f.exists() {
                fs::copy(&f, format!("{}{suffix}", to.display())).with_context(|| format!("copy {}", f.display()))?;
            }
        }
        let c = Connection::open_with_flags(&to, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("open copy of {rel}"))?;
        Ok(Some(c))
    }

    /// Copy a log file and return its text (lossy UTF-8).
    fn read_log(&self, name: &str) -> Option<String> {
        let from = self.src.join("log").join(name);
        let to = self.dir.join(format!("log_{name}"));
        fs::copy(&from, &to).ok()?;
        fs::read(&to).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn connection(&self) -> Result<OfficialConnection> {
        let db = self.open_db("data/db/sys.sqlite")?.context("sys.sqlite missing")?;
        let c = db
            .query_row(
                "SELECT id, server_name, server_ip, server_port, host_name, username, session, restore_id,
                        ssl_signature, ssl_allow_untrust, use_ssl, linked, status, error, package_version,
                        major, minor, conn_type, protocol_version
                 FROM connection_table ORDER BY id LIMIT 1",
                [],
                |r| {
                    Ok(OfficialConnection {
                        id: r.get(0)?,
                        server_name: r.get(1)?,
                        server_ip: r.get(2)?,
                        server_port: r.get(3)?,
                        host_name: r.get(4)?,
                        username: r.get(5)?,
                        session: r.get(6)?,
                        restore_id: r.get(7)?,
                        ssl_signature: r.get(8)?,
                        ssl_allow_untrust: r.get::<_, i64>(9)? != 0,
                        use_ssl: r.get::<_, i64>(10)? != 0,
                        linked: r.get::<_, i64>(11)? != 0,
                        status: r.get(12)?,
                        error: r.get(13)?,
                        server_build: r.get(14)?,
                        server_major: r.get(15)?,
                        server_minor: r.get(16)?,
                        conn_type: r.get(17)?,
                        protocol_version: r.get(18)?,
                    })
                },
            )
            .optional()?
            .context("the official client has no connection configured")?;
        Ok(c)
    }

    pub fn sessions(&self) -> Result<Vec<OfficialSession>> {
        let db = self.open_db("data/db/sys.sqlite")?.context("sys.sqlite missing")?;
        let mut st = db.prepare(
            "SELECT id, conn_id, share_name, remote_path, view_id, node_id, status, error, sync_folder,
                    is_mac_on_demand_sync_enable, custom_session_name, file_id, is_read_only, sync_direction,
                    conflict_policy, ignore_local_remove
             FROM session_table ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(OfficialSession {
                id: r.get(0)?,
                conn_id: r.get(1)?,
                share_name: r.get(2)?,
                remote_path: r.get(3)?,
                view_id: r.get::<_, i64>(4)? as u64,
                node_id: r.get::<_, i64>(5)? as u64,
                status: r.get(6)?,
                error: r.get(7)?,
                sync_folder: r.get(8)?,
                file_provider: r.get::<_, i64>(9)? != 0,
                name: r.get(10)?,
                file_id: r.get(11)?,
                read_only: r.get::<_, i64>(12)? != 0,
                sync_direction: r.get(13)?,
                conflict_policy: r.get(14)?,
                keep_on_nas: r.get::<_, i64>(15).unwrap_or(0) != 0,
                local: LocalCursor::default(),
            })
        })?;
        let mut out: Vec<OfficialSession> = rows.collect::<std::result::Result<_, _>>()?;
        for s in &mut out {
            s.local = self.local_cursor(s.id)?;
        }
        Ok(out)
    }

    /// The task's skip rules (read straight from its small text file; nothing is written).
    pub fn filter(&self, session_id: i64) -> OfficialFilter {
        let p = self
            .src
            .join(format!("data/session/{session_id}/conf/blacklist.filter"));
        fs::read_to_string(p)
            .map(|t| OfficialFilter::parse(&t))
            .unwrap_or_default()
    }

    fn local_cursor(&self, session_id: i64) -> Result<LocalCursor> {
        let mut lc = LocalCursor::default();
        let base = format!("data/session/{session_id}/db");
        if let Some(db) = self.open_db(&format!("{base}/event-db.sqlite"))? {
            lc.daemon_sync_id = config_u64(&db, "config_table", "sync_id");
            lc.daemon_pending_events = db
                .query_row("SELECT count(*) FROM event_table", [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|n| n as u64);
        }
        if let Some(db) = self.open_db(&format!("{base}/file.db"))? {
            lc.file_provider_sync_id = config_u64(&db, "config", "sync_id");
            lc.file_provider_items = db
                .query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|n| n as u64);
            lc.file_provider_pending_contents = db
                .query_row("SELECT count(*) FROM contents", [], |r| r.get::<_, i64>(0))
                .ok()
                .map(|n| n as u64);
        }
        Ok(lc)
    }

    /// Facts from the logs that explain what the tray icon shows.
    pub fn log_facts(&self) -> LogFacts {
        let mut f = LogFacts::default();
        if let Some(ui) = self.read_log("ui.log") {
            for line in ui.lines() {
                if line.contains("Failed to get file provider's syncing info") {
                    f.ui_fp_info_failures += 1;
                    f.ui_fp_info_last_failure = timestamp(line);
                    f.ui_fp_info_first_failure
                        .get_or_insert_with(|| timestamp(line).unwrap_or_default());
                }
                if line.contains("Unlinked connection") {
                    f.unlink_events.push(redact_line(line));
                }
            }
        }
        if let Some(d) = self.read_log("daemon.log") {
            for line in d.lines() {
                if line.contains("Syncer event pool is now empty") {
                    f.daemon_last_idle = timestamp(line);
                }
                if let Some(i) = line.find("sync_id to ") {
                    f.daemon_last_cursor_update = timestamp(line);
                    f.daemon_last_cursor = line[i + 11..]
                        .trim_end_matches(|c: char| !c.is_ascii_digit())
                        .parse()
                        .ok();
                }
                if line.contains("[ERROR]") {
                    f.daemon_last_error = Some(redact_line(line));
                }
            }
        }
        if let Some(fp) = self.read_log("file-provider-lib.log") {
            for line in fp.lines().filter(|l| l.contains("bio error")) {
                f.file_provider_channel_errors += 1;
                f.file_provider_last_channel_error = timestamp(line);
            }
        }
        f
    }
}

fn config_u64(db: &Connection, table: &str, key: &str) -> Option<u64> {
    db.query_row(&format!("SELECT value FROM {table} WHERE key = ?1"), [key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
    .and_then(|v| v.trim().parse().ok())
}

fn timestamp(line: &str) -> Option<String> {
    line.get(..19)
        .filter(|t| t.as_bytes().get(10) == Some(&b'T'))
        .map(str::to_owned)
}

/// Logs contain session tokens, DS ids and certificate signatures: mask long hex runs.
pub fn redact_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().filter(char::is_ascii_hexdigit).count() >= 24 {
            out.push_str("<redacted>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for ch in line.chars() {
        if ch.is_ascii_hexdigit() || (ch == ':' && !run.is_empty()) {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
            out.push(ch);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[derive(Debug)]
pub struct OfficialConnection {
    pub id: i64,
    pub server_name: String,
    pub server_ip: String,
    pub server_port: u16,
    pub host_name: String,
    pub username: String,
    pub session: String,
    pub restore_id: String,
    pub ssl_signature: String,
    pub ssl_allow_untrust: bool,
    pub use_ssl: bool,
    pub linked: bool,
    pub status: i64,
    pub error: i64,
    pub server_build: i64,
    pub server_major: i64,
    pub server_minor: i64,
    pub conn_type: i64,
    pub protocol_version: i64,
}

#[derive(Debug, Serialize)]
pub struct OfficialSession {
    pub id: i64,
    pub conn_id: i64,
    pub share_name: String,
    pub remote_path: String,
    pub view_id: u64,
    pub node_id: u64,
    pub status: i64,
    pub error: i64,
    pub sync_folder: String,
    pub file_provider: bool,
    pub name: String,
    pub file_id: String,
    pub read_only: bool,
    pub sync_direction: i64,
    pub conflict_policy: String,
    /// "Don't remove files on the NAS when they are deleted on this computer".
    pub keep_on_nas: bool,
    pub local: LocalCursor,
}

impl OfficialSession {
    /// The task's NAS folder as a protocol path (`/mydrive/...`, `/team-folders/<name>/...`).
    pub fn remote(&self) -> String {
        if self.share_name.eq_ignore_ascii_case("home") {
            format!("/mydrive{}", self.remote_path)
        } else {
            format!("/team-folders/{}{}", self.share_name, self.remote_path)
        }
    }
}

/// What a task leaves alone (`data/session/N/conf/blacklist.filter`).
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct OfficialFilter {
    /// Folders from the task root, e.g. `/Backup`.
    pub folders: Vec<String>,
    /// File extensions without the dot.
    pub extensions: Vec<String>,
    /// File or folder names at any depth.
    pub names: Vec<String>,
    /// The size limit as written in the file (0 = none; the unit is not documented).
    pub max_size: u64,
}

impl OfficialFilter {
    /// Parse the INI-like filter file: `key = "a", "b"` or `key = 0`.
    pub fn parse(text: &str) -> Self {
        let mut f = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let items: Vec<String> = value
                .split(',')
                .map(|v| v.trim().trim_matches('"').to_owned())
                .filter(|v| !v.is_empty())
                .collect();
            match key.trim() {
                "black_dir_prefix" => f.folders.extend(items),
                "black_ext" => f.extensions.extend(items),
                "black_name" | "black_dir_name" | "black_file_name" => f.names.extend(items),
                "max_size" => f.max_size = items.first().and_then(|v| v.parse().ok()).unwrap_or(0),
                _ => {}
            }
        }
        f
    }

    /// The same rules as `sdrive` --exclude values.
    pub fn excludes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.folders.clone();
        out.extend(
            self.extensions
                .iter()
                .map(|e| format!("*.{}", e.trim_start_matches('.'))),
        );
        out.extend(self.names.iter().cloned());
        out
    }
}

#[derive(Debug, Default, Serialize)]
pub struct LocalCursor {
    /// Cursor of the sync daemon (`session/N/db/event-db.sqlite`, `config_table.sync_id`).
    pub daemon_sync_id: Option<u64>,
    pub daemon_pending_events: Option<u64>,
    /// Cursor of the File Provider database (`session/N/db/file.db`, `config.sync_id`).
    pub file_provider_sync_id: Option<u64>,
    pub file_provider_items: Option<u64>,
    pub file_provider_pending_contents: Option<u64>,
}

/// macOS only: count the kernel's NECP drops (Local Network privacy) of the official File
/// Provider extension's connections in the last `minutes`, via `log show` (read-only).
pub fn file_provider_network_blocks(minutes: u32) -> Option<NetworkBlocks> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = std::process::Command::new("/usr/bin/log")
        .args([
            "show",
            "--last",
            &format!("{minutes}m"),
            "--style",
            "compact",
            "--predicate",
            "process == \"kernel\" AND eventMessage CONTAINS \"SynologyDriveFil\" AND eventMessage CONTAINS \"reason: NECP\"",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // The kernel message spans two lines: "<date> … tcp drop outgoing …" then "… reason: NECP".
    let (mut count, mut last, mut current) = (0u64, None, None::<String>);
    for line in text.lines() {
        if line.as_bytes().get(4) == Some(&b'-') && line.as_bytes().get(10) == Some(&b' ') {
            current = line.get(..19).map(str::to_owned);
        }
        if line.contains("reason: NECP") {
            count += 1;
            last.clone_from(&current);
        }
    }
    // Second symptom (seen from 4 Dec 2026): the extension gives up before any packet is sent,
    // so the kernel logs nothing; the extension itself logs "Failed to open channel".
    let (mut channel_failures, mut channel_last) = (0u64, None);
    if let Ok(out) = std::process::Command::new("/usr/bin/log")
        .args([
            "show",
            "--last",
            &format!("{minutes}m"),
            "--style",
            "compact",
            "--predicate",
            "process == \"SynologyDriveFileProvider\" AND eventMessage CONTAINS \"Failed to open channel\"",
        ])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains("Failed to open channel"))
        {
            channel_failures += 1;
            channel_last = line.get(..19).map(str::to_owned);
        }
    }
    Some(NetworkBlocks {
        minutes,
        dropped_connections: count,
        last,
        channel_failures,
        channel_last,
    })
}

#[derive(Debug, Default, Serialize)]
pub struct NetworkBlocks {
    pub minutes: u32,
    /// Kernel NECP drops (Local Network permission denied at packet level).
    pub dropped_connections: u64,
    pub last: Option<String>,
    /// The extension's own "Failed to open channel" errors (it cannot reach the NAS at all).
    pub channel_failures: u64,
    pub channel_last: Option<String>,
}

impl NetworkBlocks {
    pub fn any(&self) -> bool {
        self.dropped_connections > 0 || self.channel_failures > 0
    }
}

#[derive(Debug, Default, Serialize)]
pub struct LogFacts {
    pub ui_fp_info_failures: u64,
    pub ui_fp_info_first_failure: Option<String>,
    pub ui_fp_info_last_failure: Option<String>,
    pub daemon_last_idle: Option<String>,
    pub daemon_last_cursor: Option<u64>,
    pub daemon_last_cursor_update: Option<String>,
    pub daemon_last_error: Option<String>,
    pub file_provider_channel_errors: u64,
    pub file_provider_last_channel_error: Option<String>,
    pub unlink_events: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_signatures() {
        let l = "session:0123456789abcdef0123456789abcdef, ssl_signature:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99, port:6690";
        let r = redact_line(l);
        assert!(!r.contains("0123456789abcdef"), "{r}");
        assert!(!r.contains("aa:bb:cc"), "{r}");
        assert!(r.contains("port:6690"));
    }

    #[test]
    fn timestamps() {
        assert_eq!(
            timestamp("2026-12-01T23:37:49 (27319:13600) [INFO] x").as_deref(),
            Some("2026-12-01T23:37:49")
        );
        assert_eq!(timestamp("garbage"), None);
    }

    #[test]
    fn filter_file() {
        let f = OfficialFilter::parse(
            "[Version]\nmajor = 1\n\n[Common]\nblack_dir_prefix = \"/Old stuff\", \"/Backup\"\nmax_length = 0\n\n[File]\nblack_ext = \"tmp\"\nmax_size = 0\n",
        );
        assert_eq!(f.folders, ["/Old stuff", "/Backup"]);
        assert_eq!(f.excludes(), ["/Old stuff", "/Backup", "*.tmp"]);
        assert_eq!(f.max_size, 0);
    }
}
