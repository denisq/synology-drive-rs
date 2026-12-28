//! `sdrive-ui`: a small desktop app for sdrive's background syncs.
//!
//! Every action goes through the `sdrive` command-line tool, so the CLI's safety rules (write
//! roots, own session only, dry-run validation, delete limits) apply to the app as well. The app
//! itself only reads: the service registry, each pair's state database (read-only) and its log.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod browse;
mod finder;
mod tray;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Theme, Visuals};
use egui_phosphor::regular as ph;
use synology_drive_rs::service::{self, AgentState, ServiceSpec};
use synology_drive_rs::{fmt, platform, profile};

const SDRIVE_EXE: &str = if cfg!(windows) { "sdrive.exe" } else { "sdrive" };

/// Interface text is written for the Mac; elsewhere name what people have there.
fn os(s: &str) -> String {
    if cfg!(target_os = "macos") {
        return s.to_owned();
    }
    let (files, keys) = if cfg!(windows) {
        ("Explorer", "Windows Credential Manager")
    } else {
        ("Files", "keyring")
    };
    s.replace("Keychain", keys)
        .replace("Finder", files)
        .replace("Mac", "PC")
}

// ---------------------------------------------------------------------------------------------
// Look
// ---------------------------------------------------------------------------------------------

struct Palette {
    content: Color32,
    chrome: Color32,
    card: Color32,
    separator: Color32,
    text: Color32,
    text2: Color32,
    accent: Color32,
    green: Color32,
    orange: Color32,
    red: Color32,
}

const LIGHT: Palette = Palette {
    content: Color32::from_rgb(244, 246, 249),
    chrome: Color32::from_rgb(232, 236, 242),
    card: Color32::WHITE,
    separator: Color32::from_rgb(218, 223, 230),
    text: Color32::from_rgb(33, 37, 43),
    text2: Color32::from_rgb(105, 112, 122),
    accent: Color32::from_rgb(33, 118, 210),
    green: Color32::from_rgb(46, 160, 67),
    orange: Color32::from_rgb(214, 126, 0),
    red: Color32::from_rgb(207, 48, 42),
};

const DARK: Palette = Palette {
    content: Color32::from_rgb(28, 30, 34),
    chrome: Color32::from_rgb(36, 39, 44),
    card: Color32::from_rgb(42, 45, 51),
    separator: Color32::from_rgb(60, 64, 71),
    text: Color32::from_rgb(232, 235, 240),
    text2: Color32::from_rgb(150, 156, 165),
    accent: Color32::from_rgb(64, 150, 240),
    green: Color32::from_rgb(70, 200, 100),
    orange: Color32::from_rgb(255, 165, 40),
    red: Color32::from_rgb(255, 90, 80),
};

/// System UI font per platform (San Francisco on macOS); egui's bundled fonts stay as fallback
/// for symbols.
const SYSTEM_FONTS: &[&str] = &[
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "C:\\Windows\\Fonts\\segoeui.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
    "/usr/share/fonts/cantarell/Cantarell-VF.otf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

/// Use the platform's UI font and macOS-like sizes instead of egui's defaults.
fn setup_fonts(ctx: &egui::Context) {
    if let Some(bytes) = SYSTEM_FONTS.iter().find_map(|p| std::fs::read(p).ok()) {
        let mut fonts = egui::FontDefinitions::default();
        let tweak = egui::FontTweak {
            hinting: Some(false),
            ..Default::default()
        };
        fonts.font_data.insert(
            "system".into(),
            Arc::new(egui::FontData::from_owned(bytes).tweak(tweak)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "system".into());
        // One icon set everywhere (Phosphor, MIT), as a fallback font after the system font.
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        ctx.set_fonts(fonts);
    } else {
        let mut fonts = egui::FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        ctx.set_fonts(fonts);
    }
    ctx.all_styles_mut(|style| {
        use egui::{FontFamily::Monospace, FontFamily::Proportional, FontId, TextStyle};
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(13.5, Proportional));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::new(13.5, Proportional));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::new(11.0, Proportional));
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(20.0, Proportional));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::new(12.0, Monospace));
    });
}

fn pal(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode { &DARK } else { &LIGHT }
}

fn visuals(p: &Palette, dark: bool) -> Visuals {
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = p.content;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0, p.separator);
    v.window_corner_radius = CornerRadius::same(12);
    v.extreme_bg_color = p.content; // text fields: light grey on white cards
    v.text_edit_bg_color = Some(p.content);
    v.faint_bg_color = p.chrome;
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    for st in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        st.corner_radius = CornerRadius::same(6);
        st.expansion = 0.0;
    }
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v
}

/// "0 down, 1 up, 0 renamed, …" -> "1 up"; all zero -> "no changes".
fn short_result(r: &str) -> String {
    if r.is_empty() {
        return "-".into();
    }
    let parts: Vec<&str> = r.split(", ").filter(|p| !p.trim_start().starts_with("0 ")).collect();
    if parts.is_empty() {
        "no changes".into()
    } else {
        parts.join(", ")
    }
}

fn card_frame(ui: &egui::Ui) -> egui::Frame {
    let p = pal(ui);
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.separator))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(14))
}

fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_owned()).color(Color32::WHITE)).fill(LIGHT.accent)
}

/// Button text with a leading icon, spaced the same way everywhere.
fn with_icon(icon: &str, label: &str) -> String {
    format!("{icon}  {label}")
}

// ---------------------------------------------------------------------------------------------
// Data (refreshed in the background)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct TaskView {
    spec: Option<ServiceSpec>,
    running: bool,
    loaded: bool,
    pid: Option<u64>,
    last_check: Option<u64>,
    last_sync: Option<u64>,
    last_result: String,
    last_error: String,
    /// Unix time of the first failure in the current run of failures (empty once a pass works).
    error_since: Option<u64>,
    files: u64,
    /// Scheduled tasks (backups): next run, unix time.
    next_run: Option<u64>,
    /// Newest first.
    recent: Vec<synology_drive_rs::recent::Change>,
}

#[derive(Clone, Default)]
struct Snapshot {
    account: Option<String>,
    /// Saved NAS connections: (name, account).
    connections: Vec<(String, String)>,
    tasks: Vec<TaskView>,
    /// On-demand folders (File Provider).
    ondemand: Vec<OnDemandView>,
}

#[derive(Clone, Default)]
struct OnDemandView {
    name: String,
    remote: String,
    nas: String,
    running: bool,
    /// Where Finder may change things (empty: read-only).
    write_roots: Vec<String>,
}

