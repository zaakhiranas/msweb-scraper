//! Crawl, classify, plan and download for MS-WEB.
//!
//! The site shape (verified against the live app):
//!   product/                      -> `<a href="./category.php?c=1">GMDSS</a>`
//!   product/category.php?c=1      -> `<div class="category_title">Marine VHF Radiotelephone</div>`
//!                                    `<div class="category_model"><a href="./product.php?id=2108">JHS-800S</a></div>`
//!   product/product.php?id=2108   -> `<div class="product_section">Technical Information</div>`
//!                                    `<a class="download" href="./tqinfo/download.php?sid=6056&product_id=2108">FSN230005</a>`
//!
//! There is no folder path in the URLs: the hierarchy comes from link text and
//! section titles. The crawler carries a breadcrumb down the queue, and the real
//! file name is taken from the `Content-Disposition` header at download time.

use crate::db::{Db, Record};
use crate::model::{CategoryRule, Planned};
use crate::net::{Fetch, Session};
use anyhow::Result;
use chrono::Local;
use percent_encoding::percent_decode_str;
use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use url::Url;

pub const DOC_EXTS: &[&str] = &[
    "pdf", "zip", "exe", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "txt", "rtf", "rar",
    "7z", "iso", "bin", "dat", "hex", "mot", "tar", "gz", "msi", "cab", "dwg", "dxf",
];

/// Class names that act as headings on this site.
const HEADING_CLASSES: &[&str] = &["category_title", "product_section", "section_title", "group_title", "item_title"];

/// Navigation labels that must never become a folder.
const NOISE_CRUMBS: &[&str] = &[
    "top", "home", "product information", "all", "menu", "back", "next", "prev", "previous",
    "logout", "login", "search", "details", "detail", "what's new", "update", "subject", "product",
    "model", "category",
];

const BLOCKED_LABELS: &[&str] = &[
    "logout", "log out", "sign out", "login", "password", "remind", "user id", "notice", "news",
    "what's new", "contact", "help", "faq", "site map", "sitemap", "terms", "privacy", "copyright",
    "inquiry", "about us", "company profile", "recruit", "preferences",
];

const SKIP_SEGMENTS: &[&str] = &[
    "msdroot", "www.msweb.jp", "https:", "http:", "lib_org", "lib_custom", "css", "js", "img",
    "images", "index.php", "login.php", "logout.php",
];

/// URL segments that are navigation, never folders.
const URL_NOISE: &[&str] = &["product", "products", "top", "home", "detail", "details", "category", "menu", "page", "pages"];

/// Leading folders that are storage detail, not product structure.
const CONTAINER_SEGMENTS: &[&str] = &[
    "pdf", "doc", "docs", "document", "documents", "file", "files", "data", "contents", "download",
    "downloads", "attach", "uploads",
];

/// Words that would classify every file if left in the match text.
const STOP_TOKENS: &[&str] = &["download", "downloads", "php", "file", "files", "get", "data", "contents", "attach", "index", "menu"];

/// URL segments the site uses for each document type.
fn category_from_segment(url: &Url) -> Option<&'static str> {
    for seg in url.path_segments()? {
        match seg.to_ascii_lowercase().as_str() {
            "tqinfo" => return Some("Technical Information"),
            "manual" | "manuals" => return Some("Manual"),
            "software" | "soft" => return Some("Software Download"),
            "bond" | "authorization" | "authorisation" => return Some("Authorization Bond"),
            _ => {}
        }
    }
    None
}

/// Fixed performance budget: enough to cover the whole catalogue in one pass.
pub const MAX_PAGES: usize = 2000;
pub const PAGE_THREADS: usize = 12;
pub const DOWNLOAD_THREADS: usize = 16;

/// Tunables that stay internal (no UI knobs).
#[derive(Clone, Debug)]
pub struct CrawlOpts {
    /// Entry page: the Product Information menu.
    pub start_rel: String,
    pub max_pages: usize,
    pub max_depth: usize,
    pub include_other: bool,
}

impl Default for CrawlOpts {
    fn default() -> Self {
        Self { start_rel: "product/".into(), max_pages: MAX_PAGES, max_depth: 6, include_other: false }
    }
}

impl CrawlOpts {
    pub fn with_other(mut self, include_other: bool) -> Self {
        self.include_other = include_other;
        self
    }
}

