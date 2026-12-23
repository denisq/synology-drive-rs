//! Background service: one agent per sync pair that runs `sdrive sync LOCAL REMOTE --watch`.
//!
//! macOS: a launchd user agent in `~/Library/LaunchAgents/<label>.plist`, logs in
//! `~/Library/Logs/sdrive/<label>.log`, started with `launchctl bootstrap gui/<uid>`.
//! Linux: a systemd user unit in `~/.config/systemd/user/<label>.service` (logs in the journal).
//! A small registry (`~/.config/synology-drive-rs/services.json`) remembers what was installed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const LABEL_PREFIX: &str = "io.github.denisq.sdrive.";
/// Bundle id of the small app wrapper the macOS agent runs from (Local Network permission).
pub const BUNDLE_ID: &str = "io.github.denisq.sdrive";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceSpec {
    pub label: String,
    pub local: PathBuf,
    pub remote: String,
    pub interval: u64,
    pub conflict: String,
    pub max_deletes: usize,
    pub write_roots: Vec<String>,
    pub binary: PathBuf,
    /// Pass `--allow-any-dest` (local folder outside ~/SynologyDriveTest).
    #[serde(default)]
    pub allow_any_dest: bool,
    /// Pass `--init-existing` (first sync of a folder that already holds files).
    #[serde(default)]
    pub init_existing: bool,
    /// Stopped by `sdrive service pause` (agent unloaded, plist parked).
    #[serde(default)]
    pub paused: bool,
    /// Selective sync: `--exclude` values.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// `--max-size` in bytes.
    #[serde(default)]
    pub max_size: Option<u64>,
    /// `--direction` (empty: two-way).
    #[serde(default)]
    pub direction: String,
    /// `--keep-on-nas`.
    #[serde(default)]
    pub keep_on_nas: bool,
    /// NAS connection (`--nas`); empty: the default one.
    #[serde(default)]
    pub nas: String,
    /// "backup" (`--backup`) or empty for a sync.
    #[serde(default)]
    pub kind: String,
    /// `--schedule` (empty: continuous).
    #[serde(default)]
    pub schedule: String,
}

fn home() -> PathBuf {
    crate::platform::home()
}

/// Stable, readable label: prefix + folder name + 8 hex chars of the full path.
pub fn label_for(local: &Path) -> String {
    let name: String = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let h = crate::mirror::md4_hex(local.to_string_lossy().as_bytes());
    format!(
        "{LABEL_PREFIX}{}-{}",
        if name.is_empty() { "root" } else { &name },
        &h[..8]
    )
}

pub fn args(spec: &ServiceSpec) -> Vec<String> {
    let mut a = vec!["--auth".into(), "own".into()];
    if !spec.nas.is_empty() && spec.nas != crate::profile::DEFAULT {
        a.push("--nas".into());
        a.push(spec.nas.clone());
    }
    for r in &spec.write_roots {
        a.push("--write-root".into());
        a.push(r.clone());
    }
    a.extend([
        "sync".into(),
        spec.local.to_string_lossy().into_owned(),
        spec.remote.clone(),
        "--watch".into(),
        "--interval".into(),
        spec.interval.to_string(),
        "--conflict".into(),
        spec.conflict.clone(),
        "--max-deletes".into(),
        spec.max_deletes.to_string(),
    ]);
    if spec.allow_any_dest {
        a.push("--allow-any-dest".into());
    }
    if spec.init_existing {
        a.push("--init-existing".into());
    }
    for e in &spec.exclude {
        a.push("--exclude".into());
        a.push(e.clone());
    }
    if let Some(m) = spec.max_size {
        a.push("--max-size".into());
        a.push(m.to_string());
    }
    if !spec.direction.is_empty() && spec.direction != "two-way" {
        a.push("--direction".into());
        a.push(spec.direction.clone());
    }
    if spec.keep_on_nas {
        a.push("--keep-on-nas".into());
    }
    if spec.kind == "backup" {
        a.push("--backup".into());
    }
    if !spec.schedule.is_empty() {
        a.push("--schedule".into());
        a.push(spec.schedule.clone());
    }
    a
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Agents log to `~/Library/Logs/sdrive/<label>.log` (launchd appends to it forever). Keep it
/// under 5 MB: every 10 minutes, move a bigger log's content to `<label>.log.1` (replacing the
/// previous one) and empty it. launchd opened it for appending, so writing simply goes on at the
/// new end. launchd tells the agent its label in `XPC_SERVICE_NAME`.
pub fn spawn_log_rotation() {
    let Ok(label) = std::env::var("XPC_SERVICE_NAME") else {
        return;
    };
    if !label.starts_with(BUNDLE_ID) {
        return;
    }
    let path = log_path(&label);
    std::thread::spawn(move || {
        loop {
            let _ = rotate_log(&path, 5 << 20);
            std::thread::sleep(std::time::Duration::from_secs(600));
        }
    });
}

fn rotate_log(path: &Path, max: u64) -> Result<bool> {
    if std::fs::metadata(path)?.len() <= max {
        return Ok(false);
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    std::fs::copy(path, &old)?;
    std::fs::OpenOptions::new().write(true).open(path)?.set_len(0)?;
    Ok(true)
}

pub fn log_path(label: &str) -> PathBuf {
    #[cfg(windows)]
    return crate::platform::local_data()
        .join("sdrive/logs")
        .join(format!("{label}.log"));
    #[cfg(not(windows))]
    home().join("Library/Logs/sdrive").join(format!("{label}.log"))
}

fn plist_path(label: &str) -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{label}.plist"))
}

fn unit_path(label: &str) -> PathBuf {
    home().join(".config/systemd/user").join(format!("{label}.service"))
}

/// macOS asks for (and lists) the Local Network permission per app. A bare binary started by
/// launchd has no app identity, so it is silently refused ("No route to host"). Wrap the binary
/// in `~/Applications/SDrive.app` with a bundle id and an `NSLocalNetworkUsageDescription`,
/// ad-hoc sign it, and return the executable inside.
/// `~/Applications/SDrive.app`.
pub fn app_path() -> PathBuf {
    home().join("Applications/SDrive.app")
}

/// Copy `from` to `to` through a temporary name: a running agent or app may still use the old file.
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    if from == to {
        return Ok(());
    }
    let tmp = to.with_extension("new");
    std::fs::copy(from, &tmp).with_context(|| format!("cannot copy {}", from.display()))?;
    std::fs::rename(&tmp, to)?;
    Ok(())
}

