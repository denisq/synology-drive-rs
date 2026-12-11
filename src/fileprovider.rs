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
//!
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
        }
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
            return Ok(Item {
                id: ROOT.into(),
                parent: ROOT.into(),
                name: self.name.clone(),
                dir: true,
                size: 0,
                mtime: node.mtime,
                version: node.max_id.max(node.sync_id),
                writable,
            });
        }
        if node.is_dir() {
            self.ids.lock().unwrap().insert(rel.clone(), node.file_id.clone());
        }
        let parent = match parent {
            Some(p) => p.to_owned(),
            None => self.parent_id(&rel)?,
        };
        Ok(Item {
            id: node.file_id.clone(),
            parent,
            name: node.name.clone(),
            dir: node.is_dir(),
            size: if node.is_dir() { 0 } else { node.size },
            mtime: node.mtime,
            version: node.sync_id,
            writable,
        })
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

    pub fn anchor(&self) -> Result<u64> {
        self.with_client(|c| c.journal_head(&self.remote))
    }

    /// Items changed and ids deleted since `since`, and the new anchor.
    pub fn changes(&self, since: u64) -> Result<(Vec<Item>, Vec<String>, u64, bool)> {
        let head = self.anchor()?;
        if since >= head {
            return Ok((Vec::new(), Vec::new(), head, false));
        }
        let batch = self.with_client(|c| c.changes_since(&self.remote, since, head, 20_000))?;
        if batch.truncated {
            return Ok((Vec::new(), Vec::new(), head, true));
        }
        let mut updated: Vec<Item> = Vec::new();
        let mut deleted: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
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
        Ok((updated, deleted, batch.until.max(head), false))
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
        "changes" => share.changes(req["since"].as_u64().unwrap_or(0)).map(
            |(u, d, a, expired)| json!({ "ok": true, "updated": u, "deleted": d, "anchor": a, "expired": expired }),
        ),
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
