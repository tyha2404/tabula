//! The table and row filter of a simple data-changing statement, so the app
//! can read the rows it will change before running it (for the change log).

use crate::Dialect;
use crate::lexer::{Lexer, Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Insert,
    Update,
    Delete,
}

/// `UPDATE t SET … WHERE f`, `DELETE FROM t WHERE f` or `INSERT INTO t …`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub kind: WriteKind,
    /// Table name as written (quotes kept), e.g. `public."Order"`.
    pub table: String,
    /// Body of the top-level WHERE; `None` means every row.
    pub filter: Option<String>,
}

impl WriteTarget {
    /// `SELECT *` of the rows an UPDATE or DELETE will change (`None` for
    /// INSERT).
    pub fn select_sql(&self) -> Option<String> {
        if self.kind == WriteKind::Insert {
            return None;
        }
        Some(match &self.filter {
            Some(f) => format!("SELECT * FROM {} WHERE {f}", self.table),
            None => format!("SELECT * FROM {}", self.table),
        })
    }

    /// `SELECT count(*)` of the rows an UPDATE or DELETE will change, so the
    /// user sees how many before confirming (`None` for INSERT).
    pub fn count_sql(&self) -> Option<String> {
        if self.kind == WriteKind::Insert {
            return None;
        }
        Some(match &self.filter {
            Some(f) => format!("SELECT count(*) FROM {} WHERE {f}", self.table),
            None => format!("SELECT count(*) FROM {}", self.table),
        })
    }
}

/// Recognize a single-table statement; anything else (aliases, joins,
/// `UPDATE … FROM`, `DELETE … USING`, CTEs, MySQL modifiers) gives `None`,
/// because its rows cannot be selected with a plain `SELECT`.
pub fn write_target(sql: &str, dialect: Dialect) -> Option<WriteTarget> {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !t.is_trivia())
        .collect();
    let is = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is_word(sql, w));
    let (kind, name_at) = if is(0, "UPDATE") {
        (WriteKind::Update, 1)
    } else if is(0, "DELETE") && is(1, "FROM") {
        (WriteKind::Delete, 2)
    } else if is(0, "INSERT") && is(1, "INTO") {
        (WriteKind::Insert, 2)
    } else {
        return None;
    };
    // Name: part ('.' part)*
    let mut i = name_at;
    let start = tokens.get(i)?.range.start;
    let mut end;
    loop {
        let t = tokens.get(i)?;
        if !matches!(t.kind, TokenKind::Word | TokenKind::QuotedIdent) {
            return None;
        }
        end = t.range.end;
        i += 1;
        if tokens.get(i).is_some_and(|t| t.text(sql) == ".") {
            i += 1;
        } else {
            break;
        }
    }
    let table = sql[start..end].to_owned();
    if ["ONLY", "LOW_PRIORITY", "IGNORE", "QUICK"]
        .iter()
        .any(|w| table.eq_ignore_ascii_case(w))
    {
        return None;
    }
    if kind == WriteKind::Insert {
        return Some(WriteTarget {
            kind,
            table,
            filter: None,
        });
    }
    // UPDATE must go straight to SET; DELETE to WHERE or the end.
    let next = tokens.get(i);
    let at_end = |t: Option<&Token>| t.is_none_or(|t| t.text(sql) == ";");
    match kind {
        WriteKind::Update if !is(i, "SET") => return None,
        WriteKind::Delete if !(at_end(next) || is(i, "WHERE")) => return None,
        _ => {}
    }
    let mut depth = 0i32;
    let mut filter_start = None;
    let mut filter_end = None;
    for t in &tokens[i..] {
        match t.text(sql) {
            "(" => depth += 1,
            ")" => depth -= 1,
            ";" if depth == 0 => {
                filter_end.get_or_insert(t.range.start);
                break;
            }
            _ => {}
        }
        if depth != 0 || t.kind != TokenKind::Word {
            continue;
        }
        let w = t.text(sql).to_ascii_uppercase();
        match w.as_str() {
            "FROM" | "USING" | "JOIN" => return None,
            "WHERE" if filter_start.is_none() => filter_start = Some(t.range.end),
            "RETURNING" | "ORDER" | "LIMIT" if filter_start.is_some() => {
                filter_end.get_or_insert(t.range.start);
            }
            // LIMIT/ORDER without WHERE: the changed rows are not "all rows".
            "ORDER" | "LIMIT" => return None,
            _ => {}
        }
    }
    let filter = filter_start.map(|s| {
        let e = filter_end.unwrap_or(sql.len()).max(s);
        sql[s..e].trim().to_owned()
    });
    if filter.as_deref() == Some("") {
        return None;
    }
    Some(WriteTarget {
        kind,
        table,
        filter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> Option<(WriteKind, String, Option<String>)> {
        write_target(sql, Dialect::Postgres).map(|w| (w.kind, w.table, w.filter))
    }

    #[test]
    fn count_sql_mirrors_the_filter() {
        let w = write_target(
            "UPDATE public.\"Order\" SET a = 1 WHERE id > 5",
            Dialect::Postgres,
        )
        .unwrap();
        assert_eq!(
            w.count_sql().as_deref(),
            Some("SELECT count(*) FROM public.\"Order\" WHERE id > 5")
        );
        let w = write_target("DELETE FROM t", Dialect::MySql).unwrap();
        assert_eq!(w.count_sql().as_deref(), Some("SELECT count(*) FROM t"));
        let w = write_target("INSERT INTO t VALUES (1)", Dialect::Sqlite).unwrap();
        assert_eq!(w.count_sql(), None);
    }

    #[test]
    fn simple_statements() {
        assert_eq!(
            t("UPDATE public.\"Order\" SET a = (1) WHERE id IN (1, 2) RETURNING *;"),
            Some((
                WriteKind::Update,
                "public.\"Order\"".into(),
                Some("id IN (1, 2)".into())
            ))
        );
        assert_eq!(
            t("delete from t where a = 'x; y'"),
            Some((WriteKind::Delete, "t".into(), Some("a = 'x; y'".into())))
        );
        assert_eq!(
            t("DELETE FROM t"),
            Some((WriteKind::Delete, "t".into(), None))
        );
        assert_eq!(
            t("INSERT INTO s.t (a) VALUES (1)"),
            Some((WriteKind::Insert, "s.t".into(), None))
        );
        let w = write_target("UPDATE t SET a = 1 WHERE b = 2", Dialect::MySql).unwrap();
        assert_eq!(w.select_sql().unwrap(), "SELECT * FROM t WHERE b = 2");
    }

    #[test]
    fn statements_a_plain_select_cannot_mirror() {
        for sql in [
            "UPDATE t x SET a = 1",
            "UPDATE t SET a = u.a FROM u WHERE u.id = t.id",
            "DELETE FROM t USING u WHERE u.id = t.id",
            "DELETE FROM t x WHERE x.a = 1",
            "UPDATE t SET a = 1 LIMIT 5",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "UPDATE ONLY t SET a = 1",
            "SELECT 1",
        ] {
            assert_eq!(t(sql), None, "{sql}");
        }
    }

    #[test]
    fn subqueries_in_where_are_kept() {
        assert_eq!(
            t("DELETE FROM t WHERE id IN (SELECT id FROM u JOIN v USING (k))"),
            Some((
                WriteKind::Delete,
                "t".into(),
                Some("id IN (SELECT id FROM u JOIN v USING (k))".into())
            ))
        );
    }
}
