# synology-drive-rs

An unofficial command-line client for **Synology Drive**, written in Rust. Synology ships no CLI or
headless Drive client; this project is building one, starting with a strictly **read-only** phase.

> [!WARNING]
> **Unofficial and vibe coded.** This project is not affiliated with, endorsed by, or supported by
> Synology Inc. It was built with an AI coding assistant by reverse-engineering the protocol of the
> official Synology Drive Client (8.2.1 for macOS) and testing against one NAS (DSM 7.4, Drive
> Server 4.0.4). It comes with **no warranty**. Write commands only touch the folder you allow
> (`--write-root`, default `/mydrive/sdrive-test`), but use them knowingly. Feedback, bug reports and pull requests are very welcome.

## What works today

```console
$ sdrive info
server      mynas (DS220plus), Drive Server 4.0.4-17894, DSM 7.4-90080
user        alice (uid 1026), admin
my drive    /mydrive/  (journal head: sync_id 2971426)
team folder /team-folders/photo/  (view 5)

$ sdrive ls -l /mydrive
d          -  2025-03-08 15:16    2887427  Documents/
-       4.0K  2026-12-01 22:28    2971422  notes.sh

$ sdrive changes --since 2971419
  2971422  modify  /mydrive/notes.sh  (4.0K)
  2971425  remove  /mydrive/old.log
5 change(s) after sync_id 2971419 (now at 2971426); resume with --since 2971426

$ sdrive pull /mydrive/Books ~/SynologyDriveTest/Books
mkdir   Radical Candor/
get     Radical Candor/Radical Candor.epub  (4.7M, new)
done: 4 file(s) downloaded (26M), 4 MD4-verified, 4 folder(s) created, 0 moved to .trash, 0 renamed, 0 failed; cursor 2960654

$ sdrive verify ~/SynologyDriveTest/Books
/mydrive/Books: server has 4 file(s) and 4 folder(s); local copy matches 4 file(s) (26M) by size, MD4 and mtime, and 4 folder(s); 0 different, 0 missing

$ sdrive status        # is the official client really up to date?
Task "Home"  /mydrive/  ->  ~/Library/CloudStorage/SynologyDrive-Home/
  mode                 On-demand (macOS File Provider)
  server journal head  2971426
  daemon cursor        2971426  (event-db.sqlite)
  server changes not yet pulled: 0
  => up to date with the server
Tray counter: the UI could not read the syncing counts from the File Provider extension 12813 time(s)
  … a "processing N files" message can be stale. Trust the cursors above instead.
```

- `login` / `logout`: password login; the session token goes to the macOS Keychain (or Linux
  Secret Service). Your password is never stored.
- `info`, `ls`, `stat`: browse My Drive (`/mydrive/...`) and team folders (`/team-folders/<name>/...`).
- `changes`: the server's change journal after any `sync_id`, with `--follow`.
- `status`: compares the official client's local databases with the server's journal and tells you
  what is really pending, including why the tray counter can be stuck.
- `pull REMOTE LOCAL`: one-way mirror of a server folder into a local test folder
  (`~/SynologyDriveTest/...`), with `--dry-run`, size/count limits, MD4 verification, server
  mtimes, a state database, per-file resume after interruption, and nothing ever deleted locally
  (it goes to `.trash`). `--watch` keeps following the server's change journal; `--once` applies it
  once. `verify LOCAL` re-checks a mirror against the server.
- **Two-way sync** (`sync LOCAL REMOTE`, phase 3): three-way merge, renames kept as renames,
  conflicts keep both copies, deletions go to `.trash` / the Drive recycle bin, `--watch`,
  `--dry-run`, mass-delete and empty-folder guards. Writes are confined to `--write-root`
  (default `/mydrive/sdrive-test`) and need `sdrive login`. Plus `put`, `mkdir`, `mv`, `rm`.
- **Background service** (`service install LOCAL REMOTE`): a launchd agent that keeps a folder in
  sync, restarts at login and after crashes, and reports its state with `service list`.
- `--json` on every command, exit codes for scripts (see [CLI.md](CLI.md)).
- Without `sdrive login`, the tool can reuse the official client's session (it copies its database
  and opens the copy read-only). Requests are limited to an allow-list of read actions.

## Build

```sh
cargo build --release      # binary: target/release/sdrive
cargo test
```

## Documents

- [PROTOCOL.md](PROTOCOL.md): the wire protocol (framing, `PObject` encoding, actions, change journal), with what was verified live.
- [CURRENT-CLIENT.md](CURRENT-CLIENT.md): how the official macOS client is organised, and why its status can be wrong.
- [CLI.md](CLI.md): the CLI design and roadmap (download, two-way sync, background service).

## Credits

The `PObject` encoder/decoder and its test vectors are adapted from
[`sproto`](https://github.com/m1guelpf/sproto) by Miguel Piedrafita (MIT licence), and the protocol
notes build on his [Sproto write-up](https://gist.github.com/m1guelpf/f807fea7d64b461cff455de71d76c9b2).
Differences found with the newer client are listed in [PROTOCOL.md](PROTOCOL.md#9-differences-from-the-prior-art).

## Licence

MIT, see [LICENSE](LICENSE). Portions derived from `sproto` are © Miguel Piedrafita, MIT.
