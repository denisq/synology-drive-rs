//! "Recent changes": what the syncs actually did, file by file, in plain words.
//!
//! Every applied change is stored in the pair's state database (`recent` table, newest 200, see
//! `StateDb::add_recent`) as the line the sync prints (`get     Books/a.txt  (140K, new on
//! server)`). This module turns those lines into [`Change`]s for the CLI (`sdrive recent`), the
//! desktop app and its menu-bar icon.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// NAS -> this computer.
    Downloaded,
    /// This computer -> NAS.
    Uploaded,
    /// Renamed/moved here because it was moved on the NAS.
    MovedHere,
    /// Renamed/moved on the NAS because it was moved here.
    MovedOnNas,
    /// Deleted on the NAS: the local copy went to `.trash`.
    Trashed,
    /// Deleted here: the NAS copy went to the Drive recycle bin.
    RemovedOnNas,
    FolderCreatedHere,
    FolderCreatedOnNas,
    /// Both sides changed the file: both versions kept.
    Conflict,
}

impl Kind {
    pub fn arrow(self) -> &'static str {
        match self {
            Kind::Downloaded | Kind::MovedHere | Kind::FolderCreatedHere | Kind::Trashed => "↓",
            Kind::Uploaded | Kind::MovedOnNas | Kind::FolderCreatedOnNas | Kind::RemovedOnNas => "↑",
            Kind::Conflict => "⚠",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Downloaded => "Downloaded",
            Kind::Uploaded => "Uploaded",
            Kind::MovedHere => "Moved (as on the NAS)",
            Kind::MovedOnNas => "Moved on the NAS",
            Kind::Trashed => "Deleted on the NAS (local copy in .trash)",
            Kind::RemovedOnNas => "Deleted on the NAS (in the recycle bin)",
            Kind::FolderCreatedHere => "Folder created",
            Kind::FolderCreatedOnNas => "Folder created on the NAS",
            Kind::Conflict => "Conflict: both versions kept",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// Unix time.
    pub ts: u64,
    pub kind: Kind,
    /// Path inside the pair (after a move: the new path).
    pub path: String,
    /// Previous path of a move.
    pub from: Option<String>,
    /// Size and reason, e.g. "140K, new on server".
    pub detail: String,
    /// The pair's local folder.
    pub local: PathBuf,
}

impl Change {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// Folder of the item inside the pair ("" for the root).
    pub fn folder(&self) -> &str {
        self.path.rsplit_once('/').map(|x| x.0).unwrap_or("")
    }

    /// Where the item is now on this computer (None when it is gone from the folder).
    pub fn local_path(&self) -> Option<PathBuf> {
        match self.kind {
            Kind::Trashed | Kind::RemovedOnNas => None,
            _ => Some(self.local.join(&self.path)),
        }
    }
}

/// Where to show `changes[i]` in Finder now: its path after the later moves recorded in
/// `changes` (newest first), else the nearest folder of it that still exists (inside the pair).
pub fn locate(changes: &[Change], i: usize) -> Option<PathBuf> {
    let c = changes.get(i)?;
    let mut rel = c.path.clone();
    // Newer changes come first in the list: replay them oldest to newest.
    for later in changes[..i].iter().rev() {
        if later.local != c.local {
            continue;
        }
        if let Some(from) = &later.from {
            if rel == *from {
                rel = later.path.clone();
            } else if let Some(rest) = rel.strip_prefix(&format!("{from}/")) {
                rel = format!("{}/{rest}", later.path);
            }
        }
    }
    let mut p = c.local.join(&rel);
    loop {
        if p.exists() {
            return Some(p);
        }
        if !p.pop() || !p.starts_with(&c.local) {
            return None;
        }
    }
}

/// One stored line -> a change (None for lines that are not changes).
pub fn parse(ts: u64, line: &str, local: &Path) -> Option<Change> {
    let (verb, rest) = line.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (kind, body) = match verb {
        "get" => (Kind::Downloaded, rest),
        "put" => (Kind::Uploaded, rest),
        "trash" => (Kind::Trashed, rest),
        "move" => (Kind::MovedHere, rest),
        "mkdir" => (Kind::FolderCreatedHere, rest),
        "server" => {
            let (op, body) = rest.split_once(' ')?;
            let kind = match op {
                "mv" => Kind::MovedOnNas,
                "mkdir" => Kind::FolderCreatedOnNas,
                "rm" => Kind::RemovedOnNas,
                _ => return None,
            };
            (kind, body)
        }
        "CONFLICT" => {
            let (path, why) = rest.split_once(": ").unwrap_or((rest, ""));
            return Some(Change {
                ts,
                kind: Kind::Conflict,
                path: path.to_owned(),
                from: None,
                detail: why.to_owned(),
                local: local.to_owned(),
            });
        }
        _ => return None,
    };
    let (main, detail) = match body.split_once("  (") {
        Some((m, d)) => (m, d.trim_end_matches(')')),
        None => (body, ""),
    };
    let (from, path) = match main.split_once(" -> ") {
        Some((f, t)) => (Some(f.trim_end_matches('/').to_owned()), t),
        None => (None, main),
    };
    Some(Change {
        ts,
        kind,
        path: path.trim_end_matches('/').to_owned(),
        from,
        detail: detail.to_owned(),
        local: local.to_owned(),
    })
}

/// The newest `limit` changes of one pair, read without writing to its database.
pub fn read(local: &Path, limit: usize) -> Vec<Change> {
    let db = local.join(crate::mirror::STATE_DIR).join("state.sqlite");
    let Ok(c) = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let Ok(mut st) = c.prepare("SELECT ts, line FROM recent ORDER BY ts DESC, rowid DESC LIMIT ?1") else {
        return Vec::new();
    };
    st.query_map([limit as i64], |r| {
        Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))
    })
    .map(|rows| {
        rows.filter_map(|r| r.ok())
            .filter_map(|(ts, line)| parse(ts, &line, local))
            .collect()
    })
    .unwrap_or_default()
}

