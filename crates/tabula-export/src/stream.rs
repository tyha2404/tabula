//! Incremental export: [`StreamWriter`] takes the rows batch by batch, so a
//! result of any size is written with bounded memory.
//!
//! Every format is written exactly as [`crate::write`] would write the same
//! rows in one go, except that SQL formats start a new statement at each
//! batch boundary, and Excel files roll over to a new sheet ("Result 2", …)
//! every 1,048,576 rows (Excel's limit). Excel files use rust_xlsxwriter's
//! constant-memory mode (rows go to a temporary file as they are written,
//! strings are stored inline).

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use tabula_core::{Column, Row};

use crate::{
    Format, HTML_TAIL, Options, XML_HEAD, XML_TAIL, XmlTags, json_keys, write_delimited_header,
    write_delimited_rows, write_html_head, write_html_row, write_json_row, write_markdown_header,
    write_markdown_row, xlsx_row,
};

/// Rows an Excel sheet holds (header included).
pub const XLSX_MAX_ROWS: u32 = 1_048_576;

/// Where text formats go.
enum TextOut {
    File(BufWriter<File>),
    Gzip(Box<GzEncoder<BufWriter<File>>>),
    Writer(Box<dyn Write + Send>),
}

impl Write for TextOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            TextOut::File(w) => w.write(buf),
            TextOut::Gzip(w) => w.write(buf),
            TextOut::Writer(w) => w.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            TextOut::File(w) => w.write_all(buf),
            TextOut::Gzip(w) => w.write_all(buf),
            TextOut::Writer(w) => w.write_all(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            TextOut::File(w) => w.flush(),
            TextOut::Gzip(w) => w.flush(),
            TextOut::Writer(w) => w.flush(),
        }
    }
}

impl TextOut {
    fn finish(self) -> io::Result<()> {
        match self {
            TextOut::File(mut w) => w.flush(),
            TextOut::Gzip(w) => w.finish()?.flush(),
            TextOut::Writer(mut w) => w.flush(),
        }
    }
}

enum XlsxDest {
    Path(PathBuf),
    Writer(Box<dyn Write + Send>),
}

struct Xlsx {
    book: rust_xlsxwriter::Workbook,
    /// Index of the sheet being written.
    sheet: usize,
    /// Next row index in that sheet.
    row: u32,
    dest: XlsxDest,
}

enum Out {
    Text(TextOut),
    Xlsx(Box<Xlsx>),
}

/// Per-format state carried between batches.
enum State {
    Plain,
    Json { keys: Vec<String> },
    Xml(XmlTags),
}

/// Writes an export incrementally: create it (header / prologue), feed it
/// batches with [`write_rows`](Self::write_rows), then [`finish`](Self::finish)
/// it (epilogue, gzip trailer, Excel package).
pub struct StreamWriter {
    out: Out,
    format: Format,
    columns: Vec<Column>,
    options: Options,
    state: State,
    rows: u64,
}

fn xlsx_err(e: rust_xlsxwriter::XlsxError) -> io::Error {
    io::Error::other(e.to_string())
}

