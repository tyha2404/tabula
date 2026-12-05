//! Query history: every executed statement, appended to a JSON Lines file so
//! a crash never loses earlier entries and writing stays O(1).

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::StoreError;

/// Entries kept in memory and on disk; older ones are dropped on compaction.
pub const MAX_ENTRIES: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Unix time in milliseconds.
    pub at: i64,
    /// Saved connection id (empty for unsaved connections).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub connection_id: String,
    /// Connection name at the time.
    pub source: String,
    pub sql: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Committed data change (change log only): what the rows were before
    /// and after, and the SQL that puts them back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ChangeRecord>,
}

/// A cell as text; `None` is SQL NULL.
pub type CellText = Option<String>;

/// Rows one committed statement (or one grid save) changed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChangeRecord {
    /// Database the change was made in, when not the connection's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<RowChange>,
    /// Statements that restore the rows as they were; `None` when they
    /// cannot be written (see `note`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One row: `before` is `None` for an insert, `after` for a delete.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RowChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<CellText>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<CellText>>,
}

impl HistoryEntry {
    pub fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }
}

/// History file plus its entries, oldest first.
#[derive(Debug, Default)]
pub struct History {
    path: Option<PathBuf>,
    entries: Vec<HistoryEntry>,
    /// Lines in the file, including ones beyond `MAX_ENTRIES`.
    lines_on_disk: usize,
}

impl History {
    pub fn default_path() -> PathBuf {
        crate::config_dir().join("history.jsonl")
    }

    /// Change log: committed data changes with their undo SQL.
    pub fn changes_path() -> PathBuf {
        crate::config_dir().join("changes.jsonl")
    }

