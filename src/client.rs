//! High-level, **read-only** Drive client.
//!
//! Every request goes through [`Client::call`], which refuses any action that is not on the
//! read-only allow-list below. Upload, delete, move, rename, lock and settings actions exist in
//! the protocol (see `PROTOCOL.md`) but cannot be sent by this build.

use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::channel::{Channel, TlsTrust, scmd};
use crate::pmap;
use crate::pobject::PObject;

/// Actions this client is allowed to send. All of them only read server state.
pub const READ_ONLY_ACTIONS: &[&str] = &[
    "auth", // creates a session for *this* client (login); never changes files
    "query_server_info",
    "query_user_info",
    "list_team_folder",
    "list",
    "list_v2",
    "list_sync_to_device",
    "get_file_info",
    "query_node",
    "pull_event",
    "get_max_sync_id",
    "list_version",
    "list_version_v2",
    // Sharing state and the link base (Get Link reads these; changing sharing is a write).
    "get_advance_sharing",
    "get_base_url",
    "list_settings",
    "get_quota",
    "list_node_locking",
    // Phase 2: reading file content. The reply streams the bytes; nothing changes on the NAS.
    "download",
    // Resumable download: asks the server for a temporary transfer token (no file is changed).
    "resume_get_token",
    "resume_download",
    // How many bytes of a broken resumable upload the NAS kept (reads transfer state only).
    "resume_get_status",
];

/// A reader that always fails (debug builds: simulates a dropped connection).
#[cfg(debug_assertions)]
struct BrokenPipe;
#[cfg(debug_assertions)]
impl Read for BrokenPipe {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated broken connection"))
    }
}

/// Files from this size on are transferred resumably (one more round trip, for a token).
pub const RESUME_MIN: u64 = 4 << 20;

/// Actions that change the NAS. Only sent through `Client::write`/`upload`, which require every
/// path to be inside an explicitly allowed root (see `allow_writes_under`).
pub const WRITE_ACTIONS: &[&str] = &[
    "upload",
    "resume_upload",
    "rename",
    "remove",
    // Who can open a file's link, and password/expiry links (see `sharing`).
    "update_sharing",
    "create_advance_sharing",
    "update_advance_sharing",
    "delete_advance_sharing",
];

/// Allowed only on this CLI's own session, so it never competes with the official client's poller.
pub const OWN_SESSION_ONLY: &[&str] = &["long_poll"];

/// The client identity sent in `_agent`. We use the same version numbers as the installed
/// official client (8.2.1 = internal 4.2.1 build 20062) so the server accepts the protocol.
pub const CLIENT_MAJOR: u64 = 4;
pub const CLIENT_MINOR: u64 = 2;
pub const CLIENT_MINI: u64 = 1;
pub const CLIENT_BUILD: u64 = 20062;

pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub trust: TlsTrust,
    pub device_uuid: String,
    pub timeout: Duration,
    pub trace: bool,
    /// QuickConnect ID: when `host:port` does not answer, look up other routes to the NAS.
    pub quickconnect: Option<String>,
}