/// Progress shared with the UI thread.
#[derive(Default)]
pub struct Progress {
    pub phase: Mutex<String>,
    pub log: Mutex<Vec<String>>,
    pub pages: AtomicUsize,
    pub planned: AtomicUsize,
    pub done: AtomicUsize,
    pub total: AtomicUsize,
    pub bytes: AtomicU64,
    pub failed: AtomicUsize,
    pub unchanged: AtomicUsize,
    pub saved: AtomicUsize,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn say(&self, msg: impl Into<String>) {
        let mut log = self.log.lock().unwrap();
        log.push(msg.into());
        if log.len() > 800 {
            log.drain(..300);
        }
    }
    pub fn phase(&self, msg: impl Into<String>) {
        *self.phase.lock().unwrap() = msg.into();
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn reset(&self) {
        self.cancel.store(false, Ordering::Relaxed);
        for c in [&self.pages, &self.planned, &self.done, &self.total, &self.failed, &self.unchanged, &self.saved] {
            c.store(0, Ordering::Relaxed);
        }
        self.bytes.store(0, Ordering::Relaxed);
        self.log.lock().unwrap().clear();
        self.phase("Idle".to_string());
    }
}

/// Default category rules; keywords are matched as lowercase substrings.
pub fn default_rules() -> Vec<CategoryRule> {
    let mk = |id: &str, label: &str, kw: &[&str]| CategoryRule {
        id: id.into(),
        label: label.into(),
        keywords: kw.iter().map(|s| s.to_string()).collect(),
    };
    vec![
        mk(
            "tech",
            "Technical Information",
            &["technical information", "technical info", "tech info", "specification", "datasheet", "data sheet", "outline", "dimension"],
        ),
        mk(
            "manual",
            "Manual",
            &["manual", "instruction", "operation", "operator", "maintenance", "service", "repair", "installation", "guide"],
        ),
        mk(
            "software",
            "Software Download",
            &["software", "firmware", "upgrade", "update", "driver", "utility", "installer", "setup", "tool", "program", ".zip", ".exe"],
        ),
        mk(
            "bond",
            "Authorization Bond",
            &["authorization", "authorisation", "bond", "certificate", "certification", "license", "licence"],
        ),
    ]
}

pub fn sanitize(part: &str) -> String {
    let cleaned: String = part
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(['.', ' ', '-']).to_string();
    if trimmed.chars().count() > 70 {
        trimmed.chars().take(70).collect::<String>().trim_end().to_string()
    } else {
        trimmed
    }
}

fn ext_of(name: &str) -> Option<String> {
    let clean = name.split(['?', '#']).next().unwrap_or(name);
    let ext = clean.rsplit_once('.')?.1.to_ascii_lowercase();
    if ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) && DOC_EXTS.contains(&ext.as_str()) {
        Some(ext)
    } else {
        None
    }
}

fn file_name_of(url: &Url) -> Option<String> {
    let decoded = percent_decode_str(url.as_str()).decode_utf8_lossy().to_string();
    let tail = decoded.rsplit('/').next()?.to_string();
    let candidate = tail.split(['?', '&']).next().unwrap_or(&tail).to_string();
    if ext_of(&candidate).is_some() {
        return Some(candidate);
    }
    for value in url.query_pairs().map(|(_, v)| v.to_string()) {
        let last = value.rsplit('/').next().unwrap_or(&value).to_string();
        if ext_of(&last).is_some() {
            return Some(last);
        }
    }
    None
}

/// Folder-ish parts from a URL: path segments plus slashes hidden in the query.
fn parts_from_url(url: &Url) -> Vec<String> {
    let decoded = percent_decode_str(url.as_str()).decode_utf8_lossy().to_string();
    let scrubbed = decoded
        .replace("https://", "")
        .replace("http://", "")
        .split(['?', '&', '='])
        .collect::<Vec<_>>()
        .join("/");
    let mut parts: Vec<String> = scrubbed
        .split(['/', '\\'])
        .map(|s| s.trim())
        .filter(|s| {
            s.len() > 1
                && !s.contains('.')
                && !s.contains("phpsessid")
                && !SKIP_SEGMENTS.iter().any(|skip| s.eq_ignore_ascii_case(skip))
                && !URL_NOISE.contains(&s.to_ascii_lowercase().as_str())
        })
        .map(|s| s.to_string())
        .collect();
    while parts.first().map(|p| CONTAINER_SEGMENTS.iter().any(|c| p.eq_ignore_ascii_case(c))).unwrap_or(false) {
        parts.remove(0);
    }
    parts
}

fn model_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Z]{2,4}-?[0-9]{2,5}[A-Z]{0,3}\b").unwrap())
}

/// `Technical Information (99 items)` -> `Technical Information`.
fn strip_counts(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\s*[（(]\s*\d[^)）]*[)）]\s*$").unwrap());
    re.replace(text, "").trim().to_string()
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn label_blocked(text: &str) -> bool {
    let t = text.to_lowercase();
    t.len() < 60 && BLOCKED_LABELS.iter().any(|b| t.contains(b))
}

pub fn is_noise(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    t.is_empty() || NOISE_CRUMBS.contains(&t.as_str())
}

/// A link to another page.
pub struct LinkItem {
    pub url: Url,
    pub text: String,
    /// Headings seen above the link on this page (breadcrumb tail).
    pub section: Vec<String>,
}

/// A link that points at a document.
pub struct FileItem {
    pub url: Url,
    pub section: Vec<String>,
    /// Best guess before the server tells us the real file name.
    pub name_hint: String,
    pub context: String,
    /// Date the site shows for this document (`YYYY/MM/DD` -> `YYYY-MM-DD`).
    pub date: Option<String>,
    /// Title cell of the row: "Service News: ..." / "INSTALLATION MANUAL ...".
    pub title: String,
}

/// Pick the title out of a table row: the longest cell that is not the link cell
/// and not a date/code. Falls back to the link text (Manual rows carry the title
/// in the link itself).
fn title_from_row(cells: &[String], anchor_cell: Option<usize>, anchor_text: &str) -> String {
    let mut best: Option<(usize, &String)> = None;
    for (i, cell) in cells.iter().enumerate() {
        if Some(i) == anchor_cell {
            continue;
        }
        let t = cell.trim();
        if t.chars().count() < 12 || site_date(t).as_deref() == Some(t.trim()) {
            continue;
        }
        if best.map(|(len, _)| t.chars().count() > len).unwrap_or(true) {
            best = Some((t.chars().count(), cell));
        }
    }
    match best {
        Some((len, text)) if len >= 12 => collapse(text),
        _ => collapse(anchor_text),
    }
}