fn load_ondemand() -> Vec<OnDemandView> {
    let dir = profile::config_dir().join("ondemand");
    let mut out: Vec<OnDemandView> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
            let name = v["name"].as_str()?.to_owned();
            let label = format!("{}.ondemand.{name}", service::BUNDLE_ID);
            Some(OnDemandView {
                running: service::state(&label).running,
                remote: v["remote"].as_str().unwrap_or("").to_owned(),
                nas: v["nas"].as_str().unwrap_or("").to_owned(),
                write_roots: v["write_roots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r.as_str().map(str::to_owned))
                    .collect(),
                name,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

type StateRow = (Option<u64>, Option<u64>, String, String, u64, Option<u64>, Option<u64>);

/// Read a pair's state database without writing to it.
fn read_state(local: &Path) -> StateRow {
    let db = local.join(".sdrive/state.sqlite");
    let Ok(c) = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return (None, None, String::new(), String::new(), 0, None, None);
    };
    let meta = |k: &str| -> String {
        c.query_row("SELECT value FROM meta WHERE key = ?1", [k], |r| r.get::<_, String>(0))
            .unwrap_or_default()
    };
    let files: i64 = c
        .query_row("SELECT count(*) FROM files WHERE is_dir = 0", [], |r| r.get(0))
        .unwrap_or(0);
    (
        meta("last_check").parse().ok(),
        meta("last_sync").parse().ok(),
        meta("last_result"),
        meta("last_error"),
        files as u64,
        meta("next_run").parse().ok(),
        meta("error_since").parse().ok(),
    )
}

fn load_snapshot() -> Snapshot {
    let connections: Vec<(String, String)> = profile::list_names()
        .into_iter()
        .filter_map(|n| {
            profile::Profile::load_named(&n)
                .ok()
                .flatten()
                .map(|p| (n, p.account()))
        })
        .collect();
    let account = connections.first().map(|c| c.1.clone());
    let mut tasks = Vec::new();
    for spec in service::registry().unwrap_or_default().into_values() {
        let AgentState {
            loaded, running, pid, ..
        } = service::state(&spec.label);
        let (last_check, last_sync, last_result, last_error, files, next_run, error_since) = read_state(&spec.local);
        let recent = synology_drive_rs::recent::read(&spec.local, 100);
        tasks.push(TaskView {
            spec: Some(spec),
            running,
            loaded,
            pid,
            last_check,
            last_sync,
            last_result,
            last_error,
            error_since,
            files,
            next_run,
            recent,
        });
    }
    Snapshot {
        account,
        connections,
        tasks,
        ondemand: load_ondemand(),
    }
}

/// "Download only · skips /Photos, *.mov · files up to 1.0G" for a task card.
fn task_rules(s: &ServiceSpec) -> String {
    let mut parts = Vec::new();
    // A backup's direction and delete rule are what "Backup" means: not repeated here.
    let backup = s.kind == "backup";
    match if backup { "" } else { s.direction.as_str() } {
        "download-only" => parts.push("Download only".to_owned()),
        "upload-only" => parts.push("Upload only".to_owned()),
        _ => {}
    }
    if !s.exclude.is_empty() {
        parts.push(format!("skips {}", s.exclude.join(", ")));
    }
    if let Some(m) = s.max_size {
        parts.push(format!("files up to {}", fmt::size(m)));
    }
    if s.keep_on_nas && !backup {
        parts.push("local deletes kept on NAS".into());
    }
    parts.join("  ·  ")
}

/// How a task is doing, for the app's badges and the menu-bar menu (they must agree).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Health {
    Good,
    Busy,
    Paused,
    Problem,
}

fn task_state(t: &TaskView) -> (&'static str, Health) {
    let Some(spec) = &t.spec else {
        return ("Unknown", Health::Problem);
    };
    if spec.paused {
        ("Paused", Health::Paused)
    } else if needs_login(&t.last_error) {
        ("Logged out", Health::Problem)
    } else if is_network_error(&t.last_error) {
        // The agent retries by itself: a short drop (Wi-Fi change, sleep, router) is not a
        // problem yet; only one that lasts is.
        if t.error_since
            .is_none_or(|since| now().saturating_sub(since) < RETRY_GRACE_SECS)
        {
            (RETRYING, Health::Busy)
        } else {
            ("Can't reach NAS", Health::Problem)
        }
    } else if !t.last_error.is_empty() {
        ("Problem", Health::Problem)
    } else if !t.running {
        ("Not running", Health::Problem)
    } else if !spec.schedule.is_empty() && t.last_check.is_some() {
        // A scheduled backup sleeps between runs: that is its normal state.
        ("Scheduled", Health::Good)
    } else if t.last_check.is_some_and(|c| now().saturating_sub(c) < 180) {
        ("Up to date", Health::Good)
    } else {
        ("Starting…", Health::Busy)
    }
}

/// Show the app in the Dock (window open) or only in the menu bar (window closed). macOS only.
fn set_dock_icon(on: bool) {
    #[cfg(target_os = "macos")]
    {
        use std::sync::atomic::{AtomicU8, Ordering};
        static STATE: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 dock, 2 menu bar only
        let want = if on { 1 } else { 2 };
        if STATE.swap(want, Ordering::Relaxed) == want {
            return;
        }
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(if on {
                objc2_app_kit::NSApplicationActivationPolicy::Regular
            } else {
                objc2_app_kit::NSApplicationActivationPolicy::Accessory
            });
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = on;
}

/// "About SDrive" in the app menu: the standard macOS panel, with the git build instead of the
/// install timestamp (CFBundleVersion changes on every install so macOS refreshes the icon) and
/// the credits (a short description and the GitHub link) from `Resources/Credits.html`.
#[cfg(target_os = "macos")]
mod about {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{NSAboutPanelOptionApplicationVersion, NSAboutPanelOptionVersion, NSApplication};
    use objc2_foundation::{NSDictionary, NSString};

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "SDriveAboutTarget"]
        struct Target;

        impl Target {
            #[unsafe(method(showAbout:))]
            fn show_about(&self, _sender: Option<&AnyObject>) {
                show(self.mtm());
            }
        }
    );

    fn show(mtm: MainThreadMarker) {
        let version = NSString::from_str(env!("CARGO_PKG_VERSION"));
        let build = NSString::from_str(&format!("build {}", env!("SDRIVE_BUILD")));
        let keys = unsafe { [NSAboutPanelOptionApplicationVersion, NSAboutPanelOptionVersion] };
        let values: [&AnyObject; 2] = [&version, &build];
        let options = NSDictionary::from_slices(&keys, &values);
        let app = NSApplication::sharedApplication(mtm);
        unsafe { app.orderFrontStandardAboutPanelWithOptions(&options) };
        app.activate();
    }

    /// Point the app menu's "About" item (added by winit) at `show`. Runs once the menu exists.
    pub fn install() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static DONE: AtomicBool = AtomicBool::new(false);
        if DONE.load(Ordering::Relaxed) {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else { return };
        let app = NSApplication::sharedApplication(mtm);
        let Some(menu) = app.mainMenu() else { return };
        let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
        for top in menu.itemArray().iter() {
            let Some(sub) = top.submenu() else { continue };
            for item in sub.itemArray().iter() {
                if item.action() == Some(sel!(orderFrontStandardAboutPanel:)) {
                    unsafe {
                        item.setTarget(Some(&target));
                        item.setAction(Some(sel!(showAbout:)));
                    }
                }
            }
        }
        // Menu items hold their target weakly: keep it for the life of the app.
        std::mem::forget(target);
        DONE.store(true, Ordering::Relaxed);
    }
}

/// Opening SDrive while it already runs (Finder, Launchpad, Spotlight, `open -a`) makes macOS
/// send the app delegate `applicationShouldHandleReopen:hasVisibleWindows:`. winit's delegate
/// does not answer it, so add the method at run time: it brings the hidden window back.
#[cfg(target_os = "macos")]
mod reopen {
    use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
    use objc2::{MainThreadMarker, sel};
    use objc2_app_kit::NSApplication;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    static ASKED: AtomicBool = AtomicBool::new(false);
    static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

    unsafe extern "C-unwind" fn should_handle_reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _app: *mut AnyObject,
        _visible: Bool,
    ) -> Bool {
        ASKED.store(true, Ordering::Relaxed);
        if let Some(c) = CTX.get() {
            c.request_repaint();
        }
        Bool::YES
    }

    pub fn install(ctx: &eframe::egui::Context) {
        if CTX.get().is_some() {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() else {
            return;
        };
        let _ = CTX.set(ctx.clone());
        let obj: &AnyObject = unsafe { &*(objc2::rc::Retained::as_ptr(&delegate) as *const AnyObject) };
        let cls = obj.class() as *const AnyClass as *mut AnyClass;
        let types: &std::ffi::CStr = if cfg!(target_arch = "aarch64") {
            c"B@:@B"
        } else {
            c"c@:@c"
        };
        type Handler = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool;
        let imp = unsafe { std::mem::transmute::<Handler, Imp>(should_handle_reopen as Handler) };
        unsafe {
            objc2::ffi::class_addMethod(
                cls,
                sel!(applicationShouldHandleReopen:hasVisibleWindows:),
                imp,
                types.as_ptr(),
            );
        }
    }

    /// True once after each reopen request.
    pub fn take() -> bool {
        ASKED.swap(false, Ordering::Relaxed)
    }
}

/// "this run would delete N item(s) (> --max-deletes …)": the N the user may approve.
fn deletes_blocked(err: &str) -> Option<usize> {
    let rest = err.split("would delete ").nth(1)?;
    rest.split(' ').next()?.parse().ok()
}

/// How long network errors may last before a task counts as having a problem.
const RETRY_GRACE_SECS: u64 = 15 * 60;
/// The badge of a task waiting for the network to come back.
pub(crate) const RETRYING: &str = "Retrying…";

/// Errors from the network rather than from the NAS or the files: the connection dropped, timed
/// out, or the Mac has no route right now. The agent retries these on its own.
fn is_network_error(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    [
        "os error 32)",    // broken pipe
        "os error 49)",    // can't assign requested address (interface went away)
        "os error 50)",    // network is down
        "os error 51)",    // network is unreachable
        "os error 54)",    // connection reset by peer
        "os error 57)",    // socket is not connected
        "os error 60)",    // timed out
        "os error 61)",    // connection refused
        "os error 64)",    // host is down
        "os error 65)",    // no route to host
        "os error 10049)", // the same on Windows (WSAEADDRNOTAVAIL, WSAENETDOWN, …)
        "os error 10050)",
        "os error 10051)",
        "os error 10053)",
        "os error 10054)",
        "os error 10057)",
        "os error 10060)",
        "os error 10061)",
        "os error 10064)",
        "os error 10065)",
        "broken pipe",
        "connection reset",
        "timed out",
        "close_notify",
        "unexpected eof",
        "failed to lookup address",
        "network is unreachable",
        "no route to host",
    ]
    .iter()
    .any(|k| e.contains(k))
}

/// Errors that mean the NAS session is gone: the task needs "Log In Again".
fn needs_login(err: &str) -> bool {
    [
        "(0x4001)",
        "(0x4002)",
        "(0x4003)",
        "invalid session",
        "session expired",
        "no saved login",
    ]
    .iter()
    .any(|k| err.contains(k))
}

/// A local path as people read it: `~/…` under the home folder.
fn tilde(p: &Path) -> String {
    let home = platform::home().display().to_string();
    let s = p.display().to_string();
    match s.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => s,
    }
}

/// An account (`user@host:port`) as shown; `SDRIVE_UI_DEMO=1` swaps in placeholders (screenshots).
fn shown_account(a: &str) -> String {
    if std::env::var_os("SDRIVE_UI_DEMO").is_some() {
        "alice@mynas.local:6690".into()
    } else {
        a.to_owned()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ago(t: Option<u64>) -> String {
    let Some(t) = t else { return "never".into() };
    let d = now().saturating_sub(t);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} UTC", fmt::utc(t)),
    }
}

// ---------------------------------------------------------------------------------------------
// Running the CLI
// ---------------------------------------------------------------------------------------------

/// The `sdrive` next to this app, else the one on PATH (or in ~/.cargo/bin).
fn sdrive_bin() -> PathBuf {
    if let Ok(me) = std::env::current_exe() {
        let sib = me.with_file_name(SDRIVE_EXE);
        if sib.exists() {
            return sib;
        }
    }
    let cargo = platform::home().join(".cargo/bin").join(SDRIVE_EXE);
    if cargo.exists() {
        cargo
    } else {
        PathBuf::from(SDRIVE_EXE)
    }
}

fn run_cli(args: &[String], stdin: Option<String>) -> Result<String, String> {
    let mut cmd = Command::new(sdrive_bin());
    platform::quiet(&mut cmd);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run sdrive: {e}"))?;
    if let Some(input) = stdin
        && let Some(mut si) = child.stdin.take()
    {
        use std::io::Write;
        let _ = si.write_all(format!("{input}\n").as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() || out.status.code() == Some(2) {
        Ok(text)
    } else {
        Err(text.trim().to_owned())
    }
}

type Shared<T> = Arc<Mutex<T>>;

/// Run a CLI command on a thread; the result lands in `slot`.
fn spawn_cli(
    args: Vec<String>,
    stdin: Option<String>,
    slot: Shared<Option<Result<String, String>>>,
    ctx: egui::Context,
) {
    *slot.lock().unwrap() = None;
    std::thread::spawn(move || {
        let r = run_cli(&args, stdin);
        *slot.lock().unwrap() = Some(r);
        ctx.request_repaint();
    });
}

// ---------------------------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Tasks,
    Activity,
    Official,
    Account,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Conflict {
    KeepBoth,
    Newer,
    Server,
    Local,
}

impl Conflict {
    fn from_arg(s: &str) -> Self {
        match s {
            "newer" => Self::Newer,
            "server" => Self::Server,
            "local" => Self::Local,
            _ => Self::KeepBoth,
        }
    }
    fn arg(self) -> &'static str {
        match self {
            Self::KeepBoth => "keep-both",
            Self::Newer => "newer",
            Self::Server => "server",
            Self::Local => "local",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::KeepBoth => "Keep both copies (recommended)",
            Self::Newer => "Newer modification time wins",
            Self::Server => "NAS version wins",
            Self::Local if cfg!(target_os = "macos") => "This Mac's version wins",
            Self::Local => "This PC's version wins",
        }
    }
}

use synology_drive_rs::sync::Direction;

fn direction_label(d: Direction) -> &'static str {
    match d {
        Direction::TwoWay => "Two-way (recommended)",
        Direction::DownloadOnly if cfg!(target_os = "macos") => "Download only: NAS → this Mac",
        Direction::DownloadOnly => "Download only: NAS → this PC",
        Direction::UploadOnly if cfg!(target_os = "macos") => "Upload only: this Mac → NAS",
        Direction::UploadOnly => "Upload only: this PC → NAS",
    }
}

