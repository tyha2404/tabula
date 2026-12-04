//! Turning result sets into text: CSV, TSV, JSON, JSON Lines, SQL `INSERT` /
//! `UPDATE` / upsert, Markdown, XML and HTML.
//!
//! Everything streams through [`std::io::Write`], so exporting a large result
//! never builds the whole file in memory.
//!
//! # Full values
//!
//! Exports always write complete values, never the grid's truncated display
//! text. Binary values are written as lowercase hex: `0x` + two digits per
//! byte in CSV, TSV, JSON, Markdown and HTML; dialect-specific blob literals
//! in SQL; hex digits (no prefix) with `encoding="hex"` in XML.
//!
//! # XML
//!
//! ```xml
//! <rows>
//!   <row>
//!     <id>1</id>
//!     <count__ name="count(*)">3</count__>
//!     <data encoding="hex">dead</data>
//!     <note null="true"/>
//!     <odd encoding="base64">eAF5</odd>
//!   </row>
//! </rows>
//! ```
//!
//! - Each column becomes an element named after the column, sanitized to a
//!   valid XML 1.0 `Name`: characters that are not name characters (and `:`)
//!   become `_`; a name that does not start with a letter or `_`, or that
//!   starts with `xml` in any case, gets a `_` prefix; an empty name is `_`.
//!   When the element name differs from the column name, the original is kept
//!   in a `name` attribute.
//! - NULL is an empty element with `null="true"`.
//! - Text containing characters XML 1.0 cannot represent at all (control
//!   characters below U+0020 other than tab, line feed and carriage return,
//!   and U+FFFE / U+FFFF) is written as base64 of its UTF-8 bytes, with
//!   `encoding="base64"`, so no data is lost. Carriage returns are written
//!   as `&#xD;` so XML line-end normalization keeps them.
//! - In the `name` attribute, unrepresentable characters become U+FFFD.
//!
//! # HTML
//!
//! NULL is `<td class="null">NULL</td>`; an empty string is `<td></td>`.
//!
//! # Keyed SQL formats
//!
//! [`Format::SqlUpdate`] and [`Format::SqlUpsert`] need
//! [`Options::key_columns`] (the primary key); they are listed in
//! [`Format::KEYED`], not in [`Format::ALL`]. Without valid key columns
//! [`write`] fails with [`io::ErrorKind::InvalidInput`] before writing
//! anything. Upserts per dialect:
//! - PostgreSQL, SQLite (3.24+) and Generic:
//!   `INSERT ... ON CONFLICT (pk) DO UPDATE SET c = EXCLUDED.c`
//!   (`DO NOTHING` when every column is a key column);
//! - MySQL / MariaDB: `INSERT ... ON DUPLICATE KEY UPDATE c = VALUES(c)`
//!   (`VALUES()` is deprecated but still accepted by MySQL 8 and is the
//!   only form MariaDB supports).

use std::fmt;
use std::io::{self, Write};

mod stream;

pub use stream::{StreamWriter, XLSX_MAX_ROWS};

use tabula_core::{Column, Row, Value};
use tabula_sql::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Csv,
    Tsv,
    Json,
    JsonLines,
    SqlInsert,
    Markdown,
    Xml,
    Html,
    /// One `UPDATE ... WHERE <key columns>` per row; needs
    /// [`Options::key_columns`].
    SqlUpdate,
    /// `INSERT` that updates existing rows on a key conflict; needs
    /// [`Options::key_columns`].
    SqlUpsert,
    /// Excel workbook (binary: files only, not the clipboard).
    Xlsx,
}

impl Format {
    /// Formats that need no options beyond the defaults.
    pub const ALL: [Format; 8] = [
        Format::Csv,
        Format::Tsv,
        Format::Json,
        Format::JsonLines,
        Format::SqlInsert,
        Format::Markdown,
        Format::Xml,
        Format::Html,
    ];

    /// Everything a file can be exported as without extra options.
    pub const FILES: [Format; 9] = [
        Format::Csv,
        Format::Tsv,
        Format::Xlsx,
        Format::Json,
        Format::JsonLines,
        Format::SqlInsert,
        Format::Markdown,
        Format::Xml,
        Format::Html,
    ];

    /// Binary formats cannot go to the clipboard.
    pub fn is_binary(self) -> bool {
        self == Format::Xlsx
    }

    /// Formats that need [`Options::key_columns`].
    pub const KEYED: [Format; 2] = [Format::SqlUpdate, Format::SqlUpsert];

    /// Whether this format needs [`Options::key_columns`].
    pub fn needs_key_columns(self) -> bool {
        matches!(self, Format::SqlUpdate | Format::SqlUpsert)
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::JsonLines => "jsonl",
            Format::SqlInsert | Format::SqlUpdate | Format::SqlUpsert => "sql",
            Format::Markdown => "md",
            Format::Xml => "xml",
            Format::Html => "html",
            Format::Xlsx => "xlsx",
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Format::Csv => "CSV",
            Format::Tsv => "TSV",
            Format::Json => "JSON",
            Format::JsonLines => "JSON Lines",
            Format::SqlInsert => "SQL INSERT",
            Format::Markdown => "Markdown",
            Format::Xml => "XML",
            Format::Html => "HTML",
            Format::SqlUpdate => "SQL UPDATE",
            Format::SqlUpsert => "SQL upsert",
            Format::Xlsx => "Excel",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Target table for SQL INSERT (may include a schema: `public.users`).
    pub table: String,
    /// Quoting and literal rules for SQL INSERT.
    pub dialect: Dialect,
    /// Include the header row (CSV / TSV).
    pub header: bool,
    /// Rows per INSERT statement (SQL INSERT and upsert).
    pub rows_per_insert: usize,
    /// Columns identifying a row (the primary key), for SQL UPDATE and
    /// upsert. Names must match result column names exactly.
    pub key_columns: Vec<String>,
    /// Field separator of [`Format::Csv`] (`,` by default; `;` and `|` are
    /// common). TSV always uses a tab.
    pub delimiter: u8,
    /// How NULL is written in CSV / TSV (empty by default: an empty
    /// unquoted field). In CSV a text value equal to it is quoted so the two
    /// stay distinct.
    pub null_text: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            table: "my_table".into(),
            dialect: Dialect::Generic,
            header: true,
            rows_per_insert: 100,
            key_columns: Vec::new(),
            delimiter: b',',
            null_text: String::new(),
        }
    }
}

