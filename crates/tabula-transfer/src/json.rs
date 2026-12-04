//! JSON source: a top-level array of objects, or JSON Lines (one object per
//! line; any whitespace between objects works).
//!
//! Objects are read one at a time (bounded memory). Opening the file scans
//! it once to collect every key, so the columns are the union of all keys in
//! order of first appearance; a missing key is NULL. Numbers become integers
//! when they fit, otherwise exact decimals; nested arrays / objects are kept
//! as JSON text.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use tabula_core::{Column, Error, Result, Row, Value};

use crate::RowSource;

/// Keys of an object in document order.
struct Ordered(Vec<(String, serde_json::Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Ordered, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry::<String, serde_json::Value>()? {
                    out.push(entry);
                }
                Ok(Ordered(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// Splits a file into top-level objects without parsing them.
struct Scanner {
    path: PathBuf,
    reader: BufReader<File>,
    array: Option<bool>,
    /// 1-based line of the current position.
    line: usize,
    ended: bool,
}

impl Scanner {
    fn open(path: &Path) -> Result<Self> {
        let file =
            File::open(path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        Ok(Self {
            path: path.to_owned(),
            reader: BufReader::with_capacity(256 * 1024, file),
            array: None,
            line: 1,
            ended: false,
        })
    }

    fn fail(&self, message: impl std::fmt::Display) -> Error {
        Error::Config(format!(
            "{}: line {}: {message}",
            self.path.display(),
            self.line
        ))
    }

    fn peek(&mut self) -> Result<Option<u8>> {
        let buf = self
            .reader
            .fill_buf()
            .map_err(|e| Error::Config(format!("{}: {e}", self.path.display())))?;
        Ok(buf.first().copied())
    }

    fn bump(&mut self) -> Result<Option<u8>> {
        let b = self.peek()?;
        if let Some(b) = b {
            self.reader.consume(1);
            if b == b'\n' {
                self.line += 1;
            }
        }
        Ok(b)
    }

    fn skip_ws(&mut self) -> Result<()> {
        while let Some(b) = self.peek()? {
            if b.is_ascii_whitespace() {
                self.bump()?;
            } else if b == 0xEF {
                // UTF-8 BOM
                self.bump()?;
                self.bump()?;
                self.bump()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    /// The raw bytes of the next object (and the line it starts on).
    fn next_object(&mut self) -> Result<Option<(Vec<u8>, usize)>> {
        if self.ended {
            return Ok(None);
        }
        self.skip_ws()?;
        if self.array.is_none() {
            match self.peek()? {
                Some(b'[') => {
                    self.bump()?;
                    self.array = Some(true);
                }
                Some(b'{') => self.array = Some(false),
                None => {
                    self.ended = true;
                    return Ok(None);
                }
                Some(_) => {
                    return Err(self
                        .fail("expected an array of objects or JSON Lines (one object per line)"));
                }
            }
            self.skip_ws()?;
        }
        if self.array == Some(true) {
            if self.peek()? == Some(b',') {
                self.bump()?;
                self.skip_ws()?;
            }
            if self.peek()? == Some(b']') {
                self.bump()?;
                self.skip_ws()?;
                self.ended = true;
                if self.peek()?.is_some() {
                    return Err(self.fail("unexpected data after the closing ]"));
                }
                return Ok(None);
            }
        }
        match self.peek()? {
            None if self.array == Some(true) => return Err(self.fail("missing closing ]")),
            None => {
                self.ended = true;
                return Ok(None);
            }
            Some(b'{') => {}
            Some(_) => return Err(self.fail("expected an object")),
        }
        let start = self.line;
        let mut out = Vec::new();
        let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
        loop {
            let Some(b) = self.bump()? else {
                return Err(self.fail("unterminated object"));
            };
            out.push(b);
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(Some((out, start)));
                    }
                }
                _ => {}
            }
        }
    }

    fn parse(&self, raw: &[u8], line: usize) -> Result<Ordered> {
        serde_json::from_slice(raw).map_err(|e| {
            Error::Config(format!(
                "{}: object starting on line {line}: {e}",
                self.path.display()
            ))
        })
    }
}

/// Rows of a JSON array of objects or a JSON Lines file.
pub struct JsonSource {
    scanner: Scanner,
    columns: Vec<Column>,
}

impl JsonSource {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        // First pass: the keys.
        let mut keys: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut scan = Scanner::open(path)?;
        while let Some((raw, line)) = scan.next_object()? {
            for (k, _) in scan.parse(&raw, line)?.0 {
                if seen.insert(k.clone()) {
                    keys.push(k);
                }
            }
        }
        Ok(Self {
            scanner: Scanner::open(path)?,
            columns: keys
                .into_iter()
                .map(|name| Column {
                    name,
                    type_name: "text".into(),
                })
                .collect(),
        })
    }
}

fn json_value(v: serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Decimal(n.to_string()),
        },
        J::String(s) => Value::Text(s),
        other => Value::Json(other.to_string()),
    }
}

#[async_trait]
impl RowSource for JsonSource {
    async fn columns(&mut self) -> Result<Vec<Column>> {
        Ok(self.columns.clone())
    }

    async fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.max(1) {
            let Some((raw, line)) = self.scanner.next_object()? else {
                break;
            };
            let mut row = vec![Value::Null; self.columns.len()];
            for (k, v) in self.scanner.parse(&raw, line)?.0 {
                if let Some(i) = self.columns.iter().position(|c| c.name == k) {
                    row[i] = json_value(v);
                }
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(text: &str) -> Result<(Vec<String>, Vec<Row>)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        std::fs::write(&path, text).unwrap();
        let mut src = JsonSource::open(&path)?;
        let cols = src.columns().await?.into_iter().map(|c| c.name).collect();
        let mut rows = Vec::new();
        loop {
            let batch = src.next_batch(2).await?;
            if batch.is_empty() {
                break;
            }
            rows.extend(batch);
        }
        Ok((cols, rows))
    }

    #[tokio::test]
    async fn array_of_objects() {
        let (cols, rows) = read(
            "\u{feff}[\n {\"id\": 1, \"name\": \"A \\\"q\\\" }\"},\n {\"id\": 2, \"tags\": [1, {\"x\": \"]\"}], \"price\": 12.50},\n {\"id\": 18446744073709551615, \"name\": null}\n]\n",
        )
        .await
        .unwrap();
        assert_eq!(cols, ["id", "name", "tags", "price"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][1], Value::Text("A \"q\" }".into()));
        assert_eq!(rows[0][2], Value::Null);
        assert_eq!(rows[1][2], Value::Json("[1,{\"x\":\"]\"}]".into()));
        assert_eq!(rows[1][3], Value::Decimal("12.5".into()));
        assert_eq!(rows[2][0], Value::Decimal("18446744073709551615".into()));
    }

    #[tokio::test]
    async fn json_lines_and_errors() {
        let (cols, rows) = read("{\"a\":1}\n\n{\"b\":true,\"a\":2}\n").await.unwrap();
        assert_eq!(cols, ["a", "b"]);
        assert_eq!(
            rows,
            [
                vec![Value::Int(1), Value::Null],
                vec![Value::Int(2), Value::Bool(true)]
            ]
        );
        assert!(
            read("[1, 2]")
                .await
                .unwrap_err()
                .to_string()
                .contains("expected an object")
        );
        let e = read("{\"a\":1}\n{\"a\": }\n")
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("line 2"), "{e}");
        assert!(
            read("[{\"a\":1}")
                .await
                .unwrap_err()
                .to_string()
                .contains("missing closing")
        );
        let (cols, rows) = read("[]").await.unwrap();
        assert!(cols.is_empty() && rows.is_empty());
    }
}