fn direction_arg(d: Direction) -> &'static str {
    match d {
        Direction::TwoWay => "two-way",
        Direction::DownloadOnly => "download-only",
        Direction::UploadOnly => "upload-only",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    Continuous,
    Hourly,
    Daily,
}

/// "today 14:00", "tomorrow 03:00" or "2026-12-14 03:00" in local time.
fn local_when(ts: u64) -> String {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let off = *OFFSET.get_or_init(synology_drive_rs::sync::local_utc_offset);
    let local = |t: u64| (t as i64 + off).max(0) as u64;
    let (day, today) = (local(ts) / 86_400, local(now()) / 86_400);
    let full = fmt::utc(local(ts));
    let hm = full.rsplit(' ').next().unwrap_or("").to_owned();
    match day.saturating_sub(today) {
        0 => format!("today {hm}"),
        1 => format!("tomorrow {hm}"),
        _ => full,
    }
}

/// What to restore, from where, to where.
struct RestoreForm {
    spec: ServiceSpec,
    /// A file or folder inside the task ("" = everything).
    path: String,
    /// Into another folder instead of the task's own folder.
    elsewhere: bool,
    to: String,
    overwrite: bool,
    result: Shared<Option<Result<String, String>>>,
    running: bool,
}

/// The "new sync task" form, also used to change an existing task's options.
struct AddForm {
    /// Lists NAS folders for "Choose…"; started with the form, so it is connected by the time it
    /// is needed. `Err`: it could not start.
    browser: Option<Result<browse::NasBrowser, String>>,
    /// Changing an installed task (folders fixed).
    editing: bool,
    /// A backup task (this Mac -> NAS, nothing deleted on the NAS) instead of a sync.
    backup: bool,
    /// An on-demand folder (File Provider) instead of a sync.
    ondemand: bool,
    /// Its name in Finder (Locations › SDrive-NAME).
    od_name: String,
    /// When a backup runs.
    when: When,
    /// HH:MM for a daily backup.
    daily_at: String,
    /// NAS connection (`--nas`); empty: the default one.
    nas: String,
    local: String,
    remote: String,
    conflict: Conflict,
    merge_existing: bool,
    outside_test_root: bool,
    direction: Direction,
    keep_on_nas: bool,
    max_size: String,
    /// Extra `--exclude` patterns, one per line.
    patterns: String,
    /// Top-level NAS folders left out (`--exclude /<name>`).
    unchecked: std::collections::BTreeSet<String>,
    /// `sdrive --json ls <remote>` result, then the parsed folder names.
    listing: Shared<Option<Result<String, String>>>,
    folders: Option<Result<Vec<String>, String>>,
    listing_running: bool,
    result: Shared<Option<Result<String, String>>>,
    running: bool,
}

impl AddForm {
    fn new(spec: Option<&ServiceSpec>) -> Self {
        let mut f = Self {
            editing: spec.is_some(),
            backup: false,
            ondemand: false,
            od_name: String::new(),
            browser: None,
            when: When::Continuous,
            daily_at: "03:00".into(),
            nas: String::new(),
            local: format!("{}/SynologyDriveTest/", platform::home().display()),
            remote: "home/sdrive-test".into(),
            conflict: Conflict::KeepBoth,
            merge_existing: false,
            outside_test_root: false,
            direction: Direction::TwoWay,
            keep_on_nas: false,
            max_size: String::new(),
            patterns: String::new(),
            unchecked: Default::default(),
            listing: Arc::new(Mutex::new(None)),
            folders: None,
            listing_running: false,
            result: Arc::new(Mutex::new(None)),
            running: false,
        };
        if let Some(s) = spec {
            f.local = s.local.display().to_string();
            f.nas = s.nas.clone();
            f.remote = synology_drive_rs::paths::display(&s.remote);
            f.conflict = Conflict::from_arg(&s.conflict);
            f.outside_test_root = s.allow_any_dest;
            f.direction = match s.direction.as_str() {
                "download-only" => Direction::DownloadOnly,
                "upload-only" => Direction::UploadOnly,
                _ => Direction::TwoWay,
            };
            f.keep_on_nas = s.keep_on_nas;
            f.backup = s.kind == "backup";
            match synology_drive_rs::sync::Schedule::parse(&s.schedule) {
                Ok(synology_drive_rs::sync::Schedule::Hourly) => f.when = When::Hourly,
                Ok(synology_drive_rs::sync::Schedule::Daily { hour, minute }) => {
                    f.when = When::Daily;
                    f.daily_at = format!("{hour:02}:{minute:02}");
                }
                _ => {}
            }
            f.max_size = s.max_size.map(fmt::size).unwrap_or_default();
            let mut patterns = Vec::new();
            for e in &s.exclude {
                match e.strip_prefix('/') {
                    Some(name) if !name.contains('/') && !name.contains(['*', '?']) => {
                        f.unchecked.insert(name.to_owned());
                    }
                    _ => patterns.push(e.clone()),
                }
            }
            f.patterns = patterns.join("\n");
        }
        f
    }

    /// `--exclude …`, `--max-size …`, `--direction …`, `--keep-on-nas`.
    /// `--nas NAME` when not the default connection (a global option: goes first).
    fn nas_args(&self) -> Vec<String> {
        if self.nas.is_empty() || self.nas == profile::DEFAULT {
            Vec::new()
        } else {
            vec!["--nas".into(), self.nas.clone()]
        }
    }

    /// The "Folder on the NAS" field with its folder browser.
    fn remote_field(&mut self, ui: &mut egui::Ui) {
        let before = self.remote.clone();
        ui.add_enabled_ui(!self.editing, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.remote)
                        .hint_text("home/… or <team folder>/…")
                        .desired_width(330.0),
                );
                if ui.button("Choose…").clicked() {
                    if let Some(Ok(b)) = &mut self.browser
                        && b.ended()
                    {
                        self.browser = None;
                    }
                    self.start_browser(ui.ctx());
                    if let Some(Ok(b)) = &mut self.browser {
                        b.show_at(&self.remote);
                    }
                }
            });
        });
        if let Some(Err(e)) = &self.browser {
            ui.end_row();
            ui.label("");
            ui.label(RichText::new(e).color(pal(ui).red));
        }
        self.remote_changed(&before);
    }

    /// Start listing the NAS of the chosen connection (again, when the connection changed).
    fn start_browser(&mut self, ctx: &egui::Context) {
        let nas = self.nas_args();
        let current = match &self.browser {
            Some(Ok(b)) => b.nas == nas,
            Some(Err(_)) => true,
            None => false,
        };
        if !current {
            self.browser = Some(browse::NasBrowser::start(nas, ctx));
        }
    }

    /// Another NAS folder: its subfolder choices start over, and a name nobody typed follows it.
    fn remote_changed(&mut self, before: &str) {
        if self.remote == before {
            return;
        }
        self.folders = None;
        self.unchecked.clear();
        if self.od_name == browse::od_name(before) {
            self.od_name = browse::od_name(&self.remote);
        }
    }

    fn filter_args(&self) -> Result<Vec<String>, String> {
        let mut a = Vec::new();
        for name in &self.unchecked {
            a.push("--exclude".into());
            a.push(format!("/{name}"));
        }
        for line in self.patterns.lines().map(str::trim).filter(|l| !l.is_empty()) {
            a.push("--exclude".into());
            a.push(line.to_owned());
        }
        let size = self.max_size.trim();
        if !size.is_empty() {
            let bytes = synology_drive_rs::sync::parse_size(size)?;
            a.push("--max-size".into());
            a.push(bytes.to_string());
        }
        if self.backup {
            a.push("--backup".into());
            let sched = match self.when {
                When::Continuous => None,
                When::Hourly => Some("hourly".to_owned()),
                When::Daily => Some(format!("daily@{}", self.daily_at.trim())),
            };
            if let Some(x) = sched {
                synology_drive_rs::sync::Schedule::parse(&x)?;
                a.push("--schedule".into());
                a.push(x);
            }
            return Ok(a);
        }
        if self.direction != Direction::TwoWay {
            a.push("--direction".into());
            a.push(direction_arg(self.direction).into());
        }
        if self.keep_on_nas {
            a.push("--keep-on-nas".into());
        }
        Ok(a)
    }
}

struct LoginForm {
    /// Connection name (`--nas`).
    name: String,
    host: String,
    user: String,
    password: String,
    otp: String,
    trust_cert: bool,
    result: Shared<Option<Result<String, String>>>,
    running: bool,
    /// The dialog is shown.
    open: bool,
    /// Logging in again to an existing connection (its name is fixed).
    fixed_name: bool,
    /// Logged in: close the dialog on the next frame.
    just_done: bool,
}