impl StreamWriter {
    /// Export to the file at `path` (created or truncated), gzip-compressed
    /// when `gzip` is set (not for Excel, which is already compressed).
    pub fn create(
        path: &Path,
        gzip: bool,
        format: Format,
        columns: &[Column],
        options: &Options,
    ) -> io::Result<Self> {
        if format == Format::Xlsx {
            if gzip {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Excel files are already compressed: gzip is not available for them",
                ));
            }
            return Self::start_xlsx(XlsxDest::Path(path.to_owned()), columns, options);
        }
        let file = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        let out = if gzip {
            TextOut::Gzip(Box::new(GzEncoder::new(file, Compression::default())))
        } else {
            TextOut::File(file)
        };
        Self::start_text(out, format, columns, options)
    }

    /// Export to any writer (Excel is assembled in memory at the end there;
    /// use [`create`](Self::create) for large Excel files).
    pub fn new(
        out: Box<dyn Write + Send>,
        format: Format,
        columns: &[Column],
        options: &Options,
    ) -> io::Result<Self> {
        if format == Format::Xlsx {
            return Self::start_xlsx(XlsxDest::Writer(out), columns, options);
        }
        Self::start_text(TextOut::Writer(out), format, columns, options)
    }

    fn start_text(
        mut out: TextOut,
        format: Format,
        columns: &[Column],
        options: &Options,
    ) -> io::Result<Self> {
        // Validate the options (key columns of keyed SQL formats) up front.
        if format.needs_key_columns() {
            crate::write(
                &mut io::sink(),
                format,
                columns,
                std::iter::empty::<&Row>(),
                options,
            )?;
        }
        let state = match format {
            Format::Csv | Format::Tsv => {
                if options.header {
                    write_delimited_header(&mut out, format, columns, options)?;
                }
                State::Plain
            }
            Format::Json => {
                out.write_all(b"[")?;
                State::Json {
                    keys: json_keys(columns),
                }
            }
            Format::Markdown => {
                write_markdown_header(&mut out, columns)?;
                State::Plain
            }
            Format::Xml => {
                out.write_all(XML_HEAD)?;
                State::Xml(XmlTags::new(columns)?)
            }
            Format::Html => {
                write_html_head(&mut out, columns)?;
                State::Plain
            }
            _ => State::Plain,
        };
        Ok(Self {
            out: Out::Text(out),
            format,
            columns: columns.to_vec(),
            options: options.clone(),
            state,
            rows: 0,
        })
    }

    fn start_xlsx(dest: XlsxDest, columns: &[Column], options: &Options) -> io::Result<Self> {
        let mut xlsx = Xlsx {
            book: rust_xlsxwriter::Workbook::new(),
            sheet: 0,
            row: 0,
            dest,
        };
        xlsx.add_sheet(columns, options.header)?;
        Ok(Self {
            out: Out::Xlsx(Box::new(xlsx)),
            format: Format::Xlsx,
            columns: columns.to_vec(),
            options: options.clone(),
            state: State::Plain,
            rows: 0,
        })
    }

    /// Rows written so far.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Append `rows`; returns how many were written.
    pub fn write_rows(&mut self, rows: &[Row]) -> io::Result<u64> {
        let n = rows.len() as u64;
        match &mut self.out {
            Out::Xlsx(x) => {
                for row in rows {
                    if x.row >= XLSX_MAX_ROWS {
                        x.add_sheet(&self.columns, self.options.header)?;
                    }
                    let sheet = x.book.worksheet_from_index(x.sheet).map_err(xlsx_err)?;
                    xlsx_row(sheet, x.row, row).map_err(xlsx_err)?;
                    x.row += 1;
                }
            }
            Out::Text(out) => match (&self.state, self.format) {
                (_, Format::Csv | Format::Tsv) => {
                    write_delimited_rows(out, self.format, rows, &self.options)?;
                }
                (State::Json { keys }, _) => {
                    for (i, row) in rows.iter().enumerate() {
                        write_json_row(out, keys, row, self.rows == 0 && i == 0)?;
                    }
                }
                (State::Xml(tags), _) => {
                    for row in rows {
                        tags.write_row(out, row)?;
                    }
                }
                (_, Format::Markdown) => {
                    for row in rows {
                        write_markdown_row(out, row)?;
                    }
                }
                (_, Format::Html) => {
                    for row in rows {
                        write_html_row(out, row)?;
                    }
                }
                // JSON Lines and the SQL formats need no state between
                // batches (each batch is complete statements / lines).
                (_, format) => {
                    crate::write(out, format, &self.columns, rows, &self.options)?;
                }
            },
        }
        self.rows += n;
        Ok(n)
    }

    /// Write the end of the file and close it; returns the rows written.
    pub fn finish(self) -> io::Result<u64> {
        match self.out {
            Out::Text(mut out) => {
                match (&self.state, self.format) {
                    (State::Json { .. }, _) => {
                        out.write_all(if self.rows == 0 { b"]\n" } else { b"\n]\n" })?
                    }
                    (State::Xml(_), _) => out.write_all(XML_TAIL)?,
                    (_, Format::Html) => out.write_all(HTML_TAIL)?,
                    _ => {}
                }
                out.finish()?;
            }
            Out::Xlsx(mut x) => match x.dest {
                XlsxDest::Path(ref path) => {
                    let path = path.clone();
                    x.book.save(&path).map_err(xlsx_err)?;
                }
                XlsxDest::Writer(ref mut w) => {
                    let bytes = x.book.save_to_buffer().map_err(xlsx_err)?;
                    w.write_all(&bytes)?;
                    w.flush()?;
                }
            },
        }
        Ok(self.rows)
    }
}

