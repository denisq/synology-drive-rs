# synology-drive-rs

An unofficial, open-source client for **Synology Drive**, written in Rust: a scriptable CLI with
two-way sync and a background service, plus everything learned so far about the official macOS
client and its protocol. Synology ships no CLI or headless Drive client, and the official macOS
client can report "up to date" or "processing N files" while nothing is syncing. This repository
is meant to be forked: all the reverse-engineering notes are here so anyone can check them on
their own NAS and help build a better client.

**Does your official client look stuck?** Run `sdrive status` (read-only; no login needed, it
reads a copy of the official client's database) to see what is really pending, and whether macOS
is blocking the client's File Provider extension. See
[CURRENT-CLIENT.md](CURRENT-CLIENT.md) for what that means and what to try.

> [!WARNING]
> **Unofficial and vibe coded.** This project is not affiliated with, endorsed by, or supported by
> Synology Inc. It was built with an AI coding assistant by reverse-engineering the protocol of the
> official Synology Drive Client (8.2.1 for macOS) and testing against one NAS (DSM 7.4, Drive
> Server 4.0.4). It comes with **no warranty**. Write commands only touch the folder you allow
> (`--write-root`, default `home/sdrive-test`), but use them knowingly. Feedback, bug reports and pull requests are very welcome.

<p align="center">
  <img src="docs/screenshots/tasks.png" width="640" alt="SDrive: sync, backup and on-demand tasks">
</p>

| Recent changes | NAS connections |
|---|---|
| <img src="docs/screenshots/activity.png" width="400" alt="Activity: recent changes"> | <img src="docs/screenshots/connections.png" width="400" alt="NAS connections"> |

## What works today

```console
$ sdrive info
server      mynas (DS220plus), Drive Server 4.0.4-17894, DSM 7.4-90080
user        alice (uid 1026), admin
session     own (via 192.0.2.10:6690)
home        home  (My Drive; journal head: sync_id 2971426)
team folder photo  (view 5)

$ sdrive ls -l home
d          -  2025-03-08 15:16    2887427  Documents/
-       4.0K  2026-12-01 22:28    2971422  notes.sh

$ sdrive changes --since 2971419
  2971422  modify  home/notes.sh  (4.0K)
  2971425  remove  home/old.log
5 change(s) after sync_id 2971419 (now at 2971426); resume with --since 2971426

$ sdrive pull home/Books ~/SynologyDriveTest/Books
mkdir   Radical Candor/
get     Radical Candor/Radical Candor.epub  (4.7M, new)
done: 4 file(s) downloaded (26M), 4 MD4-verified, 4 folder(s) created, 0 moved to .trash, 0 renamed, 0 failed; cursor 2960654

$ sdrive verify ~/SynologyDriveTest/Books
home/Books: server has 4 file(s) and 4 folder(s); local copy matches 4 file(s) (26M) by size, MD4 and mtime, and 4 folder(s); 0 different, 0 missing

$ sdrive status        # is the official client really up to date?
Task "Home"  home  ->  ~/Library/CloudStorage/SynologyDrive-Home/
  mode                 On-demand (macOS File Provider)
  server journal head  2971426
  daemon cursor        2971426  (event-db.sqlite)
  server changes not yet pulled: 0
  => up to date with the server
Tray counter: the UI could not read the syncing counts from the File Provider extension 12813 time(s)
  … a "processing N files" message can be stale. Trust the cursors above instead.
```

- `login` / `logout`: password login; the session token goes to the macOS Keychain (or Windows
  Credential Manager, or Linux Secret Service). Your password is never stored. Several **NAS connections** (`--nas NAME`):
  each sync task uses its own, so tasks can sync with different NASes or accounts.
- `info`, `ls`, `stat`: browse your home space (`home/...`, "My Drive") and team folders
  (`<team folder>/...`).
- **QuickConnect**: `sdrive login --host <QuickConnect ID>` finds the NAS on the LAN or, away from
  home, through its public address / DDNS on the forwarded port, or else Synology's relay.
- `changes`: the server's change journal after any `sync_id`, with `--follow`.
- `status`: compares the official client's local databases with the server's journal and tells you
  what is really pending, including why the tray counter can be stuck.
- `pull REMOTE LOCAL`: one-way mirror of a server folder into a local test folder
  (`~/SynologyDriveTest/...`), with `--dry-run`, size/count limits, MD4 verification, server
  mtimes, a state database, byte-level resume of large files after a dropped connection or a restart (both directions), and nothing ever deleted locally
  (it goes to `.trash`). `--watch` keeps following the server's change journal; `--once` applies it
  once. `verify LOCAL` re-checks a mirror against the server.
- **Two-way sync** (`sync LOCAL REMOTE`, phase 3): three-way merge, renames kept as renames,
  conflicts keep both copies, deletions go to `.trash` / the Drive recycle bin, `--watch`,
  `--dry-run`, mass-delete and empty-folder guards. Writes are confined to `--write-root`
  (default `home/sdrive-test`) and need `sdrive login`. Plus `put`, `mkdir`, `mv`, `rm`.
- **Backup tasks** (`--backup`, optional `--schedule hourly|daily@HH:MM`): this Mac → NAS, nothing
  ever deleted on the NAS; `sdrive restore` (and *Restore…* in the app) brings files back.
- **On-demand files** (macOS 15+): `sdrive ondemand enable NAME REMOTE` (or New Task → On-demand)
  shows a NAS folder in Finder whose files download only when opened, like the official client's
  on-demand mode but without its Local Network problem; edits, new files, renames and deletes go
  back to the NAS. Right-click in Finder: *Make Available Offline* / *Online Only* (green check
  when kept on this Mac), *Get Link…* (copy the link, choose who can open it, a protected link
  with password and expiry) and *Browse Previous Versions…* (open, save or restore one).
- **Selective sync** per pair: `--exclude` folders or name patterns, `--max-size`, `--direction
  two-way|download-only|upload-only`, `--keep-on-nas`.
- **Background service** (`service install LOCAL REMOTE`): a launchd agent that keeps a folder in
  sync, restarts at login and after crashes, and reports its state with `service list`. It reacts
  to changes within seconds: macOS file-system events (FSEvents) for the folder and the server's
  long poll for the NAS, with a cheap safety re-check every 60 s. `pause`, `resume`, `restart`,
  `sync` (a full pass now, no restart).
- **Desktop app** (`sdrive-ui`, installed as `~/Applications/SDrive.app` by `sdrive app install`):
  a menu-bar icon with the state and the last synced files, sync tasks with live status, *Sync
  now*, pause/resume, a folder browser for the NAS, task options (direction, folders to sync, skip patterns, size limit), the
  activity log, the official-client diagnosis with a "Copy report" button, and login. Every
  action goes through the `sdrive` CLI and its safety rules.
- `--json` on every command, exit codes for scripts (see [CLI.md](CLI.md)).
- Without `sdrive login`, the tool can reuse the official client's session (it copies its database
  and opens the copy read-only). Requests are limited to an allow-list of read actions.

