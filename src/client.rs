//! High-level, **read-only** Drive client.
//!
//! Every request goes through [`Client::call`], which refuses any action that is not on the
//! read-only allow-list below. Upload, delete, move, rename, lock and settings actions exist in
//! the protocol (see `PROTOCOL.md`) but cannot be sent by this build.

use std::io::Write;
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
    "get_quota",
    "list_node_locking",
    // Phase 2: reading file content. The reply streams the bytes; nothing changes on the NAS.
    "download",
    // Resumable download: asks the server for a temporary transfer token (no file is changed).
    "resume_get_token",
    "resume_download",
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
    pub server: Option<PObject>,
}

impl Client {
    /// Open a TLS channel. No session yet.
    pub fn open(opts: ConnectOptions) -> Result<Self> {
        let mut ch = Channel::connect(&opts.host, opts.port, opts.trust.clone(), opts.timeout)?;
        ch.trace = opts.trace;
        Ok(Self {
            ch,
            opts,
            session: String::new(),
            restore_id: String::new(),
            own_session: false,
            profile_digest: None,
            server: None,
        })
    }

    /// Replace the channel with a fresh one (same server, trust and session). Needed after an
    /// error in the middle of a reply, which leaves the old stream out of sync.
    pub fn reconnect(&mut self) -> Result<()> {
        let mut ch = Channel::connect(
            &self.opts.host,
            self.opts.port,
            self.opts.trust.clone(),
            self.opts.timeout,
        )?;
        ch.trace = self.opts.trace;
        self.ch = ch;
        Ok(())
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
        const PAGE: u64 = 1000; // note: `limit: 0` returns an empty page, not "everything"
        let mut out = Vec::new();
        loop {
            let r = self.call(
                "list",
                pmap! {
                    "path" => path,
                    "list_dir_only" => false,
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
