//! Two-way sync (phase 3): a local folder <-> a Drive folder.
//!
//! Each run compares three views of every path:
//! - **R**, the server now (a full listing of the remote folder),
//! - **L**, the local folder now (a scan),
//! - **B**, the base: what both sides held after the last successful sync (the state DB).
//!
//! A side "changed" when it differs from the base. One side changed -> copy it to the other side.
//! Both changed -> a conflict, resolved by policy (default: keep both). Renames are recognised as
//! renames (server: same `file_id`; local: same inode, size and mtime) and replayed as renames.
//!
//! Nothing is destroyed: local deletions go to `.trash/<run>/`, server deletions to the Drive
//! recycle bin, a delete never wins over an edit made on the other side, and every upload first
//! re-checks that the server still has the version the plan was based on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::client::Node;
use crate::mirror::{self, Mirror, Outcome, RemoteEntry, StateRow};

// ---------------------------------------------------------------------------------------------
// Local scan
// ---------------------------------------------------------------------------------------------

/// In a sync's `.sdrive/`: how many deletions the user approved for the next pass (over the
/// `--max-deletes` limit), written by the app's "Allow Deleting N Items".
pub const APPROVE_DELETES_FILE: &str = "approve-deletes";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalEntry {
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub inode: u64,
}

/// Names never synced in either direction: OS litter, editor lock/temp files, our own folders.
pub fn ignored(name: &str) -> bool {
    name == ".DS_Store"
        || name == "Icon\r"
        || name.starts_with("._")
        || name.starts_with("~$")
        || name.starts_with(".~lock.")
        || name.ends_with(".tmp")
        || name.ends_with(".part")
        || name.ends_with(".sb-") // macOS safe-save temporaries
        || name.contains(".sb-")
        || name == mirror::STATE_DIR
        || name == mirror::TRASH_DIR
        || (cfg!(windows) && (name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("Thumbs.db")))
}

/// Whether the disk holding `dest` treats `A` and `a` as the same name (macOS and Windows
/// normally do). Before the first sync there is no `.sdrive` to look at: assume the usual.
pub fn case_insensitive(dest: &Path) -> bool {
    if dest.join(mirror::STATE_DIR).exists() {
        dest.join(mirror::STATE_DIR.to_uppercase()).exists()
    } else {
        cfg!(any(target_os = "macos", windows))
    }
}

/// On a disk that cannot hold both `A.txt` and `a.txt`, keep one of each such pair and leave the
/// rest alone on both sides. Without this the second download replaces the first, whose name is
/// then missing here, and the next pass would delete it on the NAS. Drive itself refuses to
/// create such pairs (0x6004 `conflict node case`), so this only guards against ones that got
/// on the NAS another way.
///
/// Kept: the item that is already synced or present here under exactly that name, else the
/// oldest on the NAS. When an unrelated local item has the same name in another case, neither
/// side is touched. Returns the names left alone.
pub fn drop_case_twins(
    remote: &mut Vec<RemoteEntry>,
    local: &mut Vec<LocalEntry>,
    base: &BTreeMap<String, StateRow>,
) -> Vec<String> {
    let here: BTreeSet<String> = local.iter().map(|e| e.rel.clone()).collect();
    let here_lower: HashMap<String, String> = here.iter().map(|r| (r.to_lowercase(), r.clone())).collect();
    let synced_ids: BTreeSet<&str> = base.values().map(|b| b.file_id.as_str()).collect();
    let mut order: Vec<&RemoteEntry> = remote.iter().collect();
    order.sort_by_key(|e| {
        (
            e.rel.matches('/').count(),
            !(here.contains(&e.rel) && base.contains_key(&e.rel)),
            !synced_ids.contains(e.file_id.as_str()),
            !here.contains(&e.rel),
            e.file_id.len(),
            e.file_id.clone(),
        )
    });
    let mut kept: HashMap<String, String> = HashMap::new();
    let (mut drop_remote, mut drop_local) = (BTreeSet::new(), BTreeSet::new());
    let below = |set: &BTreeSet<String>, rel: &str| {
        set.contains(rel) || rel.match_indices('/').any(|(i, _)| set.contains(&rel[..i]))
    };
    for e in order {
        if below(&drop_remote, &e.rel) {
            continue;
        }
        let key = e.rel.to_lowercase();
        if kept.contains_key(&key) {
            drop_remote.insert(e.rel.clone());
            continue;
        }
        // The same item under a new case (renamed on either side) is synced as a rename.
        if let Some(l) = here_lower.get(&key)
            && *l != e.rel
            && !synced_ids.contains(e.file_id.as_str())
            && l.rsplit_once('/').map(|x| x.0) == e.rel.rsplit_once('/').map(|x| x.0)
        {
            drop_remote.insert(e.rel.clone());
            drop_local.insert(l.clone());
            continue;
        }
        kept.insert(key, e.rel.clone());
    }
    remote.retain(|e| !below(&drop_remote, &e.rel));
    local.retain(|e| !below(&drop_local, &e.rel));
    drop_remote.into_iter().chain(drop_local).collect()
}

/// Scan `root`. Symlinks are skipped (reported). Files modified in the last `settle_secs`
/// seconds are returned in `unstable` (probably still being written) so the caller can leave
/// them for the next run.
pub fn scan_local(
    root: &Path,
    settle_secs: u64,
    now: u64,
    skipped: &mut Vec<String>,
    unstable: &mut BTreeSet<String>,
) -> Result<Vec<LocalEntry>> {
    let mut out = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(rel_dir) = stack.pop() {
        let dir = if rel_dir.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel_dir)
        };
        for e in fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if ignored(&name) {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let ft = e.file_type()?;
            if ft.is_symlink() {
                skipped.push(format!("{rel} (symlink)"));
                continue;
            }
            let Some(info) = mirror::local_info(root, &rel) else {
                continue;
            };
            if !info.is_dir && now.saturating_sub(info.mtime) < settle_secs {
                unstable.insert(rel.clone());
            }
            if info.is_dir {
                stack.push(rel.clone());
            }
            out.push(LocalEntry {
                rel,
                is_dir: info.is_dir,
                size: info.size,
                mtime: info.mtime,
                inode: info.inode,
            });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Planner (pure)
// ---------------------------------------------------------------------------------------------

/// Which way changes flow for a task (the official client's "sync direction").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    /// Both ways.
    #[default]
    TwoWay,
    /// NAS -> this computer only; local changes are never uploaded.
    DownloadOnly,
    /// This computer -> NAS only; server changes are never downloaded.
    UploadOnly,
}

/// Per-task selective sync: what a task leaves alone, on both sides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Filter {
    /// Paths from the task root (`/Photos`, `Photos/2019`) or names matched at any depth
    /// (`*.mov`, `node_modules`) to skip.
    pub exclude: Vec<String>,
    /// Skip files larger than this many bytes.
    pub max_size: Option<u64>,
    pub direction: Direction,
    /// A file deleted locally stays on the NAS (and is not downloaded again unless it changes).
    pub keep_remote: bool,
}