/// Try `host:port`, then (if a QuickConnect ID is known) the directory's candidates. Each route
/// gets a short TCP probe first so a dead address costs seconds, not the full timeout. Returns
/// the channel and the address that worked.
fn connect_any(opts: &ConnectOptions, first: &[(String, u16)]) -> Result<(Channel, String, u16)> {
    use std::net::{TcpStream, ToSocketAddrs};
    let probe = |host: &str, port: u16| -> bool {
        (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
            .is_some_and(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok())
    };
    let mut tried = Vec::new();
    let try_list = |list: Vec<(String, u16)>, tried: &mut Vec<String>| -> Option<(Channel, String, u16)> {
        for (h, p) in list {
            if tried.contains(&format!("{h}:{p}")) {
                continue;
            }
            tried.push(format!("{h}:{p}"));
            if !probe(&h, p) {
                continue;
            }
            match Channel::connect(&h, p, opts.trust.clone(), opts.timeout) {
                Ok(ch) => return Some((ch, h, p)),
                Err(e) => tried.push(format!("({e:#})")),
            }
        }
        None
    };
    if let Some(found) = try_list(first.to_vec(), &mut tried) {
        return Ok(found);
    }
    if let Some(id) = &opts.quickconnect {
        let info = crate::quickconnect::lookup(id)?;
        // SDRIVE_FORCE_RELAY=1 (testing): skip the direct addresses.
        if std::env::var_os("SDRIVE_FORCE_RELAY").is_none() {
            let list = crate::quickconnect::candidates(&info)
                .into_iter()
                .map(|c| (c.host, c.port))
                .collect();
            if let Some(found) = try_list(list, &mut tried) {
                return Ok(found);
            }
        }
        // Last resort: Synology's relay (slower; traffic still end-to-end TLS with the NAS's
        // pinned certificate, so the relay cannot read it).
        let relay = crate::quickconnect::request_tunnel(id, &info)?
            .into_iter()
            .map(|c| (c.host, c.port))
            .collect();
        if let Some(found) = try_list(relay, &mut tried) {
            return Ok(found);
        }
    }
    bail!("cannot reach the NAS (tried {})", tried.join(", "))
}

pub struct Client {
    ch: Channel,
    opts: ConnectOptions,
    pub session: String,
    pub restore_id: String,
    /// True when the session was created by this CLI (`sdrive login`), false when borrowed.
    pub own_session: bool,
    /// Last `profile_digest` from `long_poll`; without it the server answers at once.
    profile_digest: Option<String>,
    /// Drive paths under which writes are allowed. Empty = no writes at all (the default).
    write_roots: Vec<String>,
    pub server: Option<PObject>,
}

impl Client {
    /// Open a TLS channel. No session yet.
    pub fn open(mut opts: ConnectOptions) -> Result<Self> {
        let first = if opts.host.is_empty() || opts.host.starts_with("qc:") {
            Vec::new()
        } else {
            vec![(opts.host.clone(), opts.port)]
        };
        let (mut ch, host, port) = connect_any(&opts, &first)?;
        // Remember the route that worked: reconnects try it first.
        opts.host = host;
        opts.port = port;
        ch.trace = opts.trace;
        Ok(Self {
            ch,
            opts,
            session: String::new(),
            restore_id: String::new(),
            own_session: false,
            profile_digest: None,
            write_roots: Vec::new(),
            server: None,
        })
    }

    /// Replace the channel with a fresh one (same server, trust and session). Needed after an
    /// error in the middle of a reply, which leaves the old stream out of sync.
    pub fn reconnect(&mut self) -> Result<()> {
        let (mut ch, host, port) = connect_any(&self.opts, &[(self.opts.host.clone(), self.opts.port)])?;
        self.opts.host = host;
        self.opts.port = port;
        ch.trace = self.opts.trace;
        self.ch = ch;
        Ok(())
    }

    /// The address currently used (LAN IP, DDNS name, …).
    /// The host and QuickConnect ID this client was set up with (for link addresses).
    pub fn hosts(&self) -> (String, Option<String>) {
        (self.opts.host.clone(), self.opts.quickconnect.clone())
    }

    pub fn route(&self) -> String {
        format!("{}:{}", self.opts.host, self.opts.port)
    }

    pub fn peer_cert_signature(&self) -> &[u8] {
        &self.ch.peer_cert_signature
    }

    /// Password login (`auth`, command byte 0x12). Returns the new session token.
    pub fn login(&mut self, user: &str, password: &str, otp: Option<&str>) -> Result<String> {
        // Same envelope as every other request: the server reads the client version from
        // `_agent.version`; without it the reply is 0x5001 "client version too low".
        let fields = pmap! {
            "client" => "SynologyDriveClient",
            "client_type" => "drive",
            "client_version" => format!("{CLIENT_MAJOR}.{CLIENT_MINOR}.{CLIENT_MINI}-{CLIENT_BUILD}"),
            "dry_run" => false,
            "renew_session" => "",
            "username" => user,
            "password" => password,
            "otp" => otp.unwrap_or(""),
        };
        self.session.clear();
        let req = self.envelope("auth", fields);
        let resp = self.ch.request(scmd::AUTH, &req).context("login failed")?;
        let session = resp.str_or("session", "").to_owned();
        if session.is_empty() {
            bail!("login reply had no session");
        }
        self.session.clone_from(&session);
        Ok(session)
    }

    pub fn use_session(&mut self, session: String, restore_id: String) {
        self.session = session;
        self.restore_id = restore_id;
    }

    fn agent(&self) -> PObject {
        pmap! {
            "platform" => "mac",
            "type" => "drive",
            "device_uuid" => self.opts.device_uuid.as_str(),
            "restore_id" => self.restore_id.as_str(),
            "version" => pmap! {
                "major" => CLIENT_MAJOR, "minor" => CLIENT_MINOR, "mini" => CLIENT_MINI, "build" => CLIENT_BUILD,
            },
        }
    }

    fn envelope(&self, action: &str, fields: PObject) -> PObject {
        build_envelope(action, self.agent(), &self.session, fields)
    }

    fn cmd_for(action: &str) -> u8 {
        match action {
            "auth" => scmd::AUTH,
            "query_server_info" => scmd::SERVER_INFO,
            "list" | "list_v2" | "list_sync_to_device" => scmd::LIST,
            _ => scmd::REQUEST,
        }
    }

    pub fn check_allowed(action: &str) -> Result<()> {
        if !READ_ONLY_ACTIONS.contains(&action) {
            bail!("action '{action}' is not on the read-only allow-list; this build never modifies the NAS");
        }
        Ok(())
    }

    /// Send a read-only action and return the response (server errors become `Err`).
    pub fn call(&mut self, action: &str, fields: PObject) -> Result<PObject> {
        Self::check_allowed(action)?;
        let req = self.envelope(action, fields);
        self.ch
            .request(Self::cmd_for(action), &req)
            .with_context(|| format!("action '{action}' failed"))
    }

    /// Like `call`, but error replies are returned as data (for `raw`).
    pub fn call_raw(&mut self, action: &str, fields: PObject, cmd: Option<u8>) -> Result<PObject> {
        if !(self.own_session && OWN_SESSION_ONLY.contains(&action)) {
            Self::check_allowed(action)?;
        }
        let req = self.envelope(action, fields);
        self.ch.request_raw(cmd.unwrap_or_else(|| Self::cmd_for(action)), &req)
    }

    /// Like `call_raw`, streaming any file content of the reply into `sink`.
    pub fn call_sink(&mut self, action: &str, fields: PObject, sink: &mut dyn Write) -> Result<PObject> {
        Self::check_allowed(action)?;
        let req = self.envelope(action, fields);
        let r = self.ch.request_sink(Self::cmd_for(action), &req, Some(sink))?;
        crate::channel::check_error(&r).with_context(|| format!("action '{action}' failed"))?;
        Ok(r)
    }

    // -- writes (phase 3) ----------------------------------------------------------------------

    /// Allow write actions only for paths equal to or below these Drive paths.
    pub fn allow_writes_under(&mut self, roots: Vec<String>) {
        self.write_roots = roots.into_iter().map(|r| r.trim_end_matches('/').to_owned()).collect();
    }

    /// Refuse any write whose path is not inside an allowed root (or that could escape one).
    pub fn check_write_path(&self, path: &str) -> Result<()> {
        write_path_allowed(&self.write_roots, path)
    }

    pub(crate) fn write(&mut self, action: &str, paths: &[&str], fields: PObject) -> Result<PObject> {
        if !WRITE_ACTIONS.contains(&action) {
            bail!("unknown write action {action}");
        }
        for p in paths {
            self.check_write_path(p)?;
        }
        let req = self.envelope(action, fields);
        self.ch
            .request(scmd::REQUEST, &req)
            .with_context(|| format!("{action} {} failed", paths.join(" -> ")))
    }

    /// Create a folder (`upload` with `is_dir`). Existing folders are not an error on the server.
    pub fn mkdir(&mut self, path: &str) -> Result<PObject> {
        self.write(
            "upload",
            &[path],
            pmap! {
                "path" => path, "is_dir" => true, "file_type" => "dir",
                "sync_id" => 0u64, "max_id" => 0u64, "conflict_policy" => "compare_mtime",
            },
        )
    }

    /// Upload a local file to `path`. `base_sync_id` is the version this upload replaces
    /// (0 for a new file); the server uses it to detect that someone else changed the file.
    pub fn upload(
        &mut self,
        path: &str,
        local: &std::path::Path,
        base_sync_id: u64,
        conflict_policy: &str,
    ) -> Result<PObject> {
        self.check_write_path(path)?;
        let meta = std::fs::metadata(local).with_context(|| format!("cannot read {}", local.display()))?;
        if !meta.is_file() {
            bail!("{} is not a regular file", local.display());
        }
        let hash = crate::mirror::md4_file(local)?;
        let size = meta.len();
        let mtime = meta.modified().map(crate::mirror::unix_secs).unwrap_or(0);
        let fields = pmap! {
            "path" => path, "is_dir" => false, "file_type" => "file",
            "sync_id" => base_sync_id, "max_id" => base_sync_id, "conflict_policy" => conflict_policy,
            "mtime" => pmap! { "mtime" => mtime },
            "file" => pmap! {
                "size" => size, "real_size" => size, "hash" => hash.as_str(),
                "refer" => false, "is_delta" => false,
            },
        };
        if size >= RESUME_MIN
            && let Ok(token) = self.resume_token()
        {
            return self.upload_resumable(path, local, fields, size, &token, &meta);
        }
        let header = self.envelope("upload", fields);
        let body = pmap! { "file" => pmap! { "data" => PObject::Binary { len: size } } };
        let mut f = std::fs::File::open(local)?;
        let r = self.ch.request_with_body(scmd::REQUEST, &header, &body, &mut f)?;
        crate::channel::check_error(&r).with_context(|| format!("upload {path} failed"))?;
        Ok(r)
    }

    /// The official client's resumable upload: `resume_upload` with `_resume_token`. If the
    /// connection breaks, reconnect, ask `resume_get_status` how many bytes the NAS kept
    /// (`file.offset`), and send only the rest, a few times with growing pauses.
    fn upload_resumable(
        &mut self,
        path: &str,
        local: &std::path::Path,
        mut fields: PObject,
        size: u64,
        token: &str,
        meta: &std::fs::Metadata,
    ) -> Result<PObject> {
        use std::io::Seek;
        fields.insert("_resume_token", token);
        let mut offset = 0;
        let mut attempt = 0;
        loop {
            let mut f = fields.clone();
            if offset > 0
                && let Some(PObject::Map(file)) = match &mut f {
                    PObject::Map(m) => m.get_mut("file"),
                    _ => None,
                }
            {
                file.insert("offset".into(), offset.into());
            }
            let header = self.envelope("resume_upload", f);
            let body = pmap! { "file" => pmap! { "data" => PObject::Binary { len: size - offset } } };
            let mut file = std::fs::File::open(local)?;
            file.seek(std::io::SeekFrom::Start(offset))?;
            let mut src: Box<dyn Read> = Box::new(file);
            // Debug builds only: SDRIVE_TEST_CUT=N breaks the first attempt after N bytes.
            #[cfg(debug_assertions)]
            if attempt == 0
                && let Some(n) = std::env::var("SDRIVE_TEST_CUT")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
            {
                let cut = std::io::Read::chain(src.take(n), std::io::Read::take(BrokenPipe, 1));
                src = Box::new(cut);
            }
            match self.ch.request_with_body(scmd::REQUEST, &header, &body, &mut src) {
                Ok(r) => {
                    crate::channel::check_error(&r).with_context(|| format!("upload {path} failed"))?;
                    return Ok(r);
                }
                Err(e) if attempt < 3 => {
                    attempt += 1;
                    eprintln!("warning: upload {path} broke: {e:#}; resuming");
                    std::thread::sleep(std::time::Duration::from_secs([2, 5, 15][attempt - 1]));
                    self.reconnect()?;
                    // The file must not have changed in between, or the halves would not match.
                    let now = std::fs::metadata(local)?;
                    if now.len() != size || now.modified().ok() != meta.modified().ok() {
                        bail!("{} changed during the upload; it will be sent again", local.display());
                    }
                    let st = self.call("resume_get_status", pmap! { "_resume_token" => token })?;
                    offset = st.get("file").map(|f| f.u64_or("offset", 0)).unwrap_or(0).min(size);
                    eprintln!(
                        "the NAS kept {} of {}; sending the rest",
                        crate::fmt::size(offset),
                        crate::fmt::size(size)
                    );
                }
                Err(e) => return Err(e).with_context(|| format!("upload {path} failed")),
            }
        }
    }

    /// Experiment (`sdrive debug-upload-resume-probe`): the official client's resumable upload
    /// (UploadLocalHandler): `resume_get_token`, `resume_upload` + `_resume_token` broken after
    /// `cut` bytes of body, `resume_get_status` for the offset the NAS kept, then the rest.
    pub fn upload_resume_probe(&mut self, path: &str, local: &std::path::Path, cut: u64) -> Result<String> {
        use std::io::{Read, Seek};
        struct Cut<R: Read> {
            inner: R,
            left: u64,
        }
        impl<R: Read> Read for Cut<R> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                if self.left == 0 {
                    return Err(std::io::Error::other("cut on purpose"));
                }
                let n = (b.len() as u64).min(self.left) as usize;
                let n = self.inner.read(&mut b[..n])?;
                self.left -= n as u64;
                Ok(n)
            }
        }
        self.check_write_path(path)?;
        let size = std::fs::metadata(local)?.len();
        let hash = crate::mirror::md4_file(local)?;
        let mut out = String::new();
        let token = self.resume_token()?;
        let fields = |offset: Option<u64>| {
            let mut file = pmap! {
                "size" => size, "real_size" => size, "hash" => hash.as_str(),
                "refer" => false, "is_delta" => false,
            };
            if let Some(o) = offset {
                file.insert("offset", o);
            }
            pmap! {
                "path" => path, "is_dir" => false, "file_type" => "file",
                "sync_id" => 0u64, "max_id" => 0u64, "conflict_policy" => "overwrite",
                "mtime" => pmap! { "mtime" => 0u64 },
                "_resume_token" => token.clone(),
                "file" => file,
            }
        };
        let header = self.envelope("resume_upload", fields(None));
        let body = pmap! { "file" => pmap! { "data" => PObject::Binary { len: size } } };
        let mut src = Cut {
            inner: std::fs::File::open(local)?,
            left: cut,
        };
        let first = self.ch.request_with_body(scmd::REQUEST, &header, &body, &mut src);
        out.push_str(&format!(
            "first resume_upload: {}\n",
            match &first {
                Ok(r) => format!("completed {}", r.to_json()),
                Err(e) => format!("broken: {e:#}"),
            }
        ));
        self.reconnect()?;
        let st = self.call("resume_get_status", pmap! { "_resume_token" => token.clone() });
        let offset = match &st {
            Ok(r) => {
                out.push_str(&format!("resume_get_status: {}\n", r.to_json()));
                r.get("file").map(|f| f.u64_or("offset", 0)).unwrap_or(0)
            }
            Err(e) => {
                out.push_str(&format!("resume_get_status: {e:#}\n"));
                0
            }
        };
        let mut f = std::fs::File::open(local)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        let header = self.envelope("resume_upload", fields(Some(offset)));
        let body = pmap! { "file" => pmap! { "data" => PObject::Binary { len: size - offset } } };
        match self.ch.request_with_body(scmd::REQUEST, &header, &body, &mut f) {
            Ok(r) => out.push_str(&format!("second resume_upload from {offset}: {}\n", r.to_json())),
            Err(e) => out.push_str(&format!("second resume_upload from {offset}: {e:#}\n")),
        }
        if let Ok(n) = self.stat(path) {
            out.push_str(&format!(
                "on the NAS: size {} hash {} (local {size} {hash})\n",
                n.u64_or("size", n.get("file").map(|f| f.u64_or("size", 0)).unwrap_or(0)),
                n.str_or("file_hash", n.str_or("hash", "?"))
            ));
        }
        Ok(out)
    }

    /// `rename`/`remove` want `view_id` + a view-relative path (Drive paths give 0x7000 "View 0").
    fn view_form(&mut self, drive_path: &str) -> Result<(u64, String)> {
        let view = self.view_id_of(drive_path)?;
        let rel = crate::mirror::view_relative(drive_path);
        Ok((view, if rel.is_empty() { "/".to_owned() } else { rel }))
    }

    /// Rename or move `src` to `dst` (both Drive paths, same view). `sync_id` is the version we
    /// last saw.
    pub fn rename(&mut self, src: &str, dst: &str, sync_id: u64, max_id: u64) -> Result<PObject> {
        self.check_write_path(src)?;
        self.check_write_path(dst)?;
        let (v1, s) = self.view_form(src)?;
        let (v2, d) = self.view_form(dst)?;
        if v1 != v2 {
            bail!("moving between My Drive and team folders is not supported");
        }
        self.write(
            "rename",
            &[src, dst],
            pmap! { "view_id" => v1, "src_path" => s, "dst_path" => d, "sync_id" => sync_id, "max_id" => max_id },
        )
    }

    /// Delete (to the Drive recycle bin). `sync_id`/`max_id` are the node's own version and the
    /// newest version inside it (folders), as last seen; the server refuses with 0xa002
    /// "Object has been modified" when either moved on.
    pub fn remove(&mut self, path: &str, sync_id: u64, max_id: u64) -> Result<PObject> {
        self.check_write_path(path)?;
        let (v, rel) = self.view_form(path)?;
        self.write(
            "remove",
            &[path],
            pmap! { "view_id" => v, "path" => rel, "sync_id" => sync_id, "max_id" => max_id },
        )
    }

    // -- typed helpers -----------------------------------------------------------------------

    pub fn server_info(&mut self) -> Result<ServerInfo> {
        let r = self.call("query_server_info", pmap! { "get_all" => true })?;
        if self.restore_id.is_empty() {
            self.restore_id = r.str_or("database_restore_id", "").to_owned();
        }
        let info = ServerInfo::from(&r);
        self.server = Some(r);
        Ok(info)
    }

    pub fn team_folders_all(&mut self) -> Result<Vec<View>> {
        let r = self.call(
            "list_team_folder",
            pmap! { "offset" => 0u64, "limit" => 1000u64, "sort_by" => "name", "sort_direction" => "asc" },
        )?;
        Ok(r.get("view_list")
            .and_then(PObject::as_array)
            .unwrap_or_default()
            .iter()
            .map(View::from)
            .collect())
    }

    /// List one directory (Drive path such as `/mydrive/Documents`), following offset pagination.
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<Node>> {
        self.list(path, false)
    }

    /// The folders directly in a folder.
    pub fn list_folders(&mut self, path: &str) -> Result<Vec<Node>> {
        let mut v = self.list(path, true)?;
        v.retain(Node::is_dir);
        Ok(v)
    }

    fn list(&mut self, path: &str, dirs_only: bool) -> Result<Vec<Node>> {
        const PAGE: u64 = 1000; // note: `limit: 0` returns an empty page, not "everything"
        let mut out = Vec::new();
        loop {
            let r = self.call(
                "list",
                pmap! {
                    "path" => path,
                    "list_dir_only" => dirs_only,
                    "merge_local" => false,
                    "search_criteria" => pmap! {
                        "offset" => out.len() as u64, "limit" => PAGE, "sort_by" => "name", "sort_direction" => "asc",
                    },
                },
            )?;
            let page: Vec<Node> = r
                .get("node_list")
                .and_then(PObject::as_array)
                .unwrap_or_default()
                .iter()
                .map(Node::from)
                .collect();
            let total = r.get("total_count").and_then(PObject::as_u64);
            let n = page.len();
            out.extend(page);
            if n == 0 || total.is_none_or(|t| out.len() as u64 >= t) {
                return Ok(out);
            }
        }
    }

    /// Metadata of one file or folder (`query_node`).
    pub fn stat(&mut self, path: &str) -> Result<PObject> {
        let mut r = self.call("query_node", pmap! { "path" => path })?;
        r.remove("node").context("reply had no node")
    }

    /// The real head of the change journal of the view containing `path`: asking `pull_event`
    /// for events after an id beyond the end makes it answer `next_sync_id = head` (verified live).
    pub fn journal_head(&mut self, path: &str) -> Result<u64> {
        let r = self.call(
            "pull_event",
            pmap! { "path" => path, "sync_id" => 1u64 << 62, "recursive" => true },
        )?;
        r.get("next_sync_id")
            .and_then(PObject::as_u64)
            .context("pull_event reply had no next_sync_id")
    }

    /// `get_max_sync_id`: the newest `sync_id` among nodes that **still exist** below `path`.
    /// Not the journal head: deletions do not raise it (use `journal_head`).
    pub fn max_sync_id(&mut self, path: &str) -> Result<u64> {
        let r = self.call("get_max_sync_id", pmap! { "path" => path })?;
        r.get("max_sync_id")
            .and_then(PObject::as_u64)
            .context("reply had no max_sync_id")
    }

    /// Download a whole file by id, streaming the content into `sink`.
    /// Note: the server ignores `file.offset` here and always sends the complete file.
    pub fn download_to(&mut self, file_id: &str, sink: &mut dyn Write) -> Result<Downloaded> {
        let r = self.call_sink(
            "download",
            pmap! { "path" => format!("id:{file_id}"), "sync_id" => 0u64, "file" => pmap! { "offset" => 0u64 } },
            sink,
        )?;
        downloaded(&r)
    }

    /// A single-use token for `download_resumable`. The NAS ties it to the transfer that first
    /// uses it, so a broken download can continue from where it stopped (with this same token).
    pub fn resume_token(&mut self) -> Result<String> {
        let t = self.call("resume_get_token", pmap! {})?;
        let token = t.str_or("resume_token", "").to_owned();
        if token.is_empty() {
            bail!("the NAS gave no resume token");
        }
        Ok(token)
    }

    /// Like `download_to`, but resumable: the content from byte `offset` on, as the official
    /// client does it (`resume_download` + `_resume_token` + `file.offset`). With a token that
    /// already carried part of this file the NAS sends only the rest; with a new token it sends
    /// the whole file whatever the offset, so compare `received` with `size - offset`.
    pub fn download_resumable(
        &mut self,
        file_id: &str,
        token: &str,
        offset: u64,
        sink: &mut dyn Write,
    ) -> Result<Downloaded> {
        let r = self.call_sink(
            "resume_download",
            pmap! {
                "path" => format!("id:{file_id}"), "sync_id" => 0u64, "_resume_token" => token.to_owned(),
                "file" => pmap! { "offset" => offset }
            },
            sink,
        )?;
        downloaded(&r)
    }

    /// Experiment (`sdrive debug resume-probe`): a download with a resume token, cut after
    /// `cut` bytes, then continued with `resume_download` at that offset. Reports what came back.
    pub fn resume_probe(&mut self, file_id: &str, cut: u64) -> Result<String> {
        // The official client's sequence (DownloadRemoteHandler::ResumableDownload):
        // `resume_get_token` with no fields, then the transfer as `resume_download` carrying
        // `_resume_token` and `file.offset`; after a break, the same request with the new offset.
        // PROBE_OUT: write the two parts there; PROBE_WAIT: seconds between break and resume;
        // PROBE_FRESH=1: resume with a new token instead of the first one.
        struct Cut<W: Write> {
            out: W,
            left: u64,
        }
        impl<W: Write> Write for Cut<W> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.left == 0 {
                    return Err(std::io::Error::other("cut on purpose"));
                }
                let n = (b.len() as u64).min(self.left) as usize;
                self.out.write_all(&b[..n])?;
                self.left -= n as u64;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.out.flush()
            }
        }
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let path = format!("id:{file_id}");
        let mut out = String::new();
        let mut token = || -> Result<String> {
            Ok(self
                .call("resume_get_token", pmap! {})?
                .str_or("resume_token", "")
                .to_owned())
        };
        let t1 = token()?;
        let req = |token: &str, offset: u64| {
            pmap! {
                "path" => path.clone(), "sync_id" => 0u64, "_resume_token" => token.to_owned(),
                "file" => pmap! { "offset" => offset }
            }
        };
        let dest: Box<dyn Write> = match env("PROBE_OUT").as_str() {
            "" => Box::new(std::io::sink()),
            p => Box::new(std::fs::File::create(p)?),
        };
        let mut sink = Cut { out: dest, left: cut };
        let first = self.call_sink("resume_download", req(&t1, 0), &mut sink);
        out.push_str(&format!(
            "first: {} after {} bytes\n",
            if first.is_ok() { "completed" } else { "broken" },
            cut - sink.left
        ));
        drop(first);
        self.reconnect()?;
        let wait: u64 = env("PROBE_WAIT").parse().unwrap_or(0);
        std::thread::sleep(std::time::Duration::from_secs(wait));
        let t2 = if env("PROBE_FRESH") == "1" {
            self.call("resume_get_token", pmap! {})?
                .str_or("resume_token", "")
                .to_owned()
        } else {
            t1
        };
        let mut rest = Cut {
            out: sink.out,
            left: u64::MAX,
        };
        match self.call_sink("resume_download", req(&t2, cut), &mut rest) {
            Ok(r) => out.push_str(&format!(
                "resume at {cut} after {wait} s: {} bytes (file size {})\n",
                u64::MAX - rest.left,
                r.get("file").map(|f| f.u64_or("size", 0)).unwrap_or(0),
            )),
            Err(e) => out.push_str(&format!("resume at {cut} after {wait} s: {e:#}\n")),
        }
        rest.flush()?;
        Ok(out)
    }

    /// The view id behind a Drive path: team folders from `list_team_folder`; My Drive is the
    /// user's home view, id 1 (as stored by the official client in `server_view_table`).
    pub fn view_id_of(&mut self, drive_path: &str) -> Result<u64> {
        let Some(rest) = drive_path.strip_prefix("/team-folders/") else {
            return Ok(1);
        };
        let name = rest.split('/').next().unwrap_or("");
        self.team_folders_all()?
            .into_iter()
            .find(|v| v.name == name)
            .map(|v| v.view_id)
            .with_context(|| format!("no team folder named {name:?}"))
    }

    /// Long poll (`long_poll`, verified live): blocks until the view's journal head reaches
    /// `next_sync_id` (= journal head + 1) or `timeout` seconds pass (the server accepts
    /// 30..~300). The first call returns at once with the user's `profile_digest`; it is kept and
    /// sent from then on, after which calls block. Returns true when the server says the view changed. The wake-up is per view;
    /// the caller then pulls the events for its subtree. Only on this CLI's own session, so it
    /// never competes with the official client's poller.
    pub fn long_poll(&mut self, view_id: u64, next_sync_id: u64, timeout: u64) -> Result<bool> {
        if !self.own_session {
            bail!("long_poll needs this CLI's own session (`sdrive login`)");
        }
        let mut fields = pmap! {
                "timeout" => timeout.clamp(30, 300),
                "subscribe" => vec![pmap! {
                    "view_id" => view_id, "path" => "/", "recursive" => true,
                    "sync_id" => next_sync_id, "lock_id" => 0u64, "option_change_lock_id" => 0u64,
                }],
        };
        if let Some(d) = &self.profile_digest {
            fields.insert("profile_digest", d.as_str());
        }
        let req = self.envelope("long_poll", fields);
        self.ch
            .set_read_timeout(Duration::from_secs(timeout.clamp(30, 300) + 30))?;
        let r = self.ch.request(scmd::REQUEST, &req);
        self.ch.set_read_timeout(self.opts.timeout)?;
        let r = r.context("long_poll failed")?;
        if let Some(d) = r.get("profile_digest").and_then(PObject::as_str) {
            self.profile_digest = Some(d.to_owned());
        }
        Ok(r.get("changes")
            .and_then(PObject::as_array)
            .is_some_and(|c| !c.is_empty()))
    }

    /// One window of the change journal: events with `since < sync_id <= next_sync_id`.
    /// The server scans at most 2000 sync ids per call, so callers loop until `next >= head`.
    pub fn pull_events(&mut self, path: &str, since: u64) -> Result<(Vec<Event>, u64)> {
        let r = self.call(
            "pull_event",
            pmap! { "path" => path, "sync_id" => since, "recursive" => true },
        )?;
        let events = r
            .get("event_list")
            .and_then(PObject::as_array)
            .unwrap_or_default()
            .iter()
            .map(Event::from)
            .collect();
        let next = r.get("next_sync_id").and_then(PObject::as_u64).unwrap_or(since);
        Ok((events, next))
    }

    /// All events after `since` up to the current head (bounded by `max_events`).
    pub fn changes_since(&mut self, path: &str, since: u64, head: u64, max_events: usize) -> Result<ChangeBatch> {
        let mut cursor = since;
        let mut events = Vec::new();
        let mut truncated = false;
        while cursor < head {
            let (mut evs, next) = self.pull_events(path, cursor)?;
            if next <= cursor {
                break; // no progress: the server has nothing more for us
            }
            if events.len() + evs.len() > max_events {
                evs.truncate(max_events - events.len());
                cursor = evs.last().map_or(cursor, |e: &Event| e.sync_id);
                events.extend(evs);
                truncated = true;
                break;
            }
            events.extend(evs);
            cursor = next;
        }
        Ok(ChangeBatch {
            since,
            until: cursor,
            events,
            truncated,
        })
    }
}