/// Write `rows` to `out`. Returns the number of rows written.
pub fn write<'a, W: Write>(
    out: &mut W,
    format: Format,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    match format {
        Format::Csv | Format::Tsv => {
            if options.header {
                write_delimited_header(out, format, columns, options)?;
            }
            write_delimited_rows(out, format, rows, options)
        }
        Format::Json => write_json(out, columns, rows),
        Format::JsonLines => write_jsonl(out, columns, rows),
        Format::SqlInsert => write_inserts(out, columns, rows, options),
        Format::Markdown => write_markdown(out, columns, rows),
        Format::Xml => write_xml(out, columns, rows),
        Format::Html => write_html(out, columns, rows),
        Format::SqlUpdate => write_updates(out, columns, rows, options),
        Format::SqlUpsert => write_upserts(out, columns, rows, options),
        Format::Xlsx => write_xlsx(out, columns, rows, options),
    }
}

/// Format into a string (for the clipboard).
///
/// Never panics: when the format cannot be produced (a keyed format without
/// valid [`Options::key_columns`]), the result is a single SQL comment line
/// `-- cannot export: <reason>`. Use [`try_to_string`] to get the error.
pub fn to_string<'a>(
    format: Format,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> String {
    try_to_string(format, columns, rows, options)
        .unwrap_or_else(|e| format!("-- cannot export: {e}\n"))
}

/// Format into a string, reporting invalid options as an error.
pub fn try_to_string<'a>(
    format: Format,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<String> {
    if format.is_binary() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{format} is a binary format; export it to a file"),
        ));
    }
    let mut buf = Vec::new();
    write(&mut buf, format, columns, rows, options)?;
    Ok(String::from_utf8(buf).expect("formats produce UTF-8"))
}

// ----- Excel ----------------------------------------------------------------

/// Excel keeps at most this many characters in a cell.
const XLSX_MAX_CELL: usize = 32_767;
/// Integers beyond this lose precision as Excel numbers: written as text.
const XLSX_MAX_EXACT_INT: i64 = 1 << 53;

fn write_xlsx<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    use rust_xlsxwriter::{Format as CellFormat, Workbook};
    let err = |e: rust_xlsxwriter::XlsxError| io::Error::other(e.to_string());
    let mut book = Workbook::new();
    let sheet = book.add_worksheet();
    sheet.set_name("Result").map_err(err)?;
    let bold = CellFormat::new().set_bold();
    let mut row_ix: u32 = 0;
    if options.header {
        for (c, col) in columns.iter().enumerate() {
            sheet
                .write_string_with_format(0, c as u16, &col.name, &bold)
                .map_err(err)?;
        }
        sheet.set_freeze_panes(1, 0).map_err(err)?;
        row_ix = 1;
    }
    let mut count = 0;
    for row in rows {
        xlsx_row(sheet, row_ix, row).map_err(err)?;
        row_ix += 1;
        count += 1;
    }
    let bytes = book.save_to_buffer().map_err(err)?;
    out.write_all(&bytes)?;
    Ok(count)
}

/// Write the cells of one row (typed: numbers, booleans, text).
fn xlsx_row(
    sheet: &mut rust_xlsxwriter::Worksheet,
    row_ix: u32,
    row: &Row,
) -> Result<(), rust_xlsxwriter::XlsxError> {
    let text = |s: &str| -> String {
        match s.char_indices().nth(XLSX_MAX_CELL) {
            Some((i, _)) => s[..i].to_owned(),
            None => s.to_owned(),
        }
    };
    for (c, v) in row.iter().enumerate() {
        let c = c as u16;
        match v {
            Value::Null => {}
            Value::Bool(b) => {
                sheet.write_boolean(row_ix, c, *b)?;
            }
            Value::Int(i) if i.abs() <= XLSX_MAX_EXACT_INT => {
                sheet.write_number(row_ix, c, *i as f64)?;
            }
            Value::Float(f) if f.is_finite() => {
                sheet.write_number(row_ix, c, *f)?;
            }
            Value::Decimal(d) => match d.parse::<f64>() {
                // Only when the number survives the round trip exactly.
                Ok(f) if f.is_finite() && d.len() <= 15 => {
                    sheet.write_number(row_ix, c, f)?;
                }
                _ => {
                    sheet.write_string(row_ix, c, text(d))?;
                }
            },
            Value::Bytes(b) => {
                sheet.write_string(row_ix, c, text(&hex(b)))?;
            }
            other => {
                sheet.write_string(row_ix, c, text(&other.display()))?;
            }
        }
    }
    Ok(())
}

// ----- CSV / TSV ------------------------------------------------------------

fn delimiter(format: Format, options: &Options) -> u8 {
    match format {
        Format::Tsv => b'\t',
        _ => options.delimiter,
    }
}

