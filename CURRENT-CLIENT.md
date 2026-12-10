# How the official Synology Drive Client 8.2.1 works on macOS

What this file covers: the official client's processes, local files and status reporting, as
seen on one Mac (Apple Silicon, client 8.2.1 = internal 4.2.1 build 20062) syncing My Drive in
**On-demand (File Provider)** mode with a DS220+ (DSM 7.4, Drive Server 4.0.4). Everything here was
read from copies of the client's files, from its logs, from `lsof`, and from its binaries. Nothing
in the client's folders was modified.

## 1. Processes

The app bundle in `/Applications` is a launcher. On first start it copies the real app to
`~/Library/Application Support/SynologyDrive/SynologyDrive.app`, and the processes run from there.

| process | role | sockets (this machine) |
|---|---|---|
| `cloud-drive-ui` | Qt 6 tray icon, settings, setup wizard. Talks to the server itself for setup and checks (`proto-ui.cpp`, `CloudStation::*`) | listens on `127.0.0.1:<ui_port>` (`client.conf`, 55948) |
| `cloud-drive-daemon serve <client.conf>` | the sync engine: workers, long poll, journal pulls, uploads and downloads, local databases | connects to the NAS on 6690 (pool of up to 5 channels); connects to the UI port; listens on another localhost port |
| `cloud-drive-connect` | `punchd`: QuickConnect lookups, relays, UDP hole punching for access from outside the LAN | listens on `127.0.0.1:<punchd_port>` (55946) |
| File Provider extension | the macOS `NSFileProviderReplicatedExtension` that backs `~/Library/CloudStorage/SynologyDrive-<name>/`; has its own server channel (`file-provider-lib.log`) | – |
| `FinderHelper` / `FinderSync.appex` | Finder badges and context menu (classic mode) | listens on `127.0.0.1:1025` |
| `cloud-drive-eventd` (from `/Applications`) | file system event helper | – |

## 2. Files

All under `~/Library/Application Support/SynologyDrive/`:

| file | contents |
|---|---|
| `data/config/client.conf` | paths, `ui_port`, `punchd_port` |
| `data/certs.pem` | CA bundle |
| `data/db/sys.sqlite` | `connection_table` (one row per paired server), `session_table` (one row per sync task), `server_view_table` (views the user can see), `system_table` (settings, `device_uuid`, `machine_uuid`, `computer_name`) |
| `data/db/file-status.sqlite` | `fstatinfo(path, fileType, syncStatus)`: per-path status for Finder badges in **classic** mode (empty in File Provider mode), `lockstatinfo` |
| `data/db/history.sqlite` | "recently changed" list and notifications shown in the UI |
| `data/db/filter.sqlite` | selective sync and file filters |
| `data/session/<id>/db/event-db.sqlite` | the daemon's sync state for task `<id>`: `config_table.sync_id` (**journal cursor**), `event_table` (base state for the three-way merge: path, `syncID`, size, mtime, checksum, inode, ACL…), `server_filter_table`, `local_filter_table`, `recycle_bin_table`, `node_lock_table` |
| `data/session/<id>/db/file.db` | the **File Provider** database: `items` (one row per file/folder: parent, name, `sync_id`, size, hash, times, xattrs, `contentVersion`, `pinned`), `contents` (staged content versions), `deleted`, `node_lock`, `config.sync_id` (its own cursor) |
| `data/session/<id>/conf/*.filter` | black/white lists |
| `log/daemon.log*`, `ui.log`, `file-provider-lib.log`, `cloud-connect.log` | logs (rotated at 5 MB) |

**Security note.** `connection_table.session` holds the server session token in clear text, and
`daemon.log` prints the whole connection record, token included, each time the daemon looks for a
connection. Anyone who can read your home folder can act as your Drive client.

### `connection_table` (the pairing)

