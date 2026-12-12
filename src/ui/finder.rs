//! Windows opened from Finder's context menu on an on-demand folder: Get Link and Browse
//! Previous Versions. The File Provider extension asks the agent, which leaves a request in
//! `ui-requests/` and opens the app; `App::take_finder_requests` picks it up.

use super::*;
use serde_json::Value;

/// One request from Finder.
#[derive(Clone)]
pub(super) struct FinderItem {
    /// Drive file id.
    pub id: String,
    pub name: String,
    /// `--nas`/`--write-root` for the CLI, from the on-demand folder's settings.
    pub base_args: Vec<String>,
}

impl FinderItem {
    fn cli(&self, rest: &[&str]) -> Vec<String> {
        let mut a = vec!["--json".to_owned()];
        a.extend(self.base_args.iter().cloned());
        a.extend(rest.iter().map(|s| s.to_string()));
        a
    }
}

pub(super) struct LinkForm {
    item: FinderItem,
    load: Shared<Option<Result<String, String>>>,
    busy: bool,
    data: Option<Value>,
    error: Option<String>,
    access: String,
    role: String,
    protect: bool,
    password_on: bool,
    password: String,
    expires_on: bool,
    expires: String,
    copied: Option<Instant>,
}

pub(super) struct VersionsForm {
    item: FinderItem,
    load: Shared<Option<Result<String, String>>>,
    /// What the running command does (`load`, `open`, `save`, `restore`).
    busy: Option<&'static str>,
    data: Option<Value>,
    error: Option<String>,
    confirm_restore: Option<(u64, String)>,
}

const ROLES: [(&str, &str); 3] = [("viewer", "Viewer"), ("commenter", "Commenter"), ("editor", "Editor")];

fn date_of(ts: u64) -> String {
    let off = synology_drive_rs::sync::local_utc_offset();
    fmt::utc((ts as i64 + off).max(0) as u64)
}

/// The last JSON object in a CLI's output (progress lines may come first).
fn last_json(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    serde_json::from_str(&text[start..]).ok()
}

/// A short message from a CLI error (the NAS reason, without the request details).
fn friendly(err: &str) -> String {
    if err.contains("public sharing is disabled") {
        return "This NAS does not allow links for anyone outside it (public sharing is off for your account; an administrator can turn it on in Synology Drive Admin Console > Settings > Sharing).".into();
    }
    if err.contains("not allowed") && err.contains("write") || err.contains("outside the allowed") {
        return "This folder is read-only in SDrive: changes are allowed only where the on-demand folder may write."
            .into();
    }
    let line = err
        .lines()
        .find(|l| l.starts_with("error:"))
        .unwrap_or(err)
        .trim_start_matches("error: ");
    line.to_owned()
}

