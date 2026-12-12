//! Links and previous versions of a file (what Finder's Get Link and Browse Previous Versions
//! show). See PROTOCOL.md, "Links and versions".
//!
//! - A Drive file always has a link, `<base>/d/f/<permanent_link>`. Who may open it is the
//!   file's sharing: private (only people it is shared with), anyone in the organisation
//!   (`internal`) or anyone with the link (`public`), each as viewer, commenter or editor.
//! - A "protected" link is a second link, `…/d/s/<sharing_link>`, with an optional password and
//!   expiry date (Drive's advanced sharing).
//! - Versions: `list_version_v2`; an older version downloads with `download` + `target_sync_id`.

use std::io::Write;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::client::{Client, Downloaded, id_string};
use crate::pmap;
use crate::pobject::PObject;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Permission {
    /// `user`, `group`, `internal` or `public`.
    pub kind: String,
    /// `viewer`, `commenter`, `editor`, … (`denied` blocks).
    pub role: String,
    pub id: u64,
    /// Who (users and groups).
    pub name: String,
    /// Comes from a parent folder (changed there, not here).
    pub inherited: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub file_id: String,
    pub name: String,
    /// Drive path (`/mydrive/a/b.txt`).
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub sync_id: u64,
    pub permanent_link: String,
    pub can_share: bool,
    pub shared_with: Vec<Permission>,
    /// Has a protected (advanced) link.
    pub adv_shared: bool,
    pub owner: String,
}

/// Who can open the file's link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Audience {
    /// Only the people the file is shared with.
    Private,
    /// Anyone signed in to this NAS.
    Internal,
    /// Anyone with the link.
    Public,
}

impl Audience {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "private" => Self::Private,
            "internal" => Self::Internal,
            "public" => Self::Public,
            _ => bail!("unknown access {s:?} (private, internal or public)"),
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Internal => "internal",
            Self::Public => "public",
        }
    }
}

pub const ROLES: &[&str] = &["viewer", "commenter", "editor"];

