//! Streaming data import and DB-to-DB transfer pipeline (`RowSource -> RowSink`).
//!
//! [`run_transfer`] pulls batches from a [`RowSource`] and pushes them into a
//! [`RowSink`], then checks the counts instead of trusting the sink:
//!
//! * a sink reporting more rows written than it was given is an error;
//! * rows the sink reports as not written fail the transfer unless
//!   [`TransferOptions::allow_failed_rows`] is set (they are then counted in
//!   [`TransferStats::rows_failed`]);
//! * sinks that can count their target (e.g. [`DriverSink`]) verify that
//!   exactly the rows read arrived before committing, and undo the transfer
//!   otherwise.
//!
//! On any error the sink is [aborted](RowSink::abort) (a [`DriverSink`] rolls
//! its transaction back, including the truncation of
//! [`ImportMode::TruncateFirst`]).
//!
//! Implementations: [`DriverSource`] / [`DriverSink`] over any
//! [`tabula_core::Connection`]; [`CsvSource`] / [`CsvSink`],
//! [`ExcelSource`] (.xlsx / .xls / .ods), [`JsonSource`] (array of objects or
//! JSON Lines) and [`ExportSink`] (any `tabula-export` format, optionally
//! gzipped) for files.

mod convert;
mod csv;
mod driver;
mod excel;
mod export;
mod json;
mod paste;

pub use convert::Conversion;
pub use csv::{CsvSink, CsvSource};
pub use driver::{DriverSink, DriverSource};
pub use excel::{ExcelSource, sheet_names};
pub use export::ExportSink;
pub use json::JsonSource;
pub use paste::{PasteError, Pasted, PastedCell, parse_pasted_rows};

use async_trait::async_trait;
use tabula_core::{Column, Error, QueryError, Result, Row};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImportMode {
    /// Keep the target's rows and add the new ones.
    #[default]
    Append,
    /// Empty the target first (in the same transaction for database sinks,
    /// so a failed transfer keeps the old rows).
    TruncateFirst,
    /// Insert new rows and update the rows whose key already exists
    /// (PostgreSQL / SQLite `ON CONFLICT … DO UPDATE`, MySQL
    /// `ON DUPLICATE KEY UPDATE`); see [`DriverSink::with_key_columns`].
    Upsert,
}

/// What a sink does with a row the target rejects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorPolicy {
    /// Fail the whole transfer (nothing is kept: all or nothing).
    #[default]
    Stop,
    /// Skip the row, remember why, and go on ([`RowError`]).
    Skip,
}

/// A row that was not written, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowError {
    /// 1-based position of the row in the source (data rows, after any
    /// header line).
    pub row: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransferStats {
    pub rows_read: u64,
    /// Rows the sink reported as written.
    pub rows_written: u64,
    /// Rows read but not written (only non-zero with `allow_failed_rows`).
    pub rows_failed: u64,
    /// Rows the sink counted in its target after writing, when it can count.
    pub rows_verified: Option<u64>,
}

impl TransferStats {
    /// Every row read was written (and verified, where the sink can count).
    pub fn is_complete(&self) -> bool {
        self.rows_written == self.rows_read
            && self.rows_failed == 0
            && self.rows_verified.is_none_or(|n| n == self.rows_read)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferOptions {
    /// Rows per batch read from the source and handed to the sink.
    pub batch_size: usize,
    pub mode: ImportMode,
    /// Accept a sink writing fewer rows than it was given (e.g. a sink that
    /// skips duplicates) instead of failing.
    pub allow_failed_rows: bool,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            batch_size: 1000,
            mode: ImportMode::Append,
            allow_failed_rows: false,
        }
    }
}

#[async_trait]
pub trait RowSource: Send {
    /// Columns of the rows this source produces (may start reading).
    async fn columns(&mut self) -> Result<Vec<Column>>;

    /// Up to `max_rows` rows; an empty batch means the end.
    async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>>;
}

#[async_trait]
pub trait RowSink: Send {
    /// Prepare the target for rows with `columns` (open a transaction,
    /// truncate for [`ImportMode::TruncateFirst`], write a header...).
    async fn begin(&mut self, _columns: &[Column], _mode: ImportMode) -> Result<()> {
        Ok(())
    }

    /// Write `rows`; returns how many were written.
    async fn write_batch(&mut self, rows: &[Row]) -> Result<u64>;

    /// Make the written rows durable. Sinks that can count their target
    /// check that `expected_rows` arrived, failing (and undoing what they
    /// can) otherwise, and return the count they verified.
    async fn finish(&mut self, _expected_rows: u64) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Undo what can be undone after a failure. Errors are ignored.
    async fn abort(&mut self) {}
}

/// Error for a count that does not add up.
pub(crate) fn mismatch(message: String) -> Error {
    Error::Query(QueryError {
        message,
        code: Some("transfer-count-mismatch".into()),
        position: None,
        detail: None,
        hint: None,
    })
}

/// Stream every row of `source` into `sink`, verifying the counts (see the
/// crate docs). The sink is aborted on any error.
pub async fn run_transfer(
    source: &mut dyn RowSource,
    sink: &mut dyn RowSink,
    options: &TransferOptions,
) -> Result<TransferStats> {
    let result = transfer(source, sink, options).await;
    if result.is_err() {
        sink.abort().await;
    }
    result
}