fn line_end(format: Format) -> &'static [u8] {
    if format == Format::Csv {
        b"\r\n"
    } else {
        b"\n"
    }
}

fn write_delimited_header<W: Write + ?Sized>(
    out: &mut W,
    format: Format,
    columns: &[Column],
    options: &Options,
) -> io::Result<()> {
    let sep = delimiter(format, options);
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            out.write_all(&[sep])?;
        }
        out.write_all(delimited_field(format, sep, &options.null_text, &c.name).as_bytes())?;
    }
    out.write_all(line_end(format))
}

fn write_delimited_rows<'a, W: Write + ?Sized>(
    out: &mut W,
    format: Format,
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    let sep = delimiter(format, options);
    let csv = format == Format::Csv;
    let mut n = 0;
    for row in rows {
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.write_all(&[sep])?;
            }
            // NULL is the NULL text (empty by default); an empty string is
            // quoted in CSV to tell them apart.
            match v {
                Value::Null => out.write_all(options.null_text.as_bytes())?,
                Value::Text(s) if s.is_empty() && csv => out.write_all(b"\"\"")?,
                v => out.write_all(
                    delimited_field(format, sep, &options.null_text, &plain_text(v)).as_bytes(),
                )?,
            }
        }
        out.write_all(line_end(format))?;
        n += 1;
    }
    Ok(n)
}

fn delimited_field<'s>(
    format: Format,
    sep: u8,
    null_text: &str,
    s: &'s str,
) -> std::borrow::Cow<'s, str> {
    if format == Format::Csv {
        csv_field(s, sep as char, null_text)
    } else {
        tsv_field(s)
    }
}

/// RFC 4180: quote fields containing separators, quotes or line breaks (and
/// a value spelled like a non-empty NULL text).
fn csv_field<'s>(s: &'s str, sep: char, null_text: &str) -> std::borrow::Cow<'s, str> {
    if s.contains([sep, '"', '\n', '\r'])
        || s.starts_with(' ')
        || s.ends_with(' ')
        || (!null_text.is_empty() && s == null_text)
    {
        format!("\"{}\"", s.replace('"', "\"\"")).into()
    } else {
        s.into()
    }
}

/// TSV (spreadsheet paste): tabs and line breaks would break the grid.
fn tsv_field(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains(['\t', '\n', '\r']) {
        s.replace(['\t', '\n', '\r'], " ").into()
    } else {
        s.into()
    }
}

/// Value as plain text (no quoting); bytes as hex.
fn plain_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bytes(b) => hex(b),
        v => v.display().into_owned(),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ----- JSON -----------------------------------------------------------------

fn write_json<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    let keys = json_keys(columns);
    out.write_all(b"[")?;
    let mut n = 0;
    for row in rows {
        write_json_row(out, &keys, row, n == 0)?;
        n += 1;
    }
    out.write_all(if n == 0 { b"]\n" } else { b"\n]\n" })?;
    Ok(n)
}

fn json_keys(columns: &[Column]) -> Vec<String> {
    columns
        .iter()
        .map(|c| serde_json::to_string(&c.name).expect("strings serialize"))
        .collect()
}

/// One object of a JSON array (after `[` or the previous object).
fn write_json_row<W: Write + ?Sized>(
    out: &mut W,
    keys: &[String],
    row: &Row,
    first: bool,
) -> io::Result<()> {
    out.write_all(if first { b"\n  {" } else { b",\n  {" })?;
    for (i, v) in row.iter().enumerate().take(keys.len()) {
        if i > 0 {
            out.write_all(b", ")?;
        }
        out.write_all(keys[i].as_bytes())?;
        out.write_all(b": ")?;
        out.write_all(json_value(v).as_bytes())?;
    }
    out.write_all(b"}")
}

fn json_value(v: &Value) -> String {
    let string = |s: &str| serde_json::to_string(s).expect("strings serialize");
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => serde_json::Number::from_f64(*f)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".into()),
        Value::Float(f) => string(&f.to_string()),
        // Keep exact decimals as JSON numbers when they are valid ones.
        Value::Decimal(d) if serde_json::from_str::<serde_json::Number>(d).is_ok() => d.clone(),
        Value::Decimal(d) => string(d),
        // Embed JSON documents as JSON, not as strings.
        Value::Json(j) => match serde_json::from_str::<serde_json::Value>(j) {
            Ok(parsed) => parsed.to_string(),
            Err(_) => string(j),
        },
        Value::Bytes(b) => string(&hex(b)),
        Value::Text(s) => string(s),
        Value::Unsupported(ty) => string(&format!("<{ty}>")),
    }
}

// ----- SQL INSERT -----------------------------------------------------------

fn write_inserts<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    write_insert_batches(out, columns, rows, options, "")
}

