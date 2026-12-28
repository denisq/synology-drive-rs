//! The NAS folder browser of the task form: a tree of My Drive and the team folders, loaded level
//! by level through one `sdrive browse` process, so only the first answer waits for a connection.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin};
use std::sync::mpsc::{Receiver, channel};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Folder {
    name: String,
    path: String,
    can_sync: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Listing {
    Loading,
    Ready(Vec<Folder>),
    Failed(String),
}

/// A line of the tree at its depth: a folder, or a note (`true`: an error).
type Row = (usize, Result<Folder, (String, bool)>);

pub(super) struct NasBrowser {
    /// The NAS connection this one lists (`--nas` arguments).
    pub nas: Vec<String>,
    /// The window is shown (listing starts before, while the form is being filled in).
    pub open: bool,
    selected: String,
    /// Scroll to the selection once its row exists.
    reveal: bool,
    expanded: BTreeSet<String>,
    /// Folder path -> what is in it; "" = the top level.
    listings: BTreeMap<String, Listing>,
    child: Child,
    ask: Option<ChildStdin>,
    answers: Receiver<String>,
}

impl Drop for NasBrowser {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `home/a/b` -> `["home", "home/a"]`.
fn ancestors(path: &str) -> Vec<String> {
    path.match_indices('/').map(|(i, _)| path[..i].to_owned()).collect()
}

fn parse(line: &str) -> Option<(String, Listing)> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let path = v["path"].as_str()?.to_owned();
    if let Some(e) = v["error"].as_str() {
        // 0x8001 "access but no entry"
        let e = if e.contains("0x8001") {
            "This folder is not on the NAS (yet)"
        } else {
            e
        };
        return Some((path, Listing::Failed(e.to_owned())));
    }
    let mut folders: Vec<Folder> = v["folders"]
        .as_array()?
        .iter()
        .filter_map(|f| {
            Some(Folder {
                name: f["name"].as_str()?.to_owned(),
                path: f["path"].as_str()?.to_owned(),
                can_sync: f["can_sync"].as_bool().unwrap_or(true),
            })
        })
        .collect();
    if !path.is_empty() {
        // Hidden and system folders (.config, #recycle) last.
        folders.sort_by_key(|f| (f.name.starts_with(['.', '#', '@']), f.name.to_lowercase()));
    }
    Some((path, Listing::Ready(folders)))
}

impl NasBrowser {
    pub fn start(nas: Vec<String>, ctx: &egui::Context) -> Result<Self, String> {
        let mut cmd = Command::new(sdrive_bin());
        platform::quiet(&mut cmd);
        let mut child = cmd
            .args(&nas)
            .arg("browse")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run sdrive: {e}"))?;
        let ask = child.stdin.take();
        let out = child.stdout.take().ok_or("no output")?;
        let (tx, answers) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
            drop(tx);
            ctx.request_repaint();
        });
        let mut b = Self {
            nas,
            open: false,
            selected: String::new(),
            reveal: false,
            expanded: BTreeSet::new(),
            listings: BTreeMap::new(),
            child,
            ask,
            answers,
        };
        b.load("");
        b.load("home");
        Ok(b)
    }

    /// Show the window with `current` selected and the folders above it open.
    pub fn show_at(&mut self, current: &str) {
        self.open = true;
        self.selected = current.trim().trim_matches('/').to_owned();
        self.reveal = true;
        // Failed earlier (no network then): try again.
        self.listings.retain(|_, l| !matches!(l, Listing::Failed(_)));
        self.load("");
        self.expanded.insert("home".into());
        self.expanded.extend(ancestors(&self.selected));
        for p in self.expanded.clone() {
            self.load(&p);
        }
    }

    fn load(&mut self, path: &str) {
        if self.listings.contains_key(path) {
            return;
        }
        let sent = self
            .ask
            .as_mut()
            .is_some_and(|s| writeln!(s, "{path}").and_then(|()| s.flush()).is_ok());
        let state = if sent {
            Listing::Loading
        } else {
            Listing::Failed("the connection to the NAS ended; close this window and try again".into())
        };
        self.listings.insert(path.to_owned(), state);
    }

    /// The process is gone: nothing more will be answered.
    pub fn ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn receive(&mut self) {
        loop {
            match self.answers.try_recv() {
                Ok(line) => {
                    if let Some((path, l)) = parse(&line) {
                        self.listings.insert(path, l);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    for l in self.listings.values_mut().filter(|l| **l == Listing::Loading) {
                        *l = Listing::Failed("the connection to the NAS ended".into());
                    }
                    return;
                }
            }
        }
    }

    /// The tree as rows: (depth, folder), or (depth, note, is an error).
    fn rows(&self) -> Vec<Row> {
        fn add(b: &NasBrowser, path: &str, depth: usize, out: &mut Vec<Row>) {
            match b.listings.get(path) {
                None | Some(Listing::Loading) => {
                    let note = if path.is_empty() {
                        "Connecting to the NAS…"
                    } else {
                        "Loading…"
                    };
                    out.push((depth, Err((note.into(), false))));
                }
                Some(Listing::Failed(e)) => out.push((depth, Err((e.clone(), true)))),
                Some(Listing::Ready(v)) if v.is_empty() => out.push((depth, Err(("No folders inside".into(), false)))),
                Some(Listing::Ready(v)) => {
                    for f in v {
                        out.push((depth, Ok(f.clone())));
                        if b.expanded.contains(&f.path) {
                            add(b, &f.path, depth + 1, out);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        add(self, "", 0, &mut out);
        out
    }

    /// Draw the window. `Some(path)` when a folder was chosen.
    pub fn window(&mut self, ctx: &egui::Context) -> Option<String> {
        self.receive();
        if !self.open {
            return None;
        }
        let mut chosen = None;
        let mut close = false;
        let m = egui::Modal::new(egui::Id::unique("nas_browser"))
            .frame(
                egui::Frame::popup(&ctx.global_style())
                    .inner_margin(egui::Margin::same(20))
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(480.0);
                ui.heading("Choose a folder on the NAS");
                ui.add_space(6.0);
                let rows = self.rows();
                let height = (ctx.content_rect().height() - 260.0).clamp(160.0, 360.0);
                egui::Frame::new()
                    .fill(p.content)
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("nas_tree")
                            .min_scrolled_height(height)
                            .max_height(height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                for (depth, row) in rows {
                                    match row {
                                        Ok(f) => {
                                            if self.folder_row(ui, p, depth, &f) {
                                                chosen = Some(f.path);
                                            }
                                        }
                                        Err((note, bad)) => {
                                            ui.horizontal(|ui| {
                                                ui.add_space(depth as f32 * 18.0 + 28.0);
                                                let c = if bad { p.red } else { p.text2 };
                                                ui.add(egui::Label::new(RichText::new(note).color(c)).wrap());
                                            });
                                        }
                                    }
                                }
                            });
                    });
                ui.add_space(8.0);
                ui.label(if self.selected.is_empty() {
                    RichText::new("Click a folder to select it.").color(p.text2)
                } else {
                    RichText::new(&self.selected).strong().color(p.text)
                });
                ui.label(
                    RichText::new("For a new folder, choose the one above it and add /name to the path in the form.")
                        .size(11.5)
                        .color(p.text2),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.selected.is_empty(), primary("Choose")).clicked() {
                        chosen = Some(self.selected.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if chosen.is_some() || close || m.should_close() {
            self.open = false;
        }
        chosen
    }

    /// One folder: the arrow opens it, a click selects it, a double click chooses it (`true`).
    fn folder_row(&mut self, ui: &mut egui::Ui, p: &Palette, depth: usize, f: &Folder) -> bool {
        let sel = self.selected == f.path;
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 26.0), egui::Sense::click());
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, f.can_sync, sel, &f.name));
        if sel && std::mem::take(&mut self.reveal) {
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
        }
        let x = rect.left() + 6.0 + depth as f32 * 18.0;
        let arrow = egui::Rect::from_min_max(egui::pos2(x - 4.0, rect.top()), egui::pos2(x + 18.0, rect.bottom()));
        let on_arrow = resp.interact_pointer_pos().is_some_and(|q| arrow.contains(q));
        if resp.clicked() && f.can_sync {
            if on_arrow {
                if !self.expanded.remove(&f.path) {
                    self.expanded.insert(f.path.clone());
                    if matches!(self.listings.get(&f.path), Some(Listing::Failed(_))) {
                        self.listings.remove(&f.path);
                    }
                    self.load(&f.path);
                }
            } else {
                self.selected = f.path.clone();
            }
        }
        let bg = if sel {
            p.accent
        } else if resp.hovered() {
            p.separator.gamma_multiply(0.6)
        } else {
            Color32::TRANSPARENT
        };
        let text = match (sel, f.can_sync) {
            (true, _) => Color32::WHITE,
            (false, true) => p.text,
            (false, false) => p.text2,
        };
        let paint = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        paint.rect_filled(rect, CornerRadius::same(6), bg);
        let font = egui::FontId::proportional(14.0);
        let at = |x: f32| egui::pos2(x, rect.center().y);
        if f.can_sync {
            let caret = if self.expanded.contains(&f.path) {
                ph::CARET_DOWN
            } else {
                ph::CARET_RIGHT
            };
            paint.text(at(x), egui::Align2::LEFT_CENTER, caret, font.clone(), text);
        }
        let icon = match (depth, f.path.as_str()) {
            (0, "home") => ph::HARD_DRIVES,
            (0, _) => ph::USERS,
            _ => ph::FOLDER,
        };
        paint.text(at(x + 20.0), egui::Align2::LEFT_CENTER, icon, font.clone(), text);
        let label = if f.can_sync {
            f.name.clone()
        } else {
            format!("{}  (sync is switched off on the NAS)", f.name)
        };
        paint.text(at(x + 42.0), egui::Align2::LEFT_CENTER, label, font, text);
        resp.double_clicked() && !on_arrow && f.can_sync
    }
}

/// A name for an on-demand folder made from a NAS folder's name (letters, digits, - and _).
pub(super) fn od_name(remote: &str) -> String {
    let last = remote.trim().trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let s: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s: String = s.trim_matches('-').chars().take(40).collect();
    s.trim_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_and_names() {
        assert_eq!(ancestors("home/a/b"), ["home", "home/a"]);
        assert!(ancestors("photo").is_empty());
        let (path, l) = parse(
            r##"{"path":"home","folders":[{"name":"#recycle","path":"home/#recycle"},{"name":"b","path":"home/b"},{"name":"A","path":"home/A"}]}"##,
        )
        .unwrap();
        assert_eq!(path, "home");
        let Listing::Ready(v) = l else { panic!() };
        assert_eq!(
            v.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["A", "b", "#recycle"]
        );
        assert_eq!(
            parse(r#"{"path":"x","error":"no"}"#),
            Some(("x".into(), Listing::Failed("no".into())))
        );
        assert_eq!(od_name("home/My Photos (2020)/"), "My-Photos--2020");
    }
}
