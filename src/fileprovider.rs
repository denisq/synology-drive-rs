//! On-demand files (macOS File Provider): the server side.
//!
//! The File Provider extension inside `SDrive.app` is sandboxed and thin. It asks this server,
//! run by the sdrive agent (`sdrive ondemand serve`), for what Finder needs. The server talks to
//! the NAS with the ordinary client, so the extension never opens a connection to the NAS itself
//! (that is what macOS's Local Network privacy blocks in the official client).
//!
//! Transport: TCP on 127.0.0.1 (loopback is not subject to Local Network privacy), one request
//! per connection. The extension learns the port and a secret token from its domain's
//! `userInfo`, set when the domain is added. Request: one JSON line
//! `{"token": "…", "op": "…", "id": "…", "since": N}`. Reply: one JSON line, `{"ok": true, …}` or
//! `{"ok": false, "error": "…", "missing": bool}`; `fetch` then streams `size` raw bytes.
//!
//! | op        | reply                                                                        |
//! |-----------|------------------------------------------------------------------------------|
//! | `item`    | `item`: one item                                                             |
//! | `list`    | `items`: the children of a folder                                            |
//! | `fetch`   | `item`, `size`, then the file's bytes                                        |
//! | `anchor`  | `anchor`: the journal head of the shared folder                              |
//! | `changes` | `updated`: items, `deleted`: ids, `anchor`, `expired` (too far behind)       |
//! | `pin`     | `ids`, `offline`: keep downloaded (Make Available Offline) or online only      |
//! | `materialized` | `ids`: what macOS has on disk now (for the "available offline" badge)    |
//! | `ui`      | `kind` (`link`/`versions`), `id`: open that window in SDrive.app              |
//!
//! Anchors are `"<journal head>.<local seq>"`: the NAS journal plus this server's own changes
//! (pins, downloads) that alter how items look in Finder.
//! Items are identified by Drive `file_id`; the shared folder itself is `root`. Every id is
//! checked to lie inside the shared folder before anything is returned.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::client::{Client, Node};
use crate::mirror::view_relative;

pub const ROOT: &str = "root";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: u64,
    /// Changes whenever the content or metadata changes (Drive sync id).
    pub version: u64,
    /// Inside a write root: Finder may create, edit, rename and delete it.
    pub writable: bool,
    /// NSFileProviderContentPolicy: 0 inherit, 1 download when opened, 3 keep downloaded.
    pub policy: u8,
    /// Kept downloaded (itself or a folder above it is available offline).
    pub pinned: bool,
    /// On this Mac now (as macOS last reported).
    pub downloaded: bool,
    /// Metadata version: changes when the look in Finder changes, not the content.
    pub meta: String,
}

/// Local state of one on-demand folder: offline/online-only choices and what is on disk.
#[derive(Debug, Default, Serialize, serde::Deserialize)]
struct LocalState {
    /// file id -> "offline" | "online" (explicit choices; children inherit).
    #[serde(default)]
    policies: HashMap<String, String>,
    /// Ids macOS has materialized.
    #[serde(default)]
    materialized: std::collections::HashSet<String>,
    /// Local change counter, and the counter value at which each id last changed.
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    touched: HashMap<String, u64>,
}

/// One shared NAS folder, as seen through the File Provider.
pub struct Share {
    client: Mutex<Client>,
    /// Drive path of the shared folder (`/mydrive/Documents`).
    remote: String,
    /// Same, relative to its view (`Documents`), as node paths come back (`/Documents/a.txt`).
    root_rel: String,
    /// Shown as the root's name.
    name: String,
    /// View-relative folder path -> file id (parents of items).
    ids: Mutex<HashMap<String, String>>,
    /// `/mydrive` or `/team-folders/<name>`: node paths are relative to it.
    view_root: String,
    /// Where writes are allowed (the same guard as the CLI's --write-root).
    write_roots: Vec<String>,
    local: Mutex<LocalState>,
    /// Where `local` is saved (none: kept in memory only).
    state_path: Option<std::path::PathBuf>,
}

