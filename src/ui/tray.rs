//! The menu-bar (tray) icon: overall state, the last synced files, and quick actions.

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui;
use tray_icon::menu::{IconMenuItem, Menu, MenuEvent, MenuId, NativeIcon, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::{Snapshot, ago};

#[derive(Clone, Debug)]
pub enum TrayAction {
    Open,
    SyncAll,
    PauseAll,
    ResumeAll,
    OpenFolder(PathBuf),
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
}

fn load_icon(alert: bool) -> Option<Icon> {
    let bytes: &[u8] = if alert {
        include_bytes!("../../assets/tray-alert@2x.png")
    } else {
        include_bytes!("../../assets/tray@2x.png")
    };
    let d = eframe::icon_data::from_png_bytes(bytes).ok()?;
    Icon::from_rgba(d.rgba, d.width, d.height).ok()
}

/// Menu icons: Phosphor glyphs rendered by `assets/icon/make_menu_icons.swift`, drawn by macOS
/// as template images (they follow light/dark menus like system icons).
fn menu_icon(name: &str) -> Option<tray_icon::menu::Icon> {
    let bytes: &[u8] = match name {
        "down" => include_bytes!("../../assets/menu/down.png"),
        "up" => include_bytes!("../../assets/menu/up.png"),
        "move" => include_bytes!("../../assets/menu/move.png"),
        "trash" => include_bytes!("../../assets/menu/trash.png"),
        "conflict" => include_bytes!("../../assets/menu/conflict.png"),
        "folder-new" => include_bytes!("../../assets/menu/folder-new.png"),
        "history" => include_bytes!("../../assets/menu/history.png"),
        "sync" => include_bytes!("../../assets/menu/sync.png"),
        "pause" => include_bytes!("../../assets/menu/pause.png"),
        "play" => include_bytes!("../../assets/menu/play.png"),
        "folder" => include_bytes!("../../assets/menu/folder.png"),
        "app" => include_bytes!("../../assets/menu/app.png"),
        "quit" => include_bytes!("../../assets/menu/quit.png"),
        _ => return None,
    };
    let d = eframe::icon_data::from_png_bytes(bytes).ok()?;
    tray_icon::menu::Icon::from_rgba(d.rgba, d.width, d.height).ok()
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
    let status = if snap.account.is_none() {
        "sdrive: not signed in".to_owned()
    } else if specs.is_empty() {
        "sdrive: no tasks yet".to_owned()
    } else if broken > 0 {
        format!("sdrive: {broken} task(s) need attention")
    } else if all_paused {
        "sdrive: paused".to_owned()
    } else {
        "sdrive: everything up to date".to_owned()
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
    } else if all_paused {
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
        let icon = TrayIconBuilder::new()
            .with_icon_templated(load_icon(false)?)
            .with_tooltip("sdrive")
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
        })
    }

    /// Rebuild the menu when what it shows changed.
    pub fn update(&mut self, snap: &Snapshot) {
        let m = model(snap);
        let signature = format!("{m:?}");
        if signature == self.signature {
            return;
        }
        self.signature = signature;
        if m.alert != self.alert {
            self.alert = m.alert;
            let _ = self.icon.set_icon_templated(load_icon(m.alert));
        }
        let menu = Menu::new();
        let actions = std::cell::RefCell::new(HashMap::new());
        let dot = |h: crate::Health| match h {
            crate::Health::Good => NativeIcon::StatusAvailable,
            crate::Health::Paused | crate::Health::Busy => NativeIcon::StatusPartiallyAvailable,
            crate::Health::Problem => NativeIcon::StatusUnavailable,
        };
        // Template icon items (they follow light/dark menus); muda only applies a template icon
        // to an item already in a menu, so it is set after appending.
        let icon_item = |parent: &dyn Fn(&IconMenuItem),
                         label: &str,
                         icon: Option<&str>,
                         enabled: bool,
                         action: Option<TrayAction>| {
            let img = icon.and_then(menu_icon);
            let item = IconMenuItem::new(label, enabled, img.clone(), None);
            parent(&item);
            if let Some(img) = img {
                item.set_icon_templated(Some(img));
            }
            if let Some(a) = action {
                actions.borrow_mut().insert(item.id().clone(), a);
            }
        };
        let top = |it: &IconMenuItem| {
            let _ = menu.append(it);
        };
        let overall = match m.state {
            State::Good => NativeIcon::StatusAvailable,
            State::Paused => NativeIcon::StatusPartiallyAvailable,
            State::Attention => NativeIcon::StatusUnavailable,
            State::Idle => NativeIcon::StatusNone,
        };
        let _ = menu.append(&IconMenuItem::with_native_icon(&m.status, false, Some(overall), None));
        let inline = m.tasks.len() <= 3;
        for t in &m.tasks {
            let _ = menu.append(&PredefinedMenuItem::separator());
            if inline {
                // Section: the task (status dot; click opens its folder), then its latest changes.
                let head = IconMenuItem::with_native_icon(&t.title, true, Some(dot(t.health)), None);
                actions
                    .borrow_mut()
                    .insert(head.id().clone(), TrayAction::OpenFolder(t.folder.clone()));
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
                let sub = Submenu::new(&t.title, true);
                let _ = menu.append(&sub);
                let add_sub = |it: &IconMenuItem| {
                    let _ = sub.append(it);
                };
                icon_item(
                    &add_sub,
                    "Show in Finder",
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
        icon_item(&top, "Open sdrive…", Some("app"), true, Some(TrayAction::Open));
        let _ = menu.append(&PredefinedMenuItem::separator());
        icon_item(&top, "Quit sdrive", Some("quit"), true, Some(TrayAction::Quit));
        self.actions = actions.into_inner();
        if std::env::var_os("SDRIVE_DEBUG_MENU").is_some() {
            debug_menu(&menu);
        }
        self.icon.set_menu(Some(Box::new(menu)));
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

/// SDRIVE_DEBUG_MENU=1: print each native menu item and its image (macOS).
fn debug_menu(menu: &Menu) {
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

#[cfg(test)]
mod tests {
    #[test]
    fn menu_icons_decode() {
        for n in [
            "down",
            "up",
            "move",
            "trash",
            "conflict",
            "folder-new",
            "history",
            "sync",
            "pause",
            "play",
            "folder",
            "app",
            "quit",
        ] {
            let bytes = std::fs::read(format!("assets/menu/{n}.png")).unwrap();
            let d = eframe::icon_data::from_png_bytes(&bytes);
            assert!(d.is_ok(), "{n}: {:?}", d.err());
            assert!(super::menu_icon(n).is_some(), "{n}: Icon::from_rgba failed");
        }
    }
}