/// `*` matches any run of characters (also none), `?` one character; no other syntax.
fn glob(pat: &str, s: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), s.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }

    /// Is `rel` (or a folder above it) excluded?
    pub fn excluded(&self, rel: &str) -> bool {
        self.exclude.iter().any(|pat| {
            // A leading `/` or any inner `/` anchors the pattern at the task root.
            let anchored = pat.starts_with('/') || pat.trim_end_matches('/').contains('/');
            let pat = pat.trim_matches('/');
            if pat.is_empty() {
                return false;
            }
            if anchored {
                // A path from the task root: that folder/file and everything below it.
                if pat.contains(['*', '?']) {
                    let parts: Vec<&str> = rel.split('/').collect();
                    (1..=parts.len()).any(|n| glob(pat, &parts[..n].join("/")))
                } else {
                    rel == pat || rel.starts_with(&format!("{pat}/"))
                }
            } else {
                // A name: matches at any depth.
                rel.split('/').any(|seg| glob(pat, seg))
            }
        })
    }

    /// Leave this entry out of the comparison entirely (both sides and the base).
    pub fn skips(&self, rel: &str, is_dir: bool, size: u64) -> bool {
        self.excluded(rel) || (!is_dir && self.max_size.is_some_and(|m| size > m))
    }

    /// May this planned action run under the task's direction and delete rules?
    pub fn allows(&self, a: &SyncAction) -> bool {
        use SyncAction as A;
        let to_server = matches!(
            a,
            A::RemoteRename { .. } | A::RemoteMkdir { .. } | A::Upload { .. } | A::RemoteRemove { .. }
        );
        let to_local = matches!(
            a,
            A::LocalRename { .. } | A::LocalMkdir { .. } | A::Download { .. } | A::LocalTrash { .. }
        );
        match self.direction {
            Direction::TwoWay => {}
            Direction::DownloadOnly if to_server || matches!(a, A::Conflict { .. }) => return false,
            // A backup (upload only) still settles "both changed" when this computer wins: the
            // NAS copy stays in Drive's version history.
            Direction::UploadOnly
                if to_local || matches!(a, A::Conflict { policy, .. } if *policy != ConflictPolicy::Local) =>
            {
                return false;
            }
            _ => {}
        }
        !(self.keep_remote && matches!(a, A::RemoteRemove { .. }))
    }

    /// Short text for logs and the "nothing changed" signature (a new filter forces a new pass).
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.direction != Direction::default() {
            parts.push(format!("{:?}", self.direction).to_lowercase());
        }
        if !self.exclude.is_empty() {
            parts.push(format!("excluding {}", self.exclude.join(", ")));
        }
        if let Some(m) = self.max_size {
            parts.push(format!("files up to {}", crate::fmt::size(m)));
        }
        if self.keep_remote {
            parts.push("local deletes kept on NAS".into());
        }
        parts.join("; ")
    }
}

/// When a scheduled task (a backup) runs. Times are local wall-clock time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Schedule {
    /// On every change (file-system events), like a sync.
    #[default]
    Continuous,
    /// Every hour, on the hour.
    Hourly,
    /// Once a day at HH:MM.
    Daily { hour: u8, minute: u8 },
}

impl Schedule {
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "" | "continuous" | "live" => Ok(Schedule::Continuous),
            "hourly" => Ok(Schedule::Hourly),
            _ => {
                let t = s
                    .strip_prefix("daily@")
                    .or_else(|| s.strip_prefix("daily "))
                    .unwrap_or(&s);
                let (h, m) = t
                    .split_once(':')
                    .ok_or_else(|| format!("bad schedule {s:?}: continuous, hourly or daily@HH:MM"))?;
                let (hour, minute) = (h.parse::<u8>(), m.parse::<u8>());
                match (hour, minute) {
                    (Ok(hour), Ok(minute)) if hour < 24 && minute < 60 => Ok(Schedule::Daily { hour, minute }),
                    _ => Err(format!("bad time in {s:?} (HH:MM, 24 h)")),
                }
            }
        }
    }

    pub fn arg(&self) -> String {
        match self {
            Schedule::Continuous => "continuous".into(),
            Schedule::Hourly => "hourly".into(),
            Schedule::Daily { hour, minute } => format!("daily@{hour:02}:{minute:02}"),
        }
    }

    /// Next run strictly after `now` (unix seconds), for a local time `offset` seconds east of UTC.
    /// None for continuous.
    pub fn next_after(&self, now: u64, offset: i64) -> Option<u64> {
        let local = now as i64 + offset;
        let next_local = match self {
            Schedule::Continuous => return None,
            Schedule::Hourly => (local.div_euclid(3600) + 1) * 3600,
            Schedule::Daily { hour, minute } => {
                let day = local.div_euclid(86_400) * 86_400;
                let at = day + i64::from(*hour) * 3600 + i64::from(*minute) * 60;
                if at > local { at } else { at + 86_400 }
            }
        };
        u64::try_from(next_local - offset).ok()
    }
}

/// This computer's UTC offset in seconds (from `date +%z`; 0 if unknown).
pub fn local_utc_offset() -> i64 {
    crate::platform::utc_offset()
}

/// Parse `500M`, `2G`, `100k` or a byte count.
pub fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => {
            let unit = s[i..].to_ascii_lowercase();
            let m = match unit.trim_end_matches(['b', 'i']) {
                "" => 1,
                "k" => 1 << 10,
                "m" => 1 << 20,
                "g" => 1 << 30,
                "t" => 1u64 << 40,
                _ => return Err(format!("unknown size unit in {s:?} (use k, M, G or T)")),
            };
            (&s[..i], m)
        }
        None => (s, 1),
    };
    let n: f64 = num.trim().parse().map_err(|_| format!("not a size: {s:?}"))?;
    Ok((n * mult as f64) as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    /// Keep both: the server version keeps the name, the local one becomes "name (conflict …)".
    #[default]
    KeepBoth,
    /// The copy with the newer modification time wins (the other is kept in .trash / Drive history).
    Newer,
    /// The server copy wins (the local one goes to .trash).
    Server,
    /// The local copy wins (the server one stays in Drive's version history).
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SyncAction {
    /// A folder or file moved on the server: move the local copy the same way.
    LocalRename {
        from: String,
        to: String,
    },
    /// A folder or file moved locally: move it on the server the same way.
    RemoteRename {
        from: String,
        to: String,
        sync_id: u64,
        max_id: u64,
    },
    LocalMkdir {
        entry: RemoteEntry,
    },
    RemoteMkdir {
        rel: String,
    },
    Download {
        entry: RemoteEntry,
        reason: &'static str,
    },
    Upload {
        rel: String,
        base_sync_id: u64,
        reason: &'static str,
    },
    /// Both sides changed the file differently.
    Conflict {
        entry: RemoteEntry,
        policy: ConflictPolicy,
    },
    /// Both sides hold the same thing: only record it as the new base.
    Adopt {
        entry: RemoteEntry,
    },
    LocalTrash {
        rel: String,
        reason: &'static str,
    },
    RemoteRemove {
        rel: String,
        sync_id: u64,
        max_id: u64,
        is_dir: bool,
        reason: &'static str,
    },
    /// Gone on both sides: drop it from the base.
    Forget {
        rel: String,
    },
}

#[derive(Debug, Default, Serialize)]
pub struct SyncPlan {
    pub actions: Vec<SyncAction>,
    /// Paths left alone this run (e.g. files still being written).
    pub deferred: Vec<String>,
}

impl SyncPlan {
    pub fn deletes(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::LocalTrash { .. } | SyncAction::RemoteRemove { .. }))
            .count()
    }
    pub fn transfers(&self) -> (usize, u64) {
        let mut n = 0;
        let mut bytes = 0;
        for a in &self.actions {
            match a {
                SyncAction::Download { entry, .. } | SyncAction::Conflict { entry, .. } => {
                    n += 1;
                    bytes += entry.size;
                }
                SyncAction::Upload { .. } => n += 1,
                _ => {}
            }
        }
        (n, bytes)
    }
    pub fn is_noop(&self) -> bool {
        self.actions
            .iter()
            .all(|a| matches!(a, SyncAction::Adopt { .. } | SyncAction::Forget { .. }))
    }
}

