//! Turning result sets into text: CSV, TSV, JSON, SQL `INSERT` and Markdown.
//!
//! Everything streams through [`std::io::Write`], so exporting a large result
//! never builds the whole file in memory.

use std::fmt;
use std::io::{self, Write};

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
}

impl Format {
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

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::JsonLines => "jsonl",
            Format::SqlInsert => "sql",
            Format::Markdown => "md",
            Format::Xml => "xml",
            Format::Html => "html",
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
    /// Rows per INSERT statement.
    pub rows_per_insert: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            table: "my_table".into(),
            dialect: Dialect::Generic,
            header: true,
            rows_per_insert: 100,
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
        Format::Csv => write_delimited(out, columns, rows, options, b',', csv_field),
        Format::Tsv => write_delimited(out, columns, rows, options, b'\t', tsv_field),
        Format::Json => write_json(out, columns, rows),
        Format::JsonLines => write_jsonl(out, columns, rows),
        Format::SqlInsert => write_inserts(out, columns, rows, options),
        Format::Markdown => write_markdown(out, columns, rows),
        Format::Xml => write_xml(out, columns, rows),
        Format::Html => write_html(out, columns, rows),
    }
}

/// Format into a string (for the clipboard).
pub fn to_string<'a>(
    format: Format,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
) -> String {
    let mut buf = Vec::new();
    write(&mut buf, format, columns, rows, options).expect("writing to memory cannot fail");
    String::from_utf8(buf).expect("formats produce UTF-8")
}

// ----- CSV / TSV ------------------------------------------------------------

fn write_delimited<'a, W: Write>(
    out: &mut W,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
    options: &Options,
    sep: u8,
    field: fn(&str) -> std::borrow::Cow<'_, str>,
) -> io::Result<u64> {
    let line_end: &[u8] = if sep == b',' { b"\r\n" } else { b"\n" };
    if options.header {
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                out.write_all(&[sep])?;
            }
            out.write_all(field(&c.name).as_bytes())?;
        }
        out.write_all(line_end)?;
    }
    let mut n = 0;
    for row in rows {
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.write_all(&[sep])?;
            }
            // NULL is an empty field; an empty string is quoted in CSV to tell them apart.
            match v {
                Value::Null => {}
                Value::Text(s) if s.is_empty() && sep == b',' => out.write_all(b"\"\"")?,
                v => out.write_all(field(&plain_text(v)).as_bytes())?,
            }
        }
        out.write_all(line_end)?;
        n += 1;
    }
    Ok(n)
}

/// RFC 4180: quote fields containing separators, quotes or line breaks.
fn csv_field(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains([',', '"', '\n', '\r']) || s.starts_with(' ') || s.ends_with(' ') {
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
    let keys: Vec<String> = columns
        .iter()
        .map(|c| serde_json::to_string(&c.name).expect("strings serialize"))
        .collect();
    out.write_all(b"[")?;
    let mut n = 0;
    for row in rows {
        out.write_all(if n == 0 { b"\n  {" } else { b",\n  {" })?;
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                out.write_all(b", ")?;
            }
            out.write_all(keys[i].as_bytes())?;
            out.write_all(b": ")?;
            out.write_all(json_value(v).as_bytes())?;
        }
        out.write_all(b"}")?;
        n += 1;
    }
    out.write_all(if n == 0 { b"]\n" } else { b"\n]\n" })?;
    Ok(n)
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
    let d = options.dialect;
    let table = options
        .table
        .split('.')
        .map(|part| quote_ident(part, d))
        .collect::<Vec<_>>()
        .join(".");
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
                out.write_all(b";\n")?;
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
        out.write_all(b";\n")?;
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
    let cell = |s: &str| s.replace('|', "\\|").replace(['\n', '\r'], " ");
    let header: Vec<String> = columns.iter().map(|c| cell(&c.name)).collect();
    writeln!(out, "| {} |", header.join(" | "))?;
    writeln!(
        out,
        "|{}|",
        columns
            .iter()
            .map(|_| " --- ")
            .collect::<Vec<_>>()
            .join("|")
    )?;
    let mut n = 0;
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => "NULL".into(),
                v => cell(&plain_text(v)),
            })
            .collect();
        writeln!(out, "| {} |", cells.join(" | "))?;
        n += 1;
    }
    Ok(n)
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

fn escape_xml(out: &mut dyn Write, s: &str) -> io::Result<()> {
    for ch in s.chars() {
        match ch {
            '&' => out.write_all(b"&amp;")?,
            '<' => out.write_all(b"&lt;")?,
            '>' => out.write_all(b"&gt;")?,
            '"' => out.write_all(b"&quot;")?,
            '\'' => out.write_all(b"&apos;")?,
            _ => write!(out, "{ch}")?,
        }
    }
    Ok(())
}

fn write_xml<'a>(
    out: &mut dyn Write,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    out.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n")?;
    let mut count = 0u64;
    for row in rows {
        out.write_all(b"  <row>\n")?;
        for (i, col) in columns.iter().enumerate() {
            out.write_all(b"    <")?;
            escape_xml(out, &col.name)?;
            match &row[i] {
                Value::Null => out.write_all(b" null=\"true\"/>\n")?,
                v => {
                    out.write_all(b">")?;
                    escape_xml(out, &v.to_string())?;
                    out.write_all(b"</")?;
                    escape_xml(out, &col.name)?;
                    out.write_all(b">\n")?;
                }
            }
        }
        out.write_all(b"  </row>\n")?;
        count += 1;
    }
    out.write_all(b"</rows>\n")?;
    Ok(count)
}

fn write_html<'a>(
    out: &mut dyn Write,
    columns: &[Column],
    rows: impl IntoIterator<Item = &'a Row>,
) -> io::Result<u64> {
    out.write_all(b"<table>\n  <thead><tr>")?;
    for col in columns {
        out.write_all(b"<th>")?;
        escape_xml(out, &col.name)?;
        out.write_all(b"</th>")?;
    }
    out.write_all(b"</tr></thead>\n  <tbody>\n")?;
    let mut count = 0u64;
    for row in rows {
        out.write_all(b"    <tr>")?;
        for v in row {
            out.write_all(b"<td>")?;
            if !matches!(v, Value::Null) {
                escape_xml(out, &v.to_string())?;
            }
            out.write_all(b"</td>")?;
        }
        out.write_all(b"</tr>\n")?;
        count += 1;
    }
    out.write_all(b"  </tbody>\n</table>\n")?;
    Ok(count)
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
}
