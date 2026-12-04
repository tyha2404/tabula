//! Sink writing an export file in any `tabula-export` format.

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tabula_core::{Column, Error, Result, Row};
use tabula_export::{Format, Options, StreamWriter};

use crate::{ImportMode, RowSink};

/// Streams rows into a file through [`StreamWriter`] (bounded memory; gzip
/// optional). The file is written under a temporary name and renamed in
/// [`finish`](RowSink::finish), so a cancelled or failed export leaves no
/// partial file (and keeps an existing file untouched).
pub struct ExportSink {
    path: PathBuf,
    tmp: PathBuf,
    format: Format,
    options: Options,
    gzip: bool,
    writer: Option<StreamWriter>,
}

impl ExportSink {
    pub fn new(path: impl AsRef<Path>, format: Format, options: Options, gzip: bool) -> Self {
        let path = path.as_ref().to_owned();
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".part");
        Self {
            tmp: path.with_file_name(name),
            path,
            format,
            options,
            gzip,
            writer: None,
        }
    }

    fn err(&self, e: impl std::fmt::Display) -> Error {
        Error::Config(format!("{}: {e}", self.path.display()))
    }
}

#[async_trait]
impl RowSink for ExportSink {
    async fn begin(&mut self, columns: &[Column], mode: ImportMode) -> Result<()> {
        if mode != ImportMode::TruncateFirst && mode != ImportMode::Append {
            return Err(Error::Unsupported("an export file cannot upsert".into()));
        }
        let writer =
            StreamWriter::create(&self.tmp, self.gzip, self.format, columns, &self.options)
                .map_err(|e| {
                    let _ = fs::remove_file(&self.tmp);
                    self.err(e)
                })?;
        self.writer = Some(writer);
        Ok(())
    }

    async fn write_batch(&mut self, rows: &[Row]) -> Result<u64> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| Error::Config("export not started".into()))?;
        match writer.write_rows(rows) {
            Ok(n) => Ok(n),
            Err(e) => Err(self.err(e)),
        }
    }

    async fn finish(&mut self, _expected_rows: u64) -> Result<Option<u64>> {
        if let Some(writer) = self.writer.take() {
            writer.finish().map_err(|e| self.err(e))?;
        }
        fs::rename(&self.tmp, &self.path).map_err(|e| self.err(e))?;
        Ok(None)
    }

    async fn abort(&mut self) {
        drop(self.writer.take());
        let _ = fs::remove_file(&self.tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::VecSource;
    use crate::{TransferOptions, run_transfer};
    use tabula_core::Value;

    #[tokio::test]
    async fn exports_and_cleans_up_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.jsonl");
        let mut source = VecSource {
            rows: (0..5).map(|i| vec![Value::Int(i)]).collect(),
            pos: 0,
        };
        let mut sink = ExportSink::new(&path, Format::JsonLines, Options::default(), false);
        let stats = run_transfer(&mut source, &mut sink, &TransferOptions::default())
            .await
            .unwrap();
        assert_eq!(stats.rows_written, 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 5);
        assert!(!dir.path().join("out.jsonl.part").exists());

        // An invalid option: nothing is left behind.
        let bad = dir.path().join("bad.sql");
        let mut source = VecSource {
            rows: vec![vec![Value::Int(1)]],
            pos: 0,
        };
        let mut sink = ExportSink::new(&bad, Format::SqlUpdate, Options::default(), false);
        assert!(
            run_transfer(&mut source, &mut sink, &TransferOptions::default())
                .await
                .is_err()
        );
        assert!(!bad.exists());
        assert!(!dir.path().join("bad.sql.part").exists());
    }
}
