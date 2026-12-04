//! CSV file source and sink (RFC 4180).
//!
//! NULL and the empty string stay distinct, matching `tabula-export`: an
//! empty unquoted field is NULL, `""` is an empty string. Every other value
//! is read back as text (CSV has no types); binary values are written as
//! `0x` hex by the export code.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Seek};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tabula_core::{Column, Error, Result, Row, Value};
use tabula_export::{Format, Options};

use crate::{ImportMode, RowSink, RowSource};

fn io_err(path: &Path, e: io::Error) -> Error {
    Error::Config(format!("{}: {e}", path.display()))
}

/// Rows of a CSV file, read as it goes.
pub struct CsvSource {
    path: PathBuf,
    reader: BufReader<File>,
    columns: Vec<Column>,
    /// First record when the file has no header row.
    pending: Option<Row>,
    line: usize,
}

impl CsvSource {
    /// Open `path`; with `header`, the first record names the columns,
    /// otherwise they are called `column1`, `column2`...
    pub fn open(path: impl AsRef<Path>, header: bool) -> Result<Self> {
        let path = path.as_ref().to_owned();
        let file = File::open(&path).map_err(|e| io_err(&path, e))?;
        let mut source = Self {
            reader: BufReader::new(file),
            path,
            columns: Vec::new(),
            pending: None,
            line: 0,
        };
        let first = source.record()?;
        if let Some(first) = first {
            source.columns = first
                .iter()
                .enumerate()
                .map(|(i, v)| Column {
                    name: match (header, v) {
                        (true, Value::Text(s)) => s.clone(),
                        _ => format!("column{}", i + 1),
                    },
                    type_name: "text".into(),
                })
                .collect();
            if !header {
                source.pending = Some(first);
            }
        }
        Ok(source)
    }

    /// The next record, or `None` at the end of the file.
    fn record(&mut self) -> Result<Option<Row>> {
        let mut fields: Vec<Value> = Vec::new();
        let mut field: Vec<u8> = Vec::new();
        let mut quoted = false; // the current field started with a quote
        let mut in_quotes = false;
        let mut any = false;
        let finish = |field: &mut Vec<u8>, quoted: bool| -> Value {
            let bytes = std::mem::take(field);
            if bytes.is_empty() && !quoted {
                Value::Null
            } else {
                Value::Text(String::from_utf8_lossy(&bytes).into_owned())
            }
        };
        loop {
            let buf = self.reader.fill_buf().map_err(|e| io_err(&self.path, e))?;
            if buf.is_empty() {
                if in_quotes {
                    return Err(Error::Config(format!(
                        "{}: unterminated quoted field near line {}",
                        self.path.display(),
                        self.line + 1
                    )));
                }
                if !any {
                    return Ok(None);
                }
                fields.push(finish(&mut field, quoted));
                return Ok(Some(fields));
            }
            let b = buf[0];
            self.reader.consume(1);
            any = true;
            if in_quotes {
                if b == b'"' {
                    let next = self.reader.fill_buf().map_err(|e| io_err(&self.path, e))?;
                    if next.first() == Some(&b'"') {
                        self.reader.consume(1);
                        field.push(b'"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    if b == b'\n' {
                        self.line += 1;
                    }
                    field.push(b);
                }
                continue;
            }
            match b {
                b'"' if field.is_empty() && !quoted => {
                    quoted = true;
                    in_quotes = true;
                }
                b',' => {
                    fields.push(finish(&mut field, quoted));
                    quoted = false;
                }
                b'\r' => {}
                b'\n' => {
                    self.line += 1;
                    fields.push(finish(&mut field, quoted));
                    return Ok(Some(fields));
                }
                _ => field.push(b),
            }
        }
    }
}

#[async_trait]
impl RowSource for CsvSource {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        Ok(self.columns.clone())
    }

    async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
        let width = self.columns.len();
        let mut rows = Vec::new();
        if let Some(first) = self.pending.take() {
            rows.push(first);
        }
        while rows.len() < max_rows.max(1) {
            let Some(mut row) = self.record()? else {
                break;
            };
            if row.len() == 1 && row[0].is_null() && width != 1 {
                continue; // blank line
            }
            if row.len() != width {
                return Err(Error::Config(format!(
                    "{}: line {} has {} fields, expected {width}",
                    self.path.display(),
                    self.line,
                    row.len()
                )));
            }
            row.truncate(width);
            rows.push(row);
        }
        Ok(rows)
    }
}

/// Writes rows to a CSV file with a header row (via `tabula-export`).
///
/// [`ImportMode::TruncateFirst`] writes a temporary file that replaces the
/// target only in [`finish`](RowSink::finish); [`ImportMode::Append`] adds to
/// the file (a header only if it is empty) and an aborted transfer cuts the
/// file back to its original length. Either way a failed transfer leaves the
/// file as it was.
pub struct CsvSink {
    path: PathBuf,
    tmp: Option<PathBuf>,
    out: Option<BufWriter<File>>,
    original_len: u64,
    columns: Vec<Column>,
}

impl CsvSink {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            tmp: None,
            out: None,
            original_len: 0,
            columns: Vec::new(),
        }
    }
}