/// Quoted, possibly schema-qualified target table.
fn quoted_table(options: &Options) -> String {
    options
        .table
        .split('.')
        .map(|part| quote_ident(part, options.dialect))
        .collect::<Vec<_>>()
        .join(".")
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Positions of [`Options::key_columns`] in `columns`.
fn key_indices(columns: &[Column], options: &Options) -> io::Result<Vec<usize>> {
    if options.key_columns.is_empty() {
        return Err(invalid_input(
            "no key columns given (the table's primary key is needed)".into(),
        ));
    }
    options
        .key_columns
        .iter()
        .map(|k| {
            columns
                .iter()
                .position(|c| &c.name == k)
                .ok_or_else(|| invalid_input(format!("key column {k:?} is not in the result")))
        })
        .collect()
}

fn write_updates<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    let d = options.dialect;
    let keys = key_indices(columns, options)?;
    let set_cols: Vec<usize> = (0..columns.len()).filter(|i| !keys.contains(i)).collect();
    if set_cols.is_empty() {
        return Err(invalid_input(
            "every column is a key column: nothing to update".into(),
        ));
    }
    let table = quoted_table(options);
    let names: Vec<String> = columns.iter().map(|c| quote_ident(&c.name, d)).collect();
    let mut n = 0;
    for row in rows {
        write!(out, "UPDATE {table} SET ")?;
        for (j, &i) in set_cols.iter().enumerate() {
            if j > 0 {
                out.write_all(b", ")?;
            }
            write!(out, "{} = {}", names[i], sql_literal(&row[i], d))?;
        }
        out.write_all(b" WHERE ")?;
        for (j, &i) in keys.iter().enumerate() {
            if j > 0 {
                out.write_all(b" AND ")?;
            }
            match &row[i] {
                Value::Null => write!(out, "{} IS NULL", names[i])?,
                v => write!(out, "{} = {}", names[i], sql_literal(v, d))?,
            }
        }
        out.write_all(b";\n")?;
        n += 1;
    }
    Ok(n)
}

fn write_upserts<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> io::Result<u64> {
    let d = options.dialect;
    let keys = key_indices(columns, options)?;
    let name = |i: usize| quote_ident(&columns[i].name, d);
    let others: Vec<usize> = (0..columns.len()).filter(|i| !keys.contains(i)).collect();
    let suffix = match d {
        Dialect::MySql => {
            // No-op assignment of the key when there is nothing else to set.
            let targets = if others.is_empty() { &keys } else { &others };
            let sets: Vec<String> = targets
                .iter()
                .map(|&i| {
                    if others.is_empty() {
                        format!("{0} = {0}", name(i))
                    } else {
                        format!("{0} = VALUES({0})", name(i))
                    }
                })
                .collect();
            format!("\nON DUPLICATE KEY UPDATE {}", sets.join(", "))
        }
        _ => {
            let target: Vec<String> = keys.iter().map(|&i| name(i)).collect();
            if others.is_empty() {
                format!("\nON CONFLICT ({}) DO NOTHING", target.join(", "))
            } else {
                let sets: Vec<String> = others
                    .iter()
                    .map(|&i| format!("{0} = EXCLUDED.{0}", name(i)))
                    .collect();
                format!(
                    "\nON CONFLICT ({}) DO UPDATE SET {}",
                    target.join(", "),
                    sets.join(", ")
                )
            }
        }
    };
    write_insert_batches(out, columns, rows, options, &suffix)
}

/// Multi-row `INSERT` statements of [`Options::rows_per_insert`] rows, each
/// followed by `suffix` (an upsert clause, or nothing).
fn write_insert_batches<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
    suffix: &str,
) -> io::Result<u64> {
    let d = options.dialect;
    let table = quoted_table(options);
    let column_list = columns
        .iter()
        .map(|c| quote_ident(&c.name, d))
        .collect::<Vec<_>>()
        .join(", ");
    let per = options.rows_per_insert.max(1);

    let mut n: u64 = 0;
    for row in rows {
        if n.is_multiple_of(per as u64) {
            if n > 0 {
                writeln!(out, "{suffix};")?;
            }
            write!(out, "INSERT INTO {table} ({column_list}) VALUES\n  (")?;
        } else {
            out.write_all(b",\n  (")?;
        }
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.write_all(b", ")?;
            }
            out.write_all(sql_literal(v, d).as_bytes())?;
        }
        out.write_all(b")")?;
        n += 1;
    }
    if n > 0 {
        writeln!(out, "{suffix};")?;
    }
    Ok(n)
}

pub fn quote_ident(ident: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::MySql => format!("`{}`", ident.replace('`', "``")),
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

/// A value as a SQL literal for `dialect`.
pub fn sql_literal(v: &Value, dialect: Dialect) -> String {
    let string = |s: &str| {
        let mut escaped = s.replace('\'', "''");
        if dialect == Dialect::MySql {
            escaped = escaped.replace('\\', "\\\\");
        }
        format!("'{escaped}'")
    };
    match v {
        Value::Null | Value::Unsupported(_) => "NULL".into(),
        Value::Bool(b) => match dialect {
            Dialect::Sqlite => (*b as u8).to_string(),
            _ => if *b { "TRUE" } else { "FALSE" }.into(),
        },
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => format!("{f:?}"),
        Value::Float(f) if dialect == Dialect::Postgres => format!("'{f}'::float8"),
        Value::Float(_) => "NULL".into(),
        Value::Decimal(d) if d.parse::<f64>().is_ok_and(f64::is_finite) => d.clone(),
        Value::Decimal(d) => string(d),
        Value::Text(s) | Value::Json(s) => string(s),
        Value::Bytes(b) => {
            let digits: String = b.iter().map(|x| format!("{x:02x}")).collect();
            match dialect {
                Dialect::Postgres => format!("'\\x{digits}'::bytea"),
                _ => format!("X'{digits}'"),
            }
        }
    }
}

// ----- Markdown -------------------------------------------------------------

fn write_markdown<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    write_markdown_header(out, columns)?;
    let mut n = 0;
    for row in rows {
        write_markdown_row(out, row)?;
        n += 1;
    }
    Ok(n)
}

