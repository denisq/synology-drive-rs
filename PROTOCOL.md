# Synology Drive sync protocol (as used by Drive Client 8.2.1)

What this file covers: how the official Synology Drive Client talks to Synology Drive Server, as
far as this project has confirmed it. Each statement is tagged:

- **[live]**: seen on the wire against Drive Server 4.0.4-17894 on DSM 7.4 (DS220+), using this
  repository's `sdrive` tool.
- **[bin]**: read from the v8.2.1 client binaries (internal version 4.2.1 build 20062, arm64 slice,
  not stripped) with `nm -C`, `otool -tV` and `strings`.
- **[prior]**: taken from the prior art below and not re-checked yet.

## Prior art and credits

- Miguel Piedrafita, *Reverse engineering of the Synology Drive sync protocol (Sproto)*, a gist
  written against client 4.0 build 17889:
  <https://gist.github.com/m1guelpf/f807fea7d64b461cff455de71d76c9b2>
- The same author's Rust crate [`sproto`](https://github.com/m1guelpf/sproto) 0.1.0 (MIT): async
  (tokio + rustls) client with `list_team_folder`, `list`, `list_sync_to_device` and `download`.

`src/pobject.rs` adapts the crate's encoder/decoder and test vectors under its MIT licence
(attribution in the file header and in the README). Section 9 lists where this document differs
from the prior art.

## 1. Transport

| | |
|---|---|
| Port | TCP **6690** on the NAS **[live]** |
| Encryption | Plain TCP until the client asks for TLS with `encrypt_channel`, then TLS on the same socket **[live]** |
| TLS library (client) | OpenSSL 1.1 (`ssl_socket.cpp`, `libsynocat`) **[bin]** |
| Remote access | QuickConnect lookup via `global.quickconnect.to`, relay tunnels, and UDP hole punching through `cloud-drive-connect` (`punchd`, localhost port in `client.conf`) **[bin]** |

**QuickConnect lookup [live].** `POST https://global.quickconnect.to/Serv.php` with JSON
`{"version": 1, "command": "get_server_info", "stop_when_error": false, "stop_when_success": false,
"id": "cloudstation", "serverID": "<QuickConnect ID>", "is_gofile": false}`. The reply's `server`
object lists the NAS's LAN interfaces (`interface[].ip`), `external.ip`, `ddns` and the host name;
`service` gives `port` (6690) and `ext_port` (the router-forwarded port, set by UPnP or by hand;
it can differ from 6690); `smartdns` gives host names that resolve to the LAN and WAN addresses.
A client tries the LAN addresses first, then the WAN address / DDNS on `ext_port`, then on
`port`. Measured away from home: the LAN address timed out, the DDNS name on `ext_port`
answered, and TLS + `auth` worked as on the LAN (the certificate pin is the same).