fn norm(p: &str) -> String {
    p.trim_matches('/').to_owned()
}

/// `node_path` relative to the share root (`""` for the root), None when outside it.
fn rel_in(root_rel: &str, node_path: &str) -> Option<String> {
    let p = norm(node_path);
    if root_rel.is_empty() {
        return Some(p);
    }
    if p == root_rel {
        return Some(String::new());
    }
    p.strip_prefix(&format!("{root_rel}/")).map(str::to_owned)
}

impl Share {
    pub fn new(mut client: Client, remote: &str, name: &str, write_roots: Vec<String>) -> Self {
        client.allow_writes_under(write_roots.clone());
        let view_root = match remote.strip_prefix("/team-folders/") {
            Some(rest) => format!("/team-folders/{}", rest.split('/').next().unwrap_or("")),
            None => "/mydrive".to_owned(),
        };
        Self {
            client: Mutex::new(client),
            remote: remote.trim_end_matches('/').to_owned(),
            root_rel: norm(&view_relative(remote)),
            name: name.to_owned(),
            ids: Mutex::new(HashMap::new()),
            view_root,
            write_roots: write_roots
                .into_iter()
                .map(|r| r.trim_end_matches('/').to_owned())
                .collect(),
            local: Mutex::new(LocalState::default()),
            state_path: None,
        }
    }