fn under(rel: &str, prefix: &str) -> bool {
    rel.len() > prefix.len() && rel.starts_with(prefix) && rel.as_bytes()[prefix.len()] == b'/'
}

fn reroot(rel: &str, from: &str, to: &str) -> String {
    if rel == from {
        to.to_owned()
    } else {
        format!("{to}{}", &rel[from.len()..])
    }
}

/// Rewrite every key at or below `from` to sit below `to` instead.
fn move_keys<V: Clone>(m: &mut BTreeMap<String, V>, from: &str, to: &str, fix: impl Fn(&mut V, &str)) {
    let keys: Vec<String> = m.keys().filter(|k| *k == from || under(k, from)).cloned().collect();
    for k in keys {
        if let Some(mut v) = m.remove(&k) {
            let nk = reroot(&k, from, to);
            fix(&mut v, &nk);
            m.insert(nk, v);
        }
    }
}

fn local_changed(l: Option<&LocalEntry>, b: &StateRow) -> bool {
    match l {
        None => true,
        Some(l) if l.is_dir != b.is_dir => true,
        Some(l) if l.is_dir => false,
        Some(l) => l.size != b.local_size || l.mtime != b.local_mtime,
    }
}

fn remote_changed(r: Option<&RemoteEntry>, b: &StateRow) -> bool {
    match r {
        None => true,
        Some(r) if r.is_dir != b.is_dir => true,
        Some(r) if r.is_dir => false,
        Some(r) => r.sync_id != b.sync_id || r.hash != b.hash,
    }
}