**Relay [live].** When nothing direct answers, send the same body with
`"command": "request_tunnel"` (and `"stop_when_success": true`) to `https://<env.control_host>/Serv.php`
(the region's control server, e.g. `dec.quickconnect.to`). The reply repeats the server info and
adds `service.relay_ip`, `relay_ipv6`, `relay_dn` (`synr-<region>.<ID>.direct.quickconnect.to`)
and `relay_port` (a port allocated for this NAS's Drive service). The relay is a **plain TCP
forwarder**: the `encrypt_channel` frame sent to `relay_ip:relay_port` gets the same 307-byte
reply as the NAS gives on the LAN, and TLS (same pinned certificate), `auth` and every action
work unchanged, end to end, so the relay only sees TLS. Measured: about 60 KB/s each way
(2 MB up in 34 s, down in about 50 s), fine for documents, slow for media. The official client
also has hole punching (`cloud-drive-connect` = `punchd`, UDT over UDP, `udp_punch_port`) and an
HTTP-upgrade tunnel through `tunnel-proxy.synology.com` (`GET /syno-tunnel`, `Upgrade:
SynologyTunnel`, `X-Target-Host/Port`, `X-AuthToken`); sdrive implements neither. The official
address finder (`conn-finder`) tries, in order: IP/DNS as typed, cached QuickConnect info,
SmartDNS, hole punching, QuickConnect addresses, DDNS, relay tunnel. `src/quickconnect.rs`.

Connection set-up **[live]**:

1. `connect()` to `nas:6690`.
2. Send a framed request (section 2) with command byte `0x16` and body `{"action":"encrypt_channel"}`.
3. Read one bare `PObject` reply. A `{"error":…}` reply means no TLS.
4. Run a TLS client handshake on the same socket. All further traffic is inside TLS.

**Certificate trust.** DSM normally presents a self-signed certificate. The official client does
not use a CA chain: it stores the certificate's `signatureValue` bytes (the BIT STRING at the end
of the X.509 DER) as colon hex in `connection_table.ssl_signature` (256 bytes for RSA-2048) and
compares them on every connection **[live]**: `sdrive` pins the same bytes and the handshake
succeeds. `ssl_allow_untrust=1` records that the user accepted a non-CA certificate. When the pin
does not match, the UI logs `session auth fail: ERR_SSL_VERIFY_FAIL` and asks the user again
**[bin, logs]**.

## 2. Framing

Every **request** is an 8-byte header followed by exactly one `PObject` **[live]**:

```
offset size  value
0      4     25 52 18 14        magic (0x25521814, big-endian)
4      1     46                 protocol version 70 = 7.0 (server accepts 70..79)
5      1     command byte       see below
6      2     00 00              length: always 0, the PObject is self-delimiting
8      …     PObject
```

Every **reply** is one bare `PObject` with no header **[live]**. Two special cases:

- `{"type":"keep_alive"}` objects may arrive in between; skip them **[prior]**.
- A reply with `@proto.body-continue = 1` is followed by more `PObject`s whose array fields extend
  the first one, until one has `body-continue = 0` **[prior]**. Nothing seen so far used this.

Command bytes **[live]**: `0x16` encrypt_channel, `0x12` auth, `0x19` query_server_info, `0x1a`
list-type actions, `0x01` everything else. The daemon's `ProtocolClient` sends most actions with
`0x01` and the server accepted every action tested here with the byte above **[live]**. The
legacy "section" protocol (`ProtoWriteSection`, `SPROTO_ID_*` tags) still exists in the binary but
is not used for any of the actions below **[prior, bin]**.

Every reply carries `alive` (seconds the server keeps the idle channel open: 150 here) and
`type: "response"` **[live]**.

## 3. `PObject` encoding (`PStream`)

`PObject` is a tagged union with six kinds: null, unsigned 64-bit integer, string, array, map
(sorted keys), binary file content, and `binary_ex` (binary + hash) **[bin]**: the template
instances of `PStream::Recv<T>` are exactly `unsigned long long`, `std::string`, `vector`, `map`,
`binary_type`, `binary_ex_type`. There is **no boolean and no floating point**: booleans travel
as `0`/`1`.

| tag | kind | encoding (all big-endian) |
|---|---|---|
| `00` | null | `00 00` |
| `01` | integer | `01 n v…` with `n` ∈ {1,2,4,8}; the encoder picks the smallest width, decoders must accept any |
| `10` | string | `10 len16 bytes` (UTF-8, max 65 535 bytes) |
| `30` | binary | `30 len64 raw-bytes` (file content streamed inline) |
| `40` | end | closes an array, map or binary_ex |
| `41` | array | `41 value… 40` |
| `42` | map | `42 (string-key value)… 40` |
| `43` | binary_ex | `43 "binary" <30…> "send_hash" <string> 40` |

**Map keys starting with `_` lose the underscore on the wire** (`_action` is sent as `action`):
`PStream::Send(const std::string&)`, which is used for keys, compares the first byte with `0x5f`
and skips it; `Send(SimpleString)`, used for values, does not **[bin]**. Negative numbers (error
codes) arrive as 8-byte two's complement **[live]**. Maximum nesting depth 256 **[bin]**.

Worked example, `{"_action":"list"}`:

```
42  10 00 06 61 63 74 69 6f 6e  10 00 04 6c 69 73 74  40
map "action"                    "list"                end
```

## 4. Request envelope

Requests built by the client look like this **[live]**:

```json
{
  "@proto":  { "type": "header", "body-continue": 0, "date": 1796165317,
               "version": { "major": 7, "minor": 0 } },
  "_action": "list",
  "_agent":  { "platform": "mac", "type": "drive", "device_uuid": "<uuid>",
               "restore_id": "<server database id>",
               "version": { "major": 4, "minor": 2, "mini": 1, "build": 20062 } },
  "session": "<32 hex chars>",
  "...":     "action-specific fields"
}
```

Paths are **Drive paths** **[live]**: `/mydrive/...` for the user's home ("My Drive") and
`/team-folders/<name>/...` for team folders. With such a path no `view_id` is needed. Paths
returned by the server (in nodes and events) are relative to that root, e.g. `/Documents/a.txt`.
The daemon also uses `{"view_id": N, "path": "/..."}` and `"path": "id:<file_id>"` (server build
≥ 12001) **[live for view_id and id:, prior for the build gate]**.

## 5. Authentication and sessions

**Password login** **[prior, bin strings]**, command byte `0x12`:

```json
→ { "_action": "auth", "client": "SynologyDriveClient", "client_type": "drive",
    "client_version": "4.2.1-20062", "dry_run": 0, "renew_session": "",
    "username": "<user>", "password": "<password>", "otp": "<2FA code or empty>" }
← { "session": "<token>", "server_id": "...", ... }
```

Other auth modes exist in the binaries: `renew_session`, RSA key pairing (`pem.key_fingerprint`,
`pem.salt`, `pem.signature`), `sharing_token`, `sudo` **[bin strings, prior]**. The installed client
uses a plain session token: `private_key_pem` and `public_key_fingerprint` are empty in its database.

**Session token.** 32 hex characters, stored in clear text in
`~/Library/Application Support/SynologyDrive/data/db/sys.sqlite`, `connection_table.session`, and
also printed in clear text in `daemon.log` every time the daemon looks for a connection.

**Reusing the official client's token [live].** Sending the token in the `session` field of a new
TLS channel, with a different `device_uuid` and without any `connect`/`auth` step, works for every
read action listed in section 6. The official client showed no reaction (no new log lines or
errors). `sdrive --auth official` does this. Each sync pair (`connection_table` row) has its own
token. Unlinking a pair in the UI wipes the token on the server (`unlink_connection`, see
`CURRENT-CLIENT.md`), after which requests fail with `0x4003` **[prior]**.

**`connect` handshake.** The daemon's `ProtocolClient::Connect` sends a `connect` action with
command `0x0E` on each new channel and checks the server's package build **[prior]**. The server
does not require it for read actions **[live]**. `sdrive` never sends it.

## 6. Actions

Allow-listed in `sdrive` (read-only) and confirmed live unless marked otherwise:

| action | fields (request) | reply (main fields) |
|---|---|---|
| `encrypt_channel` | – | `{}` or `error` |
| `query_server_info` | `get_all: 1` | `server_alias`, `host_name`, `package_version{major,minor,mini,build}`, `dsm{…}`, `protocol_version`, `database_restore_id`, `database_serial`, `server_id` |
| `query_user_info` | – | `name`, `nickname`, `uid`, `gid`, `is_admin_group`, `enable_mydrive`, `mydrive_keep_versions`, … |
| `list_team_folder` | `offset`, `limit` (**must be > 0**), `sort_by`, `sort_direction` | `view_list[]`: `view_id`, `name`, `file_id`, `capabilities{…}`, `enable_versioning`, `keep_versions`, `disable_download`. My Drive is **not** in this list |
| `list` | `path`, `list_dir_only`, `merge_local`, `search_criteria{offset, limit, sort_by, sort_direction}` | `node_list[]`, `total_count` |
| `query_node` | `path` | `node{…}` (same fields as a list entry, plus `node_locking`) |
| `get_max_sync_id` | `path` or `view_id` | `max_sync_id`: the newest `sync_id` among nodes that **still exist** below the path. **Not the journal head**: deletions don't raise it (seen live: 2971433 while two `remove` events at 2971434–35 existed), and for a sub-folder it is that subtree's newest node |
| `pull_event` as head query | `path`, `sync_id: 2^62` | `next_sync_id` = the real journal head of the view (also for a sub-folder path), no events |
| `long_poll` | see §7 | `changes[]`, `profile_changed`, `profile_digest`, `notification` (verified on an own session) |
| `pull_event` | `path`, `sync_id`, `recursive` | `event_list[]`, `next_sync_id` (section 7) |
| `get_file_info` | `path: "id:<file_id>"` | `node{…}`; with a plain path: `0x7000 "This API must have node id"` |
| `download` | `path: "id:<file_id>"`, `sync_id: 0`, `file: {offset: 0}` | metadata + content inline (section 6, Download) |
| `resume_get_token` | no fields (the official client sends none) | `resume_token` (32 hex); see Download, Resume |
| `resume_download` | `download` fields + `_resume_token` + `file.offset` | like `download`, from `file.offset` on; see Download, Resume |
| `resume_get_status` | `_resume_token` | `file.offset`: bytes of a broken `resume_upload` the NAS kept |
| `list_node_locking` | `view_id` | `items[]`, `total` |
| `list_version` | `path: "id:<file_id>"` | `items[]`: `sync_id`, `file{hash,size}`, `mtime{mtime}`, `ctime`, `client_id` **[live]** |
| `list_version_v2` | `path: "id:<file_id>"` | `items[]`: `version_id` (string, = that version's `sync_id`), `size`, `hash`, `created_time`, `modified_time`, `editor`, `editor_nickname`, `editor_uid` **[live]** |
| `get_base_url` | `host` (the address the client uses), `https: true` | `base_url`: start of the NAS's links (its own portal address if set, else `https://<id>.quickconnect.to`); `0x7000 "missing host / https"`, `"host malformed"` **[live]** |
| `get_advance_sharing` | `path: "id:…"`, `host`, `use_https` | `url`, `sharing_link`, `permanent_id`, `role`, `uid`, `protect_password`, `due_date`; `0xc010 "sharing link not created"` when none **[live]** |
| `list_settings` | none | Drive sharing settings: `sharing_level`, `sharing_permission{public_sharing, internal_link_sharing, …}`, `sharing_link_options[]` **[live]** |
| `list_sync_to_device`, `list_v2`, `get_quota` | see prior art | allow-listed but **not yet exercised** |

A **node** (list entry) has **[live]**: `name`, `path`, `file_type` (`file`/`dir`), `file_size`,
`file_hash` (32 hex: the **MD4** of the content, see below), `mtime` and `access_time` (Unix seconds), `sync_id`,
`max_id`, `change_id`, `node_id`, `file_id` (decimal string), `parent_id`, `permanent_link`,
`is_removed`, `exec_bit`, `mac_attribute_hash/size`, `unix_perm_uid/gid/mode`, `syno_acl`,
`syno_acl_hash`, `share_priv_*`, `privilege` (`read-write`, …), `capabilities{can_read, can_write,
can_delete, can_rename, can_share, can_sync, can_lock, …}`.

**Write actions** in the binaries **[bin strings]** (sdrive sends only `upload`, `resume_upload`, `rename` and `remove`, and only under its write roots, see Writes): `upload`,
`resume_upload`, `resume_get_token`, `upload_from_dsm`, `batch_remove`, `batch_move`,
`batch_copy`, `batch_restore`, `restore`, `create`, `update_file_info`, `edit_locking_on_node`,
`get_and_lock`, `lock_file`, `request_unlock`, `edit_label_on_node`, `edit_star_on_node`, sharing
(`create_advance_sharing`, `update_sharing`, …), `update_settings`, `unlink_connection`,
`remove_session`.
Read actions not tried yet: `batch_download`, `list_trash`,
`list_lock_under_path`, `list_node_ancestor`, `get_view`, `search_file`, `recent`,
`list_shared_with_me`, `pull_node_locking_event`, `get_thumbnail`.

### Download [live, phase 2]

```json
→ { "_action": "download", "path": "id:<file_id>", "sync_id": 0, "file": { "offset": 0 } }
← { "path": "/Books/a.epub", "file_id": "…", "file_type": "file", "sync_id": …, "max_id": …,
    "parent_id": "…", "permanent_link": "…",
    "file": { "data": <tag 30: u64 length + raw bytes>, "size": 7549623,
              "hash": "<md4 hex>", "is_delta": 0, "refer": 0 },
    "exec_bit": {…}, "unix_perm": {…}, "synology_acl": {…}, "share_priv": {…} }
```

- The content is **inline in the reply**, at `file.data`, as one binary value; the decoder streams
  it to disk while it parses the rest of the map. Tested up to 48 MB per file (410 MB in one run).
  Files over 512 KiB need nothing special.
- The reply has **no mtime**: take it from the listing (`mtime`) or the event (`file.mtime`).
- **`file_hash` / `file.hash` is the MD4 of the content.** Shown by the empty file
  (`31d6cfe0d16ae931b73c59d7e0c089c0` = MD4("")) and checked on every file downloaded since
  (~60 files, 0 mismatches); MD5 never matched. Hashing is rsync heritage (`RSRollingChecksum`,
  `rsapi`). `sdrive` checks MD4 while streaming and again in `sdrive verify`.
- **`file.offset` is ignored** by `download`: the server always sends the whole file.
- **Resume [live, bin]**: the official sequence (`DownloadRemoteHandler::PrepareDownloadRequest`
  → `ResumableDownload` → `GetResumeDownloadToken` / `ContinueResumeDownload` → `ResumeDownload`):

  ```json
  → { "_action": "resume_get_token" }                         ← { "resume_token": "<32 hex>" }
  → { "_action": "resume_download", "path": "id:<file_id>", "sync_id": 0,
      "_resume_token": "<token>", "file": { "offset": 0 } }    ← like download
    … connection drops after N bytes …
  → (new connection, same request with "file": { "offset": N })  ← only bytes N.. of the file
  ```

  Tested: cut at 1 MiB of 8 MB, resumed after 0, 10, 30 and 60 s, got exactly the missing
  6,951,424 bytes, and the joined file matched the original. A process killed at 10 MB of 57 MB
  and started again continued at 10 MB (MD4 verified). Details that matter:
  - the key is **`_resume_token`** (leading underscore) and the command **`resume_download`** from
    the first request on; a token first used by a plain `download` is not resumable;
  - without `file` (`file.offset`) in the request the reply is metadata only (`body-continue: 0`,
    no `file.data`);
  - the token is tied to the transfer that used it: with a **new** token the offset is ignored and
    the whole file comes back; after the file was sent completely the token is spent (`0xb001
    "invalid resume_token"`);
  - `sync_id` equal to the current version gives `0x8004 "Repeated download request"`; `view_id: 1`
    with an `id:` path gives `0x8001`.

  `sdrive` downloads files of 4 MiB and more this way. The bytes so far stay in
  `.sdrive/tmp/<file_id>.part` and the token in `<file_id>.resume` (with the version and size it
  was for), so a retry, or the next run after a restart, asks only for the rest. If the NAS
  forgot the token (`0xb001`) the file starts over; the size and MD4 checks catch any other
  mismatch.
- **Upload resume [live, bin]** (`UploadLocalHandler::StartNewResumeUpload` / `ResumeUpload` /
  `GetResumeUploadStatus`): `resume_get_token`, then `resume_upload` = the two-frame `upload`
  request plus `_resume_token`. After a break: `resume_get_status {_resume_token}` returns
  `file.offset` (the bytes the NAS kept, e.g. exactly 1,048,576 after a cut at 1 MiB), and a new
  `resume_upload` with `file.offset` and a body holding only the rest completes the file (`size`
  and `real_size` stay the full size; the NAS's MD4 matched the local file). `sdrive` uploads
  files of 4 MiB and more this way and resumes up to three times within one upload; a debug
  build can simulate the break with `SDRIVE_TEST_CUT=<bytes>`.
- **`0x8004` also appears** when the same file is downloaded again within a few seconds on the same
  session. A retry after a short pause on a new channel succeeds.
- The server sometimes **closes the TLS connection in the middle of a file** (seen once in
  ~15 runs). Reconnecting with the same session and retrying the file works.
- `is_delta: 1` replies (rsync-style deltas against a local base) only happen when the client
  offers a base. `sdrive` never offers one, so it always gets whole files.

### Writes [live, phase 3]

All verified against the NAS inside `/mydrive/sdrive-test`, with sdrive's own session. The daemon
builds the same requests in `UploadLocalHandler::PrepareUploadRequest`,
`RenameRemoteHandler::SendRenameRequest` and `RemoveRemoteHandler::SendRemoveRequest`.

**Requests with file content are two frames** (`ProtocolClient::SendRequestToChannel`): the
usual 8-byte header and a header `PObject` with `@proto.body-continue = 1`, then a body
`PObject` with `@proto: {type: "body", body-continue: 0}` whose `file.data` is a tag-`30` binary
(u64 length + raw bytes, streamed). An array body is sent as one frame per element.

```json
→ header: { "_action": "upload", "path": "/mydrive/sdrive-test/a.txt", "is_dir": 0,
            "file_type": "file", "sync_id": <base>, "max_id": <base>,
            "conflict_policy": "compare_mtime", "mtime": { "mtime": 1796122800 },
            "file": { "size": 33, "real_size": 33, "hash": "<md4 hex>", "refer": 0, "is_delta": 0 } }
→ body:   { "@proto": { "type": "body", "body-continue": 0 }, "file": { "data": <tag 30 …> } }
← the new node (sync_id, file_id, …)
```

- **Folder:** the same `upload` with `is_dir: 1, file_type: "dir"` and no body. Drive paths
  (`/mydrive/…`) work for `upload`.
- **The server keeps the client's `mtime`** and stores `hash` as given, so the MD4 must be right.
  A 37 MB file went up in 4 s and verified byte for byte.
- **Overwrite semantics (important for sync):** with `conflict_policy: "compare_mtime"`:
  - base `sync_id` = current version → accepted, always;
  - stale base and the uploaded mtime **newer** → **accepted, overwriting the newer server
    version** (kept in Drive's version history);
  - stale base and the uploaded mtime **older** → refused, `0x6003 "conflict version file"`.

  `conflict_policy: "rename"` behaved the same in the one test. A client must therefore check
  the server version itself just before uploading (`sdrive sync` does).
- **`rename`** needs `view_id` and view-relative paths: `{ "view_id": 1, "src_path":
  "/sdrive-test/a.txt", "dst_path": "/sdrive-test/sub/a.txt", "sync_id", "max_id" }`. With Drive
  paths it fails with `0x7000 "View 0…?"`. Moves across folders work the same way.
- **`remove`**: `{ "view_id": 1, "path": "/sdrive-test/a.txt", "sync_id", "max_id" }`. Items go
  to the Drive recycle bin; a folder goes with its contents.
- **`rename` and `remove` are version-checked:** the node's `sync_id` and (for folders) its
  `max_id`, the newest change inside, must equal the server's, otherwise `0xa002 "Object has
  been modified"`. A missing path gives `0xa001 "No such entry"`.
- The journal keeps only the **latest event per file**: after four uploads of one file, only the
  last `modify` remained; superseded events are dropped.

### Links and versions [live, bin: `CloudStation::UpdateSharingPermissions`, `*AdvSharingRunner::makeRequest`, `RestoreDownloadRunner::makeRequest`]

- **A file's link** is `<base_url>/d/f/<permanent_link>` (`get_base_url`, and `permanent_link`
  from `get_file_info`). Who may open it is in `get_file_info`'s `shared_with[]`:
  `{type: user|group|internal|public, role: viewer|commenter|editor|…, permission_id, nickname,
  inherited}`. `internal` = anyone signed in to the NAS, `public` = anyone with the link.
- **Changing it**: `update_sharing {path: "id:…", permissions: [ … ]}` with
  `{action: "update", member: {type: "internal"}, role: "commenter"}` to add or change, and
  `{action: "delete", permission_id: N, member: {type}, role}` to remove (without `member`:
  `0x7000`). `0x7006 "public sharing is disabled"` when the account may not share publicly.
- **Protected link** (password, expiry: Drive's "advanced sharing"):
  `create_advance_sharing {path, host, use_https}`, then
  `update_advance_sharing {path, host, use_https, sharing_link, role, protect_password,
  due_date}` (fields next to `path`; a nested `link` map gives `0x7000 "Missing sharing_link"`),
  `delete_advance_sharing {path, sharing_link}`. `due_date` is Unix seconds, 0 = never.
- **An older version's content**: `download` with `target_sync_id: <version>` (and the usual
  `path: "id:…"`, `sync_id: 0`, `file.offset`). Restoring a version = uploading that content
  on top of the current version (Drive keeps the current one in the history).

Not used yet: `refer: 1` (deduplication: "the server already has this content"), delta
uploads (`is_delta`, rsync signatures via `synodrive::rsapi`), and
`bandwidth_check` / `reserve_size` dry runs **[bin symbols, prior]**.

## 7. Change journal (`sync_id`) and long polling

Every change on the server gets the next value of a per-view counter, the **sync id**. A node's
`sync_id` is the id of its last change. The client keeps a cursor and asks for everything after it.

**`pull_event`** **[live]**: `{"path": "/mydrive/", "sync_id": S, "recursive": 1}` returns events
with `S < sync_id ≤ next_sync_id`. **The server scans at most 2000 sync ids per call**: from
`S = 2 900 000` you get `next_sync_id = 2 902 000` even though the head is much higher. Loop until
`next_sync_id ≥ max_sync_id` (from `get_max_sync_id`). Many ids in a window may belong to other
users or views, so a window can be empty. Reading events changes nothing on the server: the
cursor lives only in the client.

An event **[live]**:

```json
{ "type": "modify",            // "modify" (create or change), "remove", or "move"
  "sync_id": 2971426,
  "path": "/Docs/a.txt",       // relative to the view root
  "source":      { "path": "/Docs/old.txt", "parent_ids": [...] },   // move only
  "destination": { "path": "/Docs/a.txt",   "parent_ids": [...] },   // move only
  "file_id": 987315910435971113,   // integer here, decimal string in nodes
  "parent_ids": [ ... ],           // root .. parent
  "committer_session_id": "",      // set when a Drive client made the change, empty for DSM/SMB/web
  "file": { "file_type": "file", "file_size": 49, "file_hash": "…", "mtime": 1796164908,
            "is_removed": 0, "max_id": 2971426, "exec_bit": 0, "parent_id": "…",
            "permanent_link": "…", "mac_attribute": {"hash","size"},
            "unix_perm": {"uid","gid","mode"}, "synology_acl": {"acl","hash"},
            "share_priv": {…} } }
```

**Journal head.** Loop `pull_event` until `next_sync_id` stops moving, or ask for events after a
huge id: the reply's `next_sync_id` is then the head **[live]**. Do not use `get_max_sync_id`
(see section 6).

**`long_poll`** **[live, own session]**, command byte `0x01`:

```json
→ { "_action": "long_poll", "timeout": 120, "profile_digest": "<from the previous reply>",
    "subscribe": [ { "view_id": 1, "path": "/", "recursive": 1, "sync_id": <head + 1>,
                     "lock_id": 0, "option_change_lock_id": 0 } ] }
← { "changes": [1], "notification": null, "profile_changed": 0, "profile_digest": "…" }
```

- `view_id` is required (`"Invalid subscription view id."`). My Drive is view 1; team folders have
  their ids in `list_team_folder`. The `path` does not narrow the wake-up: it is per view.
- `sync_id` is the next id you expect: the call returns at once when the view's journal head is
  `≥ sync_id`, and blocks otherwise.
- `timeout`: 30 to at least 301 seconds are accepted, 10/20/600 give `"Invalid timeout value."`.
- Without `profile_digest` the server answers at once with `profile_changed: 1` and the current
  digest. Send that digest from then on.
- `changes` lists the view ids that changed; then fetch the events with `pull_event`.
- Changes committed by the **same session** that is long-polling did not wake it (a file uploaded
  with that session was only picked up by the next periodic check). Presumably the server skips the
  committing session, as a sync client does not need to hear about its own uploads. Not yet
  confirmed that changes from another session wake it (needs a second session or a change made in
  DSM / the web portal).
- Measured: with the digest and `sync_id = head + 1`, a 120 s poll blocked for the full 120 s when
  nothing changed. A watch session made 11 requests in 140 s.
- `sdrive` only long-polls with its own session (`sdrive login`), so it never competes with the
  official client's poller; with the official session it polls `pull_event` every `--interval`.

## 8. Errors

Replies carry `error: {code, reason, action}` **[live]**. Codes seen live:

| code | reason (server text) | meaning |
|---|---|---|
| `0x7000` (28672) | `This API must have node id`, `Unsupport path format.`, `Path format is wrong.` | malformed request |
| `0x5001` (20481) | `client version too low` | `auth` sent without `_agent.version` |
| `0x8001` (32769) | `access but no entry` | no such file or folder |
| `0x8004` (32772) | `Repeated download request, are you download hash-mismatch?` | same file downloaded again too soon, or the offered hash equals the server's |
| `0xb001` (45057) | `invalid resume_token` | resume token unknown or already used |
| `0x6003` (24579) | `conflict version file` | upload with a stale base and an older mtime |
| `0x6004` (24580) | `conflict node case` | upload next to an item whose name differs only in upper/lower case (*live*); renaming an item to another case of its own name is allowed |
| `0xa001` (40961) | `No such entry` | rename/remove of a missing path |
| `0xa002` (40962) | `Object has been modified` | rename/remove with a stale `sync_id`/`max_id` |

From the prior art (not re-checked): `0x1002` wrong password, `0x100D` 2FA required, `0x2002`
access denied, `0x4001` invalid session, `0x4002` session expired, `0x4003` session wiped.

Calling `get_event_count` with guessed fields made the server **close the connection** without a
reply; it was removed from the allow-list.

## 9. Differences from the prior art

| topic | prior art (client 4.0 / 17889) | observed here (client 8.2.1 / 20062, server 4.0.4) |
|---|---|---|
| `list_team_folder` | `limit: 0` used | `limit: 0` returns an empty list; use a positive limit |
| My Drive | "the home view" via `view_id` | not in `list_team_folder`; address it as `/mydrive/` |
| Paths | `view_id` + path, or `id:<file_id>` | also `/mydrive/...` and `/team-folders/<name>/...` without `view_id` |
| `get_file_info` | by `view_id` + path | needs `id:<file_id>` ("must have node id") |
| Content hash field | `hash` | `file_hash`, and it is **MD4** of the content |
| Download resume | offset/tokens | `file.offset` ignored by `download`; works with `resume_download` + `_resume_token` (section 6) |
| Events | typed by `is_removed`, `rename.opt`, `file_op` | `type`: `modify` / `remove` / `move`, with `source`/`destination` |
| `pull_event` paging | not described | fixed 2000-id windows, loop on `next_sync_id` |
| `0x8001` | "feature unavailable (alt)" | "access but no entry" = not found |
| Client version sent | 4.0.0-17889 | 4.2.1-20062 (marketing 8.2.1) |
| `connect` before requests | presented as required | not required for read actions |

## 10. Open questions

1. `auth` works when the request carries the usual `@proto` header and `_agent` (without them the
   server answers `0x5001 "client version too low"`). The effect of `dry_run` is still unknown.
2. Whether a session can be restricted to read-only, and whether the server ties a token to the
   `device_uuid` or `restore_id` (it did not reject a different `device_uuid`).
3. `long_poll`: verified (section 7). Still open: the meaning of `lock_id` / `option_change_lock_id` and of `notification`.
4. The delta download format; how long the NAS keeps a resume token (at least 60 s).
5. Upload delta format (`rsapi` signatures) and the exact deduplication rules.
6. The meaning of `committer_session_id` (it looks like a Drive client session id; could be used
   to tell "my own change coming back" from foreign changes).
7. Whether `body-continue` multi-part replies appear for very large listings.