#[async_trait]
impl RowSink for CsvSink {
    async fn begin(&mut self, columns: &[Column], mode: ImportMode) -> Result<()> {
        self.columns = columns.to_vec();
        let err = |e| io_err(&self.path, e);
        let (file, header) = match mode {
            ImportMode::TruncateFirst => {
                let mut name = self.path.file_name().unwrap_or_default().to_os_string();
                name.push(".tmp");
                let tmp = self.path.with_file_name(name);
                let file = File::create(&tmp).map_err(err)?;
                self.tmp = Some(tmp);
                (file, true)
            }
            ImportMode::Append => {
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .map_err(err)?;
                self.original_len = file.seek(io::SeekFrom::End(0)).map_err(err)?;
                (file, self.original_len == 0)
            }
            ImportMode::Upsert => {
                return Err(Error::Unsupported(
                    "a CSV file has no keys to upsert into".into(),
                ));
            }
        };
        let mut out = BufWriter::new(file);
        if header {
            let options = Options {
                header: true,
                ..Options::default()
            };
            tabula_export::write(
                &mut out,
                Format::Csv,
                columns,
                std::iter::empty::<&Row>(),
                &options,
            )
            .map_err(err)?;
        }
        self.out = Some(out);
        Ok(())
    }

    async fn write_batch(&mut self, rows: &[Row]) -> Result<u64> {
        let options = Options {
            header: false,
            ..Options::default()
        };
        let out = self
            .out
            .as_mut()
            .ok_or_else(|| Error::Config("CSV sink not started".into()))?;
        tabula_export::write(out, Format::Csv, &self.columns, rows, &options)
            .map_err(|e| io_err(&self.path, e))
    }

    async fn finish(&mut self, _expected_rows: u64) -> Result<Option<u64>> {
        let err = |e| io_err(&self.path, e);
        if let Some(out) = self.out.take() {
            let file = out.into_inner().map_err(|e| err(e.into_error()))?;
            file.sync_all().map_err(err)?;
        }
        if let Some(tmp) = self.tmp.take() {
            fs::rename(&tmp, &self.path).map_err(err)?;
        }
        Ok(None)
    }

    async fn abort(&mut self) {
        let out = self.out.take();
        if let Some(tmp) = self.tmp.take() {
            drop(out);
            let _ = fs::remove_file(tmp);
        } else if let Some(out) = out
            && let Ok(file) = out.into_inner()
        {
            let _ = file.set_len(self.original_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TransferOptions, run_transfer};

    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    #[tokio::test]
    async fn reads_quotes_nulls_and_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("in.csv");
        write(
            &p,
            "id,name,note\r\n1,Ann,\"a, \"\"b\"\"\nc\"\r\n2,,\"\"\n\n3,é,x",
        );
        let mut src = CsvSource::open(&p, true).unwrap();
        let cols = src.columns().await.unwrap();
        assert_eq!(
            cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["id", "name", "note"]
        );
        let rows = src.next_batch(10).await.unwrap();
        let t = |s: &str| Value::Text(s.into());
        assert_eq!(
            rows,
            [
                vec![t("1"), t("Ann"), t("a, \"b\"\nc")],
                vec![t("2"), Value::Null, t("")],
                vec![t("3"), t("é"), t("x")],
            ]
        );
        assert!(src.next_batch(10).await.unwrap().is_empty());

        write(&p, "a,b\n1\n");
        let mut src = CsvSource::open(&p, true).unwrap();
        assert!(src.next_batch(10).await.is_err());
        write(&p, "1,2\n3,4\n");
        let mut src = CsvSource::open(&p, false).unwrap();
        assert_eq!(src.columns().await.unwrap()[1].name, "column2");
        assert_eq!(src.next_batch(10).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn csv_round_trip_modes_and_abort() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("src.csv");
        let dst = dir.path().join("dst.csv");
        write(&src_path, "id,name\n1,\"x,y\"\n2,\n3,\"\"\n");

        let opts = TransferOptions {
            batch_size: 2,
            ..TransferOptions::default()
        };
        let mut src = CsvSource::open(&src_path, true).unwrap();
        let stats = run_transfer(&mut src, &mut CsvSink::new(&dst), &opts)
            .await
            .unwrap();
        assert_eq!((stats.rows_read, stats.rows_written), (3, 3));
        let first = fs::read_to_string(&dst).unwrap();
        assert_eq!(first, "id,name\r\n1,\"x,y\"\r\n2,\r\n3,\"\"\r\n");

        // Append: no second header.
        let mut src = CsvSource::open(&src_path, true).unwrap();
        run_transfer(&mut src, &mut CsvSink::new(&dst), &opts)
            .await
            .unwrap();
        let appended = fs::read_to_string(&dst).unwrap();
        assert_eq!(appended.matches("id,name").count(), 1);
        assert_eq!(appended.lines().count(), 7);

        // Truncate first.
        let truncate = TransferOptions {
            mode: ImportMode::TruncateFirst,
            ..opts
        };
        let mut src = CsvSource::open(&src_path, true).unwrap();
        run_transfer(&mut src, &mut CsvSink::new(&dst), &truncate)
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), first);

        // A failing source leaves the target untouched, in both modes.
        let bad = dir.path().join("bad.csv");
        write(&bad, "id,name\n1,a\n2\n");
        for mode in [ImportMode::Append, ImportMode::TruncateFirst] {
            let mut src = CsvSource::open(&bad, true).unwrap();
            let o = TransferOptions {
                batch_size: 1,
                mode,
                ..opts
            };
            assert!(
                run_transfer(&mut src, &mut CsvSink::new(&dst), &o)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&dst).unwrap(), first, "{mode:?}");
        }
    }
}
