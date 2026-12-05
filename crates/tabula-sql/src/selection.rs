//! Running a selection: notice when it cuts a data-changing statement short,
//! e.g. an `UPDATE … SET …` selected without the `WHERE` line below it.

use std::ops::Range;

use crate::{Dialect, analyze, split};

/// Warnings about statements of `text` that `selection` covers only in part.
///
/// Only statements that change data or schema are reported: selecting a
/// piece of a `SELECT` (a subquery, a CTE) is a normal thing to do.
pub fn partial_selection_warnings(
    text: &str,
    selection: Range<usize>,
    dialect: Dialect,
) -> Vec<String> {
    if selection.is_empty() || selection.end > text.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for stmt in split(text, dialect) {
        let r = &stmt.range;
        let overlaps = selection.start < r.end && r.start < selection.end;
        let covered = selection.start <= r.start && r.end <= selection.end;
        if !overlaps || covered {
            continue;
        }
        let full = analyze(&stmt.text, dialect);
        if !full.modifies {
            continue;
        }
        let start = selection.start.max(r.start);
        let end = selection.end.min(r.end);
        let Some(part) = text.get(start..end) else {
            continue;
        };
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let cut = analyze(part, dialect);
        let summary = one_line(&stmt.text, 70);
        if cut.danger.is_some() && full.danger.is_none() {
            out.push(format!(
                "The selection leaves out part of this statement (its WHERE clause?), so it \
                 would change every row:  {summary}"
            ));
        } else if cut.modifies {
            out.push(format!(
                "The selection covers only part of this statement:  {summary}"
            ));
        }
    }
    out
}

fn one_line(sql: &str, max: usize) -> String {
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warn(text: &str, selected: &str) -> Vec<String> {
        let start = text.find(selected).unwrap();
        partial_selection_warnings(text, start..start + selected.len(), Dialect::Postgres)
    }

    #[test]
    fn selection_without_the_where_line_is_flagged() {
        let text = "UPDATE accounts SET balance = 0\nWHERE id = 7;\nSELECT 1;";
        let w = warn(text, "UPDATE accounts SET balance = 0\n");
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("change every row"), "{w:?}");
    }

    #[test]
    fn whole_statement_is_fine() {
        let text = "DELETE FROM t\nWHERE id = 1;\nSELECT 1;";
        assert!(warn(text, "DELETE FROM t\nWHERE id = 1").is_empty());
        assert!(warn(text, text).is_empty());
    }

    #[test]
    fn part_of_a_select_is_fine() {
        let text = "SELECT * FROM t WHERE id IN (SELECT id FROM u);";
        assert!(warn(text, "SELECT id FROM u").is_empty());
    }

    #[test]
    fn partly_selected_write_is_flagged() {
        let text = "DELETE FROM t WHERE id = 1 AND kind = 'x';";
        let w = warn(text, "DELETE FROM t WHERE id = 1");
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("only part"), "{w:?}");
    }
}
