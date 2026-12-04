//! Spreadsheet source (.xlsx / .xlsm / .xlsb / .xls / .ods) via `calamine`.
//!
//! calamine reads a whole sheet at once, so the sheet's cells are held in
//! memory while it is imported (fine for the ~1M-row limit of a sheet, but
//! not constant memory like the CSV / JSON sources).

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use calamine::{Data, Range, Reader, open_workbook_auto};
use tabula_core::{Column, Error, Result, Row, Value};

use crate::RowSource;

fn err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Config(format!("{}: {e}", path.display()))
}

/// Names of the sheets of a workbook, in order.
pub fn sheet_names(path: impl AsRef<Path>) -> Result<Vec<String>> {
    let path = path.as_ref();
    let book = open_workbook_auto(path).map_err(|e| err(path, e))?;
    Ok(book.sheet_names())
}

/// Rows of one sheet. The first non-empty row names the columns when
/// `header` is set (blank names become `columnN`); completely empty rows are
/// skipped.
pub struct ExcelSource {
    range: Range<Data>,
    columns: Vec<Column>,
    /// Next row index within the range.
    next: usize,
}

impl ExcelSource {
    /// Open `sheet` of the workbook at `path` (`None`: the first sheet).
    pub fn open(path: impl AsRef<Path>, sheet: Option<&str>, header: bool) -> Result<Self> {
        let path: PathBuf = path.as_ref().to_owned();
        let mut book = open_workbook_auto(&path).map_err(|e| err(&path, e))?;
        let names = book.sheet_names();
        let name = match sheet {
            Some(s) if !s.is_empty() => {
                if !names.iter().any(|n| n == s) {
                    return Err(err(
                        &path,
                        format!("no sheet named “{s}” (sheets: {})", names.join(", ")),
                    ));
                }
                s.to_owned()
            }
            _ => names
                .first()
                .cloned()
                .ok_or_else(|| err(&path, "the workbook has no sheets"))?,
        };
        let range = book.worksheet_range(&name).map_err(|e| err(&path, e))?;
        let width = range.width();
        let mut source = Self {
            range,
            columns: Vec::new(),
            next: 0,
        };
        let first = if header { source.next_row() } else { None };
        source.columns = (0..width)
            .map(|i| Column {
                name: match first.as_ref().and_then(|r| r.get(i)) {
                    Some(Value::Null) | None => format!("column{}", i + 1),
                    Some(v) => v.display().trim().to_owned(),
                },
                type_name: "text".into(),
            })
            .collect();
        Ok(source)
    }

    fn next_row(&mut self) -> Option<Row> {
        while self.next < self.range.height() {
            let ix = self.next;
            self.next += 1;
            let row: Row = (0..self.range.width())
                .map(|c| self.range.get((ix, c)).map_or(Value::Null, cell_value))
                .collect();
            if row.iter().any(|v| !v.is_null()) {
                return Some(row);
            }
        }
        None
    }
}

/// A cell as a value: integral numbers become integers, dates ISO text.
fn cell_value(d: &Data) -> Value {
    match d {
        Data::Empty => Value::Null,
        Data::Int(i) => Value::Int(*i),
        Data::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => Value::Int(*f as i64),
        Data::Float(f) => Value::Float(*f),
        Data::String(s) => Value::Text(s.clone()),
        Data::Bool(b) => Value::Bool(*b),
        Data::DateTime(dt) if dt.is_datetime() => {
            let (y, mo, d, h, mi, s, ms) = dt.to_ymd_hms_milli();
            Value::Text(if (h, mi, s, ms) == (0, 0, 0, 0) {
                format!("{y:04}-{mo:02}-{d:02}")
            } else if ms == 0 {
                format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
            } else {
                format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03}")
            })
        }
        Data::DateTime(dt) => Value::Float(dt.as_f64()),
        Data::DateTimeIso(s) | Data::DurationIso(s) => Value::Text(s.clone()),
        Data::Error(e) => Value::Text(e.to_string()),
    }
}

#[async_trait]
impl RowSource for ExcelSource {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        Ok(self.columns.clone())
    }

    async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.max(1) {
            match self.next_row() {
                Some(r) => rows.push(r),
                None => break,
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tabula_export::{Format, Options, write};

    #[tokio::test]
    async fn reads_sheets_types_and_dates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        // Two sheets: write one with tabula-export, then add one by hand.
        let mut book = rust_xlsxwriter::Workbook::new();
        let s1 = book.add_worksheet();
        s1.set_name("First").unwrap();
        s1.write_string(0, 0, "only").unwrap();
        let s2 = book.add_worksheet();
        s2.set_name("Data").unwrap();
        for (c, h) in ["id", "name", "price", "when", "ok", ""].iter().enumerate() {
            s2.write_string(0, c as u16, *h).unwrap();
        }
        s2.write_number(1, 0, 1.0).unwrap();
        s2.write_string(1, 1, "Ann").unwrap();
        s2.write_number(1, 2, 9.5).unwrap();
        let date = rust_xlsxwriter::ExcelDateTime::from_ymd(2024, 3, 5).unwrap();
        let fmt = rust_xlsxwriter::Format::new().set_num_format("yyyy-mm-dd");
        s2.write_datetime_with_format(1, 3, &date, &fmt).unwrap();
        s2.write_boolean(1, 4, true).unwrap();
        // Row 3 is empty (skipped); row 4 has blanks.
        s2.write_number(3, 0, 2.0).unwrap();
        s2.write_string(3, 5, "extra").unwrap();
        book.save(&path).unwrap();

        assert_eq!(sheet_names(&path).unwrap(), ["First", "Data"]);
        let mut src = ExcelSource::open(&path, Some("Data"), true).unwrap();
        let cols: Vec<String> = src
            .columns()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(cols, ["id", "name", "price", "when", "ok", "column6"]);
        let rows = src.next_batch(10).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            vec![
                Value::Int(1),
                Value::Text("Ann".into()),
                Value::Float(9.5),
                Value::Text("2024-03-05".into()),
                Value::Bool(true),
                Value::Null
            ]
        );
        assert_eq!(rows[1][0], Value::Int(2));
        assert_eq!(rows[1][5], Value::Text("extra".into()));
        assert!(src.next_batch(10).await.unwrap().is_empty());

        assert!(ExcelSource::open(&path, Some("Nope"), true).is_err());
        let mut first = ExcelSource::open(&path, None, false).unwrap();
        assert_eq!(first.columns().await.unwrap()[0].name, "column1");
        assert_eq!(
            first.next_batch(5).await.unwrap(),
            [vec![Value::Text("only".into())]]
        );

        // A file written by tabula-export reads back.
        let p2 = dir.path().join("export.xlsx");
        let columns = vec![Column {
            name: "n".into(),
            type_name: String::new(),
        }];
        let data: Vec<Row> = (0..5).map(|i| vec![Value::Int(i)]).collect();
        let mut f = std::fs::File::create(&p2).unwrap();
        write(&mut f, Format::Xlsx, &columns, &data, &Options::default()).unwrap();
        let mut src = ExcelSource::open(&p2, None, true).unwrap();
        assert_eq!(src.next_batch(100).await.unwrap(), data);
    }
}