struct App {
    page: Page,
    snap: Shared<Snapshot>,
    add: Option<AddForm>,
    confirm_remove: Option<ServiceSpec>,
    restore: Option<RestoreForm>,
    login: LoginForm,
    activity_label: Option<String>,
    /// Scroll the Tasks page to this task once (from the menu-bar menu).
    focus_task: Option<std::path::PathBuf>,
    /// Activity page: the raw agent log instead of the list of changes.
    activity_log: bool,
    activity_text: String,
    activity_at: Option<Instant>,
    official: Shared<Option<Result<String, String>>>,
    official_running: bool,
    action: Shared<Option<Result<String, String>>>,
    toast: Option<(String, bool, Instant)>,
    tray: Option<tray::Tray>,
    quitting: bool,
    /// The window is on screen (we hide it rather than close it). Drives the Dock icon.
    shown: bool,
    /// Started with `--hidden` (at login): hide the window once eframe has shown it.
    hide_at_start: bool,
    logo: Option<egui::TextureHandle>,
    /// Finder's Get Link / Browse Previous Versions windows.
    link: Option<finder::LinkForm>,
    versions: Option<finder::VersionsForm>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = &cc.egui_ctx;
        setup_fonts(ctx);
        ctx.set_visuals_of(Theme::Light, visuals(&LIGHT, false));
        ctx.set_visuals_of(Theme::Dark, visuals(&DARK, true));
        ctx.all_styles_mut(|s| {
            // macOS-sized controls: ~30 pt tall push buttons with comfortable padding.
            s.spacing.button_padding = egui::vec2(14.0, 7.0);
            s.spacing.item_spacing = egui::vec2(10.0, 8.0);
            s.spacing.interact_size.y = 30.0;
            s.spacing.icon_width = 16.0;
            s.spacing.icon_spacing = 8.0;
        });
        let snap: Shared<Snapshot> = Arc::new(Mutex::new(load_snapshot()));
        // Refresh every 2 s in the background (launchctl and SQLite reads stay off the UI thread).
        {
            let snap = snap.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(2));
                    let s = load_snapshot();
                    *snap.lock().unwrap() = s;
                    ctx.request_repaint();
                }
            });
        }
        let official = synology_drive_rs::official::Snapshot::take()
            .ok()
            .and_then(|s| s.connection().ok());
        let login = LoginForm {
            name: profile::DEFAULT.into(),
            host: official
                .as_ref()
                .map(|c| {
                    if c.server_ip.is_empty() {
                        c.host_name.clone()
                    } else {
                        c.server_ip.clone()
                    }
                })
                .unwrap_or_default(),
            user: official.as_ref().map(|c| c.username.clone()).unwrap_or_default(),
            password: String::new(),
            otp: String::new(),
            trust_cert: false,
            result: Arc::new(Mutex::new(None)),
            running: false,
            open: false,
            fixed_name: false,
            just_done: false,
        };
        // SDRIVE_UI_PAGE=activity|official|account|add|browse opens that page (handy for screenshots).
        let start = std::env::var("SDRIVE_UI_PAGE").unwrap_or_default();
        let page = match start.as_str() {
            "activity" => Page::Activity,
            "official" => Page::Official,
            "account" => Page::Account,
            _ => Page::Tasks,
        };
        let mut app = Self {
            page,
            snap,
            add: None,
            confirm_remove: None,
            restore: None,
            login,
            activity_label: None,
            focus_task: None,
            activity_log: false,
            activity_text: String::new(),
            activity_at: None,
            official: Arc::new(Mutex::new(None)),
            official_running: false,
            action: Arc::new(Mutex::new(None)),
            toast: None,
            tray: if std::env::var_os("SDRIVE_NO_TRAY").is_some() {
                None
            } else {
                tray::Tray::new(ctx)
            },
            quitting: false,
            shown: true,
            hide_at_start: false,
            link: None,
            versions: None,
            logo: eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon_256.png"))
                .ok()
                .map(|d| {
                    let img = egui::ColorImage::from_rgba_unmultiplied([d.width as usize, d.height as usize], &d.rgba);
                    ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
                }),
        };
        if start == "official" {
            app.official_running = true;
            spawn_cli(vec!["status".into()], None, app.official.clone(), ctx.clone());
        }
        if start == "add" || start == "browse" {
            let mut f = AddForm::new(None);
            if start == "browse" {
                f.start_browser(&cc.egui_ctx);
                if let Some(Ok(b)) = &mut f.browser {
                    b.show_at(&f.remote);
                }
            }
            app.add = Some(f);
        }
        if std::env::args().any(|a| a == "--hidden") {
            if app.tray.is_some() {
                app.shown = false;
                app.hide_at_start = true;
            } else {
                // No menu-bar icon to open it from: show the window after all.
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            }
        }
        app
    }

    fn act(&mut self, ctx: &egui::Context, args: Vec<String>) {
        spawn_cli(args, None, self.action.clone(), ctx.clone());
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new((logo.id(), egui::vec2(40.0, 40.0))));
            }
            ui.vertical(|ui| {
                ui.add_space(2.0);
                ui.label(RichText::new("SDrive").size(20.0).strong().color(p.text));
                ui.label(RichText::new("for Synology Drive").size(11.5).color(p.text2));
            });
        });
        ui.add_space(18.0);
        // Fixed-geometry rows (icon column, label column) painted by hand, like a macOS source
        // list: selection and hover change only the background, never the layout.
        for (page, icon, name) in [
            (Page::Tasks, ph::ARROWS_CLOCKWISE, "Tasks"),
            (Page::Activity, ph::CLOCK_COUNTER_CLOCKWISE, "Activity"),
            (Page::Official, ph::FIRST_AID_KIT, "Official client"),
            (Page::Account, ph::HARD_DRIVES, "NAS connections"),
        ] {
            // The diagnosis reads macOS logs and the Mac client's databases.
            if page == Page::Official && !cfg!(target_os = "macos") {
                continue;
            }
            let sel = self.page == page;
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let bg = if sel {
                p.accent
            } else if resp.hovered() {
                p.separator.gamma_multiply(0.6)
            } else {
                Color32::TRANSPARENT
            };
            ui.painter().rect_filled(rect, CornerRadius::same(7), bg);
            let fg = if sel { Color32::WHITE } else { p.text };
            let icon_fg = if sel { Color32::WHITE } else { p.accent };
            let mid = rect.center().y;
            ui.painter().text(
                egui::pos2(rect.left() + 20.0, mid),
                egui::Align2::CENTER_CENTER,
                icon,
                egui::FontId::proportional(17.0),
                icon_fg,
            );
            ui.painter().text(
                egui::pos2(rect.left() + 40.0, mid),
                egui::Align2::LEFT_CENTER,
                name,
                egui::FontId::proportional(14.0),
                fg,
            );
            if resp.clicked() {
                self.page = page;
            }
            ui.add_space(2.0);
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(10.0);
            ui.label(
                RichText::new("Unofficial; not affiliated with Synology")
                    .size(10.5)
                    .color(p.text2),
            );
            ui.label(
                RichText::new(format!(
                    "v{} · build {}",
                    env!("CARGO_PKG_VERSION"),
                    env!("SDRIVE_BUILD")
                ))
                .size(10.5)
                .color(p.text2),
            );
            let account = self.snap.lock().unwrap().account.clone();
            ui.label(
                RichText::new(
                    account
                        .map(|a| shown_account(&a))
                        .unwrap_or_else(|| "not logged in".into()),
                )
                .size(11.5)
                .color(p.text2),
            );
        });
    }

    fn tasks_page(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Tasks").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(primary(&with_icon(ph::PLUS, "New Task"))).clicked() {
                    self.add = Some(AddForm::new(None));
                }
            });
        });
        ui.add_space(6.0);
        let snap = self.snap.lock().unwrap().clone();
        if snap.account.is_none() {
            card_frame(ui).show(ui, |ui| {
                ui.label(RichText::new("Log in first").strong());
                ui.label("Background syncs use sdrive's own session. Open Account to log in with your DSM user.");
                if ui.button("Go to Account").clicked() {
                    self.page = Page::Account;
                }
            });
            ui.add_space(8.0);
        }
        if snap.tasks.is_empty() && snap.ondemand.is_empty() {
            card_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width() - 2.0);
                ui.label(RichText::new("No tasks yet").strong().size(15.0));
                ui.label(if cfg!(target_os = "macos") {
                    "Sync keeps a folder on this Mac and one on your NAS identical; Backup copies a Mac folder to \
                         the NAS; On-demand shows a NAS folder in Finder and downloads files only when you open them."
                } else {
                    "Sync keeps a folder on this PC and one on your NAS identical; Backup copies a PC folder to \
                         the NAS."
                });
            });
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for t in &snap.tasks {
                let Some(spec) = &t.spec else { continue };
                let (badge, health) = task_state(t);
                let color = match health {
                    Health::Good => p.green,
                    Health::Paused | Health::Busy => p.orange,
                    Health::Problem => p.red,
                };
                if self.focus_task.as_ref() == Some(&spec.local) {
                    self.focus_task = None;
                    let at = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(1.0, 1.0));
                    ui.scroll_to_rect(at, Some(egui::Align::TOP));
                }
                card_frame(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width() - 2.0);
                    ui.horizontal(|ui| {
                        let name = spec
                            .local
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        ui.label(RichText::new(name).size(16.0).strong());
                        if spec.kind == "backup" {
                            egui::Frame::new()
                                .stroke(Stroke::new(1.0, p.accent))
                                .corner_radius(9)
                                .inner_margin(egui::Margin::symmetric(8, 1))
                                .show(ui, |ui| {
                                    ui.spacing_mut().interact_size.y = 0.0;
                                    ui.label(
                                        RichText::new(with_icon(ph::CLOUD_ARROW_UP, "Backup"))
                                            .size(11.5)
                                            .color(p.accent),
                                    );
                                });
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            egui::Frame::new()
                                .fill(color)
                                .corner_radius(10)
                                .inner_margin(egui::Margin::symmetric(10, 3))
                                .show(ui, |ui| {
                                    ui.spacing_mut().interact_size.y = 0.0;
                                    ui.label(RichText::new(badge).color(Color32::WHITE).size(12.0).strong());
                                });
                        });
                    });
                    egui::Grid::new(("grid", &spec.label))
                        .min_row_height(22.0)
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new(os("This Mac")).color(p.text2));
                            ui.horizontal(|ui| {
                                ui.label(tilde(&spec.local));
                                // The path's own action sits next to it, like a link.
                                let link = egui::Button::new(
                                    RichText::new(with_icon(ph::ARROW_SQUARE_OUT, &os("Show in Finder")))
                                        .size(12.5)
                                        .color(p.accent),
                                )
                                .frame(false);
                                if ui.add(link).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    platform::open_path(&spec.local);
                                }
                            });
                            ui.end_row();
                            ui.label(RichText::new("NAS").color(p.text2));
                            ui.label(if spec.nas.is_empty() {
                                synology_drive_rs::paths::display(&spec.remote)
                            } else {
                                format!("{}  ·  {}", spec.nas, synology_drive_rs::paths::display(&spec.remote))
                            });
                            ui.end_row();
                            if spec.kind == "backup" {
                                ui.label(RichText::new("Schedule").color(p.text2));
                                let when = match synology_drive_rs::sync::Schedule::parse(&spec.schedule) {
                                    Ok(synology_drive_rs::sync::Schedule::Hourly) => "Every hour".to_owned(),
                                    Ok(synology_drive_rs::sync::Schedule::Daily { hour, minute }) => {
                                        format!("Every day at {hour:02}:{minute:02}")
                                    }
                                    _ => "On every change".to_owned(),
                                };
                                ui.label(match (spec.schedule.is_empty(), t.next_run) {
                                    (false, Some(n)) if !spec.paused => format!("{when}  ·  next: {}", local_when(n)),
                                    _ => when,
                                });
                                ui.end_row();
                            }
                            let rules = task_rules(spec);
                            if !rules.is_empty() {
                                ui.label(RichText::new("Options").color(p.text2));
                                ui.label(rules);
                                ui.end_row();
                            }
                            // One status line: what the last change did, and how fresh the check is.
                            ui.label(RichText::new("Status").color(p.text2));
                            let result = short_result(&t.last_result);
                            ui.label(format!(
                                "{} file(s)  ·  last change {}{}  ·  checked {}",
                                t.files,
                                ago(t.last_sync),
                                if result == "no changes" || result == "-" {
                                    String::new()
                                } else {
                                    format!(" ({result})")
                                },
                                ago(t.last_check)
                            ))
                            .on_hover_text(t.pid.map(|x| format!("background agent: pid {x}")).unwrap_or_default());
                            ui.end_row();
                        });
                    let blocked = deletes_blocked(&t.last_error);
                    if !t.last_error.is_empty() && blocked.is_none() {
                        if task_state(t).0 == RETRYING {
                            let since = t
                                .error_since
                                .map(|s| format!(" since {}", ago(Some(s))))
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!(
                                    "The connection to the NAS dropped{since}; retrying automatically."
                                ))
                                .color(p.orange),
                            )
                            .on_hover_text(&t.last_error);
                        } else {
                            ui.label(RichText::new(&t.last_error).color(p.red));
                        }
                    }
                    if let Some(n) = blocked {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(os(&format!(
                                    "Safety stop: this sync would delete {n} items, more than {} at once. Check it was \
                                     you; deleted files go to the Drive recycle bin (NAS side) or to .trash in the folder \
                                     (Mac side).",
                                    spec.max_deletes
                                )))
                                .color(p.red),
                            );
                            if ui.button(with_icon(ph::TRASH, &format!("Allow Deleting {n} Items"))).clicked() {
                                let dir = spec.local.join(".sdrive");
                                let r = std::fs::write(
                                    dir.join(synology_drive_rs::sync::APPROVE_DELETES_FILE),
                                    n.to_string(),
                                )
                                .and_then(|_| std::fs::write(dir.join(synology_drive_rs::watch::WAKE_FILE), "approve"));
                                self.toast = Some(match r {
                                    Ok(()) => (format!("Approved; {n} deletions go ahead on the next pass"), false, Instant::now()),
                                    Err(e) => (format!("Could not approve: {e}"), true, Instant::now()),
                                });
                            }
                        });
                    }
                    if needs_login(&t.last_error) {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("The NAS ended this connection's session.").color(p.text2));
                            if ui.button(with_icon(ph::ARROWS_CLOCKWISE, "Log In Again…")).clicked() {
                                let name = if spec.nas.is_empty() {
                                    "default".to_owned()
                                } else {
                                    spec.nas.clone()
                                };
                                let account = self
                                    .snap
                                    .lock()
                                    .unwrap()
                                    .connections
                                    .iter()
                                    .find(|(n, _)| *n == name)
                                    .map(|(_, a)| a.clone())
                                    .unwrap_or_default();
                                let f = &mut self.login;
                                if let Some((u, h)) = account.split_once('@') {
                                    f.user = u.to_owned();
                                    f.host = h.rsplit_once(':').map(|x| x.0).unwrap_or(h).to_owned();
                                }
                                f.name = name;
                                f.password.clear();
                                f.fixed_name = true;
                                f.open = true;
                            }
                        });
                    }
                    let local = spec.local.display().to_string();
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        // Left: what you do often. Right: a "…" menu for the rest, Remove last.
                        if spec.paused {
                            if ui.button(with_icon(ph::PLAY, "Resume")).clicked() {
                                self.act(&ctx, vec!["service".into(), "resume".into(), local.clone()]);
                            }
                        } else {
                            let now_label = if spec.kind == "backup" {
                                "Back Up Now"
                            } else {
                                "Sync Now"
                            };
                            if ui.button(with_icon(ph::ARROWS_CLOCKWISE, now_label)).clicked() {
                                self.act(&ctx, vec!["service".into(), "sync".into(), local.clone()]);
                            }
                            if ui.button(with_icon(ph::PAUSE, "Pause")).clicked() {
                                self.act(&ctx, vec!["service".into(), "pause".into(), local.clone()]);
                            }
                        }
                        if spec.kind == "backup"
                            && ui.button(with_icon(ph::CLOCK_COUNTER_CLOCKWISE, "Restore…")).clicked()
                        {
                            self.restore = Some(RestoreForm {
                                spec: spec.clone(),
                                path: String::new(),
                                elsewhere: false,
                                to: format!(
                                    "{}/Downloads/{} (restored)",
                                    platform::home().display(),
                                    spec.local
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                ),
                                overwrite: false,
                                result: Arc::new(Mutex::new(None)),
                                running: false,
                            });
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.menu_button(RichText::new(ph::DOTS_THREE).size(15.0), |ui| {
                                ui.set_min_width(190.0);
                                if ui.button(with_icon(ph::SLIDERS_HORIZONTAL, "Options…")).clicked() {
                                    self.add = Some(AddForm::new(Some(spec)));
                                    ui.close();
                                }
                                if ui.button(with_icon(ph::FILE_TEXT, "Show Log")).clicked() {
                                    self.activity_label = Some(spec.label.clone());
                                    self.activity_at = None;
                                    self.activity_log = true;
                                    self.page = Page::Activity;
                                    ui.close();
                                }
                                ui.separator();
                                if ui
                                    .button(RichText::new(with_icon(ph::TRASH, "Remove…")).color(p.red))
                                    .clicked()
                                {
                                    self.confirm_remove = Some(spec.clone());
                                    ui.close();
                                }
                            })
                            .response
                            .on_hover_text("More");
                        });
                    });
                    if !t.loaded && !spec.paused {
                        ui.label(
                            RichText::new(
                                "The background agent is not loaded; try Pause then Resume, or reinstall the task.",
                            )
                            .color(p.orange),
                        );
                    }
                });
                ui.add_space(8.0);
            }
            for od in &snap.ondemand {
                let finder = format!(
                    "{}/Library/CloudStorage/SDrive-{}",
                    platform::home().display(),
                    od.name
                );
                card_frame(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width() - 2.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&od.name).size(16.0).strong());
                        egui::Frame::new()
                            .stroke(Stroke::new(1.0, p.accent))
                            .corner_radius(9)
                            .inner_margin(egui::Margin::symmetric(8, 1))
                            .show(ui, |ui| {
                                ui.spacing_mut().interact_size.y = 0.0;
                                ui.label(
                                    RichText::new(with_icon(ph::CLOUD, "On-demand"))
                                        .size(11.5)
                                        .color(p.accent),
                                );
                            });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (badge, color) = if od.running {
                                ("Ready", p.green)
                            } else {
                                ("Not running", p.red)
                            };
                            egui::Frame::new()
                                .fill(color)
                                .corner_radius(10)
                                .inner_margin(egui::Margin::symmetric(10, 3))
                                .show(ui, |ui| {
                                    ui.spacing_mut().interact_size.y = 0.0;
                                    ui.label(RichText::new(badge).color(Color32::WHITE).size(12.0).strong());
                                });
                        });
                    });
                    egui::Grid::new(("od", &od.name))
                        .min_row_height(22.0)
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("In Finder").color(p.text2));
                            ui.horizontal(|ui| {
                                ui.label(format!("Locations › SDrive-{}", od.name));
                                let link = egui::Button::new(
                                    RichText::new(with_icon(ph::ARROW_SQUARE_OUT, &os("Show in Finder")))
                                        .size(12.5)
                                        .color(p.accent),
                                )
                                .frame(false);
                                if ui.add(link).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                    platform::open_path(Path::new(&finder));
                                }
                            });
                            ui.end_row();
                            ui.label(RichText::new("NAS").color(p.text2));
                            ui.label(if od.nas.is_empty() {
                                synology_drive_rs::paths::display(&od.remote)
                            } else {
                                format!("{}  ·  {}", od.nas, synology_drive_rs::paths::display(&od.remote))
                            });
                            ui.end_row();
                            ui.label(RichText::new("Files").color(p.text2));
                            ui.label("Download when opened · right-click › Remove Download frees the space");
                            ui.end_row();
                        });
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.menu_button(RichText::new(ph::DOTS_THREE).size(15.0), |ui| {
                                ui.set_min_width(200.0);
                                if ui
                                    .button(RichText::new(with_icon(ph::TRASH, "Remove from Finder")).color(p.red))
                                    .on_hover_text("Nothing is deleted on the NAS")
                                    .clicked()
                                {
                                    self.act(&ctx, vec!["ondemand".into(), "disable".into(), od.name.clone()]);
                                    ui.close();
                                }
                            });
                        });
                    });
                });
                ui.add_space(8.0);
            }
        });
    }

    fn activity_page(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.lock().unwrap().clone();
        let p = pal(ui);
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Activity").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.selectable_value(&mut self.activity_log, true, "Technical log");
                ui.selectable_value(&mut self.activity_log, false, "Recent changes");
            });
        });
        if snap.tasks.is_empty() {
            ui.label("No sync tasks.");
            return;
        }
        let specs: Vec<&ServiceSpec> = snap.tasks.iter().filter_map(|t| t.spec.as_ref()).collect();
        let name_of = |label: &str| -> String {
            if label.is_empty() {
                return "All tasks".into();
            }
            specs
                .iter()
                .find(|s| s.label == label)
                .map(|s| {
                    format!(
                        "{}  ↔  {}",
                        tilde(&s.local),
                        synology_drive_rs::paths::display(&s.remote)
                    )
                })
                .unwrap_or_default()
        };
        if self.activity_log && self.activity_label.as_deref().is_none_or(str::is_empty) {
            self.activity_label = specs.first().map(|s| s.label.clone());
        }
        let current = self.activity_label.clone().unwrap_or_default();
        egui::ComboBox::from_id_salt("activity_task")
            .width(520.0)
            .selected_text(name_of(&current))
            .show_ui(ui, |ui| {
                if !self.activity_log && ui.selectable_label(current.is_empty(), name_of("")).clicked() {
                    self.activity_label = Some(String::new());
                }
                for s in &specs {
                    if ui.selectable_label(s.label == current, name_of(&s.label)).clicked() {
                        self.activity_label = Some(s.label.clone());
                        self.activity_at = None;
                    }
                }
            });
        ui.add_space(6.0);
        if self.activity_log {
            if self.activity_at.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                self.activity_text = service::tail_log(&current, 300).unwrap_or_else(|e| format!("{e:#}"));
                self.activity_at = Some(Instant::now());
            }
            card_frame(ui).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(&self.activity_text).monospace().size(12.0)).wrap());
                    });
            });
            return;
        }
        // Recent changes, newest first, across the selected task(s).
        // (task, change, where to show it now: after later renames, else its nearest folder)
        let mut changes: Vec<(&ServiceSpec, &synology_drive_rs::recent::Change, Option<PathBuf>)> = snap
            .tasks
            .iter()
            .filter_map(|t| t.spec.as_ref().map(|s| (s, &t.recent)))
            .filter(|(s, _)| current.is_empty() || s.label == current)
            .flat_map(|(s, r)| {
                r.iter()
                    .enumerate()
                    .map(move |(i, c)| (s, c, synology_drive_rs::recent::locate(r, i)))
            })
            .collect();
        changes.sort_by_key(|(_, c, _)| std::cmp::Reverse(c.ts));
        card_frame(ui).show(ui, |ui| {
            ui.set_width(ui.available_width() - 2.0);
            if changes.is_empty() {
                ui.label(RichText::new("Nothing synced yet. Changed files will be listed here.").color(p.text2));
                return;
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for (i, (spec, c, found)) in changes.iter().enumerate() {
                    use synology_drive_rs::recent::Kind;
                    if i > 0 {
                        ui.separator();
                    }
                    let color = match c.kind {
                        Kind::Conflict => p.orange,
                        Kind::Trashed | Kind::RemovedOnNas => p.red,
                        Kind::Downloaded | Kind::MovedHere | Kind::FolderCreatedHere => p.accent,
                        _ => p.green,
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(c.kind.arrow()).size(18.0).color(color));
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(c.name()).strong());
                                ui.label(RichText::new(c.kind.label()).color(color).size(12.0));
                            });
                            let task = spec
                                .local
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let mut where_ = if c.folder().is_empty() {
                                task
                            } else {
                                format!("{task}/{}", c.folder())
                            };
                            if let Some(f) = &c.from {
                                where_ = format!("{where_}  ·  was {f}");
                            }
                            if !c.detail.is_empty() {
                                where_ = format!("{where_}  ·  {}", c.detail);
                            }
                            ui.label(RichText::new(where_).size(12.0).color(p.text2));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(path) = found
                                && ui
                                    .button(with_icon(ph::ARROW_SQUARE_OUT, &os("Show in Finder")))
                                    .clicked()
                            {
                                platform::reveal(path);
                            }
                            ui.label(RichText::new(ago(Some(c.ts))).size(12.0).color(p.text2));
                        });
                    });
                }
            });
        });
    }

    fn official_page(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        let ctx = ui.ctx().clone();
        ui.heading(RichText::new("Official Synology Drive Client").strong());
        ui.label(
            RichText::new(
                "Compares what the official client has applied with the NAS's change journal, and checks whether macOS \
             blocks its File Provider extension. Read-only: it reads a copy of the official client's database.",
            )
            .color(p.text2),
        );
        ui.add_space(6.0);
        if self.official_running && self.official.lock().unwrap().is_some() {
            self.official_running = false;
        }
        ui.horizontal(|ui| {
            let label = if self.official_running {
                "Checking… (about 5 s)"
            } else {
                "Check now"
            };
            if ui.add_enabled(!self.official_running, primary(label)).clicked() {
                self.official_running = true;
                spawn_cli(vec!["status".into()], None, self.official.clone(), ctx.clone());
            }
            if let Some(Ok(text)) = self.official.lock().unwrap().as_ref()
                && ui
                    .button("Copy report")
                    .on_hover_text("Contains your NAS user and name: review before posting it anywhere.")
                    .clicked()
            {
                ctx.copy_text(text.clone());
                self.toast = Some(("Report copied".into(), false, Instant::now()));
            }
        });
        ui.add_space(6.0);
        let res = self.official.lock().unwrap().clone();
        if let Some(r) = res {
            let (text, bad) = match r {
                Ok(t) => {
                    let bad = t.contains("PROBLEM") || t.contains("NOT syncing") || t.contains("NOT up to date");
                    (t, bad)
                }
                Err(e) => (e, true),
            };
            egui::Frame::new()
                .fill(if bad { p.red } else { p.green })
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(if bad {
                            "The official client is not fully in sync (details below)"
                        } else {
                            "The official client is up to date with the NAS"
                        })
                        .color(Color32::WHITE)
                        .strong(),
                    );
                });
            ui.add_space(6.0);
            card_frame(ui).show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(text).monospace().size(12.0)).wrap());
                });
            });
        }
    }

    fn account_page(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.heading(RichText::new("NAS connections").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(primary(&with_icon(ph::PLUS, "Add NAS…"))).clicked() {
                    let f = &mut self.login;
                    f.name = String::new();
                    f.host = String::new();
                    f.password.clear();
                    f.otp.clear();
                    f.trust_cert = false;
                    f.fixed_name = false;
                    f.open = true;
                }
            });
        });
        ui.label(
            RichText::new(
                "One login per NAS (or per account). Each sync task uses one connection, so tasks can sync with different NASes.",
            )
            .color(p.text2),
        );
        ui.add_space(6.0);
        let connections = self.snap.lock().unwrap().connections.clone();
        if !connections.is_empty() {
            card_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width().min(640.0));
                for (i, (name, account)) in connections.iter().enumerate() {
                    if i > 0 {
                        ui.separator();
                    }
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(ph::HARD_DRIVES).size(18.0).color(p.accent));
                        ui.vertical(|ui| {
                            ui.label(RichText::new(name).strong());
                            ui.label(RichText::new(shown_account(account)).size(12.0).color(p.text2));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(with_icon(ph::SIGN_OUT, "Log Out")).clicked() {
                                self.act(&ctx, vec!["--nas".into(), name.clone(), "logout".into()]);
                            }
                            if ui.button(with_icon(ph::ARROWS_CLOCKWISE, "Log In Again…")).clicked() {
                                let f = &mut self.login;
                                f.name = name.clone();
                                if let Some((u, h)) = account.split_once('@') {
                                    f.user = u.to_owned();
                                    f.host = h.rsplit_once(':').map(|x| x.0).unwrap_or(h).to_owned();
                                }
                                f.password.clear();
                                f.fixed_name = true;
                                f.open = true;
                            }
                        });
                    });
                }
                ui.label(
                    RichText::new(os("Session tokens are in your Keychain; passwords are never stored."))
                        .size(11.5)
                        .color(p.text2),
                );
            });
            ui.add_space(10.0);
        }
        if connections.is_empty() {
            card_frame(ui).show(ui, |ui| {
                ui.set_width(ui.available_width().min(640.0));
                ui.label(RichText::new("No NAS yet").strong());
                ui.label("Add your NAS with Add NAS… (address, IP or QuickConnect ID, and your DSM user).");
            });
        }
    }

    fn login_dialog(&mut self, ctx: &egui::Context) {
        if !self.login.open {
            return;
        }
        let connections = self.snap.lock().unwrap().connections.clone();
        let mut close = false;
        let m = egui::Modal::new(egui::Id::unique("login"))
            .frame(
                egui::Frame::popup(&ctx.global_style())
                    .inner_margin(egui::Margin::same(20))
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(520.0);
                let ctx = ui.ctx().clone();
                let f = &mut self.login;
                let exists = connections.iter().any(|c| c.0 == f.name.trim());
                ui.heading(if f.fixed_name {
                    format!("Log in again to {}", f.name)
                } else {
                    "Add a NAS connection".to_owned()
                });
                if !f.fixed_name && exists {
                    ui.label(
                        RichText::new(format!(
                            "A connection named {:?} exists: logging in replaces it.",
                            f.name.trim()
                        ))
                        .color(p.orange),
                    );
                }
                ui.add_space(4.0);
                egui::Grid::new("login")
                    .min_row_height(22.0)
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Connection name");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.name)
                                .hint_text("e.g. home, office")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                        ui.label("NAS address");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.host)
                                .hint_text("IP, host name or QuickConnect ID")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                        ui.label("DSM user");
                        ui.add(egui::TextEdit::singleline(&mut f.user).desired_width(280.0));
                        ui.end_row();
                        ui.label("Password");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.password)
                                .password(true)
                                .desired_width(280.0),
                        );
                        ui.end_row();
                        ui.label("2-factor code");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.otp)
                                .hint_text("only if your account uses one")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    });
                ui.checkbox(
                    &mut f.trust_cert,
                    "Trust this NAS's certificate (needed if the official client never connected to it)",
                );
                if f.running
                    && let Some(r) = f.result.lock().unwrap().clone()
                {
                    f.running = false;
                    f.password.clear();
                    if r.is_ok() {
                        f.just_done = true;
                    }
                    self.toast = Some(match r {
                        Ok(_) => ("Logged in".into(), false, Instant::now()),
                        Err(e) => (e, true, Instant::now()),
                    });
                }
                let label = if f.running { "Logging in…" } else { "Log In" };
                let ready =
                    !f.running && !f.password.is_empty() && !f.name.trim().is_empty() && !f.host.trim().is_empty();
                if ui.add_enabled(ready, primary(&with_icon(ph::SIGN_IN, label))).clicked() {
                    let mut args = vec![
                        "--nas".into(),
                        f.name.trim().to_owned(),
                        "login".into(),
                        "--host".into(),
                        f.host.trim().to_owned(),
                        "--user".into(),
                        f.user.trim().to_owned(),
                        "--password-stdin".into(),
                    ];
                    if !f.otp.trim().is_empty() {
                        args.extend(["--otp".into(), f.otp.trim().to_owned()]);
                    }
                    if f.trust_cert {
                        args.push("--accept-cert".into());
                    }
                    f.running = true;
                    spawn_cli(
                        args,
                        Some(std::mem::take(&mut f.password)),
                        f.result.clone(),
                        ctx.clone(),
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
                if f.just_done {
                    f.just_done = false;
                    close = true;
                }
            });
        if close || (m.should_close() && !self.login.running) {
            self.login.open = false;
        }
    }

    fn add_dialog(&mut self, ctx: &egui::Context) {
        let connections = self.snap.lock().unwrap().connections.clone();
        let Some(f) = &mut self.add else { return };
        let mut close = false;
        // Folder list from the NAS (for selective sync).
        if f.listing_running
            && let Some(r) = f.listing.lock().unwrap().take()
        {
            f.listing_running = false;
            f.folders = Some(r.and_then(|text| {
                let v: serde_json::Value =
                    serde_json::from_str(text.trim()).map_err(|e| format!("unexpected listing: {e}"))?;
                Ok(v.as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|e| e["file_type"] == "dir")
                            .filter_map(|e| e["name"].as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default())
            }));
        }
        if !f.editing {
            f.start_browser(ctx);
        }
        let m = egui::Modal::new(egui::Id::unique("add_task"))
            .frame(egui::Frame::popup(&ctx.global_style()).inner_margin(egui::Margin::same(20)).corner_radius(12))
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(600.0);
                ui.heading(match (f.editing, f.backup) {
                    (true, true) => "Backup options",
                    (true, false) => "Sync task options",
                    (false, _) => "New task",
                });
                ui.add_enabled_ui(!f.editing, |ui| {
                    ui.horizontal(|ui| {
                        let mut kind = if f.ondemand { 2 } else if f.backup { 1 } else { 0 };
                        ui.selectable_value(&mut kind, 0, with_icon(ph::ARROWS_CLOCKWISE, "Sync"));
                        ui.selectable_value(&mut kind, 1, with_icon(ph::CLOUD_ARROW_UP, "Backup"));
                        if cfg!(target_os = "macos") {
                            ui.selectable_value(&mut kind, 2, with_icon(ph::CLOUD, "On-demand"));
                        }
                        f.backup = kind == 1;
                        f.ondemand = kind == 2;
                    });
                });
                ui.label(
                    RichText::new(os(if f.ondemand {
                        "On-demand: a NAS folder appears in Finder (Locations). Files take no space until you open \
                         them; right-click › Remove Download frees it again. Changes you make there go to the NAS."
                    } else if f.backup {
                        "Backup: copies this Mac's folder to the NAS. Files you delete or change here stay on the NAS \
                         (older versions in Drive's version history); nothing is ever deleted on either side. \
                         Get files back with Restore."
                    } else {
                        "Sync: keeps a folder on this Mac and a folder on the NAS identical, both ways, in the background."
                    }))
                    .color(p.text2),
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical().max_height(ctx.content_rect().height() - 220.0).show(ui, |ui| {
                if f.ondemand {
                    egui::Grid::new("od_grid").min_row_height(22.0).num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        if connections.len() > 1 {
                            ui.label("NAS connection");
                            let shown = if f.nas.is_empty() { profile::DEFAULT.to_owned() } else { f.nas.clone() };
                            egui::ComboBox::from_id_salt("od_nas").width(330.0).selected_text(&shown).show_ui(ui, |ui| {
                                for (name, account) in &connections {
                                    if ui.selectable_label(shown == *name, format!("{name}  ·  {account}")).clicked() {
                                        f.nas = if name == profile::DEFAULT { String::new() } else { name.clone() };
                                    }
                                }
                            });
                            ui.end_row();
                        }
                        ui.label("Folder on the NAS");
                        f.remote_field(ui);
                        ui.end_row();
                        ui.label("Name in Finder");
                        if f.od_name.is_empty() {
                            f.od_name = browse::od_name(&f.remote);
                        }
                        ui.add(egui::TextEdit::singleline(&mut f.od_name).hint_text("letters, digits, - or _").desired_width(200.0));
                        ui.end_row();
                    });
                    ui.label(RichText::new("Needs macOS 15+. The first time, macOS asks you to switch on \"SDrive\" under \
                        System Settings › General › Login Items & Extensions › File Providers.").size(11.5).color(p.text2));
                    return;
                }
                egui::Grid::new("add_grid").min_row_height(22.0).num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label(os("Folder on this Mac"));
                    ui.add_enabled_ui(!f.editing, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut f.local).desired_width(330.0));
                            if ui.button("Choose…").clicked()
                                && let Some(d) = rfd::FileDialog::new().set_title("Folder to sync").pick_folder()
                            {
                                f.local = d.display().to_string();
                            }
                        });
                    });
                    ui.end_row();
                    if connections.len() > 1 || (!f.nas.is_empty() && f.nas != profile::DEFAULT) {
                        ui.label("NAS connection");
                        let shown = if f.nas.is_empty() { profile::DEFAULT.to_owned() } else { f.nas.clone() };
                        ui.add_enabled_ui(!f.editing, |ui| {
                            egui::ComboBox::from_id_salt("nas").width(330.0).selected_text(&shown).show_ui(ui, |ui| {
                                for (name, account) in &connections {
                                    if ui.selectable_label(shown == *name, format!("{name}  ·  {account}")).clicked() {
                                        f.nas = if name == profile::DEFAULT { String::new() } else { name.clone() };
                                        f.folders = None;
                                    }
                                }
                            });
                        });
                        ui.end_row();
                    }
                    ui.label("Folder on the NAS");
                    f.remote_field(ui);
                    ui.end_row();
                    if f.backup {
                        ui.label("When");
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt("when").width(200.0).selected_text(match f.when {
                                When::Continuous => "On every change",
                                When::Hourly => "Every hour",
                                When::Daily => "Every day at",
                            }).show_ui(ui, |ui| {
                                ui.selectable_value(&mut f.when, When::Continuous, "On every change");
                                ui.selectable_value(&mut f.when, When::Hourly, "Every hour");
                                ui.selectable_value(&mut f.when, When::Daily, "Every day at");
                            });
                            if f.when == When::Daily {
                                ui.add(egui::TextEdit::singleline(&mut f.daily_at).hint_text("HH:MM").desired_width(70.0));
                            }
                        });
                        ui.end_row();
                    }
                    if !f.backup {
                    ui.label("Sync direction");
                    egui::ComboBox::from_id_salt("direction").width(330.0).selected_text(direction_label(f.direction)).show_ui(ui, |ui| {
                        for d in [Direction::TwoWay, Direction::DownloadOnly, Direction::UploadOnly] {
                            ui.selectable_value(&mut f.direction, d, direction_label(d));
                        }
                    });
                    ui.end_row();
                    ui.label("If both sides change a file");
                    egui::ComboBox::from_id_salt("conflict").width(330.0).selected_text(f.conflict.label()).show_ui(ui, |ui| {
                        for c in [Conflict::KeepBoth, Conflict::Newer, Conflict::Server, Conflict::Local] {
                            ui.selectable_value(&mut f.conflict, c, c.label());
                        }
                    });
                    ui.end_row();
                    }
                    ui.label("Skip files larger than");
                    ui.add(egui::TextEdit::singleline(&mut f.max_size).hint_text("no limit (e.g. 500M, 2G)").desired_width(160.0));
                    ui.end_row();
                });
                ui.add_space(6.0);
                ui.label(RichText::new("Folders to sync").strong());
                match &f.folders {
                    None => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("All folders are synced.").color(p.text2));
                            let label = if f.listing_running { "Loading…" } else { "Choose folders…" };
                            if ui.add_enabled(!f.listing_running && !f.remote.trim().is_empty(), egui::Button::new(label)).clicked() {
                                f.listing_running = true;
                                let mut args = f.nas_args();
                                args.extend(["--json".into(), "ls".into(), f.remote.trim().to_owned()]);
                                spawn_cli(
                                    args,
                                    None,
                                    f.listing.clone(),
                                    ctx.clone(),
                                );
                            }
                        });
                        if !f.unchecked.is_empty() {
                            ui.label(format!("Left out: {}", f.unchecked.iter().cloned().collect::<Vec<_>>().join(", ")));
                        }
                    }
                    Some(Err(e)) => {
                        ui.label(RichText::new(format!("cannot list the NAS folder: {e}")).color(p.red));
                    }
                    Some(Ok(names)) if names.is_empty() => {
                        ui.label(RichText::new("The NAS folder has no subfolders (yet).").color(p.text2));
                    }
                    Some(Ok(names)) => {
                        egui::Frame::new().fill(p.content).corner_radius(8).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                            egui::ScrollArea::vertical().id_salt("folders").max_height(160.0).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                for n in names {
                                    let mut on = !f.unchecked.contains(n);
                                    if ui.checkbox(&mut on, with_icon(ph::FOLDER, n)).changed() {
                                        if on {
                                            f.unchecked.remove(n);
                                        } else {
                                            f.unchecked.insert(n.clone());
                                        }
                                    }
                                }
                            });
                        });
                        ui.label(RichText::new("Files directly in the folder are always synced. Unticking a folder leaves it alone on both sides; nothing is deleted.").size(11.5).color(p.text2));
                    }
                }
                ui.add_space(4.0);
                ui.label("Also skip (one per line: a name like *.mov or node_modules, or a path like /Photos/2019)");
                ui.add(egui::TextEdit::multiline(&mut f.patterns).desired_rows(2).desired_width(f32::INFINITY));
                ui.add_space(4.0);
                if !f.backup {
                    ui.checkbox(&mut f.keep_on_nas, os("Keep files on the NAS when I delete them on this Mac"));
                }
                if !f.editing {
                    ui.checkbox(&mut f.merge_existing, os("The Mac folder already contains files (merge them; the first sync never deletes)"));
                }
                ui.checkbox(&mut f.outside_test_root, "Allow a folder outside ~/SynologyDriveTest");
                ui.label(RichText::new(
                    "sdrive only writes inside the NAS folder you choose here. Deletions go to the local .trash folder or the \
                     Drive recycle bin, and a run that would delete more than 20 items is refused.",
                ).size(11.5).color(p.text2));
                });
                ui.add_space(8.0);
                if f.running && let Some(r) = f.result.lock().unwrap().clone() {
                    f.running = false;
                    if r.is_ok() {
                        close = true;
                    }
                }
                if let Some(Err(e)) = f.result.lock().unwrap().as_ref() {
                    ui.label(RichText::new(e).color(p.red));
                }
                ui.horizontal(|ui| {
                    let ok = (f.ondemand || !f.local.trim().is_empty())
                        && !f.remote.trim().is_empty()
                        && (!f.ondemand || profile::check_name(f.od_name.trim()).is_ok())
                        && !f.running;
                    let verb = if f.editing { "Save" } else { "Create" };
                    if ui.add_enabled(ok, primary(if f.running { "Checking and starting…" } else { verb })).clicked() {
                        if f.ondemand {
                            let remote = f.remote.trim().trim_end_matches('/').to_owned();
                            let mut args = f.nas_args();
                            args.extend([
                                "--write-root".into(),
                                remote.clone(),
                                "ondemand".into(),
                                "enable".into(),
                                f.od_name.trim().to_owned(),
                                remote,
                            ]);
                            f.running = true;
                            spawn_cli(args, None, f.result.clone(), ctx.clone());
                        } else {
                        match f.filter_args() {
                            Err(e) => *f.result.lock().unwrap() = Some(Err(e)),
                            Ok(filters) => {
                                let remote = f.remote.trim().trim_end_matches('/').to_owned();
                                let mut args = f.nas_args();
                                args.extend([
                                    "--write-root".into(),
                                    remote.clone(),
                                    "service".into(),
                                    "install".into(),
                                    f.local.trim().to_owned(),
                                    remote,
                                    "--conflict".into(),
                                    f.conflict.arg().into(),
                                ]);
                                if f.merge_existing {
                                    args.push("--init-existing".into());
                                }
                                if f.outside_test_root {
                                    args.push("--allow-any-dest".into());
                                }
                                args.extend(filters);
                                f.running = true;
                                spawn_cli(args, None, f.result.clone(), ctx.clone());
                            }
                        }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        // Drawn after the form, so on top of it.
        let mut in_browser = false;
        if let Some(Ok(b)) = &mut f.browser {
            in_browser = b.open;
            if let Some(path) = b.window(ctx) {
                let before = std::mem::replace(&mut f.remote, path);
                f.remote_changed(&before);
            }
        }
        if close || (m.should_close() && !f.running && !in_browser) {
            if f.result.lock().unwrap().as_ref().is_some_and(Result::is_ok) {
                let msg = if f.editing {
                    "Options saved; the task restarted"
                } else if f.ondemand {
                    "On-demand folder added: see Locations in Finder"
                } else {
                    "Task created and started"
                };
                self.toast = Some((msg.into(), false, Instant::now()));
            }
            self.add = None;
        }
    }

    fn restore_dialog(&mut self, ctx: &egui::Context) {
        let Some(f) = &mut self.restore else { return };
        let mut close = false;
        let m = egui::Modal::new(egui::Id::unique("restore"))
            .frame(
                egui::Frame::popup(&ctx.global_style())
                    .inner_margin(egui::Margin::same(20))
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(560.0);
                ui.heading("Restore from the NAS");
                ui.label(
                    RichText::new(format!(
                        "Copies files back from {} on the NAS. Nothing on the NAS changes.",
                        synology_drive_rs::paths::display(&f.spec.remote)
                    ))
                    .color(p.text2),
                );
                ui.add_space(8.0);
                egui::Grid::new("restore_grid")
                    .min_row_height(22.0)
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("What");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.path)
                                .hint_text("everything, or a file/folder like docs/report.txt")
                                .desired_width(360.0),
                        );
                        ui.end_row();
                        ui.label("Where");
                        ui.vertical(|ui| {
                            ui.radio_value(&mut f.elsewhere, false, format!("Back into {}", tilde(&f.spec.local)));
                            ui.radio_value(&mut f.elsewhere, true, "Into another folder");
                            if f.elsewhere {
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut f.to).desired_width(280.0));
                                    if ui.button("Choose…").clicked()
                                        && let Some(d) = rfd::FileDialog::new().set_title("Restore into").pick_folder()
                                    {
                                        f.to = d.display().to_string();
                                    }
                                });
                            }
                        });
                        ui.end_row();
                    });
                ui.checkbox(
                    &mut f.overwrite,
                    "Replace files that already exist (default: keep them, restore only what is missing)",
                );
                ui.add_space(8.0);
                if f.running
                    && let Some(r) = f.result.lock().unwrap().clone()
                {
                    f.running = false;
                    if r.is_ok() {
                        close = true;
                    }
                }
                if let Some(Err(e)) = f.result.lock().unwrap().as_ref() {
                    ui.label(RichText::new(e).color(p.red));
                }
                ui.horizontal(|ui| {
                    let label = if f.running { "Restoring…" } else { "Restore" };
                    if ui
                        .add_enabled(!f.running, primary(&with_icon(ph::CLOCK_COUNTER_CLOCKWISE, label)))
                        .clicked()
                    {
                        let mut args = vec!["restore".into(), f.spec.local.display().to_string()];
                        if !f.path.trim().is_empty() {
                            args.push(f.path.trim().to_owned());
                        }
                        if f.elsewhere {
                            args.extend(["--to".into(), f.to.trim().to_owned()]);
                        }
                        if f.overwrite {
                            args.push("--overwrite".into());
                        }
                        f.running = true;
                        spawn_cli(args, None, f.result.clone(), ctx.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close || (m.should_close() && !f.running) {
            if let Some(Ok(t)) = f.result.lock().unwrap().as_ref() {
                let last = t.lines().last().unwrap_or("Restored").to_owned();
                self.toast = Some((last, false, Instant::now()));
            }
            self.restore = None;
        }
    }

    fn remove_dialog(&mut self, ctx: &egui::Context) {
        let Some(spec) = self.confirm_remove.clone() else {
            return;
        };
        let mut close = false;
        egui::Modal::new(egui::Id::unique("remove_task"))
            .frame(
                egui::Frame::popup(&ctx.global_style())
                    .inner_margin(egui::Margin::same(20))
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.heading("Remove sync task?");
                ui.label(format!(
                    "The background sync between {} and {} stops. Files stay where they are, here and on the NAS.",
                    spec.local.display(),
                    synology_drive_rs::paths::display(&spec.remote)
                ));
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(RichText::new("Remove").color(Color32::WHITE)).fill(LIGHT.red))
                        .clicked()
                    {
                        self.act(
                            ctx,
                            vec!["service".into(), "uninstall".into(), spec.local.display().to_string()],
                        );
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.confirm_remove = None;
        }
    }
}

impl App {
    fn tray_action(&mut self, ctx: &egui::Context, a: tray::TrayAction) {
        use tray::TrayAction as T;
        let specs: Vec<ServiceSpec> = self
            .snap
            .lock()
            .unwrap()
            .tasks
            .iter()
            .filter_map(|t| t.spec.clone())
            .collect();
        let each = |verb: &str, want_paused: bool| -> Vec<Vec<String>> {
            specs
                .iter()
                .filter(|s| s.paused == want_paused)
                .map(|s| vec!["service".into(), verb.into(), s.local.display().to_string()])
                .collect()
        };
        let runs = match a {
            T::Open => {
                self.shown = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                Vec::new()
            }
            T::SyncAll => each("sync", false),
            T::PauseAll => each("pause", false),
            T::ResumeAll => each("resume", true),
            T::ShowTask(local) => {
                self.page = Page::Tasks;
                self.focus_task = Some(local);
                self.shown = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                Vec::new()
            }
            T::OpenFolder(p) => {
                platform::open_path(&p);
                Vec::new()
            }
            T::Reveal(p) => {
                platform::reveal(&p);
                Vec::new()
            }
            T::Activity => {
                self.page = Page::Activity;
                self.activity_log = false;
                self.activity_label = Some(String::new());
                self.shown = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                Vec::new()
            }
            T::Quit => {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                Vec::new()
            }
        };
        if !runs.is_empty() {
            let slot = self.action.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut last = Ok(String::new());
                for args in runs {
                    last = run_cli(&args, None);
                }
                *slot.lock().unwrap() = Some(last);
                ctx.request_repaint();
            });
        }
    }
}

