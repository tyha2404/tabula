//! Rows pasted from a spreadsheet or another grid: tab-separated lines, as
//! Excel, LibreOffice, Google Sheets and Tabula's own Copy write them.

/// One pasted cell, as the grid stages it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PastedCell {
    /// Empty cell: leave the column out so the database default applies.
    Default,
    /// The unquoted text `NULL`.
    Null,
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pasted {
    pub rows: Vec<Vec<PastedCell>>,
    /// The first line matched the column names and was skipped.
    pub skipped_header: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteError {
    Empty,
    /// A row has more cells than the result has columns (1-based row number).
    TooManyCells {
        row: usize,
        cells: usize,
        columns: usize,
    },
}

impl std::fmt::Display for PasteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasteError::Empty => write!(f, "The clipboard has no rows to paste."),
            PasteError::TooManyCells {
                row,
                cells,
                columns,
            } => write!(
                f,
                "Row {row} has {cells} cells but the table has {columns} columns; \
                 copy only the columns of this table."
            ),
        }
    }
}

/// Parse clipboard text into rows of at most `columns.len()` cells. A first
/// line equal to the column names (case ignored) is taken as a header.
pub fn parse_pasted_rows(text: &str, columns: &[String]) -> Result<Pasted, PasteError> {
    let mut rows = split_tsv(text);
    // Spreadsheets end the copy with a newline: no empty last row.
    while rows
        .last()
        .is_some_and(|r| r.iter().all(|(c, _)| c.is_empty()))
    {
        rows.pop();
    }
    if rows.is_empty() {
        return Err(PasteError::Empty);
    }
    let skipped_header = rows[0].len() == columns.len()
        && rows[0]
            .iter()
            .zip(columns)
            .all(|((cell, _), name)| cell.trim().eq_ignore_ascii_case(name));
    if skipped_header {
        rows.remove(0);
        if rows.is_empty() {
            return Err(PasteError::Empty);
        }
    }
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            if row.len() > columns.len() {
                return Err(PasteError::TooManyCells {
                    row: i + 1 + usize::from(skipped_header),
                    cells: row.len(),
                    columns: columns.len(),
                });
            }
            Ok(row
                .into_iter()
                .map(|(cell, quoted)| match cell.as_str() {
                    "" if !quoted => PastedCell::Default,
                    "NULL" if !quoted => PastedCell::Null,
                    _ => PastedCell::Text(cell),
                })
                .collect())
        })
        .collect::<Result<_, _>>()?;
    Ok(Pasted {
        rows,
        skipped_header,
    })
}

/// Split TSV with spreadsheet quoting: a cell starting with `"` may hold
/// tabs, newlines and `""`. Each cell comes with whether it was quoted.
fn split_tsv(text: &str) -> Vec<Vec<(String, bool)>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut at_cell_start = true;
    while let Some(c) = chars.next() {
        if at_cell_start && c == '"' {
            quoted = true;
            at_cell_start = false;
            // Quoted cell: read up to the closing quote.
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        cell.push('"');
                    } else {
                        break;
                    }
                } else {
                    cell.push(c);
                }
            }
            continue;
        }
        at_cell_start = false;
        match c {
            '\t' => {
                row.push((std::mem::take(&mut cell), quoted));
                quoted = false;
                at_cell_start = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push((std::mem::take(&mut cell), quoted));
                rows.push(std::mem::take(&mut row));
                quoted = false;
                at_cell_start = true;
            }
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() || quoted {
        row.push((cell, quoted));
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use PastedCell::*;

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn text(s: &str) -> PastedCell {
        Text(s.into())
    }

    #[test]
    fn excel_rows_with_trailing_newline() {
        let p = parse_pasted_rows("1\tAnn\r\n2\tBob\r\n", &cols(&["id", "name"])).unwrap();
        assert_eq!(
            p.rows,
            [vec![text("1"), text("Ann")], vec![text("2"), text("Bob")]]
        );
        assert!(!p.skipped_header);
    }

    #[test]
    fn header_is_skipped_and_short_rows_keep_defaults() {
        let p = parse_pasted_rows("ID\tName\n\tAnn\n5", &cols(&["id", "name"])).unwrap();
        assert!(p.skipped_header);
        assert_eq!(p.rows, [vec![Default, text("Ann")], vec![text("5")]]);
    }

    #[test]
    fn null_and_quoted_cells() {
        let p = parse_pasted_rows(
            "NULL\t\"a\tb\"\n\"line1\nline2\"\t\"say \"\"hi\"\"\"\n\"NULL\"\t\"\"",
            &cols(&["a", "b"]),
        )
        .unwrap();
        assert_eq!(
            p.rows,
            [
                vec![Null, text("a\tb")],
                vec![text("line1\nline2"), text("say \"hi\"")],
                // Quoted: literal text, and an explicitly empty string.
                vec![text("NULL"), text("")],
            ]
        );
    }

    #[test]
    fn errors() {
        assert_eq!(
            parse_pasted_rows("\n\n", &cols(&["a"])),
            Err(PasteError::Empty)
        );
        assert_eq!(
            parse_pasted_rows("a\n", &cols(&["a"])),
            Err(PasteError::Empty)
        );
        assert_eq!(
            parse_pasted_rows("1\t2\t3", &cols(&["a", "b"])),
            Err(PasteError::TooManyCells {
                row: 1,
                cells: 3,
                columns: 2
            })
        );
    }
}