impl Xlsx {
    fn add_sheet(&mut self, columns: &[Column], header: bool) -> io::Result<()> {
        let index = self.book.worksheets().len();
        let name = if index == 0 {
            "Result".to_string()
        } else {
            format!("Result {}", index + 1)
        };
        let sheet = self.book.add_worksheet_with_constant_memory();
        sheet.set_name(&name).map_err(xlsx_err)?;
        self.sheet = index;
        self.row = 0;
        if header {
            let bold = rust_xlsxwriter::Format::new().set_bold();
            for (c, col) in columns.iter().enumerate() {
                sheet
                    .write_string_with_format(0, c as u16, &col.name, &bold)
                    .map_err(xlsx_err)?;
            }
            sheet.set_freeze_panes(1, 0).map_err(xlsx_err)?;
            self.row = 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::to_string;
    use std::io::Read as _;
    use std::sync::{Arc, Mutex};
    use tabula_core::Value;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn sample() -> (Vec<Column>, Vec<Row>) {
        let columns = ["id", "name"]
            .iter()
            .map(|n| Column {
                name: n.to_string(),
                type_name: String::new(),
            })
            .collect();
        let rows = (0..7)
            .map(|i| {
                vec![
                    Value::Int(i),
                    if i % 3 == 0 {
                        Value::Null
                    } else {
                        Value::Text(format!("n,{i}"))
                    },
                ]
            })
            .collect();
        (columns, rows)
    }

    #[test]
    fn batches_match_one_shot_output() {
        let (columns, rows) = sample();
        let options = Options {
            table: "t".into(),
            key_columns: vec!["id".into()],
            ..Options::default()
        };
        for format in Format::ALL.into_iter().chain([Format::SqlUpsert]) {
            let buf = Shared::default();
            let mut w =
                StreamWriter::new(Box::new(buf.clone()), format, &columns, &options).unwrap();
            for chunk in rows.chunks(3) {
                w.write_rows(chunk).unwrap();
            }
            assert_eq!(w.finish().unwrap(), 7);
            let streamed = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            let one_shot = to_string(format, &columns, &rows, &options);
            if matches!(format, Format::SqlInsert | Format::SqlUpsert) {
                // A new statement per batch; same rows.
                assert_eq!(streamed.matches("INSERT INTO").count(), 3, "{format}");
                assert_eq!(streamed.matches("\n  (").count(), 7, "{format}");
            } else {
                assert_eq!(streamed, one_shot, "{format}");
            }
        }
    }

    #[test]
    fn csv_delimiter_null_text_and_gzip() {
        let (columns, rows) = sample();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.csv.gz");
        let options = Options {
            delimiter: b';',
            null_text: "NULL".into(),
            ..Options::default()
        };
        let mut w = StreamWriter::create(&path, true, Format::Csv, &columns, &options).unwrap();
        w.write_rows(&rows[..2]).unwrap();
        w.write_rows(&[vec![Value::Int(9), Value::Text("NULL".into())]])
            .unwrap();
        assert_eq!(w.finish().unwrap(), 3);
        let mut text = String::new();
        flate2::read::GzDecoder::new(File::open(&path).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "id;name\r\n0;NULL\r\n1;n,1\r\n9;\"NULL\"\r\n");
    }

    #[test]
    fn invalid_options_fail_before_writing() {
        let (columns, _) = sample();
        let err = StreamWriter::new(
            Box::new(io::sink()),
            Format::SqlUpdate,
            &columns,
            &Options::default(),
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let dir = tempfile::tempdir().unwrap();
        assert!(
            StreamWriter::create(
                &dir.path().join("x.xlsx"),
                true,
                Format::Xlsx,
                &columns,
                &Options::default()
            )
            .is_err()
        );
    }

    #[test]
    fn xlsx_constant_memory_file() {
        let (columns, rows) = sample();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xlsx");
        let mut w = StreamWriter::create(&path, false, Format::Xlsx, &columns, &Options::default())
            .unwrap();
        for chunk in rows.chunks(2) {
            w.write_rows(chunk).unwrap();
        }
        assert_eq!(w.finish().unwrap(), 7);
        let mut zip = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
        let mut sheet = String::new();
        zip.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sheet)
            .unwrap();
        // Inline strings (constant-memory mode), every row present.
        assert!(sheet.contains("n,5"), "{sheet}");
        assert!(sheet.contains(r#"<row r="8""#), "{sheet}");
    }
}
