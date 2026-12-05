//! SQLite index of everything ever downloaded.
//!
//! One row per document URL holds the current version: where it was saved, its
//! size and content hash, plus the server's ETag / Last-Modified so the next
//! scrape can ask "has this changed?" instead of re-downloading. Old versions
//! stay on disk untouched; a changed document is saved under a new name.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Debug, Default)]
pub struct Record {
    pub url: String,
    pub rel_path: String,
    pub category: String,
    pub size: i64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub hash: Option<String>,
    pub version: i64,
    /// Date shown on the site (`YYYY-MM-DD`), used as the file-name prefix.
    pub doc_date: String,
    /// Document title as written on the site (the table's Title column).
    pub title: String,
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS documents (
                url           TEXT PRIMARY KEY,
                rel_path      TEXT NOT NULL,
                category      TEXT NOT NULL DEFAULT '',
                size          INTEGER NOT NULL DEFAULT 0,
                etag          TEXT,
                last_modified TEXT,
                hash          TEXT,
                version       INTEGER NOT NULL DEFAULT 1,
                first_seen    TEXT NOT NULL,
                last_checked  TEXT NOT NULL,
                downloaded_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS documents_rel_path ON documents(rel_path);
            "#,
        )?;
        // Added after the first release; ignore "duplicate column" on new databases.
        let _ = conn.execute("ALTER TABLE documents ADD COLUMN doc_date TEXT NOT NULL DEFAULT ''", []);
        let _ = conn.execute("ALTER TABLE documents ADD COLUMN title TEXT NOT NULL DEFAULT ''", []);
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn get(&self, url: &str) -> Option<Record> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT url, rel_path, category, size, etag, last_modified, hash, version, COALESCE(doc_date,''), COALESCE(title,'') FROM documents WHERE url = ?1",
            params![url],
            |row| {
                Ok(Record {
                    url: row.get(0)?,
                    rel_path: row.get(1)?,
                    category: row.get(2)?,
                    size: row.get(3)?,
                    etag: row.get(4)?,
                    last_modified: row.get(5)?,
                    hash: row.get(6)?,
                    version: row.get(7)?,
                    doc_date: row.get(8)?,
                    title: row.get(9)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Insert a new document or replace the current version of a known one.
    pub fn upsert(&self, rec: &Record) -> Result<()> {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db lock poisoned"))?;
        conn.execute(
            r#"
            INSERT INTO documents (url, rel_path, category, size, etag, last_modified, hash, version, doc_date, title, first_seen, last_checked, downloaded_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?10, ?11, ?9, ?9, ?9)
            ON CONFLICT(url) DO UPDATE SET
                rel_path = excluded.rel_path,
                category = excluded.category,
                size = excluded.size,
                etag = excluded.etag,
                last_modified = excluded.last_modified,
                hash = excluded.hash,
                version = excluded.version,
                doc_date = excluded.doc_date,
                title = excluded.title,
                last_checked = excluded.last_checked,
                downloaded_at = excluded.downloaded_at
            "#,
            params![
                rec.url,
                rec.rel_path,
                rec.category,
                rec.size,
                rec.etag,
                rec.last_modified,
                rec.hash,
                rec.version,
                now,
                rec.doc_date,
                rec.title
            ],
        )?;
        Ok(())
    }

    /// Every indexed document, used to repair the folder when files go missing.
    pub fn all(&self) -> Vec<Record> {
        let Ok(conn) = self.conn.lock() else { return Vec::new() };
        let Ok(mut stmt) = conn.prepare(
            "SELECT url, rel_path, category, size, etag, last_modified, hash, version, COALESCE(doc_date,''), COALESCE(title,'') FROM documents",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], |row| {
            Ok(Record {
                url: row.get(0)?,
                rel_path: row.get(1)?,
                category: row.get(2)?,
                size: row.get(3)?,
                etag: row.get(4)?,
                last_modified: row.get(5)?,
                hash: row.get(6)?,
                version: row.get(7)?,
                doc_date: row.get(8)?,
                title: row.get(9)?,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Keep the title current even when the file itself did not change.
    pub fn set_title(&self, url: &str, title: &str) {
        if title.is_empty() {
            return;
        }
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute("UPDATE documents SET title = ?2 WHERE url = ?1 AND title <> ?2", params![url, title]);
        }
    }

    /// Drop index rows whose file no longer exists under `root`.
    /// Keeps the index honest after files are deleted outside the app.
    /// `keep` holds URLs that are queued for download right now — those must survive,
    /// otherwise a prune during a running sync throws away rows for in-flight files.
    pub fn prune_missing(&self, root: &std::path::Path, keep: &std::collections::HashSet<String>) -> usize {
        let gone: Vec<String> = self
            .all()
            .into_iter()
            .filter(|r| !keep.contains(&r.url) && !root.join(&r.rel_path).exists())
            .map(|r| r.url)
            .collect();
        if gone.is_empty() {
            return 0;
        }
        let Ok(conn) = self.conn.lock() else { return 0 };
        let Ok(mut stmt) = conn.prepare("DELETE FROM documents WHERE url = ?1") else { return 0 };
        gone.iter().filter(|url| stmt.execute([url.as_str()]).is_ok()).count()
    }

    /// Wipe the index (files on disk are untouched). Returns rows removed.
    pub fn clear(&self) -> usize {
        let Ok(conn) = self.conn.lock() else { return 0 };
        // Count on the same guard: self.count() would take the lock again and deadlock.
        let before: usize = conn
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize;
        if conn.execute("DELETE FROM documents", []).is_err() {
            return 0;
        }
        let _ = conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
        before
    }

    /// rel_path -> (title, category), for the library views.
    pub fn meta(&self) -> std::collections::HashMap<String, (String, String)> {
        let mut out = std::collections::HashMap::new();
        if let Ok(conn) = self.conn.lock() {
            if let Ok(mut stmt) = conn.prepare("SELECT rel_path, COALESCE(title,''), COALESCE(category,'') FROM documents") {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
                }) {
                    for (p, meta) in rows.flatten() {
                        out.insert(p, meta);
                    }
                }
            }
        }
        out
    }

    /// Mark a known document as checked without changing anything.
    pub fn touch(&self, url: &str) {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute("UPDATE documents SET last_checked = ?2 WHERE url = ?1", params![url, now]);
        }
    }

    pub fn count(&self) -> usize {
        self.conn
            .lock()
            .ok()
            .and_then(|c| c.query_row("SELECT COUNT(*) FROM documents", [], |r| r.get::<_, i64>(0)).ok())
            .unwrap_or(0) as usize
    }

    pub fn total_bytes(&self) -> u64 {
        self.conn
            .lock()
            .ok()
            .and_then(|c| c.query_row("SELECT COALESCE(SUM(size),0) FROM documents", [], |r| r.get::<_, i64>(0)).ok())
            .unwrap_or(0) as u64
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(url: &str, rel: &str, hash: &str) -> Record {
        Record {
            url: url.into(),
            rel_path: rel.into(),
            category: "Manual".into(),
            size: 120,
            etag: Some("\"abc\"".into()),
            last_modified: None,
            hash: Some(hash.into()),
            version: 1,
            doc_date: "2026-10-21".into(),
            title: "Service News: test".into(),
        }
    }

    #[test]
    fn stores_and_reads_a_document() {
        let db = Db::in_memory().unwrap();
        db.upsert(&rec("https://x/a.pdf", "A/Manual/2026-10-21-a.pdf", "h1")).unwrap();
        let got = db.get("https://x/a.pdf").unwrap();
        assert_eq!(got.rel_path, "A/Manual/2026-10-21-a.pdf");
        assert_eq!(got.etag.as_deref(), Some("\"abc\""));
        assert_eq!(db.count(), 1);
        assert_eq!(db.total_bytes(), 120);
    }

    #[test]
    fn prune_missing_drops_rows_whose_file_is_gone() {
        let dir = std::env::temp_dir().join(format!("msweb-prune-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("A/Manual")).unwrap();
        std::fs::write(dir.join("A/Manual/2026-10-21-a.pdf"), b"x").unwrap();

        let db = Db::in_memory().unwrap();
        db.upsert(&rec("https://x/a.pdf", "A/Manual/2026-10-21-a.pdf", "h1")).unwrap();
        db.upsert(&rec("https://x/b.pdf", "A/Manual/2026-10-21-b.pdf", "h2")).unwrap();

        assert_eq!(db.prune_missing(&dir, &Default::default()), 1, "only the vanished file is dropped");
        assert_eq!(db.count(), 1);
        assert!(db.get("https://x/a.pdf").is_some(), "existing file is kept");
        assert!(db.get("https://x/b.pdf").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_empties_the_index() {
        let db = Db::in_memory().unwrap();
        db.upsert(&rec("https://x/a.pdf", "A/Manual/2026-10-21-a.pdf", "h1")).unwrap();
        db.upsert(&rec("https://x/b.pdf", "A/Manual/2026-10-21-b.pdf", "h2")).unwrap();
        assert_eq!(db.count(), 2);
        assert_eq!(db.clear(), 2, "reports how many rows went away");
        assert_eq!(db.count(), 0);
        assert!(db.get("https://x/a.pdf").is_none());
        assert_eq!(db.clear(), 0, "clearing an empty index is harmless");
    }

    #[test]
    fn second_version_replaces_row_but_keeps_version_number() {
        let db = Db::in_memory().unwrap();
        db.upsert(&rec("https://x/a.pdf", "A/Manual/2026-10-21-a.pdf", "h1")).unwrap();
        let mut v2 = rec("https://x/a.pdf", "A/Manual/2026-10-22-a.pdf", "h2");
        v2.version = 2;
        v2.size = 300;
        db.upsert(&v2).unwrap();
        let got = db.get("https://x/a.pdf").unwrap();
        assert_eq!(got.rel_path, "A/Manual/2026-10-22-a.pdf");
        assert_eq!(got.version, 2);
        assert_eq!(db.count(), 1);
        assert_eq!(db.total_bytes(), 300);
    }

    #[test]
    fn unknown_url_is_none() {
        let db = Db::in_memory().unwrap();
        assert!(db.get("https://x/none.pdf").is_none());
    }
}