Key columns: `server_name` (QuickConnect id or address typed by the user), `server_ip`,
`server_port`, `username`, `session` (token), `ds_id` and `restore_id` (the server database id,
also `database_restore_id` in `query_server_info`), `use_ssl`, `ssl_allow_untrust`,
`ssl_signature` (pinned certificate signature, see `PROTOCOL.md` §1), `private_key_pem` /
`public_key_fingerprint` (RSA pairing, empty here), `linked`, `status`, `error`,
`package_version` / `major` / `minor` (server Drive package), `conn_mode` (769 here: direct LAN),
`conn_type`, `host_name`, `domain_name` (QuickConnect direct host), `is_index_home`.

### `session_table` (the sync task)

`share_name` (`home` = My Drive), `remote_path`, `view_id`, `node_id`, `sync_folder` (local path),
`is_mac_on_demand_sync_enable` (1 = File Provider), `sync_direction`, `conflict_policy`
(`compare_mtime`), `rename_conflict`, `is_read_only`, `custom_session_name`, `file_id` (root),
`symbolic_link_path` (the `~/SynologyDrive/<name>` link), node-locking flags, `status`, `error`.

**Can the token be reused for a read-only connection?** Yes, technically: `sdrive --auth official`
copies `sys.sqlite`, reads the token and the certificate pin, opens its own TLS channel and runs
read actions. The server accepted it with a different `device_uuid`, and the official client's
logs showed no reaction. It is a full-power token, though: "read-only" is guaranteed only by
`sdrive`'s action allow-list, not by the server. The cleaner path is `sdrive login`, which creates
a separate session (the user types the password; only the resulting token is kept, in the
Keychain).

## 3. File Provider mode vs. classic sync

| | classic folder sync | On-demand (File Provider) |
|---|---|---|
| local folder | any folder, real files | `~/Library/CloudStorage/SynologyDrive-<name>/`, placeholders downloaded on open |
| who writes files | the daemon | macOS, through the extension; the daemon feeds it |
| local state | `event-db.sqlite` + `file-status.sqlite` (badges) | `event-db.sqlite` + `file.db` (File Provider items) |
| status counts in the tray | computed by the daemon | asked from the File Provider extension (`FileProviderController::GetSyncInfo`) |

In File Provider mode there are **two cursors**: the daemon's (`event-db.sqlite`) and the File
Provider database's (`file.db`). On this machine the daemon was at the server head (2971426) while
`file.db` was at 2971404: 13 server changes are newer than the File Provider cursor. Whether that
is normal laziness (macOS asks the extension for changes when it needs them) or a real lag cannot
be told from the outside. `sdrive status` shows both numbers.

## 4. Where the tray's "Processing N files" comes from, and why it goes stale

The UI thread `DaemonStatusMonitor::run` polls each task about once per second. For File Provider
tasks it calls `FileProviderController::GetSyncInfo(session, a, b, c)` and, **only if the call
succeeds**, stores the results into the status object fields `file_provider`, `synced_count` and
`syncing_count` (seen in the disassembly: a negative return code branches straight to the error
log and skips the three assignments). `TrayUpdator` then renders those fields.

So when `GetSyncInfo` fails, the previous numbers stay on screen indefinitely. This machine's
`ui.log` contains:

```
[ERROR] file-provider-controller.cpp(542): Failed to get file provider's syncing info with session #1
```

about 12 800 times between 2026-11-19 and 2026-12-01 (about 11 900 on 2026-11-23 alone; still
about once a second today), while the daemon at the same time logs `Syncer event pool is now
empty` and has its cursor at the server head. The extension's own log shows its server channel
breaking (`channel.cpp(911): bio error is set to -3`, 253 times from 2026-11-16 to 2026-11-25) and
the UI logs `channel error while connecting to server` / `stream error while receiving
encrypt_channel response` for its own checks.

**Conclusion.** "15 files processing" for days is a frozen counter: the last value the UI got from
the File Provider extension before the UI↔extension query started failing. It does not mean
15 files are waiting. The trustworthy signals are the journal cursors compared with the server
head, which is what `sdrive status` prints. Fixes worth trying, in order: restart the File Provider
extension (quit the client, `killall` the extension, start the client), then remove and re-add the
domain. Recreating the whole sync task should not be necessary for this symptom.

