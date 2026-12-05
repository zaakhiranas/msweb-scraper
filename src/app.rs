//! egui front-end: two menus (Login, Library) plus a background worker.

use crate::crawl::{self, Progress};
use crate::db::Db;
use crate::model::{human_size, sort_key, Node, Planned};
use crate::net::Session;
use crate::store::{self, Settings};
use eframe::egui::{self, Color32, RichText};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

#[derive(PartialEq, Eq, Clone, Copy)]
enum View {
    Tree,
    List,
}

impl View {
    fn from_str(v: &str) -> Self {
        match v {
            "list" => View::List,
            _ => View::Tree,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            View::Tree => "tree",
            View::List => "list",
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Login,
    Library,
}

/// Secondary text that stays readable on both themes.
fn dim_color(light: bool) -> Color32 {
    if light { Color32::from_rgb(64, 64, 72) } else { Color32::from_rgb(196, 202, 212) }
}

/// Tertiary text (dates, categories, hints).
fn faint_color(light: bool) -> Color32 {
    if light { Color32::from_rgb(105, 105, 115) } else { Color32::from_rgb(150, 158, 172) }
}

fn good_color(light: bool) -> Color32 {
    if light { Color32::from_rgb(22, 120, 60) } else { Color32::from_rgb(120, 200, 120) }
}

fn bad_color(light: bool) -> Color32 {
    if light { Color32::from_rgb(170, 30, 30) } else { Color32::from_rgb(230, 110, 110) }
}

/// egui visuals for the configured theme.
fn apply_theme(ctx: &egui::Context, light: bool) {
    let mut style = (*ctx.style()).clone();
    style.visuals = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    ctx.set_style(style);
}

pub struct App {
    light: bool,
    settings: Settings,
    tab: Tab,
    password: String,
    session: Option<Session>,
    login_status: Option<(String, bool)>,
    login_rx: Option<mpsc::Receiver<Result<Session, String>>>,
    prog: Arc<Progress>,
    db: Arc<Db>,
    plan: Arc<Mutex<Vec<Planned>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    disk_tree: Option<Node>,
    disk_root_seen: String,
    search: String,
    view: View,
    /// Bumped on refresh so every folder starts collapsed again.
    tree_gen: u64,
    /// Library filter: empty = show everything.
    filter_cats: std::collections::BTreeSet<String>,
    /// Two-step confirmation for "Remove missing entries".
    prune_confirm: bool,
    /// Two-step confirmation for "Clear database".
    clear_confirm: bool,
    clear_msg: String,
    /// Flat file list, rebuilt only when the tree or the query changes.
    list_cache: Vec<(String, String, String, u64, PathBuf)>,
    list_key: (u64, String, String),
    show_log: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut settings = Settings::load();
        if let Ok(theme) = std::env::var("MSWEB_THEME") {
            settings.theme = theme;
        }
        let light = settings.is_light();
        let settings_view = settings.view.clone();
        apply_theme(&cc.egui_ctx, light);
        let disk_root_seen = settings.output_dir.clone();
        let db = {
            let path = store::index_path();
            match Db::open(&path) {
                Ok(db) => Arc::new(db),
                Err(e) => {
                    eprintln!("index unavailable ({e}); using a temporary one");
                    Arc::new(Db::in_memory().expect("in-memory sqlite"))
                }
            }
        };
        let mut app = Self {
            light,
            settings,
            tab: if std::env::var("MSWEB_TAB").as_deref() == Ok("library") { Tab::Library } else { Tab::Login },
            password: String::new(),
            session: None,
            login_status: None,
            login_rx: None,
            prog: Arc::new(Progress::default()),
            db,
            plan: Arc::new(Mutex::new(Vec::new())),
            worker: None,
            disk_tree: None,
            disk_root_seen,
            search: std::env::var("MSWEB_Q").unwrap_or_default(),
            view: {
                let stored = std::env::var("MSWEB_VIEW").unwrap_or_else(|_| settings_view.clone());
                View::from_str(&stored)
            },
            tree_gen: 0,
            filter_cats: Default::default(),
            prune_confirm: false,
            clear_confirm: false,
            clear_msg: String::new(),
            list_cache: Vec::new(),
            list_key: (u64::MAX, String::new(), String::new()),
            show_log: false,
        };
        app.refresh_disk_tree();
        app
    }

    fn refresh_disk_tree(&mut self) {
        let root = PathBuf::from(&self.settings.output_dir);
        self.disk_root_seen = self.settings.output_dir.clone();
        self.disk_tree = if root.is_dir() { Some(Node::from_disk(&root, &self.db.meta())) } else { None };
    }

    /// Re-read the folder and collapse every branch.
    fn refresh_and_collapse(&mut self) {
        self.refresh_disk_tree();
        self.tree_gen = self.tree_gen.wrapping_add(1);
    }

    /// Files under `node`, newest first, as (folder, name, size, path).
    fn flat_files(&mut self, root: &Node, query: &str) -> &Vec<(String, String, String, u64, PathBuf)> {
        let cats: String = self.filter_cats.iter().cloned().collect::<Vec<_>>().join("|");
        let key = (self.tree_gen, query.to_string(), cats);
        if self.list_key == key {
            return &self.list_cache;
        }
        let mut out = Vec::new();
        collect_files(root, "", query, &self.filter_cats, &mut out);
        out.sort_by(|a, b| sort_key(&b.1).cmp(&sort_key(&a.1)));
        self.list_cache = out;
        self.list_key = key;
        &self.list_cache
    }

    fn busy(&self) -> bool {
        self.worker.as_ref().map(|w| !w.is_finished()).unwrap_or(false)
    }

    // ---------------------------------------------------------------- login

    fn do_login(&mut self) {
        if self.login_rx.is_some() {
            return;
        }
        let base = self.settings.base_url.clone();
        let user = self.settings.user_id.trim().to_string();
        let pass = self.password.clone();
        let lang = self.settings.lang.clone();
        if user.is_empty() || pass.is_empty() {
            self.login_status = Some(("Enter the username and password".into(), false));
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.login_rx = Some(rx);
        self.login_status = Some(("Connecting...".into(), true));
        std::thread::spawn(move || {
            let res = Session::login(&base, &user, &pass, &lang).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
    }

    fn poll_login(&mut self) {
        let Some(rx) = &self.login_rx else { return };
        match rx.try_recv() {
            Ok(Ok(sess)) => {
                self.login_status = Some((format!("Logged in as {}", sess.user), true));
                self.session = Some(sess);
                self.password.clear();
                Settings::save(&self.settings);
                self.tab = Tab::Library;
                self.login_rx = None;
            }
            Ok(Err(e)) => {
                self.login_status = Some((e, false));
                self.login_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.login_status = Some(("Login thread stopped unexpectedly".into(), false));
                self.login_rx = None;
            }
        }
    }

    // --------------------------------------------------------------- worker

    fn spawn_scan_then_download(&mut self) {
        let Some(sess) = self.session.clone() else {
            self.prog.say("not logged in");
            return;
        };
        if self.busy() {
            return;
        }
        self.prog.reset();
        self.tab = Tab::Library;

        let settings = self.settings.clone();
        let prog = self.prog.clone();
        let plan = self.plan.clone();
        let db = self.db.clone();
        self.worker = Some(std::thread::spawn(move || {
            let rules = settings.rules.clone();
            let enabled = settings.enabled_set();
            let opts = settings.opts();
            prog.phase("Scanning the Product Information menu");
            match crawl::discover(&sess, &rules, &enabled, &opts, &prog) {
                Ok(mut items) => {
                    let root = PathBuf::from(&settings.output_dir);
                    let _ = std::fs::create_dir_all(&root);
                    crawl::reindex_missing(&db, &root, &mut items, &prog);
                    let planned: std::collections::HashSet<String> =
                        items.iter().map(|p| p.url.clone()).collect();
                    let pruned = db.prune_missing(&root, &planned);
                    if pruned > 0 {
                        prog.say(format!("pruned {pruned} index entries whose files are gone"));
                    }
                    prog.say(format!("plan ready: {} files", items.len()));
                    *plan.lock().unwrap() = items.clone();
                    if prog.cancelled() || items.is_empty() {
                        prog.phase("Nothing to download");
                        return;
                    }
                    let root = PathBuf::from(&settings.output_dir);
                    if let Err(e) = std::fs::create_dir_all(&root) {
                        prog.say(format!("cannot create {}: {e}", root.display()));
                        return;
                    }
                    crawl::fetch(&sess, &db, &root, &mut items, crawl::DOWNLOAD_THREADS, &prog);
                    *plan.lock().unwrap() = items;
                }
                Err(e) => prog.phase(format!("Scan failed: {e:#}")),
            }
        }));
    }

    // ------------------------------------------------------------------- ui

    fn ui_login(&mut self, ui: &mut egui::Ui) {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            ui.heading("MS-WEB document scraper");
            ui.label(RichText::new("Sign in, then choose what to fetch.").color(faint_color(self.light)));
        });
        ui.add_space(18.0);

        let width = 520.0_f32.min(ui.available_width());
        let pad = ((ui.available_width() - width) / 2.0).max(0.0);
        ui.horizontal(|ui| {
            ui.add_space(pad);
            ui.allocate_ui_with_layout(
                egui::vec2(width, ui.available_height()),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(width - 24.0);
                        egui::Grid::new("login_grid").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                            ui.label("Server");
                            ui.add(egui::TextEdit::singleline(&mut self.settings.base_url).desired_width(f32::INFINITY));
                            ui.end_row();

                            ui.label("Username");
                            ui.add(egui::TextEdit::singleline(&mut self.settings.user_id).desired_width(f32::INFINITY));
                            ui.end_row();

                            ui.label("Password");
                            ui.add(egui::TextEdit::singleline(&mut self.password).password(true).desired_width(f32::INFINITY));
                            ui.end_row();

                            ui.label("Language");
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut self.settings.lang, "en".to_string(), "English");
                                ui.selectable_value(&mut self.settings.lang, "jp".to_string(), "Japanese");
                            });
                            ui.end_row();
                        });

                        ui.add_space(10.0);
                        let label = if self.login_rx.is_some() { "Signing in..." } else { "Sign in" };
                        if ui
                            .add_enabled(self.login_rx.is_none(), egui::Button::new(label).min_size(egui::vec2(120.0, 28.0)))
                            .clicked()
                        {
                            self.do_login();
                        }

                        if let Some((msg, ok)) = &self.login_status {
                            ui.add_space(8.0);
                            let color = if *ok { good_color(self.light) } else { bad_color(self.light) };
                            ui.label(RichText::new(msg).color(color));
                        }
                    });
                },
            );
        });
    }

    fn ui_library(&mut self, ctx: &egui::Context) {
        let fill = ctx.style().visuals.panel_fill;
        egui::SidePanel::left("controls")
            .resizable(false)
            .exact_width(380.0)
            .frame(
                egui::Frame::none()
                    .fill(fill)
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.ui_controls(ui));
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(fill)
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| self.ui_tree(ui));
    }

    fn ui_controls(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        ui.heading("Download");
        ui.label(RichText::new("Reads only the Product Information menu.").small());
        ui.add_space(10.0);

        ui.label(RichText::new("Save folder").small().strong());
        let field_w = (ui.available_width() - 108.0).max(140.0);
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.settings.output_dir).desired_width(field_w));
            if ui.button("Browse").clicked() {
                if let Some(dir) = store::pick_folder(&self.settings.output_dir) {
                    self.settings.output_dir = dir;
                    Settings::save(&self.settings);
                    self.refresh_disk_tree();
                }
            }
        });
        ui.horizontal(|ui| {
            if ui.small_button("Open folder").clicked() {
                store::open_path(&PathBuf::from(&self.settings.output_dir));
            }
            if ui.small_button("Reset path").clicked() {
                self.settings.output_dir = store::default_output_dir().display().to_string();
                Settings::save(&self.settings);
                self.refresh_disk_tree();
            }
        });

        ui.add_space(12.0);
        ui.label(RichText::new("What to scrape").small().strong());
        for rule in self.settings.rules.clone() {
            let mut on = self.settings.enabled.contains(&rule.id);
            if ui.checkbox(&mut on, &rule.label).changed() {
                if on {
                    self.settings.enabled.push(rule.id.clone());
                } else {
                    self.settings.enabled.retain(|id| id != &rule.id);
                }
            }
        }
        ui.checkbox(&mut self.settings.include_other, "Also save unmatched files as 'Other'")
            .on_hover_text("Off = only the ticked categories are downloaded");

        ui.add_space(14.0);
        ui.horizontal(|ui| {
            let can_start = self.session.is_some() && !self.busy();
            if ui
                .add_enabled(can_start, egui::Button::new(RichText::new("Scan and download").strong()).min_size(egui::vec2(170.0, 32.0)))
                .on_disabled_hover_text("Sign in on the Login tab first")
                .clicked()
            {
                self.spawn_scan_then_download();
            }
            if ui.add_enabled(self.busy(), egui::Button::new("Cancel").min_size(egui::vec2(70.0, 32.0))).clicked() {
                self.prog.cancel.store(true, Ordering::Relaxed);
                self.prog.say("cancel requested");
            }
        });

        ui.add_space(12.0);
        let done = self.prog.done.load(Ordering::Relaxed);
        let total = self.prog.total.load(Ordering::Relaxed);
        let frac = if total == 0 { 0.0 } else { done as f32 / total as f32 };
        ui.add(egui::ProgressBar::new(frac).desired_height(14.0));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{done} of {total} files")).small());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(human_size(self.prog.bytes.load(Ordering::Relaxed))).small().color(faint_color(self.light)));
            });
        });
        ui.label(RichText::new(self.prog.phase.lock().unwrap().clone()).small().color(faint_color(self.light)));
        ui.label(
            RichText::new(format!(
                "pages {} · found {} · new {} · unchanged {} · failed {}",
                self.prog.pages.load(Ordering::Relaxed),
                self.prog.planned.load(Ordering::Relaxed),
                self.prog.saved.load(Ordering::Relaxed),
                self.prog.unchanged.load(Ordering::Relaxed),
                self.prog.failed.load(Ordering::Relaxed)
            ))
            .small()
            .color(faint_color(self.light)),
        );

        {
            let plan = self.plan.lock().unwrap();
            if !plan.is_empty() {
                let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
                for item in plan.iter() {
                    *counts.entry(item.category.as_str()).or_default() += 1;
                }
                let summary = counts.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(" · ");
                ui.label(RichText::new(summary).small().color(faint_color(self.light)));
            }
        }

        ui.add_space(10.0);
        ui.checkbox(&mut self.show_log, "Show activity log");
        if self.show_log {
            egui::ScrollArea::vertical().max_height(200.0).stick_to_bottom(true).show(ui, |ui| {
                let log = self.prog.log.lock().unwrap();
                for line in log.iter().rev().take(200).collect::<Vec<_>>().into_iter().rev() {
                    ui.label(RichText::new(line).monospace().size(11.0));
                }
            });
        }

        ui.add_space(10.0);
        ui.label(
            RichText::new(format!("index: {} documents · {}", self.db.count(), human_size(self.db.total_bytes())))
                .small()
                .color(faint_color(self.light)),
        );

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(RichText::new("Maintenance").small().strong());
        let busy = self.busy();
        let mut prune_msg: Option<String> = None;
        ui.horizontal(|ui| {
            if self.prune_confirm {
                ui.label(RichText::new("Drop entries whose file is gone?").small().strong());
                if ui.small_button("Yes, remove").clicked() {
                    let keep: std::collections::HashSet<String> =
                        self.plan.lock().unwrap().iter().map(|p| p.url.clone()).collect();
                    let n = self
                        .db
                        .prune_missing(std::path::Path::new(&self.settings.output_dir), &keep);
                    prune_msg = Some(format!("{n} entries removed — their files are not on disk"));
                    self.prune_confirm = false;
                }
                if ui.small_button("Cancel").clicked() {
                    self.prune_confirm = false;
                }
            } else if self.clear_confirm {
                ui.label(RichText::new("Clear the index?").small().strong());
                if ui.small_button("Yes, clear").clicked() {
                    let removed = self.db.clear();
                    prune_msg = Some(format!("index cleared — {removed} documents removed"));
                    self.clear_confirm = false;
                    self.refresh_disk_tree();
                }
                if ui.small_button("Cancel").clicked() {
                    self.clear_confirm = false;
                }
            } else {
                ui.add_enabled_ui(!busy, |ui| {
                    if ui
                        .small_button("Remove missing entries")
                        .on_hover_text("Drops index rows whose file is not on disk any more")
                        .on_disabled_hover_text("Finish the download first: queued files would be dropped")
                        .clicked()
                    {
                        self.clear_msg.clear();
                        self.prune_confirm = true;
                    }
                });
                if ui
                    .small_button("Clear database")
                    .on_hover_text("Empties the index (titles, dates, version history). Files on disk are kept."
                        .to_string()
                        + " The next scan re-downloads everything.")
                    .clicked()
                {
                    self.clear_msg.clear();
                    self.clear_confirm = true;
                }
            }
        });
        if let Some(msg) = prune_msg {
            self.clear_msg = msg;
        }
        if !self.clear_msg.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(&self.clear_msg).small().color(faint_color(self.light)))
                    .wrap(),
            );
        }
    }

    fn ui_tree(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Library");
            ui.add_space(8.0);
            for (v, label) in [(View::Tree, "Tree"), (View::List, "List")] {
                if ui.selectable_value(&mut self.view, v, label).clicked() {
                    self.settings.view = v.as_str().to_string();
                    Settings::save(&self.settings);
                }
            }
            ui.add_space(10.0);
            let hint = "Search folder or file";
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(hint)
                    .desired_width(280.0),
            );
            if !self.search.is_empty() && ui.small_button("clear").clicked() {
                self.search.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Refresh").clicked() {
                    self.refresh_and_collapse();
                }
                if ui.button("Open folder").clicked() {
                    store::open_path(&PathBuf::from(&self.settings.output_dir));
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label(RichText::new("Filter").small().color(faint_color(self.light)));
            for (short, full) in [
                ("Technical Information", "Technical Information"),
                ("Manual", "Manual"),
                ("Software", "Software Download"),
                ("Bond", "Authorization Bond"),
            ] {
                let mut on = self.filter_cats.contains(full);
                if ui.checkbox(&mut on, short).on_hover_text(full).changed() {
                    if on {
                        self.filter_cats.insert(full.to_string());
                    } else {
                        self.filter_cats.remove(full);
                    }
                }
            }
            if !self.filter_cats.is_empty() && ui.small_button("clear filters").clicked() {
                self.filter_cats.clear();
            }
        });

        if self.disk_root_seen != self.settings.output_dir {
            self.refresh_disk_tree();
        }

        ui.separator();
        let Some(root) = self.disk_tree.clone() else {
            ui.add_space(20.0);
            let msg = if self.session.is_none() {
                "Sign in first, then press 'Scan and download'."
            } else {
                "Nothing downloaded yet in this folder."
            };
            ui.label(RichText::new(msg).color(faint_color(self.light)));
            return;
        };

        let query = self.search.trim().to_lowercase();
        let cats = self.filter_cats.clone();
        let shown = if query.is_empty() && cats.is_empty() {
            Some(root.clone())
        } else {
            filter_tree(&root, &query, &cats)
        };

        match self.view {
            View::List => {
                self.ui_list(ui, &root, &query);
                return;
            }
            View::Tree => {}
        }

        match shown {
            None => {
                ui.add_space(20.0);
                ui.label(RichText::new(format!("No folder or file matches \"{}\".", self.search.trim())).color(faint_color(self.light)));
            }
            Some(node) => {
                ui.label(
                    RichText::new(format!(
                        "{} folders · {} files · {}{}",
                        node.dir_count(),
                        node.file_count(),
                        human_size(node.total_bytes()),
                        if query.is_empty() { String::new() } else { " matched".to_string() }
                    ))
                    .small()
                    .color(faint_color(self.light)),
                );
                let gen = self.tree_gen;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    show_tree(ui, &node, 0, &query, gen, "", self.light);
                });
            }
        }
    }
}

