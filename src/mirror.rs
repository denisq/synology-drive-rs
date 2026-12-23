//! One-way mirror: Drive server → a local **test** folder (phase 2).
//!
//! Nothing is ever written to the NAS. Locally, the mirror only touches its own destination
//! folder, which carries a state database at `<dest>/.sdrive/state.sqlite`. Files that disappear on
//! the server, or that would be overwritten while modified locally, are moved to
//! `<dest>/.trash/<run>/…` instead of being deleted.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use md4::{Digest, Md4};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::client::{Client, Event, Node, RESUME_MIN};

pub const STATE_DIR: &str = ".sdrive";
pub const TRASH_DIR: &str = ".trash";
const STATE_VERSION: &str = "1";

// ---------------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------------

/// The server's event/node paths are relative to the view root (`/mydrive` or
/// `/team-folders/<name>`). Returns that view-relative form of a Drive path, without trailing `/`
/// (`""` for the view root).
pub fn view_relative(drive_path: &str) -> String {
    let rest = if let Some(r) = drive_path.strip_prefix("/team-folders/") {
        r.split_once('/').map_or("", |(_, tail)| tail)
    } else {
        drive_path
            .strip_prefix("/mydrive")
            .unwrap_or(drive_path)
            .trim_start_matches('/')
    };
    let rest = rest.trim_matches('/');
    if rest.is_empty() {
        String::new()
    } else {
        format!("/{rest}")
    }
}

/// Path of `event_path` relative to the mirrored base (`None` when outside it, `Some("")` for the
/// base itself). Both are view-relative.
pub fn rel_under(base: &str, event_path: &str) -> Option<String> {
    if event_path == base {
        return Some(String::new());
    }
    let prefix = format!("{base}/");
    event_path.strip_prefix(&prefix).map(str::to_owned)
}