/// The write guard: `path` must be a clean absolute Drive path equal to or below one of `roots`.
pub fn write_path_allowed(roots: &[String], path: &str) -> Result<()> {
    if path.split('/').any(|seg| seg == ".." || seg == ".") || path.contains("//") || !path.starts_with('/') {
        bail!("refusing to write to {path:?}: not a clean absolute Drive path");
    }
    let p = path.trim_end_matches('/');
    if roots.iter().any(|r| p == r || p.starts_with(&format!("{r}/"))) {
        return Ok(());
    }
    bail!(
        "refusing to write to {}: writes are only allowed under {}",
        crate::paths::display(path),
        if roots.is_empty() {
            "nothing (read-only)".to_owned()
        } else {
            roots
                .iter()
                .map(|r| crate::paths::display(r))
                .collect::<Vec<_>>()
                .join(", ")
        }
    )
}

/// Every request: `@proto` header, `_action`, `_agent`, `session` (when logged in), then fields.
pub fn build_envelope(action: &str, agent: PObject, session: &str, fields: PObject) -> PObject {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut req = pmap! {
        "@proto" => pmap! {
            "type" => "header",
            "body-continue" => false,
            "date" => now,
            "version" => pmap! { "major" => 7u64, "minor" => 0u64 },
        },
        "_action" => action,
        "_agent" => agent,
    };
    if !session.is_empty() {
        req.insert("session", session);
    }
    if let PObject::Map(extra) = fields {
        for (k, v) in extra {
            req.insert(&k, v);
        }
    }
    req
}