/// First `YYYY/MM/DD`, `YYYY-MM-DD` or `YYYY.MM.DD` in a row of text.
fn site_date(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(20\d{2}|19\d{2})[/.\-](\d{1,2})[/.\-](\d{1,2})").unwrap());
    let m = re.captures(text)?;
    let y = m.get(1)?.as_str();
    let mo: u32 = m.get(2)?.as_str().parse().ok()?;
    let d: u32 = m.get(3)?.as_str().parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    Some(format!("{y}-{mo:02}-{d:02}"))
}

pub struct PageScan {
    pub links: Vec<LinkItem>,
    pub files: Vec<FileItem>,
}

/// Walk the DOM in document order so each link only sees the headings above it.
pub fn scan_page(html: &str, page_url: &Url, host: &str, prefix: &str) -> PageScan {
    let doc = Html::parse_document(html);
    let mut links = Vec::new();
    let mut files = Vec::new();
    // (level, text) so a sibling heading replaces the previous one.
    let mut sections: Vec<(u8, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for node in doc.root_element().descendants() {
        let Some(el) = ElementRef::wrap(node) else { continue };
        let tag = el.value().name();
        let class = el.value().attr("class").unwrap_or("");
        let is_heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "caption" | "legend")
            || HEADING_CLASSES.iter().any(|c| class.split_whitespace().any(|k| k.eq_ignore_ascii_case(c)));

        if is_heading {
            let text = strip_counts(&collapse(&el.text().collect::<Vec<_>>().join(" ")));
            if !text.is_empty() && text.chars().count() < 80 && !label_blocked(&text) {
                let level = match tag {
                    "h1" => 1,
                    "h2" => 2,
                    "h3" => 3,
                    "h4" => 4,
                    "h5" => 5,
                    "caption" | "legend" => 4,
                    _ if class.contains("category_title") => 2,
                    _ if class.contains("product_section") => 3,
                    _ => 4,
                };
                sections.retain(|(l, _)| *l < level);
                sections.push((level, text));
            }
            continue;
        }

        if tag != "a" && tag != "area" {
            continue;
        }
        let Some(href) = el.value().attr("href") else { continue };
        let href = href.trim();
        if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") || href.starts_with("mailto:") {
            continue;
        }
        let Ok(url) = page_url.join(href) else { continue };
        if url.host_str() != Some(host) || !url.path().starts_with(prefix) || url.as_str() == page_url.as_str() {
            continue;
        }
        if !seen.insert(url.as_str().to_string()) {
            continue;
        }

        let text = collapse(&el.text().collect::<Vec<_>>().join(" "));
        if label_blocked(&text) || is_noise(&text) && !url.path().to_lowercase().contains("/download") {
            continue;
        }

        let section_text = sections.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(" > ");
        let mut context = section_text;
        if let Some(parent) = el.parent().and_then(ElementRef::wrap) {
            let pt = collapse(&parent.text().collect::<Vec<_>>().join(" "));
            if !pt.is_empty() && pt.chars().count() < 200 {
                context.push_str(" | ");
                context.push_str(&pt);
            }
        }

        let named = file_name_of(&url);
        let is_download = url.path().to_lowercase().contains("/download");
        let anchor_has_ext = ext_of(&text).is_some();
        if named.is_some() || is_download || (anchor_has_ext && class.contains("download")) {
            let name_hint = named.unwrap_or_else(|| text.clone());
            // The title and date live in the same table row as the link.
            let cell_sel = Selector::parse("td, th").unwrap();
            let mut row = None;
            let mut up = el.parent();
            for _ in 0..5 {
                let Some(p) = up else { break };
                let Some(pe) = ElementRef::wrap(p) else { break };
                if pe.value().name() == "tr" {
                    row = Some(pe);
                    break;
                }
                up = p.parent();
            }
            let (title, date) = match row {
                Some(r) => {
                    let cells: Vec<String> = r.select(&cell_sel).map(|c| collapse(&c.text().collect::<Vec<_>>().join(" "))).collect();
                    let anchor_cell = if text.is_empty() {
                        None
                    } else {
                        cells.iter().position(|c| c.contains(text.as_str()) || c.contains(&name_hint))
                    };
                    let row_text = collapse(&r.text().collect::<Vec<_>>().join(" "));
                    (title_from_row(&cells, anchor_cell, &text), site_date(&row_text))
                }
                None => (collapse(&text), site_date(&context)),
            };
            files.push(FileItem { url, section: section_texts(&sections), name_hint, context, date, title });
        } else {
            links.push(LinkItem { url, text, section: section_texts(&sections) });
        }
    }

    // Old PHP apps wrap the UI in a frameset; follow the frames as pages.
    if let Ok(sel) = Selector::parse("frame[src], iframe[src]") {
        for el in doc.select(&sel) {
            let Some(src) = el.value().attr("src") else { continue };
            let Ok(url) = page_url.join(src.trim()) else { continue };
            if url.host_str() == Some(host) && url.path().starts_with(prefix) {
                links.push(LinkItem { url, text: String::new(), section: Vec::new() });
            }
        }
    }

    PageScan { links, files }
}

fn section_texts(sections: &[(u8, String)]) -> Vec<String> {
    sections.iter().map(|(_, t)| t.clone()).collect()
}

/// Text that decides the category: crumbs, headings and the file name.
fn match_text(crumbs: &[String], cand: &FileItem) -> String {
    let folders = crumbs
        .iter()
        .filter(|p| !STOP_TOKENS.iter().any(|t| p.eq_ignore_ascii_case(t)))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{folders} {} {}", cand.context, cand.name_hint).to_lowercase()
}