/// Build (or refresh) `~/Applications/SDrive.app`, the one bundle that holds both the background
/// agent (`Contents/MacOS/sdrive`, run by launchd) and, when `sdrive-ui` sits next to `binary`,
/// the menu-bar app as the bundle's main program. One bundle id means one Local Network
/// permission for both. Returns the agent's path inside the bundle.
pub fn make_app_bundle(binary: &Path) -> Result<PathBuf> {
    let app = app_path();
    let macos = app.join("Contents/MacOS");
    let resources = app.join("Contents/Resources");
    std::fs::create_dir_all(&macos)?;
    std::fs::create_dir_all(&resources)?;
    let exe = macos.join("sdrive");
    replace_file(binary, &exe)?;
    let ui_src = binary.with_file_name("sdrive-ui");
    let ui = macos.join("sdrive-ui");
    let has_ui = if ui_src.exists() {
        replace_file(&ui_src, &ui)?;
        true
    } else {
        ui.exists()
    };
    std::fs::write(resources.join("AppIcon.icns"), APP_ICON)?;
    // Shown by the standard "About SDrive" panel.
    std::fs::write(resources.join("Credits.html"), CREDITS)?;
    let version = env!("CARGO_PKG_VERSION");
    // A new CFBundleVersion on every install: macOS caches app icons (Dock, Settings, Finder)
    // per bundle version and would otherwise keep showing an old icon.
    let build = env!("SDRIVE_BUILD");
    let build_number = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let has_fp = write_file_provider(&app, build_number)?;
    let (main, background_only) = if has_ui {
        ("sdrive-ui", "")
    } else {
        ("sdrive", "\n  <key>LSBackgroundOnly</key><true/>")
    };
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{BUNDLE_ID}</string>
  <key>CFBundleName</key><string>SDrive</string>
  <key>CFBundleDisplayName</key><string>SDrive</string>
  <key>CFBundleExecutable</key><string>{main}</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{build_number}</string>
  <key>SdriveBuild</key><string>{build}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>{background_only}
  <key>NSHumanReadableCopyright</key><string>Open source under the MIT License.</string>
  <key>NSLocalNetworkUsageDescription</key>
  <string>SDrive syncs your folders with your Synology NAS over the local network.</string>
</dict>
</plist>
"#
        ),
    )?;
    sign_bundle(&app, has_fp)?;
    Ok(exe)
}

/// App group shared by the app and its File Provider extension (the extension's documents group).
pub const APP_GROUP: &str = "group.io.github.denisq.sdrive";
/// Symbol Finder shows next to an on-demand location in its sidebar: the S, a custom symbol in
/// `Resources/Assets.car` (compiled from assets/symbol by the `symbol` GitHub workflow, so
/// building needs no Xcode).
#[cfg(fp_built)]
const FP_SIDEBAR_SYMBOL: &str = "sdrive";
#[cfg(fp_built)]
const SIDEBAR_SYMBOL: &[u8] = include_bytes!("../assets/symbol/Assets.car");
/// Bundle id of the File Provider extension.
pub const FP_BUNDLE_ID: &str = "io.github.denisq.sdrive.fp";

#[cfg(fp_built)]
const FP_EXTENSION: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sdrive-fp"));
#[cfg(fp_built)]
const FP_HOST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sdrive-fp-host"));