/// Reject relative paths that could escape the destination (`..`, absolute, empty parts) and the
/// mirror's own reserved names at the top level.
pub fn safe_rel(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() {
        bail!("bad relative path {rel:?}");
    }
    // Path::components() silently drops "." and empty parts, so check the raw segments too.
    if rel.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("unsafe path component in {rel:?}");
    }
    if cfg!(windows)
        && let Some(why) = rel.split('/').find_map(crate::platform::bad_windows_name)
    {
        bail!("{rel:?} has {why}");
    }
    let first = rel.split('/').next().unwrap_or("");
    if first == STATE_DIR || first == TRASH_DIR {
        bail!("{rel:?} collides with the mirror's reserved folder {first}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Destination safety
// ---------------------------------------------------------------------------------------------

pub struct DestPolicy {
    pub home: PathBuf,
    /// Required parent of every destination unless `allow_any` (default `~/SynologyDriveTest`).
    pub test_root: PathBuf,
    pub allow_any: bool,
    /// Accept a non-empty folder that sdrive did not create (two-way sync of existing files).
    pub allow_nonempty: bool,
    /// Folders that must never be touched: the official client's sync folders and their links.
    pub forbidden: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DestKind {
    /// Does not exist or is an empty folder: will be initialised.
    New,
    /// Already one of our mirrors for this remote.
    Ours,
}

fn normalize(p: &Path) -> PathBuf {
    // Canonicalize the longest existing ancestor so symlinks (e.g. /tmp, ~/SynologyDrive) resolve.
    let mut existing = p.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(n), Some(parent)) => {
                tail.push(n.to_owned());
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut out = fs::canonicalize(&existing).unwrap_or(existing);
    for n in tail.into_iter().rev() {
        out.push(n);
    }
    out
}

pub fn check_destination(dest: &Path, remote_root: &str, policy: &DestPolicy) -> Result<DestKind> {
    if !dest.is_absolute() {
        bail!("destination must be an absolute path");
    }
    let d = normalize(dest);
    let home = normalize(&policy.home);
    if d == home || d.parent().is_none() || home.starts_with(&d) {
        bail!("refusing to use {} (home folder or one of its parents)", d.display());
    }
    if d.starts_with(home.join("Library")) {
        bail!("refusing to write under ~/Library (that includes the official CloudStorage folder)");
    }
    #[cfg(windows)]
    for p in [
        Some(home.join("AppData")),
        std::env::var_os("SystemRoot").map(PathBuf::from),
        std::env::var_os("ProgramFiles").map(PathBuf::from),
        std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        std::env::var_os("ProgramData").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        if d.starts_with(normalize(&p)) {
            bail!("refusing to write under {}", crate::platform::native(&p).display());
        }
    }
    for f in &policy.forbidden {
        let f = normalize(f);
        if d.starts_with(&f) || f.starts_with(&d) {
            bail!(
                "{} overlaps the official client's sync folder {}",
                d.display(),
                f.display()
            );
        }
    }
    let test_root = normalize(&policy.test_root);
    if !policy.allow_any && (!d.starts_with(&test_root) || d == test_root) {
        bail!(
            "destination must be a sub-folder of {} (use --allow-any-dest to override)",
            test_root.display()
        );
    }
    if !d.exists() {
        return Ok(DestKind::New);
    }
    if !d.is_dir() {
        bail!("{} exists and is not a folder", d.display());
    }
    let state = d.join(STATE_DIR).join("state.sqlite");
    if state.exists() {
        let db = StateDb::open(&d)?;
        let theirs = db.meta("remote_root")?.unwrap_or_default();
        if theirs != remote_root {
            bail!("{} mirrors {theirs:?}, not {remote_root:?}", d.display());
        }
        return Ok(DestKind::Ours);
    }
    let foreign = fs::read_dir(&d)?
        .filter_map(Result::ok)
        .any(|e| e.file_name() != ".DS_Store");
    if foreign && !policy.allow_nonempty {
        bail!(
            "{} is not empty and is not an sdrive mirror; refusing to write into it",
            d.display()
        );
    }
    Ok(DestKind::New)
}

// ---------------------------------------------------------------------------------------------
// State database
// ---------------------------------------------------------------------------------------------

/// What we last wrote for one path, and what the server said about it at that time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StateRow {
    pub rel: String,
    pub file_id: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub hash: String,
    pub sync_id: u64,
    /// Local size and mtime right after we wrote the file (to detect local edits).
    pub local_size: u64,
    pub local_mtime: u64,
    /// Server `max_id` when last seen (folders: newest change inside; needed to delete them).
    pub max_id: u64,
    /// Local inode right after we wrote or saw the item (detects local renames).
    pub local_inode: u64,
}

pub struct StateDb {
    db: Connection,
}

impl StateDb {
    pub fn open(dest: &Path) -> Result<Self> {
        let dir = dest.join(STATE_DIR);
        fs::create_dir_all(&dir)?;
        let db = Connection::open(dir.join("state.sqlite"))?;
        Self::init(db)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS files (
                 rel TEXT PRIMARY KEY, file_id TEXT NOT NULL, is_dir INTEGER NOT NULL,
                 size INTEGER NOT NULL, mtime INTEGER NOT NULL, hash TEXT NOT NULL,
                 sync_id INTEGER NOT NULL, local_size INTEGER NOT NULL, local_mtime INTEGER NOT NULL,
                 max_id INTEGER NOT NULL DEFAULT 0, local_inode INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS files_file_id ON files(file_id);
             CREATE TABLE IF NOT EXISTS recent (ts INTEGER NOT NULL, line TEXT NOT NULL);",
        )?;
        // Mirrors created by version 1 lack the two phase-3 columns.
        let cols: Vec<String> = db
            .prepare("PRAGMA table_info(files)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<_, _>>()?;
        for (c, ddl) in [
            (
                "max_id",
                "ALTER TABLE files ADD COLUMN max_id INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "local_inode",
                "ALTER TABLE files ADD COLUMN local_inode INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            if !cols.iter().any(|x| x == c) {
                db.execute_batch(ddl)?;
            }
        }
        let s = Self { db };
        if s.meta("version")?.is_none() {
            s.set_meta("version", STATE_VERSION)?;
        }
        Ok(s)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Remember one applied change (`get     a.txt  (…)`) for the app's "recent" list; keeps 200.
    pub fn add_recent(&self, line: &str) {
        let _ = self.db.execute(
            "INSERT INTO recent(ts, line) VALUES (?1, ?2)",
            rusqlite::params![unix_secs(SystemTime::now()) as i64, line],
        );
        let _ = self.db.execute(
            "DELETE FROM recent WHERE rowid NOT IN (SELECT rowid FROM recent ORDER BY ts DESC, rowid DESC LIMIT 200)",
            [],
        );
    }

    /// Fill an empty history once (from the agent log written before history existed).
    pub fn seed_recent(&self, entries: &[(u64, String)]) -> Result<()> {
        if self.meta("recent_seeded")?.is_some() {
            return Ok(());
        }
        // Only what happened before the first recorded change.
        let first: Option<i64> = self.db.query_row("SELECT min(ts) FROM recent", [], |r| r.get(0))?;
        let before = first.map_or(u64::MAX, |t| t as u64);
        {
            // Log times are rounded to the minute: skip lines already recorded around then.
            let known = |ts: u64, line: &str| -> bool {
                self.db
                    .query_row(
                        "SELECT count(*) FROM recent WHERE line = ?1 AND abs(ts - ?2) < 120",
                        rusqlite::params![line, ts as i64],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    > 0
            };
            for (ts, line) in entries.iter().filter(|(ts, l)| *ts <= before && !known(*ts, l)) {
                self.db.execute(
                    "INSERT INTO recent(ts, line) VALUES (?1, ?2)",
                    rusqlite::params![*ts as i64, line],
                )?;
            }
        }
        self.set_meta("recent_seeded", "1")
    }

    /// Newest first: (unix time, line).
    pub fn recent(&self, limit: usize) -> Result<Vec<(u64, String)>> {
        let mut st = self
            .db
            .prepare("SELECT ts, line FROM recent ORDER BY ts DESC, rowid DESC LIMIT ?1")?;
        let rows = st
            .query_map([limit as i64], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db
            .execute("INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)", [key, value])?;
        Ok(())
    }

    pub fn cursor(&self) -> Result<Option<u64>> {
        Ok(self.meta("cursor")?.and_then(|v| v.parse().ok()))
    }

    pub fn set_cursor(&self, c: u64) -> Result<()> {
        self.set_meta("cursor", &c.to_string())
    }

    pub fn upsert(&self, r: &StateRow) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO files(rel, file_id, is_dir, size, mtime, hash, sync_id, local_size, local_mtime,
                                          max_id, local_inode)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                r.rel,
                r.file_id,
                r.is_dir,
                r.size as i64,
                r.mtime as i64,
                r.hash,
                r.sync_id as i64,
                r.local_size as i64,
                r.local_mtime as i64,
                r.max_id as i64,
                r.local_inode as i64
            ],
        )?;
        Ok(())
    }

    /// Remove `rel` and everything below it.
    pub fn remove_tree(&self, rel: &str) -> Result<usize> {
        Ok(self.db.execute(
            "DELETE FROM files WHERE rel = ?1 OR substr(rel, 1, length(?1) + 1) = ?1 || '/'",
            [rel],
        )?)
    }

    /// Rename `from` (and everything below it) to `to`.
    pub fn rename_tree(&self, from: &str, to: &str) -> Result<()> {
        let rows = self.all()?;
        for (rel, mut row) in rows {
            let new = if rel == from {
                to.to_owned()
            } else if let Some(rest) = rel.strip_prefix(&format!("{from}/")) {
                format!("{to}/{rest}")
            } else {
                continue;
            };
            self.db.execute("DELETE FROM files WHERE rel=?1", [&rel])?;
            row.rel = new;
            self.upsert(&row)?;
        }
        Ok(())
    }

    pub fn get(&self, rel: &str) -> Result<Option<StateRow>> {
        Ok(self
            .db
            .query_row("SELECT rel, file_id, is_dir, size, mtime, hash, sync_id, local_size, local_mtime, max_id, local_inode FROM files WHERE rel=?1", [rel], row_from_sql)
            .optional()?)
    }

    pub fn all(&self) -> Result<BTreeMap<String, StateRow>> {
        let mut st = self.db.prepare("SELECT rel, file_id, is_dir, size, mtime, hash, sync_id, local_size, local_mtime, max_id, local_inode FROM files")?;
        let rows = st.query_map([], row_from_sql)?;
        let mut out = BTreeMap::new();
        for r in rows {
            let r = r?;
            out.insert(r.rel.clone(), r);
        }
        Ok(out)
    }
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<StateRow> {
    Ok(StateRow {
        rel: r.get(0)?,
        file_id: r.get(1)?,
        is_dir: r.get(2)?,
        size: r.get::<_, i64>(3)? as u64,
        mtime: r.get::<_, i64>(4)? as u64,
        hash: r.get(5)?,
        sync_id: r.get::<_, i64>(6)? as u64,
        local_size: r.get::<_, i64>(7)? as u64,
        local_mtime: r.get::<_, i64>(8)? as u64,
        max_id: r.get::<_, i64>(9)? as u64,
        local_inode: r.get::<_, i64>(10)? as u64,
    })
}

// ---------------------------------------------------------------------------------------------
// Planner (pure)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteEntry {
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub hash: String,
    pub file_id: String,
    pub sync_id: u64,
    pub max_id: u64,
}

impl RemoteEntry {
    pub fn from_node(rel: String, n: &Node) -> Self {
        Self {
            rel,
            is_dir: n.is_dir(),
            size: n.size,
            mtime: n.mtime,
            hash: n.hash.clone(),
            file_id: n.file_id.clone(),
            sync_id: n.sync_id,
            max_id: n.max_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalInfo {
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Mkdir {
        rel: String,
    },
    Download {
        entry: RemoteEntry,
        reason: &'static str,
    },
    Trash {
        rel: String,
        reason: &'static str,
    },
    /// Our own earlier copy is still correct; only the state row is refreshed.
    Keep {
        entry: RemoteEntry,
    },
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub actions: Vec<Action>,
    pub download_files: usize,
    pub download_bytes: u64,
    pub trash: usize,
    pub mkdir: usize,
    pub unchanged: usize,
}

impl Plan {
    fn push(&mut self, a: Action) {
        match &a {
            Action::Mkdir { .. } => self.mkdir += 1,
            Action::Download { entry, .. } => {
                self.download_files += 1;
                self.download_bytes += entry.size;
            }
            Action::Trash { .. } => self.trash += 1,
            Action::Keep { .. } => self.unchanged += 1,
        }
        self.actions.push(a);
    }

    pub fn is_noop(&self) -> bool {
        self.download_files + self.trash + self.mkdir == 0
    }
}

/// Does the local copy still look exactly like what we wrote?
fn untouched(st: &StateRow, l: &LocalInfo) -> bool {
    !l.is_dir && l.size == st.local_size && l.mtime == st.local_mtime
}

/// Decide what to do for one remote entry. Shared by the full scan and the journal replay.
pub fn plan_entry(plan: &mut Plan, e: &RemoteEntry, st: Option<&StateRow>, local: Option<LocalInfo>) {
    if e.is_dir {
        match local {
            Some(l) if l.is_dir => plan.push(Action::Keep { entry: e.clone() }),
            Some(_) => {
                plan.push(Action::Trash {
                    rel: e.rel.clone(),
                    reason: "a file is in the way of a server folder",
                });
                plan.push(Action::Mkdir { rel: e.rel.clone() });
            }
            None => plan.push(Action::Mkdir { rel: e.rel.clone() }),
        }
        return;
    }
    match (local, st) {
        (None, None) => plan.push(Action::Download {
            entry: e.clone(),
            reason: "new",
        }),
        (None, Some(_)) => plan.push(Action::Download {
            entry: e.clone(),
            reason: "missing locally",
        }),
        (Some(l), _) if l.is_dir => {
            plan.push(Action::Trash {
                rel: e.rel.clone(),
                reason: "a folder is in the way of a server file",
            });
            plan.push(Action::Download {
                entry: e.clone(),
                reason: "new",
            });
        }
        (Some(l), Some(s)) if untouched(s, &l) => {
            if s.hash == e.hash && s.size == e.size && !e.hash.is_empty() {
                plan.push(Action::Keep { entry: e.clone() });
            } else {
                plan.push(Action::Download {
                    entry: e.clone(),
                    reason: "changed on server",
                });
            }
        }
        (Some(_), _) => {
            // Modified locally (or not written by us): keep that copy in the trash, then download.
            plan.push(Action::Trash {
                rel: e.rel.clone(),
                reason: "local copy differs; kept in .trash",
            });
            plan.push(Action::Download {
                entry: e.clone(),
                reason: "replace local copy",
            });
        }
    }
}

/// Full comparison of the remote tree with the state DB and the local folder.
pub fn plan_full(
    remote: &[RemoteEntry],
    state: &BTreeMap<String, StateRow>,
    local: impl Fn(&str) -> Option<LocalInfo>,
) -> Plan {
    let mut plan = Plan::default();
    let mut seen: HashMap<&str, ()> = HashMap::new();
    for e in remote {
        seen.insert(&e.rel, ());
        plan_entry(&mut plan, e, state.get(&e.rel), local(&e.rel));
    }
    // Known before but gone from the server: move to trash (parents first; children follow them).
    let mut gone: Vec<&String> = state.keys().filter(|k| !seen.contains_key(k.as_str())).collect();
    gone.sort();
    let mut trashed: Vec<String> = Vec::new();
    for rel in gone {
        if trashed.iter().any(|t| rel.starts_with(&format!("{t}/"))) {
            continue;
        }
        if local(rel).is_some() {
            plan.push(Action::Trash {
                rel: rel.clone(),
                reason: "deleted on server",
            });
            trashed.push(rel.clone());
        }
    }
    plan
}

// ---------------------------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------------------------

pub struct Mirror<'a> {
    pub dest: PathBuf,
    pub db: StateDb,
    pub client: &'a mut Client,
    /// Name of this run's folder inside `.trash`.
    pub run_id: String,
    pub verbose: bool,
}

/// Writer that hashes everything it writes with MD4 (the server's `file_hash`).
pub struct Md4Writer<W> {
    inner: W,
    hasher: Md4,
    pub written: u64,
}

impl<W: Write> Md4Writer<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Md4::new(),
            written: 0,
        }
    }
    /// Count and hash bytes already on disk (the part of a resumed download kept from before).
    pub fn absorb(&mut self, mut r: impl io::Read) -> io::Result<()> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            self.hasher.update(&buf[..n]);
            self.written += n as u64;
        }
    }
    pub fn finish(self) -> (W, String) {
        let h = self.hasher.finalize();
        (self.inner, h.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl<W: Write> Write for Md4Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// MD4 of a file's content, streamed (the server's `file_hash`).
pub fn md4_file(path: &Path) -> Result<String> {
    let mut w = Md4Writer::new(io::sink());
    io::copy(&mut fs::File::open(path)?, &mut w)?;
    Ok(w.finish().1)
}

pub fn md4_hex(data: &[u8]) -> String {
    Md4::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn local_info(dest: &Path, rel: &str) -> Option<LocalInfo> {
    let m = fs::symlink_metadata(dest.join(rel)).ok()?;
    let inode = crate::platform::file_id(&dest.join(rel), &m);
    Some(LocalInfo {
        is_dir: m.is_dir(),
        size: m.len(),
        mtime: m.modified().map(unix_secs).unwrap_or(0),
        inode,
    })
}

#[derive(Debug, Default, Serialize)]
pub struct Outcome {
    pub downloaded: usize,
    pub bytes: u64,
    pub trashed: usize,
    pub created_dirs: usize,
    pub renamed: usize,
    pub verified_md4: usize,
    pub failed: Vec<String>,
}

impl Mirror<'_> {
    pub(crate) fn path(&self, rel: &str) -> PathBuf {
        self.dest.join(rel)
    }

    pub(crate) fn log(&self, s: &str) {
        if crate::recent::parse(0, s, Path::new("")).is_some() {
            self.db.add_recent(s);
        }
        if self.verbose {
            eprintln!("{s}");
        }
    }

    pub fn apply(&mut self, plan: &Plan, out: &mut Outcome) -> Result<()> {
        self.apply_inner(plan, out, false)
    }

    /// Like `apply`, but a file that no longer exists on the server is skipped, not a failure
    /// (replaying an old `modify` event for a file a later event removes).
    pub fn apply_quiet_gone(&mut self, plan: &Plan, out: &mut Outcome) -> Result<()> {
        self.apply_inner(plan, out, true)
    }

    fn apply_inner(&mut self, plan: &Plan, out: &mut Outcome, gone_ok: bool) -> Result<()> {
        clean_tmp(&self.dest);
        for a in &plan.actions {
            let r = match a {
                Action::Mkdir { rel } => self.mkdir(rel, out),
                Action::Trash { rel, reason } => self.trash(rel, reason, out),
                Action::Download { entry, reason } => self.download(entry, reason, out),
                Action::Keep { entry } => self.keep(entry),
            };
            if let Err(e) = r {
                if gone_ok && is_gone(&e) {
                    self.log("skip    (gone on the server since this event)");
                    continue;
                }
                let what = match a {
                    Action::Mkdir { rel } | Action::Trash { rel, .. } => rel.clone(),
                    Action::Download { entry, .. } | Action::Keep { entry } => entry.rel.clone(),
                };
                eprintln!("error: {what}: {e:#}");
                out.failed.push(what);
                if e.chain().any(|c| {
                    c.downcast_ref::<io::Error>()
                        .is_some_and(|io| io.kind() == io::ErrorKind::StorageFull)
                }) {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn mkdir(&mut self, rel: &str, out: &mut Outcome) -> Result<()> {
        safe_rel(rel)?;
        let p = self.path(rel);
        if !p.is_dir() {
            fs::create_dir_all(&p)?;
            out.created_dirs += 1;
            self.log(&format!("mkdir   {rel}/"));
        }
        Ok(())
    }

    fn keep(&mut self, e: &RemoteEntry) -> Result<()> {
        if e.is_dir {
            if let Some(l) = local_info(&self.dest, &e.rel) {
                self.record(e, &l)?;
            }
            return Ok(());
        }
        // Refresh server metadata (sync id) but keep our local fingerprint.
        if let Some(mut row) = self.db.get(&e.rel)? {
            row.sync_id = e.sync_id;
            row.file_id.clone_from(&e.file_id);
            row.mtime = e.mtime;
            self.db.upsert(&row)?;
        }
        Ok(())
    }

    pub(crate) fn record(&self, e: &RemoteEntry, l: &LocalInfo) -> Result<()> {
        self.db.upsert(&StateRow {
            rel: e.rel.clone(),
            file_id: e.file_id.clone(),
            is_dir: e.is_dir,
            size: e.size,
            mtime: e.mtime,
            hash: e.hash.clone(),
            sync_id: e.sync_id,
            local_size: if e.is_dir { 0 } else { l.size },
            local_mtime: if e.is_dir { 0 } else { l.mtime },
            max_id: e.max_id.max(e.sync_id),
            local_inode: l.inode,
        })
    }

    /// Move `rel` into `.trash/<run>/rel`. Never deletes.
    pub fn trash(&mut self, rel: &str, reason: &str, out: &mut Outcome) -> Result<()> {
        safe_rel(rel)?;
        let src = self.path(rel);
        if fs::symlink_metadata(&src).is_ok() {
            let dst = self.dest.join(TRASH_DIR).join(&self.run_id).join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            let dst = unique(dst);
            fs::rename(&src, &dst).with_context(|| format!("move {rel} to the trash"))?;
            out.trashed += 1;
            self.log(&format!("trash   {rel}  ({reason})"));
        }
        self.db.remove_tree(rel)?;
        Ok(())
    }

    pub(crate) fn download(&mut self, e: &RemoteEntry, reason: &str, out: &mut Outcome) -> Result<()> {
        match self.download_once(e, reason, out) {
            Ok(()) => Ok(()),
            Err(first) if is_gone(&first) => Err(first),
            Err(first) => {
                // One retry on a fresh channel: an error in the middle of a reply leaves the
                // stream out of sync, and the next request would fail too.
                eprintln!("warning: {}: {first:#}; reconnecting and retrying once", e.rel);
                std::thread::sleep(Duration::from_secs(2));
                self.client.reconnect()?;
                self.download_once(e, reason, out)
            }
        }
    }

    fn download_once(&mut self, e: &RemoteEntry, reason: &str, out: &mut Outcome) -> Result<()> {
        safe_rel(&e.rel)?;
        let final_path = self.path(&e.rel);
        let tmp_dir = self.dest.join(STATE_DIR).join("tmp");
        fs::create_dir_all(&tmp_dir)?;
        let part = tmp_dir.join(format!("{}.part", e.file_id));
        let ticket = tmp_dir.join(format!("{}.resume", e.file_id));
        // Large files go through `resume_download`: if the connection drops, the bytes received
        // so far stay in `.part` and the next attempt (this run's retry, or a later run) asks
        // only for the rest, with the token the transfer started with (kept in `.resume`).
        let resumable = e.size >= RESUME_MIN;
        let kept = if resumable { read_ticket(&ticket, e) } else { None };
        let offset = match (&kept, fs::metadata(&part)) {
            (Some(_), Ok(m)) if m.len() > 0 && m.len() < e.size => m.len(),
            _ => 0,
        };
        let token = match kept {
            Some(t) if offset > 0 => Some(t),
            _ => {
                let _ = fs::remove_file(&ticket);
                let fresh = if resumable {
                    self.client.resume_token().ok()
                } else {
                    None
                };
                if let Some(t) = &fresh {
                    fs::write(&ticket, format!("{t} {} {}\n", e.sync_id, e.size))?;
                }
                fresh
            }
        };
        let file = if offset > 0 {
            fs::OpenOptions::new().append(true).open(&part)?
        } else {
            fs::File::create(&part)?
        };
        let mut w = Md4Writer::new(io::BufWriter::with_capacity(256 * 1024, file));
        if offset > 0 {
            w.absorb(fs::File::open(&part)?.take(offset))?;
            eprintln!(
                "resuming {} at {} of {}",
                e.rel,
                crate::fmt::size(offset),
                crate::fmt::size(e.size)
            );
        }
        let got = match &token {
            Some(t) => self.client.download_resumable(&e.file_id, t, offset, &mut w),
            None => self.client.download_to(&e.file_id, &mut w),
        };
        let got = match got {
            Ok(g) => g,
            Err(err) => {
                let keep = token.is_some() && !is_gone(&err) && !is_bad_ticket(&err);
                if keep {
                    // Whatever arrived goes to disk for the next attempt to continue from.
                    let _ = w.flush();
                } else {
                    drop(w);
                    let _ = fs::remove_file(&part);
                    let _ = fs::remove_file(&ticket);
                    if offset > 0 && is_bad_ticket(&err) {
                        // The NAS forgot the transfer (token expired): start this file over.
                        return self.download_once(e, reason, out);
                    }
                }
                return Err(err);
            }
        };
        w.flush()?;
        let written = w.written;
        let (buf, md4) = w.finish();
        let file = buf.into_inner().map_err(|e| e.into_error())?;
        let expected_hash = if got.hash.is_empty() {
            e.hash.clone()
        } else {
            got.hash.clone()
        };
        if written != got.size || (e.size != got.size && got.sync_id <= e.sync_id) {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&ticket);
            bail!(
                "size mismatch: got {written} bytes, server says {} (listing said {})",
                got.size,
                e.size
            );
        }
        if !expected_hash.is_empty() && md4 != expected_hash {
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&ticket);
            bail!("content hash mismatch (MD4 {md4}, server {expected_hash})");
        }
        if !expected_hash.is_empty() {
            out.verified_md4 += 1;
        }
        file.set_modified(UNIX_EPOCH + Duration::from_secs(e.mtime))?;
        file.sync_all()?;
        drop(file);
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&part, &final_path)?;
        let _ = fs::remove_file(&ticket);
        let l = local_info(&self.dest, &e.rel).context("downloaded file vanished")?;
        // The server may have a newer version than the listing; record what we really got.
        let mut rec = e.clone();
        rec.size = got.size;
        rec.hash = expected_hash;
        rec.sync_id = rec.sync_id.max(got.sync_id);
        self.record(&rec, &l)?;
        out.downloaded += 1;
        out.bytes += got.size;
        self.log(&format!(
            "get     {}  ({}, {reason})",
            e.rel,
            crate::fmt::size(got.size)
        ));
        Ok(())
    }

    /// Apply a server-side move inside the mirror by renaming locally (no download needed)
    /// when our copy is intact; otherwise fall back to trash + fetch.
    pub(crate) fn rename_local(&mut self, from: &str, to: &str, out: &mut Outcome) -> Result<bool> {
        safe_rel(from)?;
        safe_rel(to)?;
        let src = self.path(from);
        let Some(row) = self.db.get(from)? else {
            return Ok(false);
        };
        let Some(l) = local_info(&self.dest, from) else {
            return Ok(false);
        };
        if !row.is_dir && !untouched(&row, &l) {
            return Ok(false);
        }
        let dst = self.path(to);
        // Only the case changed (`a` -> `A`): on most Mac and Windows disks `to` is `from` itself.
        let itself = to.to_lowercase() == from.to_lowercase()
            && l.inode != 0
            && local_info(&self.dest, to).is_some_and(|t| t.inode == l.inode);
        if !itself && fs::symlink_metadata(&dst).is_ok() {
            self.trash(to, "replaced by a moved item", out)?;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dst)?;
        self.db.rename_tree(from, to)?;
        out.renamed += 1;
        self.log(&format!("move    {from} -> {to}"));
        Ok(true)
    }
}

/// The server says the file no longer exists (0x8001 "access but no entry").
pub fn is_gone(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<crate::channel::ServerError>()
            .is_some_and(|s| s.code == 0x8001)
    })
}

/// `0xb001 invalid resume_token`: the NAS no longer knows the transfer the token started.
fn is_bad_ticket(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<crate::channel::ServerError>()
            .is_some_and(|s| s.code == 0xb001)
    })
}