fn markdown_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn write_markdown_header<W: Write + ?Sized>(out: &mut W, columns: &[Column]) -> io::Result<()> {
    let header: Vec<String> = columns.iter().map(|c| markdown_cell(&c.name)).collect();
    writeln!(out, "| {} |", header.join(" | "))?;
    writeln!(
        out,
        "|{}|",
        columns
            .iter()
            .map(|_| " --- ")
            .collect::<Vec<_>>()
            .join("|")
    )
}

fn write_markdown_row<W: Write + ?Sized>(out: &mut W, row: &Row) -> io::Result<()> {
    let cells: Vec<String> = row
        .iter()
        .map(|v| match v {
            Value::Null => "NULL".into(),
            v => markdown_cell(&plain_text(v)),
        })
        .collect();
    writeln!(out, "| {} |", cells.join(" | "))
}

fn write_jsonl<'a>(
    out: &mut dyn Write,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    let keys: Vec<String> = columns
        .iter()
        .map(|c| serde_json::to_string(&c.name).expect("strings serialize"))
        .collect();
    let mut count = 0u64;
    for row in rows {
        out.write_all(b"{")?;
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            out.write_all(keys[i].as_bytes())?;
            out.write_all(b":")?;
            out.write_all(json_value(v).as_bytes())?;
        }
        out.write_all(b"}\n")?;
        count += 1;
    }
    Ok(count)
}

// ----- XML ------------------------------------------------------------------

/// Characters XML 1.0 documents may contain at all (`Char` production;
/// Rust `char`s are never surrogates).
fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && c != '\u{FFFE}' && c != '\u{FFFF}')
}

/// XML 1.0 (5th edition) `NameStartChar`, without `:` (namespaces).
fn is_name_start(c: char) -> bool {
    matches!(c,
        'A'..='Z' | '_' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

/// XML 1.0 `NameChar`, without `:`.
fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

/// A valid XML element name for column `name` (see the module docs).
pub fn xml_element_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if is_name_char(c) { c } else { '_' })
        .collect();
    let needs_prefix = match out.chars().next() {
        None => true,
        Some(first) => !is_name_start(first) || out.to_lowercase().starts_with("xml"),
    };
    if needs_prefix {
        out.insert(0, '_');
    }
    out
}

/// Escape element text; the caller guarantees every char is an XML char.
fn escape_xml_text(out: &mut dyn Write, s: &str) -> io::Result<()> {
    for ch in s.chars() {
        match ch {
            '&' => out.write_all(b"&amp;")?,
            '<' => out.write_all(b"&lt;")?,
            '>' => out.write_all(b"&gt;")?,
            // A raw CR would be normalized away by XML parsers.
            '\r' => out.write_all(b"&#xD;")?,
            _ => write!(out, "{ch}")?,
        }
    }
    Ok(())
}

/// Escape a double-quoted attribute value; unrepresentable chars become
/// U+FFFD, whitespace controls are character references (attribute
/// normalization would turn them into spaces).
fn escape_xml_attr(out: &mut dyn Write, s: &str) -> io::Result<()> {
    for ch in s.chars() {
        match ch {
            '&' => out.write_all(b"&amp;")?,
            '<' => out.write_all(b"&lt;")?,
            '>' => out.write_all(b"&gt;")?,
            '"' => out.write_all(b"&quot;")?,
            '\t' => out.write_all(b"&#x9;")?,
            '\n' => out.write_all(b"&#xA;")?,
            '\r' => out.write_all(b"&#xD;")?,
            c if !is_xml_char(c) => out.write_all("\u{FFFD}".as_bytes())?,
            c => write!(out, "{c}")?,
        }
    }
    Ok(())
}

/// Standard base64 (RFC 4648, with padding).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (k, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if k <= chunk.len() {
                out.push(ALPHABET[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn write_xml<'a>(
    out: &mut dyn Write,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    let tags = XmlTags::new(columns)?;
    out.write_all(XML_HEAD)?;
    let mut count = 0u64;
    for row in rows {
        tags.write_row(out, row)?;
        count += 1;
    }
    out.write_all(XML_TAIL)?;
    Ok(count)
}

const XML_HEAD: &[u8] = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n";
const XML_TAIL: &[u8] = b"</rows>\n";

/// Element names of the columns.
struct XmlTags {
    /// Opening tags without the closing `>`, e.g. `<count__ name="count(*)"`.
    open: Vec<Vec<u8>>,
    names: Vec<String>,
}

impl XmlTags {
    fn new(columns: &[Column]) -> io::Result<Self> {
        let mut open = Vec::with_capacity(columns.len());
        let mut names = Vec::with_capacity(columns.len());
        for col in columns {
            let element = xml_element_name(&col.name);
            let mut tag = Vec::new();
            write!(tag, "<{element}")?;
            if element != col.name {
                tag.extend_from_slice(b" name=\"");
                escape_xml_attr(&mut tag, &col.name)?;
                tag.push(b'"');
            }
            open.push(tag);
            names.push(element);
        }
        Ok(Self { open, names })
    }

    fn write_row(&self, out: &mut dyn Write, row: &Row) -> io::Result<()> {
        out.write_all(b"  <row>\n")?;
        for (i, v) in row.iter().enumerate().take(self.names.len()) {
            out.write_all(b"    ")?;
            out.write_all(&self.open[i])?;
            match v {
                Value::Null => {
                    out.write_all(b" null=\"true\"/>\n")?;
                    continue;
                }
                Value::Bytes(b) => {
                    out.write_all(b" encoding=\"hex\">")?;
                    out.write_all(&hex(b).as_bytes()[2..])?;
                }
                v => {
                    let text = plain_text(v);
                    if text.chars().all(is_xml_char) {
                        out.write_all(b">")?;
                        escape_xml_text(out, &text)?;
                    } else {
                        out.write_all(b" encoding=\"base64\">")?;
                        out.write_all(base64(text.as_bytes()).as_bytes())?;
                    }
                }
            }
            writeln!(out, "</{}>", self.names[i])?;
        }
        out.write_all(b"  </row>\n")
    }
}

// ----- HTML -----------------------------------------------------------------

fn escape_html(out: &mut dyn Write, s: &str) -> io::Result<()> {
    for ch in s.chars() {
        match ch {
            '&' => out.write_all(b"&amp;")?,
            '<' => out.write_all(b"&lt;")?,
            '>' => out.write_all(b"&gt;")?,
            '"' => out.write_all(b"&quot;")?,
            '\'' => out.write_all(b"&#39;")?,
            _ => write!(out, "{ch}")?,
        }
    }
    Ok(())
}

fn write_html<'a>(
    out: &mut dyn Write,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    write_html_head(out, columns)?;
    let mut count = 0u64;
    for row in rows {
        write_html_row(out, row)?;
        count += 1;
    }
    out.write_all(HTML_TAIL)?;
    Ok(count)
}

