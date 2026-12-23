//! The menu-bar (tray) icon: overall state, the last synced files, and quick actions.

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui;
use tray_icon::menu::{IconMenuItem, Menu, MenuEvent, MenuId, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::{Snapshot, ago};

#[derive(Clone, Debug)]
pub enum TrayAction {
    Open,
    SyncAll,
    PauseAll,
    ResumeAll,
    OpenFolder(PathBuf),
    /// Open the app on the Tasks page at this task (its folder), e.g. to read its error.
    ShowTask(PathBuf),
    /// Show a synced file in Finder.
    Reveal(PathBuf),
    /// Open the app on the Activity page.
    Activity,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    clicks: std::sync::mpsc::Receiver<MenuEvent>,
    actions: HashMap<MenuId, TrayAction>,
    signature: String,
    alert: bool,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    popped: bool,
}

/// The menu bar tints a black template image; other systems show the picture as it is, on a light
/// or dark bar: the coloured app icon, with a red dot when something needs attention.
#[cfg(not(target_os = "macos"))]
fn load_icon(alert: bool) -> Option<Icon> {
    const SIZE: u32 = 32;
    let d = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon_256.png")).ok()?;
    let step = d.width / SIZE;
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (mut sum, mut alpha) = ([0u32; 3], 0u32);
            for (dx, dy) in (0..step).flat_map(|dy| (0..step).map(move |dx| (dx, dy))) {
                let i = (((y * step + dy) * d.width + x * step + dx) * 4) as usize;
                let a = u32::from(d.rgba[i + 3]);
                alpha += a;
                for (s, c) in sum.iter_mut().zip(&d.rgba[i..i + 3]) {
                    *s += u32::from(*c) * a;
                }
            }
            let mut px = [0, 0, 0, (alpha / (step * step)) as u8];
            for (p, s) in px.iter_mut().zip(sum) {
                *p = s.checked_div(alpha).unwrap_or(0) as u8;
            }
            let (cx, cy) = (x as i32 - 24, y as i32 - 24);
            if alert && cx * cx + cy * cy <= 49 {
                px = [220, 38, 38, 255];
            }
            out.extend(px);
        }
    }
    Icon::from_rgba(out, SIZE, SIZE).ok()
}

#[cfg(target_os = "macos")]
fn load_icon(alert: bool) -> Option<Icon> {
    let bytes: &[u8] = if alert {
        include_bytes!("../../assets/tray-alert@2x.png")
    } else {
        include_bytes!("../../assets/tray@2x.png")
    };
    let d = eframe::icon_data::from_png_bytes(bytes).ok()?;
    Icon::from_rgba(d.rgba, d.width, d.height).ok()
}

/// Text symbols shown in front of menu items. macOS 26+ does not draw item images in these
/// menus (not even a native AppKit menu with SF Symbols), so symbols in the title are what
/// reliably shows.
fn glyph(icon: &str) -> &'static str {
    match icon {
        "down" => "↓",
        "up" => "↑",
        "move" => "⇄",
        "trash" => "✕",
        "conflict" => "⚠︎",
        "folder-new" => "+",
        "history" => "⟲",
        "sync" => "↻",
        "pause" => "⏸︎",
        "play" => "▶︎",
        _ => "",
    }
}

fn dot(h: crate::Health) -> &'static str {
    match h {
        crate::Health::Good => "🟢",
        crate::Health::Paused | crate::Health::Busy => "🟡",
        crate::Health::Problem => "🔴",
    }
}

/// What clicking a task's line does: its folder, or the app on the task when it has a problem.
fn task_click(t: &TaskSection) -> TrayAction {
    if t.health == crate::Health::Problem {
        TrayAction::ShowTask(t.folder.clone())
    } else {
        TrayAction::OpenFolder(t.folder.clone())
    }
}

/// While a menu is open AppKit runs the main run loop in event-tracking mode.
#[cfg(target_os = "macos")]
fn menu_is_open() -> bool {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;
    unsafe {
        let rl: Retained<AnyObject> = msg_send![class!(NSRunLoop), currentRunLoop];
        let mode: Option<Retained<NSString>> = msg_send![&*rl, currentMode];
        mode.is_some_and(|m| m.to_string() == "NSEventTrackingRunLoopMode")
    }
}