impl FileInfo {
    /// The broadest of the link permissions (public over internal), with its role.
    pub fn audience(&self) -> (Audience, String) {
        for kind in ["public", "internal"] {
            if let Some(p) = self.shared_with.iter().find(|p| p.kind == kind && p.role != "denied") {
                return (Audience::parse(kind).unwrap_or(Audience::Private), p.role.clone());
            }
        }
        (Audience::Private, "viewer".into())
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ProtectedLink {
    pub url: String,
    pub sharing_link: String,
    pub role: String,
    pub has_password: bool,
    /// Unix seconds; 0 = never expires.
    pub due_date: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Version {
    /// The version's sync id (what `download_version` takes).
    pub id: u64,
    pub size: u64,
    /// When this version was saved on the NAS.
    pub created: u64,
    /// The file's modification date in this version.
    pub modified: u64,
    pub editor: String,
    pub hash: String,
}

fn info_from(n: &PObject) -> FileInfo {
    let shared_with = n
        .get("shared_with")
        .and_then(PObject::as_array)
        .unwrap_or(&[])
        .iter()
        .map(|p| {
            let member = p.get("member");
            let pick = |k: &str| {
                p.get(k)
                    .or_else(|| member.and_then(|m| m.get(k)))
                    .and_then(PObject::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let kind = {
                let t = pick("type");
                if t.is_empty() { "user".into() } else { t }
            };
            let name = [pick("nickname"), pick("display_name"), pick("name")]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            Permission {
                kind,
                role: pick("role"),
                id: p.u64_or("permission_id", 0),
                name,
                inherited: p.get("inherited").and_then(PObject::as_bool).unwrap_or(false)
                    || p.u64_or("inherited", 0) != 0,
            }
        })
        .collect();
    let caps = n.get("capabilities");
    FileInfo {
        file_id: id_string(n.get("file_id")),
        name: n.str_or("name", "").to_owned(),
        path: n.str_or("display_path", "").to_owned(),
        dir: n.str_or("file_type", "") == "dir",
        size: n.u64_or("size", 0),
        sync_id: n.u64_or("sync_id", 0),
        permanent_link: n.str_or("permanent_link", "").to_owned(),
        can_share: caps.is_some_and(|c| c.u64_or("can_share", 0) != 0),
        shared_with,
        adv_shared: n.u64_or("adv_shared", 0) != 0,
        owner: n
            .get("owner")
            .map(|o| o.str_or("nickname", o.str_or("name", "")).to_owned())
            .unwrap_or_default(),
    }
}

impl Client {
    /// `id:<file_id>` for any path form (`get_file_info` and friends want a node id).
    pub fn id_path(&mut self, path: &str) -> Result<String> {
        if path.starts_with("id:") {
            return Ok(path.to_owned());
        }
        let n = self.stat(path)?;
        let id = id_string(n.get("file_id"));
        if id.is_empty() {
            bail!("{path}: no file id");
        }
        Ok(format!("id:{id}"))
    }

    pub fn file_info(&mut self, path: &str) -> Result<FileInfo> {
        let p = self.id_path(path)?;
        let mut r = self.call("get_file_info", pmap! { "path" => p })?;
        let n = r.remove("node").unwrap_or(r);
        Ok(info_from(&n))
    }

    /// Start of every link (`https://host/…`), as the NAS builds it for this connection: its
    /// own portal address when one is set, else QuickConnect.
    pub fn link_base(&mut self) -> Result<String> {
        let (host, qc) = self.hosts();
        let mut tries = vec![host];
        if let Some(id) = qc {
            tries.push(format!("{id}.quickconnect.to"));
        }
        let mut last = None;
        for h in tries {
            match self.call("get_base_url", pmap! { "host" => h, "https" => true }) {
                Ok(r) => {
                    let b = r.str_or("base_url", "").trim_end_matches('/').to_owned();
                    if !b.is_empty() {
                        return Ok(b);
                    }
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("the NAS gave no link address")))
    }

    /// Writes on sharing are allowed where file writes are (the --write-root guard).
    fn share_target(&mut self, info: &FileInfo) -> Result<String> {
        if info.path.is_empty() {
            bail!("the NAS did not say where {} is", info.name);
        }
        self.check_write_path(&info.path)?;
        Ok(format!("id:{}", info.file_id))
    }

    /// Set who can open the link. `role` is one of `ROLES` (ignored for private).
    pub fn set_audience(&mut self, info: &FileInfo, audience: Audience, role: &str) -> Result<FileInfo> {
        if !ROLES.contains(&role) {
            bail!("unknown role {role:?} (viewer, commenter or editor)");
        }
        if !info.can_share {
            bail!("you may not change the sharing of {}", info.name);
        }
        let target = self.share_target(info)?;
        let mut perms = Vec::new();
        for p in &info.shared_with {
            if (p.kind == "public" || p.kind == "internal") && !p.inherited && p.kind != audience.as_str() {
                perms.push(pmap! {
                    "action" => "delete",
                    "permission_id" => p.id,
                    "member" => pmap! { "type" => p.kind.clone() },
                    "role" => p.role.clone(),
                });
            }
        }
        if audience != Audience::Private {
            perms.push(pmap! {
                "action" => "update",
                "member" => pmap! { "type" => audience.as_str() },
                "role" => role,
            });
        }
        if !perms.is_empty() {
            let path = info.path.clone();
            self.write(
                "update_sharing",
                &[&path],
                pmap! { "path" => target.clone(), "permissions" => PObject::Array(perms) },
            )?;
        }
        self.file_info(&target)
    }

    fn adv_fields(&mut self, target: &str) -> PObject {
        let (host, _) = self.hosts();
        pmap! { "path" => target, "host" => host, "use_https" => true }
    }

    fn adv_from(r: &PObject) -> ProtectedLink {
        let l = r.get("link").unwrap_or(r);
        ProtectedLink {
            url: r.str_or("url", l.str_or("url", "")).to_owned(),
            sharing_link: l.str_or("sharing_link", "").to_owned(),
            role: l.str_or("role", "").to_owned(),
            has_password: !l.str_or("protect_password", "").is_empty(),
            due_date: l.u64_or("due_date", 0),
        }
    }

    /// The protected link, if the file has one.
    pub fn protected_link(&mut self, info: &FileInfo) -> Result<Option<ProtectedLink>> {
        let f = self.adv_fields(&format!("id:{}", info.file_id));
        match self.call("get_advance_sharing", f) {
            Ok(r) => Ok(Some(Self::adv_from(&r))),
            Err(e) if format!("{e:#}").contains("not created") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Create or change the protected link. `password`: None keeps it, Some("") removes it.
    /// `due_date`: None keeps it, Some(0) = never expires.
    pub fn set_protected_link(
        &mut self,
        info: &FileInfo,
        role: &str,
        password: Option<&str>,
        due_date: Option<u64>,
    ) -> Result<ProtectedLink> {
        let target = self.share_target(info)?;
        let path = info.path.clone();
        let current = match self.protected_link(info)? {
            Some(l) => l,
            None => {
                let f = self.adv_fields(&target);
                let r = self.write("create_advance_sharing", &[&path], f)?;
                Self::adv_from(&r)
            }
        };
        if current.sharing_link.is_empty() {
            bail!("the NAS created no protected link");
        }
        // The fields sit next to `path` (the official client's names; a nested `link` map is
        // refused with "Missing sharing_link").
        let mut f = self.adv_fields(&target);
        f.insert("sharing_link", current.sharing_link.clone());
        f.insert("role", role);
        if let Some(pw) = password {
            f.insert("protect_password", pw);
        }
        f.insert("due_date", due_date.unwrap_or(current.due_date));
        self.write("update_advance_sharing", &[&path], f)?;
        self.protected_link(info)?.context("the protected link disappeared")
    }

    pub fn delete_protected_link(&mut self, info: &FileInfo) -> Result<()> {
        let target = self.share_target(info)?;
        let Some(cur) = self.protected_link(info)? else {
            return Ok(());
        };
        let path = info.path.clone();
        self.write(
            "delete_advance_sharing",
            &[&path],
            pmap! { "path" => target, "sharing_link" => cur.sharing_link },
        )?;
        Ok(())
    }

    /// Versions of a file, newest first.
    pub fn versions(&mut self, path: &str) -> Result<Vec<Version>> {
        let p = self.id_path(path)?;
        let r = self.call("list_version_v2", pmap! { "path" => p })?;
        let mut out: Vec<Version> = r
            .get("items")
            .and_then(PObject::as_array)
            .unwrap_or(&[])
            .iter()
            .map(|v| Version {
                id: v
                    .str_or("version_id", "")
                    .parse()
                    .unwrap_or_else(|_| v.u64_or("version_id", 0)),
                size: v.u64_or("size", 0),
                created: v.u64_or("created_time", 0),
                modified: v.u64_or("modified_time", 0),
                editor: [
                    v.str_or("editor_nickname", ""),
                    v.str_or("editor_display_name", ""),
                    v.str_or("editor", ""),
                ]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_owned(),
                hash: v.str_or("hash", "").to_owned(),
            })
            .filter(|v| v.id != 0)
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.id));
        Ok(out)
    }

    /// The content of one version of a file (`version` from `versions`).
    pub fn download_version(&mut self, file_id: &str, version: u64, sink: &mut dyn Write) -> Result<Downloaded> {
        let r = self.call_sink(
            "download",
            pmap! {
                "path" => format!("id:{file_id}"), "sync_id" => 0u64,
                "target_sync_id" => version, "file" => pmap! { "offset" => 0u64 },
            },
            sink,
        )?;
        crate::client::downloaded_reply(&r)
    }
}

/// Unix seconds of a `YYYY-MM-DD` date at 23:59:59 local time (the end of that day).
pub fn end_of_day(date: &str) -> Result<u64> {
    let parts: Vec<i64> = date
        .trim()
        .split('-')
        .map(|p| p.parse().with_context(|| format!("bad date {date:?} (YYYY-MM-DD)")))
        .collect::<Result<_>>()?;
    let [y, m, d] = parts[..] else {
        bail!("bad date {date:?} (YYYY-MM-DD)")
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        bail!("bad date {date:?}");
    }
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let t = days * 86_400 + 86_399 - crate::sync::local_utc_offset();
    Ok(t.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audience_prefers_public() {
        let mut i = FileInfo {
            file_id: "1".into(),
            name: "a".into(),
            path: "/mydrive/a".into(),
            dir: false,
            size: 0,
            sync_id: 1,
            permanent_link: "x".into(),
            can_share: true,
            shared_with: vec![],
            adv_shared: false,
            owner: String::new(),
        };
        assert_eq!(i.audience().0, Audience::Private);
        i.shared_with.push(Permission {
            kind: "internal".into(),
            role: "editor".into(),
            id: 1,
            name: String::new(),
            inherited: false,
        });
        i.shared_with.push(Permission {
            kind: "public".into(),
            role: "viewer".into(),
            id: 2,
            name: String::new(),
            inherited: false,
        });
        assert_eq!(i.audience(), (Audience::Public, "viewer".into()));
    }

    #[test]
    fn dates() {
        let off = crate::sync::local_utc_offset();
        assert_eq!(end_of_day("1970-01-01").unwrap() as i64, 86_399 - off);
        assert_eq!(end_of_day("2026-12-31").unwrap() as i64, 1_798_761_599 - off);
        assert!(end_of_day("2026-13-01").is_err());
    }
}
