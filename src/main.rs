//! `sdrive`: an unofficial, read-only command-line client for Synology Drive Server.

use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;

use synology_drive_rs::channel::{self, TlsTrust};
use synology_drive_rs::client::{self, Client, ConnectOptions, Event};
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
    version,
    about = "Unofficial, read-only Synology Drive command-line client",
    after_help = "Paths are Drive paths: /mydrive/... (your My Drive) or /team-folders/<name>/...\n\
                  A path without that prefix is taken as relative to /mydrive."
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
        /// NAS address (IP or host name). Defaults to the official client's server.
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
    },
    /// Forget this CLI's saved login (local only).
    Logout,
    /// Server, user and folder overview.
    Info,
    /// List a folder.
    Ls {
        #[arg(default_value = "/mydrive")]
        path: String,
        /// Long format: type, size, modification time (UTC), sync id.
        #[arg(short, long)]
        long: bool,
        /// Exact byte sizes instead of K/M/G.
        #[arg(long)]
        bytes: bool,
    },
    /// Show metadata of one file or folder.
    Stat { path: String },
    /// Show server-side changes after a sync id (the Drive change journal).
    Changes {
        /// Start after this sync id; `official` = the official client's cursor; `head` = now.
        #[arg(long, default_value = "official")]
        since: String,
        /// Limit to a subtree.
        #[arg(long, default_value = "/mydrive/")]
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
    /// What the official client really has left to do (server journal vs. its local databases).
    Status {
        /// How many pending changes to list.
        #[arg(long, default_value_t = 20)]
        show: usize,
    },
    /// Debug: send one allow-listed, read-only action with JSON fields and print the reply.
    Raw {
        action: String,
        #[arg(default_value = "{}")]
        fields: String,
        /// Override the command byte (hex, e.g. 01).
        #[arg(long, value_parser = parse_u8)]
        cmd: Option<u8>,
    },
}

fn parse_u8(s: &str) -> Result<u8, String> {
    u8::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}