/// The token kept from a broken download, if it was for this same version of the file.
fn read_ticket(path: &Path, e: &RemoteEntry) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let mut it = s.split_whitespace();
    let (token, sync_id, size) = (it.next()?, it.next()?, it.next()?);
    (sync_id == e.sync_id.to_string() && size == e.size.to_string() && !token.is_empty()).then(|| token.to_owned())
}

/// Drop leftovers of downloads that never finished (the file changed or went away since).
pub(crate) fn clean_tmp(dest: &Path) {
    let Ok(dir) = fs::read_dir(dest.join(STATE_DIR).join("tmp")) else {
        return;
    };
    let old = SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    for f in dir.flatten() {
        if f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < old) {
            let _ = fs::remove_file(f.path());
        }
    }
}

fn unique(p: PathBuf) -> PathBuf {
    if fs::symlink_metadata(&p).is_err() {
        return p;
    }
    for i in 1.. {
        let mut q = p.clone().into_os_string();
        q.push(format!(".{i}"));
        let q = PathBuf::from(q);
        if fs::symlink_metadata(&q).is_err() {
            return q;
        }
    }
    unreachable!()
}

// ---------------------------------------------------------------------------------------------
// Remote walk and journal replay
// ---------------------------------------------------------------------------------------------

/// List the remote tree below `remote_root` (a Drive path), breadth first.
pub fn walk(
    client: &mut Client,
    remote_root: &str,
    max_entries: usize,
    skipped: &mut Vec<String>,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut queue = vec![(remote_root.trim_end_matches('/').to_owned(), String::new())];
    while let Some((dir, rel_dir)) = queue.pop() {
        let list_path = if dir == "/mydrive" {
            "/mydrive/".to_owned()
        } else {
            dir.clone()
        };
        for n in client.list_dir(&list_path)? {
            if n.removed {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                n.name.clone()
            } else {
                format!("{rel_dir}/{}", n.name)
            };
            if safe_rel(&rel).is_err() || !(n.is_dir() || n.file_type == "file") {
                skipped.push(format!(
                    "{rel} ({})",
                    if n.file_type.is_empty() {
                        "unsafe name"
                    } else {
                        &n.file_type
                    }
                ));
                continue;
            }
            if n.is_dir() {
                queue.push((format!("{dir}/{}", n.name), rel.clone()));
            }
            out.push(RemoteEntry::from_node(rel, &n));
            if out.len() > max_entries {
                bail!(
                    "more than {max_entries} entries below {remote_root}; raise --max-files or pick a smaller folder"
                );
            }
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

fn entry_from_event(rel: String, e: &Event) -> RemoteEntry {
    RemoteEntry {
        rel,
        is_dir: matches!(e.file_type.as_str(), "dir" | "folder"),
        size: e.size,
        mtime: e.mtime,
        hash: e.hash.clone(),
        file_id: e.file_id.clone(),
        sync_id: e.sync_id,
        max_id: e.sync_id,
    }
}

/// Apply journal events (view-relative paths) to the mirror of `base` (view-relative).
pub fn apply_events(
    m: &mut Mirror<'_>,
    remote_root: &str,
    base: &str,
    events: &[Event],
    max_files: usize,
    out: &mut Outcome,
) -> Result<()> {
    for ev in events {
        let src = rel_under(base, &ev.path).filter(|r| !r.is_empty());
        let dst = ev
            .to
            .as_deref()
            .and_then(|t| rel_under(base, t))
            .filter(|r| !r.is_empty());
        let res: Result<()> = (|| {
            match ev.kind.as_str() {
                "remove" => {
                    if let Some(rel) = src {
                        m.trash(&rel, "deleted on server", out)?;
                    }
                }
                "modify" => {
                    if let Some(rel) = src {
                        let e = entry_from_event(rel.clone(), ev);
                        let mut plan = Plan::default();
                        plan_entry(&mut plan, &e, m.db.get(&rel)?.as_ref(), local_info(&m.dest, &rel));
                        m.apply_quiet_gone(&plan, out)?;
                    }
                }
                "move" => match (src, dst) {
                    (Some(from), Some(to)) => {
                        if !m.rename_local(&from, &to, out)? {
                            m.trash(&from, "moved on server (local copy changed)", out)?;
                            fetch_subtree(m, remote_root, &to, ev, max_files, out)?;
                        }
                    }
                    (Some(from), None) => m.trash(&from, "moved out of the mirrored folder", out)?,
                    (None, Some(to)) => fetch_subtree(m, remote_root, &to, ev, max_files, out)?,
                    (None, None) => {}
                },
                other => eprintln!("warning: unknown event type {other:?} for {}", ev.path),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("error: event {} {}: {e:#}", ev.sync_id, ev.path);
            out.failed.push(ev.path.clone());
        }
    }
    Ok(())
}

fn fetch_subtree(
    m: &mut Mirror<'_>,
    remote_root: &str,
    rel: &str,
    ev: &Event,
    max_files: usize,
    out: &mut Outcome,
) -> Result<()> {
    let e = entry_from_event(rel.to_owned(), ev);
    let mut plan = Plan::default();
    if e.is_dir {
        let mut skipped = Vec::new();
        let sub = walk(
            m.client,
            &format!("{}/{rel}", remote_root.trim_end_matches('/')),
            max_files,
            &mut skipped,
        )?;
        plan_entry(&mut plan, &e, None, local_info(&m.dest, rel));
        for mut s in sub {
            s.rel = format!("{rel}/{}", s.rel);
            plan_entry(&mut plan, &s, m.db.get(&s.rel)?.as_ref(), local_info(&m.dest, &s.rel));
        }
    } else {
        plan_entry(&mut plan, &e, m.db.get(rel)?.as_ref(), local_info(&m.dest, rel));
    }
    m.apply(&plan, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(rel: &str, size: u64, hash: &str) -> RemoteEntry {
        RemoteEntry {
            rel: rel.into(),
            is_dir: false,
            size,
            mtime: 100,
            hash: hash.into(),
            file_id: format!("id-{rel}"),
            sync_id: 1,
            max_id: 1,
        }
    }
    fn dir(rel: &str) -> RemoteEntry {
        RemoteEntry {
            rel: rel.into(),
            is_dir: true,
            size: 0,
            mtime: 100,
            hash: String::new(),
            file_id: format!("id-{rel}"),
            sync_id: 1,
            max_id: 1,
        }
    }
    fn row(e: &RemoteEntry, local_size: u64, local_mtime: u64) -> StateRow {
        StateRow {
            rel: e.rel.clone(),
            file_id: e.file_id.clone(),
            is_dir: e.is_dir,
            size: e.size,
            mtime: e.mtime,
            hash: e.hash.clone(),
            sync_id: e.sync_id,
            local_size,
            local_mtime,
            max_id: e.max_id,
            local_inode: 0,
        }
    }
    fn lf(size: u64, mtime: u64) -> Option<LocalInfo> {
        Some(LocalInfo {
            is_dir: false,
            size,
            mtime,
            inode: 0,
        })
    }
    fn kinds(p: &Plan) -> Vec<String> {
        p.actions
            .iter()
            .map(|a| match a {
                Action::Mkdir { rel } => format!("mkdir {rel}"),
                Action::Download { entry, reason } => format!("get {} {reason}", entry.rel),
                Action::Trash { rel, .. } => format!("trash {rel}"),
                Action::Keep { entry } => format!("keep {}", entry.rel),
            })
            .collect()
    }

    #[test]
    fn view_relative_paths() {
        assert_eq!(view_relative("/mydrive/"), "");
        assert_eq!(view_relative("/mydrive"), "");
        assert_eq!(view_relative("/mydrive/Books/"), "/Books");
        assert_eq!(view_relative("/team-folders/photo"), "");
        assert_eq!(view_relative("/team-folders/photo/2020/a"), "/2020/a");
        assert_eq!(rel_under("/Books", "/Books/x/y.pdf").as_deref(), Some("x/y.pdf"));
        assert_eq!(rel_under("/Books", "/Books").as_deref(), Some(""));
        assert_eq!(rel_under("/Books", "/Booksy/x"), None);
        assert_eq!(rel_under("", "/a/b").as_deref(), Some("a/b"));
    }

    #[test]
    fn unsafe_relative_paths_are_rejected() {
        for bad in [
            "",
            "/abs",
            "../x",
            "a/../../b",
            ".sdrive/state.sqlite",
            ".trash/x",
            "a//b/./c",
        ] {
            assert!(safe_rel(bad).is_err(), "{bad}");
        }
        assert!(safe_rel("a/b c/ü.txt").is_ok());
        assert!(safe_rel("a/.trash").is_ok()); // only reserved at the top level
    }

    #[test]
    fn fresh_mirror_downloads_everything() {
        let remote = vec![dir("a"), file("a/x", 5, "h1"), file("y", 7, "h2")];
        let p = plan_full(&remote, &BTreeMap::new(), |_| None);
        assert_eq!(kinds(&p), ["mkdir a", "get a/x new", "get y new"]);
        assert_eq!((p.download_files, p.download_bytes), (2, 12));
    }

    #[test]
    fn unchanged_files_are_kept() {
        let x = file("x", 5, "h1");
        let state = BTreeMap::from([("x".to_string(), row(&x, 5, 200))]);
        let p = plan_full(std::slice::from_ref(&x), &state, |_| lf(5, 200));
        assert_eq!(kinds(&p), ["keep x"]);
        assert!(p.is_noop());
    }

    #[test]
    fn server_change_is_downloaded() {
        let old = file("x", 5, "h1");
        let new = file("x", 6, "h2");
        let state = BTreeMap::from([("x".to_string(), row(&old, 5, 200))]);
        let p = plan_full(&[new], &state, |_| lf(5, 200));
        assert_eq!(kinds(&p), ["get x changed on server"]);
    }

    #[test]
    fn local_edit_goes_to_trash_before_replacing() {
        let x = file("x", 5, "h1");
        let state = BTreeMap::from([("x".to_string(), row(&x, 5, 200))]);
        let p = plan_full(std::slice::from_ref(&x), &state, |_| lf(9, 300));
        assert_eq!(kinds(&p), ["trash x", "get x replace local copy"]);
    }

    #[test]
    fn missing_local_file_is_fetched_again() {
        let x = file("x", 5, "h1");
        let state = BTreeMap::from([("x".to_string(), row(&x, 5, 200))]);
        let p = plan_full(std::slice::from_ref(&x), &state, |_| None);
        assert_eq!(kinds(&p), ["get x missing locally"]);
    }

    #[test]
    fn server_deletions_go_to_trash_parent_first() {
        let a = dir("a");
        let ax = file("a/x", 1, "h");
        let y = file("y", 1, "h");
        let state = BTreeMap::from([
            ("a".to_string(), row(&a, 0, 0)),
            ("a/x".to_string(), row(&ax, 1, 1)),
            ("y".to_string(), row(&y, 1, 1)),
        ]);
        let p = plan_full(std::slice::from_ref(&y), &state, |rel| {
            if rel == "a" {
                Some(LocalInfo {
                    is_dir: true,
                    size: 0,
                    mtime: 0,
                    inode: 0,
                })
            } else {
                lf(1, 1)
            }
        });
        assert_eq!(kinds(&p), ["keep y", "trash a"]);
    }

    #[test]
    fn type_changes() {
        let p = plan_full(&[dir("d")], &BTreeMap::new(), |_| lf(1, 1));
        assert_eq!(kinds(&p), ["trash d", "mkdir d"]);
        let p = plan_full(&[file("f", 1, "h")], &BTreeMap::new(), |_| {
            Some(LocalInfo {
                is_dir: true,
                size: 0,
                mtime: 0,
                inode: 0,
            })
        });
        assert_eq!(kinds(&p), ["trash f", "get f new"]);
    }

    #[test]
    fn unknown_local_file_is_not_overwritten_in_place() {
        let p = plan_full(&[file("f", 1, "h")], &BTreeMap::new(), |_| lf(1, 1));
        assert_eq!(kinds(&p), ["trash f", "get f replace local copy"]);
    }

    #[test]
    fn state_db_roundtrip_rename_and_remove() {
        let db = StateDb::in_memory().unwrap();
        assert_eq!(db.cursor().unwrap(), None);
        db.set_cursor(42).unwrap();
        assert_eq!(db.cursor().unwrap(), Some(42));
        db.set_meta("remote_root", "/mydrive/T").unwrap();
        assert_eq!(db.meta("remote_root").unwrap().as_deref(), Some("/mydrive/T"));
        for r in ["a", "a/x", "a/y", "ab", "b"] {
            db.upsert(&row(&file(r, 1, "h"), 1, 1)).unwrap();
        }
        assert_eq!(db.get("a/x").unwrap().unwrap().size, 1);
        db.rename_tree("a", "c").unwrap();
        let keys: Vec<_> = db.all().unwrap().into_keys().collect();
        assert_eq!(keys, ["ab", "b", "c", "c/x", "c/y"]);
        assert_eq!(db.remove_tree("c").unwrap(), 3);
        let keys: Vec<_> = db.all().unwrap().into_keys().collect();
        assert_eq!(keys, ["ab", "b"]);
    }

    #[test]
    fn md4_matches_server_hashes() {
        // Values observed live: empty file and the RFC 1320 test vector.
        assert_eq!(md4_hex(b""), "31d6cfe0d16ae931b73c59d7e0c089c0");
        assert_eq!(md4_hex(b"abc"), "a448017aaf21d8525fc10ae87aa6729d");
        let mut w = Md4Writer::new(Vec::new());
        w.write_all(b"ab").unwrap();
        w.write_all(b"c").unwrap();
        let (buf, h) = w.finish();
        assert_eq!(
            (buf.as_slice(), h.as_str()),
            (&b"abc"[..], "a448017aaf21d8525fc10ae87aa6729d")
        );
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "sdrive-test-{tag}-{:02x}{:02x}{:02x}{:02x}",
            r[0], r[1], r[2], r[3]
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn destination_rules() {
        let home = tmpdir("home");
        let test_root = home.join("SynologyDriveTest");
        let official = home.join("Library/CloudStorage/SynologyDrive-Home");
        let link = home.join("SynologyDrive");
        fs::create_dir_all(&test_root).unwrap();
        let pol = |allow_any| DestPolicy {
            home: home.clone(),
            test_root: test_root.clone(),
            allow_any,
            allow_nonempty: false,
            forbidden: vec![official.clone(), link.clone()],
        };
        let r = "/mydrive/T";
        assert_eq!(
            check_destination(&test_root.join("a"), r, &pol(false)).unwrap(),
            DestKind::New
        );
        assert!(
            check_destination(&test_root, r, &pol(false)).is_err(),
            "the test root itself"
        );
        assert!(
            check_destination(&home.join("elsewhere"), r, &pol(false)).is_err(),
            "outside test root"
        );
        assert!(
            check_destination(&home.join("elsewhere"), r, &pol(true)).is_ok(),
            "override"
        );
        assert!(
            check_destination(&official.join("x"), r, &pol(true)).is_err(),
            "official folder"
        );
        assert!(
            check_destination(&link.join("x"), r, &pol(true)).is_err(),
            "official link"
        );
        assert!(check_destination(&home, r, &pol(true)).is_err(), "home");
        assert!(check_destination(Path::new("relative"), r, &pol(true)).is_err());

        // non-empty foreign folder
        let foreign = test_root.join("foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("data.txt"), "x").unwrap();
        assert!(check_destination(&foreign, r, &pol(false)).is_err());
        // our own mirror, same and different remote
        let ours = test_root.join("ours");
        let db = StateDb::open(&ours).unwrap();
        db.set_meta("remote_root", r).unwrap();
        drop(db);
        fs::write(ours.join("file"), "x").unwrap();
        assert_eq!(check_destination(&ours, r, &pol(false)).unwrap(), DestKind::Ours);
        assert!(check_destination(&ours, "/mydrive/Other", &pol(false)).is_err());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn trash_never_deletes() {
        let dest = tmpdir("trash");
        fs::create_dir_all(dest.join("d")).unwrap();
        fs::write(dest.join("d/f"), "1").unwrap();
        let db = StateDb::open(&dest).unwrap();
        db.upsert(&row(&file("d/f", 1, "h"), 1, 1)).unwrap();
        // Trash needs no client; build the mirror pieces by hand.
        let src = dest.join("d");
        let dst = dest.join(TRASH_DIR).join("run1").join("d");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::rename(&src, unique(dst.clone())).unwrap();
        db.remove_tree("d").unwrap();
        assert!(dst.join("f").exists());
        assert!(db.all().unwrap().is_empty());
        // a second item with the same name gets a suffix
        fs::create_dir_all(dest.join("d")).unwrap();
        assert_eq!(unique(dst.clone()), PathBuf::from(format!("{}.1", dst.display())));
        drop(db); // Windows does not delete open files
        fs::remove_dir_all(&dest).unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Restore (from a backup on the NAS)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize)]
pub struct RestoreOutcome {
    pub restored: Vec<String>,
    /// Already present locally (not overwritten).
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
    pub bytes: u64,
}

/// Copy `remote_root` (a folder on the NAS) into `to`, file by file, MD4-checked, with the server
/// modification times. Files that already exist in `to` are left alone unless `overwrite`.
/// Nothing on the NAS changes; nothing outside `to` is written.
pub fn restore(
    client: &mut Client,
    remote_root: &str,
    to: &Path,
    overwrite: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<RestoreOutcome> {
    let tree = walk(client, remote_root, 1_000_000, &mut Vec::new())?;
    restore_entries(client, &tree, to, overwrite, progress)
}

/// Restore these listed entries (paths relative to `to`).
pub fn restore_entries(
    client: &mut Client,
    tree: &[RemoteEntry],
    to: &Path,
    overwrite: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<RestoreOutcome> {
    let mut out = RestoreOutcome::default();
    fs::create_dir_all(to)?;
    for e in tree.iter().filter(|e| e.is_dir) {
        safe_rel(&e.rel)?;
        fs::create_dir_all(to.join(&e.rel))?;
    }
    for e in tree.iter().filter(|e| !e.is_dir) {
        safe_rel(&e.rel)?;
        let dst = to.join(&e.rel);
        if fs::symlink_metadata(&dst).is_ok() && !overwrite {
            out.skipped.push(e.rel.clone());
            continue;
        }
        let part = dst.with_file_name(format!(
            ".{}.sdrive-restore",
            dst.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let res = (|| -> Result<u64> {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = fs::File::create(&part)?;
            let mut w = Md4Writer::new(io::BufWriter::with_capacity(256 * 1024, file));
            let got = client.download_to(&e.file_id, &mut w)?;
            let (buf, hash) = w.finish();
            let file = buf.into_inner().map_err(|e| e.into_error())?;
            if !e.hash.is_empty() && !hash.eq_ignore_ascii_case(&e.hash) {
                bail!("MD4 mismatch (got {hash}, server says {})", e.hash);
            }
            file.set_modified(UNIX_EPOCH + Duration::from_secs(e.mtime))?;
            drop(file);
            fs::rename(&part, &dst)?;
            Ok(got.size)
        })();
        match res {
            Ok(n) => {
                out.bytes += n;
                out.restored.push(e.rel.clone());
                progress(&format!("restored {}  ({})", e.rel, crate::fmt::size(n)));
            }
            Err(err) => {
                let _ = fs::remove_file(&part);
                out.failed.push(format!("{}: {err:#}", e.rel));
                progress(&format!("FAILED  {}: {err:#}", e.rel));
                if client.reconnect().is_err() {
                    bail!("lost the connection to the NAS: {err:#}");
                }
            }
        }
    }
    Ok(out)
}