/// Plan one sync run.
///
/// `same_content(rel, remote)` says whether the local file at `rel` has the server's content
/// (MD4); it is only asked when both sides changed or both are new.
pub fn plan_sync(
    remote: &[RemoteEntry],
    local: &[LocalEntry],
    base: &BTreeMap<String, StateRow>,
    policy: ConflictPolicy,
    deferred: &BTreeSet<String>,
    same_content: &dyn Fn(&str, &RemoteEntry) -> bool,
) -> SyncPlan {
    let mut plan = SyncPlan::default();
    let mut r: BTreeMap<String, RemoteEntry> = remote.iter().map(|e| (e.rel.clone(), e.clone())).collect();
    let mut l: BTreeMap<String, LocalEntry> = local.iter().map(|e| (e.rel.clone(), e.clone())).collect();
    let mut b: BTreeMap<String, StateRow> = base.clone();

    // Files still being written are left out entirely this run (no upload, and no delete either).
    for rel in deferred {
        r.remove(rel);
        l.remove(rel);
        b.remove(rel);
        plan.deferred.push(rel.clone());
    }

    // --- 1. Moves, shallowest first, so a folder move carries its contents along. -------------
    let mut base_keys: Vec<String> = b.keys().cloned().collect();
    base_keys.sort_by_key(|k| (k.matches('/').count(), k.clone()));
    for old in base_keys {
        let Some(row) = b.get(&old).cloned() else { continue }; // moved away with its parent
        if row.file_id.is_empty() {
            continue;
        }
        let remote_same_place = r.get(&old).is_some_and(|e| e.file_id == row.file_id);
        let local_here = l.get(&old).cloned();

        // Remote move: same file id elsewhere on the server, local copy still intact at `old`.
        if !remote_same_place {
            let new = r
                .values()
                .find(|e| e.file_id == row.file_id && e.rel != old)
                .map(|e| e.rel.clone());
            if let Some(new) = new
                && !b.contains_key(&new)
                && !l.contains_key(&new)
                && let Some(lh) = &local_here
                && !local_changed(Some(lh), &row)
            {
                plan.actions.push(SyncAction::LocalRename {
                    from: old.clone(),
                    to: new.clone(),
                });
                move_keys(&mut b, &old, &new, |v, k| v.rel = k.to_owned());
                move_keys(&mut l, &old, &new, |v, k| v.rel = k.to_owned());
                // A move gives the node a new sync id; same content is not a change.
                if let (Some(bn), Some(rn)) = (b.get_mut(&new), r.get(&new))
                    && bn.hash == rn.hash
                {
                    bn.sync_id = rn.sync_id;
                    bn.max_id = rn.max_id;
                }
                continue;
            }
        }

        // Local move: same inode elsewhere locally (and same size/mtime for files), server copy
        // unchanged at `old`.
        if local_here.is_none() && row.local_inode != 0 {
            let new = l
                .values()
                .find(|e| {
                    e.inode == row.local_inode
                        && e.rel != old
                        && e.is_dir == row.is_dir
                        && (e.is_dir || (e.size == row.local_size && e.mtime == row.local_mtime))
                })
                .map(|e| e.rel.clone());
            if let Some(new) = new
                && !b.contains_key(&new)
                && !r.contains_key(&new)
                && let Some(re) = r.get(&old).cloned()
                && re.file_id == row.file_id
                && !remote_changed(Some(&re), &row)
            {
                plan.actions.push(SyncAction::RemoteRename {
                    from: old.clone(),
                    to: new.clone(),
                    sync_id: re.sync_id,
                    max_id: re.max_id,
                });
                move_keys(&mut b, &old, &new, |v, k| v.rel = k.to_owned());
                move_keys(&mut r, &old, &new, |v, k| v.rel = k.to_owned());
            }
        }
    }

    // --- 2. Per path. ---------------------------------------------------------------------------
    let all: BTreeSet<String> = r.keys().chain(l.keys()).chain(b.keys()).cloned().collect();
    // Helpers to look into a folder's subtree.
    let any_below = |rel: &str, pred: &dyn Fn(&str) -> bool| all.iter().any(|k| under(k, rel) && pred(k));
    let local_new_or_changed = |k: &str| match (l.get(k), b.get(k)) {
        (Some(_), None) => true,
        (le, Some(br)) => le.is_some() && local_changed(le, br),
        (None, None) => false,
    };
    let remote_new_or_changed = |k: &str| match (r.get(k), b.get(k)) {
        (Some(_), None) => true,
        (re, Some(br)) => re.is_some() && remote_changed(re, br),
        (None, None) => false,
    };

    let mut removed_remote: Vec<String> = Vec::new();
    let mut trashed_local: Vec<String> = Vec::new();
    for rel in &all {
        let (re, le, br) = (r.get(rel), l.get(rel), b.get(rel));
        match br {
            None => match (re, le) {
                (Some(re), Some(le)) => {
                    if (re.is_dir && le.is_dir) || (!re.is_dir && !le.is_dir && same_content(rel, re)) {
                        plan.actions.push(SyncAction::Adopt { entry: re.clone() });
                    } else {
                        plan.actions.push(SyncAction::Conflict {
                            entry: re.clone(),
                            policy,
                        });
                    }
                }
                (Some(re), None) => plan.actions.push(if re.is_dir {
                    SyncAction::LocalMkdir { entry: re.clone() }
                } else {
                    SyncAction::Download {
                        entry: re.clone(),
                        reason: "new on server",
                    }
                }),
                (None, Some(le)) => plan.actions.push(if le.is_dir {
                    SyncAction::RemoteMkdir { rel: rel.clone() }
                } else {
                    SyncAction::Upload {
                        rel: rel.clone(),
                        base_sync_id: 0,
                        reason: "new locally",
                    }
                }),
                (None, None) => {}
            },
            Some(br) => {
                let lc = local_changed(le, br);
                let rc = remote_changed(re, br);
                match (lc, rc) {
                    (false, false) => {
                        if let Some(re) = re
                            && re.is_dir
                            && re.max_id != br.max_id
                        {
                            // Refresh the folder's max_id (needed to delete it later).
                            plan.actions.push(SyncAction::Adopt { entry: re.clone() });
                        }
                    }
                    (false, true) => match re {
                        Some(re) if re.is_dir => {
                            if le.is_none() {
                                plan.actions.push(SyncAction::LocalMkdir { entry: re.clone() });
                            }
                        }
                        Some(re) => plan.actions.push(SyncAction::Download {
                            entry: re.clone(),
                            reason: "changed on server",
                        }),
                        None => {
                            // Deleted on the server. Keep a local folder that still holds local edits.
                            if br.is_dir && any_below(rel, &local_new_or_changed) {
                                plan.actions.push(SyncAction::RemoteMkdir { rel: rel.clone() });
                            } else if le.is_some() {
                                trashed_local.push(rel.clone());
                            } else {
                                plan.actions.push(SyncAction::Forget { rel: rel.clone() });
                            }
                        }
                    },
                    (true, false) => match le {
                        Some(le) if le.is_dir => {
                            if re.is_none() {
                                plan.actions.push(SyncAction::RemoteMkdir { rel: rel.clone() });
                            }
                        }
                        Some(_) => plan.actions.push(SyncAction::Upload {
                            rel: rel.clone(),
                            base_sync_id: br.sync_id,
                            reason: "changed locally",
                        }),
                        None => {
                            // Deleted locally. Keep a server folder that holds server-side news.
                            let Some(re) = re else {
                                plan.actions.push(SyncAction::Forget { rel: rel.clone() });
                                continue;
                            };
                            if re.is_dir && (any_below(rel, &remote_new_or_changed) || re.max_id != br.max_id) {
                                plan.actions.push(SyncAction::LocalMkdir { entry: re.clone() });
                            } else {
                                removed_remote.push(rel.clone());
                            }
                        }
                    },
                    (true, true) => match (re, le) {
                        (None, None) => plan.actions.push(SyncAction::Forget { rel: rel.clone() }),
                        // Deleted on the server, edited locally: the edit wins.
                        (None, Some(le)) => plan.actions.push(if le.is_dir {
                            SyncAction::RemoteMkdir { rel: rel.clone() }
                        } else {
                            SyncAction::Upload {
                                rel: rel.clone(),
                                base_sync_id: 0,
                                reason: "edited locally, deleted on server: kept",
                            }
                        }),
                        // Deleted locally, edited on the server: the edit wins.
                        (Some(re), None) => plan.actions.push(if re.is_dir {
                            SyncAction::LocalMkdir { entry: re.clone() }
                        } else {
                            SyncAction::Download {
                                entry: re.clone(),
                                reason: "edited on server, deleted locally: kept",
                            }
                        }),
                        (Some(re), Some(le)) => {
                            if (re.is_dir && le.is_dir) || (!re.is_dir && !le.is_dir && same_content(rel, re)) {
                                plan.actions.push(SyncAction::Adopt { entry: re.clone() });
                            } else {
                                plan.actions.push(SyncAction::Conflict {
                                    entry: re.clone(),
                                    policy,
                                });
                            }
                        }
                    },
                }
            }
        }
    }

    // --- 3. Deletions: only the top-most item of a deleted subtree, deepest first. -------------
    for (list, remote_side) in [(trashed_local, false), (removed_remote, true)] {
        let top: Vec<&String> = list.iter().filter(|k| !list.iter().any(|p| under(k, p))).collect();
        let mut top: Vec<&String> = top;
        top.sort_by_key(|k| std::cmp::Reverse(k.matches('/').count()));
        for rel in top {
            if remote_side {
                let re = &r[rel];
                plan.actions.push(SyncAction::RemoteRemove {
                    rel: rel.clone(),
                    sync_id: re.sync_id,
                    max_id: re.max_id,
                    is_dir: re.is_dir,
                    reason: "deleted locally",
                });
            } else {
                plan.actions.push(SyncAction::LocalTrash {
                    rel: rel.clone(),
                    reason: "deleted on server",
                });
            }
        }
    }

    // Folders come before their contents: the per-path loop runs in path order (parents sort
    // first) and the executor runs renames, then folders, then transfers, then deletions.
    plan
}

// ---------------------------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize)]
pub struct SyncOutcome {
    pub downloaded: usize,
    pub uploaded: usize,
    pub bytes_down: u64,
    pub renamed_local: usize,
    pub renamed_remote: usize,
    pub created_local: usize,
    pub created_remote: usize,
    pub trashed_local: usize,
    pub removed_remote: usize,
    pub conflicts: Vec<String>,
    pub adopted: usize,
    pub postponed: Vec<String>,
    pub failed: Vec<String>,
}

pub struct Syncer<'a> {
    pub m: Mirror<'a>,
    /// The Drive folder being synced, e.g. `/mydrive/sdrive-test`.
    pub remote_root: String,
    /// Used in conflict-copy names.
    pub host: String,
}