fn main() {
    let cli = Cli::parse();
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

/// `foo` → `/mydrive/foo`; `/mydrive/x/` → `/mydrive/x`; team folders unchanged.
/// `/team-folders/photo/2020` → `/team-folders/photo`; anything else → `/mydrive`.
/// Event paths from the server are relative to this root.
fn view_root(p: &str) -> String {
    match p.strip_prefix("/team-folders/") {
        Some(rest) => format!("/team-folders/{}", rest.split('/').next().unwrap_or("")),
        None => "/mydrive".to_owned(),
    }
}

fn absolutize(events: &mut [Event], root: &str) {
    for e in events {
        e.path = format!("{root}{}", e.path);
        if let Some(t) = &mut e.to {
            *t = format!("{root}{t}");
        }
    }
}

fn drive_path(p: &str) -> String {
    let p = p.trim();
    let full = if p.starts_with("/mydrive") || p.starts_with("/team-folders/") {
        p.to_owned()
    } else {
        format!("/mydrive/{}", p.trim_start_matches('/'))
    };
    let t = full.trim_end_matches('/');
    if t == "/mydrive" {
        "/mydrive/".to_owned()
    } else {
        t.to_owned()
    }
}

struct Session {
    client: Client,
    source: &'static str,
}

fn connect(cli: &Cli) -> Result<Session> {
    let timeout = Duration::from_secs(30);
    let own = profile::Profile::load()?;
    if cli.auth != AuthSource::Official {
        if let Some(p) = &own
            && let Some(token) = profile::load_token(&p.account())?
        {
            let pin = channel::parse_colon_hex(&p.cert_signature).context("bad cert pin in profile")?;
            let mut client = Client::open(ConnectOptions {
                host: p.host.clone(),
                port: p.port,
                trust: TlsTrust::PinnedSignature(pin),
                device_uuid: p.device_uuid.clone(),
                timeout,
                trace: cli.trace,
            })?;
            client.use_session(token, String::new());
            return Ok(Session { client, source: "own" });
        }
        if cli.auth == AuthSource::Own {
            bail!("no saved login; run `sdrive login`");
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
    if !cli.json && cli.auth == AuthSource::Auto {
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
    })?;
    client.use_session(c.session.clone(), c.restore_id.clone());
    Ok(Session {
        client,
        source: "official",
    })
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
        } => login(cli, host.clone(), *port, user.clone(), otp.clone(), *accept_cert),
        Cmd::Logout => {
            if let Some(p) = profile::Profile::load()? {
                profile::delete_token(&p.account())?;
                profile::delete_profile()?;
                eprintln!("forgot the saved login for {}", p.account());
            } else {
                eprintln!("no saved login");
            }
            Ok(EXIT_OK)
        }
        Cmd::Info => info(cli),
        Cmd::Ls { path, long, bytes } => ls(cli, path, *long, *bytes),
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
        Cmd::Raw { action, fields, cmd } => {
            let j: serde_json::Value = serde_json::from_str(fields).context("fields must be a JSON object")?;
            let f = PObject::from_json(&j).map_err(anyhow::Error::msg)?;
            if !matches!(f, PObject::Map(_)) {
                bail!("fields must be a JSON object");
            }
            Client::check_allowed(action)?;
            let mut s = connect(cli)?;
            let r = s.client.call_raw(action, f, *cmd)?;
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
) -> Result<i32> {
    // Defaults and the known certificate pin come from the official client, if installed.
    let official = official::Snapshot::take().ok().and_then(|s| s.connection().ok());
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
    let official_pin = official
        .as_ref()
        .filter(|c| c.server_ip == host || c.host_name == host)
        .and_then(|c| channel::parse_colon_hex(&c.ssl_signature));

    let uuid = client::new_uuid();
    let mut client = Client::open(ConnectOptions {
        host: host.clone(),
        port,
        trust: TlsTrust::Insecure, // checked right below, before any secret is sent
        device_uuid: uuid.clone(),
        timeout: Duration::from_secs(30),
        trace: cli.trace,
    })?;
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

    let password = rpassword::prompt_password(format!("Password for {user}@{host}: "))?;
    let token = client.login(&user, &password, otp.as_deref())?;
    drop(password);
    let p = profile::Profile {
        host,
        port,
        username: user,
        device_uuid: uuid,
        cert_signature: channel::to_colon_hex(&sig),
    };
    profile::store_token(&p.account(), &token)?;
    let path = p.save()?;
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
    let head = s.client.max_sync_id("/mydrive/")?;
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
    println!("session     {}", s.source);
    println!("my drive    /mydrive/  (journal head: sync_id {head})");
    for v in &views {
        println!(
            "team folder /team-folders/{}/  (view {}{})",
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

fn resolve_since(since: &str, c: &mut Client) -> Result<u64> {
    match since {
        "head" => c.max_sync_id("/mydrive/"),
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
        let head = s.client.max_sync_id(&path)?;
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
    let mut s = connect(cli)?;

    let mut reports = Vec::new();
    let mut all_in_sync = true;
    for sess in &sessions {
        let base = if sess.share_name == "home" {
            format!("/mydrive{}", sess.remote_path)
        } else {
            format!("/team-folders/{}{}", sess.share_name, sess.remote_path)
        };
        let head = s.client.max_sync_id(&base)?;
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
    if cli.json {
        let tasks: Vec<_> = reports
            .iter()
            .map(|(sess, base, head, pending, fp_lag, in_sync)| {
                json!({
                    "task": sess.name, "remote": base, "local_folder": sess.sync_folder,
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
        println!("Task \"{}\"  {}  ->  {}", sess.name, base, sess.sync_folder);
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
                "up to date with the server"
            } else {
                "NOT up to date"
            }
        );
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

#[cfg(test)]
mod tests {
    use super::drive_path;

    #[test]
    fn paths() {
        assert_eq!(drive_path("/mydrive"), "/mydrive/");
        assert_eq!(drive_path("/mydrive/"), "/mydrive/");
        assert_eq!(drive_path("Documents/"), "/mydrive/Documents");
        assert_eq!(drive_path("/Documents"), "/mydrive/Documents");
        assert_eq!(drive_path("/team-folders/photo/2020/"), "/team-folders/photo/2020");
        assert_eq!(super::view_root("/team-folders/photo/2020"), "/team-folders/photo");
        assert_eq!(super::view_root("/mydrive/x"), "/mydrive");
    }
}