const HTML_TAIL: &[u8] = b"  </tbody>\n</table>\n";

fn write_html_head(out: &mut dyn Write, columns: &[Column]) -> io::Result<()> {
    out.write_all(b"<table>\n  <thead><tr>")?;
    for col in columns {
        out.write_all(b"<th>")?;
        escape_html(out, &col.name)?;
        out.write_all(b"</th>")?;
    }
    out.write_all(b"</tr></thead>\n  <tbody>\n")
}

fn write_html_row(out: &mut dyn Write, row: &Row) -> io::Result<()> {
    out.write_all(b"    <tr>")?;
    for v in row {
        if v.is_null() {
            out.write_all(b"<td class=\"null\">NULL</td>")?;
            continue;
        }
        out.write_all(b"<td>")?;
        escape_html(out, &plain_text(v))?;
        out.write_all(b"</td>")?;
    }
    out.write_all(b"</tr>\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(names: &[&str]) -> Vec<Column> {
        names
            .iter()
            .map(|n| Column {
                name: n.to_string(),
                type_name: String::new(),
            })
            .collect()
    }

    #[test]
    fn xlsx_keeps_types_and_refuses_clipboard() {
        use std::io::Read as _;
        let columns = cols(&["id", "name", "big", "price", "flag", "none"]);
        let rows = vec![vec![
            Value::Int(42),
            Value::Text("Ngọc <&>".into()),
            Value::Int(9_007_199_254_740_993),
            Value::Decimal("12.50".into()),
            Value::Bool(true),
            Value::Null,
        ]];
        let mut buf = Vec::new();
        let n = write(&mut buf, Format::Xlsx, &columns, &rows, &Options::default()).unwrap();
        assert_eq!(n, 1);
        assert_eq!(&buf[..2], b"PK");
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(buf)).unwrap();
        let mut sheet = String::new();
        zip.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut sheet)
            .unwrap();
        assert!(sheet.contains("<v>42</v>"), "{sheet}");
        assert!(sheet.contains("<v>12.5</v>"), "{sheet}");
        assert!(sheet.contains(r#"t="b"><v>1</v>"#), "{sheet}");
        let mut strings = String::new();
        zip.by_name("xl/sharedStrings.xml")
            .unwrap()
            .read_to_string(&mut strings)
            .unwrap();
        assert!(strings.contains("Ngọc &lt;&amp;&gt;"), "{strings}");
        // Too big for an exact Excel number: kept as text.
        assert!(strings.contains("9007199254740993"), "{strings}");
        assert!(try_to_string(Format::Xlsx, &columns, &rows, &Options::default()).is_err());
    }

    fn sample() -> (Vec<Column>, Vec<Row>) {
        (
            cols(&["id", "name", "note"]),
            vec![
                vec![
                    Value::Int(1),
                    Value::Text("Ann".into()),
                    Value::Text("a, \"b\"\nc".into()),
                ],
                vec![Value::Int(2), Value::Null, Value::Text(String::new())],
            ],
        )
    }

    #[test]
    fn csv_quotes_and_nulls() {
        let (c, r) = sample();
        assert_eq!(
            to_string(Format::Csv, &c, &r, &Options::default()),
            "id,name,note\r\n1,Ann,\"a, \"\"b\"\"\nc\"\r\n2,,\"\"\r\n"
        );
    }

    #[test]
    fn tsv_for_spreadsheets() {
        let (c, r) = sample();
        let opts = Options {
            header: false,
            ..Options::default()
        };
        assert_eq!(
            to_string(Format::Tsv, &c, &r, &opts),
            "1\tAnn\ta, \"b\" c\n2\t\t\n"
        );
    }

    #[test]
    fn json_types() {
        let c = cols(&["i", "f", "d", "j", "b", "n", "t", "nan"]);
        let r = vec![vec![
            Value::Int(-3),
            Value::Float(1.5),
            Value::Decimal("12345678901234567890.01".into()),
            Value::Json("{\"a\": [1, 2]}".into()),
            Value::Bytes(vec![0xde, 0xad]),
            Value::Null,
            Value::Text("q\"uote".into()),
            Value::Decimal("NaN".into()),
        ]];
        let json = to_string(Format::Json, &c, &r, &Options::default());
        assert_eq!(
            json,
            "[\n  {\"i\": -3, \"f\": 1.5, \"d\": 12345678901234567890.01, \"j\": {\"a\":[1,2]}, \
             \"b\": \"0xdead\", \"n\": null, \"t\": \"q\\\"uote\", \"nan\": \"NaN\"}\n]\n"
        );
        assert_eq!(
            to_string(Format::Json, &c, &Vec::<Row>::new(), &Options::default()),
            "[]\n"
        );
    }

    #[test]
    fn sql_inserts_batch_and_escape() {
        let (c, r) = sample();
        let opts = Options {
            table: "public.people".into(),
            dialect: Dialect::Postgres,
            rows_per_insert: 1,
            ..Options::default()
        };
        assert_eq!(
            to_string(Format::SqlInsert, &c, &r, &opts),
            "INSERT INTO \"public\".\"people\" (\"id\", \"name\", \"note\") VALUES\n  (1, 'Ann', 'a, \"b\"\nc');\n\
             INSERT INTO \"public\".\"people\" (\"id\", \"name\", \"note\") VALUES\n  (2, NULL, '');\n"
        );
    }

    #[test]
    fn sql_literals_per_dialect() {
        let text = Value::Text("it's \\ ok".into());
        assert_eq!(sql_literal(&text, Dialect::Postgres), "'it''s \\ ok'");
        assert_eq!(sql_literal(&text, Dialect::MySql), "'it''s \\\\ ok'");
        let bytes = Value::Bytes(vec![0xca, 0xfe]);
        assert_eq!(sql_literal(&bytes, Dialect::Postgres), "'\\xcafe'::bytea");
        assert_eq!(sql_literal(&bytes, Dialect::MySql), "X'cafe'");
        assert_eq!(sql_literal(&Value::Bool(true), Dialect::Sqlite), "1");
        assert_eq!(sql_literal(&Value::Float(2.0), Dialect::Generic), "2.0");
        assert_eq!(quote_ident("we`ird", Dialect::MySql), "`we``ird`");
    }

    #[test]
    fn markdown_table() {
        let (c, r) = sample();
        assert_eq!(
            to_string(Format::Markdown, &c, &r, &Options::default()),
            "| id | name | note |\n| --- | --- | --- |\n| 1 | Ann | a, \"b\" c |\n| 2 | NULL |  |\n"
        );
    }

    #[test]
    fn streams_many_rows() {
        let c = cols(&["n"]);
        let rows: Vec<Row> = (0..10_000).map(|i| vec![Value::Int(i)]).collect();
        let mut sink = io::sink();
        assert_eq!(
            write(&mut sink, Format::Csv, &c, &rows, &Options::default()).unwrap(),
            10_000
        );
        let sql = to_string(Format::SqlInsert, &c, &rows, &Options::default());
        assert_eq!(sql.matches("INSERT INTO").count(), 100);
    }

    /// The probe from the review: odd column names, a control character,
    /// a long blob and NULLs.
    fn probe() -> (Vec<Column>, Vec<Row>) {
        (
            cols(&["total amount", "count(*)", "b"]),
            vec![
                vec![
                    Value::Text("x\u{1}y".into()),
                    Value::Text(String::new()),
                    Value::Bytes(vec![0xab; 40]),
                ],
                vec![Value::Null, Value::Null, Value::Null],
            ],
        )
    }

    #[test]
    fn xml_element_names_are_valid() {
        assert_eq!(xml_element_name("id"), "id");
        assert_eq!(xml_element_name("count(*)"), "count___");
        assert_eq!(xml_element_name("total amount"), "total_amount");
        assert_eq!(xml_element_name("1st"), "_1st");
        assert_eq!(xml_element_name("-x"), "_-x");
        assert_eq!(xml_element_name("XmlData"), "_XmlData");
        assert_eq!(xml_element_name("a:b"), "a_b");
        assert_eq!(xml_element_name(""), "_");
        assert_eq!(xml_element_name("é.ñ-1"), "é.ñ-1");
    }

    #[test]
    fn xml_is_well_formed_and_lossless() {
        let (c, r) = probe();
        let xml = to_string(Format::Xml, &c, &r, &Options::default());
        let blob = "ab".repeat(40);
        assert_eq!(
            xml,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n  <row>\n    \
                 <total_amount name=\"total amount\" encoding=\"base64\">eAF5</total_amount>\n    \
                 <count___ name=\"count(*)\"></count___>\n    \
                 <b encoding=\"hex\">{blob}</b>\n  </row>\n  <row>\n    \
                 <total_amount name=\"total amount\" null=\"true\"/>\n    \
                 <count___ name=\"count(*)\" null=\"true\"/>\n    \
                 <b null=\"true\"/>\n  </row>\n</rows>\n"
            )
        );
        // No forbidden control character is ever written.
        assert!(!xml.chars().any(|ch| ch < ' ' && ch != '\n'));
    }

    #[test]
    fn xml_escapes_text_and_attributes() {
        let c = cols(&["a\"<&\u{2}", "ok"]);
        let r = vec![vec![
            Value::Text("<&>\"' line\r\nend".into()),
            Value::Int(5),
        ]];
        let xml = to_string(Format::Xml, &c, &r, &Options::default());
        assert!(
            xml.contains(
                "<a____ name=\"a&quot;&lt;&amp;\u{FFFD}\">&lt;&amp;&gt;\"' line&#xD;\nend</a____>"
            ),
            "{xml}"
        );
        assert!(xml.contains("<ok>5</ok>"), "{xml}");
    }

    #[test]
    fn base64_matches_rfc4648() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn html_full_blobs_and_distinct_null() {
        let (c, r) = probe();
        let html = to_string(Format::Html, &c, &r, &Options::default());
        let blob = format!("0x{}", "ab".repeat(40));
        assert!(
            html.contains(&format!(
                "<tr><td>x\u{1}y</td><td></td><td>{blob}</td></tr>"
            )),
            "{html}"
        );
        assert!(html.contains(
            "<tr><td class=\"null\">NULL</td><td class=\"null\">NULL</td><td class=\"null\">NULL</td></tr>"
        ));
        assert!(html.contains("<th>count(*)</th>"));
        let r = vec![vec![
            Value::Text("<b>'x'</b>".into()),
            Value::Null,
            Value::Null,
        ]];
        let html = to_string(Format::Html, &c, &r, &Options::default());
        assert!(
            html.contains("<td>&lt;b&gt;&#39;x&#39;&lt;/b&gt;</td>"),
            "{html}"
        );
    }

    #[test]
    fn no_text_format_truncates_blobs() {
        let (c, r) = probe();
        let blob = "ab".repeat(40);
        for f in Format::ALL {
            let out = to_string(f, &c, &r, &Options::default());
            assert!(out.contains(&blob), "{f} truncates blobs:\n{out}");
            assert!(!out.contains('…'), "{f}");
        }
    }

    fn keyed(dialect: Dialect, keys: &[&str]) -> Options {
        Options {
            table: "public.people".into(),
            dialect,
            key_columns: keys.iter().map(|k| k.to_string()).collect(),
            ..Options::default()
        }
    }

    #[test]
    fn sql_update_per_row_keyed_on_pk() {
        let (c, r) = sample();
        assert_eq!(
            to_string(
                Format::SqlUpdate,
                &c,
                &r,
                &keyed(Dialect::Postgres, &["id"])
            ),
            "UPDATE \"public\".\"people\" SET \"name\" = 'Ann', \"note\" = 'a, \"b\"\nc' WHERE \"id\" = 1;\n\
             UPDATE \"public\".\"people\" SET \"name\" = NULL, \"note\" = '' WHERE \"id\" = 2;\n"
        );
        let r2 = vec![vec![Value::Null, Value::Text("x".into()), Value::Int(3)]];
        assert_eq!(
            to_string(
                Format::SqlUpdate,
                &c,
                &r2,
                &keyed(Dialect::MySql, &["id", "note"])
            ),
            "UPDATE `public`.`people` SET `name` = 'x' WHERE `id` IS NULL AND `note` = 3;\n"
        );
    }

    #[test]
    fn sql_upsert_per_dialect() {
        let (c, r) = sample();
        let head = |q: char| {
            format!(
                "INSERT INTO {q}public{q}.{q}people{q} ({q}id{q}, {q}name{q}, {q}note{q}) VALUES\n  \
                 (1, 'Ann', 'a, \"b\"\nc'),\n  (2, NULL, '')"
            )
        };
        assert_eq!(
            to_string(
                Format::SqlUpsert,
                &c,
                &r,
                &keyed(Dialect::Postgres, &["id"])
            ),
            format!(
                "{}\nON CONFLICT (\"id\") DO UPDATE SET \"name\" = EXCLUDED.\"name\", \"note\" = EXCLUDED.\"note\";\n",
                head('"')
            )
        );
        assert_eq!(
            to_string(Format::SqlUpsert, &c, &r, &keyed(Dialect::Sqlite, &["id"])),
            to_string(
                Format::SqlUpsert,
                &c,
                &r,
                &keyed(Dialect::Postgres, &["id"])
            )
        );
        assert_eq!(
            to_string(Format::SqlUpsert, &c, &r, &keyed(Dialect::MySql, &["id"])),
            format!(
                "{}\nON DUPLICATE KEY UPDATE `name` = VALUES(`name`), `note` = VALUES(`note`);\n",
                head('`')
            )
        );
        // Every column a key: nothing to update.
        let one = cols(&["id"]);
        let rows = vec![vec![Value::Int(1)]];
        assert_eq!(
            to_string(
                Format::SqlUpsert,
                &one,
                &rows,
                &keyed(Dialect::Postgres, &["id"])
            ),
            "INSERT INTO \"public\".\"people\" (\"id\") VALUES\n  (1)\nON CONFLICT (\"id\") DO NOTHING;\n"
        );
        assert!(
            to_string(
                Format::SqlUpsert,
                &one,
                &rows,
                &keyed(Dialect::MySql, &["id"])
            )
            .ends_with("ON DUPLICATE KEY UPDATE `id` = `id`;\n")
        );
        // Batches each carry the clause.
        let opts = Options {
            rows_per_insert: 1,
            ..keyed(Dialect::Postgres, &["id"])
        };
        let sql = to_string(Format::SqlUpsert, &c, &r, &opts);
        assert_eq!(sql.matches("ON CONFLICT").count(), 2, "{sql}");
    }

    #[test]
    fn keyed_formats_reject_missing_keys() {
        let (c, r) = sample();
        let mut out = Vec::new();
        for f in Format::KEYED {
            assert!(f.needs_key_columns());
            for keys in [&[][..], &["nope"][..]] {
                let err = write(&mut out, f, &c, &r, &keyed(Dialect::Postgres, keys)).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(out.is_empty(), "nothing written before the error");
                assert!(
                    to_string(f, &c, &r, &keyed(Dialect::Postgres, keys))
                        .starts_with("-- cannot export: ")
                );
            }
        }
        let err = try_to_string(
            Format::SqlUpdate,
            &cols(&["id"]),
            &[vec![Value::Int(1)]],
            &keyed(Dialect::Postgres, &["id"]),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!Format::ALL.iter().any(|f| f.needs_key_columns()));
    }
}
