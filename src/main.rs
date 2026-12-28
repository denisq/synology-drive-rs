//! `sdrive`: an unofficial, read-only command-line client for Synology Drive Server.

use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use synology_drive_rs::channel::{self, TlsTrust};
use synology_drive_rs::client::{self, Client, ConnectOptions, Event};
use synology_drive_rs::mirror::{self, Action, DestKind, DestPolicy, Mirror, Outcome, StateDb};
use synology_drive_rs::pobject::PObject;
use synology_drive_rs::{errors, fmt, official, profile};

/// Exit codes (documented in CLI.md).
const EXIT_OK: i32 = 0;
const EXIT_ERROR: i32 = 1;
const EXIT_PENDING: i32 = 2;
const EXIT_AUTH: i32 = 3;

#[derive(Parser)]
#[command(
    name = "sdrive",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SDRIVE_BUILD"), ")"),
    about = "Unofficial Synology Drive client: sync, backup, on-demand files",
    after_help = "NAS paths: home/... (your personal space, \"My Drive\") or <team folder>/...\n\
                  e.g. home/Documents, photo/2020."
)]
struct Cli {
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Print every request and reply (secrets redacted) to stderr.
    #[arg(long, global = true)]
    trace: bool,
    /// Session to use: this CLI's own login, the official client's (read from a copy of its
    /// database), or own-then-official.
    #[arg(long, global = true, value_enum, default_value_t = AuthSource::Auto)]
    auth: AuthSource,
    /// Which NAS connection (a name given at `sdrive login --nas NAME`); see `sdrive nas list`.
    #[arg(long, global = true, default_value = profile::DEFAULT)]
    nas: String,
    /// Drive folder(s) where write commands may change things (repeatable). Writes anywhere else
    /// are refused before anything is sent.
    #[arg(long = "write-root", global = true, default_value = "home/sdrive-test")]
    write_roots: Vec<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq, Debug)]
enum AuthSource {
    Auto,
    Own,
    Official,
}