#[derive(Debug, Serialize)]
/// Counts bytes written (experiments).
#[derive(Default)]
pub struct Counter(pub u64);

impl Write for Counter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0 += b.len() as u64;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Downloaded {
    /// Size announced by the server.
    pub size: u64,
    /// Bytes actually received.
    pub received: u64,
    /// Server content hash (MD4, hex).
    pub hash: String,
    pub sync_id: u64,
    pub path: String,
}

pub(crate) fn downloaded_reply(r: &PObject) -> Result<Downloaded> {
    downloaded(r)
}

fn downloaded(r: &PObject) -> Result<Downloaded> {
    let f = r
        .get("file")
        .context("download reply has no file (not a regular file?)")?;
    let len = match f.get("data") {
        Some(PObject::Binary { len }) | Some(PObject::BinaryEx { len, .. }) => *len,
        _ => 0,
    };
    Ok(Downloaded {
        size: f.u64_or("size", len),
        received: len,
        hash: f.str_or("hash", "").to_owned(),
        sync_id: r.u64_or("sync_id", 0),
        path: r.str_or("path", "").to_owned(),
    })
}

#[derive(Debug, Serialize)]
pub struct ChangeBatch {
    pub since: u64,
    /// Resume from here next time (`--since`).
    pub until: u64,
    pub events: Vec<Event>,
    pub truncated: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct Event {
    pub sync_id: u64,
    /// `modify` (create or change), `remove`, or `move` (rename/move).
    pub kind: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub file_id: String,
    pub file_type: String,
    pub size: u64,
    pub mtime: u64,
    pub hash: String,
    /// Non-empty when the change came from a Drive client session (empty for DSM/SMB/web changes).
    pub committer_session_id: String,
}

impl From<&PObject> for Event {
    fn from(o: &PObject) -> Self {
        let f = o.get("file");
        let fv = |k: &str| f.and_then(|f| f.get(k));
        let to = o.path("destination.path").and_then(PObject::as_str).map(str::to_owned);
        let path = o
            .path("source.path")
            .or_else(|| o.get("path"))
            .and_then(PObject::as_str)
            .unwrap_or("")
            .to_owned();
        Self {
            sync_id: o.u64_or("sync_id", 0),
            kind: o.str_or("type", "").to_owned(),
            path,
            to,
            file_id: id_string(o.get("file_id")),
            file_type: fv("file_type").and_then(PObject::as_str).unwrap_or("").to_owned(),
            size: fv("file_size").and_then(PObject::as_u64).unwrap_or(0),
            mtime: fv("mtime").and_then(PObject::as_u64).unwrap_or(0),
            hash: fv("file_hash").and_then(PObject::as_str).unwrap_or("").to_owned(),
            committer_session_id: o.str_or("committer_session_id", "").to_owned(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ServerInfo {
    pub server_name: String,
    pub host_name: String,
    pub package_version: String,
    pub dsm_version: String,
    pub protocol: String,
}

impl From<&PObject> for ServerInfo {
    fn from(r: &PObject) -> Self {
        let v = |o: Option<&PObject>, k: &str| o.and_then(|x| x.get(k)).and_then(PObject::as_u64).unwrap_or(0);
        let pkg = r.get("package_version");
        let dsm = r.get("dsm");
        Self {
            server_name: r.str_or("server_alias", "").to_owned(),
            host_name: r.str_or("host_name", "").to_owned(),
            package_version: format!(
                "{}.{}.{}-{}",
                v(pkg, "major"),
                v(pkg, "minor"),
                v(pkg, "mini"),
                v(pkg, "build")
            ),
            dsm_version: format!("{}.{}-{}", v(dsm, "major"), v(dsm, "minor"), v(dsm, "build")),
            protocol: r
                .path("@proto.version")
                .map(|p| format!("{}.{}", v(Some(p), "major"), v(Some(p), "minor")))
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct View {
    pub view_id: u64,
    pub name: String,
    pub file_id: String,
    pub can_sync: bool,
    pub can_download: bool,
}

impl From<&PObject> for View {
    fn from(o: &PObject) -> Self {
        let cap = |k: &str| {
            o.path(&format!("capabilities.{k}"))
                .and_then(PObject::as_bool)
                .unwrap_or(false)
        };
        Self {
            view_id: o.u64_or("view_id", 0),
            name: o.str_or("name", "").to_owned(),
            file_id: id_string(o.get("file_id")),
            can_sync: cap("can_sync"),
            can_download: cap("can_download"),
        }
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct Node {
    pub path: String,
    pub name: String,
    pub file_type: String,
    pub size: u64,
    pub mtime: u64,
    pub sync_id: u64,
    /// Newest sync id inside this node (folders); equals `sync_id` for files.
    pub max_id: u64,
    pub file_id: String,
    pub hash: String,
    pub removed: bool,
}

impl From<&PObject> for Node {
    fn from(o: &PObject) -> Self {
        let file_type = match o.get("file_type").or_else(|| o.get("type")) {
            Some(PObject::Str(s)) => s.clone(),
            Some(PObject::Int(n)) => format!("{n}"),
            _ => String::new(),
        };
        Self {
            path: o.str_or("path", "").to_owned(),
            name: o.str_or("name", "").to_owned(),
            file_type,
            size: o
                .get("file_size")
                .or_else(|| o.get("size"))
                .and_then(PObject::as_u64)
                .unwrap_or(0),
            mtime: o
                .get("mtime")
                .or_else(|| o.get("modified_time"))
                .and_then(PObject::as_u64)
                .unwrap_or(0),
            sync_id: o.u64_or("sync_id", 0),
            max_id: o
                .get("max_id")
                .and_then(PObject::as_u64)
                .unwrap_or_else(|| o.u64_or("sync_id", 0)),
            file_id: id_string(o.get("file_id")),
            hash: o
                .get("file_hash")
                .or_else(|| o.get("hash"))
                .and_then(PObject::as_str)
                .unwrap_or("")
                .to_owned(),
            removed: o
                .get("is_removed")
                .or_else(|| o.get("removed"))
                .and_then(PObject::as_bool)
                .unwrap_or(false),
        }
    }
}

impl Node {
    pub fn is_dir(&self) -> bool {
        matches!(self.file_type.as_str(), "dir" | "folder")
    }
}

/// `file_id` is a decimal string in some replies and an integer in others.
pub fn id_string(o: Option<&PObject>) -> String {
    match o {
        Some(PObject::Str(s)) => s.clone(),
        Some(PObject::Int(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// A random RFC 4122 v4 UUID for this CLI's device identity.
pub fn new_uuid() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS random generator");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_actions_are_refused() {
        for a in [
            "upload",
            "batch_remove",
            "batch_move",
            "edit_locking_on_node",
            "update_settings",
            "unlink_connection",
        ] {
            assert!(Client::check_allowed(a).is_err(), "{a}");
        }
        assert!(Client::check_allowed("list").is_ok());
    }

    #[test]
    fn node_parsing_tolerates_variants() {
        let n = Node::from(&pmap! { "name" => "a", "file_type" => "dir", "file_id" => 42u64, "file_size" => 0u64 });
        assert!(n.is_dir());
        assert_eq!(n.file_id, "42");
        let n = Node::from(&pmap! { "name" => "b", "type" => "file", "size" => 7u64, "removed" => true });
        assert_eq!(n.size, 7);
        assert!(n.removed);
    }

    #[test]
    fn write_guard() {
        let roots = vec!["/mydrive/sdrive-test".to_string()];
        let ok = |p: &str| write_path_allowed(&roots, p).is_ok();
        assert!(ok("/mydrive/sdrive-test"));
        assert!(ok("/mydrive/sdrive-test/"));
        assert!(ok("/mydrive/sdrive-test/a/b.txt"));
        assert!(!ok("/mydrive/sdrive-testx/a"));
        assert!(!ok("/mydrive/sdrive-test/../Books"));
        assert!(!ok("/mydrive/sdrive-test/./a"));
        assert!(!ok("/mydrive/sdrive-test//a"));
        assert!(!ok("/mydrive/Books/a"));
        assert!(!ok("mydrive/sdrive-test/a"));
        assert!(
            write_path_allowed(&[], "/mydrive/sdrive-test/a").is_err(),
            "no roots = read-only"
        );
        for a in WRITE_ACTIONS {
            assert!(
                Client::check_allowed(a).is_err(),
                "{a} must not be reachable through call/raw"
            );
        }
    }

    #[test]
    fn auth_request_carries_agent_and_header() {
        let req = build_envelope(
            "auth",
            pmap! { "version" => pmap!{ "build" => CLIENT_BUILD } },
            "",
            pmap! { "username" => "u" },
        );
        assert_eq!(
            req.path("_agent.version.build").and_then(PObject::as_u64),
            Some(CLIENT_BUILD)
        );
        assert_eq!(req.path("@proto.version.major").and_then(PObject::as_u64), Some(7));
        assert_eq!(req.str_or("_action", ""), "auth");
        assert!(req.get("session").is_none(), "no session field before login");
    }

    #[test]
    fn event_parsing() {
        let m = Event::from(&pmap! {
            "type" => "move", "sync_id" => 5u64, "file_id" => 9u64, "path" => "/a",
            "source" => pmap!{ "path" => "/a" }, "destination" => pmap!{ "path" => "/b" },
            "file" => pmap!{ "file_type" => "file", "file_size" => 3u64, "file_hash" => "h" },
        });
        assert_eq!(
            (m.kind.as_str(), m.path.as_str(), m.to.as_deref()),
            ("move", "/a", Some("/b"))
        );
        assert_eq!((m.size, m.file_id.as_str(), m.hash.as_str()), (3, "9", "h"));
    }

    #[test]
    fn uuid_shape() {
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