    /// Keep offline/online-only choices in `path` (loaded now, saved on change).
    pub fn with_state(mut self, path: std::path::PathBuf) -> Self {
        if let Ok(t) = std::fs::read_to_string(&path)
            && let Ok(st) = serde_json::from_str(&t)
        {
            self.local = Mutex::new(st);
        }
        self.state_path = Some(path);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn save_local(&self, st: &LocalState) {
        if let Some(p) = &self.state_path {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, serde_json::to_vec(st).unwrap_or_default()).is_ok() {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    }

    /// Ids of the folders above `rel` (nearest first), the share root last.
    fn ancestor_ids(&self, rel: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = rel;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if let Ok(id) = self.parent_id(cur) {
                out.push(id);
            }
            cur = parent;
        }
        out.push(ROOT.into());
        out
    }

    /// Fill in policy, pinned, downloaded and meta of an item at `rel`.
    fn decorate(&self, mut it: Item, rel: &str) -> Item {
        let (explicit, any_offline, downloaded) = {
            let st = self.local.lock().unwrap();
            (
                st.policies.get(&it.id).cloned(),
                st.policies.values().any(|p| p == "offline"),
                st.materialized.contains(&it.id),
            )
        };
        let pinned = match &explicit {
            Some(p) => p == "offline",
            None if !any_offline || it.id == ROOT => false,
            None => {
                let ups = self.ancestor_ids(rel);
                let st = self.local.lock().unwrap();
                ups.iter()
                    .find_map(|a| st.policies.get(a))
                    .is_some_and(|p| p == "offline")
            }
        };
        it.policy = match explicit.as_deref() {
            Some("offline") => 3,
            Some(_) => 1,
            None if it.id == ROOT => 1,
            None => 0,
        };
        it.pinned = pinned;
        it.downloaded = downloaded;
        it.meta = format!("{}.{}{}{}", it.version, it.policy, pinned as u8, downloaded as u8);
        it
    }

    /// Make items available offline (kept downloaded) or online only. Returns the ids whose
    /// look in Finder changed.
    pub fn set_offline(&self, ids: &[String], offline: bool) -> Result<()> {
        // Every id must be inside the share.
        let items: Vec<Item> = ids.iter().map(|id| self.item(id)).collect::<Result<_>>()?;
        let mut st = self.local.lock().unwrap();
        st.seq += 1;
        let seq = st.seq;
        for it in &items {
            if offline {
                st.policies.insert(it.id.clone(), "offline".into());
            } else {
                st.policies.remove(&it.id);
            }
            st.touched.insert(it.id.clone(), seq);
        }
        drop(st);
        if !offline {
            // Still kept by a folder above? Then say "online only" explicitly here.
            for it in &items {
                let still = self.item(&it.id).map(|x| x.pinned).unwrap_or(false);
                if still {
                    self.local
                        .lock()
                        .unwrap()
                        .policies
                        .insert(it.id.clone(), "online".into());
                }
            }
        }
        let st = self.local.lock().unwrap();
        self.save_local(&st);
        Ok(())
    }

    /// macOS's materialized set changed: remember it; returns true when an item that is kept
    /// offline changed state (its badge must be updated).
    pub fn set_materialized(&self, ids: Vec<String>) -> bool {
        let new: std::collections::HashSet<String> = ids.into_iter().collect();
        let changed: Vec<String> = {
            let st = self.local.lock().unwrap();
            st.materialized.symmetric_difference(&new).cloned().collect()
        };
        // Only items kept offline carry a badge.
        let badge: Vec<String> = if self.local.lock().unwrap().policies.values().any(|p| p == "offline") {
            changed
                .into_iter()
                .filter(|id| self.item(id).map(|it| it.pinned).unwrap_or(false))
                .collect()
        } else {
            Vec::new()
        };
        let mut st = self.local.lock().unwrap();
        st.materialized = new;
        if !badge.is_empty() {
            st.seq += 1;
            let seq = st.seq;
            for id in &badge {
                st.touched.insert(id.clone(), seq);
            }
        }
        self.save_local(&st);
        !badge.is_empty()
    }

    /// Drive path (`/mydrive/a/b.txt`) of a node path (`/a/b.txt`).
    fn drive_path(&self, node_path: &str) -> String {
        format!("{}/{}", self.view_root, norm(node_path))
    }

    fn may_write(&self, drive_path: &str) -> bool {
        crate::client::write_path_allowed(&self.write_roots, drive_path).is_ok()
    }

    fn rel_of(&self, node_path: &str) -> Option<String> {
        rel_in(&self.root_rel, node_path)
    }

    /// Run a NAS call, reconnecting once if the connection broke.
    fn with_client<T>(&self, f: impl Fn(&mut Client) -> Result<T>) -> Result<T> {
        let mut c = self.client.lock().unwrap();
        match f(&mut c) {
            Ok(v) => Ok(v),
            Err(e) if crate::mirror::is_gone(&e) => Err(e),
            Err(_) => {
                c.reconnect()?;
                f(&mut c)
            }
        }
    }

    fn path_of(&self, id: &str) -> String {
        if id == ROOT {
            self.remote.clone()
        } else {
            format!("id:{id}")
        }
    }

    /// File id of the folder holding `rel` (`root` at the top).
    fn parent_id(&self, rel: &str) -> Result<String> {
        let Some((parent, _)) = rel.rsplit_once('/') else {
            return Ok(ROOT.into());
        };
        if let Some(id) = self.ids.lock().unwrap().get(parent) {
            return Ok(id.clone());
        }
        let full = format!("{}/{parent}", self.remote.trim_end_matches('/'));
        let node = Node::from(&self.with_client(|c| c.stat(&full))?);
        self.ids.lock().unwrap().insert(parent.to_owned(), node.file_id.clone());
        Ok(node.file_id)
    }

    fn to_item(&self, node: &Node, parent: Option<&str>) -> Result<Item> {
        let rel = self
            .rel_of(&node.path)
            .with_context(|| format!("{} is outside the shared folder", node.path))?;
        let writable = self.may_write(&self.drive_path(&node.path));
        if rel.is_empty() {
            let it = Item {
                id: ROOT.into(),
                parent: ROOT.into(),
                name: self.name.clone(),
                dir: true,
                size: 0,
                mtime: node.mtime,
                version: node.max_id.max(node.sync_id),
                writable,
                policy: 0,
                pinned: false,
                downloaded: false,
                meta: String::new(),
            };
            return Ok(self.decorate(it, &rel));
        }
        if node.is_dir() {
            self.ids.lock().unwrap().insert(rel.clone(), node.file_id.clone());
        }
        let parent = match parent {
            Some(p) => p.to_owned(),
            None => self.parent_id(&rel)?,
        };
        let it = Item {
            id: node.file_id.clone(),
            parent,
            name: node.name.clone(),
            dir: node.is_dir(),
            size: if node.is_dir() { 0 } else { node.size },
            mtime: node.mtime,
            version: node.sync_id,
            writable,
            policy: 0,
            pinned: false,
            downloaded: false,
            meta: String::new(),
        };
        Ok(self.decorate(it, &rel))
    }

    /// Current node of an id (root included).
    fn node(&self, id: &str) -> Result<Node> {
        let node = Node::from(&self.with_client(|c| c.stat(&self.path_of(id)))?);
        if node.removed || self.rel_of(&node.path).is_none() {
            bail!("gone");
        }
        Ok(node)
    }

    /// Drive path of the folder `id` (the share itself for `root`).
    fn folder_path(&self, id: &str) -> Result<String> {
        if id == ROOT {
            return Ok(self.remote.clone());
        }
        let n = self.node(id)?;
        if !n.is_dir() {
            bail!("not a folder");
        }
        Ok(self.drive_path(&n.path))
    }

    fn exists(&self, drive_path: &str) -> bool {
        self.with_client(|c| c.stat(drive_path))
            .map(|n| !Node::from(&n).removed)
            .unwrap_or(false)
    }

    /// `dir/name`, or `dir/name 2`, `dir/name 3`… if taken.
    fn free_path(&self, dir: &str, name: &str) -> String {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
            _ => (name.to_owned(), String::new()),
        };
        let mut p = format!("{dir}/{name}");
        let mut n = 2;
        while self.exists(&p) && n < 1000 {
            p = format!("{dir}/{stem} {n}{ext}");
            n += 1;
        }
        p
    }

