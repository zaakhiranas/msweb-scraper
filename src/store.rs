//! Settings persistence and OS helpers (folder picker, open file).

use crate::crawl::{default_rules, CrawlOpts};
use crate::model::CategoryRule;
use crate::net::DEFAULT_BASE;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub base_url: String,
    pub user_id: String,
    pub lang: String,
    pub output_dir: String,
    pub enabled: Vec<String>,
    pub include_other: bool,
    /// "dark" or "light".
    pub theme: String,
    /// "tree", "list" or "icons".
    pub view: String,
    pub rules: Vec<CategoryRule>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE.to_string(),
            user_id: String::new(),
            lang: "en".into(),
            output_dir: default_output_dir().display().to_string(),
            enabled: default_rules().iter().map(|r| r.id.clone()).collect(),
            include_other: false,
            theme: "dark".into(),
            view: "tree".into(),
            rules: default_rules(),
        }
    }
}

impl Settings {
    pub fn is_light(&self) -> bool {
        self.theme == "light"
    }

    pub fn enabled_set(&self) -> HashSet<String> {
        self.enabled.iter().cloned().collect()
    }

    pub fn opts(&self) -> CrawlOpts {
        CrawlOpts::default().with_other(self.include_other)
    }

    pub fn load() -> Self {
        let Ok(text) = std::fs::read_to_string(config_path()) else { return Self::default() };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
    }
}

/// Home directory on any platform (`HOME` on Unix, `USERPROFILE` on Windows).
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Per-user config folder. Pure so the platform rules can be tested anywhere.
fn choose_config_dir(xdg: Option<String>, appdata: Option<String>, home: Option<String>, windows: bool) -> PathBuf {
    let join = |base: PathBuf| base.join("msweb-scraper");
    if let Some(x) = xdg.filter(|v| !v.is_empty()) {
        return join(PathBuf::from(x));
    }
    if windows {
        if let Some(a) = appdata.filter(|v| !v.is_empty()) {
            return join(PathBuf::from(a));
        }
    }
    join(PathBuf::from(home.filter(|v| !v.is_empty()).unwrap_or_else(|| ".".into())).join(".config"))
}

pub fn config_dir() -> PathBuf {
    let env = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().to_string());
    choose_config_dir(env("XDG_CONFIG_HOME"), env("APPDATA"), env("HOME").or_else(|| env("USERPROFILE")), cfg!(windows))
}

pub fn config_path() -> PathBuf {
    config_dir().join("settings.json")
}

/// SQLite index lives next to the settings, independent of the save folder.
/// The file itself is a plain SQLite database and is readable on any OS.
pub fn index_path() -> PathBuf {
    config_dir().join("index.db")
}

pub fn default_output_dir() -> PathBuf {
    home_dir().join("Documents").join("MSWEB")
}

/// Native folder chooser: Zenity on Linux, the Windows folder dialog on Windows.
/// Windows: keep child processes from flashing a console window.
/// (`CREATE_NO_WINDOW`; a no-op everywhere else.)
#[cfg(windows)]
fn quiet(mut cmd: std::process::Command) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
fn quiet(cmd: std::process::Command) -> std::process::Command {
    cmd
}

pub fn pick_folder(start: &str) -> Option<String> {
    #[cfg(windows)]
    {
        // Native IFileDialog: no PowerShell, no console window.
        let mut dlg = rfd::FileDialog::new().set_title("Choose download folder");
        if !start.is_empty() && std::path::Path::new(start).is_dir() {
            dlg = dlg.set_directory(start);
        }
        dlg.pick_folder().map(|p| p.display().to_string())
    }
    #[cfg(not(windows))]
    {
        pick_folder_zenity(start)
    }
}

#[cfg(not(windows))]
fn pick_folder_zenity(start: &str) -> Option<String> {
    let mut cmd = std::process::Command::new("zenity");
    cmd.args(["--file-selection", "--directory", "--title=Choose download folder"]);
    if !start.is_empty() {
        cmd.arg(format!("--filename={start}/"));
    }
    let out = quiet(cmd).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Open a file or folder with the desktop default handler.
pub fn open_path(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = quiet(std::process::Command::new("cmd")).args(["/C", "start", ""]).arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = quiet(std::process::Command::new("open")).arg(path).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = quiet(std::process::Command::new("xdg-open")).arg(path).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_prefers_xdg_everywhere() {
        let dir = choose_config_dir(Some("/xdg".into()), Some("C:/Users/a/AppData/Roaming".into()), Some("/home/a".into()), true);
        assert_eq!(dir, PathBuf::from("/xdg/msweb-scraper"));
    }

    #[test]
    fn windows_uses_appdata_not_dot_config() {
        let dir = choose_config_dir(None, Some("C:/Users/a/AppData/Roaming".into()), Some("C:/Users/a".into()), true);
        assert_eq!(dir, PathBuf::from("C:/Users/a/AppData/Roaming/msweb-scraper"));
    }

    #[test]
    fn unix_uses_dot_config() {
        let dir = choose_config_dir(None, None, Some("/home/a".into()), false);
        assert_eq!(dir, PathBuf::from("/home/a/.config/msweb-scraper"));
    }

    #[test]
    fn missing_home_still_yields_a_path() {
        let dir = choose_config_dir(None, None, None, false);
        assert!(dir.ends_with("msweb-scraper"));
    }
}