/// Whether this build carries the File Provider extension (on-demand files).
pub fn has_file_provider() -> bool {
    cfg!(fp_built)
}

/// The helper that registers on-demand folders with macOS.
pub fn fp_host_path() -> PathBuf {
    app_path().join("Contents/MacOS/sdrive-fp-host")
}

/// Write the extension (`Contents/PlugIns/sdrive-fp.appex`) and its host helper, if built.
#[allow(unused_variables)]
fn write_file_provider(app: &Path, build_number: u64) -> Result<bool> {
    #[cfg(fp_built)]
    {
        let appex = app.join("Contents/PlugIns/sdrive-fp.appex/Contents");
        std::fs::create_dir_all(appex.join("MacOS"))?;
        let write_exe = |path: PathBuf, bytes: &[u8]| -> Result<()> {
            let tmp = path.with_extension("new");
            std::fs::write(&tmp, bytes)?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        };
        write_exe(appex.join("MacOS/sdrive-fp"), FP_EXTENSION)?;
        // Finder's sidebar shows CFBundleSymbolName (a template symbol) next to the on-demand
        // location, like Google Drive's; the icns is for System Settings' extension list.
        std::fs::create_dir_all(appex.join("Resources"))?;
        // Finder and iconservices keep these mapped: rewriting one in place leaves them a broken
        // copy (the sidebar S went missing after updates). Replace a file only when it changed,
        // and by renaming a new file over it, so readers keep the old one intact.
        let replace = |path: PathBuf, bytes: &[u8]| -> Result<()> {
            if std::fs::read(&path).is_ok_and(|old| old == bytes) {
                return Ok(());
            }
            let tmp = path.with_extension("new");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        };
        replace(appex.join("Resources/AppIcon.icns"), APP_ICON)?;
        replace(appex.join("Resources/Assets.car"), SIDEBAR_SYMBOL)?;
        write_exe(app.join("Contents/MacOS/sdrive-fp-host"), FP_HOST)?;
        let version = env!("CARGO_PKG_VERSION");
        std::fs::write(
            appex.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{FP_BUNDLE_ID}</string>
  <key>CFBundleName</key><string>SDrive</string>
  <key>CFBundleDisplayName</key><string>SDrive</string>
  <key>CFBundleExecutable</key><string>sdrive-fp</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIcons</key>
  <dict>
    <key>CFBundlePrimaryIcon</key>
    <dict><key>CFBundleSymbolName</key><string>{FP_SIDEBAR_SYMBOL}</string></dict>
  </dict>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{build_number}</string>
  <key>LSMinimumSystemVersion</key><string>15.0</string>
  <key>NSExtension</key>
  <dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.fileprovider-nonui</string>
    <key>NSExtensionPrincipalClass</key><string>SdriveFileProvider</string>
    <key>NSExtensionFileProviderSupportsEnumeration</key><true/>
    <key>NSExtensionFileProviderDocumentGroup</key><string>{APP_GROUP}</string>
    <key>NSExtensionFileProviderActions</key>
    <array>
      <dict>
        <key>NSExtensionFileProviderActionIdentifier</key><string>{FP_BUNDLE_ID}.offline</string>
        <key>NSExtensionFileProviderActionName</key><string>Make Available Offline</string>
        <key>NSExtensionFileProviderActionActivationRule</key>
        <string>SUBQUERY ( fileproviderItems, $fileproviderItem, $fileproviderItem.userInfo.pinned != 1 ).@count > 0</string>
      </dict>
      <dict>
        <key>NSExtensionFileProviderActionIdentifier</key><string>{FP_BUNDLE_ID}.online</string>
        <key>NSExtensionFileProviderActionName</key><string>Make Available Online Only</string>
        <key>NSExtensionFileProviderActionActivationRule</key>
        <string>fileproviderItems.@count > 0</string>
      </dict>
      <dict>
        <key>NSExtensionFileProviderActionIdentifier</key><string>{FP_BUNDLE_ID}.link</string>
        <key>NSExtensionFileProviderActionName</key><string>Get Link…</string>
        <key>NSExtensionFileProviderActionActivationRule</key>
        <string>fileproviderItems.@count == 1</string>
      </dict>
      <dict>
        <key>NSExtensionFileProviderActionIdentifier</key><string>{FP_BUNDLE_ID}.versions</string>
        <key>NSExtensionFileProviderActionName</key><string>Browse Previous Versions…</string>
        <key>NSExtensionFileProviderActionActivationRule</key>
        <string>fileproviderItems.@count == 1 AND SUBQUERY ( fileproviderItems, $fileproviderItem, $fileproviderItem.userInfo.dir == 1 ).@count == 0</string>
      </dict>
    </array>
    <key>NSFileProviderDecorations</key>
    <array>
      <dict>
        <key>Identifier</key><string>{FP_BUNDLE_ID}.offline</string>
        <key>BadgeImageType</key><string>com.apple.icon-decoration.badge.checkmark</string>
        <key>Category</key><string>Badge</string>
        <key>Label</key><string>Available offline</string>
      </dict>
    </array>
  </dict>
</dict>
</plist>
"#
            ),
        )?;
        Ok(true)
    }
    #[cfg(not(fp_built))]
    Ok(false)
}