    fn item_at(&self, drive_path: &str) -> Result<Item> {
        let node = Node::from(&self.with_client(|c| c.stat(drive_path))?);
        self.to_item(&node, None)
    }

    /// New file (with `content`) or folder in `parent`.
    pub fn create(&self, parent: &str, name: &str, dir: bool, content: Option<&std::path::Path>) -> Result<Item> {
        check_name(name)?;
        let folder = self.folder_path(parent)?;
        let path = self.free_path(&folder, name);
        if !self.may_write(&path) {
            bail!(
                "read-only here: writes are allowed only under {}",
                self.write_roots.join(", ")
            );
        }
        if dir {
            self.with_client(|c| c.mkdir(&path))?;
        } else {
            let content = content.context("no content for a new file")?;
            self.with_client(|c| c.upload(&path, content, 0, "compare_mtime"))?;
        }
        self.item_at(&path)
    }

    /// Change content and/or name/folder. Returns the item now, and whether Finder should
    /// download it again (the NAS had a newer version: the edit was kept as a conflict copy).
    pub fn modify(
        &self,
        id: &str,
        base: u64,
        name: Option<&str>,
        parent: Option<&str>,
        content: Option<&std::path::Path>,
    ) -> Result<(Item, bool)> {
        let mut node = self.node(id)?;
        let mut path = self.drive_path(&node.path);
        if !self.may_write(&path) {
            bail!(
                "read-only here: writes are allowed only under {}",
                self.write_roots.join(", ")
            );
        }
        let mut refetch = false;
        if let Some(content) = content {
            if node.sync_id != base {
                // Changed on the NAS meanwhile: keep both, the NAS version keeps the name.
                let dir = path.rsplit_once('/').map(|x| x.0).unwrap_or(&self.remote).to_owned();
                let now = crate::mirror::unix_secs(std::time::SystemTime::now());
                let copy = self.free_path(&dir, &crate::sync::conflict_name(&node.name, "sdrive", now));
                self.with_client(|c| c.upload(&copy, content, 0, "compare_mtime"))?;
                refetch = true;
            } else {
                self.with_client(|c| c.upload(&path, content, node.sync_id, "compare_mtime"))?;
                node = self.node(id)?;
            }
        }
        let new_dir = match parent {
            Some(p) => Some(self.folder_path(p)?),
            None => None,
        };
        if name.is_some() || new_dir.is_some() {
            let cur_name = node.name.clone();
            let name = name.unwrap_or(&cur_name);
            check_name(name)?;
            let dir = match new_dir {
                Some(d) => d,
                None => path
                    .rsplit_once('/')
                    .map(|x| x.0.to_owned())
                    .unwrap_or_else(|| self.remote.clone()),
            };
            let dst = format!("{dir}/{name}");
            if dst != path {
                if self.exists(&dst) {
                    bail!("{name} already exists there");
                }
                self.with_client(|c| c.rename(&path, &dst, node.sync_id, node.max_id))?;
                path = dst;
            }
        }
        Ok((self.item_at(&path)?, refetch))
    }