impl eframe::App for App {
    /// Runs before every frame and, while the window is hidden, on each repaint request (the
    /// 2 s refresh and menu clicks), so the menu-bar icon stays live with no window open.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_os = "macos")]
        if reopen::take() {
            self.shown = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        #[cfg(not(target_os = "macos"))]
        if std::fs::remove_file(show_request()).is_ok() {
            self.shown = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.take_finder_requests(ctx);
        let Some(t) = self.tray.as_mut() else { return };
        let snap = self.snap.lock().unwrap().clone();
        t.update(&snap);
        for a in t.poll() {
            self.tray_action(ctx, a);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Closing the window keeps the app in the menu bar; "Quit" in its menu really quits.
        if self.tray.is_some() && !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.shown = false;
        }
        // A Dock icon and Cmd-Tab entry while the window is open, like a normal app; menu bar
        // only once it is closed. Frames keep running while hidden, so follow our own flag
        // rather than "no close request this frame".
        if self.hide_at_start {
            // eframe shows the window after its first frame whatever `with_visible` said.
            self.hide_at_start = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        set_dock_icon(self.shown);
        #[cfg(target_os = "macos")]
        {
            about::install();
            reopen::install(&ctx);
        }
        ctx.request_repaint_after(Duration::from_secs(2));
        if let Some(r) = self.action.lock().unwrap().take() {
            self.toast = Some(match r {
                Ok(t) => (t.lines().last().unwrap_or("Done").to_owned(), false, Instant::now()),
                Err(e) => (e, true, Instant::now()),
            });
        }
        let p = pal(ui);
        egui::Panel::left("nav")
            .frame(
                egui::Frame::new()
                    .fill(p.chrome)
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .resizable(false)
            .default_size(196.0)
            .show(ui, |ui| self.sidebar(ui));
        if let Some((msg, err, at)) = self.toast.clone() {
            if at.elapsed() > Duration::from_secs(6) {
                self.toast = None;
            } else {
                egui::Panel::bottom("toast")
                    .frame(
                        egui::Frame::new()
                            .fill(if err { p.red } else { p.accent })
                            .inner_margin(egui::Margin::symmetric(14, 8)),
                    )
                    .show(ui, |ui| {
                        ui.label(RichText::new(msg).color(Color32::WHITE));
                    });
            }
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.content).inner_margin(egui::Margin::same(20)))
            .show(ui, |ui| match self.page {
                Page::Tasks => self.tasks_page(ui),
                Page::Activity => self.activity_page(ui),
                Page::Official => self.official_page(ui),
                Page::Account => self.account_page(ui),
            });
        self.add_dialog(&ctx);
        self.remove_dialog(&ctx);
        self.restore_dialog(&ctx);
        self.login_dialog(&ctx);
        self.link_dialog(&ctx);
        self.versions_dialog(&ctx);
    }
}

/// Left by a second launch: the running app shows its window (macOS does this by itself).
#[cfg(not(target_os = "macos"))]
fn show_request() -> PathBuf {
    profile::config_dir().join("show-window")
}

/// Only one app per user. `None`: another one runs and was asked to show itself.
#[cfg(not(target_os = "macos"))]
fn only_instance(hidden: bool) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(profile::config_dir());
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(profile::config_dir().join("ui.lock"))
        .ok()?;
    if f.try_lock().is_ok() {
        let _ = std::fs::remove_file(show_request());
        return Some(f);
    }
    if !hidden {
        let _ = std::fs::write(show_request(), "");
    }
    None
}

fn main() {
    // `--hidden` (the login item): start in the menu bar only, like other sync apps.
    let hidden = std::env::args().any(|a| a == "--hidden");
    #[cfg(not(target_os = "macos"))]
    let Some(_only) = only_instance(hidden) else { return };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SDrive")
            .with_visible(!hidden)
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([760.0, 480.0])
            .with_icon(Arc::new(
                eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon_256.png")).unwrap_or_default(),
            )),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("SDrive", options, Box::new(|cc| Ok(Box::new(App::new(cc))))) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_drops_retry_before_they_are_a_problem() {
        let spec = ServiceSpec::default();
        let t = |err: &str, since: Option<u64>| TaskView {
            spec: Some(spec.clone()),
            running: true,
            last_error: err.into(),
            error_since: since,
            ..Default::default()
        };
        let drop =
            "2026-12-14 17:15 UTC action 'pull_event' failed: I/O error: Can't assign requested address (os error 49)";
        assert_eq!(task_state(&t(drop, Some(now() - 60))), (RETRYING, Health::Busy));
        assert_eq!(task_state(&t(drop, Some(now() - 3600))).1, Health::Problem);
        assert_eq!(
            task_state(&t("upload failed: permission denied (0x1234)", Some(now()))).1,
            Health::Problem
        );
        assert!(is_network_error(
            "peer closed connection without sending TLS close_notify"
        ));
        assert!(!is_network_error("would delete 25 items"));
    }

    #[test]
    fn results_are_shortened() {
        assert_eq!(short_result(""), "-");
        assert_eq!(
            short_result(
                "0 down, 0 up, 0 renamed, 0 folders created, 0 trashed locally, 0 removed on NAS, 0 conflict(s), 0 failed"
            ),
            "no changes"
        );
        assert_eq!(
            short_result(
                "1 down, 0 up, 2 renamed, 0 folders created, 0 trashed locally, 0 removed on NAS, 0 conflict(s), 0 failed"
            ),
            "1 down, 2 renamed"
        );
    }
}
