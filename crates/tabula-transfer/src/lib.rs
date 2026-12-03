//! Streaming data import and DB-to-DB transfer pipeline (`RowSource -> RowSink`).

use tabula_core::{Result, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    Append,
    TruncateFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferStats {
    pub rows_read: u64,
    pub rows_written: u64,
    pub rows_failed: u64,
}

pub trait RowSource {
    fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>>;
}

pub trait RowSink {
    fn write_batch(&mut self, rows: &[Row]) -> Result<u64>;
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Stream batches from `source` into `sink` until `source` returns an empty batch.
pub fn run_transfer(
    source: &mut dyn RowSource,
    sink: &mut dyn RowSink,
    batch_size: usize,
) -> Result<TransferStats> {
    let mut stats = TransferStats {
        rows_read: 0,
        rows_written: 0,
        rows_failed: 0,
    };
    let batch_size = batch_size.max(1);
    loop {
        let batch = source.next_batch(batch_size)?;
        if batch.is_empty() {
            break;
        }
        stats.rows_read += batch.len() as u64;
        let written = sink.write_batch(&batch)?;
        stats.rows_written += written;
        stats.rows_failed += (batch.len() as u64).saturating_sub(written);
    }
    sink.finish()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_core::Value;

    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
    }

    impl RowSource for VecSource {
        fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
            if self.pos >= self.rows.len() {
                return Ok(Vec::new());
            }
            let end = (self.pos + max_rows).min(self.rows.len());
            let slice = self.rows[self.pos..end].to_vec();
            self.pos = end;
            Ok(slice)
        }
    }

    struct VecSink {
        rows: Vec<Row>,
    }

    impl RowSink for VecSink {
        fn write_batch(&mut self, rows: &[Row]) -> Result<u64> {
            self.rows.extend_from_slice(rows);
            Ok(rows.len() as u64)
        }
    }

    #[test]
    fn transfers_in_batches() {
        let mut src = VecSource {
            rows: vec![
                vec![Value::Int(1)],
                vec![Value::Int(2)],
                vec![Value::Int(3)],
            ],
            pos: 0,
        };
        let mut sink = VecSink { rows: Vec::new() };
        let stats = run_transfer(&mut src, &mut sink, 2).unwrap();
        assert_eq!(stats.rows_read, 3);
        assert_eq!(stats.rows_written, 3);
        assert_eq!(stats.rows_failed, 0);
        assert_eq!(sink.rows.len(), 3);
    }
}