impl Syncer<'_> {
    fn abs(&self, rel: &str) -> String {
        format!("{}/{rel}", self.remote_root.trim_end_matches('/'))
    }

    fn stat(&mut self, rel: &str) -> Result<RemoteEntry> {
        let abs = self.abs(rel);
        let n = self.m.client.stat(&abs)?;
        Ok(RemoteEntry::from_node(rel.to_owned(), &Node::from(&n)))
    }

    fn record_both(&mut self, rel: &str) -> Result<()> {
        let re = self.stat(rel)?;
        let l = mirror::local_info(&self.m.dest, rel).context("local copy vanished")?;
        self.m.record(&re, &l)
    }

    /// Run the plan in a safe order: renames, folders, transfers, then deletions.
    pub fn apply(&mut self, plan: &SyncPlan, out: &mut SyncOutcome) -> Result<()> {
        let rank = |a: &SyncAction| match a {
            SyncAction::LocalRename { .. } | SyncAction::RemoteRename { .. } => 0,
            SyncAction::LocalMkdir { .. } | SyncAction::RemoteMkdir { .. } => 1,
            SyncAction::LocalTrash { .. } | SyncAction::RemoteRemove { .. } => 3,
            _ => 2,
        };
        let mut order: Vec<&SyncAction> = plan.actions.iter().collect();
        order.sort_by_key(|a| rank(a)); // stable: keeps path / depth order inside each group
        for a in order {
            if let Err(e) = self.apply_one(a, out) {
                let what = describe(a);
                eprintln!("error: {what}: {e:#}");
                out.failed.push(what);
            }
        }
        Ok(())
    }

    fn apply_one(&mut self, a: &SyncAction, out: &mut SyncOutcome) -> Result<()> {
        let mut scratch = Outcome::default();
        match a {
            SyncAction::LocalRename { from, to } => {
                if !self.m.rename_local(from, to, &mut scratch)? {
                    bail!("local copy changed; will retry next run");
                }
                let re = self.stat(to)?;
                if let Some(mut row) = self.m.db.get(to)? {
                    row.sync_id = re.sync_id;
                    row.max_id = re.max_id;
                    row.file_id = re.file_id;
                    self.m.db.upsert(&row)?;
                }
                out.renamed_local += 1;
            }
            SyncAction::RemoteRename {
                from,
                to,
                sync_id,
                max_id,
            } => {
                let (f, t) = (self.abs(from), self.abs(to));
                self.m.client.rename(&f, &t, *sync_id, *max_id)?;
                self.m.db.rename_tree(from, to)?;
                let re = self.stat(to)?;
                if let Some(mut row) = self.m.db.get(to)? {
                    row.sync_id = re.sync_id;
                    row.max_id = re.max_id;
                    self.m.db.upsert(&row)?;
                }
                self.m.log(&format!("server  mv {from} -> {to}"));
                out.renamed_remote += 1;
            }
            SyncAction::LocalMkdir { entry } => {
                self.m.mkdir(&entry.rel, &mut scratch)?;
                let l = mirror::local_info(&self.m.dest, &entry.rel).context("folder vanished")?;
                self.m.record(entry, &l)?;
                out.created_local += 1;
            }
            SyncAction::RemoteMkdir { rel } => {
                mirror::safe_rel(rel)?;
                self.m.client.mkdir(&self.abs(rel))?;
                self.record_both(rel)?;
                self.m.log(&format!("server  mkdir {rel}/"));
                out.created_remote += 1;
            }
            SyncAction::Download { entry, reason } => {
                self.replace_with_server(entry, reason, &mut scratch)?;
                out.downloaded += 1;
                out.bytes_down += entry.size;
            }
            SyncAction::Upload {
                rel,
                base_sync_id,
                reason,
            } => {
                self.upload(rel, *base_sync_id, reason)?;
                out.uploaded += 1;
            }
            SyncAction::Conflict { entry, policy } => {
                self.resolve_conflict(entry, *policy, out)?;
                out.conflicts.push(entry.rel.clone());
            }
            SyncAction::Adopt { entry } => {
                if let Some(l) = mirror::local_info(&self.m.dest, &entry.rel) {
                    self.m.record(entry, &l)?;
                    out.adopted += 1;
                }
            }
            SyncAction::LocalTrash { rel, reason } => {
                self.m.trash(rel, reason, &mut scratch)?;
                out.trashed_local += 1;
            }
            SyncAction::RemoteRemove {
                rel,
                sync_id,
                max_id,
                is_dir,
                reason,
            } => {
                // The server refuses (0xa002) if the item or anything inside it changed since.
                self.m.client.remove(&self.abs(rel), *sync_id, *max_id)?;
                self.m.db.remove_tree(rel)?;
                self.m.log(&format!(
                    "server  rm {rel}{}  ({reason}; in the Drive recycle bin)",
                    if *is_dir { "/" } else { "" }
                ));
                out.removed_remote += 1;
            }
            SyncAction::Forget { rel } => {
                self.m.db.remove_tree(rel)?;
            }
        }
        Ok(())
    }

    /// Download the server version to `rel`; a local copy that is not our last-synced one is
    /// moved to the trash first.
    fn replace_with_server(&mut self, entry: &RemoteEntry, reason: &str, scratch: &mut Outcome) -> Result<()> {
        if let Some(l) = mirror::local_info(&self.m.dest, &entry.rel) {
            let ours = self
                .m
                .db
                .get(&entry.rel)?
                .is_some_and(|b| !l.is_dir && l.size == b.local_size && l.mtime == b.local_mtime);
            if !ours || l.is_dir {
                self.m.trash(&entry.rel, "replaced by the server version", scratch)?;
            }
        }
        self.m.download(entry, reason, scratch)
    }

    fn upload(&mut self, rel: &str, base_sync_id: u64, reason: &str) -> Result<()> {
        mirror::safe_rel(rel)?;
        let abs = self.abs(rel);
        // Re-check right before writing: uploads are last-writer-wins on the server.
        let current = match self.m.client.stat(&abs) {
            Ok(n) => n.u64_or("sync_id", 0),
            Err(e) if mirror::is_gone(&e) => 0,
            Err(e) => return Err(e),
        };
        if current != base_sync_id {
            bail!("the server copy changed meanwhile (sync id {current}, expected {base_sync_id}); resolved next run");
        }
        let local = self.m.dest.join(rel);
        self.m.client.upload(&abs, &local, base_sync_id, "compare_mtime")?;
        self.record_both(rel)?;
        self.m.log(&format!("put     {rel}  ({reason})"));
        Ok(())
    }

    fn resolve_conflict(&mut self, entry: &RemoteEntry, policy: ConflictPolicy, out: &mut SyncOutcome) -> Result<()> {
        let rel = &entry.rel;
        let l = mirror::local_info(&self.m.dest, rel).context("local copy vanished")?;
        let local_newer = l.mtime > entry.mtime;
        let server_wins = match policy {
            ConflictPolicy::Server => true,
            ConflictPolicy::Local => false,
            ConflictPolicy::Newer => !local_newer,
            ConflictPolicy::KeepBoth => {
                // Rename the local copy, upload it under that name, then fetch the server copy.
                let copy = conflict_name(rel, &self.host, mirror::unix_secs(std::time::SystemTime::now()));
                let mut scratch = Outcome::default();
                if !self.m.rename_local(rel, &copy, &mut scratch)? {
                    // No base row: plain filesystem rename.
                    fs::rename(self.m.dest.join(rel), self.m.dest.join(&copy))?;
                }
                self.m.db.remove_tree(&copy)?;
                if !entry.is_dir {
                    self.upload(&copy, 0, "conflict copy")?;
                    out.uploaded += 1;
                }
                if entry.is_dir {
                    self.m.mkdir(rel, &mut scratch)?;
                    let li = mirror::local_info(&self.m.dest, rel).context("folder vanished")?;
                    self.m.record(entry, &li)?;
                } else {
                    self.m.download(entry, "conflict: server version", &mut scratch)?;
                    out.downloaded += 1;
                }
                self.m
                    .log(&format!("CONFLICT {rel}: both changed; local copy kept as {copy}"));
                return Ok(());
            }
        };
        if server_wins {
            let mut scratch = Outcome::default();
            self.m.trash(rel, "conflict: server version wins", &mut scratch)?;
            self.m.download(entry, "conflict: server version wins", &mut scratch)?;
            out.downloaded += 1;
        } else {
            // Local wins: overwrite the current server version (Drive keeps it in version history).
            let sid = entry.sync_id;
            self.upload(rel, sid, "conflict: local version wins")?;
            out.uploaded += 1;
        }
        Ok(())
    }
}