## Install

**Download (macOS 15+, Apple Silicon or Intel):** one line in Terminal installs the latest
[release](https://github.com/denisq/synology-drive-rs/releases/latest): `~/Applications/SDrive.app`
(menu-bar app and background agent) and the `sdrive` command in `~/.local/bin`.

```sh
curl -fsSL https://github.com/denisq/synology-drive-rs/releases/latest/download/install.sh | sh
```

Then open SDrive, log in under **NAS connections** and add a task with **New Task**. The first
time you add an on-demand folder, switch on "SDrive" in System Settings → General → Login Items &
Extensions → File Providers. Run the same line again to update.

The app is not notarized by Apple (no paid developer account), so it is installed with `curl`,
which macOS does not quarantine. If you download `sdrive-macos.tar.gz` with a browser instead,
clear the quarantine before running it: `xattr -dr com.apple.quarantine sdrive-macos`, then
`./sdrive-macos/sdrive app install`.

**Windows 10/11, 64-bit (preview):** one line in PowerShell, no administrator rights:

```powershell
irm https://github.com/denisq/synology-drive-rs/releases/latest/download/install.ps1 | iex
```

It installs the tray app, the `sdrive` command and the background agent in
`%LOCALAPPDATA%\Programs\SDrive` and adds SDrive to the Start menu. Sync, backup, restore and
several NAS connections are there; **on-demand files, links and the version browser are not**
(they rest on macOS's File Provider), nor is the official-client diagnosis. The port is checked
by automated tests on Windows, but **has not yet synced with a real NAS there**: start with a
folder that does not matter, and please report what you find. The programs are not signed, so
Windows SmartScreen may warn if you download `sdrive-windows-x86_64.zip` with a browser. Names
Windows cannot store (such as `a:b` or `notes.`) are left alone on the NAS and noted in the log.

**Linux:** `sdrive-linux-x86_64.tar.gz` holds the CLI only (sync, backup and pull work; the
desktop app and on-demand files are not available).

**From source:** needs [Rust](https://rustup.rs) (stable, edition 2024).

```sh
git clone https://github.com/denisq/synology-drive-rs && cd synology-drive-rs
cargo install --path .                 # the CLI `sdrive`, into ~/.cargo/bin
cargo install --path . --features ui   # also the desktop app `sdrive-ui`
sdrive app install                     # macOS: ~/Applications/SDrive.app (menu bar + agent)
# Windows: cargo install --path . --features ui,windows-agent
cargo test
```

Try it safely, from least to most invasive:

```sh
sdrive status                                   # official client vs. server (read-only)
sdrive login                                    # your own session (token in the Keychain)
sdrive import --dry-run                         # what of the official client's tasks SDrive would set up
sdrive info && sdrive ls -l home                # read-only browsing
sdrive pull home/SomeSmallFolder ~/SynologyDriveTest/test --dry-run
sdrive sync ~/SynologyDriveTest/sync home/sdrive-test --dry-run   # writes only in home/sdrive-test
```

## Knowledge base

| document | what you find there |
|---|---|
| [PROTOCOL.md](PROTOCOL.md) | The Drive sync protocol on TCP 6690: TLS setup and certificate pinning, framing, the `PObject` binary encoding, every action used (list, journal, long poll, download, upload, rename, remove), error codes, server-side conflict semantics. Each fact is tagged *live*, *bin* or *prior*. |
| [CURRENT-CLIENT.md](CURRENT-CLIENT.md) | How the official macOS client works: processes, local databases, File Provider vs classic mode, where the tray counters come from and why they freeze, the macOS Local Network / NECP block that stops the File Provider extension, a dated diagnosis timeline. |
| [CLI.md](CLI.md) | The `sdrive` command set, exit codes, safety rules, and the roadmap. |

## Contributing

Every report from another NAS, DSM version or client version makes the notes more reliable.
Useful contributions:

- **Run `sdrive status`** on a Mac with the official client and open an issue with the output
  (it redacts tokens; still check before posting). Especially welcome: other DSM / Drive Server
  versions, classic (non-On-demand) sync, Intel Macs, Windows clients' logs.
- **Confirm or correct PROTOCOL.md**: `sdrive --trace raw <action> '{json}'` prints any
  allow-listed read request and its reply with secrets redacted.
- **Open questions** (see the end of PROTOCOL.md): delta transfers,
  deduplication (`refer`), `lock_id` semantics in long poll, team-folder and shared-with-me sync.
- **Roadmap** (CLI.md): long-poll + FSEvents instead of polling, Linux service
  testing, a small GUI.

Please never post session tokens, `sys.sqlite`, raw logs (they contain your session token in
clear text), certificate signatures, or your NAS's public address.

## Documents

- [PROTOCOL.md](PROTOCOL.md): the wire protocol (framing, `PObject` encoding, actions, change journal), with what was verified live.
- [CURRENT-CLIENT.md](CURRENT-CLIENT.md): how the official macOS client is organised, and why its status can be wrong.
- [CLI.md](CLI.md): the CLI design and roadmap (download, two-way sync, background service).
- [TESTING.md](TESTING.md): how to move from the official client to SDrive step by step, and what to put it through.

## Credits

Icons in the app: [Phosphor Icons](https://phosphoricons.com) (MIT), via `egui-pop-phosphor`.

The `PObject` encoder/decoder and its test vectors are adapted from
[`sproto`](https://github.com/m1guelpf/sproto) by Miguel Piedrafita (MIT licence), and the protocol
notes build on his [Sproto write-up](https://gist.github.com/m1guelpf/f807fea7d64b461cff455de71d76c9b2).
Differences found with the newer client are listed in [PROTOCOL.md](PROTOCOL.md#9-differences-from-the-prior-art).

## Licence

MIT, see [LICENSE](LICENSE). Portions derived from `sproto` are © Miguel Piedrafita, MIT.