## 4b. 2 December: local changes not uploaded, "processing 39 files"

Symptom: a text file copied into `SynologyDrive-Home/Books` in Finder never reached the NAS; the
tray showed "processing 39 files" and did not move. Server-side changes made on the NAS did reach
the daemon at once.

What the logs show:

- The daemon is idle and current: its cursor equals the server's journal head, and it never saw
  the new local file. In File Provider mode local changes go Finder → macOS → **the extension** →
  NAS, so the daemon would not see them anyway.
- The extension tries to open a channel to `<nas-lan-ip>:6690` and fails every time:
  `Failed to open channel with ip: '<nas-lan-ip>', port: '6690', rc: -2` → `Failed to send
  query_node / query_user_info: Invalid PStream connection` → `Failed to move item …` /
  `Creating internal error for "modifyItem" / "deleteItemWithID"`. That is every Finder-side
  change (create, move, delete) failing and staying queued.
- The kernel says why, for each attempt:
  `tcp drop outgoing … :6690 … process: SynologyDriveFil … reason: NECP` (error 65, "No route to
  host"). NECP drops are macOS network policy: the **Local Network privacy permission** is denied
  for the extension. The daemon, `sdrive` and other apps reach the same address fine.
- About 6 100 drops between 1 December 18:38 (the start of the retained kernel log) and the next
  morning, i.e. one every 1–2 seconds. The extension's own log (`file-provider-lib.log`) has been
  silent since 25 November, and the File Provider database cursor has been frozen at 2971404.
- Unrelated but noticed: `trustd` ignores the app's `group.com.synology.CloudStationUI` app-group
  entitlement "because of invalid application signature or incorrect provisioning profile", and a
  strict `codesign` check of the extension fails on two framework symlinks that point outside the
  extension bundle. The bundle still passes normal verification and Gatekeeper (notarized). These
  are Synology packaging issues; the app-group one may be why the UI cannot read the extension's
  counts (`GetSyncInfo`).

Fix attempt 1 (toggle "Synology Drive Client" + restart) did **not** help: after the restart the
new extension process and the new UI process (`cloud-drive-ui`) were still dropped by NECP; the
daemon, a child of the UI, was not. The reason: two different bundles are both called
"Synology Drive Client": the launcher `/Applications/Synology Drive Client.app`
(`com.synology.CloudStation`) and the real app the launcher copies to
`~/Library/Application Support/SynologyDrive/SynologyDrive.app` (`com.synology.CloudStationUI`),
which owns the UI and the extension. macOS attributes the extension's connections to
`com.synology.CloudStationUI` (log: `LocalNetwork: found bundle id com.synology.CloudStationUI by
UUID …`). Neither bundle has an `NSLocalNetworkUsageDescription`, so the real app may never have
been asked and was denied silently. In System Settings → Privacy & Security → Local Network both
entries must be on.

Fix attempt 2 (both entries on, client restarted at 10:15): the **UI is no longer blocked** (no
more NECP drops for `cloud-drive-ui`), but the **extension still is** (20 drops/minute after the
restart). macOS resolves the extension's executable UUID (arm64 `5A0EFE60…`) to
`com.synology.CloudStationUI`, whose entry is now allowed, so the remaining deny must come from the
per-executable cache (`/Library/Preferences/com.apple.networkextension.uuidcache.plist`, opaque).
Next step: restart the Mac so that cache is rebuilt. If it still fails, report it to Synology
(the extension declares no `NSLocalNetworkUsageDescription`), and as a workaround use classic sync
for the task (the daemon is not blocked), after copying any files created locally since
25 November somewhere safe. Do not remove
the sync task: the queued local changes live only in the File Provider domain. `sdrive status` now
detects this situation (it counts the kernel's NECP drops for the extension in the last 15 minutes)
and exits with code 2.

## 4c. 2–7 December: fixed, then broken again

- 2 Dec ~10:40: the user added `~/Library/Application Support/SynologyDrive/SynologyDrive.app`
  with "+" under Local Network. The extension then worked: the queued local move
  (`low-battery-blueprint.backup.yaml` into `Books`, sync id 2971478) reached the server, and the
  File Provider cursor advanced from 2971404 to 2971479.
- Between 4 Dec 07:53 (change 2971479, the last one Finder received) and 4 Dec 15:50 (oldest
  retained log), the extension lost the NAS again. The extension process running on 7 Dec was
  started on 4 Dec 16:04; the Mac changed networks at 16:06. The UI and the daemon, both started on
  2 Dec, were not affected.
- 7 Dec: the extension logs `Failed to open channel with ip: <LAN ip>, port: 6690, rc: -2` every
  3 s (~1 200 an hour). The kernel no longer logs NECP drops: the connect is refused before any
  packet. For each attempt macOS's `nehelper` logs, about 5 ms **after** the extension has already
  failed: `UUID cache hit for com.synology.CloudStationUI` → `Local network allowed by preference
  for SynologyDrive (com.synology.CloudStationUI)`. Both of the extension's executable UUIDs are in
  `com.apple.networkextension.uuidcache.plist`. So the permission is granted, but the extension's
  synchronous BSD-socket connect seems to be refused while macOS is still evaluating it, and the
  extension does not wait or retry the same socket. This looks like a macOS 27 Local Network
  behaviour for app extensions combined with Synology's legacy-socket networking; it is outside
  what a user setting can fix for good.
- Effect: 41 server changes (Downloads, Photos, deletions) never reached Finder; the daemon is
  current; the tray says "up to date" because the UI reads its counts from the daemon side.

`sdrive status` now counts both symptoms (kernel NECP drops and the extension's own
"Failed to open channel" errors) and exits 2.

## 5. The 5 November "Unlinked connection" event

```
14:59:04 wizard-utility.cpp(492): Server protocol version 70
14:59:06 protocol-ui.cpp(353): ProDSGetSvrAuth: … channel error while converting SSL channel.
14:59:06 wizard-utility.cpp(143): session auth fail: ERR_SSL_VERIFY_FAIL
14:59:06 wizard-utility.cpp(146): verify connection by fingerprint is success || user choose not to use ssl
14:59:12 wizard-utility.cpp(194): Server '<nas>' index-home migration state: yes
14:59:34 selective-sync-dialog.cpp: exclude sub-path '/Backup', '/Home'; suffix filter '*.tmp'
15:00:04 wizard-utility.cpp(608): Unlinked connection #0 (server '<qc-id>') since the client no longer syncs it; server-side token wiped
15:00:04 client-manager.cpp(2197): quit cloud station
16:15:13 main.cpp(681): ===== Synology Drive Client UI (build-20062) startup =====
```

Reading: the setup wizard was running (a new pairing). The certificate check first failed
(`ERR_SSL_VERIFY_FAIL`, the pinned signature did not match), then the user accepted the
certificate by fingerprint. At the end of the wizard, the UI found a connection that no task used
any more (`#0`, an in-memory id: database ids start at 1) and called the server to **wipe that
pairing's token** (`unlink_connection`). That is cleanup of the *previous* pairing, done by the
client itself. It is not what broke syncing; it is what the client does after you recreate a task.
An earlier run on 2026-09-11 logged the same family of messages: `Wizard cancelled. the token
should be wiped on server.`

Two things worth knowing from this:

1. Both re-pairings in the log (2026-09-11 and 2026-11-05) started with a certificate mismatch. If the DSM certificate changes
   (renewal, new default certificate), the pin in `ssl_signature` no longer matches and every
   channel fails TLS until the user accepts the new certificate. A client that handled this more
   clearly ("your NAS certificate changed") would avoid some of the recreate cycles.
2. The daemon logs `Action 'remove_session': Removing all sessions currently in the registry` /
   `unlink daemon` on 2026-11-13, 2026-11-19 and 2026-12-01: the UI tells the daemon to drop its
   tasks and reload them (client restarts or settings changes). Those are local and do not touch
   the server token.

## 6. Other observations

- The daemon tries the QuickConnect public address first and gets `channel error while connecting
  to server` when the router doesn't forward 6690, then succeeds on the LAN address (`conn-finder`
  "SmartDNS" stage). When both fail (laptop away, NAS asleep) the long poller falls back to
  `pull_event` and logs `Failed to long poll event … (code: -2)` thousands of times.
- `blacklist-wrapper.cpp: Failed to load BlackList config` (4 621 times) in the extension log: the
  extension cannot read `session/1/conf/blacklist.filter`, probably a sandbox path issue. Harmless
  for syncing but noisy.
- `ProDSGetSvrAuth: Fail to open channel <public-ip>:<forwarded-port>` in `udc-manager` (usage statistics).

## 7. Other people hitting the same problems

**Synology confirms the Local Network root cause.** A Synology staff post (Sep 2026),
[*On-demand Sync Stuck at "Syncing" Due to Missing Local Network Permission on macOS*](https://community.synology.com/enu/forum/3/post/196561),
calls it "a macOS system defect related to Local Network Privacy": the File Provider extension
`com.synology.CloudStationUI.FileProvider` never triggers the permission prompt nor registers in
System Settings → Privacy & Security → Local Network, so macOS silently blocks its LAN traffic.
Synology's workarounds: a standard two-way sync task **without** On-demand Sync (it runs in the main
process, not the extension), and reporting the bug to Apple. That matches section 4b-4c above, and
it is why `sdrive sync` uses classic folder sync and runs its agent from an app bundle.

Threads on Synology's community forum about the macOS client, by traction (checked 2026-12-10):

| thread | started | replies | views | symptom |
|---|---|---|---|---|
| [On-demand Sync comes to Synology Drive Client on macOS!](https://community.synology.com/enu/forum/1/post/154119) | 2022-06 | 104 | 30 023 | launch thread, now a catch-all of On-demand problems |
| [Synology Drive never ends syncing](https://community.synology.com/enu/forum/1/post/123427) | 2019-02 | 22 | 11 392 | "processing N files" counter that keeps growing (Mac) |
| [Synology Drive stuck on Mac Os](https://community.synology.com/enu/forum/1/post/158478) | 2023-01 | 15 | 7 100 | stuck syncing |
| [DSM 7.1 On-demand Sync on macOS](https://www.synoforum.com/threads/on-demand-sync-on-macos.9898/) (SynoForum) | 2022-11 | 8 | 6 180 | endless "Syncing", empty folder; reinstall fixed it |
| [Synology Drive Client (Mac) Not Syncing](https://community.synology.com/enu/forum/1/post/196237) | 2026-06 | 21 | 4 093 | not syncing |
| [Synology Drive Client Stuck at 49 Files](https://community.synology.com/enu/forum/1/post/146822) | 2021-08 | 10 | 3 716 | stuck "processing" counter |
| [Very slow performance on-demand sync … on MacOS](https://community.synology.com/enu/forum/1/post/162803) | 2023-09 | 12 | 2 863 | On-demand slowness |
| [Synology Drive FinderSync crash](https://community.synology.com/enu/forum/1/post/190533) | 2024-11 | 17 | 2 187 | Finder extension crash |
| [Frustration with Synology Drive Sync on macOS – Completely Unreliable](https://community.synology.com/enu/forum/1/post/192381) | 2025-04 | 8 | 1 554 | unreliable sync |
| [Fresh On-demand Sync task stays empty on macOS 27](https://community.synology.com/enu/forum/1/post/230120) | 2026-10 | 3 | 574 | empty task; "Failed to get file provider's syncing info" thousands of times (same log line as section 4) |

If you are in one of these threads, `sdrive status` shows within seconds whether your client is
really behind the server and whether macOS is blocking the extension.