/// `report.docx` -> `report (conflict my-mac 2026-12-10 1030).docx`
pub fn conflict_name(rel: &str, host: &str, now: u64) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), rel),
    };
    let stamp = crate::fmt::utc(now).replace(':', "");
    let tag = format!(" (conflict {host} {stamp})");
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{dir}{stem}{tag}.{ext}"),
        _ => format!("{dir}{name}{tag}"),
    }
}

pub fn describe(a: &SyncAction) -> String {
    match a {
        SyncAction::LocalRename { from, to } => format!("local   mv {from} -> {to}"),
        SyncAction::RemoteRename { from, to, .. } => format!("server  mv {from} -> {to}"),
        SyncAction::LocalMkdir { entry } => format!("local   mkdir {}/", entry.rel),
        SyncAction::RemoteMkdir { rel } => format!("server  mkdir {rel}/"),
        SyncAction::Download { entry, reason } => {
            format!("get     {}  ({}, {reason})", entry.rel, crate::fmt::size(entry.size))
        }
        SyncAction::Upload { rel, reason, .. } => format!("put     {rel}  ({reason})"),
        SyncAction::Conflict { entry, policy } => format!("CONFLICT {}  (both changed; policy {policy:?})", entry.rel),
        SyncAction::Adopt { entry } => format!("same    {}", entry.rel),
        SyncAction::LocalTrash { rel, reason } => format!("local   trash {rel}  ({reason})"),
        SyncAction::RemoteRemove {
            rel, reason, is_dir, ..
        } => {
            format!(
                "server  rm {rel}{}  ({reason}; to the Drive recycle bin)",
                if *is_dir { "/" } else { "" }
            )
        }
        SyncAction::Forget { rel } => format!("forget  {rel}"),
    }
}