    /// Delete (to the Drive recycle bin). Refused if the file changed on the NAS since `base`.
    pub fn delete(&self, id: &str, base: u64) -> Result<()> {
        let node = self.node(id)?;
        let path = self.drive_path(&node.path);
        if !self.may_write(&path) || id == ROOT {
            bail!("read-only here");
        }
        if !node.is_dir() && base != 0 && node.sync_id != base {
            bail!("changed on the NAS since; not deleted");
        }
        self.with_client(|c| c.remove(&path, node.sync_id, node.max_id))?;
        Ok(())
    }

    pub fn item(&self, id: &str) -> Result<Item> {
        let node = Node::from(&self.with_client(|c| c.stat(&self.path_of(id)))?);
        if node.removed {
            bail!("gone");
        }
        self.to_item(&node, None)
    }

    pub fn list(&self, id: &str) -> Result<Vec<Item>> {
        // Check the folder is inside the share before listing it.
        let folder = self.item(id)?;
        if !folder.dir {
            bail!("not a folder");
        }
        let nodes = self.with_client(|c| c.list_dir(&self.path_of(id)))?;
        nodes
            .iter()
            .filter(|n| !n.removed && !n.name.starts_with(".sdrive") && n.name != ".DS_Store")
            .map(|n| self.to_item(n, Some(&folder.id)))
            .collect()
    }

    /// `"<journal head>.<local seq>"`.
    pub fn anchor(&self) -> Result<String> {
        let head = self.with_client(|c| c.journal_head(&self.remote))?;
        Ok(format!("{head}.{}", self.local.lock().unwrap().seq))
    }

    /// Items changed and ids deleted since `since` (an anchor), and the new anchor.
    pub fn changes(&self, since: &str) -> Result<(Vec<Item>, Vec<String>, String, bool)> {
        let (nas_since, local_since) = match since.split_once('.') {
            Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(0)),
            None => (since.parse().unwrap_or(0), 0),
        };
        let head = self.with_client(|c| c.journal_head(&self.remote))?;
        let mut updated: Vec<Item> = Vec::new();
        let mut deleted: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut nas_until = head;
        if nas_since < head {
            let batch = self.with_client(|c| c.changes_since(&self.remote, nas_since, head, 20_000))?;
            if batch.truncated {
                let seq = self.local.lock().unwrap().seq;
                return Ok((Vec::new(), Vec::new(), format!("{head}.{seq}"), true));
            }
            // Newest state wins: walk the events from the end.
            for e in batch.events.iter().rev() {
                if e.file_id.is_empty() || !seen.insert(e.file_id.clone()) {
                    continue;
                }
                if e.kind == "remove" {
                    deleted.push(e.file_id.clone());
                    continue;
                }
                // modify / move: read the current state (it may since have left the share).
                match self.item(&e.file_id) {
                    Ok(it) => updated.push(it),
                    Err(_) => deleted.push(e.file_id.clone()),
                }
            }
            nas_until = batch.until.max(head);
        }
        // Local changes (offline/online-only, downloads of kept items).
        let (seq, local_ids): (u64, Vec<String>) = {
            let st = self.local.lock().unwrap();
            // A counter from before a reset (state file lost): send everything we know.
            let from = if local_since > st.seq { 0 } else { local_since };
            (
                st.seq,
                st.touched
                    .iter()
                    .filter(|(_, s)| **s > from)
                    .map(|(id, _)| id.clone())
                    .collect(),
            )
        };
        for id in local_ids {
            if seen.insert(id.clone())
                && let Ok(it) = self.item(&id)
            {
                updated.push(it);
            }
        }
        Ok((updated, deleted, format!("{nas_until}.{seq}"), false))
    }

    /// Stream a file's content to `out` (after a JSON header with its size).
    fn fetch(&self, id: &str, out: &mut TcpStream) -> Result<()> {
        let it = self.item(id)?;
        if it.dir {
            bail!("a folder has no content");
        }
        let header = json!({ "ok": true, "item": it, "size": it.size });
        writeln!(out, "{header}")?;
        let mut c = self.client.lock().unwrap();
        c.download_to(id, out)?;
        Ok(())
    }
}