/// Colour and short label for a file-type badge.
impl App {
    /// Flat, searchable file table: date, name, folder, size.
    fn ui_list(&mut self, ui: &mut egui::Ui, root: &Node, query: &str) {
        let _ = self.flat_files(root, query);
        let items = std::mem::take(&mut self.list_cache);
        ui.label(
            RichText::new(format!("{} files · newest first", items.len()))
                .small()
                .color(faint_color(self.light)),
        );
        let row_h = 36.0;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, row_h, items.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 1.0;
            for i in range {
                let (folder, name, title, size, path) = &items[i];
                let label = if title.is_empty() { name.as_str() } else { title.as_str() };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(sort_key(name)).monospace().size(10.0).color(faint_color(self.light)));
                    let resp = ui.link(RichText::new(label).size(12.5));
                    if resp.clicked() {
                        store::open_path(path);
                    }
                    resp.on_hover_text(format!("{folder}/{name}"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(human_size(*size)).small().color(faint_color(self.light)));
                    });
                });
                let mut sub = format!("{folder}/{name}");
                if sub.chars().count() > 110 {
                    sub = format!("{}…", sub.chars().take(109).collect::<String>());
                }
                ui.horizontal(|ui| {
                    ui.add_space(84.0);
                    ui.label(RichText::new(sub).monospace().size(10.5).color(dim_color(self.light)));
                });
            }
        });
        self.list_cache = items;
    }
}

