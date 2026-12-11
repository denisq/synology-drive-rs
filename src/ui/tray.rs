//! The menu-bar (tray) icon: overall state, the last synced files, and quick actions.

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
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

/// Text lines of the menu, newest change first.
struct Model {
    status: String,
    alert: bool,
    /// (menu text, file to reveal).
    recent: Vec<(String, Option<PathBuf>)>,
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
    let mut all: Vec<&synology_drive_rs::recent::Change> = specs.iter().flat_map(|(t, _)| t.recent.iter()).collect();
    all.sort_by_key(|c| std::cmp::Reverse(c.ts));
    let recent = all
        .into_iter()
        .take(10)
        .map(|c| {
            let task = c
                .local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let text = format!("{}  {}    {} · {}", c.kind.arrow(), c.name(), task, ago(Some(c.ts)));
            (text, c.local_path().filter(|p| p.exists()))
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
    Model {
        status,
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
        let mut add = |label: &str, enabled: bool, action: Option<TrayAction>| {
            let item = MenuItem::new(label, enabled, None);
            if let Some(a) = action {
                actions.insert(item.id().clone(), a);
            }
            let _ = menu.append(&item);
        };
        add(&m.status, false, None);
        let _ = menu.append(&PredefinedMenuItem::separator());
        if m.recent.is_empty() {
            add("No changes synced yet", false, None);
        } else {
            add("Recent changes (click to show in Finder)", false, None);
            for (text, path) in &m.recent {
                add(text, path.is_some(), path.clone().map(TrayAction::Reveal));
            }
            add("All recent changes…", true, Some(TrayAction::Activity));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        add("Sync Now", m.any_tasks && !m.all_paused, Some(TrayAction::SyncAll));
        if m.all_paused {
            add("Resume Syncing", true, Some(TrayAction::ResumeAll));
        } else {
            add("Pause Syncing", m.any_tasks, Some(TrayAction::PauseAll));
        }
        for (label, path) in &m.folders {
            add(label, true, Some(TrayAction::OpenFolder(path.clone())));
        }
        add("Open sdrive…", true, Some(TrayAction::Open));
        let _ = menu.append(&PredefinedMenuItem::separator());
        add(
            "Quit sdrive (background syncs keep running)",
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
