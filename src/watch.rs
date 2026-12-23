//! Change notifications for `sync --watch`: local file-system events (FSEvents on macOS, inotify on
//! Linux, through the `notify` crate) and the server's long poll. Both only *wake up* the sync
//! loop; the sync pass itself still compares everything, so a missed event costs at most one
//! safety interval, never data.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::{RecursiveMode, Watcher};

use crate::client::Client;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Local,
    Remote,
}

/// Paths inside the mirror's own folders never wake the loop (our own state writes would
/// otherwise trigger passes forever).
/// `sdrive service sync` writes `.sdrive/<WAKE_FILE>`; the watcher turns it into a full pass.
pub const WAKE_FILE: &str = "wake";

fn is_wake_file(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n == WAKE_FILE)
        && p.parent()
            .and_then(|d| d.file_name())
            .is_some_and(|n| n == crate::mirror::STATE_DIR)
}

pub fn relevant(root: &Path, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(root) else { return true };
    let first = rel
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    // `None`: an event about the root folder itself (inotify and FSEvents report one when the
    // folder's own metadata changes); real content changes always carry their own path.
    !matches!(
        first.as_deref(),
        None | Some(crate::mirror::STATE_DIR | crate::mirror::TRASH_DIR)
    )
}

/// Watch `root` recursively. Keep the returned watcher alive for as long as events are wanted.
pub fn watch_local(root: &Path, tx: Sender<Wake>) -> Result<notify::RecommendedWatcher> {
    // FSEvents reports canonical paths (/private/var/... for /var/...), so compare against that.
    let canon: PathBuf = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root2 = root.to_path_buf();
    let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            if ev.paths.iter().any(|p| is_wake_file(p)) {
                let _ = tx.send(Wake::Remote);
            } else if ev.paths.iter().any(|p| relevant(&canon, p) && relevant(&root2, p)) {
                let _ = tx.send(Wake::Local);
            }
        }
    })?;
    w.watch(root, RecursiveMode::Recursive)?;
    Ok(w)
}

/// Long-poll the server on a dedicated connection; send `Wake::Remote` when the view changes.
/// Runs until the receiver is gone. Errors back off (5 s to 1 min) and reconnect.
pub fn spawn_remote(mut client: Client, remote: String, view_id: u64, tx: Sender<Wake>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut backoff = Duration::from_secs(5);
        let mut had_error = false;
        loop {
            let res = (|| -> Result<bool> {
                let head = client.journal_head(&remote)?;
                // 60 s polls: a dead connection (sleep, Wi-Fi change) is noticed within ~90 s.
                client.long_poll(view_id, head + 1, 60)
            })();
            match res {
                Ok(changed) => {
                    backoff = Duration::from_secs(5);
                    // After an outage (sleep, network change) changes may have been missed while
                    // we were not polling: ask for a full pass as soon as we are back.
                    if (changed || had_error) && tx.send(Wake::Remote).is_err() {
                        return;
                    }
                    had_error = false;
                }
                Err(e) => {
                    // A poll that outlived the read timeout: normal, poll again (the error type
                    // wrapping the io::Error varies, so look at the message too).
                    let text = format!("{e:#}");
                    let timed_out = e.chain().any(|c| {
                        c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                            matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                        })
                    }) || text.contains("os error 35")
                        || text.contains("os error 60)")
                        || text.contains("os error 10060)")
                        || text.contains("Resource temporarily unavailable")
                        || text.contains("timed out");
                    if !timed_out {
                        had_error = true;
                        eprintln!("long poll: {e:#}; retrying in {}s", backoff.as_secs());
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                    let _ = client.reconnect();
                }
            }
        }
    })
}

/// Block until something wakes us or `timeout` passes, then let a burst of events settle
/// (until `quiet` passes without new events, at most 10 s). Returns what woke us.
pub fn wait(rx: &Receiver<Wake>, timeout: Duration, quiet: Duration) -> Vec<Wake> {
    let mut got = Vec::new();
    match rx.recv_timeout(timeout) {
        Ok(w) => got.push(w),
        Err(RecvTimeoutError::Timeout) => return got,
        Err(RecvTimeoutError::Disconnected) => {
            std::thread::sleep(timeout);
            return got;
        }
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        match rx.recv_timeout(quiet) {
            Ok(w) => {
                if !got.contains(&w) {
                    got.push(w);
                }
            }
            Err(_) => break,
        }
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn own_folders_are_ignored() {
        let root = Path::new("/x/sync");
        assert!(relevant(root, Path::new("/x/sync/a.txt")));
        assert!(relevant(root, Path::new("/x/sync/docs/b.txt")));
        assert!(!relevant(root, Path::new("/x/sync/.sdrive/state.sqlite-wal")));
        assert!(!relevant(root, Path::new("/x/sync/.trash/run/a.txt")));
        assert!(
            relevant(root, Path::new("/x/sync/docs/.trash")),
            "only top-level names are reserved"
        );
        assert!(!relevant(root, Path::new("/x/sync")), "the root folder itself");
    }

    #[test]
    fn wait_times_out_and_coalesces_bursts() {
        let (tx, rx) = channel();
        let t = Instant::now();
        assert!(wait(&rx, Duration::from_millis(50), Duration::from_millis(20)).is_empty());
        assert!(t.elapsed() >= Duration::from_millis(50));
        for _ in 0..20 {
            tx.send(Wake::Local).unwrap();
        }
        tx.send(Wake::Remote).unwrap();
        let got = wait(&rx, Duration::from_millis(50), Duration::from_millis(20));
        assert_eq!(got, vec![Wake::Local, Wake::Remote]);
    }

    #[test]
    fn local_events_arrive() {
        let dir = std::env::temp_dir().join(format!("sdrive-watch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".sdrive")).unwrap();
        let (tx, rx) = channel();
        let _w = watch_local(&dir, tx).unwrap();
        // Let start-up events (the folders created just above) arrive and drain them.
        let _ = wait(&rx, Duration::from_millis(800), Duration::from_millis(300));
        std::fs::write(dir.join(".sdrive/ignored"), "x").unwrap();
        assert!(
            wait(&rx, Duration::from_millis(1500), Duration::from_millis(200)).is_empty(),
            "own folder"
        );
        std::fs::write(dir.join("hello.txt"), "x").unwrap();
        assert_eq!(
            wait(&rx, Duration::from_secs(5), Duration::from_millis(200)),
            vec![Wake::Local]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
