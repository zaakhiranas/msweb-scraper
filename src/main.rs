// Hide the console window on Windows: this is a desktop app.
#![cfg_attr(windows, windows_subsystem = "windows")]

//! MS-WEB downloader — desktop UI plus a `--probe` connectivity self-check.

mod app;
mod crawl;
mod db;
mod model;
mod net;
mod store;

use anyhow::{Context, Result};
use net::Session;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--probe") | Some("-p")) {
        let base = args.get(1).cloned().unwrap_or_else(|| net::DEFAULT_BASE.to_string());
        std::process::exit(match probe(&base) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("probe failed: {e:#}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--clear-db") {
        let path = store::index_path();
        match db::Db::open(&path) {
            Ok(db) => {
                let removed = db.clear();
                println!("cleared {removed} documents from {}", path.display());
                println!("files on disk were not touched");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("could not open {}: {e:#}", path.display());
                std::process::exit(1);
            }
        }
    }
    if args.iter().any(|a| a == "--sync") {
        std::process::exit(match sync(&args) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("sync failed: {e:#}");
                1
            }
        });
    }
    if matches!(args.first().map(String::as_str), Some("--help") | Some("-h")) {
        println!("msweb-scraper [options]");
        println!("  (no args)              start the desktop UI");
        println!("  --probe [base_url]     check server + login page, no GUI");
        println!("  --sync [--dry-run]     headless scan/download using MSWEB_USER and MSWEB_PASS");
        println!("  --out DIR              save folder for --sync (defaults to the saved setting)");
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([900.0, 560.0])
            .with_title("MS-WEB document scraper")
            .with_icon(window_icon())
            .with_app_id("msweb-scraper"),
        ..Default::default()
    };
    eframe::run_native("msweb-scraper", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}

/// Window/taskbar icon, decoded from the PNG that ships with the binary.
pub(crate) fn window_icon() -> eframe::egui::IconData {
    const PNG: &[u8] = include_bytes!("../assets/icon-256.png");
    match image::load_from_memory(PNG) {
        Ok(img) => {
            let img = img.to_rgba8();
            let (width, height) = img.dimensions();
            eframe::egui::IconData { rgba: img.into_raw(), width, height }
        }
        Err(_) => eframe::egui::IconData { rgba: Vec::new(), width: 0, height: 0 },
    }
}

fn probe(base: &str) -> Result<()> {
    let sess = Session::anon(base)?;
    let login_url = sess.resolve("login.php")?;
    let resp = reqwest::blocking::get(login_url.clone()).context("GET login page")?;
    println!("login page: HTTP {} ({} bytes)", resp.status(), resp.bytes()?.len());
    let page = sess.text("login.php")?;
    println!("cookie session established, form fields found: {}", page.contains("name=\"userid\""));
    let index = sess.text("index.php");
    match index {
        Ok(html) => println!("index.php reachable anonymously ({} bytes) — login form shown: {}", html.len(), html.contains("login.php")),
        Err(e) => println!("index.php requires a session: {e}"),
    }
    Ok(())
}

/// Headless run of the exact same pipeline the UI uses. Credentials come from
/// MSWEB_USER / MSWEB_PASS so they never touch the settings file.
fn sync(args: &[String]) -> Result<i32> {
    use std::sync::Arc;

    let user = std::env::var("MSWEB_USER").unwrap_or_default();
    let pass = std::env::var("MSWEB_PASS").unwrap_or_default();
    if user.is_empty() || pass.is_empty() {
        anyhow::bail!("set MSWEB_USER and MSWEB_PASS");
    }
    let dry = args.iter().any(|a| a == "--dry-run");
    let base = std::env::var("MSWEB_BASE").unwrap_or_else(|_| net::DEFAULT_BASE.to_string());

    let settings = store::Settings::load();
    let out = args
        .iter()
        .position(|a| a == "--out")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or(settings.output_dir.clone());
    let root = std::path::PathBuf::from(&out);
    std::fs::create_dir_all(&root)?;

    println!("signing in as {user} ...");
    let sess = Session::login(&base, &user, &pass, &settings.lang)?;
    println!("ok: session established");

    // Keep the post-login HTML for parser checks.
    if let Ok(page) = sess.text("index.php") {
        let dir = store::config_path().parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let _ = std::fs::write(dir.join("page.html"), page);
    }

    let prog = Arc::new(crawl::Progress::default());
    let rules = settings.rules.clone();
    let mut enabled = settings.enabled_set();
    for r in &rules {
        enabled.insert(r.id.clone());
    }
    let mut opts = settings.opts();
    if let Some(i) = args.iter().position(|a| a == "--pages") {
        if let Some(n) = args.get(i + 1).and_then(|v| v.parse::<usize>().ok()) {
            opts.max_pages = n;
        }
    }
    opts.include_other = true;
    let mut items = crawl::discover(&sess, &rules, &enabled, &opts, &prog)?;
    {
        let db = db::Db::open(&store::index_path())?;
        crawl::reindex_missing(&db, &root, &mut items, &prog);
        let planned: std::collections::HashSet<String> = items.iter().map(|p| p.url.clone()).collect();
        let pruned = db.prune_missing(&root, &planned);
        if pruned > 0 {
            println!("pruned {pruned} index entries whose files are gone");
        }
        // Keep titles current even when nothing is downloaded.
        for item in &items {
            db.set_title(&item.url, &item.title);
        }
    }

    println!("\n--- log ---");
    for line in prog.log.lock().unwrap().iter() {
        println!("  {line}");
    }
    println!("\n--- {} files planned ---", items.len());
    for item in items.iter().take(60) {
        println!("  {}", item.rel_path());
    }
    if items.len() > 60 {
        println!("  ... {} more", items.len() - 60);
    }

    if dry {
        return Ok(0);
    }

    let db = db::Db::open(&store::index_path())?;
    let (_, failed) = crawl::fetch(&sess, &db, &root, &mut items, crawl::DOWNLOAD_THREADS, &prog);
    println!("\n--- download log ---");
    {
        let log = prog.log.lock().unwrap();
        let start = log.len().saturating_sub(200);
        for line in &log[start..] {
            println!("  {line}");
        }
        for line in log.iter().filter(|l| l.contains("failed") && !l.contains("failed 0")) {
            if !log[start..].contains(line) {
                println!("  ! {line}");
            }
        }
    }
    println!("\n--- result ---");
    println!(
        "new {}, unchanged {}, failed {failed}, {} bytes written",
        prog.saved.load(std::sync::atomic::Ordering::Relaxed),
        prog.unchanged.load(std::sync::atomic::Ordering::Relaxed),
        prog.bytes.load(std::sync::atomic::Ordering::Relaxed)
    );
    println!("saved under {}", root.display());
    Ok(if failed > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_icon_decodes_from_the_bundled_png() {
        let icon = super::window_icon();
        assert_eq!(icon.width, 256, "icon width");
        assert_eq!(icon.height, 256, "icon height");
        assert_eq!(icon.rgba.len(), 256 * 256 * 4, "rgba buffer");
        assert!(icon.rgba.chunks(4).any(|p| p[3] > 0), "not fully transparent");
    }
}
