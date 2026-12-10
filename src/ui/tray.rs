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

/// `get     Books/a.txt  (140K, new on server)` -> ("↓", "a.txt").
pub fn describe(line: &str) -> (&'static str, String) {
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim_start();
    let (arrow, path) = match verb {
        "get" => ("↓", rest),
        "put" => ("↑", rest),
        "trash" => ("✕", rest),
        "move" => ("→", rest),
        "mkdir" => ("+", rest),
        "server" => ("↑", rest.split_once(' ').map(|x| x.1).unwrap_or(rest)),
        "CONFLICT" => ("⚠", rest.split(':').next().unwrap_or(rest)),
        _ => ("•", rest),
    };
    let path = path.split("  (").next().unwrap_or(path);
    // For moves show the new name.
    let path = path.rsplit(" -> ").next().unwrap_or(path).trim_end_matches('/');
    let name = path.rsplit('/').next().unwrap_or(path).to_owned();
    (arrow, name)
}

/// Text lines of the menu, newest change first.
struct Model {
    status: String,
    alert: bool,
    recent: Vec<String>,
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
    let mut recent: Vec<(u64, String)> = Vec::new();
    for (t, s) in &specs {
        let task = s
            .local
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for (ts, line) in &t.recent {
            let (arrow, name) = describe(line);
            recent.push((*ts, format!("{arrow}  {name}    {task} · {}", ago(Some(*ts)))));
        }
    }
    recent.sort_by_key(|r| std::cmp::Reverse(r.0));
    let recent = recent.into_iter().take(8).map(|r| r.1).collect();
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
            add("Recent changes", false, None);
            for r in &m.recent {
                add(r, false, None);
            }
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

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn lines_are_described() {
        assert_eq!(
            describe("get     Books/a.txt  (140K, new on server)"),
            ("↓", "a.txt".into())
        );
        assert_eq!(describe("put     b.txt  (new locally)"), ("↑", "b.txt".into()));
        assert_eq!(describe("move    a/x -> b/y"), ("→", "y".into()));
        assert_eq!(describe("server  mv a -> c/d"), ("↑", "d".into()));
        assert_eq!(describe("mkdir   new/"), ("+", "new".into()));
        assert_eq!(
            describe("CONFLICT n.txt: both changed; local copy kept as n (conflict).txt"),
            ("⚠", "n.txt".into())
        );
    }
}