/// A single file or folder name: no separators, not `.`/`..`, not empty.
fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        bail!("bad name {name:?}");
    }
    Ok(())
}

fn reply_err(out: &mut TcpStream, e: &anyhow::Error) {
    let missing = crate::mirror::is_gone(e)
        || format!("{e:#}").contains("outside the shared folder")
        || format!("{e:#}") == "gone";
    let _ = writeln!(
        out,
        "{}",
        json!({ "ok": false, "error": format!("{e:#}"), "missing": missing })
    );
}

fn handle(share: &Share, token: &str, mut s: TcpStream) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(120)))?;
    let mut reader = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        return Ok(()); // a bare connect (readiness check)
    }
    let req: Value = serde_json::from_str(line.trim()).context("bad request")?;
    if req["token"].as_str() != Some(token) {
        bail!("bad token");
    }
    // File content follows the request line when `size` is given (create / modify).
    let body = match req["size"].as_u64() {
        Some(size) if matches!(req["op"].as_str(), Some("create" | "modify")) => {
            let tmp = std::env::temp_dir().join(format!(
                "sdrive-ondemand-{}-{:?}.part",
                std::process::id(),
                std::thread::current().id()
            ));
            let mut f = std::fs::File::create(&tmp)?;
            let n = std::io::copy(&mut (&mut reader).take(size), &mut f)?;
            if n != size {
                let _ = std::fs::remove_file(&tmp);
                bail!("short upload ({n} of {size} bytes)");
            }
            if let Some(m) = req["mtime"].as_u64() {
                let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(m));
            }
            Some(tmp)
        }
        _ => None,
    };
    let id = req["id"].as_str().unwrap_or(ROOT).to_owned();
    let str_of = |k: &str| req[k].as_str().map(str::to_owned);
    let res: Result<Value> = match req["op"].as_str().unwrap_or("") {
        "item" => share.item(&id).map(|it| json!({ "ok": true, "item": it })),
        "list" => share.list(&id).map(|items| json!({ "ok": true, "items": items })),
        "anchor" => share.anchor().map(|a| json!({ "ok": true, "anchor": a })),
        "changes" => {
            let since = match &req["since"] {
                Value::String(s) => s.clone(),
                v => v.as_u64().unwrap_or(0).to_string(),
            };
            share.changes(&since).map(
                |(u, d, a, expired)| json!({ "ok": true, "updated": u, "deleted": d, "anchor": a, "expired": expired }),
            )
        }
        "pin" => {
            let ids = str_list(&req["ids"]);
            let offline = req["offline"].as_bool().unwrap_or(true);
            share.set_offline(&ids, offline).map(|()| {
                after_pin(share.name(), ids, offline);
                json!({ "ok": true })
            })
        }
        "materialized" => {
            if share.set_materialized(str_list(&req["ids"])) {
                signal(share.name());
            }
            Ok(json!({ "ok": true }))
        }
        "ui" => share
            .item(&id)
            .and_then(|it| open_window(share.name(), req["kind"].as_str().unwrap_or("link"), &it))
            .map(|()| json!({ "ok": true })),
        "create" => share
            .create(
                &str_of("parent").unwrap_or_else(|| ROOT.into()),
                &str_of("name").unwrap_or_default(),
                req["dir"].as_bool().unwrap_or(false),
                body.as_deref(),
            )
            .map(|it| json!({ "ok": true, "item": it })),
        "modify" => share
            .modify(
                &id,
                req["base"].as_u64().unwrap_or(0),
                str_of("name").as_deref(),
                str_of("parent").as_deref(),
                body.as_deref(),
            )
            .map(|(it, refetch)| json!({ "ok": true, "item": it, "refetch": refetch })),
        "delete" => share
            .delete(&id, req["base"].as_u64().unwrap_or(0))
            .map(|()| json!({ "ok": true })),
        "fetch" => {
            if let Err(e) = share.fetch(&id, &mut s) {
                reply_err(&mut s, &e);
            }
            return Ok(());
        }
        op => Err(anyhow::anyhow!("unknown op {op:?}")),
    };
    if let Some(tmp) = body {
        let _ = std::fs::remove_file(tmp);
    }
    match res {
        Ok(v) => writeln!(s, "{v}")?,
        Err(e) => reply_err(&mut s, &e),
    }
    Ok(())
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// Ask macOS to re-read the working set of this folder (on a thread: it can take a moment).
fn signal(domain: &str) {
    let domain = domain.to_owned();
    std::thread::spawn(move || {
        let _ = std::process::Command::new(crate::service::fp_host_path())
            .args(["signal", &domain])
            .output();
    });
}