/// Reconcile the index with the disk: every indexed document whose file is gone
/// is put back into the plan, so it is downloaded again even if the page that
/// linked it is no longer reachable. Returns how many files were re-queued.
pub fn reindex_missing(db: &Db, root: &Path, plan: &mut Vec<Planned>, prog: &Progress) -> usize {
    let mut known: HashSet<String> = plan.iter().map(|p| p.url.clone()).collect();
    let mut added = 0;
    for rec in db.all() {
        if known.contains(&rec.url) {
            continue;
        }
        if root.join(&rec.rel_path).exists() {
            continue;
        }
        let (dir, name) = match rec.rel_path.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), rec.rel_path.clone()),
        };
        known.insert(rec.url.clone());
        plan.push(Planned {
            url: rec.url.clone(),
            dir,
            file_name: name,
            category: rec.category.clone(),
            date: if rec.doc_date.is_empty() { Local::now().format("%Y-%m-%d").to_string() } else { rec.doc_date.clone() },
            title: rec.title.clone(),
        });
        added += 1;
    }
    if added > 0 {
        prog.say(format!("{added} files recorded in the index are missing on disk; re-queued"));
    }
    prog.planned.store(plan.len(), Ordering::Relaxed);
    added
}

/// Crawl the Product Information menu and build the download plan.
pub fn discover(
    sess: &Session,
    rules: &[CategoryRule],
    enabled: &HashSet<String>,
    opts: &CrawlOpts,
    prog: &Progress,
) -> Result<Vec<Planned>> {
    let date = Local::now().format("%Y-%m-%d").to_string();
    let host = sess.base.host_str().unwrap_or_default().to_string();
    let prefix = format!("{}/", sess.base.path().trim_end_matches('/'));
    let start = sess.resolve(&opts.start_rel)?;

    // Level-by-level BFS: every page of a level is fetched in parallel, then the
    // scans are folded into the plan on this thread (no shared mutable state).
    let mut visited: HashSet<String> = HashSet::new();
    let mut level: Vec<(Url, usize, Vec<String>)> = vec![(start, 0, Vec::new())];

    let mut planned: Vec<Planned> = Vec::new();
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut skipped = 0usize;
    let mut seen_files = 0usize;
    let mut pages_done = 0usize;

    let pool = rayon::ThreadPoolBuilder::new().num_threads(PAGE_THREADS).build().ok();

    while !level.is_empty() && pages_done < opts.max_pages && !prog.cancelled() {
        let mut batch: Vec<(Url, usize, Vec<String>)> = Vec::new();
        for item in level.drain(..) {
            if visited.insert(item.0.as_str().to_string()) {
                batch.push(item);
            }
            if pages_done + batch.len() >= opts.max_pages {
                break;
            }
        }
        if batch.is_empty() {
            break;
        }
        pages_done += batch.len();
        prog.pages.store(pages_done, Ordering::Relaxed);
        prog.phase(format!("Reading pages: {pages_done} done, {} files", planned.len()));

        let fetch_level = || {
            use rayon::prelude::*;
            batch
                .par_iter()
                .filter_map(|(url, depth, crumbs)| match with_retry(|| sess.text_at(url), 4) {
                    Ok(html) => Some((crumbs.clone(), *depth, scan_page(&html, url, &host, &prefix))),
                    Err(e) => {
                        prog.say(format!("skip {url}: {e:#}"));
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let pages: Vec<(Vec<String>, usize, PageScan)> = match &pool {
            Some(p) => p.install(fetch_level),
            None => fetch_level(),
        };

        let mut next_level: Vec<(Url, usize, Vec<String>)> = Vec::new();
        for (crumbs, depth, scan) in pages {
            seen_files += scan.files.len();

            for cand in scan.files {
                let mut dir = crumbs.clone();
                for c in &cand.section {
                    if !dir.iter().any(|d| d.eq_ignore_ascii_case(c)) {
                        dir.push(c.clone());
                    }
                }
                let haystack = match_text(&dir, &cand);

                let label = category_from_segment(&cand.url)
                    .map(|l| l.to_string())
                    .or_else(|| rules.iter().find(|r| r.matches(&haystack)).map(|r| r.label.clone()));
                let label = match (label, opts.include_other) {
                    (Some(l), _) => l,
                    (None, true) => "Other".to_string(),
                    (None, false) => {
                        skipped += 1;
                        continue;
                    }
                };
                let doc_date = cand.date.clone().unwrap_or_else(|| date.clone());

                if label == "Other" {
                    let mut d = dir.clone();
                    d.push("Other".into());
                    push_item(&mut planned, &mut used, &cand.url, d, "Other", &cand.name_hint, &doc_date, &cand.title);
                    continue;
                }

                let Some(rule) = rules.iter().find(|r| r.label == label) else {
                    skipped += 1;
                    continue;
                };
                if !enabled.contains(&rule.id) {
                    skipped += 1;
                    continue;
                }

                let parts = plan_parts(dir, &cand, &rule.label);
                push_item(&mut planned, &mut used, &cand.url, parts, &rule.label, &cand.name_hint, &doc_date, &cand.title);
            }

            if depth < opts.max_depth {
                for link in scan.links {
                    if visited.contains(link.url.as_str()) {
                        continue;
                    }
                    // A product reached straight from the landing page has no category
                    // above it (the site's "What's new" rows); enter through categories.
                    if crumbs.is_empty() && link.url.path().ends_with("product.php") {
                        continue;
                    }
                    let mut child = crumbs.clone();
                    for c in &link.section {
                        if !child.iter().any(|d| d.eq_ignore_ascii_case(c)) && !is_noise(c) {
                            child.push(c.clone());
                        }
                    }
                    if !is_noise(&link.text)
                        && link.text.chars().count() <= 60
                        && !link.url.path().to_lowercase().contains("/download")
                        && !child.iter().any(|d| d.eq_ignore_ascii_case(&link.text))
                    {
                        child.push(link.text.clone());
                    }
                    next_level.push((link.url, depth + 1, child));
                }
            }
        }
        level = next_level;
    }
    if pages_done >= opts.max_pages {
        prog.say(format!("page limit reached ({}); stopping", opts.max_pages));
    }

    prog.say(format!("{seen_files} document links seen, {} selected", planned.len()));
    if skipped > 0 {
        prog.say(format!("{skipped} skipped: category not ticked or not recognised"));
    }
    prog.planned.store(planned.len(), Ordering::Relaxed);
    prog.phase(format!("Scan complete: {} files", planned.len()));
    Ok(planned)
}

fn push_item(
    planned: &mut Vec<Planned>,
    used: &mut BTreeSet<String>,
    url: &Url,
    parts: Vec<String>,
    category: &str,
    name_hint: &str,
    date: &str,
    title: &str,
) {
    let dir = parts.iter().map(|p| sanitize(p)).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/");
    let mut name = sanitize(name_hint);
    if name.is_empty() {
        name = "document".into();
    }
    if !name.to_lowercase().starts_with(date) {
        name = format!("{date}-{name}");
    }
    let join = |dir: &str, name: &str| if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };

    let mut rel = join(&dir, &name);
    let mut n = 2;
    while used.contains(&rel) {
        rel = join(&dir, &suffix_name(&name, n));
        n += 1;
        if n > 60 {
            break;
        }
    }
    used.insert(rel.clone());
    let file_name = rel.rsplit('/').next().unwrap_or(&name).to_string();
    planned.push(Planned {
        url: url.to_string(),
        dir,
        file_name,
        category: category.to_string(),
        date: date.to_string(),
        title: title.to_string(),
    });
}

fn suffix_name(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}-{n}.{ext}"),
        None => format!("{name}-{n}"),
    }
}

/// Folder chain for one document: URL folders when they name a model, otherwise
/// the breadcrumb trail, with the category label always appended last.
fn plan_parts(dir: Vec<String>, cand: &FileItem, label: &str) -> Vec<String> {
    let dir: Vec<String> = dir.into_iter().filter(|p| !p.eq_ignore_ascii_case(label)).collect();
    let url_parts = parts_from_url(&cand.url);
    let url_names_model = url_parts.iter().any(|p| model_re().find(p).is_some());
    let mut parts = if url_names_model || dir.is_empty() { url_parts } else { dir.clone() };
    for d in &dir {
        if !parts.iter().any(|p| p.eq_ignore_ascii_case(d)) {
            parts.push(d.clone());
        }
    }
    if model_re().find(&parts.join(" ")).is_none() {
        if let Some(m) = model_re().find(&cand.context).map(|m| m.as_str().to_string()) {
            if m.chars().any(|c| c.is_ascii_digit()) {
                parts.push(m);
            }
        }
    }
    parts.retain(|p| !p.eq_ignore_ascii_case(label));
    parts.push(label.to_string());
    parts
}

/// Retry a flaky network call (connection reset, timeout). Auth/HTTP 4xx errors
/// are not retried: they will fail the same way every time.
fn with_retry<T>(mut call: impl FnMut() -> Result<T>, attempts: usize) -> Result<T> {
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..attempts {
        match call() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let text = format!("{e:#}");
                let permanent = ["session expired", "login rejected", "HTTP 401", "HTTP 403", "HTTP 404"]
                    .iter()
                    .any(|p| text.contains(p));
                last = Some(e);
                if permanent || attempt + 1 == attempts {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(400 * (1 << attempt)));
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("request failed")))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Pick a path that does not exist yet: `<dir>/<name>`, then `-v2`, `-v3`...
fn free_path(root: &Path, dir: &str, name: &str, version: i64) -> String {
    let join = |n: &str| if dir.is_empty() { n.to_string() } else { format!("{dir}/{n}") };
    if !root.join(join(name)).exists() {
        return join(name);
    }
    let mut n = version.max(2);
    loop {
        let candidate = join(&suffix_name(name, n as usize));
        if !root.join(&candidate).exists() {
            return candidate;
        }
        n += 1;
        if n > version + 50 {
            return join(&format!("{name}-{}", chrono::Local::now().timestamp()));
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Download the plan in parallel.
///
/// The SQLite index is consulted first for every file: a stored ETag /
/// Last-Modified goes back as a conditional request, and a 304 (or an equal
/// content hash when the server sends none) means "already have it" — nothing is
/// written. A changed document is written to a *new* path, so disk is never
/// overwritten. The served name comes from `Content-Disposition`.
pub fn fetch(sess: &Session, db: &Db, root: &Path, items: &mut [Planned], threads: usize, prog: &Progress) -> (usize, usize) {
    use rayon::prelude::*;

    prog.total.store(items.len(), Ordering::Relaxed);
    prog.done.store(0, Ordering::Relaxed);
    prog.failed.store(0, Ordering::Relaxed);
    prog.saved.store(0, Ordering::Relaxed);
    prog.unchanged.store(0, Ordering::Relaxed);
    prog.bytes.store(0, Ordering::Relaxed);
    prog.phase(format!("Checking {} files against the index", items.len()));

    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads.max(1)).build().ok();
    let map = || {
        items
        .par_iter()
        .map(|item| {
            if prog.cancelled() {
                return (String::new(), String::new());
            }
            let Ok(url) = Url::parse(&item.url) else {
                prog.say(format!("bad URL: {}", item.url));
                prog.failed.fetch_add(1, Ordering::Relaxed);
                return (String::new(), String::new());
            };

            let known = db.get(&item.url);
            let on_disk = known.as_ref().map(|r| root.join(&r.rel_path).exists()).unwrap_or(false);

            if let Some(rec) = known.as_ref().filter(|_| on_disk) {
                // No validator from the server: a matching size is enough to skip.
                if rec.etag.is_none() && rec.last_modified.is_none() {
                    let local = std::fs::metadata(root.join(&rec.rel_path)).map(|m| m.len() as i64).unwrap_or(-1);
                    if local == rec.size && rec.size > 0 {
                        db.set_title(&item.url, &item.title);
                        db.touch(&item.url);
                        prog.unchanged.fetch_add(1, Ordering::Relaxed);
                        prog.done.fetch_add(1, Ordering::Relaxed);
                        return (item.url.clone(), rec.rel_path.clone());
                    }
                }
                match with_retry(|| sess.download(&url, rec.etag.as_deref(), rec.last_modified.as_deref()), 4) {
                    Ok(Fetch::NotModified) => {
                        db.set_title(&item.url, &item.title);
                        db.touch(&item.url);
                        prog.unchanged.fetch_add(1, Ordering::Relaxed);
                        prog.done.fetch_add(1, Ordering::Relaxed);
                        return (item.url.clone(), rec.rel_path.clone());
                    }
                    Ok(Fetch::Done { bytes, etag, last_modified, filename }) => {
                        if !bytes.is_empty() && rec.hash.as_deref() == Some(sha256_hex(&bytes).as_str()) {
                            db.set_title(&item.url, &item.title);
                            let _ = db.upsert(&Record { etag, last_modified, ..rec.clone() });
                            prog.unchanged.fetch_add(1, Ordering::Relaxed);
                            prog.done.fetch_add(1, Ordering::Relaxed);
                            return (item.url.clone(), rec.rel_path.clone());
                        }
                        return store_new(root, db, item, filename, bytes, etag, last_modified, rec.version + 1, prog);
                    }
                    Err(e) => prog.say(format!("conditional check failed ({}): {e:#}", item.rel_path())),
                }
            }

            match with_retry(|| sess.download(&url, None, None), 4) {
                Ok(Fetch::Done { bytes, etag, last_modified, filename }) => {
                    // Already have this exact content on disk: refresh metadata, write nothing.
                    // When the file is gone we must write it back, so check the disk too.
                    if let Some(rec) = known.as_ref().filter(|r| root.join(&r.rel_path).exists()) {
                        if rec.hash.as_deref() == Some(sha256_hex(&bytes).as_str()) {
                            let _ = db.upsert(&Record { etag, last_modified, ..rec.clone() });
                            prog.unchanged.fetch_add(1, Ordering::Relaxed);
                            prog.done.fetch_add(1, Ordering::Relaxed);
                            return (item.url.clone(), rec.rel_path.clone());
                        }
                    }
                    let version = known.as_ref().map(|r| r.version + 1).unwrap_or(1);
                    store_new(root, db, item, filename, bytes, etag, last_modified, version, prog)
                }
                Ok(Fetch::NotModified) => (item.url.clone(), item.rel_path()),
                Err(e) => {
                    prog.say(format!("failed {}: {e:#}", item.rel_path()));
                    prog.failed.fetch_add(1, Ordering::Relaxed);
                    (String::new(), String::new())
                }
            }
        })
        .collect::<Vec<(String, String)>>()
    };
    let results: Vec<(String, String)> = match pool {
        Some(p) => p.install(map),
        None => map(),
    };

    // The server's file name wins over the link text; write it back into the plan
    // so the UI tree shows real paths without a rescan.
    for (url, rel) in results {
        if rel.is_empty() {
            continue;
        }
        if let Some(item) = items.iter_mut().find(|i| i.url == url) {
            match rel.rsplit_once('/') {
                Some((dir, name)) => {
                    item.dir = dir.to_string();
                    item.file_name = name.to_string();
                }
                None => {
                    item.dir.clear();
                    item.file_name = rel;
                }
            }
        }
    }

    let failed = prog.failed.load(Ordering::Relaxed);
    prog.phase(format!(
        "Done: {} new, {} unchanged, {failed} failed",
        prog.saved.load(Ordering::Relaxed),
        prog.unchanged.load(Ordering::Relaxed)
    ));
    (prog.saved.load(Ordering::Relaxed) + prog.unchanged.load(Ordering::Relaxed), failed)
}

#[allow(clippy::too_many_arguments)]
fn store_new(
    root: &Path,
    db: &Db,
    item: &Planned,
    served_name: Option<String>,
    bytes: Vec<u8>,
    etag: Option<String>,
    last_modified: Option<String>,
    version: i64,
    prog: &Progress,
) -> (String, String) {
    let date = item.date.as_str();
    if bytes.is_empty() {
        prog.say(format!("empty body: {}", item.url));
        prog.failed.fetch_add(1, Ordering::Relaxed);
        return (String::new(), String::new());
    }
    let hash = sha256_hex(&bytes);
    let name = match served_name.map(|n| sanitize(&n)).filter(|n| !n.is_empty()) {
        Some(served) => {
            if served.to_lowercase().starts_with(date) {
                served
            } else {
                format!("{date}-{served}")
            }
        }
        None => item.file_name.clone(),
    };
    let rel = free_path(root, &item.dir, &name, version);
    let path = root.join(&rel);
    if let Err(e) = write_atomic(&path, &bytes) {
        prog.say(format!("write failed {rel}: {e}"));
        prog.failed.fetch_add(1, Ordering::Relaxed);
        return (String::new(), String::new());
    }
    let _ = db.upsert(&Record {
        url: item.url.clone(),
        rel_path: rel.clone(),
        category: item.category.clone(),
        size: bytes.len() as i64,
        etag,
        last_modified,
        hash: Some(hash),
        version,
        doc_date: item.date.clone(),
        title: item.title.clone(),
    });
    prog.saved.fetch_add(1, Ordering::Relaxed);
    prog.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    prog.done.fetch_add(1, Ordering::Relaxed);
    prog.say(if version > 1 { format!("updated (v{version}): {rel}") } else { format!("saved {rel}") });
    (item.url.clone(), rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn base() -> Url {
        Url::parse("https://www.msweb.jp/msdroot/").unwrap()
    }

    fn enabled_all() -> HashSet<String> {
        default_rules().iter().map(|r| r.id.clone()).collect()
    }

    const CATEGORY_PAGE: &str = r#"<html><body>
        <div class="category_block"><div class="category_title">EPIRB</div><div class="category_body">
            <div class="category_model"><a href="./product.php?id=662">JQE-103</a></div></div></div>
        <div class="category_block"><div class="category_title">Marine VHF Radiotelephone</div><div class="category_body">
            <div class="category_model"><a href="./product.php?id=2108">JHS-800S</a></div></div></div>
        </body></html>"#;

    const PRODUCT_PAGE: &str = r#"<html><body>
        <div class="product_section">Technical Information</div>
        <a class="download" href="./tqinfo/download.php?sid=6056&amp;product_id=2108">FSN230005</a>
        <div class="product_section">Manual</div>
        <a class="download" href="./manual/download.php?sid=12528&amp;product_id=2108">EPIRB circ.1040</a>
        <div class="product_section">Software Download</div>
        <a class="download" href="./software/download.php?sid=9001&amp;product_id=2108">Tool v2</a>
        <div class="product_section">Authorization bond</div>
        <a class="download" href="./bond/download.php?sid=9002&amp;product_id=2108">Bond</a>
        </body></html>"#;

    /// Mirror discover's folder decision for one page, given the breadcrumb above it.
    fn plan_for(html: &str, page: &str, crumbs: &[String]) -> Vec<String> {
        let page_url = base().join(page).unwrap();
        let scan = scan_page(html, &page_url, "www.msweb.jp", "/msdroot/");
        let rules = default_rules();
        let enabled = enabled_all();
        let mut out = Vec::new();
        for cand in scan.files {
            let mut dir = crumbs.to_vec();
            for c in &cand.section {
                if !dir.iter().any(|d| d.eq_ignore_ascii_case(c)) {
                    dir.push(c.clone());
                }
            }
            let hay = match_text(&dir, &cand);
            let label = category_from_segment(&cand.url)
                .map(|l| l.to_string())
                .or_else(|| rules.iter().find(|r| r.matches(&hay)).map(|r| r.label.clone()));
            let Some(label) = label else { continue };
            let Some(rule) = rules.iter().find(|r| r.label == label) else { continue };
            if !enabled.contains(&rule.id) {
                continue;
            }
            let dir = plan_parts(dir, &cand, &rule.label);
            let dir = dir.iter().map(|p| sanitize(p)).collect::<Vec<_>>().join("/");
            out.push(format!("{dir}/2026-10-21-{}", sanitize(&cand.name_hint)));
        }
        out
    }

    #[test]
    fn category_page_yields_group_heading_for_models() {
        let page_url = base().join("product/category.php?c=1").unwrap();
        let scan = scan_page(CATEGORY_PAGE, &page_url, "www.msweb.jp", "/msdroot/");
        let model = scan.links.iter().find(|l| l.text == "JHS-800S").unwrap();
        assert_eq!(model.section, vec!["Marine VHF Radiotelephone".to_string()]);
    }

    #[test]
    fn product_page_maps_sections_to_categories() {
        let crumbs = vec!["GMDSS".to_string(), "Marine VHF Radiotelephone".to_string(), "JHS-800S".to_string()];
        let out = plan_for(PRODUCT_PAGE, "product/product.php?id=2108", &crumbs);
        assert!(
            out.contains(&"GMDSS/Marine VHF Radiotelephone/JHS-800S/Technical Information/2026-10-21-FSN230005".to_string()),
            "{out:?}"
        );
        assert!(out.contains(&"GMDSS/Marine VHF Radiotelephone/JHS-800S/Manual/2026-10-21-EPIRB circ.1040".to_string()), "{out:?}");
        assert!(
            out.contains(&"GMDSS/Marine VHF Radiotelephone/JHS-800S/Software Download/2026-10-21-Tool v2".to_string()),
            "{out:?}"
        );
        assert!(
            out.contains(&"GMDSS/Marine VHF Radiotelephone/JHS-800S/Authorization Bond/2026-10-21-Bond".to_string()),
            "{out:?}"
        );
    }

    #[test]
    fn direct_pdf_link_uses_url_path() {
        let html = r#"<html><body><h4>JHS-800S</h4><h4>Technical Information</h4>
            <a href="pdf/GMDSS/JHS-800S/JD-1423-26.pdf">JD-1423-26.pdf</a></body></html>"#;
        let out = plan_for(html, "product/product.php?id=1", &[]);
        assert_eq!(out, vec!["GMDSS/JHS-800S/Technical Information/2026-10-21-JD-1423-26.pdf".to_string()]);
    }

    #[test]
    fn blocked_menu_labels_are_not_followed() {
        let html = r#"<html><body><a href="notice.php">Notice</a><a href="logout.php">Logout</a>
            <a href="logout.php?x=1">Log Out</a><a href="product.php?id=5">JHS-800S</a></body></html>"#;
        let page_url = base().join("product/index.php").unwrap();
        let scan = scan_page(html, &page_url, "www.msweb.jp", "/msdroot/");
        let labels: Vec<&str> = scan.links.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(labels, vec!["JHS-800S"]);
    }

    #[test]
    fn title_comes_from_the_table_row() {
        let html = r#"<html><body>
            <div class="product_section">Technical Information</div>
            <table><tr>
              <td><a class="download" href="./tqinfo/download.php?sid=1&amp;product_id=130">FSN260017</a></td>
              <td>Service News: Waterproofing of AIS Transponder Antenna Connector</td>
              <td>2026/10/20</td><td></td><td></td><td></td><td></td>
            </tr></table>
            </body></html>"#;
        let page = base().join("product/product.php?id=130").unwrap();
        let scan = scan_page(html, &page, "www.msweb.jp", "/msdroot/");
        assert_eq!(
            scan.files[0].title,
            "Service News: Waterproofing of AIS Transponder Antenna Connector"
        );
        assert_eq!(scan.files[0].date.as_deref(), Some("2026-10-20"));
    }

    #[test]
    fn manual_rows_use_the_link_text_as_title() {
        let html = r#"<html><body>
            <div class="product_section">Manual</div>
            <table><tr>
              <td><a class="download" href="./manual/download.php?sid=2">INSTALLATION MANUAL (22nd Edition)</a></td>
              <td>7ZPA4466P</td><td>2026/08/24</td>
            </tr></table></body></html>"#;
        let page = base().join("product/product.php?id=130").unwrap();
        let scan = scan_page(html, &page, "www.msweb.jp", "/msdroot/");
        assert_eq!(scan.files[0].title, "INSTALLATION MANUAL (22nd Edition)");
    }

    #[test]
    fn versioned_name_never_collides() {
        assert_eq!(suffix_name("2026-10-21-a.pdf", 2), "2026-10-21-a-2.pdf");
        assert_eq!(suffix_name("noext", 3), "noext-3");
    }

    /// Tiny HTTP server: honours If-None-Match and sends Content-Disposition.
    fn serve(listener: std::net::TcpListener, state: Arc<Mutex<u8>>) {
        use std::io::{Read, Write};
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let version = *state.lock().unwrap();
            let not_modified = req.contains(&format!("if-none-match: \"v{version}\""));
            let (status, body, extra) = if not_modified {
                ("304 Not Modified", String::new(), String::new())
            } else {
                (
                    "200 OK",
                    format!("content-v{version}"),
                    format!("ETag: \"v{version}\"\r\nContent-Disposition: attachment; filename=\"JD-1423-26.pdf\"\r\n"),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Content-Type: application/pdf\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    }

    #[test]
    fn unchanged_files_are_skipped_and_new_versions_never_overwrite() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(1u8));
        let server_state = state.clone();
        std::thread::spawn(move || serve(listener, server_state));

        let base_url = format!("http://127.0.0.1:{port}/");
        let sess = crate::net::Session::anon(&base_url).unwrap();
        let db = Db::in_memory().unwrap();
        let root = std::env::temp_dir().join(format!("msweb-it-{port}"));
        std::fs::create_dir_all(&root).unwrap();

        let mut items = vec![Planned {
            url: format!("{base_url}product/manual/download.php?sid=1"),
            dir: "GMDSS/Marine VHF Radiotelephone/JHS-800S/Manual".into(),
            file_name: "2026-12-05-EPIRB circ.1040".into(),
            category: "Manual".into(),
            date: "2026-12-05".into(),
            title: "EPIRB circular".into(),
        }];

        let prog = Progress::default();
        fetch(&sess, &db, &root, &mut items, 2, &prog);
        assert_eq!(prog.saved.load(Ordering::Relaxed), 1, "first run should save");
        let first = root.join(items[0].rel_path());
        assert_eq!(first.file_name().unwrap(), "2026-12-05-JD-1423-26.pdf", "server name wins");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "content-v1");

        let prog = Progress::default();
        fetch(&sess, &db, &root, &mut items, 2, &prog);
        assert_eq!(prog.saved.load(Ordering::Relaxed), 0, "nothing new to save");
        assert_eq!(prog.unchanged.load(Ordering::Relaxed), 1);

        *state.lock().unwrap() = 2;
        let prog = Progress::default();
        fetch(&sess, &db, &root, &mut items, 2, &prog);
        assert_eq!(prog.saved.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "content-v1", "old file untouched");
        let rec = db.get(&items[0].url).unwrap();
        assert_eq!(rec.version, 2);
        assert!(!root.join(&rec.rel_path).as_os_str().is_empty());
        assert_ne!(root.join(&rec.rel_path), first);

        let prog = Progress::default();
        fetch(&sess, &db, &root, &mut items, 2, &prog);
        assert_eq!(prog.unchanged.load(Ordering::Relaxed), 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