/// Collect files as (folder, name, size, path); a folder that matches the query
/// keeps everything below it.
fn cat_passes(cats: &std::collections::BTreeSet<String>, file: &crate::model::FileInfo) -> bool {
    cats.is_empty() || cats.contains(&file.category)
}

fn collect_files(
    node: &Node,
    prefix: &str,
    query: &str,
    cats: &std::collections::BTreeSet<String>,
    out: &mut Vec<(String, String, String, u64, PathBuf)>,
) {
    for (name, dir) in &node.dirs {
        let here = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        let folder_matches = !query.is_empty() && name.to_lowercase().contains(query);
        collect_files(dir, &here, if folder_matches { "" } else { query }, cats, out);
    }
    for f in &node.files {
        if cat_passes(cats, f)
            && (query.is_empty()
                || prefix.to_lowercase().contains(query)
                || f.name.to_lowercase().contains(query)
                || f.title.to_lowercase().contains(query))
        {
            out.push((prefix.to_string(), f.name.clone(), f.title.clone(), f.size, f.path.clone()));
        }
    }
}

/// Keep only branches whose folder or file name matches; a matching folder keeps
/// its whole subtree.
fn filter_tree(node: &Node, query: &str, cats: &std::collections::BTreeSet<String>) -> Option<Node> {
    let mut out = Node::new(node.name.clone());
    for (name, dir) in &node.dirs {
        // A folder whose name matches keeps every file below it, but the category
        // filter still applies (same rule as collect_files).
        let folder_matches = !query.is_empty() && name.to_lowercase().contains(query);
        let pass_down = if folder_matches { "" } else { query };
        if let Some(child) = filter_tree(dir, pass_down, cats) {
            out.dirs.insert(name.clone(), child);
        }
    }
    out.files = node
        .files
        .iter()
        .filter(|f| {
            cat_passes(cats, f) && (f.name.to_lowercase().contains(query) || f.title.to_lowercase().contains(query))
        })
        .cloned()
        .collect();
    if out.files.is_empty() && out.dirs.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn show_tree(ui: &mut egui::Ui, node: &Node, depth: usize, query: &str, gen: u64, path: &str, light: bool) {
    for (name, dir) in &node.dirs {
        let n = dir.file_count();
        let label = format!("{name}   ({n} {})", if n == 1 { "file" } else { "files" });
        let here = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
        // A search opens the branches that matched; otherwise everything starts closed.
        let open = !query.is_empty() && n > 0;
        egui::CollapsingHeader::new(label)
            .id_salt(format!("{}|{here}", gen))
            .default_open(open)
            .show(ui, |ui| {
                show_tree(ui, dir, depth + 1, query, gen, &here, light);
            });
    }
    for file in &node.files {
        let has_title = !file.title.is_empty();
        ui.horizontal(|ui| {
            let label = if has_title { file.title.as_str() } else { file.name.as_str() };
            let text = if has_title {
                RichText::new(label).size(12.5)
            } else {
                RichText::new(label).monospace().size(12.0)
            };
            let resp = ui.link(text);
            if resp.clicked() {
                store::open_path(&file.path);
            }
            resp.on_hover_text(format!("{}", file.path.display()));
            if file.size > 0 {
                ui.label(RichText::new(human_size(file.size)).small().color(faint_color(light)));
            }
            if has_title {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(&file.category).small().color(faint_color(light)));
                });
            }
        });
        if has_title {
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                ui.label(RichText::new(&file.name).monospace().size(10.5).color(dim_color(light)));
            });
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_login();

        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }

        if let Some(handle) = &self.worker {
            if handle.is_finished() {
                self.worker = None;
                self.refresh_and_collapse();
            }
        }

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Login, "Login");
                ui.selectable_value(&mut self.tab, Tab::Library, "Library");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.light { "Dark" } else { "Light" };
                    if ui.button(label).on_hover_text("Switch between light and dark").clicked() {
                        self.light = !self.light;
                        self.settings.theme = if self.light { "light".into() } else { "dark".into() };
                        Settings::save(&self.settings);
                        apply_theme(ctx, self.light);
                    }
                    ui.separator();
                    let (text, color) = if self.session.is_some() {
                        ("online", good_color(self.light))
                    } else if self.light {
                        ("offline", Color32::from_rgb(150, 105, 20))
                    } else {
                        ("offline", Color32::from_rgb(200, 160, 90))
                    };
                    ui.label(RichText::new(text).small().color(color));
                    if self.session.is_some() {
                        ui.label(RichText::new(format!("as {}", self.settings.user_id)).small().color(faint_color(self.light)));
                    }
                });
            });
            ui.add_space(4.0);
        });

        match self.tab {
            Tab::Login => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.ui_login(ui));
                });
            }
            Tab::Library => self.ui_library(ctx),
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Enter) && self.tab == Tab::Login && self.login_rx.is_none()) {
            self.do_login();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FileInfo;

    fn tree() -> Node {
        let mut root = Node::new("root");
        let mut gmdss = Node::new("GMDSS");
        let mut vhf = Node::new("Marine VHF Radiotelephone");
        let mut model = Node::new("JHS-800S");
        let mut manual = Node::new("Manual");
        manual.files.push(FileInfo { name: "2023-11-20-jd1423.pdf".into(), size: 10, title: "Service News: waterproofing".into(), category: "Manual".into(), path: "/x/a".into() });
        model.dirs.insert("Manual".into(), manual);
        vhf.dirs.insert("JHS-800S".into(), model);
        gmdss.dirs.insert("Marine VHF Radiotelephone".into(), vhf);
        root.dirs.insert("GMDSS".into(), gmdss);
        let mut radar = Node::new("RADAR");
        radar.files.push(FileInfo { name: "2026-11-20-jmr.pdf".into(), size: 20, title: "Instruction manual".into(), category: "Technical Information".into(), path: "/x/b".into() });
        root.dirs.insert("RADAR".into(), radar);
        root
    }

    #[test]
    fn search_keeps_ancestors_of_matching_files() {
        let out = filter_tree(&tree(), "jd1423", &Default::default()).expect("match");
        assert_eq!(out.file_count(), 1);
        assert!(out.dirs["GMDSS"].dirs["Marine VHF Radiotelephone"].dirs.contains_key("JHS-800S"));
        assert!(!out.dirs.contains_key("RADAR"));
    }

    #[test]
    fn search_on_folder_name_keeps_whole_subtree() {
        let out = filter_tree(&tree(), "radar", &Default::default()).expect("match");
        assert_eq!(out.file_count(), 1);
        assert!(out.dirs.contains_key("RADAR"));
        assert!(!out.dirs.contains_key("GMDSS"));
    }

    #[test]
    fn category_filter_keeps_only_ticked_categories() {
        let mut cats = std::collections::BTreeSet::new();
        cats.insert("Manual".to_string());
        let out = filter_tree(&tree(), "", &cats).expect("manual files");
        assert_eq!(out.file_count(), 1, "only the Manual document survives");
        let flat = {
            let mut v = Vec::new();
            collect_files(&tree(), "", "", &cats, &mut v);
            v
        };
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].1, "2023-11-20-jd1423.pdf");
    }

    #[test]
    fn empty_category_filter_shows_everything() {
        let cats = std::collections::BTreeSet::new();
        let out = filter_tree(&tree(), "", &cats).expect("all files");
        assert_eq!(out.file_count(), 2);
    }

    #[test]
    fn search_without_match_returns_none() {
        assert!(filter_tree(&tree(), "zzz", &Default::default()).is_none());
    }
}