#[derive(Subcommand)]
enum Cmd {
    /// Log in with your DSM account; the session token goes to the OS keychain (never the password).
    Login {
        /// NAS address: IP, host name, or QuickConnect ID (e.g. `mynas`). Defaults to the official
        /// client's server.
        #[arg(long)]
        host: Option<String>,
        #[arg(long, default_value_t = 6690)]
        port: u16,
        /// DSM user name. Defaults to the official client's user.
        #[arg(long)]
        user: Option<String>,
        /// 2-factor code, if your account needs one.
        #[arg(long)]
        otp: Option<String>,
        /// Trust the certificate the NAS presents without asking (needed when not on a terminal).
        #[arg(long)]
        accept_cert: bool,
        /// Read the password from the first line of stdin (for the UI and scripts).
        #[arg(long)]
        password_stdin: bool,
    },
    /// Forget this CLI's saved login (local only).
    Logout,
    /// Server, user and folder overview.
    Info,
    /// List a folder.
    Ls {
        #[arg(default_value = "home")]
        path: String,
        /// Long format: type, size, modification time (UTC), sync id.
        #[arg(short, long)]
        long: bool,
        /// Exact byte sizes instead of K/M/G.
        #[arg(long)]
        bytes: bool,
    },
    /// List folders over one connection (used by the app's folder browser): reads one NAS path per
    /// line on stdin, answers one JSON line each. An empty line lists My Drive and the team folders.
    Browse,
    /// Show metadata of one file or folder.
    Stat { path: String },
    /// Show server-side changes after a sync id (the Drive change journal).
    Changes {
        /// Start after this sync id; `official` = the official client's cursor; `head` = now.
        #[arg(long, default_value = "official")]
        since: String,
        /// Limit to a subtree.
        #[arg(long, default_value = "home")]
        path: String,
        /// Stop after this many events.
        #[arg(long, default_value_t = 10_000)]
        max: usize,
        /// Keep polling for new changes (every --interval seconds). Ctrl-C to stop.
        #[arg(long)]
        follow: bool,
        #[arg(long, default_value_t = 10)]
        interval: u64,
    },
    /// Set up the official Synology Drive Client's tasks in SDrive: same NAS folder, mode,
    /// skip rules and read-only setting (read from a copy of its settings; nothing of the
    /// official client is changed). On-demand tasks are created; folder syncs are printed as the
    /// command to run once the task is removed from the official client (two apps must never
    /// sync the same folder).
    Import {
        /// Show what would be set up and stop.
        #[arg(long)]
        dry_run: bool,
        /// Only the official task with this number (as listed by --dry-run).
        #[arg(long)]
        task: Option<i64>,
    },
    /// What the official client really has left to do (server journal vs. its local databases).
    Status {
        /// How many pending changes to list.
        #[arg(long, default_value_t = 20)]
        show: usize,
    },
    /// Mirror a server folder into a local TEST folder (one-way, server -> local; never writes to the NAS).
    Pull {
        /// Server folder, e.g. /mydrive/Books or /team-folders/photo/2020.
        remote: String,
        /// Local destination: a new or empty folder under ~/SynologyDriveTest (or an existing sdrive mirror).
        local: std::path::PathBuf,
        /// Show exactly what would be downloaded, created or moved to .trash, and stop.
        #[arg(long)]
        dry_run: bool,
        /// Refuse when the plan has more files than this (or the folder has more entries than 10x this).
        #[arg(long, default_value_t = 2000)]
        max_files: usize,
        /// Refuse when the plan would download more than this (e.g. 500M, 2G).
        #[arg(long, default_value = "2G", value_parser = parse_size)]
        max_bytes: u64,
        /// After the initial mirror, keep applying server changes from the journal.
        #[arg(long)]
        watch: bool,
        /// Polling interval for --watch when long polling is not available (official session).
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Allow a destination outside ~/SynologyDriveTest (the official sync folders stay forbidden).
        #[arg(long)]
        allow_any_dest: bool,
        /// With an existing mirror: only apply journal changes since the saved cursor, then exit
        /// (no full scan). Fast incremental update for cron jobs.
        #[arg(long)]
        once: bool,
        /// Testing: rewind the saved cursor to this sync id before applying the journal.
        #[arg(long, hide = true)]
        from_cursor: Option<u64>,
    },
    /// Two-way sync of a local folder with a Drive folder (remote under --write-root, local under
    /// ~/SynologyDriveTest; needs `sdrive login`).
    Sync {
        /// Local folder (new, empty, or an existing sdrive folder for the same remote).
        local: std::path::PathBuf,
        /// Drive folder, e.g. /mydrive/sdrive-test (created if missing).
        remote: String,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
        /// What to do when both sides changed the same file.
        #[arg(long, value_enum, default_value_t = synology_drive_rs::sync::ConflictPolicy::KeepBoth)]
        conflict: synology_drive_rs::sync::ConflictPolicy,
        /// Refuse a run that would delete more than this many items (local trash + server bin).
        #[arg(long, default_value_t = 20)]
        max_deletes: usize,
        /// Keep running: sync again every --interval seconds.
        #[arg(long)]
        watch: bool,
        #[arg(long, default_value_t = 15)]
        interval: u64,
        /// Leave files modified in the last N seconds for the next run (still being written).
        #[arg(long, default_value_t = 3)]
        settle: u64,
        /// Allow a local folder outside ~/SynologyDriveTest (official sync folders stay forbidden).
        #[arg(long)]
        allow_any_dest: bool,
        /// First sync of a folder that already holds files (merged; a first run never deletes).
        #[arg(long)]
        init_existing: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Copy files back from the NAS into a backup's (or sync's) folder, or elsewhere with --to.
    /// By default only files missing locally are restored; nothing is overwritten or deleted.
    Restore {
        /// The task's local folder (as given to `service install`).
        local: std::path::PathBuf,
        /// Only this file or folder, relative to the task (default: everything).
        path: Option<String>,
        /// Restore into this folder instead of the task's folder.
        #[arg(long)]
        to: Option<std::path::PathBuf>,
        /// Replace local files that differ (default: keep them).
        #[arg(long)]
        overwrite: bool,
    },
    /// On-demand files (macOS): a NAS folder in Finder whose files download when opened.
    Ondemand {
        #[command(subcommand)]
        cmd: OndemandCmd,
    },
    /// (Internal) protocol experiments.
    #[command(hide = true)]
    DebugUploadResumeProbe {
        local: std::path::PathBuf,
        path: String,
        #[arg(default_value_t = 1_048_576)]
        cut: u64,
    },
    #[command(hide = true)]
    DebugResumeProbe {
        path: String,
        #[arg(default_value_t = 1_048_576)]
        cut: u64,
    },
    /// Saved NAS connections (one login each; tasks pick one with --nas).
    Nas {
        #[command(subcommand)]
        cmd: NasCmd,
    },
    /// What the background syncs changed lately, file by file (newest first).
    Recent {
        /// Only this sync folder (default: all background syncs).
        local: Option<std::path::PathBuf>,
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: usize,
    },
    /// Install ~/Applications/SDrive.app: the menu-bar app plus the background agent (macOS).
    App {
        #[command(subcommand)]
        cmd: AppCmd,
    },
    /// Run `sync --watch` in the background for a folder pair (launchd agent on macOS).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Create a folder on the NAS (only under --write-root; needs `sdrive login`).
    Mkdir { path: String },
    /// Upload a local file to the NAS (only under --write-root; needs `sdrive login`).
    Put {
        local: std::path::PathBuf,
        /// Destination Drive path (a file path, or an existing folder to put it in).
        remote: String,
        /// Overwrite even if the server copy changed since you last looked (default: refuse).
        #[arg(long)]
        force: bool,
        /// Testing: claim this server version as the base (to test conflict detection).
        #[arg(long, hide = true)]
        base_sync_id: Option<u64>,
        /// Testing: server conflict policy (compare_mtime or rename).
        #[arg(long, hide = true, default_value = "compare_mtime")]
        policy: String,
    },
    /// Rename or move on the NAS (only under --write-root; needs `sdrive login`).
    Mv {
        src: String,
        dst: String,
        #[arg(long, hide = true)]
        base_sync_id: Option<u64>,
    },
    /// Delete on the NAS, to the Drive recycle bin (only under --write-root; needs `sdrive login`).
    Rm {
        path: String,
        #[arg(long, hide = true)]
        base_sync_id: Option<u64>,
    },
    /// A file's link and who can open it. Options change it (only under --write-root)
    Link {
        /// NAS path (home/Documents/a.pdf) or id:<file_id>
        path: String,
        /// Who can open the link: private (only people it is shared with), internal (anyone
        /// signed in to this NAS) or public (anyone with the link)
        #[arg(long, value_name = "WHO")]
        access: Option<String>,
        /// What they may do: viewer, commenter or editor
        #[arg(long, default_value = "viewer")]
        role: String,
        /// Create or change the protected link (a second link with a password and/or expiry)
        #[arg(long)]
        protect: bool,
        /// Protected link: read its password from stdin
        #[arg(long, requires = "protect")]
        password_stdin: bool,
        /// Protected link: remove its password
        #[arg(long, requires = "protect", conflicts_with = "password_stdin")]
        no_password: bool,
        /// Protected link: valid until the end of this day (YYYY-MM-DD)
        #[arg(long, requires = "protect", value_name = "DATE")]
        expires: Option<String>,
        /// Protected link: never expires
        #[arg(long, requires = "protect", conflicts_with = "expires")]
        no_expiry: bool,
        /// Delete the protected link
        #[arg(long, conflicts_with = "protect")]
        unprotect: bool,
    },
    /// Previous versions of a file; save one (--get) or make it the current version (--restore)
    Versions {
        /// NAS path or id:<file_id>
        path: String,
        /// Save this version (a number from the list) to a local file
        #[arg(long, value_name = "VERSION", conflicts_with = "restore")]
        get: Option<u64>,
        /// Where --get saves (default: ~/Downloads/<name> (<date>).<ext>); never overwrites
        #[arg(long, requires = "get")]
        to: Option<std::path::PathBuf>,
        /// Upload this version as the newest one (only under --write-root; the current version
        /// stays in the history)
        #[arg(long, value_name = "VERSION")]
        restore: Option<u64>,
    },
    /// Check a mirror: recompute every local file's MD4 and compare with the server's file_hash.
    Verify {
        /// Local mirror folder created by `sdrive pull`.
        local: std::path::PathBuf,
    },
    /// Debug: send one allow-listed, read-only action with JSON fields and print the reply.
    Raw {
        action: String,
        #[arg(default_value = "{}")]
        fields: String,
        /// Override the command byte (hex, e.g. 01).
        #[arg(long, value_parser = parse_u8)]
        cmd: Option<u8>,
        /// Write any file content in the reply to this local file (must not exist yet).
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

/// Selective sync (shared by `sync` and `service install`).
#[derive(clap::Args, Clone, Default)]
struct FilterArgs {
    /// Skip a path from the task root (`/Photos`, `Photos/2019`) or a name at any depth
    /// (`*.mov`, `node_modules`). Repeat for more. Skipped items are left alone on both sides.
    #[arg(long = "exclude", value_name = "PATH|PATTERN")]
    exclude: Vec<String>,
    /// Skip files larger than this (e.g. 500M, 2G).
    #[arg(long, value_name = "SIZE", value_parser = synology_drive_rs::sync::parse_size)]
    max_size: Option<u64>,
    /// Which way changes flow.
    #[arg(long, value_enum, default_value_t = synology_drive_rs::sync::Direction::TwoWay)]
    direction: synology_drive_rs::sync::Direction,
    /// Keep files on the NAS when they are deleted on this computer.
    #[arg(long)]
    keep_on_nas: bool,
    /// A backup instead of a sync: this computer -> NAS only, nothing is ever deleted on the NAS,
    /// and when both sides changed this computer's version wins (the NAS one stays in Drive's
    /// version history). Restore with `sdrive restore`.
    #[arg(long)]
    backup: bool,
    /// When to run: continuous (on every change), hourly, or daily@HH:MM (local time).
    #[arg(long, value_name = "WHEN", value_parser = synology_drive_rs::sync::Schedule::parse)]
    schedule: Option<synology_drive_rs::sync::Schedule>,
}

impl FilterArgs {
    fn filter(&self) -> synology_drive_rs::sync::Filter {
        synology_drive_rs::sync::Filter {
            exclude: self
                .exclude
                .iter()
                .map(|e| e.trim().trim_end_matches('/').to_owned())
                .filter(|e| !e.is_empty())
                .collect(),
            max_size: self.max_size,
            direction: if self.backup {
                synology_drive_rs::sync::Direction::UploadOnly
            } else {
                self.direction
            },
            keep_remote: self.keep_on_nas || self.backup,
        }
    }
}

#[derive(Subcommand)]
enum OndemandCmd {
    /// Show NAS folder REMOTE in Finder (~/Library/CloudStorage/SDrive-NAME), files on demand.
    Enable { name: String, remote: String },
    /// Remove it from Finder (files stay on the NAS).
    Disable { name: String },
    /// List the on-demand folders.
    List,
    /// (Internal) the server the File Provider extension talks to; run by the background agent.
    #[command(hide = true)]
    Serve { name: String },
}

#[derive(Subcommand)]
enum NasCmd {
    /// List the saved connections: name, account, QuickConnect ID.
    List,
}

#[derive(Subcommand)]
enum AppCmd {
    /// Build or refresh ~/Applications/SDrive.app from this sdrive and the sdrive-ui next to it.
    Install {
        /// Open the menu-bar app when you log in.
        #[arg(long, conflicts_with = "no_open_at_login")]
        open_at_login: bool,
        /// Stop opening the menu-bar app at login.
        #[arg(long)]
        no_open_at_login: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Install and start a background sync for LOCAL <-> REMOTE (restarts at login and on crash).
    Install {
        local: std::path::PathBuf,
        remote: String,
        /// Seconds between checks.
        #[arg(long, default_value_t = 30)]
        interval: u64,
        #[arg(long, value_enum, default_value_t = synology_drive_rs::sync::ConflictPolicy::KeepBoth)]
        conflict: synology_drive_rs::sync::ConflictPolicy,
        #[arg(long, default_value_t = 20)]
        max_deletes: usize,
        /// sdrive binary the agent runs (default: this one; a cargo target/ build is refused).
        #[arg(long)]
        binary: Option<std::path::PathBuf>,
        /// The local folder may live outside ~/SynologyDriveTest (official sync folders stay forbidden).
        #[arg(long)]
        allow_any_dest: bool,
        /// The local folder already holds files: merge them on the first sync (never deletes).
        #[arg(long)]
        init_existing: bool,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Show installed background syncs with their state and last result.
    List,
    /// Stop a background sync until `resume` (also across logins).
    Pause { local: std::path::PathBuf },
    /// Start a paused background sync again.
    Resume { local: std::path::PathBuf },
    /// Restart a background sync now (it runs a full pass at once).
    Restart { local: std::path::PathBuf },
    /// Ask a running background sync for a full pass now, without restarting it.
    Sync { local: std::path::PathBuf },
    /// Show the last log lines of a background sync.
    Logs {
        local: std::path::PathBuf,
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
    /// Stop and remove a background sync (local files and the NAS are untouched).
    Uninstall { local: std::path::PathBuf },
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    let n: f64 = num
        .parse()
        .map_err(|_| format!("bad size {s:?} (examples: 500M, 2G)"))?;
    Ok((n * mult as f64) as u64)
}

fn parse_u8(s: &str) -> Result<u8, String> {
    u8::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}

fn main() {
    let cli = Cli::parse();
    synology_drive_rs::service::spawn_log_rotation();
    let code = match run(&cli) {
        Ok(code) => code,
        Err(e) => {
            let auth = e.chain().any(|c| {
                c.downcast_ref::<channel::ServerError>()
                    .is_some_and(|s| errors::is_session_error(s.code))
            });
            if cli.json {
                println!("{}", json!({ "error": format!("{e:#}") }));
            } else {
                eprintln!("error: {e:#}");
            }
            if auth {
                eprintln!("hint: the session is no longer valid; run `sdrive login`");
                EXIT_AUTH
            } else {
                EXIT_ERROR
            }
        }
    };
    std::process::exit(code);
}

/// `/team-folders/photo/2020` → `/team-folders/photo`; anything else → `/mydrive`.
/// Event paths from the server are relative to this root.
fn view_root(p: &str) -> String {
    match p.strip_prefix("/team-folders/") {
        Some(rest) => format!("/team-folders/{}", rest.split('/').next().unwrap_or("")),
        None => "/mydrive".to_owned(),
    }
}

/// Turn view-relative event paths into what people see (`home/...`, `photo/...`).
fn absolutize(events: &mut [Event], root: &str) {
    let root = shown(root);
    for e in events {
        e.path = format!("{root}{}", e.path);
        if let Some(t) = &mut e.to {
            *t = format!("{root}{t}");
        }
    }
}

/// User path (`home/Documents`, `photo/2020`, or the protocol forms) -> protocol path.
fn drive_path(p: &str) -> String {
    synology_drive_rs::paths::to_drive(p)
}

/// Protocol path -> what people see (`home/...`, `<team folder>/...`).
fn shown(p: &str) -> String {
    synology_drive_rs::paths::display(p)
}

struct Session {
    client: Client,
    source: &'static str,
}

fn connect(cli: &Cli) -> Result<Session> {
    connect_as(cli, cli.auth)
}

fn connect_as(cli: &Cli, auth: AuthSource) -> Result<Session> {
    connect_nas(cli, auth, &cli.nas)
}

fn connect_nas(cli: &Cli, auth: AuthSource, nas: &str) -> Result<Session> {
    let timeout = Duration::from_secs(30);
    let nas = if nas.is_empty() { profile::DEFAULT } else { nas };
    let own = profile::Profile::load_named(nas)?;
    let is_default = nas == profile::DEFAULT;
    if auth != AuthSource::Official {
        if let Some(p) = &own
            && let Some(token) = profile::load_token(&p.account())?
        {
            let pin = channel::parse_colon_hex(&p.cert_signature).context("bad cert pin in profile")?;
            // SDRIVE_FIRST_HOST / SDRIVE_FIRST_PORT (debugging): try this address first instead of the saved one.
            let first_host = std::env::var("SDRIVE_FIRST_HOST").unwrap_or_else(|_| p.host.clone());
            let first_port = std::env::var("SDRIVE_FIRST_PORT")
                .ok()
                .and_then(|x| x.parse().ok())
                .unwrap_or(p.port);
            let mut client = Client::open(ConnectOptions {
                host: first_host,
                port: first_port,
                trust: TlsTrust::PinnedSignature(pin),
                device_uuid: p.device_uuid.clone(),
                timeout,
                trace: cli.trace,
                quickconnect: p
                    .quickconnect
                    .clone()
                    .or_else(|| if is_default { official_quickconnect_id() } else { None }),
            })?;
            client.use_session(token, String::new());
            client.own_session = true;
            return Ok(Session { client, source: "own" });
        }
        if auth == AuthSource::Own || !is_default {
            bail!(
                "no saved login for NAS connection {:?}; run `sdrive login{}`",
                nas,
                if is_default {
                    String::new()
                } else {
                    format!(" --nas {nas} --host …")
                }
            );
        }
    }
    let snap = official::Snapshot::take()?;
    let c = snap.connection()?;
    if !c.use_ssl {
        bail!("the official connection does not use TLS; refusing to send its session in clear text");
    }
    let trust = match channel::parse_colon_hex(&c.ssl_signature) {
        Some(sig) if !sig.is_empty() => TlsTrust::PinnedSignature(sig),
        _ => bail!("the official client has no certificate pin; use `sdrive login` instead"),
    };
    let host = if c.server_ip.is_empty() {
        c.host_name.clone()
    } else {
        c.server_ip.clone()
    };
    if !cli.json && auth == AuthSource::Auto {
        eprintln!(
            "note: using the official client's session for {}@{} (read-only)",
            c.username, c.server_name
        );
    }
    let mut client = Client::open(ConnectOptions {
        host,
        port: if c.server_port == 0 { 6690 } else { c.server_port },
        trust,
        device_uuid: client::new_uuid(),
        timeout,
        trace: cli.trace,
        quickconnect: Some(c.server_name.clone()).filter(|n| synology_drive_rs::quickconnect::looks_like_id(n)),
    })?;
    client.use_session(c.session.clone(), c.restore_id.clone());
    Ok(Session {
        client,
        source: "official",
    })
}

/// The official client's QuickConnect ID (its `server_name`), if it has one.
fn official_quickconnect_id() -> Option<String> {
    let c = official::Snapshot::take().ok()?.connection().ok()?;
    Some(c.server_name).filter(|n| synology_drive_rs::quickconnect::looks_like_id(n))
}

/// Writes only ever use this CLI's own session (never the official client's), with the guard set.
fn connect_for_writes(cli: &Cli) -> Result<Client> {
    if cli.auth == AuthSource::Official {
        bail!("write commands never use the official client's session; run `sdrive login`");
    }
    let mut s = connect_as(cli, AuthSource::Own)?;
    s.client
        .allow_writes_under(cli.write_roots.iter().map(|r| drive_path(r)).collect());
    Ok(s.client)
}

fn say(cli: &Cli, text: &str, reply: &PObject) -> Result<i32> {
    if cli.json {
        print_json(&channel::redact(reply).to_json())?;
    } else {
        eprintln!("{text}");
    }
    Ok(EXIT_OK)
}

fn print_json(v: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn run(cli: &Cli) -> Result<i32> {
    match &cli.cmd {
        Cmd::Login {
            host,
            port,
            user,
            otp,
            accept_cert,
            password_stdin,
        } => login(
            cli,
            host.clone(),
            *port,
            user.clone(),
            otp.clone(),
            *accept_cert,
            *password_stdin,
        ),
        Cmd::Logout => {
            if let Some(p) = profile::Profile::load_named(&cli.nas)? {
                profile::delete_token(&p.account())?;
                profile::delete_named(&cli.nas)?;
                eprintln!("forgot the saved login for {}", p.account());
            } else {
                eprintln!("no saved login");
            }
            Ok(EXIT_OK)
        }
        Cmd::Info => info(cli),
        Cmd::Ls { path, long, bytes } => ls(cli, path, *long, *bytes),
        Cmd::Browse => browse(cli),
        Cmd::Stat { path } => {
            let mut s = connect(cli)?;
            let node = s.client.stat(&drive_path(path))?;
            if cli.json {
                print_json(&node.to_json())?;
            } else {
                let n = client::Node::from(&node);
                let kv = |k: &str, v: String| println!("{k:>14}  {v}");
                kv("path", node.str_or("path", "").to_owned());
                kv("type", n.file_type.clone());
                kv("size", format!("{} ({} bytes)", fmt::size(n.size), n.size));
                kv("modified", format!("{} UTC", fmt::utc(n.mtime)));
                kv("sync_id", n.sync_id.to_string());
                kv("max_id", node.u64_or("max_id", 0).to_string());
                kv("file_id", n.file_id.clone());
                kv("hash (md5)", n.hash.clone());
                kv("privilege", node.str_or("privilege", "").to_owned());
                kv(
                    "locked",
                    node.path("node_locking.is_locked")
                        .and_then(PObject::as_bool)
                        .unwrap_or(false)
                        .to_string(),
                );
            }
            Ok(EXIT_OK)
        }
        Cmd::Changes {
            since,
            path,
            max,
            follow,
            interval,
        } => changes(cli, since, path, *max, *follow, *interval),
        Cmd::Status { show } => status(cli, *show),
        Cmd::Import { dry_run, task } => import_official(cli, *dry_run, *task),
        Cmd::Pull {
            remote,
            local,
            dry_run,
            max_files,
            max_bytes,
            watch,
            interval,
            allow_any_dest,
            once,
            from_cursor,
        } => pull(
            cli,
            &PullOpts {
                remote: remote.clone(),
                local: local.clone(),
                dry_run: *dry_run,
                max_files: *max_files,
                max_bytes: *max_bytes,
                watch: *watch,
                interval: *interval,
                allow_any_dest: *allow_any_dest,
                once: *once,
                from_cursor: *from_cursor,
            },
        ),
        Cmd::Verify { local } => verify(cli, local),
        Cmd::Sync {
            local,
            remote,
            dry_run,
            conflict,
            max_deletes,
            watch,
            interval,
            settle,
            allow_any_dest,
            init_existing,
            filter,
        } => two_way(
            cli,
            local,
            remote,
            &SyncOpts {
                dry_run: *dry_run,
                conflict: if filter.backup {
                    synology_drive_rs::sync::ConflictPolicy::Local
                } else {
                    *conflict
                },
                max_deletes: *max_deletes,
                watch: *watch,
                interval: *interval,
                settle: *settle,
                allow_any_dest: *allow_any_dest,
                init_existing: *init_existing,
                filter: filter.filter(),
                schedule: filter.schedule.unwrap_or_default(),
            },
        ),
        Cmd::Service { cmd } => service_cmd(cli, cmd),
        Cmd::App { cmd } => app_cmd(cmd),
        Cmd::Ondemand { cmd } => ondemand_cmd(cli, cmd),
        Cmd::DebugUploadResumeProbe { local, path, cut } => {
            let mut s = connect_as(cli, AuthSource::Own)?;
            s.client
                .allow_writes_under(cli.write_roots.iter().map(|r| drive_path(r)).collect());
            println!("{}", s.client.upload_resume_probe(&drive_path(path), local, *cut)?);
            Ok(EXIT_OK)
        }
        Cmd::DebugResumeProbe { path, cut } => {
            let mut s = connect_as(cli, AuthSource::Own)?;
            let id = s.client.stat(&drive_path(path))?.str_or("file_id", "").to_owned();
            let id = if id.is_empty() {
                synology_drive_rs::client::id_string(s.client.stat(&drive_path(path))?.get("file_id"))
            } else {
                id
            };
            println!("{}", s.client.resume_probe(&id, *cut)?);
            Ok(EXIT_OK)
        }
        Cmd::Nas { cmd: NasCmd::List } => {
            let mut rows = Vec::new();
            for name in profile::list_names() {
                if let Some(p) = profile::Profile::load_named(&name)? {
                    let logged_in = profile::load_token(&p.account()).ok().flatten().is_some();
                    rows.push(json!({ "name": name, "account": p.account(), "quickconnect": p.quickconnect, "logged_in": logged_in }));
                }
            }
            if cli.json {
                print_json(&json!(rows))?;
            } else if rows.is_empty() {
                eprintln!("no saved connection; run `sdrive login`");
            } else {
                for r in &rows {
                    println!(
                        "{:<12} {}{}{}",
                        r["name"].as_str().unwrap_or(""),
                        r["account"].as_str().unwrap_or(""),
                        r["quickconnect"]
                            .as_str()
                            .map(|q| format!("  (QuickConnect {q})"))
                            .unwrap_or_default(),
                        if r["logged_in"] == true {
                            ""
                        } else {
                            "  [not logged in]"
                        }
                    );
                }
            }
            Ok(EXIT_OK)
        }
        Cmd::Restore {
            local,
            path,
            to,
            overwrite,
        } => restore_cmd(cli, local, path.as_deref(), to.as_deref(), *overwrite),
        Cmd::Recent { local, lines } => recent_cmd(cli, local.as_deref(), *lines),
        Cmd::Mkdir { path } => {
            let mut c = connect_for_writes(cli)?;
            let p = drive_path(path);
            let r = c.mkdir(&p)?;
            say(cli, &format!("created {}", shown(&p)), &r)
        }
        Cmd::Put {
            local,
            remote,
            force,
            base_sync_id,
            policy,
        } => {
            let mut c = connect_for_writes(cli)?;
            let mut dest = drive_path(remote);
            let existing = c.stat(&dest).ok();
            if existing.as_ref().is_some_and(|n| client::Node::from(n).is_dir()) {
                let name = local
                    .file_name()
                    .context("local path has no file name")?
                    .to_string_lossy();
                dest = format!("{}/{name}", dest.trim_end_matches('/'));
            }
            let current = c.stat(&dest).ok().map(|n| n.u64_or("sync_id", 0)).unwrap_or(0);
            let base = base_sync_id.unwrap_or(current);
            if current != 0 && !force && base_sync_id.is_none() {
                bail!("{dest} already exists on the NAS (sync id {base}); pass --force to replace it");
            }
            let r = c.upload(&dest, local, base, policy)?;
            say(
                cli,
                &format!(
                    "uploaded {} -> {} (sync id {})",
                    local.display(),
                    shown(&dest),
                    r.u64_or("sync_id", 0)
                ),
                &r,
            )
        }
        Cmd::Mv { src, dst, base_sync_id } => {
            let mut c = connect_for_writes(cli)?;
            let (src, dst) = (drive_path(src), drive_path(dst));
            let n = c.stat(&src)?;
            let (sid, mid) = match base_sync_id {
                Some(b) => (*b, *b),
                None => (n.u64_or("sync_id", 0), n.u64_or("max_id", 0)),
            };
            let r = c.rename(&src, &dst, sid, mid)?;
            say(cli, &format!("moved {} -> {}", shown(&src), shown(&dst)), &r)
        }
        Cmd::Rm { path, base_sync_id } => {
            let mut c = connect_for_writes(cli)?;
            let p = drive_path(path);
            let n = c.stat(&p)?;
            let (sid, mid) = match base_sync_id {
                Some(b) => (*b, *b),
                None => (n.u64_or("sync_id", 0), n.u64_or("max_id", 0)),
            };
            let r = c.remove(&p, sid, mid)?;
            say(cli, &format!("removed {} (to the Drive recycle bin)", shown(&p)), &r)
        }
        Cmd::Link {
            path,
            access,
            role,
            protect,
            password_stdin,
            no_password,
            expires,
            no_expiry,
            unprotect,
        } => link_cmd(
            cli,
            path,
            access.as_deref(),
            role,
            (*protect).then_some((*password_stdin, *no_password, expires.as_deref(), *no_expiry)),
            *unprotect,
        ),
        Cmd::Versions { path, get, to, restore } => versions_cmd(cli, path, *get, to.as_deref(), *restore),
        Cmd::Raw {
            action,
            fields,
            cmd,
            out,
        } => {
            let j: serde_json::Value = serde_json::from_str(fields).context("fields must be a JSON object")?;
            let f = PObject::from_json(&j).map_err(anyhow::Error::msg)?;
            if !matches!(f, PObject::Map(_)) {
                bail!("fields must be a JSON object");
            }
            if !client::OWN_SESSION_ONLY.contains(&action.as_str()) {
                Client::check_allowed(action)?;
            }
            let mut s = connect(cli)?;
            let r = match out {
                Some(o) => {
                    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(o)?;
                    let _ = cmd;
                    s.client.call_sink(action, f, &mut file)?
                }
                None => s.client.call_raw(action, f, *cmd)?,
            };
            print_json(&channel::redact(&r).to_json())?;
            Ok(EXIT_OK)
        }
    }
}

fn login(
    cli: &Cli,
    host: Option<String>,
    port: u16,
    user: Option<String>,
    otp: Option<String>,
    accept: bool,
    password_stdin: bool,
) -> Result<i32> {
    profile::check_name(&cli.nas)?;
    // Defaults and the known certificate pin come from the official client, if installed (only
    // for the default connection: another connection is another NAS).
    let official = if cli.nas == profile::DEFAULT {
        official::Snapshot::take().ok().and_then(|s| s.connection().ok())
    } else {
        None
    };
    let host = host
        .or_else(|| {
            official.as_ref().map(|c| {
                if c.server_ip.is_empty() {
                    c.host_name.clone()
                } else {
                    c.server_ip.clone()
                }
            })
        })
        .context("--host is required")?;
    let user = user
        .or_else(|| official.as_ref().map(|c| c.username.clone()))
        .context("--user is required")?;
    // The pin identifies the NAS itself, whatever route (LAN, DDNS, QuickConnect) reaches it.
    let official_pin = official
        .as_ref()
        .and_then(|c| channel::parse_colon_hex(&c.ssl_signature));
    // A bare name (no dots) is a QuickConnect ID: look up the routes to the NAS.
    let quickconnect = if synology_drive_rs::quickconnect::looks_like_id(&host) {
        Some(host.trim_start_matches("qc:").to_owned())
    } else {
        official
            .as_ref()
            .map(|c| c.server_name.clone())
            .filter(|n| synology_drive_rs::quickconnect::looks_like_id(n))
    };

    let uuid = client::new_uuid();
    let mut client = Client::open(ConnectOptions {
        host: if quickconnect.as_deref() == Some(host.trim_start_matches("qc:")) {
            String::new()
        } else {
            host.clone()
        },
        port,
        trust: TlsTrust::Insecure, // checked right below, before any secret is sent
        device_uuid: uuid.clone(),
        timeout: Duration::from_secs(30),
        trace: cli.trace,
        quickconnect: quickconnect.clone(),
    })?;
    eprintln!("connected via {}", client.route());
    let sig = client.peer_cert_signature().to_vec();
    let short = channel::to_colon_hex(&sig[..sig.len().min(16)]);
    if official_pin.as_deref() == Some(sig.as_slice()) {
        eprintln!("certificate matches the one the official client trusts ({short}…)");
    } else if accept {
        eprintln!("trusting certificate {short}… (--accept-cert)");
    } else if std::io::stdin().is_terminal() {
        eprint!(
            "The NAS presented a certificate with signature {short}…\nTrust it and pin it for future connections? [y/N] "
        );
        std::io::stderr().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        if !a.trim().eq_ignore_ascii_case("y") {
            bail!("certificate not trusted");
        }
    } else {
        bail!("unknown certificate {short}…; re-run on a terminal or pass --accept-cert");
    }

    let password = if password_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password(format!("Password for {user}@{host}: "))?
    };
    let token = client.login(&user, &password, otp.as_deref())?;
    drop(password);
    let (host, port) = match client.route().rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse().unwrap_or(port)),
        None => (host, port),
    };
    let p = profile::Profile {
        host,
        port,
        username: user,
        device_uuid: uuid,
        cert_signature: channel::to_colon_hex(&sig),
        quickconnect,
    };
    profile::store_token(&p.account(), &token)?;
    let path = p.save_named(&cli.nas)?;
    if cli.json {
        print_json(&json!({ "logged_in": p.account(), "profile": path }))?;
    } else {
        eprintln!(
            "logged in as {}; session saved in the keychain, settings in {}",
            p.account(),
            path.display()
        );
    }
    Ok(EXIT_OK)
}

fn info(cli: &Cli) -> Result<i32> {
    let mut s = connect(cli)?;
    let server = s.client.server_info()?;
    let user = s.client.call("query_user_info", PObject::Map(Default::default()))?;
    let views = s.client.team_folders_all()?;
    let home = s.client.stat("/mydrive/").ok();
    let head = s.client.journal_head("/mydrive/")?;
    if cli.json {
        return print_json(&json!({
            "auth": s.source, "server": server,
            "user": { "name": user.str_or("name", ""), "uid": user.u64_or("uid", 0), "is_admin": user.u64_or("is_admin_group", 0) != 0 },
            "my_drive": { "file_id": home.as_ref().map(|h| client::id_string(h.get("file_id"))), "max_sync_id": head },
            "team_folders": views,
        }))
        .map(|()| EXIT_OK);
    }
    println!(
        "server      {} ({}), Drive Server {}, DSM {}",
        server.server_name, server.host_name, server.package_version, server.dsm_version
    );
    println!(
        "user        {} (uid {}){}",
        user.str_or("name", ""),
        user.u64_or("uid", 0),
        if user.u64_or("is_admin_group", 0) != 0 {
            ", admin"
        } else {
            ""
        }
    );
    println!("session     {} (via {})", s.source, s.client.route());
    println!("home        home  (My Drive; journal head: sync_id {head})");
    for v in &views {
        println!(
            "team folder {}  (view {}{})",
            v.name,
            v.view_id,
            if v.can_sync { "" } else { ", sync disabled" }
        );
    }
    Ok(EXIT_OK)
}

fn ls(cli: &Cli, path: &str, long: bool, bytes: bool) -> Result<i32> {
    let mut s = connect(cli)?;
    let p = drive_path(path);
    let nodes = s.client.list_dir(&p)?;
    if cli.json {
        print_json(&serde_json::to_value(&nodes)?)?;
        return Ok(EXIT_OK);
    }
    for n in &nodes {
        let name = if n.is_dir() {
            format!("{}/", n.name)
        } else {
            n.name.clone()
        };
        if long {
            let size = if n.is_dir() {
                "-".into()
            } else if bytes {
                n.size.to_string()
            } else {
                fmt::size(n.size)
            };
            println!(
                "{} {:>10}  {}  {:>9}  {}",
                if n.is_dir() { 'd' } else { '-' },
                size,
                fmt::utc(n.mtime),
                n.sync_id,
                name
            );
        } else {
            println!("{name}");
        }
    }
    if long {
        let files = nodes.iter().filter(|n| !n.is_dir()).count();
        let total: u64 = nodes.iter().map(|n| n.size).sum();
        eprintln!(
            "{} folders, {files} files, {} (times in UTC)",
            nodes.len() - files,
            fmt::size(total)
        );
    }
    Ok(EXIT_OK)
}

/// The folders in `path`; "" = the places that can be synced: My Drive and the team folders.
fn browse_folder(c: &mut Client, path: &str) -> Result<Vec<serde_json::Value>> {
    if path.is_empty() {
        let mut out = vec![json!({ "name": "My Drive", "path": "home", "can_sync": true })];
        for v in c.team_folders_all()? {
            out.push(json!({ "name": v.name, "path": v.name, "can_sync": v.can_sync }));
        }
        return Ok(out);
    }
    let p = drive_path(path);
    let parent = shown(&p);
    Ok(c.list_folders(&p)?
        .iter()
        .map(|n| json!({ "name": n.name, "path": format!("{parent}/{}", n.name), "can_sync": true }))
        .collect())
}

/// Connecting takes seconds away from home, a listing does not: keep one connection for all.
fn browse(cli: &Cli) -> Result<i32> {
    use std::io::{BufRead, Write};
    let mut session: Option<Client> = connect(cli).ok().map(|s| s.client);
    for line in std::io::stdin().lock().lines() {
        let path = line?.trim().trim_matches('/').to_owned();
        let mut answer = Err(anyhow::anyhow!("not connected"));
        // A connection that broke (sleep, another network) is opened again once.
        for _ in 0..2 {
            if session.is_none() {
                match connect(cli) {
                    Ok(s) => session = Some(s.client),
                    Err(e) => {
                        answer = Err(e);
                        break;
                    }
                }
            }
            answer = browse_folder(session.as_mut().unwrap(), &path);
            match &answer {
                Err(e) if !e.chain().any(|c| c.is::<channel::ServerError>()) => session = None,
                _ => break,
            }
        }
        let reply = match answer {
            Ok(f) => json!({ "path": path, "folders": f }),
            Err(e) => json!({ "path": path, "error": format!("{e:#}") }),
        };
        let mut out = std::io::stdout().lock();
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(EXIT_OK)
}

fn resolve_since(since: &str, c: &mut Client) -> Result<u64> {
    match since {
        "head" => c.journal_head("/mydrive/"),
        "official" => {
            let snap = official::Snapshot::take()?;
            let ss = snap.sessions()?;
            let home = ss
                .iter()
                .find(|s| s.share_name == "home")
                .or(ss.first())
                .context("official client has no sync task")?;
            home.local
                .daemon_sync_id
                .context("official client has no sync cursor yet")
        }
        n => n
            .parse()
            .with_context(|| format!("--since must be a number, `official` or `head`, not {n:?}")),
    }
}

fn print_event(e: &Event) {
    let what = match e.to.as_deref() {
        Some(to) => format!("{} -> {to}", e.path),
        None => e.path.clone(),
    };
    let detail = if e.kind == "modify" && e.file_type == "file" {
        format!("  ({})", fmt::size(e.size))
    } else {
        String::new()
    };
    println!("{:>9}  {:<6}  {what}{detail}", e.sync_id, e.kind);
}

fn changes(cli: &Cli, since: &str, path: &str, max: usize, follow: bool, interval: u64) -> Result<i32> {
    let mut s = connect(cli)?;
    let mut cursor = resolve_since(since, &mut s.client)?;
    let path = drive_path(path);
    loop {
        let head = s.client.journal_head(&path)?;
        let mut batch = s.client.changes_since(&path, cursor, head, max)?;
        absolutize(&mut batch.events, &view_root(&path));
        if cli.json {
            if follow {
                for e in &batch.events {
                    println!("{}", serde_json::to_string(e)?);
                }
            } else {
                print_json(&json!({ "head": head, "batch": batch }))?;
            }
        } else {
            for e in &batch.events {
                print_event(e);
            }
            if !follow {
                eprintln!(
                    "{} change(s) after sync_id {} (now at {}{}); resume with --since {}",
                    batch.events.len(),
                    batch.since,
                    head,
                    if batch.truncated { ", truncated by --max" } else { "" },
                    batch.until
                );
            }
        }
        cursor = batch.until;
        if !follow {
            return Ok(EXIT_OK);
        }
        std::io::stdout().flush()?;
        std::thread::sleep(Duration::from_secs(interval.max(2)));
    }
}

fn status(cli: &Cli, show: usize) -> Result<i32> {
    let snap = official::Snapshot::take()?;
    let conn = snap.connection()?;
    let sessions = snap.sessions()?;
    let logs = snap.log_facts();
    let fp_blocks = if sessions.iter().any(|s| s.file_provider) {
        official::file_provider_network_blocks(15)
    } else {
        None
    };
    let mut s = connect(cli)?;

    let mut reports = Vec::new();
    let mut all_in_sync = true;
    for sess in &sessions {
        let base = sess.remote();
        let head = s.client.journal_head(&base)?;
        let daemon = sess.local.daemon_sync_id.unwrap_or(0);
        let mut pending = s.client.changes_since(&base, daemon, head, 100_000)?;
        absolutize(&mut pending.events, &view_root(&base));
        let fp = sess.local.file_provider_sync_id;
        let fp_lag = match fp {
            Some(f) if f < daemon => Some(s.client.changes_since(&base, f, daemon, 100_000)?.events.len()),
            _ => None,
        };
        let in_sync = pending.events.is_empty() && sess.error == 0;
        all_in_sync &= in_sync;
        reports.push((sess, base, head, pending, fp_lag, in_sync));
    }

    let tray_stale = logs.ui_fp_info_failures > 0;
    if fp_blocks.as_ref().is_some_and(official::NetworkBlocks::any) {
        all_in_sync = false;
    }
    if cli.json {
        let tasks: Vec<_> = reports
            .iter()
            .map(|(sess, base, head, pending, fp_lag, in_sync)| {
                json!({
                    "task": sess.name, "remote": shown(base), "local_folder": sess.sync_folder,
                    "mode": if sess.file_provider { "file_provider" } else { "classic" },
                    "server_head": head,
                    "daemon_cursor": sess.local.daemon_sync_id,
                    "file_provider_cursor": sess.local.file_provider_sync_id,
                    "pending_server_changes": pending.events.len(),
                    "pending": pending.events.iter().take(show).collect::<Vec<_>>(),
                    "file_provider_changes_behind_daemon": fp_lag,
                    "local_db": sess.local,
                    "task_status": sess.status, "task_error": sess.error,
                    "in_sync": in_sync,
                })
            })
            .collect();
        print_json(&json!({
            "connection": { "server": conn.server_name, "user": conn.username, "linked": conn.linked, "error": conn.error, "status": conn.status },
            "auth": s.source,
            "tasks": tasks,
            "tray_counter_stale": tray_stale,
            "file_provider_network_blocked": fp_blocks,
            "logs": logs,
            "in_sync": all_in_sync,
        }))?;
        return Ok(if all_in_sync { EXIT_OK } else { EXIT_PENDING });
    }

    println!(
        "Official Synology Drive Client: {}@{} (connection {}linked, error {})",
        conn.username,
        conn.server_name,
        if conn.linked { "" } else { "NOT " },
        conn.error
    );
    for (sess, base, head, pending, fp_lag, in_sync) in &reports {
        println!();
        println!("Task \"{}\"  {}  ->  {}", sess.name, shown(base), sess.sync_folder);
        println!(
            "  mode                 {}",
            if sess.file_provider {
                "On-demand (macOS File Provider)"
            } else {
                "classic folder sync"
            }
        );
        println!("  server journal head  {head}");
        println!(
            "  daemon cursor        {}  (event-db.sqlite)",
            opt(sess.local.daemon_sync_id)
        );
        println!(
            "  File Provider cursor {}  (file.db){}",
            opt(sess.local.file_provider_sync_id),
            fp_lag
                .map(|n| format!(", {n} server change(s) newer than it"))
                .unwrap_or_default()
        );
        println!("  server changes not yet pulled: {}", pending.events.len());
        for e in pending.events.iter().take(show) {
            print!("    ");
            print_event(e);
        }
        if sess.local.file_provider_pending_contents.unwrap_or(0) > 0 {
            println!(
                "  local content versions staged by the File Provider: {}",
                opt(sess.local.file_provider_pending_contents)
            );
        }
        println!(
            "  => {}",
            if *in_sync {
                "daemon up to date with the server"
            } else {
                "NOT up to date"
            }
        );
        if sess.file_provider && fp_blocks.as_ref().is_some_and(official::NetworkBlocks::any) {
            println!("  => Finder side (File Provider) NOT syncing: the extension cannot reach the NAS (see below)");
        }
    }
    println!();
    if tray_stale {
        println!(
            "Tray counter: the UI could not read the syncing counts from the File Provider extension {} time(s)",
            logs.ui_fp_info_failures
        );
        println!(
            "  (first {}, last {}). While that fails it keeps showing its last value, so a",
            logs.ui_fp_info_first_failure.as_deref().unwrap_or("?"),
            logs.ui_fp_info_last_failure.as_deref().unwrap_or("?")
        );
        println!("  \"processing N files\" message can be stale. Trust the cursors above instead.");
    }
    if let Some(b) = &fp_blocks
        && b.any()
    {
        println!(
            "\nPROBLEM: the File Provider extension cannot reach the NAS (last {} min):",
            b.minutes
        );
        if b.channel_failures > 0 {
            println!(
                "  {} \"Failed to open channel\" errors from the extension, last {}.",
                b.channel_failures,
                b.channel_last.as_deref().unwrap_or("?")
            );
        }
        if b.dropped_connections > 0 {
            println!(
                "  {} connection(s) dropped by macOS (kernel \"reason: NECP\" = Local Network permission), last {}.",
                b.dropped_connections,
                b.last.as_deref().unwrap_or("?")
            );
        }
        println!("  Server changes no longer reach Finder and Finder changes are not uploaded. The daemon and");
        println!("  this tool are not affected. Things to try, in order:");
        println!("  1. System Settings > Privacy & Security > Local Network: both \"Synology Drive Client\"");
        println!("     entries on (the launcher in /Applications and the real app in");
        println!("     ~/Library/Application Support/SynologyDrive, com.synology.CloudStationUI).");
        println!("  2. Quit and restart Synology Drive Client. 3. Restart the Mac.");
    }
    if logs.file_provider_channel_errors > 0 {
        println!(
            "File Provider extension: {} broken server channel(s) logged, last {}.",
            logs.file_provider_channel_errors,
            logs.file_provider_last_channel_error.as_deref().unwrap_or("?")
        );
    }
    if let Some(t) = &logs.daemon_last_idle {
        println!("Daemon last reported an empty event pool at {t}.");
    }
    Ok(if all_in_sync { EXIT_OK } else { EXIT_PENDING })
}

fn opt(v: Option<u64>) -> String {
    v.map_or_else(|| "-".into(), |v| v.to_string())
}

// ---------------------------------------------------------------------------------------------
// pull / verify (phase 2)
// ---------------------------------------------------------------------------------------------

struct PullOpts {
    remote: String,
    local: std::path::PathBuf,
    dry_run: bool,
    max_files: usize,
    max_bytes: u64,
    watch: bool,
    interval: u64,
    allow_any_dest: bool,
    once: bool,
    from_cursor: Option<u64>,
}

/// Quote an argument for a shell command line shown to people.
fn sh_quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c)) {
        a.to_owned()
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

/// An official task name as an SDrive on-demand name (letters, digits, - and _).
fn import_name(name: &str, fallback: &str) -> String {
    let n: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let n = n.trim_matches('-').to_owned();
    if n.is_empty() { fallback.to_owned() } else { n }
}

fn import_official(cli: &Cli, dry_run: bool, only: Option<i64>) -> Result<i32> {
    let snap = official::Snapshot::take()?;
    let sessions: Vec<_> = snap
        .sessions()?
        .into_iter()
        .filter(|s| only.is_none_or(|id| s.id == id))
        .collect();
    if sessions.is_empty() {
        bail!(
            "the official client has no tasks{}",
            only.map(|i| format!(" numbered {i}")).unwrap_or_default()
        );
    }
    let exe = std::env::current_exe()?;
    let mut global: Vec<String> = Vec::new();
    if cli.nas != profile::DEFAULT {
        global.extend(["--nas".into(), cli.nas.clone()]);
    }
    let mut failed = 0;
    for s in &sessions {
        let remote = s.remote();
        let filter = snap.filter(s.id);
        let excludes = filter.excludes();
        let title = if s.name.is_empty() {
            shown(&remote)
        } else {
            s.name.clone()
        };
        println!(
            "Official task {}: \"{title}\"  {}  ->  {}",
            s.id,
            shown(&remote),
            s.sync_folder
        );
        println!(
            "  {}{}{}",
            if s.file_provider {
                "on-demand files"
            } else {
                "folder sync"
            },
            if s.read_only { ", read-only" } else { "" },
            if excludes.is_empty() {
                String::new()
            } else {
                format!(", skips {}", excludes.join(", "))
            }
        );
        if filter.max_size > 0 {
            println!(
                "  note: it also skips files over a size limit ({}); set --max-size yourself",
                filter.max_size
            );
        }
        let mut args = global.clone();
        if s.file_provider {
            let name = import_name(&s.name, &format!("task{}", s.id));
            if ondemand_dir().join(format!("{name}.json")).exists() {
                println!("  already in SDrive as on-demand folder {name:?}: skipped\n");
                continue;
            }
            if !s.read_only {
                args.extend(["--write-root".into(), remote.clone()]);
            }
            args.extend(["ondemand".into(), "enable".into(), name.clone(), remote.clone()]);
            let line = format!(
                "sdrive {}",
                args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ")
            );
            println!("  SDrive: {line}");
            println!(
                "  Finder: ~/Library/CloudStorage/SDrive-{name} (macOS gives each app its own folder there; the\n  \
official one stays as it is, so turn off its on-demand task once you are happy with SDrive's)."
            );
            if !excludes.is_empty() {
                println!(
                    "  note: on-demand folders show everything (nothing is downloaded until opened), so the skip rules do not apply"
                );
            }
            if !s.read_only {
                println!(
                    "  note: SDrive may change anything in {} from Finder, like the official client",
                    shown(&remote)
                );
            }
            if !dry_run {
                let st = std::process::Command::new(&exe).args(&args).status()?;
                if !st.success() {
                    failed += 1;
                }
            }
        } else {
            if s.sync_direction != 0 {
                println!(
                    "  its sync direction (code {}) is not two-way and is not mapped yet: create it yourself with\n  \
`sdrive service install LOCAL REMOTE --direction download-only|upload-only`\n",
                    s.sync_direction
                );
                continue;
            }
            args.extend([
                "service".into(),
                "install".into(),
                s.sync_folder.trim_end_matches('/').to_owned(),
                remote.clone(),
                "--allow-any-dest".into(),
                "--init-existing".into(),
            ]);
            for e in &excludes {
                args.extend(["--exclude".into(), e.clone()]);
            }
            if s.keep_on_nas {
                args.push("--keep-on-nas".into());
            }
            if s.read_only {
                args.extend(["--direction".into(), "download-only".into()]);
            }
            let line = format!(
                "sdrive {}",
                args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ")
            );
            println!(
                "  Not created now: the official client still syncs this folder, and two apps syncing one\n  \
folder fight over every change. In Synology Drive Client, remove this task (keep the files), then run:\n    {line}\n  \
SDrive then adopts the folder as it is (the first pass merges and never deletes)."
            );
        }
        println!();
    }
    if dry_run {
        println!("Nothing was changed (--dry-run).");
    }
    Ok(if failed == 0 { EXIT_OK } else { EXIT_ERROR })
}

fn home_dir() -> std::path::PathBuf {
    synology_drive_rs::platform::home()
}

fn dest_policy(allow_any: bool) -> DestPolicy {
    let home = home_dir();
    // macOS manages ~/Library/CloudStorage. The official client's sync folders are off limits
    // while it still has them; ~/SynologyDrive (its default) also when its settings can't be read.
    let mut forbidden = vec![home.join("Library/CloudStorage")];
    let sessions = official::Snapshot::take().and_then(|snap| snap.sessions());
    if sessions.is_err() && official::data_dir().exists() {
        forbidden.push(home.join("SynologyDrive"));
    }
    if let Ok(sessions) = sessions {
        forbidden.extend(
            sessions
                .into_iter()
                .filter(|s| !s.sync_folder.is_empty())
                .map(|s| s.sync_folder.into()),
        );
    }
    DestPolicy {
        test_root: home.join("SynologyDriveTest"),
        home,
        allow_any,
        allow_nonempty: false,
        forbidden,
    }
}

fn absolute(p: &std::path::Path) -> Result<std::path::PathBuf> {
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    Ok(synology_drive_rs::platform::native(&p))
}

fn run_id() -> String {
    let t = mirror::unix_secs(std::time::SystemTime::now());
    fmt::utc(t).replace([' ', ':'], "-")
}

fn print_plan(plan: &mirror::Plan) {
    for a in &plan.actions {
        match a {
            Action::Mkdir { rel } => println!("mkdir   {rel}/"),
            Action::Download { entry, reason } => {
                println!("get     {}  ({}, {reason})", entry.rel, fmt::size(entry.size))
            }
            Action::Trash { rel, reason } => println!("trash   {rel}  ({reason})"),
            Action::Keep { .. } => {}
        }
    }
}

fn pull(cli: &Cli, o: &PullOpts) -> Result<i32> {
    let remote = drive_path(&o.remote);
    let dest = absolute(&o.local)?;
    let policy = dest_policy(o.allow_any_dest);
    let kind = mirror::check_destination(&dest, &remote, &policy)?;
    let mut s = connect(cli)?;
    let root = s
        .client
        .stat(&remote)
        .with_context(|| format!("cannot open {} on the NAS", shown(&remote)))?;
    if client::Node::from(&root).file_type != "dir" {
        bail!("{remote} is not a folder (pull mirrors folders)");
    }
    if o.once || o.from_cursor.is_some() {
        if kind != DestKind::Ours {
            bail!("--once / --from-cursor need an existing mirror; run a full `sdrive pull` first");
        }
        let db = StateDb::open(&dest)?;
        if let Some(c) = o.from_cursor {
            db.set_cursor(c)?;
        }
        let mut m = Mirror {
            dest: dest.clone(),
            db,
            client: &mut s.client,
            run_id: run_id(),
            verbose: !cli.json,
        };
        return watch(cli, &mut m, &remote, o);
    }
    // Journal head first: anything that changes while we list is replayed by --watch / next pull.
    let head = s.client.journal_head(&remote)?;
    let mut skipped = Vec::new();
    let remote_tree = mirror::walk(&mut s.client, &remote, o.max_files.saturating_mul(10), &mut skipped)?;
    for sk in &skipped {
        eprintln!("warning: skipping {sk}");
    }
    let state_rows = if kind == DestKind::Ours {
        StateDb::open(&dest)?.all()?
    } else {
        Default::default()
    };
    let plan = mirror::plan_full(&remote_tree, &state_rows, |rel| mirror::local_info(&dest, rel));
    let over_limit = plan.download_files > o.max_files || plan.download_bytes > o.max_bytes;

    if o.dry_run || over_limit {
        if cli.json {
            print_json(
                &json!({ "remote": remote, "local": dest, "head": head, "dry_run": true, "over_limit": over_limit, "plan": plan }),
            )?;
        } else {
            print_plan(&plan);
            eprintln!(
                "plan for {} -> {}: {} file(s) to download ({}), {} folder(s) to create, {} to move to .trash, {} unchanged",
                shown(&remote),
                dest.display(),
                plan.download_files,
                fmt::size(plan.download_bytes),
                plan.mkdir,
                plan.trash,
                plan.unchanged
            );
        }
        if over_limit {
            bail!(
                "the plan exceeds the limits (--max-files {}, --max-bytes {}); pick a smaller folder or raise them",
                o.max_files,
                fmt::size(o.max_bytes)
            );
        }
        return Ok(EXIT_OK);
    }

    std::fs::create_dir_all(&dest)?;
    let db = StateDb::open(&dest)?;
    if kind == DestKind::New {
        db.set_meta("remote_root", &remote)?;
        db.set_meta("created", &mirror::unix_secs(std::time::SystemTime::now()).to_string())?;
    }
    db.set_meta("auth", s.source)?;
    let mut m = Mirror {
        dest: dest.clone(),
        db,
        client: &mut s.client,
        run_id: run_id(),
        verbose: !cli.json,
    };
    let mut out = Outcome::default();
    m.apply(&plan, &mut out)?;
    m.db.set_cursor(head)?;
    report(cli, &remote, &dest, head, &out)?;
    if !o.watch {
        return Ok(if out.failed.is_empty() { EXIT_OK } else { EXIT_ERROR });
    }
    if o.once {
        return Ok(EXIT_OK);
    }
    watch(cli, &mut m, &remote, o)
}

fn report(cli: &Cli, remote: &str, dest: &std::path::Path, cursor: u64, out: &Outcome) -> Result<()> {
    if cli.json {
        return print_json(&json!({ "remote": remote, "local": dest, "cursor": cursor, "result": out }));
    }
    eprintln!(
        "done: {} file(s) downloaded ({}), {} MD4-verified, {} folder(s) created, {} moved to .trash, {} renamed, {} failed; cursor {cursor}",
        out.downloaded,
        fmt::size(out.bytes),
        out.verified_md4,
        out.created_dirs,
        out.trashed,
        out.renamed,
        out.failed.len()
    );
    Ok(())
}

fn watch(cli: &Cli, m: &mut Mirror<'_>, remote: &str, o: &PullOpts) -> Result<i32> {
    let base = mirror::view_relative(remote);
    let long_poll = m.client.own_session;
    let view_id = if long_poll { m.client.view_id_of(remote)? } else { 0 };
    if !o.once && !cli.json {
        eprintln!(
            "watching {remote} ({}); Ctrl-C to stop",
            if long_poll {
                "long poll".to_owned()
            } else {
                format!(
                    "polling every {}s; log in with `sdrive login` for long poll",
                    o.interval
                )
            }
        );
    }
    // Long poll wakes up for any change in the view; if it keeps waking up without new journal
    // entries for us, fall back to plain polling for a while instead of spinning.
    let mut idle_wakeups = 0u32;
    loop {
        let cursor = m.db.cursor()?.unwrap_or(0);
        let head = m.client.journal_head(remote)?;
        if head > cursor {
            idle_wakeups = 0;
            let batch = m.client.changes_since(remote, cursor, head, 100_000)?;
            let mut out = Outcome::default();
            let bytes: u64 = batch.events.iter().filter(|e| e.kind == "modify").map(|e| e.size).sum();
            if bytes > o.max_bytes {
                bail!(
                    "the next batch would download {} (> --max-bytes); run `sdrive pull` to review",
                    fmt::size(bytes)
                );
            }
            mirror::apply_events(m, remote, &base, &batch.events, o.max_files, &mut out)?;
            m.db.set_cursor(batch.until)?;
            if o.once || out.downloaded + out.trashed + out.renamed + out.created_dirs + out.failed.len() > 0 {
                report(cli, remote, &m.dest, batch.until, &out)?;
            }
            if o.once {
                return Ok(if out.failed.is_empty() { EXIT_OK } else { EXIT_ERROR });
            }
            continue;
        }
        if o.once {
            report(cli, remote, &m.dest, cursor, &Outcome::default())?;
            return Ok(EXIT_OK);
        }
        if long_poll && idle_wakeups < 3 {
            match m.client.long_poll(view_id, head + 1, 120) {
                Ok(true) => idle_wakeups += 1,
                Ok(false) => idle_wakeups = 0,
                Err(e) => {
                    // A read timeout just means the server held the poll a bit longer than asked.
                    let timed_out = e.chain().any(|c| {
                        c.downcast_ref::<std::io::Error>().is_some_and(|io| {
                            matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                        })
                    });
                    m.client.reconnect()?;
                    if !timed_out {
                        eprintln!("warning: long poll failed ({e:#}); polling instead");
                        std::thread::sleep(Duration::from_secs(o.interval.max(5)));
                    }
                }
            }
        } else {
            if idle_wakeups >= 3 {
                eprintln!("warning: long poll keeps waking up without new changes; polling for a while");
                idle_wakeups = 0;
            }
            std::thread::sleep(Duration::from_secs(o.interval.max(5)));
        }
    }
}

fn verify(cli: &Cli, local: &std::path::Path) -> Result<i32> {
    let dest = absolute(local)?;
    if !dest.join(mirror::STATE_DIR).join("state.sqlite").exists() {
        bail!("{} is not an sdrive mirror", dest.display());
    }
    let db = StateDb::open(&dest)?;
    let remote = db.meta("remote_root")?.context("mirror has no remote_root")?;
    let mut s = connect(cli)?;
    let mut skipped = Vec::new();
    let tree = mirror::walk(&mut s.client, &remote, usize::MAX, &mut skipped)?;
    let (mut ok, mut bad, mut missing, mut bytes) = (Vec::new(), Vec::new(), Vec::new(), 0u64);
    let mut dirs = 0;
    for e in &tree {
        let p = dest.join(&e.rel);
        if e.is_dir {
            if p.is_dir() {
                dirs += 1
            } else {
                missing.push(format!("{}/", e.rel))
            }
            continue;
        }
        let Ok(data) = std::fs::read(&p) else {
            missing.push(e.rel.clone());
            continue;
        };
        let h = mirror::md4_hex(&data);
        let mtime = mirror::local_info(&dest, &e.rel).map(|l| l.mtime).unwrap_or(0);
        if data.len() as u64 == e.size && h == e.hash && mtime == e.mtime {
            ok.push(e.rel.clone());
            bytes += e.size;
        } else {
            bad.push(format!(
                "{} (size {}/{}, md4 {}, mtime {}/{})",
                e.rel,
                data.len(),
                e.size,
                if h == e.hash { "ok" } else { "DIFFERENT" },
                mtime,
                e.mtime
            ));
        }
    }
    let files = tree.iter().filter(|e| !e.is_dir).count();
    let good = bad.is_empty() && missing.is_empty();
    if cli.json {
        print_json(&json!({
            "remote": remote, "local": dest, "server_files": files, "server_folders": tree.len() - files,
            "matching_files": ok.len(), "matching_folders": dirs, "bytes": bytes,
            "mismatched": bad, "missing": missing, "ok": good,
        }))?;
    } else {
        for b in &bad {
            println!("DIFF     {b}");
        }
        for m in &missing {
            println!("MISSING  {m}");
        }
        println!(
            "{}: server has {files} file(s) and {} folder(s); local copy matches {} file(s) ({}) by size, MD4 and mtime, and {dirs} folder(s); {} different, {} missing",
            shown(&remote),
            tree.len() - files,
            ok.len(),
            fmt::size(bytes),
            bad.len(),
            missing.len()
        );
    }
    Ok(if good { EXIT_OK } else { EXIT_PENDING })
}

// ---------------------------------------------------------------------------------------------
// sync (phase 3)
// ---------------------------------------------------------------------------------------------

struct SyncOpts {
    dry_run: bool,
    conflict: synology_drive_rs::sync::ConflictPolicy,
    max_deletes: usize,
    watch: bool,
    interval: u64,
    settle: u64,
    allow_any_dest: bool,
    init_existing: bool,
    filter: synology_drive_rs::sync::Filter,
    /// Scheduled runs (backups); continuous = on every change.
    schedule: synology_drive_rs::sync::Schedule,
}

fn host_tag() -> String {
    let h = synology_drive_rs::platform::host_name().to_lowercase();
    let h: String = h.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if h.is_empty() { "this-computer".into() } else { h }
}

/// Everything a sync pass needs that survives between passes in --watch mode.
struct SyncCtx {
    client: Client,
    dest: std::path::PathBuf,
    remote: String,
    kind: DestKind,
    host: String,
}

struct PassResult {
    noop: bool,
    deferred: bool,
    failed: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct OndemandConfig {
    name: String,
    remote: String,
    nas: String,
    port: u16,
    token: String,
    /// Where Finder may write (drive paths); outside them items are read-only.
    #[serde(default)]
    write_roots: Vec<String>,
}

fn ondemand_dir() -> std::path::PathBuf {
    profile::config_dir().join("ondemand")
}

fn ondemand_label(name: &str) -> String {
    format!("{}.ondemand.{name}", synology_drive_rs::service::BUNDLE_ID)
}

fn ondemand_cmd(cli: &Cli, cmd: &OndemandCmd) -> Result<i32> {
    use synology_drive_rs::{fileprovider, service};
    let load = |name: &str| -> Result<OndemandConfig> {
        let p = ondemand_dir().join(format!("{name}.json"));
        serde_json::from_str(&std::fs::read_to_string(&p).with_context(|| format!("no on-demand folder {name:?}"))?)
            .with_context(|| format!("bad {}", p.display()))
    };
    let host = |args: &[&str], stdin: Option<&str>| -> Result<String> {
        let mut c = std::process::Command::new(service::fp_host_path());
        c.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if stdin.is_some() {
            c.stdin(std::process::Stdio::piped());
        }
        let mut child = c
            .spawn()
            .context("SDrive.app has no File Provider helper: run `sdrive app install`")?;
        if let (Some(input), Some(mut si)) = (stdin, child.stdin.take()) {
            writeln!(si, "{input}")?;
        }
        let o = child.wait_with_output()?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        if !o.status.success() {
            bail!("{}", text.trim());
        }
        Ok(text)
    };
    match cmd {
        OndemandCmd::Enable { name, remote } => {
            if !cfg!(target_os = "macos") || !service::has_file_provider() {
                bail!("on-demand files need macOS 15+ and an sdrive built with swiftc (Xcode or Command Line Tools)");
            }
            profile::check_name(name)?;
            let remote = drive_path(remote);
            let mut s = connect_as(cli, AuthSource::Own)?;
            if s.client.stat(&remote)?.str_or("file_type", "") != "dir" {
                bail!("{} is not a folder on the NAS", shown(&remote));
            }
            drop(s);
            // Fresh token and a free loopback port.
            let port = std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
            let mut raw = [0u8; 24];
            getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
            let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            let cfg = OndemandConfig {
                name: name.clone(),
                remote: remote.clone(),
                nas: if cli.nas == profile::DEFAULT {
                    String::new()
                } else {
                    cli.nas.clone()
                },
                port,
                token: token.clone(),
                write_roots: cli.write_roots.iter().map(|r| drive_path(r)).collect(),
            };
            std::fs::create_dir_all(ondemand_dir())?;
            let path = ondemand_dir().join(format!("{name}.json"));
            std::fs::write(&path, serde_json::to_string_pretty(&cfg)?)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            let exe = service::make_app_bundle(&std::env::current_exe()?.canonicalize()?)?;
            let mut args = Vec::new();
            if !cfg.nas.is_empty() {
                args.extend(["--nas".to_owned(), cfg.nas.clone()]);
            }
            args.extend(["ondemand".to_owned(), "serve".to_owned(), name.clone()]);
            service::install_agent(
                &ondemand_label(name),
                &exe,
                &args,
                &format!("sdrive ondemand disable {name}"),
            )?;
            // Wait for the server before telling macOS about the folder.
            for _ in 0..50 {
                if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            host(&["add", name, name, &port.to_string(), "-"], Some(&token))?;
            let home = home_dir().display().to_string();
            eprintln!(
                "{} is now in Finder: {home}/Library/CloudStorage/SDrive-{name} (Locations in the sidebar).\n\
Files download when opened; right-click > Remove Download frees the space.\n\
Writable inside: {}; read-only elsewhere.\n\
If Finder says sync is not enabled: System Settings > General > Login Items & Extensions >\n\
File Providers (the (i) button), switch on \"SDrive\".",
                shown(&remote),
                cfg.write_roots.iter().map(|r| shown(r)).collect::<Vec<_>>().join(", ")
            );
            Ok(EXIT_OK)
        }
        OndemandCmd::Disable { name } => {
            let _ = host(&["remove", name], None);
            service::remove_agent(&ondemand_label(name))?;
            let p = ondemand_dir().join(format!("{name}.json"));
            if p.exists() {
                std::fs::remove_file(p)?;
            }
            let _ = std::fs::remove_file(ondemand_dir().join(format!("{name}.state")));
            eprintln!("removed the on-demand folder {name} from Finder (nothing changed on the NAS)");
            Ok(EXIT_OK)
        }
        OndemandCmd::List => {
            let mut names: Vec<String> = std::fs::read_dir(ondemand_dir())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(str::to_owned))
                .collect();
            names.sort();
            for n in names {
                if let Ok(c) = load(&n) {
                    let st = service::state(&ondemand_label(&n));
                    println!(
                        "{n:<14} {}{}  [{}]",
                        shown(&c.remote),
                        if c.nas.is_empty() {
                            String::new()
                        } else {
                            format!("  (NAS {})", c.nas)
                        },
                        if st.running { "serving" } else { "not running" }
                    );
                }
            }
            Ok(EXIT_OK)
        }
        OndemandCmd::Serve { name } => {
            let cfg = load(name)?;
            let client = connect_nas(cli, AuthSource::Own, &cfg.nas)?.client;
            let share = fileprovider::Share::new(client, &cfg.remote, name, cfg.write_roots.clone())
                .with_state(ondemand_dir().join(format!("{name}.state")));
            // NAS changes -> ask macOS to re-read the changes (signal the working set).
            let notify = (|| -> Result<()> {
                let mut c = connect_nas(cli, AuthSource::Own, &cfg.nas)?.client;
                c.own_session = true;
                let view = c.view_id_of(&cfg.remote)?;
                let (tx, rx) = std::sync::mpsc::channel();
                let _poll = synology_drive_rs::watch::spawn_remote(c, cfg.remote.clone(), view, tx);
                let id = name.clone();
                // A second connection checks the journal head every minute: changes made with
                // this same login (other sdrive tasks) do not wake the long poll.
                let mut head_client = connect_nas(cli, AuthSource::Own, &cfg.nas)?.client;
                let remote = cfg.remote.clone();
                std::thread::spawn(move || {
                    let _keep = _poll;
                    let mut last = head_client.journal_head(&remote).unwrap_or(0);
                    loop {
                        let woke = rx.recv_timeout(Duration::from_secs(60)).is_ok();
                        while rx.try_recv().is_ok() {}
                        let head = head_client
                            .journal_head(&remote)
                            .or_else(|_| head_client.reconnect().and_then(|_| head_client.journal_head(&remote)))
                            .unwrap_or(last);
                        if woke || head != last {
                            last = head;
                            let _ = std::process::Command::new(service::fp_host_path())
                                .args(["signal", &id])
                                .output();
                        }
                    }
                });
                Ok(())
            })();
            if let Err(e) = notify {
                eprintln!(
                    "[{}] no change notifications ({e:#}); Finder refreshes when it asks",
                    ts()
                );
            }
            eprintln!(
                "[{}] serving {} for Finder on 127.0.0.1:{}",
                ts(),
                shown(&cfg.remote),
                cfg.port
            );
            fileprovider::serve(share, cfg.port, cfg.token)?;
            Ok(EXIT_OK)
        }
    }
}

fn restore_cmd(
    cli: &Cli,
    local: &std::path::Path,
    path: Option<&str>,
    to: Option<&std::path::Path>,
    overwrite: bool,
) -> Result<i32> {
    use synology_drive_rs::service;
    let local = absolute(local)?;
    let spec = service::registry()?
        .remove(&service::label_for(&local))
        .with_context(|| format!("no task for {} (see `sdrive service list`)", local.display()))?;
    let sub = path.map(|p| p.trim_matches('/')).filter(|p| !p.is_empty());
    if let Some(p) = sub
        && p.split('/').any(|c| c == ".." || c == "." || c.is_empty())
    {
        bail!("bad path {p:?}");
    }
    let remote = match sub {
        Some(p) => format!("{}/{p}", spec.remote.trim_end_matches('/')),
        None => spec.remote.clone(),
    };
    let mut s = connect_nas(cli, AuthSource::Own, &spec.nas)?;
    let quiet = cli.json;
    let mut say = |l: &str| {
        if !quiet {
            eprintln!("{l}");
        }
    };
    let is_dir = s.client.stat(&remote)?.str_or("file_type", "") == "dir";
    let (dest, out) = if is_dir {
        let dest = match (to, sub) {
            (Some(t), _) => absolute(t)?,
            (None, Some(p)) => local.join(p),
            (None, None) => local.clone(),
        };
        let out = mirror::restore(&mut s.client, &remote, &dest, overwrite, &mut say)?;
        (dest, out)
    } else {
        // One file: list its folder and restore just that entry.
        let (parent, name) = remote.rsplit_once('/').unwrap_or(("/mydrive", &remote));
        let dest = match (to, sub) {
            (Some(t), _) => absolute(t)?,
            (None, Some(p)) => local.join(p.rsplit_once('/').map(|x| x.0).unwrap_or("")),
            (None, None) => local.clone(),
        };
        let all = mirror::walk(&mut s.client, parent, 1_000_000, &mut Vec::new())?;
        let e = all
            .into_iter()
            .find(|e| e.rel == name)
            .context("file not found on the NAS")?;
        let out = mirror::restore_entries(&mut s.client, std::slice::from_ref(&e), &dest, overwrite, &mut say)?;
        (dest, out)
    };
    if cli.json {
        print_json(&json!(out))?;
    } else {
        eprintln!(
            "restored {} file(s) ({}) into {}; {} already there (kept), {} failed",
            out.restored.len(),
            fmt::size(out.bytes),
            dest.display(),
            out.skipped.len(),
            out.failed.len()
        );
    }
    Ok(if out.failed.is_empty() { EXIT_OK } else { EXIT_ERROR })
}

fn recent_cmd(cli: &Cli, local: Option<&std::path::Path>, n: usize) -> Result<i32> {
    use synology_drive_rs::{recent, service};
    let locals: Vec<std::path::PathBuf> = match local {
        Some(l) => vec![absolute(l)?],
        None => service::registry()?.into_values().map(|s| s.local).collect(),
    };
    let changes = recent::read_all(locals.iter().map(|p| p.as_path()), n);
    if cli.json {
        return print_json(&json!(changes)).map(|_| EXIT_OK);
    }
    if changes.is_empty() {
        eprintln!("no changes recorded yet");
    }
    for c in &changes {
        let task = c
            .local
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut line = format!(
            "{}  {} {:<42} {}/{}",
            fmt::utc(c.ts),
            c.kind.arrow(),
            c.kind.label(),
            task,
            c.path
        );
        if let Some(f) = &c.from {
            line.push_str(&format!("  (was {f})"));
        }
        if !c.detail.is_empty() {
            line.push_str(&format!("  ({})", c.detail));
        }
        println!("{line}");
    }
    Ok(EXIT_OK)
}

fn app_cmd(cmd: &AppCmd) -> Result<i32> {
    use synology_drive_rs::service;
    match cmd {
        AppCmd::Install {
            open_at_login,
            no_open_at_login,
        } => {
            if !cfg!(target_os = "macos") {
                bail!("the app bundle is macOS only; run sdrive-ui directly (Windows: install.ps1 sets it up)");
            }
            let me = std::env::current_exe()?;
            let exe = service::make_app_bundle(&me)?;
            let app = service::app_path();
            let has_ui = exe.with_file_name("sdrive-ui").exists();
            if *open_at_login || (!*no_open_at_login && service::login_item_path().exists()) {
                // Also refreshes an existing login item (its arguments may have changed).
                service::set_open_at_login(true)?;
            } else if *no_open_at_login {
                service::set_open_at_login(false)?;
            }
            eprintln!(
                "installed {}{}{}",
                app.display(),
                if has_ui {
                    "  (menu-bar app + background agent)"
                } else {
                    "  (background agent only: build with --features ui for the menu-bar app)"
                },
                if service::login_item_path().exists() {
                    "; opens at login"
                } else {
                    ""
                }
            );
            if has_ui {
                eprintln!("open it: open -a {}", app.display());
            }
            Ok(EXIT_OK)
        }
    }
}

/// A failed pass: the latest error, and since when the task has been failing (kept until a pass
/// succeeds), so the app can tell a short network drop from a lasting problem.
fn record_error(d: &StateDb, e: &str) -> Result<()> {
    d.set_meta("last_error", &format!("{} {e}", ts()))?;
    if d.meta("error_since")?.unwrap_or_default().is_empty() {
        d.set_meta(
            "error_since",
            &mirror::unix_secs(std::time::SystemTime::now()).to_string(),
        )?;
    }
    Ok(())
}

fn ts() -> String {
    format!("{} UTC", fmt::utc(mirror::unix_secs(std::time::SystemTime::now())))
}

impl SyncCtx {
    fn prepare(cli: &Cli, local: &std::path::Path, remote: &str, o: &SyncOpts) -> Result<Self> {
        let remote = drive_path(remote);
        let dest = absolute(local)?;
        let mut client = connect_for_writes(cli)?;
        client.check_write_path(&remote)?;
        let mut policy = dest_policy(o.allow_any_dest);
        policy.allow_nonempty = o.init_existing;
        let kind = mirror::check_destination(&dest, &remote, &policy)?;
        match client.stat(&remote) {
            Ok(n) if client::Node::from(&n).is_dir() => {}
            Ok(_) => bail!("{remote} is a file, not a folder"),
            Err(e) if mirror::is_gone(&e) => {
                if o.dry_run {
                    eprintln!("(would create {} on the NAS)", shown(&remote));
                } else {
                    client.mkdir(&remote)?;
                    eprintln!("created {} on the NAS", shown(&remote));
                }
            }
            Err(e) => return Err(e),
        }
        if !o.dry_run {
            std::fs::create_dir_all(&dest)?;
        }
        Ok(Self {
            client,
            dest,
            remote,
            kind,
            host: host_tag(),
        })
    }

    /// One sync pass. Cheap when nothing changed: journal head + local scan, compared with the
    /// signature stored after the last complete pass.
    fn pass(&mut self, cli: &Cli, o: &SyncOpts) -> Result<PassResult> {
        use synology_drive_rs::sync;
        let (dest, remote) = (self.dest.clone(), self.remote.clone());
        // One pass at a time per folder (the agent and a manual `sdrive sync` must not overlap).
        let _lock = if dest.join(mirror::STATE_DIR).exists() {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(dest.join(mirror::STATE_DIR).join("lock"))?;
            match f.try_lock() {
                Ok(()) => Some(f),
                Err(std::fs::TryLockError::WouldBlock) => {
                    eprintln!(
                        "another sdrive is syncing {} right now; skipping this pass",
                        dest.display()
                    );
                    return Ok(PassResult {
                        noop: true,
                        deferred: false,
                        failed: 0,
                    });
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        } else {
            None
        };
        let head = self.client.journal_head(&remote)?;
        let now = mirror::unix_secs(std::time::SystemTime::now());
        let mut skipped = Vec::new();
        let mut unstable = std::collections::BTreeSet::new();
        let mut local_tree = if dest.exists() {
            sync::scan_local(&dest, o.settle, now, &mut skipped, &mut unstable)?
        } else {
            Vec::new()
        };
        let signature = format!(
            "{head}|{}|{}",
            o.filter.summary(),
            local_tree
                .iter()
                .map(|e| format!("{}:{}:{}:{}", e.rel, e.size, e.mtime, e.inode))
                .collect::<Vec<_>>()
                .join("|")
        );
        let has_state = self.kind == DestKind::Ours || dest.join(mirror::STATE_DIR).exists();
        let db = if has_state { Some(StateDb::open(&dest)?) } else { None };
        if !o.dry_run
            && let Some(d) = &db
            && d.meta("last_signature")?.as_deref() == Some(signature.as_str())
        {
            d.set_meta("last_check", &now.to_string())?;
            d.set_meta("last_error", "")?;
            d.set_meta("error_since", "")?;
            return Ok(PassResult {
                noop: true,
                deferred: false,
                failed: 0,
            });
        }
        for sk in &skipped {
            eprintln!("warning: skipping {sk}");
        }
        let mut left_alone = Vec::new();
        let mut remote_tree: Vec<_> = mirror::walk(&mut self.client, &remote, 100_000, &mut left_alone)?
            .into_iter()
            .filter(|e| !e.rel.split('/').any(sync::ignored))
            .filter(|e| !o.filter.skips(&e.rel, e.is_dir, e.size))
            .collect();
        let mut base = match &db {
            Some(d) => d.all()?,
            None => Default::default(),
        };
        // Selective sync: excluded items drop out of all three views, so nothing happens to them.
        base.retain(|rel, r| !o.filter.skips(rel, r.is_dir, r.size));
        local_tree.retain(|e| !o.filter.skips(&e.rel, e.is_dir, e.size));
        for sk in left_alone.iter().filter(|_| cfg!(windows)) {
            eprintln!("warning: not synced, Windows cannot store this name: {sk}");
        }
        if sync::case_insensitive(&dest) {
            for t in sync::drop_case_twins(&mut remote_tree, &mut local_tree, &base) {
                eprintln!("warning: not synced, another item has this name in upper/lower case: {t}");
            }
        }
        {
            let kept: std::collections::HashSet<&str> = local_tree.iter().map(|e| e.rel.as_str()).collect();
            unstable.retain(|rel| kept.contains(rel.as_str()));
        }
        let synced_files = base.values().filter(|r| !r.is_dir).count();
        if synced_files > 0 && local_tree.is_empty() {
            bail!(
                "{} is empty but {synced_files} file(s) were synced before; refusing to delete them on the NAS \
                 (folder unmounted or wiped?). Restore it, or delete .sdrive to start over.",
                dest.display()
            );
        }
        // A recent mtime only means "being written" if the file differs from what we last synced.
        unstable.retain(|rel| {
            let le = local_tree.iter().find(|e| &e.rel == rel);
            !matches!((le, base.get(rel)), (Some(le), Some(b)) if le.size == b.local_size && le.mtime == b.local_mtime)
        });
        let oracle = sync::content_oracle(&dest);
        let mut plan = sync::plan_sync(&remote_tree, &local_tree, &base, o.conflict, &unstable, &oracle);
        plan.actions.retain(|a| o.filter.allows(a));
        let deletes = plan.deletes();
        let real =
            |a: &&sync::SyncAction| !matches!(a, sync::SyncAction::Adopt { .. } | sync::SyncAction::Forget { .. });
        if !cli.json {
            if o.dry_run {
                for a in plan.actions.iter().filter(real) {
                    println!("{}", sync::describe(a));
                }
            }
            for d in &plan.deferred {
                println!("wait    {d}  (still being written)");
            }
        }
        if deletes > o.max_deletes {
            // The app's "Allow Deleting N Items" writes `.sdrive/approve-deletes` = N: one pass with
            // up to N deletions goes through, then the usual limit applies again.
            let approval = dest.join(".sdrive").join(synology_drive_rs::sync::APPROVE_DELETES_FILE);
            let approved: usize = std::fs::read_to_string(&approval)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            if o.dry_run || approved < deletes {
                bail!(
                    "this run would delete {deletes} item(s) (> --max-deletes {}); review with --dry-run and raise the limit if intended",
                    o.max_deletes
                );
            }
            let _ = std::fs::remove_file(&approval);
            eprintln!("deleting {deletes} item(s): approved in the app");
        }
        if o.dry_run {
            let (n, bytes) = plan.transfers();
            if cli.json {
                print_json(&json!({ "remote": remote, "local": dest, "head": head, "plan": plan }))?;
            } else {
                eprintln!(
                    "dry run: {} action(s), {n} transfer(s) ({} to download), {deletes} deletion(s); nothing changed",
                    plan.actions.iter().filter(real).count(),
                    fmt::size(bytes)
                );
            }
            return Ok(PassResult {
                noop: true,
                deferred: false,
                failed: 0,
            });
        }
        let db = match db {
            Some(d) => d,
            None => {
                let d = StateDb::open(&dest)?;
                d.set_meta("remote_root", &remote)?;
                d
            }
        };
        db.set_meta("mode", "sync")?;
        let mut syncer = sync::Syncer {
            m: Mirror {
                dest: dest.clone(),
                db,
                client: &mut self.client,
                run_id: run_id(),
                verbose: !cli.json,
            },
            remote_root: remote.clone(),
            host: self.host.clone(),
        };
        let mut out = sync::SyncOutcome::default();
        syncer.apply(&plan, &mut out)?;
        let db = &syncer.m.db;
        db.set_cursor(head)?;
        let summary = format!(
            "{} down, {} up, {} renamed, {} folders created, {} trashed locally, {} removed on NAS, {} conflict(s), {} failed",
            out.downloaded,
            out.uploaded,
            out.renamed_local + out.renamed_remote,
            out.created_local + out.created_remote,
            out.trashed_local,
            out.removed_remote,
            out.conflicts.len(),
            out.failed.len()
        );
        db.set_meta("last_sync", &now.to_string())?;
        db.set_meta("last_check", &now.to_string())?;
        db.set_meta("last_result", &summary)?;
        db.set_meta("last_error", "")?;
        db.set_meta("error_since", "")?;
        // Only a clean, settled pass may be skipped next time; our own writes changed the journal
        // and the folder, so the next pass re-checks once.
        let noop = plan.is_noop();
        let settled = noop && plan.deferred.is_empty() && out.failed.is_empty();
        db.set_meta("last_signature", if settled { signature.as_str() } else { "" })?;
        if cli.json {
            print_json(&json!({ "remote": remote, "local": dest, "result": out }))?;
        } else if !noop || !o.watch {
            eprintln!(
                "{}sync: {summary}",
                if o.watch { format!("[{}] ", ts()) } else { String::new() }
            );
        }
        Ok(PassResult {
            noop,
            deferred: !plan.deferred.is_empty(),
            failed: out.failed.len(),
        })
    }
}

fn two_way(cli: &Cli, local: &std::path::Path, remote: &str, o: &SyncOpts) -> Result<i32> {
    if !o.watch {
        let mut ctx = SyncCtx::prepare(cli, local, remote, o)?;
        let r = ctx.pass(cli, o)?;
        return Ok(if r.failed == 0 { EXIT_OK } else { EXIT_ERROR });
    }
    if o.schedule != synology_drive_rs::sync::Schedule::Continuous {
        return scheduled(cli, local, remote, o);
    }
    // Supervised loop for --watch and the background service: never exits on an error; it logs,
    // reconnects and backs off (up to 1 minute), so a sleeping NAS or a network change heals fast.
    use synology_drive_rs::watch;
    let poll = Duration::from_secs(o.interval.max(3));
    let mut ctx: Option<SyncCtx> = None;
    let mut backoff = poll;
    let mut busy = 0u32;
    // Change notifications: FSEvents for the folder, long poll for the server. They only wake the
    // loop; a cheap re-check still runs every 60 s (or --interval without notifications): changes
    // made with this same session (e.g. `sdrive put`) do not wake the long poll.
    let (tx, rx) = std::sync::mpsc::channel();
    let keep_tx = tx.clone(); // the channel stays open even if both watchers stop
    let dest = absolute(local)?;
    std::fs::create_dir_all(&dest).ok();
    let local_watch = watch::watch_local(&dest, tx.clone())
        .map_err(|e| eprintln!("[{}] no file-system events ({e:#}); polling", ts()))
        .ok();
    let remote_watch = (|| -> Result<_> {
        let mut c = connect_for_writes(cli)?;
        let view = c.view_id_of(&drive_path(remote))?;
        Ok(watch::spawn_remote(c, drive_path(remote), view, tx.clone()))
    })()
    .map_err(|e| eprintln!("[{}] no server long poll ({e:#}); polling", ts()))
    .ok();
    let evented = local_watch.is_some() && remote_watch.is_some();
    let interval = if evented {
        poll.max(Duration::from_secs(60))
    } else {
        poll
    };
    // History for the app and `sdrive recent`, recovered once from this agent's older log.
    if o.watch
        && dest.join(mirror::STATE_DIR).exists()
        && let Ok(d) = StateDb::open(&dest)
        && let Ok(log) = std::fs::read_to_string(synology_drive_rs::service::log_path(
            &synology_drive_rs::service::label_for(&dest),
        ))
    {
        let _ = d.seed_recent(&synology_drive_rs::recent::from_log(&log));
    }
    eprintln!(
        "[{}] watching {} <-> {} ({}){}",
        ts(),
        dest.display(),
        shown(&drive_path(remote)),
        if evented {
            format!(
                "change notifications: FSEvents + server long poll; full re-check every {}s",
                interval.as_secs()
            )
        } else {
            format!("polling every {}s", interval.as_secs())
        },
        if o.filter.is_empty() {
            String::new()
        } else {
            format!("\n  options: {}", o.filter.summary())
        }
    );
    loop {
        let res = (|| -> Result<PassResult> {
            if ctx.is_none() {
                ctx = Some(SyncCtx::prepare(cli, local, remote, o)?);
            }
            ctx.as_mut()
                .map_or_else(|| bail!("no sync context"), |c| c.pass(cli, o))
        })();
        let wait = match res {
            Ok(r) => {
                backoff = interval;
                busy = if r.noop && !r.deferred { 0 } else { busy + 1 };
                // After work, look again soon (to confirm a clean state), but never spin.
                if busy > 0 && busy < 5 {
                    Duration::from_secs(2)
                } else {
                    interval
                }
            }
            Err(e) => {
                eprintln!("[{}] error: {e:#}; retrying in {}s", ts(), backoff.as_secs());
                if absolute(local)?.join(mirror::STATE_DIR).exists()
                    && let Ok(d) = StateDb::open(&absolute(local)?)
                {
                    let _ = record_error(&d, &format!("{e:#}"));
                }
                ctx = None;
                let w = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                w
            }
        };
        let woke = watch::wait(&rx, wait, Duration::from_millis(1500));
        if !woke.is_empty() && cli.trace {
            eprintln!("[{}] woke up: {woke:?}", ts());
        }
        let _ = &keep_tx;
    }
}

/// `--watch` with an hourly/daily schedule (backups): one pass at each scheduled time, a missed
/// run (Mac asleep or off) as soon as possible, and at once on `service sync` ("Back Up Now").
/// Local file events are ignored; nothing is polled between runs.
fn scheduled(cli: &Cli, local: &std::path::Path, remote: &str, o: &SyncOpts) -> Result<i32> {
    use synology_drive_rs::sync::local_utc_offset;
    use synology_drive_rs::watch::{self, Wake};
    let dest = absolute(local)?;
    std::fs::create_dir_all(&dest).ok();
    let (tx, rx) = std::sync::mpsc::channel();
    let _keep_tx = tx.clone();
    let _local_watch = watch::watch_local(&dest, tx).ok();
    let now = || mirror::unix_secs(std::time::SystemTime::now());
    // Read-only peek: opening the state DB creates it, which must wait for the first pass.
    let meta = |k: &str| -> Option<u64> {
        if !dest.join(mirror::STATE_DIR).join("state.sqlite").exists() {
            return None;
        }
        StateDb::open(&dest).ok()?.meta(k).ok()??.parse().ok()
    };
    let set_meta = |k: &str, v: String| {
        if dest.join(mirror::STATE_DIR).exists()
            && let Ok(d) = StateDb::open(&dest)
        {
            let _ = d.set_meta(k, &v);
        }
    };
    // Due now if the last successful run is older than the slot that followed it.
    let mut next = match meta("last_check") {
        Some(last) => o.schedule.next_after(last, local_utc_offset()).unwrap_or(0),
        None => 0,
    };
    eprintln!(
        "[{}] {} {} -> {} on schedule {}",
        ts(),
        if o.filter.direction == synology_drive_rs::sync::Direction::UploadOnly {
            "backing up"
        } else {
            "syncing"
        },
        dest.display(),
        shown(&drive_path(remote)),
        o.schedule.arg()
    );
    let mut ctx: Option<SyncCtx> = None;
    let mut backoff = Duration::from_secs(60);
    loop {
        if now() >= next {
            let res = (|| -> Result<PassResult> {
                if ctx.is_none() {
                    ctx = Some(SyncCtx::prepare(cli, local, remote, o)?);
                }
                ctx.as_mut()
                    .map_or_else(|| bail!("no sync context"), |c| c.pass(cli, o))
            })();
            match res {
                Ok(r) if r.deferred => next = now() + 30, // files still being written: soon again
                Ok(_) => {
                    backoff = Duration::from_secs(60);
                    next = o.schedule.next_after(now(), local_utc_offset()).unwrap_or(now() + 3600);
                }
                Err(e) => {
                    eprintln!("[{}] error: {e:#}; retrying in {}s", ts(), backoff.as_secs());
                    if dest.join(mirror::STATE_DIR).exists()
                        && let Ok(d) = StateDb::open(&dest)
                    {
                        let _ = record_error(&d, &format!("{e:#}"));
                    }
                    ctx = None;
                    next = now() + backoff.as_secs();
                    backoff = (backoff * 2).min(Duration::from_secs(900));
                }
            }
            set_meta("next_run", next.to_string());
        }
        // Sleep in short steps so a run missed during sleep happens right after wake-up.
        let wait = Duration::from_secs(next.saturating_sub(now()).clamp(1, 60));
        if watch::wait(&rx, wait, Duration::from_millis(300)).contains(&Wake::Remote) {
            next = now(); // "Back Up Now"
        }
    }
}

// ---------------------------------------------------------------------------------------------
// service (background sync)
// ---------------------------------------------------------------------------------------------

fn service_cmd(cli: &Cli, cmd: &ServiceCmd) -> Result<i32> {
    use synology_drive_rs::service;
    match cmd {
        ServiceCmd::Install {
            local,
            remote,
            interval,
            conflict,
            max_deletes,
            binary,
            allow_any_dest,
            init_existing,
            filter,
        } => {
            let local = absolute(local)?;
            let remote = drive_path(remote);
            let binary = match binary {
                Some(b) => absolute(b)?,
                None => synology_drive_rs::platform::native(&std::env::current_exe()?.canonicalize()?),
            };
            if binary.components().any(|c| c.as_os_str() == "target") {
                bail!(
                    "{} is a cargo build output that changes on every build; install a stable copy first \
                     (`cargo install --path .`, then run that sdrive) or pass --binary",
                    binary.display()
                );
            }
            // Validate everything the agent will need (login, write root, folders) with a dry run.
            let opts = SyncOpts {
                dry_run: true,
                conflict: if filter.backup {
                    synology_drive_rs::sync::ConflictPolicy::Local
                } else {
                    *conflict
                },
                max_deletes: *max_deletes,
                watch: false,
                interval: *interval,
                settle: 3,
                allow_any_dest: *allow_any_dest,
                init_existing: *init_existing,
                filter: filter.filter(),
                schedule: filter.schedule.unwrap_or_default(),
            };
            SyncCtx::prepare(cli, &local, &remote, &opts).context("the pair is not ready for a background sync")?;
            // On macOS the agent runs from an app wrapper so it can get the Local Network permission.
            let binary = if cfg!(target_os = "macos") {
                service::make_app_bundle(&binary)?
            } else {
                binary
            };
            let spec = service::ServiceSpec {
                label: service::label_for(&local),
                local: local.clone(),
                remote: remote.clone(),
                interval: (*interval).max(5),
                conflict: clap::ValueEnum::to_possible_value(conflict)
                    .map(|v| v.get_name().to_owned())
                    .unwrap_or_default(),
                max_deletes: *max_deletes,
                write_roots: cli.write_roots.iter().map(|r| drive_path(r)).collect(),
                binary,
                allow_any_dest: *allow_any_dest,
                init_existing: *init_existing,
                paused: false,
                exclude: opts.filter.exclude.clone(),
                max_size: opts.filter.max_size,
                direction: clap::ValueEnum::to_possible_value(&opts.filter.direction)
                    .map(|v| v.get_name().to_owned())
                    .unwrap_or_default(),
                keep_on_nas: opts.filter.keep_remote,
                nas: if cli.nas == profile::DEFAULT {
                    String::new()
                } else {
                    cli.nas.clone()
                },
                kind: if filter.backup { "backup".into() } else { String::new() },
                schedule: match opts.schedule {
                    synology_drive_rs::sync::Schedule::Continuous => String::new(),
                    s => s.arg(),
                },
            };
            let path = service::install(&spec)?;
            if cfg!(target_os = "macos") {
                eprintln!(
                    "macOS will ask whether \"sdrive\" may use the local network: allow it. If no prompt appears, add\n  \
                     ~/Applications/SDrive.app with \"+\" in System Settings > Privacy & Security > Local Network."
                );
            }
            eprintln!(
                "installed {} -> {}\n  agent: {}\n  log:   {}\n  check: sdrive service list   stop: sdrive service uninstall {}",
                local.display(),
                shown(&remote),
                path.display(),
                service::log_path(&spec.label).display(),
                local.display()
            );
            Ok(EXIT_OK)
        }
        ServiceCmd::List => {
            let reg = service::registry()?;
            let mut rows = Vec::new();
            for spec in reg.values() {
                let st = service::state(&spec.label);
                let meta = |k: &str| -> Option<String> {
                    if !spec.local.join(mirror::STATE_DIR).exists() {
                        return None;
                    }
                    StateDb::open(&spec.local)
                        .ok()?
                        .meta(k)
                        .ok()
                        .flatten()
                        .filter(|v| !v.is_empty())
                };
                let when = |k: &str| meta(k).and_then(|v| v.parse::<u64>().ok()).map(fmt::utc);
                rows.push(json!({
                    "label": spec.label, "local": spec.local, "remote": shown(&spec.remote),
                    "running": st.running, "loaded": st.loaded, "pid": st.pid, "last_exit": st.last_exit, "paused": spec.paused,
                    "last_check": when("last_check"), "last_sync": when("last_sync"),
                    "last_result": meta("last_result"), "last_error": meta("last_error"),
                }));
            }
            if cli.json {
                print_json(&serde_json::Value::Array(rows))?;
                return Ok(EXIT_OK);
            }
            if rows.is_empty() {
                println!("no background syncs installed");
            }
            let mut bad = false;
            for r in &rows {
                let running = r["running"].as_bool().unwrap_or(false);
                let paused = r["paused"].as_bool().unwrap_or(false);
                bad |= (!running && !paused) || r["last_error"].is_string();
                println!(
                    "{} <-> {}",
                    r["local"].as_str().unwrap_or(""),
                    r["remote"].as_str().unwrap_or("")
                );
                println!(
                    "  agent       {}{}",
                    if paused {
                        "paused"
                    } else if running {
                        "running"
                    } else if r["loaded"].as_bool().unwrap_or(false) {
                        "loaded, NOT running"
                    } else {
                        "NOT loaded"
                    },
                    r["pid"].as_u64().map(|p| format!(" (pid {p})")).unwrap_or_default()
                );
                println!("  last check  {} UTC", r["last_check"].as_str().unwrap_or("-"));
                println!(
                    "  last sync   {} UTC: {}",
                    r["last_sync"].as_str().unwrap_or("-"),
                    r["last_result"].as_str().unwrap_or("-")
                );
                if let Some(e) = r["last_error"].as_str() {
                    println!("  last error  {e}");
                }
            }
            Ok(if bad { EXIT_PENDING } else { EXIT_OK })
        }
        ServiceCmd::Pause { local } | ServiceCmd::Resume { local } | ServiceCmd::Restart { local } => {
            let local = absolute(local)?;
            let label = service::label_for(&local);
            if !service::registry()?.contains_key(&label) {
                bail!("no background sync installed for {} ({label})", local.display());
            }
            let what = match cmd {
                ServiceCmd::Pause { .. } => {
                    service::pause(&label)?;
                    "paused"
                }
                ServiceCmd::Resume { .. } => {
                    service::resume(&label)?;
                    "resumed"
                }
                _ => {
                    service::restart(&label)?;
                    "restarted (syncing now)"
                }
            };
            eprintln!("{what}: {}", local.display());
            Ok(EXIT_OK)
        }
        ServiceCmd::Sync { local } => {
            let local = absolute(local)?;
            let label = service::label_for(&local);
            if !service::registry()?.contains_key(&label) {
                bail!("no background sync installed for {}", local.display());
            }
            if service::state(&label).running {
                // The agent's folder watcher turns this file's change into a full pass.
                std::fs::write(local.join(".sdrive").join(synology_drive_rs::watch::WAKE_FILE), ts())?;
                eprintln!("syncing now: {}", local.display());
            } else {
                service::restart(&label)?;
                eprintln!("restarted (syncing now): {}", local.display());
            }
            Ok(EXIT_OK)
        }
        ServiceCmd::Logs { local, lines } => {
            let label = service::label_for(&absolute(local)?);
            println!("{}", service::tail_log(&label, *lines)?);
            Ok(EXIT_OK)
        }
        ServiceCmd::Uninstall { local } => {
            let local = absolute(local)?;
            let label = service::label_for(&local);
            if !service::registry()?.contains_key(&label) {
                bail!("no background sync installed for {}", local.display());
            }
            service::uninstall(&label)?;
            eprintln!(
                "stopped and removed the background sync for {} (files untouched)",
                local.display()
            );
            Ok(EXIT_OK)
        }
    }
}

/// `home/a.txt` or `id:123` -> what the client takes.
fn any_path(p: &str) -> String {
    if p.starts_with("id:") {
        p.to_owned()
    } else {
        drive_path(p)
    }
}

type ProtectOpts<'a> = (bool, bool, Option<&'a str>, bool);

fn link_cmd(
    cli: &Cli,
    path: &str,
    access: Option<&str>,
    role: &str,
    protect: Option<ProtectOpts<'_>>,
    unprotect: bool,
) -> Result<i32> {
    use synology_drive_rs::sharing::{Audience, ROLES};
    if !ROLES.contains(&role) {
        bail!("--role must be viewer, commenter or editor");
    }
    let mut c = connect_for_writes(cli)?;
    let mut info = c.file_info(&any_path(path))?;
    if let Some(a) = access {
        info = c.set_audience(&info, Audience::parse(a)?, role)?;
    }
    if unprotect {
        c.delete_protected_link(&info)?;
    }
    if let Some((pw_stdin, no_pw, expires, no_expiry)) = protect {
        let password = if pw_stdin {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            Some(line.trim_end_matches(['\n', '\r']).to_owned())
        } else if no_pw {
            Some(String::new())
        } else {
            None
        };
        let due = match (expires, no_expiry) {
            (Some(d), _) => Some(synology_drive_rs::sharing::end_of_day(d)?),
            (None, true) => Some(0),
            _ => None,
        };
        c.set_protected_link(&info, role, password.as_deref(), due)?;
        info = c.file_info(&format!("id:{}", info.file_id))?;
    }
    let base = c.link_base().unwrap_or_default();
    let url = if base.is_empty() || info.permanent_link.is_empty() {
        String::new()
    } else {
        format!("{base}/d/f/{}", info.permanent_link)
    };
    let protected = if info.adv_shared || protect.is_some() {
        c.protected_link(&info)?.map(|mut l| {
            if l.url.is_empty() && !base.is_empty() && !l.sharing_link.is_empty() {
                l.url = format!("{base}/d/s/{}", l.sharing_link);
            }
            l
        })
    } else {
        None
    };
    let writable = client::write_path_allowed(
        &cli.write_roots.iter().map(|r| drive_path(r)).collect::<Vec<_>>(),
        &info.path,
    )
    .is_ok();
    let (aud, aud_role) = info.audience();
    let people: Vec<_> = info
        .shared_with
        .iter()
        .filter(|p| p.kind == "user" || p.kind == "group")
        .collect();
    if cli.json {
        print_json(&serde_json::json!({
            "file_id": info.file_id, "name": info.name, "path": info.path, "dir": info.dir,
            "url": url, "access": aud.as_str(), "role": aud_role, "can_share": info.can_share,
            "writable": writable, "protected": protected, "people": people, "owner": info.owner,
        }))?;
    } else {
        println!("{}", if url.is_empty() { "(no link address)" } else { &url });
        let who = match aud {
            Audience::Private => "only people it is shared with".to_owned(),
            Audience::Internal => format!("anyone signed in to this NAS, as {aud_role}"),
            Audience::Public => format!("anyone with the link, as {aud_role}"),
        };
        println!("  who can open it: {who}");
        for p in people {
            println!(
                "  shared with {} {} as {}{}",
                p.kind,
                p.name,
                p.role,
                if p.inherited { " (from a parent folder)" } else { "" }
            );
        }
        if let Some(l) = &protected {
            println!(
                "  protected link: {}{}{}",
                l.url,
                if l.has_password { ", password" } else { "" },
                if l.due_date > 0 {
                    format!(", until {} UTC", fmt::utc(l.due_date))
                } else {
                    String::new()
                }
            );
        }
    }
    Ok(EXIT_OK)
}

/// `dir/name (when).ext`, not existing yet.
fn version_file_name(dir: &std::path::Path, name: &str, when: u64) -> std::path::PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.to_owned(), String::new()),
    };
    let off = synology_drive_rs::sync::local_utc_offset();
    let stamp = fmt::utc((when as i64 + off).max(0) as u64).replace(':', ".");
    let mut p = dir.join(format!("{stem} ({stamp}){ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stem} ({stamp}) {n}{ext}"));
        n += 1;
    }
    p
}

fn versions_cmd(
    cli: &Cli,
    path: &str,
    get: Option<u64>,
    to: Option<&std::path::Path>,
    restore: Option<u64>,
) -> Result<i32> {
    let mut c = connect_for_writes(cli)?;
    let info = c.file_info(&any_path(path))?;
    if info.dir {
        bail!("{} is a folder: only files have versions", info.name);
    }
    let versions = c.versions(&format!("id:{}", info.file_id))?;
    let pick = |v: u64| {
        versions
            .iter()
            .find(|x| x.id == v)
            .cloned()
            .with_context(|| format!("{} has no version {v}", info.name))
    };
    if let Some(v) = get {
        let ver = pick(v)?;
        let dest = match to {
            Some(p) => p.to_path_buf(),
            None => {
                let dl = home_dir().join("Downloads");
                version_file_name(&dl, &info.name, ver.modified.max(ver.created))
            }
        };
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
        let d = c.download_version(&info.file_id, v, &mut f)?;
        if d.received != d.size || d.received != ver.size {
            drop(f);
            let _ = std::fs::remove_file(&dest);
            bail!("incomplete download ({} of {} bytes)", d.received, ver.size);
        }
        let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(ver.modified));
        if cli.json {
            print_json(&serde_json::json!({ "saved": dest, "version": v }))?;
        } else {
            eprintln!("saved version {v} of {} to {}", info.name, dest.display());
        }
        return Ok(EXIT_OK);
    }
    if let Some(v) = restore {
        let ver = pick(v)?;
        if versions.first().is_some_and(|x| x.id == v) {
            bail!("version {v} is already the current one");
        }
        c.check_write_path(&info.path)?;
        let tmp = std::env::temp_dir().join(format!("sdrive-version-{}-{v}", std::process::id()));
        let res = (|| -> Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            let d = c.download_version(&info.file_id, v, &mut f)?;
            if d.received != ver.size {
                bail!("incomplete download ({} of {} bytes)", d.received, ver.size);
            }
            drop(f);
            // Uploaded as a new version on top of the current one (base = current sync id).
            c.upload(&info.path, &tmp, info.sync_id, "compare_mtime")?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&tmp);
        res?;
        if cli.json {
            print_json(&serde_json::json!({ "restored": v, "path": info.path }))?;
        } else {
            eprintln!(
                "restored version {v} of {}: it is now the current version",
                shown(&info.path)
            );
        }
        return Ok(EXIT_OK);
    }
    let writable = client::write_path_allowed(
        &cli.write_roots.iter().map(|r| drive_path(r)).collect::<Vec<_>>(),
        &info.path,
    )
    .is_ok();
    if cli.json {
        print_json(&serde_json::json!({
            "file_id": info.file_id, "name": info.name, "path": info.path,
            "writable": writable, "versions": versions,
        }))?;
    } else {
        println!("{:>10}  {:<19}  {:>10}  editor", "version", "saved (UTC)", "size");
        for (i, v) in versions.iter().enumerate() {
            println!(
                "{:>10}  {:<19}  {:>10}  {}{}",
                v.id,
                fmt::utc(v.created),
                fmt::size(v.size),
                v.editor,
                if i == 0 { "  (current)" } else { "" }
            );
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::{drive_path, parse_size};

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500M"), Ok(500 << 20));
        assert_eq!(parse_size("2g"), Ok(2 << 30));
        assert_eq!(parse_size("1.5K"), Ok(1536));
        assert_eq!(parse_size("123"), Ok(123));
        assert!(parse_size("lots").is_err());
    }

    #[test]
    fn paths() {
        assert_eq!(drive_path("/mydrive"), "/mydrive/");
        assert_eq!(drive_path("/mydrive/"), "/mydrive/");
        assert_eq!(drive_path("home/Documents/"), "/mydrive/Documents");
        assert_eq!(drive_path("photo/2020"), "/team-folders/photo/2020");
        assert_eq!(super::shown("/mydrive/Documents"), "home/Documents");
        assert_eq!(drive_path("/team-folders/photo/2020/"), "/team-folders/photo/2020");
        assert_eq!(super::view_root("/team-folders/photo/2020"), "/team-folders/photo");
        assert_eq!(super::view_root("/mydrive/x"), "/mydrive");
    }
}