/// The newest `limit` changes across several pairs, newest first.
pub fn read_all<'a>(locals: impl IntoIterator<Item = &'a Path>, limit: usize) -> Vec<Change> {
    let mut all: Vec<Change> = locals.into_iter().flat_map(|l| read(l, limit)).collect();
    all.sort_by_key(|c| std::cmp::Reverse(c.ts));
    all.truncate(limit);
    all
}

/// `2026-12-10 23:25 UTC` -> unix time.
fn parse_utc(s: &str) -> Option<u64> {
    let s = s.trim().trim_end_matches(" UTC");
    let (date, time) = s.split_once(' ')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(':').map(|x| x.parse::<i64>());
    let (hh, mm) = (t.next()?.ok()?, t.next()?.ok()?);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60).ok()
}

/// Rebuild history from an agent log written before the `recent` table existed: per-file lines
/// take the time of the `[… UTC] sync: …` summary that follows them. Oldest first.
pub fn from_log(log: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for line in log.lines() {
        if let Some(rest) = line.strip_prefix('[')
            && let Some((stamp, msg)) = rest.split_once("] ")
        {
            if (msg.starts_with("sync:") || msg.starts_with("done:"))
                && let Some(ts) = parse_utc(stamp)
            {
                out.extend(pending.drain(..).map(|l| (ts, l)));
            }
            pending.clear();
            continue;
        }
        if parse(0, line, Path::new("")).is_some() {
            pending.push(line.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn history_from_log() {
        let log = "[2026-12-10 16:09 UTC] watching a <-> b\n\
                   get     x.pdf  (140K, new on server)\n\
                   wait    y  (still being written)\n\
                   [2026-12-10 23:25 UTC] sync: 1 down, 0 up\n\
                   put     lost.txt  (new locally)\n\
                   [2026-12-10 23:28 UTC] error: broken pipe\n";
        let h = from_log(log);
        assert_eq!(
            h,
            vec![(
                super::parse_utc("2026-12-10 23:25 UTC").unwrap(),
                "get     x.pdf  (140K, new on server)".to_owned()
            )]
        );
        assert_eq!(super::parse_utc("1970-01-02 00:01 UTC"), Some(86_460));
        assert_eq!(super::parse_utc("2000-03-01 00:00 UTC"), Some(951_868_800));
    }

    use super::*;

    fn p(line: &str) -> Change {
        parse(1, line, Path::new("/L")).unwrap()
    }

    #[test]
    fn follows_later_moves_then_falls_back_to_a_folder() {
        let dir = std::env::temp_dir().join(format!("sdrive-recent-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b/new.txt"), "x").unwrap();
        let ch = |ts, line: &str| parse(ts, line, &dir).unwrap();
        // newest first
        let list = vec![
            ch(3, "server  rm gone.txt  (deleted locally; in the Drive recycle bin)"),
            ch(2, "move    a/old.txt -> b/new.txt"),
            ch(1, "get     a/old.txt  (1B, new on server)"),
            ch(0, "put     b/missing.txt  (new locally)"),
        ];
        assert_eq!(locate(&list, 2), Some(dir.join("b/new.txt")), "follows the rename");
        assert_eq!(locate(&list, 3), Some(dir.join("b")), "nearest existing folder");
        assert_eq!(locate(&list, 0), Some(dir.clone()), "a deleted file shows its folder");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_become_changes() {
        let c = p("get     Books/a.txt  (140K, new on server)");
        assert_eq!(
            (c.kind, c.path.as_str(), c.detail.as_str()),
            (Kind::Downloaded, "Books/a.txt", "140K, new on server")
        );
        assert_eq!((c.name(), c.folder()), ("a.txt", "Books"));
        assert_eq!(c.local_path(), Some(PathBuf::from("/L/Books/a.txt")));
        assert_eq!(p("put     b.txt  (new locally)").kind, Kind::Uploaded);
        let m = p("move    a/x -> b/y");
        assert_eq!(
            (m.kind, m.from.as_deref(), m.path.as_str()),
            (Kind::MovedHere, Some("a/x"), "b/y")
        );
        let s = p("server  mv a -> c/d");
        assert_eq!((s.kind, s.path.as_str()), (Kind::MovedOnNas, "c/d"));
        let r = p("server  rm old/  (deleted locally; in the Drive recycle bin)");
        assert_eq!(
            (r.kind, r.path.as_str(), r.local_path()),
            (Kind::RemovedOnNas, "old", None)
        );
        assert_eq!(p("mkdir   new/").path, "new");
        assert_eq!(p("server  mkdir n/").kind, Kind::FolderCreatedOnNas);
        let x = p("CONFLICT n.txt: both changed; local copy kept as n (conflict).txt");
        assert_eq!((x.kind, x.path.as_str()), (Kind::Conflict, "n.txt"));
        assert!(parse(1, "skip    (gone on the server since this event)", Path::new("/L")).is_none());
    }
}