    /// History that is never written to disk.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Load the file; unreadable lines are skipped (the app must start even
    /// if the file is damaged).
    pub fn load(path: &Path) -> Self {
        let mut history = Self {
            path: Some(path.to_owned()),
            ..Self::default()
        };
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    tracing::warn!("cannot read {}: {e}", path.display());
                }
                return history;
            }
        };
        let mut damaged = Vec::new();
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            history.lines_on_disk += 1;
            match serde_json::from_str(&line) {
                Ok(entry) => history.entries.push(entry),
                Err(e) => {
                    tracing::debug!("skipping history line: {e}");
                    damaged.push(line);
                }
            }
        }
        // Compaction rewrites the file from parsed entries only: keep the
        // lines it would drop in `history.jsonl.bak` (replaced on each load
        // that finds damaged lines).
        if !damaged.is_empty() {
            let bak = crate::store::backup_path(path);
            let mut text = damaged.join("\n");
            text.push('\n');
            match fs::write(&bak, text) {
                Ok(()) => crate::store::restrict_permissions(&bak),
                Err(e) => tracing::warn!("cannot write {}: {e}", bak.display()),
            }
        }
        let excess = history.entries.len().saturating_sub(MAX_ENTRIES);
        history.entries.drain(..excess);
        history
    }

    /// Entries, oldest first.
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Add an entry in memory. Returns the line to persist with
    /// [`History::append_line`] (kept separate so the write can happen off
    /// the UI thread).
    pub fn push(&mut self, entry: HistoryEntry) -> Option<String> {
        let line = serde_json::to_string(&entry).ok();
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        line
    }

    /// Whether the file has grown enough to be rewritten.
    pub fn needs_compaction(&self) -> bool {
        self.lines_on_disk > MAX_ENTRIES * 2
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Append one serialized entry to the file.
    pub fn append_line(path: &Path, line: &str) -> Result<(), StoreError> {
        let write_err = |source| StoreError::Write {
            path: path.to_owned(),
            source,
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(write_err)?;
        }
        let new_file = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(write_err)?;
        if new_file {
            crate::store::restrict_permissions(path);
        }
        writeln!(file, "{line}").map_err(write_err)
    }

    pub fn note_appended(&mut self) {
        self.lines_on_disk += 1;
    }

    /// Serialize every entry (for compaction or after clearing).
    pub fn snapshot_lines(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|e| serde_json::to_string(e).ok())
            .collect()
    }

    pub fn mark_compacted(&mut self) {
        self.lines_on_disk = self.entries.len();
    }

    /// Replace the file with `lines` atomically.
    pub fn rewrite(path: &Path, lines: &[String]) -> Result<(), StoreError> {
        let write_err = |source| StoreError::Write {
            path: path.to_owned(),
            source,
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(write_err)?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        fs::write(&tmp, text).map_err(write_err)?;
        crate::store::restrict_permissions(&tmp);
        fs::rename(&tmp, path).map_err(write_err)
    }

    /// Forget every entry (the caller rewrites the file).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.lines_on_disk = 0;
    }

    /// Indices of entries matching `query` (in the SQL or the connection
    /// name; every word must match), newest first.
    pub fn search(&self, query: &str, connection_id: Option<&str>) -> Vec<usize> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        (0..self.entries.len())
            .rev()
            .filter(|&ix| {
                let e = &self.entries[ix];
                if connection_id.is_some_and(|id| e.connection_id != id) {
                    return false;
                }
                if words.is_empty() {
                    return true;
                }
                let sql = e.sql.to_lowercase();
                let source = e.source.to_lowercase();
                words.iter().all(|w| sql.contains(w) || source.contains(w))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(sql: &str, source: &str, at: i64) -> HistoryEntry {
        HistoryEntry {
            at,
            connection_id: source.to_lowercase(),
            source: source.into(),
            sql: sql.into(),
            elapsed_ms: 3,
            rows: Some(1),
            error: None,
            change: None,
        }
    }

    #[test]
    fn change_records_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("changes.jsonl");
        let mut e = entry("UPDATE t SET a = 2 WHERE id = 1", "Prod", 1);
        e.change = Some(ChangeRecord {
            database: None,
            table: "t".into(),
            columns: vec!["id".into(), "a".into()],
            rows: vec![RowChange {
                before: Some(vec![Some("1".into()), None]),
                after: Some(vec![Some("1".into()), Some("2".into())]),
            }],
            undo: Some("UPDATE t SET a = NULL WHERE id = 1;".into()),
            note: None,
        });
        let mut h = History::load(&path);
        let line = h.push(e.clone()).unwrap();
        History::append_line(&path, &line).unwrap();
        assert_eq!(History::load(&path).entries(), &[e]);
    }

    #[test]
    fn append_reload_and_skip_damaged_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut h = History::load(&path);
        assert!(h.is_empty());
        for (i, sql) in ["SELECT 1", "SELECT 'multi\nline'", "DELETE FROM t"]
            .iter()
            .enumerate()
        {
            let line = h.push(entry(sql, "Local", i as i64)).unwrap();
            History::append_line(&path, &line).unwrap();
            h.note_appended();
        }
        // A torn write at the end must not lose the rest.
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"at\": 9, \"sql\": \"SEL");
        fs::write(&path, text).unwrap();

        let back = History::load(&path);
        assert_eq!(back.entries(), h.entries());
        assert_eq!(back.entries()[1].sql, "SELECT 'multi\nline'");
        // The damaged line is kept aside, since compaction would drop it.
        assert_eq!(
            fs::read_to_string(dir.path().join("history.jsonl.bak")).unwrap(),
            "{\"at\": 9, \"sql\": \"SEL\n"
        );
    }

    #[test]
    fn search_newest_first_by_words_and_connection() {
        let mut h = History::in_memory();
        h.push(entry("SELECT * FROM users", "Prod", 1));
        h.push(entry("select count(*) from orders", "Local", 2));
        h.push(entry("UPDATE users SET a = 1", "Local", 3));
        assert_eq!(h.search("", None), [2, 1, 0]);
        assert_eq!(h.search("USERS", None), [2, 0]);
        assert_eq!(h.search("users update", None), [2]);
        assert_eq!(h.search("prod", None), [0]);
        assert_eq!(h.search("", Some("local")), [2, 1]);
    }

    #[test]
    fn keeps_the_newest_entries_and_compacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.jsonl");
        let mut h = History::load(&path);
        for i in 0..MAX_ENTRIES + 10 {
            h.push(entry(&format!("SELECT {i}"), "x", i as i64));
        }
        assert_eq!(h.len(), MAX_ENTRIES);
        assert_eq!(h.entries()[0].sql, "SELECT 10");
        History::rewrite(&path, &h.snapshot_lines()).unwrap();
        h.mark_compacted();
        assert!(!h.needs_compaction());
        assert_eq!(History::load(&path).len(), MAX_ENTRIES);
    }
}