/// Paths for which no state is kept are found by content: used by `plan_sync`.
pub fn content_oracle<'a>(dest: &'a Path) -> impl Fn(&str, &RemoteEntry) -> bool + 'a {
    let cache: std::cell::RefCell<HashMap<String, String>> = Default::default();
    move |rel, re| {
        if re.is_dir {
            return false;
        }
        let Some(l) = mirror::local_info(dest, rel) else {
            return false;
        };
        if l.size != re.size {
            return false;
        }
        let h = cache
            .borrow_mut()
            .entry(rel.to_owned())
            .or_insert_with(|| mirror::md4_file(&dest.join(rel)).unwrap_or_default())
            .clone();
        !h.is_empty() && h == re.hash
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn filters_match_paths_and_names() {
        let f = Filter {
            exclude: vec![
                "Photos/2019".into(),
                "*.mov".into(),
                "node_modules".into(),
                "Archive/*/raw".into(),
                "/Music".into(),
            ],
            max_size: Some(100),
            ..Default::default()
        };
        assert!(f.excluded("Photos/2019"));
        assert!(f.excluded("Photos/2019/a.jpg"));
        assert!(!f.excluded("Photos/2019x/a.jpg"));
        assert!(!f.excluded("Photos/2020/a.jpg"));
        assert!(f.excluded("Videos/clip.mov"));
        assert!(f.excluded("src/node_modules/x/y.js"));
        assert!(f.excluded("Archive/2001/raw/img.cr2"));
        assert!(!f.excluded("Archive/2001/jpg/img.jpg"));
        assert!(f.excluded("Music/a.mp3") && f.excluded("Music"));
        assert!(!f.excluded("Old/Music/a.mp3"), "a leading / anchors at the root");
        assert!(f.skips("big.bin", false, 101));
        assert!(!f.skips("big", true, 101));
        assert!(!f.skips("small.bin", false, 100));
        assert!(glob("a*b?c", "aXXbYc") && !glob("a*b?c", "aXXbc") && glob("*", ""));
    }

    #[test]
    fn direction_and_keep_remote() {
        let up = SyncAction::Upload {
            rel: "a".into(),
            base_sync_id: 0,
            reason: "new locally",
        };
        let rm = SyncAction::RemoteRemove {
            rel: "a".into(),
            sync_id: 1,
            max_id: 1,
            is_dir: false,
            reason: "x",
        };
        let trash = SyncAction::LocalTrash {
            rel: "a".into(),
            reason: "x",
        };
        let down = Filter {
            direction: Direction::DownloadOnly,
            ..Default::default()
        };
        assert!(!down.allows(&up) && !down.allows(&rm) && down.allows(&trash));
        let upo = Filter {
            direction: Direction::UploadOnly,
            ..Default::default()
        };
        assert!(upo.allows(&up) && upo.allows(&rm) && !upo.allows(&trash));
        let keep = Filter {
            keep_remote: true,
            ..Default::default()
        };
        assert!(keep.allows(&up) && !keep.allows(&rm) && keep.allows(&trash));
        assert!(Filter::default().is_empty());
    }

    #[test]
    fn schedules() {
        assert_eq!(
            Schedule::parse("daily@02:30"),
            Ok(Schedule::Daily { hour: 2, minute: 30 })
        );
        assert_eq!(Schedule::parse("hourly"), Ok(Schedule::Hourly));
        assert_eq!(Schedule::parse("continuous"), Ok(Schedule::Continuous));
        assert!(Schedule::parse("daily@25:00").is_err() && Schedule::parse("weekly").is_err());
        assert_eq!(Schedule::Daily { hour: 2, minute: 30 }.arg(), "daily@02:30");
        // 2026-12-11 10:15 UTC = 1796984100; at UTC+1 it is 11:15 local.
        let now = 1_796_984_100;
        assert_eq!(Schedule::Hourly.next_after(now, 3600), Some(now + 45 * 60));
        // daily@02:30 local (UTC+1) -> tomorrow 01:30 UTC
        assert_eq!(
            Schedule::Daily { hour: 2, minute: 30 }.next_after(now, 3600),
            Some(1_797_039_000)
        );
        // daily@12:00 local -> today 11:00 UTC
        assert_eq!(
            Schedule::Daily { hour: 12, minute: 0 }.next_after(now, 3600),
            Some(1_796_986_800)
        );
        assert_eq!(Schedule::Continuous.next_after(now, 0), None);
    }

    #[test]
    fn backup_keeps_local_wins_conflicts() {
        let e = RemoteEntry {
            rel: "a".into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            hash: String::new(),
            file_id: "1".into(),
            sync_id: 1,
            max_id: 1,
        };
        let up = Filter {
            direction: Direction::UploadOnly,
            keep_remote: true,
            ..Default::default()
        };
        assert!(up.allows(&SyncAction::Conflict {
            entry: e.clone(),
            policy: ConflictPolicy::Local
        }));
        assert!(!up.allows(&SyncAction::Conflict {
            entry: e,
            policy: ConflictPolicy::KeepBoth
        }));
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("500"), Ok(500));
        assert_eq!(parse_size("2k"), Ok(2048));
        assert_eq!(parse_size("1.5M"), Ok(1_572_864));
        assert_eq!(parse_size("2GB"), Ok(2 << 30));
        assert_eq!(parse_size("1GiB"), Ok(1 << 30));
        assert!(parse_size("3 parsecs").is_err());
    }

    use super::*;

    fn rf(rel: &str, id: &str, sid: u64, hash: &str, size: u64) -> RemoteEntry {
        RemoteEntry {
            rel: rel.into(),
            is_dir: false,
            size,
            mtime: 100,
            hash: hash.into(),
            file_id: id.into(),
            sync_id: sid,
            max_id: sid,
        }
    }
    fn rd(rel: &str, id: &str, sid: u64, max: u64) -> RemoteEntry {
        RemoteEntry {
            rel: rel.into(),
            is_dir: true,
            size: 0,
            mtime: 100,
            hash: String::new(),
            file_id: id.into(),
            sync_id: sid,
            max_id: max,
        }
    }
    fn lf(rel: &str, size: u64, mtime: u64, inode: u64) -> LocalEntry {
        LocalEntry {
            rel: rel.into(),
            is_dir: false,
            size,
            mtime,
            inode,
        }
    }
    fn ld(rel: &str, inode: u64) -> LocalEntry {
        LocalEntry {
            rel: rel.into(),
            is_dir: true,
            size: 0,
            mtime: 0,
            inode,
        }
    }
    /// Base row as if `r` and `l` were synced.
    fn base(r: &RemoteEntry, l: &LocalEntry) -> (String, StateRow) {
        (
            r.rel.clone(),
            StateRow {
                rel: r.rel.clone(),
                file_id: r.file_id.clone(),
                is_dir: r.is_dir,
                size: r.size,
                mtime: r.mtime,
                hash: r.hash.clone(),
                sync_id: r.sync_id,
                local_size: if r.is_dir { 0 } else { l.size },
                local_mtime: if r.is_dir { 0 } else { l.mtime },
                max_id: r.max_id,
                local_inode: l.inode,
            },
        )
    }
    fn run(r: &[RemoteEntry], l: &[LocalEntry], b: &[(String, StateRow)], same: bool) -> Vec<String> {
        let b: BTreeMap<_, _> = b.iter().cloned().collect();
        let p = plan_sync(r, l, &b, ConflictPolicy::KeepBoth, &BTreeSet::new(), &|_, _| same);
        p.actions
            .iter()
            .map(describe)
            .filter(|s| !s.starts_with("same") && !s.starts_with("forget"))
            .collect()
    }

    #[test]
    fn first_sync_merges_both_sides() {
        let r = [rd("d", "D", 1, 2), rf("d/a", "A", 2, "h", 5)];
        let l = [lf("b", 3, 50, 9)];
        assert_eq!(
            run(&r, &l, &[], false),
            [
                "put     b  (new locally)",
                "local   mkdir d/",
                "get     d/a  (5B, new on server)"
            ]
        );
    }

    /// `drop_case_twins`, then the plan: (left alone, actions).
    fn run_ci(r: &[RemoteEntry], l: &[LocalEntry], b: &[(String, StateRow)]) -> (Vec<String>, Vec<String>) {
        let map: BTreeMap<_, _> = b.iter().cloned().collect();
        let (mut r, mut l) = (r.to_vec(), l.to_vec());
        let left = drop_case_twins(&mut r, &mut l, &map);
        (left, run(&r, &l, b, false))
    }

    #[test]
    fn names_differing_only_in_case_never_delete_anything() {
        let (upper, lower) = (rf("A.txt", "11", 2, "h1", 5), rf("a.txt", "9", 3, "h2", 6));
        // First sync: the oldest is fetched, the other left alone.
        let (left, acts) = run_ci(&[upper.clone(), lower.clone()], &[], &[]);
        assert_eq!(left, ["A.txt"]);
        assert_eq!(acts, ["get     a.txt  (6B, new on server)"]);
        // Later passes: whichever is here stays, and nothing is removed on the NAS.
        for (mine, other) in [(&upper, &lower), (&lower, &upper)] {
            let l = lf(&mine.rel, mine.size, 50, 7);
            let (left, acts) = run_ci(
                &[upper.clone(), lower.clone()],
                std::slice::from_ref(&l),
                &[base(mine, &l)],
            );
            assert_eq!(left, [other.rel.as_str()]);
            assert!(acts.is_empty(), "{acts:?}");
        }
        // State left by a version without this check: both recorded, one on disk.
        let l = lf("a.txt", 6, 50, 7);
        let b = [base(&upper, &lf("A.txt", 5, 50, 6)), base(&lower, &l)];
        let (_, acts) = run_ci(&[upper.clone(), lower.clone()], &[l], &b);
        assert!(acts.is_empty(), "{acts:?}");
    }

    #[test]
    fn case_twins_folders_and_unrelated_local_names() {
        let r = [
            rd("Docs", "5", 1, 1),
            rf("Docs/x", "6", 2, "h", 1),
            rd("docs", "7", 3, 3),
            rf("docs/y", "8", 4, "h", 1),
        ];
        let (left, acts) = run_ci(&r, &[], &[]);
        assert_eq!(left, ["docs"]);
        assert_eq!(acts, ["local   mkdir Docs/", "get     Docs/x  (1B, new on server)"]);
        // A different file here with that name in another case: both sides are left alone.
        let (left, acts) = run_ci(&[rf("README", "5", 1, "h", 1)], &[lf("readme", 3, 50, 7)], &[]);
        assert_eq!(left, ["README", "readme"]);
        assert!(acts.is_empty(), "{acts:?}");
    }

    #[test]
    fn changing_only_the_case_is_a_rename() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        let (left, acts) = run_ci(&[rf("A", "A", 3, "h", 5)], std::slice::from_ref(&l), &b);
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(acts, ["local   mv a -> A"]);
        let (left, acts) = run_ci(std::slice::from_ref(&r), &[lf("A", 5, 50, 9)], &b);
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(acts, ["server  mv a -> A"]);
    }

    #[test]
    fn identical_files_are_adopted_not_copied() {
        let r = [rf("a", "A", 2, "h", 5)];
        let l = [lf("a", 5, 50, 9)];
        assert!(run(&r, &l, &[], true).is_empty());
        assert_eq!(run(&r, &l, &[], false), ["CONFLICT a  (both changed; policy KeepBoth)"]);
    }

    #[test]
    fn nothing_changed_nothing_to_do() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        assert!(
            run(
                std::slice::from_ref(&r),
                std::slice::from_ref(&l),
                &[base(&r, &l)],
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn one_sided_changes_are_copied() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        // server edit
        assert_eq!(
            run(&[rf("a", "A", 3, "h2", 6)], std::slice::from_ref(&l), &b, false),
            ["get     a  (6B, changed on server)"]
        );
        // local edit
        assert_eq!(
            run(std::slice::from_ref(&r), &[lf("a", 7, 60, 9)], &b, false),
            ["put     a  (changed locally)"]
        );
    }

    #[test]
    fn deletions_propagate_but_never_beat_an_edit() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        assert_eq!(
            run(&[], std::slice::from_ref(&l), &b, false),
            ["local   trash a  (deleted on server)"]
        );
        assert_eq!(
            run(std::slice::from_ref(&r), &[], &b, false),
            ["server  rm a  (deleted locally; to the Drive recycle bin)"]
        );
        // deleted on server, edited locally -> re-upload
        assert_eq!(
            run(&[], &[lf("a", 9, 70, 9)], &b, false),
            ["put     a  (edited locally, deleted on server: kept)"]
        );
        // deleted locally, edited on server -> download again
        assert_eq!(
            run(&[rf("a", "A", 3, "h2", 6)], &[], &b, false),
            ["get     a  (6B, edited on server, deleted locally: kept)"]
        );
        // both deleted -> just forgotten
        assert!(run(&[], &[], &b, false).is_empty());
    }

    #[test]
    fn both_edited_is_a_conflict_unless_identical() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        let (r2, l2) = (rf("a", "A", 3, "h2", 6), lf("a", 6, 60, 9));
        assert_eq!(
            run(std::slice::from_ref(&r2), std::slice::from_ref(&l2), &b, false),
            ["CONFLICT a  (both changed; policy KeepBoth)"]
        );
        assert!(run(&[r2], &[l2], &b, true).is_empty());
    }

    #[test]
    fn folder_deletes_collapse_to_the_top_folder() {
        let (d, a, c) = (rd("d", "D", 1, 3), rf("d/a", "A", 2, "h", 5), rf("d/c", "C", 3, "h", 5));
        let (ld_, la, lc) = (ld("d", 1), lf("d/a", 5, 50, 2), lf("d/c", 5, 50, 3));
        let b = [base(&d, &ld_), base(&a, &la), base(&c, &lc)];
        assert_eq!(
            run(&[d.clone(), a.clone(), c.clone()], &[], &b, false),
            ["server  rm d/  (deleted locally; to the Drive recycle bin)"]
        );
        assert_eq!(
            run(&[], &[ld_.clone(), la.clone(), lc.clone()], &b, false),
            ["local   trash d  (deleted on server)"]
        );
    }

    #[test]
    fn deleted_folder_with_news_on_the_other_side_is_kept() {
        let (d, a) = (rd("d", "D", 1, 2), rf("d/a", "A", 2, "h", 5));
        let (ld_, la) = (ld("d", 1), lf("d/a", 5, 50, 2));
        let b = [base(&d, &ld_), base(&a, &la)];
        // server deleted d, but d/a was edited locally: recreate d on the server and upload d/a
        let got = run(&[], &[ld_.clone(), lf("d/a", 8, 80, 2)], &b, false);
        assert_eq!(
            got,
            [
                "server  mkdir d/",
                "put     d/a  (edited locally, deleted on server: kept)"
            ]
        );
        // locally deleted d, but a new file appeared in it on the server: keep d locally
        let got = run(
            &[rd("d", "D", 1, 4), a.clone(), rf("d/n", "N", 4, "h", 1)],
            &[],
            &b,
            false,
        );
        // (d/a, unchanged on the server and deleted locally, is still removed)
        assert_eq!(
            got,
            [
                "local   mkdir d/",
                "get     d/n  (1B, new on server)",
                "server  rm d/a  (deleted locally; to the Drive recycle bin)"
            ]
        );
    }

    #[test]
    fn server_rename_is_applied_locally() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        assert_eq!(
            run(&[rf("b", "A", 3, "h", 5)], std::slice::from_ref(&l), &b, false),
            ["local   mv a -> b"]
        );
    }

    #[test]
    fn server_folder_rename_carries_its_contents() {
        let (d, a) = (rd("d", "D", 1, 2), rf("d/a", "A", 2, "h", 5));
        let (ld_, la) = (ld("d", 1), lf("d/a", 5, 50, 2));
        let b = [base(&d, &ld_), base(&a, &la)];
        let got = run(
            &[rd("e", "D", 3, 3), rf("e/a", "A", 2, "h", 5)],
            &[ld_.clone(), la.clone()],
            &b,
            false,
        );
        assert_eq!(got, ["local   mv d -> e"]);
    }

    #[test]
    fn local_rename_is_applied_on_the_server() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b = [base(&r, &l)];
        assert_eq!(
            run(std::slice::from_ref(&r), &[lf("b", 5, 50, 9)], &b, false),
            ["server  mv a -> b"]
        );
        // renamed AND edited: not a plain rename -> delete + upload
        let got = run(std::slice::from_ref(&r), &[lf("b", 6, 60, 9)], &b, false);
        assert_eq!(
            got,
            [
                "put     b  (new locally)",
                "server  rm a  (deleted locally; to the Drive recycle bin)"
            ]
        );
    }

    #[test]
    fn files_being_written_are_left_alone() {
        let (r, l) = (rf("a", "A", 2, "h", 5), lf("a", 5, 50, 9));
        let b: BTreeMap<_, _> = [base(&r, &l)].into_iter().collect();
        let p = plan_sync(
            &[r],
            &[lf("a", 99, 99, 9)],
            &b,
            ConflictPolicy::KeepBoth,
            &BTreeSet::from(["a".to_string()]),
            &|_, _| false,
        );
        assert!(p.actions.is_empty());
        assert_eq!(p.deferred, ["a"]);
    }

    #[test]
    fn ignored_names() {
        for n in [
            ".DS_Store",
            "._x",
            "~$doc.docx",
            ".~lock.a.odt#",
            "a.tmp",
            "x.part",
            ".sdrive",
            ".trash",
            "Icon\r",
            "f.docx.sb-12-ab",
        ] {
            assert!(ignored(n), "{n}");
        }
        for n in ["a.txt", ".bashrc", "notes.md"] {
            assert!(!ignored(n), "{n}");
        }
    }

    #[test]
    fn conflict_names() {
        assert_eq!(
            conflict_name("a/report.docx", "mac", 0),
            "a/report (conflict mac -).docx"
        );
        assert_eq!(
            conflict_name("README", "mac", 1_796_165_317),
            "README (conflict mac 2026-12-01 2248)"
        );
        assert_eq!(conflict_name(".bashrc", "mac", 0), ".bashrc (conflict mac -)");
    }
}