impl App {
    /// Pick up Get Link / Browse Previous Versions requests left by the on-demand agent.
    pub(super) fn take_finder_requests(&mut self, ctx: &egui::Context) {
        let dir = synology_drive_rs::fileprovider::ui_requests_dir();
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        if files.is_empty() {
            return;
        }
        files.sort();
        let snap = self.snap.lock().unwrap().clone();
        for f in files {
            let req: Option<Value> = std::fs::read_to_string(&f)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
            let _ = std::fs::remove_file(&f);
            let Some(req) = req else { continue };
            // Ignore stale requests (the app was not running, then started much later).
            if now().saturating_sub(req["at"].as_u64().unwrap_or(0)) > 300 {
                continue;
            }
            let task = req["task"].as_str().unwrap_or("").to_owned();
            let Some(od) = snap.ondemand.iter().find(|o| o.name == task) else {
                continue;
            };
            let mut base_args = Vec::new();
            if !od.nas.is_empty() {
                base_args.extend(["--nas".to_owned(), od.nas.clone()]);
            }
            if od.write_roots.is_empty() {
                // Read-only folder: a root nothing lies under.
                base_args.extend(["--write-root".to_owned(), "/mydrive/.sdrive-read-only".to_owned()]);
            }
            for r in &od.write_roots {
                base_args.extend(["--write-root".to_owned(), r.clone()]);
            }
            let item = FinderItem {
                id: req["id"].as_str().unwrap_or("").to_owned(),
                name: req["name"].as_str().unwrap_or("").to_owned(),
                base_args,
            };
            if item.id.is_empty() {
                continue;
            }
            let load: Shared<Option<Result<String, String>>> = Arc::new(Mutex::new(None));
            let idp = format!("id:{}", item.id);
            if req["kind"].as_str() == Some("versions") {
                spawn_cli(item.cli(&["versions", &idp]), None, load.clone(), ctx.clone());
                self.link = None;
                self.versions = Some(VersionsForm {
                    item,
                    load,
                    busy: Some("load"),
                    data: None,
                    error: None,
                    confirm_restore: None,
                });
            } else {
                spawn_cli(item.cli(&["link", &idp]), None, load.clone(), ctx.clone());
                self.versions = None;
                self.link = Some(LinkForm {
                    item,
                    load,
                    busy: true,
                    data: None,
                    error: None,
                    access: "private".into(),
                    role: "viewer".into(),
                    protect: false,
                    password_on: false,
                    password: String::new(),
                    expires_on: false,
                    expires: String::new(),
                    copied: None,
                });
            }
            self.shown = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    pub(super) fn link_dialog(&mut self, ctx: &egui::Context) {
        let Some(f) = &mut self.link else { return };
        if f.busy
            && let Some(r) = f.load.lock().unwrap().take()
        {
            f.busy = false;
            match r {
                Ok(t) => match last_json(&t) {
                    Some(v) => {
                        f.access = v["access"].as_str().unwrap_or("private").to_owned();
                        f.role = v["role"].as_str().unwrap_or("viewer").to_owned();
                        let p = &v["protected"];
                        f.protect = p.is_object();
                        f.password_on = p["has_password"].as_bool().unwrap_or(false);
                        f.password.clear();
                        let due = p["due_date"].as_u64().unwrap_or(0);
                        f.expires_on = due > 0;
                        f.expires = if due > 0 {
                            date_of(due).split(' ').next().unwrap_or("").to_owned()
                        } else {
                            String::new()
                        };
                        f.data = Some(v);
                        f.error = None;
                    }
                    None => f.error = Some(friendly(&t)),
                },
                Err(e) => f.error = Some(friendly(&e)),
            }
        }
        let mut close = false;
        let mut apply = false;
        let m = egui::Modal::new(egui::Id::unique("finder_link"))
            .frame(
                egui::Frame::popup(&ctx.global_style())
                    .inner_margin(egui::Margin::same(20))
                    .corner_radius(12),
            )
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(560.0);
                ui.heading(with_icon(ph::LINK, &format!("Get Link: {}", f.item.name)));
                ui.add_space(4.0);
                let Some(d) = f.data.clone() else {
                    if f.busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Asking the NAS…");
                        });
                    }
                    if let Some(e) = &f.error {
                        ui.label(RichText::new(e).color(p.red));
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                    return;
                };
                let writable = d["writable"].as_bool().unwrap_or(false) && d["can_share"].as_bool().unwrap_or(false);
                let url = d["url"].as_str().unwrap_or("").to_owned();
                ui.horizontal(|ui| {
                    let mut shown_url = url.clone();
                    ui.add(
                        egui::TextEdit::singleline(&mut shown_url)
                            .desired_width(330.0)
                            .interactive(true),
                    );
                    let copied = f.copied.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                    if ui
                        .add_enabled(
                            !url.is_empty(),
                            primary(&with_icon(ph::COPY, if copied { "Copied" } else { "Copy Link" })),
                        )
                        .clicked()
                    {
                        ui.ctx().copy_text(url.clone());
                        f.copied = Some(Instant::now());
                    }
                    if ui
                        .add_enabled(!url.is_empty(), egui::Button::new(with_icon(ph::GLOBE, "Open")))
                        .clicked()
                    {
                        let _ = Command::new("/usr/bin/open").arg(&url).status();
                    }
                });
                ui.add_space(10.0);
                ui.label(RichText::new("Who can open this link").strong());
                ui.add_enabled_ui(writable && !f.busy, |ui| {
                    ui.radio_value(&mut f.access, "private".to_owned(), "Only people it is shared with");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut f.access, "internal".to_owned(), "Anyone signed in to this NAS");
                    });
                    ui.radio_value(&mut f.access, "public".to_owned(), "Anyone with the link");
                    if f.access != "private" {
                        ui.horizontal(|ui| {
                            ui.add_space(26.0);
                            ui.label("They can");
                            egui::ComboBox::from_id_salt("link_role")
                                .selected_text(ROLES.iter().find(|r| r.0 == f.role).map(|r| r.1).unwrap_or("Viewer"))
                                .show_ui(ui, |ui| {
                                    for (k, label) in ROLES {
                                        ui.selectable_value(&mut f.role, k.to_owned(), label);
                                    }
                                });
                        });
                    }
                });
                let people: Vec<String> = d["people"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|x| {
                        format!(
                            "{} ({}){}",
                            x["name"].as_str().unwrap_or("?"),
                            x["role"].as_str().unwrap_or(""),
                            if x["inherited"].as_bool().unwrap_or(false) {
                                ", from a parent folder"
                            } else {
                                ""
                            }
                        )
                    })
                    .collect();
                if !people.is_empty() {
                    ui.label(RichText::new(format!("Also shared with: {}", people.join(", "))).color(p.text2));
                }
                ui.add_space(10.0);
                ui.separator();
                ui.add_enabled_ui(writable && !f.busy, |ui| {
                    ui.checkbox(
                        &mut f.protect,
                        RichText::new("Protected link (password, expiry date)").strong(),
                    );
                    if f.protect {
                        if let Some(purl) = d["protected"]["url"].as_str().filter(|s| !s.is_empty()) {
                            ui.horizontal(|ui| {
                                let mut s = purl.to_owned();
                                ui.add(egui::TextEdit::singleline(&mut s).desired_width(380.0));
                                if ui.button(with_icon(ph::COPY, "Copy")).clicked() {
                                    ui.ctx().copy_text(purl.to_owned());
                                    f.copied = Some(Instant::now());
                                }
                            });
                        } else {
                            ui.label(RichText::new("A second link is created when you apply.").color(p.text2));
                        }
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut f.password_on, "Password");
                            if f.password_on {
                                let had = d["protected"]["has_password"].as_bool().unwrap_or(false);
                                ui.add(
                                    egui::TextEdit::singleline(&mut f.password)
                                        .password(true)
                                        .hint_text(if had { "unchanged" } else { "new password" })
                                        .desired_width(200.0),
                                );
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut f.expires_on, "Valid until");
                            if f.expires_on {
                                ui.add(
                                    egui::TextEdit::singleline(&mut f.expires)
                                        .hint_text("YYYY-MM-DD")
                                        .desired_width(110.0),
                                );
                                ui.label(RichText::new("(end of that day)").color(p.text2));
                            }
                        });
                    }
                });
                if !writable {
                    ui.label(
                        RichText::new(if d["can_share"].as_bool().unwrap_or(false) {
                            "This on-demand folder is read-only in SDrive, so its sharing cannot be changed here."
                        } else {
                            "You may not change the sharing of this item."
                        })
                        .color(p.text2),
                    );
                }
                if let Some(e) = &f.error {
                    ui.label(RichText::new(e).color(p.red));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if writable
                        && ui
                            .add_enabled(!f.busy, primary(if f.busy { "Applying…" } else { "Apply" }))
                            .clicked()
                    {
                        apply = true;
                    }
                    if ui.button("Done").clicked() {
                        close = true;
                    }
                    if f.busy {
                        ui.spinner();
                    }
                });
            });
        if apply && let Some(d) = f.data.clone() {
            let idp = format!("id:{}", f.item.id);
            let mut rest: Vec<String> = vec![
                "link".into(),
                idp,
                "--access".into(),
                f.access.clone(),
                "--role".into(),
                f.role.clone(),
            ];
            let had = d["protected"].is_object();
            let mut stdin = None;
            if f.protect {
                rest.push("--protect".into());
                if f.password_on {
                    if !f.password.is_empty() {
                        rest.push("--password-stdin".into());
                        stdin = Some(f.password.clone());
                    } else if !d["protected"]["has_password"].as_bool().unwrap_or(false) {
                        f.error = Some("Type a password, or untick Password.".into());
                        return;
                    }
                } else {
                    rest.push("--no-password".into());
                }
                if f.expires_on {
                    if synology_drive_rs::sharing::end_of_day(&f.expires).is_err() {
                        f.error = Some("The date must look like 2027-01-31.".into());
                        return;
                    }
                    rest.extend(["--expires".into(), f.expires.trim().to_owned()]);
                } else {
                    rest.push("--no-expiry".into());
                }
            } else if had {
                rest.push("--unprotect".into());
            }
            let refs: Vec<&str> = rest.iter().map(String::as_str).collect();
            f.busy = true;
            f.error = None;
            spawn_cli(f.item.cli(&refs), stdin, f.load.clone(), ctx.clone());
        }
        if close || (m.should_close() && !f.busy) {
            self.link = None;
        }
    }

    pub(super) fn versions_dialog(&mut self, ctx: &egui::Context) {
        let Some(f) = &mut self.versions else { return };
        if let Some(what) = f.busy
            && let Some(r) = f.load.lock().unwrap().take()
        {
            f.busy = None;
            match (what, r) {
                ("load", Ok(t)) => match last_json(&t) {
                    Some(v) => {
                        f.data = Some(v);
                        f.error = None;
                    }
                    None => f.error = Some(friendly(&t)),
                },
                ("open", Ok(t)) => {
                    if let Some(p) = last_json(&t).and_then(|v| v["saved"].as_str().map(str::to_owned)) {
                        let _ = Command::new("/usr/bin/open").arg(&p).status();
                    }
                }
                ("save", Ok(t)) => {
                    if let Some(p) = last_json(&t).and_then(|v| v["saved"].as_str().map(str::to_owned)) {
                        let _ = Command::new("/usr/bin/open").args(["-R", &p]).status();
                        self.toast = Some((format!("Saved to {}", tilde(Path::new(&p))), false, Instant::now()));
                    }
                }
                ("restore", Ok(_)) => {
                    self.toast = Some((
                        format!("Restored an earlier version of {}", f.item.name),
                        false,
                        Instant::now(),
                    ));
                    // Reload the list (the restored version is now the newest).
                    let idp = format!("id:{}", f.item.id);
                    spawn_cli(f.item.cli(&["versions", &idp]), None, f.load.clone(), ctx.clone());
                    f.busy = Some("load");
                }
                (_, Err(e)) => f.error = Some(friendly(&e)),
                _ => {}
            }
        }
        let mut close = false;
        let mut run: Option<(&'static str, Vec<String>)> = None;
        let m = egui::Modal::new(egui::Id::unique("finder_versions"))
            .frame(egui::Frame::popup(&ctx.global_style()).inner_margin(egui::Margin::same(20)).corner_radius(12))
            .show(ctx, |ui| {
                let p = pal(ui);
                ui.set_width(640.0);
                ui.heading(with_icon(ph::CLOCK_COUNTER_CLOCKWISE, &format!("Previous Versions: {}", f.item.name)));
                ui.label(
                    RichText::new("The NAS keeps earlier versions of each file. Open or save a copy, or restore one: it becomes the newest version and the current one stays in the list.")
                        .color(p.text2),
                );
                ui.add_space(8.0);
                if let Some(d) = f.data.clone() {
                    let writable = d["writable"].as_bool().unwrap_or(false);
                    let list = d["versions"].as_array().cloned().unwrap_or_default();
                    egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                        egui::Grid::new("versions_grid")
                            .num_columns(4)
                            .striped(true)
                            .min_row_height(30.0)
                            .spacing([14.0, 4.0])
                            .show(ui, |ui| {
                                ui.label(RichText::new("Saved").strong());
                                ui.label(RichText::new("By").strong());
                                ui.label(RichText::new("Size").strong());
                                ui.label("");
                                ui.end_row();
                                for (i, v) in list.iter().enumerate() {
                                    let id = v["id"].as_u64().unwrap_or(0);
                                    let when = date_of(v["created"].as_u64().unwrap_or(0));
                                    if i == 0 {
                                        ui.label(RichText::new(format!("{when}  (current)")).strong());
                                    } else {
                                        ui.label(&when);
                                    }
                                    ui.label(v["editor"].as_str().unwrap_or(""));
                                    ui.label(fmt::size(v["size"].as_u64().unwrap_or(0)));
                                    ui.horizontal(|ui| {
                                        ui.add_enabled_ui(f.busy.is_none(), |ui| {
                                            if ui.button(with_icon(ph::EYE, "Open")).clicked() {
                                                let dir = std::env::temp_dir().join("sdrive-versions");
                                                let _ = std::fs::create_dir_all(&dir);
                                                let (stem, ext) = match f.item.name.rsplit_once('.') {
                                                    Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
                                                    _ => (f.item.name.clone(), String::new()),
                                                };
                                                let to = dir.join(format!("{stem} (version {id}){ext}"));
                                                let _ = std::fs::remove_file(&to);
                                                run = Some((
                                                    "open",
                                                    vec![
                                                        "versions".into(),
                                                        format!("id:{}", f.item.id),
                                                        "--get".into(),
                                                        id.to_string(),
                                                        "--to".into(),
                                                        to.display().to_string(),
                                                    ],
                                                ));
                                            }
                                            if ui.button(with_icon(ph::DOWNLOAD_SIMPLE, "Save Copy")).clicked() {
                                                run = Some((
                                                    "save",
                                                    vec!["versions".into(), format!("id:{}", f.item.id), "--get".into(), id.to_string()],
                                                ));
                                            }
                                            if i > 0
                                                && ui
                                                    .add_enabled(writable, egui::Button::new(with_icon(ph::ARROW_COUNTER_CLOCKWISE, "Restore")))
                                                    .on_disabled_hover_text("This on-demand folder is read-only in SDrive")
                                                    .clicked()
                                            {
                                                f.confirm_restore = Some((id, when.clone()));
                                            }
                                        });
                                    });
                                    ui.end_row();
                                }
                            });
                    });
                } else if f.busy.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Asking the NAS…");
                    });
                }
                if let Some((id, when)) = f.confirm_restore.clone() {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(p.card)
                        .corner_radius(8)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(format!("Restore the version saved {when}? It becomes the current version on the NAS (and on every Mac that syncs it)."));
                            ui.horizontal(|ui| {
                                if ui.add(primary("Restore")).clicked() {
                                    run = Some((
                                        "restore",
                                        vec!["versions".into(), format!("id:{}", f.item.id), "--restore".into(), id.to_string()],
                                    ));
                                    f.confirm_restore = None;
                                }
                                if ui.button("Cancel").clicked() {
                                    f.confirm_restore = None;
                                }
                            });
                        });
                }
                if let Some(e) = &f.error {
                    ui.label(RichText::new(e).color(p.red));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Done").clicked() {
                        close = true;
                    }
                    if let Some(what) = f.busy {
                        ui.spinner();
                        ui.label(match what {
                            "open" => "Downloading…",
                            "save" => "Saving…",
                            "restore" => "Restoring…",
                            _ => "",
                        });
                    }
                });
            });
        if let Some((what, rest)) = run {
            let refs: Vec<&str> = rest.iter().map(String::as_str).collect();
            f.busy = Some(what);
            f.error = None;
            spawn_cli(f.item.cli(&refs), None, f.load.clone(), ctx.clone());
        }
        if close || (m.should_close() && f.busy.is_none()) {
            self.versions = None;
        }
    }
}
