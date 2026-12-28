# `sdrive`: a headless, scriptable Synology Drive client

What this file covers: the product design of the command-line client, the full command set it is
heading for, and which parts exist today (phase 1, read-only) versus later phases.

Synology ships no command-line or headless Drive client. Linux servers, NAS-to-NAS jobs, CI runners
and anyone who wants to script their Drive have only the GUI (or WebDAV/SMB, which bypass Drive's
versioning, journal and conflict handling). `sdrive` aims to be that missing client: one static
binary, honest status, JSON everywhere, safe defaults.

## Principles

1. **Never surprise the server.** Read-only until the user opts in. Every write path has
   `--dry-run`, and destructive operations (delete, overwrite) need an explicit flag.
2. **Truthful status.** Status comes from the server journal (`sync_id`) compared with local
   state, never from a counter that can go stale.
3. **Scriptable.** `--json` on every command, stable field names, meaningful exit codes, no
   prompts when stdin is not a terminal.
4. **Secrets stay secret.** Passwords are never stored; session tokens go to the OS credential
   store; traces redact secrets.
5. **Coexists with the official client** until it can replace it (separate session, separate
   state folder, never touches the official client's files).

## Global options

| option | meaning |
|---|---|
| `--json` | JSON output (one document; `changes --follow` prints one JSON event per line) |
| `--auth own\|official\|auto` | which session to use: `sdrive login`'s, the official client's (read from a copy of its DB), or own-then-official (default) |
| `--trace` | print every request/reply with secrets redacted |
| `--nas NAME` | which NAS connection (login) to use; default `default`. `sdrive login --nas office --host …` adds one, `sdrive nas list` lists them, `logout --nas NAME` removes one. Each background task remembers its connection, so tasks can sync with different NASes or accounts. Connection files: `~/.config/synology-drive-rs/profile.json` (default) and `…/nas/<name>.json`; tokens in the Keychain. |

NAS paths use the names DSM and the official client show: **`home/...`** is your personal space
(My Drive) and **`<team folder>/...`** a team folder (`photo/2020`). A leading `/` is optional.
On the wire these are `/mydrive/...` and `/team-folders/<name>/...`; those forms are still
accepted, so older scripts keep working.

`--host` (and `sdrive login`) also take a **QuickConnect ID**: sdrive asks Synology's directory
for the NAS's addresses and tries the LAN address, then the public address/DDNS on the
router-forwarded port, and finally Synology's relay (when no port is forwarded; about 60 KB/s,
still end-to-end TLS with the NAS's pinned certificate), so a laptop keeps syncing away from
home. `SDRIVE_FORCE_RELAY=1` skips the direct routes (for testing).

## Exit codes

| code | meaning |
|---|---|
| 0 | success; for `status`: everything up to date |
| 1 | error (network, not found, bad arguments…) |
| 2 | `status`: there is pending work (server changes not pulled, task error); `verify`: differences found |
| 3 | authentication problem: session invalid, expired or wiped; run `sdrive login` |
| 4 *(planned)* | `sync`: conflicts were found and left for the user |

## Commands

Status column: **now** = implemented and tested live (phase 1); **P2** = needs download (one-way
sync); **P3** = needs upload / two-way sync; **P4** = GUI era.

### Account and server

| command | status | description |
|---|---|---|
| `sdrive login [--host H] [--port 6690] [--user U] [--otp CODE] [--accept-cert]` | now | Password login (`auth`). Shows the NAS certificate and asks to pin it (accepted automatically if it matches the official client's pin). Stores the token in the Keychain (macOS, via `security -i` on stdin) or Secret Service (Linux, `secret-tool`) or Credential Manager (Windows); settings in `~/.config/synology-drive-rs/profile.json` (Windows: `%APPDATA%\synology-drive-rs`). |
| `sdrive logout` | now | Forget the local token and profile. *(planned: also end the session on the server)* |
| `sdrive info` | now | Server name, Drive Server and DSM versions, user, My Drive journal head, team folders. |
| `sdrive doctor` | P2 | Connectivity and TLS check, certificate change detection, clock skew, QuickConnect vs LAN path, official client's health (same facts as `status`). |

### Browsing (read-only, safe)

| command | status | description |
|---|---|---|
| `sdrive ls [PATH] [-l] [--bytes]` | now | List a folder (paginates through `total_count`). `-l`: type, size, mtime (UTC), sync id. |
| `sdrive browse` | now | For the app's folder browser: keeps one connection, reads a NAS path per line on stdin and answers one JSON line each (`{"path","folders":[{"name","path","can_sync"}]}` or `{"path","error"}`). An empty line lists My Drive and the team folders. |
| `sdrive stat PATH` | now | One node: size, mtime, sync id, file id, MD5, privilege, lock. |
| `sdrive tree PATH [--depth N]` | P2 | Recursive listing (uses `list_sync_to_device` when available). |
| `sdrive find PATH --name GLOB --newer DATE` | P2 | Server-side `search_file`. |
| `sdrive versions PATH\|id:ID [--get V [--to FILE]] [--restore V]` | **now** | A file's previous versions (date, editor, size). `--get` saves one (default `~/Downloads/<name> (<date>).<ext>`, never overwrites); `--restore` uploads it as the newest version (under `--write-root`; the current one stays in the history). Finder's *Browse Previous Versions…* on an on-demand folder opens the same in the app. |
| `sdrive link PATH\|id:ID [--access private\|internal\|public] [--role viewer\|commenter\|editor] [--protect [--password-stdin\|--no-password] [--expires DATE\|--no-expiry]] [--unprotect]` | **now** | A file's link and who can open it; the options change it (under `--write-root`). `--protect` makes a second link with a password and/or expiry date. Finder's *Get Link…* opens the same in the app. |
| `sdrive du PATH` | P2 | Sizes per folder. |

### Change journal

| command | status | description |
|---|---|---|
| `sdrive changes [--since N\|official\|head] [--path P] [--max N]` | now | Events after a sync id (`modify`, `remove`, `move a -> b`), with the cursor to resume from. `official` starts at the official client's cursor. |
| `sdrive changes --follow [--interval S]` | now | Keep polling (`pull_event`) and print new events. |
| `sdrive watch PATH --exec CMD` | P2 | Run a command per change (uses `long_poll` with sdrive's own session, so it doesn't compete with the official client). |

### Status

| command | status | description |
|---|---|---|
| `sdrive import [--dry-run] [--task N]` | **now** | Set up the official client's tasks in SDrive, read from a copy of its settings (the official client is not changed). On-demand tasks become SDrive on-demand folders: same NAS folder, writable unless the official task is read-only. They appear as `~/Library/CloudStorage/SDrive-NAME`, because macOS gives each app its own folder there. Folder syncs are printed as the `sdrive service install …` command to run after you remove the task from the official client (keep the files); SDrive then adopts the folder with its skip rules (folders, extensions) and the keep-on-NAS setting. |
| `sdrive status` | now | For each official sync task: server journal head, daemon cursor, File Provider cursor, list of server changes not yet pulled, staged local content, and log facts (stale tray counter, broken File Provider channel). Exit 2 if anything is pending. |
| `sdrive status --own` | P2/P3 | The same for `sdrive`'s own sync pairs, plus local changes not yet uploaded. |

### Transfer

| command | status | description |
|---|---|---|
| `sdrive get PATH [DEST] [-r]` | P2+ | Download single files or folders ad hoc (MD4-checked against `file_hash`). Never overwrites unless `--force`. |
| `sdrive cat PATH` | P2 | Stream a file to stdout. |
| `sdrive put LOCAL PATH [--force]` | **now** | Upload one file (streamed, MD4 and mtime sent). Refuses to replace an existing server file unless `--force`. Resume, dedup (`refer`) and delta uploads: later. |
| `sdrive mkdir / mv / rm` | **now** | `rm` moves to the Drive recycle bin, never hard-deletes; `mv`/`rm` send the version you saw, so the server refuses if it changed meanwhile. |

### Sync

| command | status | description |
|---|---|---|
| `sdrive pull REMOTE LOCAL [--dry-run] [--max-files N] [--max-bytes SIZE]` | **now** | One-way mirror of a server folder into a local **test** folder: full listing, plan, download (MD4-verified while streaming, mtimes set), trash instead of delete, state DB at `LOCAL/.sdrive/state.sqlite`. Re-running only fetches what changed; an interrupted run resumes per file, and files of 4 MiB and more continue from the byte where they stopped. |
| `sdrive pull … --watch [--interval S]` | **now** | After the mirror, follow the change journal: downloads new/changed files, applies server renames/moves as local renames (no re-download when the local copy is intact), moves server deletions to `LOCAL/.trash/<run>/`. Long poll with an own session (`sdrive login`), polling otherwise. |
| `sdrive pull … --once` | **now** | Apply only the journal since the saved cursor and exit (fast incremental update for cron). |
| `sdrive verify LOCAL` | **now** | Re-list the server folder and compare every local file by size, MD4 and mtime. Exit 2 on any difference. |
| `sdrive sync LOCAL REMOTE [--dry-run] [--conflict keep-both\|newer\|server\|local] [--watch] [--max-deletes N] [--init-existing]` | **now** | Two-way sync, three-way merge against sdrive's own state DB (`LOCAL/.sdrive/state.sqlite`). Renames are replayed as renames (server: file id; local: inode). Conflicts keep both by default (`name (conflict <host> <date>).ext` on both sides). A delete never wins over an edit made on the other side. Local deletions go to `LOCAL/.trash/<run>/`, server deletions to the Drive recycle bin. Files changed in the last `--settle` seconds wait for the next run. `--watch` re-syncs on any change (polling). |
| `sdrive sync status [PAIR]` | P3 | Truthful per-pair state: cursor vs head, local scan backlog, conflicts. |
| `sync … --exclude PATH\|PATTERN … --max-size SIZE --direction two-way\|download-only\|upload-only --keep-on-nas` | **now** | Selective sync per pair. `--exclude /Photos` or `Photos/2019` skips a path from the pair's root, `--exclude '*.mov'` or `node_modules` a name at any depth; skipped items are left alone on both sides (never deleted). `--max-size 2G` skips bigger files. `--direction` limits which way changes flow; `--keep-on-nas` keeps files on the NAS when they are deleted locally. The same flags work on `service install`. |
| `sdrive service install LOCAL REMOTE [--interval S] [--conflict …] [--max-deletes N] [filters]` / `list` / `sync LOCAL` / `logs LOCAL` / `uninstall LOCAL` | **now** | Runs `sync LOCAL REMOTE --watch` in the background: a launchd agent on macOS (`~/Library/LaunchAgents/io.github.denisq.sdrive.<folder>-<hash>.plist`, restarted at login and on crash, low-priority I/O, log in `~/Library/Logs/sdrive/`), a `systemd --user` unit on Linux (untested), and on Windows `sdrive-agent.exe`, started at login from the user's `Run` registry key (log in `%LOCALAPPDATA%\sdrive\logs`). `install` validates the pair with a dry run first and refuses a cargo `target/` binary; installing again over an existing pair changes its options. `sync LOCAL` asks the running agent for a full pass at once (it watches `LOCAL/.sdrive/wake`), without a restart. `list` shows the agent state, last check, last sync result and last error (exit 2 if something is wrong). |

### Debugging

| command | status | description |
|---|---|---|
| `sync … --backup [--schedule continuous\|hourly\|daily@HH:MM]` (also on `service install`) | **now** | A **backup** instead of a sync: this computer → NAS only; deleting or changing a file here never deletes anything on the NAS (older versions stay in Drive's version history); when both sides changed, this computer's version wins. With a schedule the agent runs at that time (local time), catches up a run missed while the Mac slept, and `service sync` ("Back Up Now") runs it at once. The app shows the next run. |
| `sdrive restore LOCAL [PATH] [--to DIR] [--overwrite]` | **now** | Copy a backup (or sync) task's files back from the NAS: all of it or one file/folder (`PATH`, relative to the task), into the task's folder or `--to` another one. By default only missing files are restored; existing ones are kept (`--overwrite` replaces them). MD4-checked, server mtimes. Nothing changes on the NAS. |
| `sdrive recent [LOCAL] [-n N]` | **now** | What the background syncs changed, file by file, newest first, in plain words (downloaded, uploaded, moved, deleted, conflict) with the time and reason. The same list is in the app's Activity page (with *Show in Finder*) and the last 10 are in the menu-bar menu. History lives in each pair's state DB (`recent`, newest 200); an agent started on an older pair recovers it once from its log. |
| `sdrive ondemand enable NAME REMOTE` / `disable NAME` / `list` | **now (macOS 15+)** | **On-demand files**: NAS folder `REMOTE` appears in Finder as `~/Library/CloudStorage/sdrive-NAME`; files are placeholders until opened, then download; *Remove Download* frees the space. A File Provider extension inside SDrive.app (sandboxed, built from `macos/fileprovider/` by `build.rs` with swiftc) asks a small server run by an sdrive agent on 127.0.0.1 (port and a random token handed over in the domain's `userInfo`; protocol in `src/fileprovider.rs`). The extension never contacts the NAS, so macOS's Local Network privacy (what blocks the official client's extension) does not apply. Inside `--write-root` (stored at enable) Finder can also create, edit, rename, move and delete (to the Drive recycle bin); elsewhere items are read-only. An edit to a file that changed on the NAS meanwhile is kept as a conflict copy. NAS changes reach Finder via the agent's long poll and a journal check every minute (about 20 s measured). Finder shows the usual cloud badges (not downloaded / downloading / local). Right-click: *Make Available Offline* (kept downloaded, also everything inside a folder, with a green check once on this Mac; the choice is kept in `ondemand/NAME.state`), *Make Available Online Only* (removes the local copies), *Get Link…* and *Browse Previous Versions…* (open the app). First time: System Settings → General → Login Items & Extensions → File Providers → switch on "sdrive". In the app: New Task → On-demand. |
| `sdrive app install [--open-at-login\|--no-open-at-login]` | **now** | macOS: build `~/Applications/SDrive.app`, one bundle holding the menu-bar app (`sdrive-ui`, the bundle's main program) and the agent (`sdrive`), so both share one Local Network permission. |
| `sdrive raw ACTION ['{json fields}'] [--cmd HEX]` | now | Send one action from the read-only allow-list and print the reply (secrets redacted). Write actions are refused before connecting. |

## Phase-2 safety rules (`pull`)

- Nothing is written to the NAS: `download`, `resume_get_token`, `resume_download` and `resume_get_status` are the only additions to the allow-list (the token is a temporary server-side transfer handle; no file changes). `long_poll` is only sent on `sdrive`'s own session.
- The destination must be a sub-folder of `~/SynologyDriveTest/` (override with `--allow-any-dest`). It must be new, empty, or an existing `sdrive` mirror of the **same** remote folder. Anything under `~/Library`, the official client's sync folders and `~/SynologyDrive` is always refused.
- Nothing is deleted: server deletions, local edits that would be overwritten, and items in the way are moved to `LOCAL/.trash/<run>/`.
- Limits: `--max-files 2000` and `--max-bytes 2G` by default; the plan is shown and the run refused when it is bigger.
- Every downloaded file is written to `.sdrive/tmp/<id>.part`, checked (size + MD4), given the server mtime, then renamed into place.

## Background service on macOS: Local Network permission

A command-line binary started by launchd has no app identity, so macOS's Local Network privacy
silently refuses its connections to the NAS (`No route to host`, os error 65): the same mechanism
that broke Synology's File Provider extension. `sdrive service install` therefore copies the
binary into `~/Applications/SDrive.app` (bundle id `io.github.denisq.sdrive`, with an
`NSLocalNetworkUsageDescription`, ad-hoc signed) and the agent runs it from there
(`AssociatedBundleIdentifiers` points at it). macOS then asks once whether "sdrive" may use the
local network; if no prompt appears, add `~/Applications/SDrive.app` with "+" in System Settings →
Privacy & Security → Local Network. Verified: the agent connected after that, and the permission
survived reinstalling (new code signature, same bundle id).

`sdrive service pause|resume|restart|sync LOCAL`: pause unloads the agent and parks its plist (it
stays off across logins), resume brings it back, restart restarts it, `sync` asks the running agent
for a full pass now ("Sync now").

**Change notifications.** `--watch` (and so the agent) sleeps until something happens: FSEvents
on the local folder (via the `notify` crate; `.sdrive` and `.trash` are ignored) and the server's
long poll on a second connection. A burst of events is coalesced (1.5 s of quiet) into one pass.
Measured: a file saved on the Mac reached the NAS in 4 s, a local rename was replayed on the NAS in
2 s. Changes made with **the same session** (for example `sdrive put` while the agent runs) do not
wake the long poll; changes from other devices are expected to. A cheap re-check (one request when
nothing changed) every 60 s covers that case. Passes on one folder are serialised with a lock file
(`.sdrive/lock`), so a manual `sdrive sync` never overlaps the agent.

**Desktop app.** `sdrive-ui` (build with `--features ui`; `sdrive app install` puts it in
`~/Applications/SDrive.app`) shows the sync tasks, their status and last result, and drives
`sdrive service …`, `sdrive status` and `sdrive login --password-stdin`. Per task, *Options…*
sets the direction, conflict rule, size limit, folders to sync (ticked from the NAS's folder list)
and skip patterns. It lives in the **menu bar**: the icon shows the overall state (a dot when a
task needs attention), the last synced files (from each pair's `recent` table), *Sync Now*,
*Pause/Resume Syncing*, the task folders and *Open sdrive…*. Closing the window keeps it in the
menu bar; *Quit* quits the app, the background syncs keep running.
`SDRIVE_UI_PAGE=tasks|add|activity|official|account` opens a given page (for screenshots) and
`SDRIVE_NO_TRAY=1` skips the menu-bar icon.

The supervised `--watch` loop never exits on errors (sleeping NAS, network change, refused run):
it logs, reconnects and backs off up to 1 minute. After a long-poll outage (sleep, Wi-Fi change)
it runs a full pass as soon as the connection is back, and a dead connection is noticed within
~90 s (60 s polls). A pass where nothing changed costs one request
(journal head) plus a local scan.

## Phase-3 safety rules (writes)

- Writes (`upload`, `rename`, `remove`) are only sent through a guard that requires every path to
  be equal to or below a `--write-root` (default `home/sdrive-test`), with no `..` or `.`
  parts. The read-only allow-list for every other command is unchanged.
- Writes only ever use sdrive's own session (`sdrive login`), never the official client's.
- `sync` refuses: a local folder that is suddenly empty while files were synced before (unmounted
  disk), a run deleting more than `--max-deletes` (default 20), a local folder under `~/Library`
  or the official sync folders, and (without `--init-existing`) a non-empty folder it did not
  create.
- Before every upload `sync` re-reads the server version; if it changed since the plan, the file
  is left for the next run (uploads are last-writer-wins on the server).

## Configuration and state (planned layout)

```
~/.config/synology-drive-rs/profile.json   host, port, user, device uuid, certificate pin
~/.config/synology-drive-rs/pairs.toml     sync pairs, filters, conflict policy      (P3)
~/.local/state/synology-drive-rs/<pair>/   sdrive's own journal cursor + base-state DB  (P2/P3)
Keychain / Secret Service / Credential Manager   session token (service "synology-drive-rs")
```

## Safety rules built into phase 1

- Allow-list of read actions in `client.rs` (`READ_ONLY_ACTIONS`); the encoder refuses to send
  file content.
- The official client's databases and logs are copied to a private temporary folder and opened
  read-only; the copy is deleted afterwards.
- The official token is only sent over TLS with the official client's certificate pin.
- `sdrive` never sends `connect`, `long_poll`, `unlink_connection` or `remove_session`.

## Examples

```sh
sdrive info
sdrive ls -l home/Documents
sdrive stat "/team-folders/photo/2026/IMG_0001.jpg"
sdrive changes --since head --follow              # live feed of changes
sdrive --json changes --since 2971000 | jq '.batch.events[] | select(.kind=="remove")'
sdrive status; echo "exit $?"                     # 0 = official client up to date, 2 = pending
```