fn entitlements(dir: &Path, name: &str, body: &str) -> Result<PathBuf> {
    let p = dir.join(name);
    std::fs::write(
        &p,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>{body}</dict></plist>
"#
        ),
    )?;
    Ok(p)
}

/// Ad-hoc sign the bundle inside out: each helper, the extension (sandboxed, may only reach the
/// sdrive agent on loopback), then the app. The agent binary keeps the app's identifier, which
/// its Local Network permission is attached to.
fn sign_bundle(app: &Path, has_fp: bool) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("sdrive-sign-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let group = format!("<key>com.apple.security.application-groups</key><array><string>{APP_GROUP}</string></array>");
    let sign = |path: &Path, id: &str, ent: Option<&Path>| -> Result<()> {
        let path = path.to_string_lossy().into_owned();
        let mut a = vec!["--force", "--sign", "-", "--identifier", id];
        let ent_s;
        if let Some(e) = ent {
            ent_s = e.to_string_lossy().into_owned();
            a.extend(["--entitlements", &ent_s]);
        }
        a.push(&path);
        run("codesign", &a).map(|_| ())
    };
    let macos = app.join("Contents/MacOS");
    sign(&macos.join("sdrive"), BUNDLE_ID, None)?;
    if has_fp {
        let host_ent = entitlements(&tmp, "host.entitlements", &group)?;
        let ext_ent = entitlements(
            &tmp,
            "ext.entitlements",
            &format!(
                "<key>com.apple.security.app-sandbox</key><true/>\
                 <key>com.apple.security.network.client</key><true/>{group}"
            ),
        )?;
        sign(
            &macos.join("sdrive-fp-host"),
            &format!("{BUNDLE_ID}.fphost"),
            Some(&host_ent),
        )?;
        sign(
            &app.join("Contents/PlugIns/sdrive-fp.appex"),
            FP_BUNDLE_ID,
            Some(&ext_ent),
        )?;
        if macos.join("sdrive-ui").exists() {
            sign(&macos.join("sdrive-ui"), BUNDLE_ID, Some(&host_ent))?;
        }
        sign(app, BUNDLE_ID, Some(&host_ent))?;
    } else {
        if macos.join("sdrive-ui").exists() {
            sign(&macos.join("sdrive-ui"), BUNDLE_ID, None)?;
        }
        sign(app, BUNDLE_ID, None)?;
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

/// The app icon, built by `assets/icon/make_icon.swift`.
const APP_ICON: &[u8] = include_bytes!("../assets/AppIcon.icns");
const CREDITS: &str = concat!(
    r#"<div style="font-family: -apple-system, sans-serif; font-size: 11px; text-align: center">"#,
    "<p>A small, open-source client for Synology Drive: two-way sync, backups to the NAS, ",
    "and on-demand files in Finder. Works on the LAN and through QuickConnect.</p>",
    r#"<p><a href=""#,
    env!("CARGO_PKG_REPOSITORY"),
    r#"">github.com/denisq/synology-drive-rs</a></p>"#,
    "<p>Unofficial; not affiliated with Synology.</p></div>"
);

/// LaunchAgent that opens the menu-bar app at login (no KeepAlive: "Quit" stays quit).
pub const LOGIN_ITEM_LABEL: &str = "io.github.denisq.SDrive.app";

pub fn login_item_path() -> PathBuf {
    home().join(format!("Library/LaunchAgents/{LOGIN_ITEM_LABEL}.plist"))
}

pub fn set_open_at_login(on: bool) -> Result<()> {
    let path = login_item_path();
    if on {
        let ui = app_path().join("Contents/MacOS/sdrive-ui");
        if !ui.exists() {
            bail!(
                "{} is missing: install the app first (cargo install --path . --features ui; sdrive app install)",
                ui.display()
            );
        }
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(
            &path,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Generated by sdrive (synology-drive-rs). Remove with: sdrive app install --no-open-at-login -->
<plist version="1.0">
<dict>
  <key>Label</key><string>{LOGIN_ITEM_LABEL}</string>
  <key>ProgramArguments</key><array><string>/usr/bin/open</string><string>-a</string><string>{}</string><string>--args</string><string>--hidden</string></array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>AssociatedBundleIdentifiers</key><string>{BUNDLE_ID}</string>
</dict>
</plist>
"#,
                xml(&app_path().to_string_lossy())
            ),
        )?;
    } else if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

pub fn plist(spec: &ServiceSpec) -> String {
    plist_for(
        &spec.label,
        &spec.binary,
        &args(spec),
        &format!("sdrive service uninstall {}", spec.local.to_string_lossy()),
    )
}

/// A KeepAlive launch agent running `binary args…`, logging to `log_path(label)`.
fn plist_for(label: &str, binary: &Path, args: &[String], remove_with: &str) -> String {
    let mut prog = format!("    <string>{}</string>\n", xml(&binary.to_string_lossy()));
    for a in args {
        prog.push_str(&format!("    <string>{}</string>\n", xml(a)));
    }
    let log = xml(&log_path(label).to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Generated by sdrive (synology-drive-rs). Remove with: {remove_with} -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>AssociatedBundleIdentifiers</key>
  <string>{bundle}</string>
  <key>ProgramArguments</key>
  <array>
{prog}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityIO</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = xml(label),
        bundle = BUNDLE_ID,
        remove_with = xml(remove_with),
    )
}

/// Install and start a launch agent that is not a sync task (no registry entry): used by
/// `sdrive ondemand`. macOS only.
pub fn install_agent(label: &str, binary: &Path, args: &[String], remove_with: &str) -> Result<PathBuf> {
    if !cfg!(target_os = "macos") {
        bail!("macOS only");
    }
    let p = plist_path(label);
    std::fs::create_dir_all(p.parent().context("no parent")?)?;
    std::fs::create_dir_all(log_path(label).parent().context("no parent")?)?;
    let domain = format!("gui/{}", uid()?);
    let _ = run("launchctl", &["bootout", &format!("{domain}/{label}")]);
    std::fs::write(&p, plist_for(label, binary, args, remove_with))?;
    run("launchctl", &["bootstrap", &domain, &p.to_string_lossy()])?;
    Ok(p)
}

/// Stop and remove an agent installed with `install_agent`.
pub fn remove_agent(label: &str) -> Result<()> {
    let _ = run("launchctl", &["bootout", &format!("gui/{}/{label}", uid()?)]);
    let p = plist_path(label);
    if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

pub fn unit(spec: &ServiceSpec) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let cmd: Vec<String> = std::iter::once(spec.binary.to_string_lossy().into_owned())
        .chain(args(spec))
        .map(|a| quote(&a))
        .collect();
    format!(
        "# Generated by sdrive (synology-drive-rs)\n[Unit]\nDescription=sdrive sync {local}\nAfter=network-online.target\n\n\
         [Service]\nExecStart={cmd}\nRestart=always\nRestartSec=30\nNice=10\nIOSchedulingClass=idle\n\n[Install]\nWantedBy=default.target\n",
        local = spec.local.display(),
        cmd = cmd.join(" ")
    )
}

// ---------------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------------

fn registry_path() -> PathBuf {
    crate::profile::config_dir().join("services.json")
}

pub fn registry() -> Result<BTreeMap<String, ServiceSpec>> {
    let p = registry_path();
    if !p.exists() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&std::fs::read_to_string(&p)?).with_context(|| format!("bad {}", p.display()))
}

fn save_registry(r: &BTreeMap<String, ServiceSpec>) -> Result<()> {
    std::fs::create_dir_all(crate::profile::config_dir())?;
    std::fs::write(registry_path(), serde_json::to_string_pretty(r)?)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Install / uninstall / state
// ---------------------------------------------------------------------------------------------

fn uid() -> Result<String> {
    let o = Command::new("id").arg("-u").output()?;
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let o = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {cmd}"))?;
    if !o.status.success() {
        bail!(
            "{cmd} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Write the agent/unit and start it. Replaces an earlier sdrive agent for the same folder.
pub fn install(spec: &ServiceSpec) -> Result<PathBuf> {
    let path = if cfg!(target_os = "macos") {
        let p = plist_path(&spec.label);
        if p.exists() && !std::fs::read_to_string(&p)?.contains("Generated by sdrive") {
            bail!(
                "{} exists and was not written by sdrive; refusing to replace it",
                p.display()
            );
        }
        std::fs::create_dir_all(p.parent().context("no parent")?)?;
        std::fs::create_dir_all(log_path(&spec.label).parent().context("no parent")?)?;
        let domain = format!("gui/{}", uid()?);
        let _ = run("launchctl", &["bootout", &format!("{domain}/{}", spec.label)]);
        std::fs::write(&p, plist(spec))?;
        run("launchctl", &["bootstrap", &domain, &p.to_string_lossy()])?;
        p
    } else if cfg!(target_os = "linux") {
        let p = unit_path(&spec.label);
        std::fs::create_dir_all(p.parent().context("no parent")?)?;
        std::fs::write(&p, unit(spec))?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run(
            "systemctl",
            &["--user", "enable", "--now", &format!("{}.service", spec.label)],
        )?;
        p
    } else if cfg!(windows) {
        log_path(&spec.label)
    } else {
        bail!("background service is supported on macOS, Windows and Linux only");
    };
    let mut reg = registry()?;
    // The Windows agent reads its task from the registry file: stop, save, then start.
    #[cfg(windows)]
    {
        windows::check_agent(spec)?;
        windows::stop(&spec.label)?;
    }
    reg.insert(spec.label.clone(), spec.clone());
    save_registry(&reg)?;
    #[cfg(windows)]
    windows::enable(spec)?;
    Ok(path)
}

pub fn uninstall(label: &str) -> Result<()> {
    #[cfg(windows)]
    windows::disable(label)?;
    if cfg!(target_os = "macos") {
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{label}", uid()?)]);
        let p = plist_path(label);
        if p.exists() {
            std::fs::remove_file(p)?;
        }
    } else if cfg!(target_os = "linux") {
        let _ = run(
            "systemctl",
            &["--user", "disable", "--now", &format!("{label}.service")],
        );
        let p = unit_path(label);
        if p.exists() {
            std::fs::remove_file(p)?;
        }
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    let mut reg = registry()?;
    reg.remove(label);
    save_registry(&reg)
}

fn parked_path(label: &str) -> PathBuf {
    home()
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist.paused"))
}

/// Stop the agent and keep it from starting at login, without forgetting the pair.
pub fn pause(label: &str) -> Result<()> {
    let mut reg = registry()?;
    let spec = reg.get_mut(label).context("no such background sync")?;
    if cfg!(target_os = "macos") {
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{label}", uid()?)]);
        if plist_path(label).exists() {
            std::fs::rename(plist_path(label), parked_path(label))?;
        }
    } else if cfg!(target_os = "linux") {
        run(
            "systemctl",
            &["--user", "disable", "--now", &format!("{label}.service")],
        )?;
    }
    #[cfg(windows)]
    windows::disable(label)?;
    spec.paused = true;
    save_registry(&reg)
}

pub fn resume(label: &str) -> Result<()> {
    let mut reg = registry()?;
    let spec = reg.get_mut(label).context("no such background sync")?;
    if cfg!(target_os = "macos") {
        if parked_path(label).exists() {
            std::fs::rename(parked_path(label), plist_path(label))?;
        } else if !plist_path(label).exists() {
            std::fs::write(plist_path(label), plist(spec))?;
        }
        let domain = format!("gui/{}", uid()?);
        let _ = run("launchctl", &["bootout", &format!("{domain}/{label}")]);
        run(
            "launchctl",
            &["bootstrap", &domain, &plist_path(label).to_string_lossy()],
        )?;
    } else if cfg!(target_os = "linux") {
        run("systemctl", &["--user", "enable", "--now", &format!("{label}.service")])?;
    }
    spec.paused = false;
    #[cfg(windows)]
    let started = spec.clone();
    save_registry(&reg)?;
    #[cfg(windows)]
    windows::enable(&started)?;
    Ok(())
}

/// Restart the agent: it runs a full pass right away ("Sync now").
pub fn restart(label: &str) -> Result<()> {
    #[cfg(windows)]
    {
        let reg = registry()?;
        let spec = reg.get(label).context("no such background sync")?;
        windows::stop(label)?;
        windows::enable(spec)?;
    }
    if cfg!(target_os = "macos") {
        run("launchctl", &["kickstart", "-k", &format!("gui/{}/{label}", uid()?)])?;
    } else if cfg!(target_os = "linux") {
        run("systemctl", &["--user", "restart", &format!("{label}.service")])?;
    }
    Ok(())
}

#[derive(Debug, Default, Serialize)]
pub struct AgentState {
    pub loaded: bool,
    pub running: bool,
    pub pid: Option<u64>,
    pub last_exit: Option<String>,
}

pub fn state(label: &str) -> AgentState {
    let mut st = AgentState::default();
    #[cfg(windows)]
    if windows::is_running(label) {
        st.loaded = true;
        st.running = true;
        st.pid = windows::agent_pid(label).map(u64::from);
    }
    if cfg!(target_os = "macos") {
        let Ok(u) = uid() else { return st };
        let Ok(out) = run("launchctl", &["print", &format!("gui/{u}/{label}")]) else {
            return st;
        };
        st.loaded = true;
        // Only the service's own (first, least indented) keys: nested sections repeat "state =".
        let (mut seen_state, mut seen_pid) = (false, false);
        for line in out
            .lines()
            .filter(|l| l.starts_with('\t') && !l.starts_with("\t\t"))
            .map(str::trim)
        {
            if let Some(v) = line.strip_prefix("state = ")
                && !seen_state
            {
                st.running = v == "running";
                seen_state = true;
            } else if let Some(v) = line.strip_prefix("pid = ")
                && !seen_pid
            {
                st.pid = v.parse().ok();
                seen_pid = true;
            } else if let Some(v) = line.strip_prefix("last exit code = ") {
                st.last_exit = Some(v.to_owned());
            }
        }
    } else if cfg!(target_os = "linux")
        && let Ok(out) = run("systemctl", &["--user", "is-active", &format!("{label}.service")])
    {
        st.loaded = true;
        st.running = out.trim() == "active";
    }
    st
}

/// Last `n` lines of the agent's log.
pub fn tail_log(label: &str, n: usize) -> Result<String> {
    if cfg!(target_os = "linux") {
        return run(
            "journalctl",
            &[
                "--user",
                "-u",
                &format!("{label}.service"),
                "-n",
                &n.to_string(),
                "--no-pager",
            ],
        );
    }
    let p = log_path(label);
    let text = std::fs::read_to_string(&p).with_context(|| format!("no log yet at {}", p.display()))?;
    let lines: Vec<&str> = text.lines().collect();
    Ok(lines[lines.len().saturating_sub(n)..].join("\n"))
}

/// Background syncs on Windows. There is no per-user launchd/systemd, and logon tasks in Task
/// Scheduler can need administrator rights, so each task gets a value under the user's own `Run`
/// key (visible, and can be switched off, in Settings > Apps > Startup) that starts
/// `sdrive-agent.exe <label>`.
#[cfg(windows)]
pub mod windows {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::JobObjects as job;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS, GetCurrentProcess,
    };

    use super::*;

    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    fn run_dir() -> PathBuf {
        crate::platform::local_data().join("sdrive/run")
    }

    fn lock_path(label: &str) -> PathBuf {
        run_dir().join(format!("{label}.lock"))
    }

    fn pid_path(label: &str) -> PathBuf {
        run_dir().join(format!("{label}.pid"))
    }

    fn agent_exe(spec: &ServiceSpec) -> PathBuf {
        spec.binary.with_file_name("sdrive-agent.exe")
    }

    pub(super) fn check_agent(spec: &ServiceSpec) -> Result<()> {
        let exe = agent_exe(spec);
        if !exe.exists() {
            bail!("{} is missing: keep it next to sdrive.exe", exe.display());
        }
        Ok(())
    }

    /// The agent holds an exclusive lock for as long as it lives, however it ends.
    pub(super) fn is_running(label: &str) -> bool {
        std::fs::File::open(lock_path(label))
            .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    }

    pub(super) fn agent_pid(label: &str) -> Option<u32> {
        std::fs::read_to_string(pid_path(label)).ok()?.trim().parse().ok()
    }

    pub(super) fn enable(spec: &ServiceSpec) -> Result<()> {
        let exe = agent_exe(spec);
        let line = format!("\"{}\" {}", exe.display(), spec.label);
        run(
            "reg",
            &["add", RUN_KEY, "/v", &spec.label, "/t", "REG_SZ", "/d", &line, "/f"],
        )?;
        if is_running(&spec.label) {
            return Ok(());
        }
        // Our own output may be a pipe the app is waiting on; the agent outlives us, so it must
        // not inherit it (the app would wait forever).
        // SAFETY: only changes a flag on this process's standard handles.
        unsafe {
            for h in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                SetHandleInformation(GetStdHandle(h), HANDLE_FLAG_INHERIT, 0);
            }
        }
        Command::new(&exe)
            .arg(&spec.label)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .with_context(|| format!("cannot start {}", exe.display()))?;
        let t = Instant::now();
        while !is_running(&spec.label) {
            if t.elapsed() > Duration::from_secs(10) {
                bail!(
                    "the background agent did not start; see {}",
                    log_path(&spec.label).display()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    pub(super) fn disable(label: &str) -> Result<()> {
        // Fails when the value is not there, which is fine.
        let _ = run("reg", &["delete", RUN_KEY, "/v", label, "/f"]);
        stop(label)
    }

    pub(super) fn stop(label: &str) -> Result<()> {
        // Only a live agent's pid is trusted: Windows reuses the numbers of ended processes.
        if !is_running(label) {
            return Ok(());
        }
        let pid = agent_pid(label).context("the background agent has no pid file")?;
        let _ = run("taskkill", &["/PID", &pid.to_string(), "/T", "/F"]);
        let t = Instant::now();
        while is_running(label) {
            if t.elapsed() > Duration::from_secs(10) {
                bail!("the background agent (pid {pid}) does not stop");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Put this process in a job that ends its children with it: a sync must never outlive the
    /// agent that owns it, or a restarted agent would run a second one on the same folder.
    fn children_end_with_us() -> Result<()> {
        // SAFETY: documented call sequence on a fresh job; the handle stays open until exit.
        unsafe {
            let j = job::CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: job::JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = job::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = !j.is_null()
                && job::SetInformationJobObject(
                    j,
                    job::JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of_val(&info) as u32,
                ) != 0
                && job::AssignProcessToJobObject(j, GetCurrentProcess()) != 0;
            if !ok {
                bail!("cannot create a job object: {}", std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// The body of `sdrive-agent.exe`.
    pub fn run_agent(label: &str) -> Result<()> {
        if !label.starts_with(LABEL_PREFIX) || label.contains(['/', '\\']) {
            bail!("bad label");
        }
        std::fs::create_dir_all(run_dir())?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(lock_path(label))?;
        if lock.try_lock().is_err() {
            return Ok(()); // already running
        }
        std::fs::write(pid_path(label), std::process::id().to_string())?;
        let log = log_path(label);
        std::fs::create_dir_all(log.parent().context("no parent")?)?;
        let say = |m: &str| {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                let _ = writeln!(f, "agent: {m}");
            }
        };
        if let Err(e) = children_end_with_us() {
            say(&format!("{e:#}"));
            return Err(e);
        }
        loop {
            let reg = registry().inspect_err(|e| say(&format!("{e:#}")))?;
            let Some(spec) = reg.get(label).filter(|s| !s.paused) else {
                return Ok(());
            };
            let _ = rotate_log(&log, 5 << 20);
            let out = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
            let child = Command::new(&spec.binary)
                .args(args(spec))
                .stdin(std::process::Stdio::null())
                .stdout(out.try_clone()?)
                .stderr(out)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            match child {
                Ok(mut c) => loop {
                    if let Some(st) = c.try_wait()? {
                        say(&format!("sync ended ({st}); starting it again in 30 s"));
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(2));
                    let _ = rotate_log(&log, 5 << 20);
                },
                Err(e) => say(&format!(
                    "cannot start {}: {e}; trying again in 30 s",
                    spec.binary.display()
                )),
            }
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ServiceSpec {
        ServiceSpec {
            label: label_for(Path::new("/Users/x/SynologyDriveTest/sync a&b")),
            local: "/Users/x/SynologyDriveTest/sync a&b".into(),
            remote: "/mydrive/sdrive-test".into(),
            interval: 30,
            conflict: "keep-both".into(),
            max_deletes: 20,
            write_roots: vec!["/mydrive/sdrive-test".into()],
            binary: "/Users/x/.cargo/bin/sdrive".into(),
            allow_any_dest: false,
            init_existing: true,
            paused: false,
            exclude: vec!["Photos/2019".into(), "*.mov".into()],
            max_size: Some(1 << 30),
            direction: "download-only".into(),
            keep_on_nas: false,
            nas: "office".into(),
            kind: "backup".into(),
            schedule: "daily@03:00".into(),
        }
    }

    #[test]
    fn labels_are_stable_and_safe() {
        let a = label_for(Path::new("/Users/x/SynologyDriveTest/sync a&b"));
        assert_eq!(a, label_for(Path::new("/Users/x/SynologyDriveTest/sync a&b")));
        assert!(a.starts_with("io.github.denisq.sdrive.sync-a-b-"));
        assert_ne!(a, label_for(Path::new("/Users/y/SynologyDriveTest/sync a&b")));
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'));
    }

    #[test]
    fn plist_runs_sync_watch_with_guards() {
        let p = plist(&spec());
        assert!(p.contains("<string>/Users/x/.cargo/bin/sdrive</string>"));
        assert!(p.contains("<string>--write-root</string>\n    <string>/mydrive/sdrive-test</string>"));
        assert!(p.contains("<string>sync</string>"));
        assert!(
            p.contains("<string>/Users/x/SynologyDriveTest/sync a&amp;b</string>"),
            "XML-escaped path"
        );
        assert!(p.contains("<string>--watch</string>"));
        assert!(p.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(p.contains("Generated by sdrive"));
        let args = args(&spec());
        assert_eq!(
            &args[..4],
            &["--auth", "own", "--nas", "office"],
            "service never uses the official session"
        );
        let joined = args.join(" ");
        assert!(joined.contains("--exclude Photos/2019 --exclude *.mov"));
        assert!(joined.contains("--max-size 1073741824"));
        assert!(joined.contains("--direction download-only"));
        assert!(!joined.contains("--keep-on-nas"));
        assert!(joined.ends_with("--backup --schedule daily@03:00"));
    }

    #[test]
    fn unit_quotes_arguments() {
        let u = unit(&spec());
        assert!(u.contains("ExecStart=\"/Users/x/.cargo/bin/sdrive\" \"--auth\" \"own\""));
        assert!(u.contains("\"/Users/x/SynologyDriveTest/sync a&b\""));
        assert!(u.contains("Restart=always"));
    }
    #[test]
    fn big_logs_are_rotated() {
        let dir = std::env::temp_dir().join(format!("sdrive-rot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("a.log");
        std::fs::write(&log, vec![b'x'; 100]).unwrap();
        assert!(!rotate_log(&log, 200).unwrap());
        assert!(rotate_log(&log, 50).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(dir.join("a.log.1")).unwrap().len(), 100);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
