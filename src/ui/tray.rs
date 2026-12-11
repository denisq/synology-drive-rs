//! The menu-bar (tray) icon: overall state, the last synced files, and quick actions.

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui;
use tray_icon::menu::{IconMenuItem, Menu, MenuEvent, MenuId, MenuItem, NativeIcon, PredefinedMenuItem};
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

/// Text lines of the menu, newest change first.
struct Model {
    status: String,
    state: State,
    alert: bool,
    /// (menu text, icon, file or folder to reveal).
    recent: Vec<(String, &'static str, Option<PathBuf>)>,
    any_tasks: bool,
    all_paused: bool,
    folders: Vec<(String, PathBuf)>,
}

fn model(snap: &Snapshot) -> Model {
    let specs: Vec<_> = snap
        .tasks
        .iter()
        .filter_map(|t| t.spec.as_ref().map(|s| (t, s)))
        .collect();
    let broken = specs
        .iter()
        .filter(|(t, s)| !s.paused && (!t.last_error.is_empty() || !t.running))
        .count();
    let all_paused = !specs.is_empty() && specs.iter().all(|(_, s)| s.paused);
    let last_check = specs.iter().filter_map(|(t, _)| t.last_check).max();
    let status = if snap.account.is_none() {
        "Not signed in".to_owned()
    } else if specs.is_empty() {
        "No sync tasks yet".to_owned()
    } else if broken > 0 {
        format!("{broken} sync task(s) need attention")
    } else if all_paused {
        "Syncing paused".to_owned()
    } else {
        format!("Up to date · checked {}", ago(last_check))
    };
    let mut all: Vec<synology_drive_rs::recent::Change> =
        specs.iter().flat_map(|(t, _)| t.recent.iter().cloned()).collect();
    all.sort_by_key(|c| std::cmp::Reverse(c.ts));
    let recent = (0..all.len().min(10))
        .map(|i| {
            let c = &all[i];
            let task = c
                .local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = format!("{}    {} · {}", c.name(), task, ago(Some(c.ts)));
            (text, kind_icon(c.kind), synology_drive_rs::recent::locate(&all, i))
        })
        .collect();
    let folders = specs
        .iter()
        .take(6)
        .map(|(_, s)| {
            let name = s
                .local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (format!("Open “{name}”"), s.local.clone())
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
        recent,
        any_tasks: !specs.is_empty(),
        all_paused,
        folders,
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
        let signature = format!(
            "{}|{}|{:?}|{}|{:?}",
            m.status, m.all_paused, m.recent, m.any_tasks, m.folders
        );
        if signature == self.signature {
            return;
        }
        self.signature = signature;
        if m.alert != self.alert {
            self.alert = m.alert;
            let _ = self.icon.set_icon_templated(load_icon(m.alert));
        }
        let menu = Menu::new();
        let mut actions = HashMap::new();
        let mut add = |label: &str, icon: Option<&str>, enabled: bool, action: Option<TrayAction>| {
            let id = match icon.and_then(menu_icon) {
                Some(img) => {
                    let item = IconMenuItem::new(label, enabled, Some(img.clone()), None);
                    let _ = menu.append(&item);
                    // muda only applies a template icon to items already in a menu: set it after
                    // appending (set before, it is silently dropped).
                    item.set_icon_templated(Some(img));
                    item.id().clone()
                }
                None => {
                    let item = MenuItem::new(label, enabled, None);
                    let _ = menu.append(&item);
                    item.id().clone()
                }
            };
            if let Some(a) = action {
                actions.insert(id, a);
            }
        };
        // State line with macOS's own status dot (green / yellow / red / grey).
        let dot = match m.state {
            State::Good => NativeIcon::StatusAvailable,
            State::Paused => NativeIcon::StatusPartiallyAvailable,
            State::Attention => NativeIcon::StatusUnavailable,
            State::Idle => NativeIcon::StatusNone,
        };
        let _ = menu.append(&IconMenuItem::with_native_icon(&m.status, false, Some(dot), None));
        let _ = menu.append(&PredefinedMenuItem::separator());
        if m.recent.is_empty() {
            add("No changes synced yet", None, false, None);
        } else {
            add("Recent changes", None, false, None);
            for (text, icon, path) in &m.recent {
                add(text, Some(icon), path.is_some(), path.clone().map(TrayAction::Reveal));
            }
            add("All Recent Changes…", Some("history"), true, Some(TrayAction::Activity));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        add(
            "Sync Now",
            Some("sync"),
            m.any_tasks && !m.all_paused,
            Some(TrayAction::SyncAll),
        );
        if m.all_paused {
            add("Resume Syncing", Some("play"), true, Some(TrayAction::ResumeAll));
        } else {
            add("Pause Syncing", Some("pause"), m.any_tasks, Some(TrayAction::PauseAll));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        for (label, path) in &m.folders {
            add(label, Some("folder"), true, Some(TrayAction::OpenFolder(path.clone())));
        }
        add("Open sdrive…", Some("app"), true, Some(TrayAction::Open));
        let _ = menu.append(&PredefinedMenuItem::separator());
        add(
            "Quit sdrive (background syncs keep running)",
            Some("quit"),
            true,
            Some(TrayAction::Quit),
        );
        self.actions = actions;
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