fn kind_icon(k: synology_drive_rs::recent::Kind) -> &'static str {
    use synology_drive_rs::recent::Kind as K;
    match k {
        K::Downloaded => "down",
        K::Uploaded => "up",
        K::MovedHere | K::MovedOnNas => "move",
        K::Trashed | K::RemovedOnNas => "trash",
        K::FolderCreatedHere | K::FolderCreatedOnNas => "folder-new",
        K::Conflict => "conflict",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Good,
    Paused,
    Attention,
    Idle,
}

/// One task in the menu.
#[derive(Debug, PartialEq)]
struct TaskSection {
    title: String,
    health: crate::Health,
    folder: PathBuf,
    /// (text, icon, file or folder to reveal), newest first.
    recent: Vec<(String, &'static str, Option<PathBuf>)>,
}

#[derive(Debug, PartialEq)]
struct Model {
    status: String,
    state: State,
    alert: bool,
    tasks: Vec<TaskSection>,
    any_tasks: bool,
    all_paused: bool,
}

fn model(snap: &Snapshot) -> Model {
    let specs: Vec<_> = snap
        .tasks
        .iter()
        .filter_map(|t| t.spec.as_ref().map(|s| (t, s)))
        .collect();
    let states: Vec<_> = specs.iter().map(|(t, _)| crate::task_state(t)).collect();
    let broken = states.iter().filter(|(_, h)| *h == crate::Health::Problem).count();
    let all_paused = !specs.is_empty() && specs.iter().all(|(_, s)| s.paused);
    let retrying = states.iter().any(|(l, _)| *l == crate::RETRYING);
    let status = if snap.account.is_none() {
        "SDrive: not signed in".to_owned()
    } else if specs.is_empty() {
        "SDrive: no tasks yet".to_owned()
    } else if broken > 0 {
        format!("SDrive: {broken} task(s) need attention")
    } else if all_paused {
        "SDrive: paused".to_owned()
    } else if retrying {
        "SDrive: reconnecting to the NAS…".to_owned()
    } else {
        "SDrive: everything up to date".to_owned()
    };
    // With many tasks each gets a submenu, so it can hold more of its history.
    let per_task = if specs.len() <= 3 { 3 } else { 8 };
    let tasks = specs
        .iter()
        .zip(&states)
        .map(|((t, s), (label, health))| {
            let name = s
                .local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let detail = match (*health, s.kind.as_str()) {
                (crate::Health::Good, _) if !s.schedule.is_empty() => format!("{label} · {}", ago(t.last_check)),
                (crate::Health::Good, _) => format!("{label} · checked {}", ago(t.last_check)),
                _ => label.to_string(),
            };
            let recent = (0..t.recent.len().min(per_task))
                .map(|i| {
                    let c = &t.recent[i];
                    (
                        format!("{}  ·  {}", c.name(), ago(Some(c.ts))),
                        kind_icon(c.kind),
                        synology_drive_rs::recent::locate(&t.recent, i),
                    )
                })
                .collect();
            TaskSection {
                title: format!("{name}  —  {detail}"),
                health: *health,
                folder: s.local.clone(),
                recent,
            }
        })
        .collect();
    let state = if snap.account.is_none() || specs.is_empty() {
        State::Idle
    } else if broken > 0 {
        State::Attention
    } else if all_paused || retrying {
        State::Paused
    } else {
        State::Good
    };
    Model {
        status,
        state,
        alert: broken > 0,
        tasks,
        any_tasks: !specs.is_empty(),
        all_paused,
    }
}

impl Tray {
    /// Must run on the main thread once the event loop runs (eframe's creation callback).
    pub fn new(ctx: &egui::Context) -> Option<Self> {
        // Menu clicks wake the app, even with its window hidden, so `App::logic` handles them.
        let (tx, clicks) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
            let _ = tx.send(ev);
            ctx.request_repaint();
        })));
        let icon = TrayIconBuilder::new();
        #[cfg(target_os = "macos")]
        let icon = icon.with_icon_templated(load_icon(false)?);
        #[cfg(not(target_os = "macos"))]
        let icon = icon.with_icon(load_icon(false)?);
        let icon = icon
            .with_tooltip("SDrive")
            .with_menu(Box::new(Menu::new()))
            .build()
            .map_err(|e| eprintln!("no menu-bar icon: {e}"))
            .ok()?;
        Some(Self {
            icon,
            clicks,
            actions: HashMap::new(),
            signature: String::new(),
            alert: false,
            popped: false,
        })
    }

    /// Rebuild the menu when what it shows changed.
    pub fn update(&mut self, snap: &Snapshot) {
        let m = model(snap);
        let mut signature = format!("{m:?}");
        // SDRIVE_DEBUG_MENU_CHURN=1: treat every refresh as a change (to test an open menu).
        if std::env::var_os("SDRIVE_DEBUG_MENU_CHURN").is_some() {
            signature.push_str(&format!("{:?}", std::time::Instant::now()));
        }
        if signature == self.signature {
            return;
        }
        // Replacing the menu while it is open closes it under the pointer (the "checked … ago"
        // texts change every minute). Wait until it is closed; the next refresh catches up.
        #[cfg(target_os = "macos")]
        if menu_is_open() {
            if std::env::var_os("SDRIVE_DEBUG_MENU").is_some() {
                eprintln!("menu open: rebuild deferred");
            }
            return;
        }
        self.signature = signature;
        if m.alert != self.alert {
            self.alert = m.alert;
            #[cfg(target_os = "macos")]
            let _ = self.icon.set_icon_templated(load_icon(m.alert));
            #[cfg(not(target_os = "macos"))]
            let _ = self.icon.set_icon(load_icon(m.alert));
        }
        let menu = Menu::new();
        let actions = std::cell::RefCell::new(HashMap::new());
        // Template icon items (they follow light/dark menus); muda only applies a template icon
        // to an item already in a menu, so it is set after appending.
        let icon_item = |parent: &dyn Fn(&IconMenuItem),
                         label: &str,
                         icon: Option<&str>,
                         enabled: bool,
                         action: Option<TrayAction>| {
            let g = icon.map(glyph).unwrap_or("");
            let text = if g.is_empty() {
                label.to_owned()
            } else {
                format!("{g}  {label}")
            };
            let item = IconMenuItem::new(&text, enabled, None, None);
            parent(&item);
            if let Some(a) = action {
                actions.borrow_mut().insert(item.id().clone(), a);
            }
        };
        let top = |it: &IconMenuItem| {
            let _ = menu.append(it);
        };
        let overall = match m.state {
            State::Good => "🟢",
            State::Paused => "🟡",
            State::Attention => "🔴",
            State::Idle => "⚪️",
        };
        // The summary line opens the app when something needs attention.
        let summary = IconMenuItem::new(format!("{overall}  {}", m.status), m.alert, None, None);
        if m.alert {
            actions.borrow_mut().insert(summary.id().clone(), TrayAction::Open);
        }
        let _ = menu.append(&summary);
        let inline = m.tasks.len() <= 3;
        for t in &m.tasks {
            let _ = menu.append(&PredefinedMenuItem::separator());
            if inline {
                // Section: the task (status dot; click opens its folder, or the app on the task
                // when it has a problem), then its latest changes.
                let head = IconMenuItem::new(format!("{}  {}", dot(t.health), t.title), true, None, None);
                actions.borrow_mut().insert(head.id().clone(), task_click(t));
                let _ = menu.append(&head);
                if t.recent.is_empty() {
                    icon_item(&top, "    No changes yet", None, false, None);
                }
                for (text, icon, path) in &t.recent {
                    icon_item(
                        &top,
                        text,
                        Some(icon),
                        path.is_some(),
                        path.clone().map(TrayAction::Reveal),
                    );
                }
            } else {
                let sub = Submenu::new(format!("{}  {}", dot(t.health), t.title), true);
                let _ = menu.append(&sub);
                let add_sub = |it: &IconMenuItem| {
                    let _ = sub.append(it);
                };
                if t.health == crate::Health::Problem {
                    icon_item(
                        &add_sub,
                        "Show Problem in SDrive…",
                        Some("conflict"),
                        true,
                        Some(TrayAction::ShowTask(t.folder.clone())),
                    );
                }
                icon_item(
                    &add_sub,
                    &crate::os("Show in Finder"),
                    Some("folder"),
                    true,
                    Some(TrayAction::OpenFolder(t.folder.clone())),
                );
                let _ = sub.append(&PredefinedMenuItem::separator());
                for (text, icon, path) in &t.recent {
                    icon_item(
                        &add_sub,
                        text,
                        Some(icon),
                        path.is_some(),
                        path.clone().map(TrayAction::Reveal),
                    );
                }
            }
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        icon_item(
            &top,
            "All Recent Changes…",
            Some("history"),
            m.any_tasks,
            Some(TrayAction::Activity),
        );
        icon_item(
            &top,
            "Sync Now",
            Some("sync"),
            m.any_tasks && !m.all_paused,
            Some(TrayAction::SyncAll),
        );
        if m.all_paused {
            icon_item(&top, "Resume Syncing", Some("play"), true, Some(TrayAction::ResumeAll));
        } else {
            icon_item(
                &top,
                "Pause Syncing",
                Some("pause"),
                m.any_tasks,
                Some(TrayAction::PauseAll),
            );
        }
        icon_item(&top, "Open SDrive…", Some("app"), true, Some(TrayAction::Open));
        let _ = menu.append(&PredefinedMenuItem::separator());
        icon_item(&top, "Quit SDrive", Some("quit"), true, Some(TrayAction::Quit));
        self.actions = actions.into_inner();
        if std::env::var_os("SDRIVE_DEBUG_MENU").is_some() {
            debug_menu(&menu);
        }
        #[cfg(target_os = "macos")]
        let popup = std::env::var_os("SDRIVE_DEBUG_MENU_POPUP").is_some() && !self.popped;
        #[cfg(target_os = "macos")]
        let ns_ptr = {
            use tray_icon::menu::ContextMenu;
            menu.ns_menu() as usize
        };
        #[cfg(target_os = "macos")]
        style_dots(&menu);
        self.icon.set_menu(Some(Box::new(menu)));
        // SDRIVE_DEBUG_MENU_CLICK=1: open the real menu-bar menu once, 3 s after start, from the
        // run loop (like a click), and close it 8 s later.
        #[cfg(target_os = "macos")]
        if std::env::var_os("SDRIVE_DEBUG_MENU_CLICK").is_some() && !self.popped {
            self.popped = true;
            if let Some(item) = self.icon.ns_status_item() {
                unsafe {
                    let m = &*(ns_ptr as *const objc2_app_kit::NSMenu);
                    item.setMenu(Some(m));
                    let button: *mut objc2::runtime::AnyObject = objc2::msg_send![&*item, button];
                    let nil: *const objc2::runtime::AnyObject = std::ptr::null();
                    let _: () = objc2::msg_send![button, performSelector: objc2::sel!(performClick:), withObject: nil, afterDelay: 3.0f64];
                }
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(11));
                    let m = ns_ptr as *mut objc2::runtime::AnyObject;
                    unsafe {
                        let _: () = objc2::msg_send![m, cancelTracking];
                    }
                });
            }
        }
        // SDRIVE_DEBUG_MENU_POPUP=1: open the menu once for 4 s (to screenshot it), then close it.
        #[cfg(target_os = "macos")]
        if popup {
            self.popped = true;
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(4));
                let m = ns_ptr as *mut objc2::runtime::AnyObject;
                unsafe {
                    let _: () = objc2::msg_send![m, cancelTracking];
                }
            });
            let m = unsafe { &*(ns_ptr as *const objc2_app_kit::NSMenu) };
            let at = objc2_foundation::NSPoint::new(1200.0, 1100.0);
            m.popUpMenuPositioningItem_atLocation_inView(None, at, None);
        }
    }

    /// Menu clicks since the last call.
    pub fn poll(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(ev) = self.clicks.try_recv() {
            if let Some(a) = self.actions.get(ev.id()) {
                out.push(a.clone());
            }
        }
        out
    }
}