async fn transfer(
    source: &mut dyn RowSource,
    sink: &mut dyn RowSink,
    options: &TransferOptions,
) -> Result<TransferStats> {
    let mut stats = TransferStats::default();
    let batch_size = options.batch_size.max(1);
    let columns = source.columns().await?;
    sink.begin(&columns, options.mode).await?;
    loop {
        let batch = source.next_batch(batch_size).await?;
        if batch.is_empty() {
            break;
        }
        let n = batch.len() as u64;
        stats.rows_read += n;
        let written = sink.write_batch(&batch).await?;
        if written > n {
            return Err(mismatch(format!(
                "the sink reported {written} rows written for a batch of {n}"
            )));
        }
        if written < n && !options.allow_failed_rows {
            return Err(mismatch(format!(
                "only {written} of {n} rows of a batch were written"
            )));
        }
        stats.rows_written += written;
        stats.rows_failed += n - written;
    }
    stats.rows_verified = sink.finish(stats.rows_written).await?;
    if let Some(verified) = stats.rows_verified
        && verified != stats.rows_written
    {
        return Err(mismatch(format!(
            "{} rows were written but the target holds {verified} new rows",
            stats.rows_written
        )));
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_core::Value;

    pub(crate) struct VecSource {
        pub rows: Vec<Row>,
        pub pos: usize,
    }

    #[async_trait]
    impl RowSource for VecSource {
        async fn columns(&mut self) -> Result<Vec<Column>> {
            Ok(vec![Column {
                name: "n".into(),
                type_name: "int".into(),
            }])
        }

        async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
            let end = (self.pos + max_rows).min(self.rows.len());
            let slice = self.rows[self.pos..end].to_vec();
            self.pos = end;
            Ok(slice)
        }
    }

    /// A sink whose reported counts are off by `skew` per batch.
    #[derive(Default)]
    struct VecSink {
        rows: Vec<Row>,
        skew: i64,
        mode: Option<ImportMode>,
        finished: bool,
        aborted: bool,
        verify: Option<u64>,
    }

    #[async_trait]
    impl RowSink for VecSink {
        async fn begin(&mut self, _columns: &[Column], mode: ImportMode) -> Result<()> {
            self.mode = Some(mode);
            if mode == ImportMode::TruncateFirst {
                self.rows.clear();
            }
            Ok(())
        }

        async fn write_batch(&mut self, rows: &[Row]) -> Result<u64> {
            self.rows.extend_from_slice(rows);
            Ok((rows.len() as i64 + self.skew).max(0) as u64)
        }

        async fn finish(&mut self, _expected: u64) -> Result<Option<u64>> {
            self.finished = true;
            Ok(self.verify)
        }

        async fn abort(&mut self) {
            self.aborted = true;
        }
    }

    fn source(n: i64) -> VecSource {
        VecSource {
            rows: (0..n).map(|i| vec![Value::Int(i)]).collect(),
            pos: 0,
        }
    }

    fn opts(batch_size: usize) -> TransferOptions {
        TransferOptions {
            batch_size,
            ..TransferOptions::default()
        }
    }

    #[tokio::test]
    async fn transfers_in_batches() {
        let mut sink = VecSink::default();
        let stats = run_transfer(&mut source(3), &mut sink, &opts(2))
            .await
            .unwrap();
        assert_eq!(stats.rows_read, 3);
        assert_eq!(stats.rows_written, 3);
        assert_eq!(stats.rows_failed, 0);
        assert!(stats.is_complete());
        assert_eq!(sink.rows.len(), 3);
        assert!(sink.finished && !sink.aborted);
    }

    #[tokio::test]
    async fn over_reporting_sink_is_an_error() {
        let mut sink = VecSink {
            skew: 5,
            ..VecSink::default()
        };
        let err = run_transfer(&mut source(3), &mut sink, &opts(2))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("for a batch of 2"), "{err}");
        assert!(sink.aborted && !sink.finished);
    }

    #[tokio::test]
    async fn under_reporting_sink_fails_unless_allowed() {
        let mut sink = VecSink {
            skew: -1,
            ..VecSink::default()
        };
        assert!(
            run_transfer(&mut source(3), &mut sink, &opts(2))
                .await
                .is_err()
        );
        assert!(sink.aborted);

        let mut sink = VecSink {
            skew: -1,
            ..VecSink::default()
        };
        let options = TransferOptions {
            allow_failed_rows: true,
            ..opts(2)
        };
        let stats = run_transfer(&mut source(3), &mut sink, &options)
            .await
            .unwrap();
        assert_eq!(
            (stats.rows_read, stats.rows_written, stats.rows_failed),
            (3, 1, 2)
        );
        assert!(!stats.is_complete());
    }

    #[tokio::test]
    async fn verified_count_must_match() {
        let mut sink = VecSink {
            verify: Some(2),
            ..VecSink::default()
        };
        let err = run_transfer(&mut source(3), &mut sink, &opts(10))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("holds 2"), "{err}");
        assert!(sink.aborted);
    }

    #[tokio::test]
    async fn truncate_first_reaches_the_sink() {
        let mut sink = VecSink {
            rows: vec![vec![Value::Int(99)]],
            ..VecSink::default()
        };
        let options = TransferOptions {
            mode: ImportMode::TruncateFirst,
            ..opts(10)
        };
        run_transfer(&mut source(2), &mut sink, &options)
            .await
            .unwrap();
        assert_eq!(sink.mode, Some(ImportMode::TruncateFirst));
        assert_eq!(sink.rows, [vec![Value::Int(0)], vec![Value::Int(1)]]);
    }
}
