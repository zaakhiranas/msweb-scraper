//! Shared data types: the folder tree used by both the "planned" preview and
//! the on-disk library view, so one renderer serves both.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A document category the user can tick in the UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CategoryRule {
    pub id: String,
    pub label: String,
    /// Lowercased substrings matched against URL parts + link/page text.
    pub keywords: Vec<String>,
}

impl CategoryRule {
    pub fn matches(&self, haystack_lower: &str) -> bool {
        self.keywords
            .iter()
            .any(|k| !k.is_empty() && haystack_lower.contains(k.as_str()))
    }
}

/// One file the crawler intends to fetch.
#[derive(Clone, Debug)]
pub struct Planned {
    pub url: String,
    /// Folder chain below the output root, e.g. `GMDSS/JHS-800S/Manual`.
    pub dir: String,
    /// Date-prefixed file name; the server's Content-Disposition may replace it.
    pub file_name: String,
    pub category: String,
    /// Date shown on the site for this document (`YYYY-MM-DD`); used as name prefix.
    pub date: String,
    /// Document title from the site.
    pub title: String,
}

impl Planned {
    /// Path relative to the output root.
    pub fn rel_path(&self) -> String {
        if self.dir.is_empty() {
            self.file_name.clone()
        } else {
            format!("{}/{}", self.dir, self.file_name)
        }
    }
}

/// A node of the folder tree (directories + files).
#[derive(Clone, Debug, Default)]
pub struct Node {
    pub name: String,
    pub dirs: BTreeMap<String, Node>,
    pub files: Vec<FileInfo>,
}

#[derive(Clone, Debug)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    /// Title from the index, when known.
    pub title: String,
    /// Document category from the index ("Manual", "Technical Information", ...).
    pub category: String,
    /// Absolute path on disk.
    pub path: PathBuf,
}

impl Node {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), ..Default::default() }
    }

    /// Walk a real directory into a tree. Skips hidden entries. `titles` maps a
    /// path relative to `root_dir` to the document title from the index.
    pub fn from_disk(root_dir: &Path, meta: &std::collections::HashMap<String, (String, String)>) -> Self {
        let mut root = Node::new(
            root_dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| root_dir.display().to_string()),
        );
        root.walk(root_dir, root_dir, meta, 0);
        root.sort();
        root
    }

    fn walk(&mut self, root_dir: &Path, dir: &Path, meta: &std::collections::HashMap<String, (String, String)>, depth: usize) {
        if depth > 12 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                let mut child = Node::new(name);
                child.walk(root_dir, &path, meta, depth + 1);
                self.dirs.insert(child.name.clone(), child);
            } else {
                let rel = path
                    .strip_prefix(root_dir)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let (title, category) = meta.get(&rel).cloned().unwrap_or_default();
                self.files.push(FileInfo { name, size: md.len(), title, category, path });
            }
        }
    }

    fn sort(&mut self) {
        // Newest document first: the name starts with the site date (YYYY-MM-DD).
        self.files.sort_by(|a, b| sort_key(&b.name).cmp(&sort_key(&a.name)));
        for d in self.dirs.values_mut() {
            d.sort();
        }
    }

    pub fn file_count(&self) -> usize {
        self.files.len() + self.dirs.values().map(|d| d.file_count()).sum::<usize>()
    }

    pub fn dir_count(&self) -> usize {
        self.dirs.len() + self.dirs.values().map(|d| d.dir_count()).sum::<usize>()
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum::<u64>() + self.dirs.values().map(|d| d.total_bytes()).sum::<u64>()
    }
}

/// Leading `YYYY-MM-DD` of a file name, or a value that sorts last.
pub fn sort_key(name: &str) -> String {
    let head: String = name.chars().take(10).collect();
    let looks_dated = head.len() == 10
        && head.as_bytes()[4] == b'-'
        && head.as_bytes()[7] == b'-'
        && head[..4].chars().all(|c| c.is_ascii_digit())
        && head[5..7].chars().all(|c| c.is_ascii_digit())
        && head[8..].chars().all(|c| c.is_ascii_digit());
    if looks_dated { head } else { String::new() }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str) -> FileInfo {
        FileInfo { name: name.into(), size: 1, title: String::new(), category: String::new(), path: PathBuf::from(name) }
    }

    #[test]
    fn files_sort_newest_date_first() {
        let mut node = Node::new("root");
        node.files = vec![
            f("2019-04-02-old.pdf"),
            f("2026-11-20-new.pdf"),
            f("no-date-here.pdf"),
            f("2023-03-06-mid.pdf"),
        ];
        node.dirs.insert("empty".into(), Node::new("empty"));
        // sort() runs through from_disk; call the same path via a tiny disk tree
        let dir = std::env::temp_dir().join(format!("msweb-sort-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for name in ["2019-04-02-old.pdf", "2026-11-20-new.pdf", "no-date-here.pdf", "2023-03-06-mid.pdf"] {
            let _ = std::fs::write(dir.join(name), b"x");
        }
        let disk = Node::from_disk(&dir, &Default::default());
        let names: Vec<&str> = disk.files.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["2026-11-20-new.pdf", "2023-03-06-mid.pdf", "2019-04-02-old.pdf", "no-date-here.pdf"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sort_key_only_accepts_dates() {
        assert_eq!(sort_key("2026-11-20-x.pdf"), "2026-11-20");
        assert_eq!(sort_key("no-date"), "");
        assert_eq!(sort_key("20x6-11-20"), "");
    }
}