/// The status emoji (🟢 🟡 🔴 ⚪️) are as big as a letter and very saturated. On macOS, swap each
/// for a small "●" in the system's own green/yellow/red, the way other menu-bar apps show state.
/// The rest of the title keeps the menu font and the menu's own colours (also when highlighted
/// or disabled), since only the dot gets a colour.
#[cfg(target_os = "macos")]
fn style_dots(menu: &Menu) {
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSDictionary, NSString};
    use tray_icon::menu::ContextMenu;

    let ptr = menu.ns_menu() as *const objc2_app_kit::NSMenu;
    let Some(ns) = (unsafe { ptr.as_ref() }) else { return };
    for i in 0..ns.numberOfItems() {
        let Some(item) = ns.itemAtIndex(i) else { continue };
        let title = item.title().to_string();
        let Some((color, rest)) = split_dot(&title) else {
            continue;
        };
        unsafe {
            let color: Retained<AnyObject> = match color {
                DotColor::Green => msg_send![class!(NSColor), systemGreenColor],
                DotColor::Yellow => msg_send![class!(NSColor), systemOrangeColor],
                DotColor::Red => msg_send![class!(NSColor), systemRedColor],
                DotColor::Grey => msg_send![class!(NSColor), tertiaryLabelColor],
            };
            let menu_font: Retained<AnyObject> = msg_send![class!(NSFont), menuFontOfSize: 0.0f64];
            let size: f64 = msg_send![&*menu_font, pointSize];
            let dot_font: Retained<AnyObject> = msg_send![class!(NSFont), systemFontOfSize: size * 0.85];
            // Lift the smaller dot to the middle of the text's x-height.
            let lift: Retained<AnyObject> = msg_send![class!(NSNumber), numberWithDouble: size * 0.06];
            let k_color = NSString::from_str("NSColor");
            let k_font = NSString::from_str("NSFont");
            let k_base = NSString::from_str("NSBaselineOffset");
            let dot_attrs = NSDictionary::<NSString, AnyObject>::from_slices(
                &[&*k_color, &*k_font, &*k_base],
                &[&*color, &*dot_font, &*lift],
            );
            let text_attrs = NSDictionary::<NSString, AnyObject>::from_slices(&[&*k_font], &[&*menu_font]);
            let out: Retained<AnyObject> = msg_send![class!(NSMutableAttributedString), new];
            for (text, attrs) in [("●", &dot_attrs), (&*format!("  {rest}"), &text_attrs)] {
                let a: Allocated<AnyObject> = msg_send![class!(NSAttributedString), alloc];
                let part: Retained<AnyObject> =
                    msg_send![a, initWithString: &*NSString::from_str(text), attributes: &**attrs];
                let _: () = msg_send![&*out, appendAttributedString: &*part];
            }
            let _: () = msg_send![&*item, setAttributedTitle: &*out];
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotColor {
    Green,
    Yellow,
    Red,
    Grey,
}

/// `"🟢  Home"` -> (Green, "Home").
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn split_dot(title: &str) -> Option<(DotColor, &str)> {
    let table = [
        ("🟢", DotColor::Green),
        ("🟡", DotColor::Yellow),
        ("🔴", DotColor::Red),
        ("⚪️", DotColor::Grey),
        ("⚪", DotColor::Grey),
    ];
    table
        .iter()
        .find_map(|(e, c)| title.strip_prefix(e).map(|rest| (*c, rest.trim_start())))
}

/// SDRIVE_DEBUG_MENU=1: print each native menu item and its image (macOS).
fn debug_menu(menu: &Menu) {
    #[cfg(not(target_os = "macos"))]
    let _ = menu;
    #[cfg(target_os = "macos")]
    {
        use tray_icon::menu::ContextMenu;
        let ptr = menu.ns_menu() as *const objc2_app_kit::NSMenu;
        let Some(ns) = (unsafe { ptr.as_ref() }) else { return };
        for i in 0..ns.numberOfItems() {
            if let Some(it) = ns.itemAtIndex(i) {
                let img = it.image();
                eprintln!(
                    "menu[{i}] {:?} image={} template={}",
                    it.title().to_string(),
                    img.as_ref()
                        .map(|m| format!("{:?}", m.size()))
                        .unwrap_or_else(|| "none".into()),
                    img.as_ref().map(|m| m.isTemplate()).unwrap_or(false)
                );
            }
        }
    }
}