/// After a pin change: refresh Finder; for online only, also remove the downloaded copies
/// (once macOS has seen that they are no longer kept).
fn after_pin(domain: &str, ids: Vec<String>, offline: bool) {
    let domain = domain.to_owned();
    std::thread::spawn(move || {
        let host = crate::service::fp_host_path();
        let _ = std::process::Command::new(&host).args(["signal", &domain]).output();
        if offline {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
        for id in ids {
            let _ = std::process::Command::new(&host).args(["evict", &domain, &id]).output();
        }
    });
}

/// Where Finder's Get Link / Browse Previous Versions leave requests for SDrive.app.
pub fn ui_requests_dir() -> std::path::PathBuf {
    crate::profile::config_dir().join("ui-requests")
}

/// Ask SDrive.app to show the link or versions window for `it` (it picks the request up when
/// it opens or is reopened).
fn open_window(domain: &str, kind: &str, it: &Item) -> Result<()> {
    if !matches!(kind, "link" | "versions") {
        bail!("unknown window {kind:?}");
    }
    let dir = ui_requests_dir();
    std::fs::create_dir_all(&dir)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let f = dir.join(format!("{}-{}.json", now.as_millis(), std::process::id()));
    std::fs::write(
        &f,
        serde_json::to_vec(&json!({
            "task": domain, "kind": kind, "id": it.id, "name": it.name, "dir": it.dir,
            "at": now.as_secs(),
        }))?,
    )?;
    let app = crate::service::app_path();
    std::process::Command::new("/usr/bin/open")
        .arg(&app)
        .status()
        .context("cannot open SDrive.app")?;
    Ok(())
}

/// Serve `share` on 127.0.0.1:`port` until the process ends.
pub fn serve(share: Share, port: u16, token: String) -> Result<()> {
    let listener =
        TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
    let share = Arc::new(share);
    let token = Arc::new(token);
    for conn in listener.incoming() {
        let Ok(s) = conn else { continue };
        let (share, token) = (share.clone(), token.clone());
        std::thread::spawn(move || {
            if let Err(e) = handle(&share, &token, s) {
                eprintln!("ondemand: {e:#}");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn paths_inside_the_share() {
        let rel = |root: &str, p: &str| super::rel_in(&super::norm(&crate::mirror::view_relative(root)), p);
        assert_eq!(
            rel("/mydrive/sdrive-test", "/sdrive-test/a/b.txt").as_deref(),
            Some("a/b.txt")
        );
        assert_eq!(rel("/mydrive/sdrive-test", "/sdrive-test").as_deref(), Some(""));
        assert_eq!(rel("/mydrive/sdrive-test", "/sdrive-testx/a"), None);
        assert_eq!(rel("/mydrive/sdrive-test", "/Books/a"), None);
        assert_eq!(rel("/mydrive/", "/Books/a").as_deref(), Some("Books/a"));
    }
}
