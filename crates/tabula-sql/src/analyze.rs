use crate::Dialect;
use crate::lexer::{Lexer, Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// Reads data only (SELECT, SHOW, EXPLAIN...).
    Query,
    /// Changes rows (INSERT, UPDATE, DELETE, MERGE...).
    Dml,
    /// Changes schema or permissions (CREATE, ALTER, DROP, GRANT...).
    Ddl,
    Transaction(TxControl),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxControl {
    Begin,
    Commit,
    Rollback,
    /// SAVEPOINT, RELEASE, ROLLBACK TO: stay inside the transaction.
    Savepoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    pub kind: StatementKind,
    /// Main keyword, uppercased (`SELECT`, `DELETE`... after any `WITH`).
    pub keyword: String,
    /// Whether the statement can change data or schema.
    pub modifies: bool,
    /// Why the statement deserves a confirmation, if it does.
    pub danger: Option<String>,
    /// MySQL/MariaDB commits the open transaction before (and after) this
    /// statement: earlier writes become final and ROLLBACK cannot undo
    /// them, nor the statement itself.
    pub implicit_commit: bool,
}

/// Classify one statement (as produced by [`crate::split`]).
pub fn analyze(sql: &str, dialect: Dialect) -> Analysis {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !t.is_trivia())
        .collect();
    let words = Words {
        sql,
        tokens: &tokens,
    };

    let first = words.word(0).unwrap_or_default();
    let (keyword, main_ix) = if first == "WITH" {
        words.main_after_with().unwrap_or((first.clone(), 0))
    } else {
        (first.clone(), 0)
    };

    let mut danger = None;
    let kind = match keyword.as_str() {
        "SELECT" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN" | "DESCRIBE" | "DESC" | "PRAGMA" => {
            // SELECT ... INTO creates a table in PostgreSQL; FOR UPDATE takes locks.
            if keyword == "SELECT"
                && words.has_top_level(main_ix, "INTO")
                && dialect == Dialect::Postgres
            {
                StatementKind::Ddl
            } else {
                StatementKind::Query
            }
        }
        "INSERT" | "REPLACE" | "MERGE" | "UPSERT" => StatementKind::Dml,
        "UPDATE" | "DELETE" => {
            if !words.has_top_level(main_ix, "WHERE") {
                danger = Some(format!("{keyword} without WHERE affects every row"));
            }
            StatementKind::Dml
        }
        "DROP" => {
            let what = words.word(main_ix + 1).unwrap_or_default();
            danger = Some(format!("DROP {what} cannot be undone"));
            StatementKind::Ddl
        }
        "TRUNCATE" => {
            danger = Some("TRUNCATE deletes every row".into());
            StatementKind::Ddl
        }
        "ALTER" => {
            if words.has_top_level(main_ix, "DROP") {
                danger = Some("ALTER ... DROP removes objects or data".into());
            }
            StatementKind::Ddl
        }
        "CREATE" | "COMMENT" | "GRANT" | "REVOKE" | "RENAME" | "REINDEX" | "CLUSTER" => {
            StatementKind::Ddl
        }
        "BEGIN" | "START" => StatementKind::Transaction(TxControl::Begin),
        "COMMIT" | "END" => StatementKind::Transaction(TxControl::Commit),
        "ROLLBACK" | "ABORT" => {
            // ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] x keeps the transaction open.
            if words.has_top_level(main_ix, "TO") {
                StatementKind::Transaction(TxControl::Savepoint)
            } else {
                StatementKind::Transaction(TxControl::Rollback)
            }
        }
        "SAVEPOINT" | "RELEASE" => StatementKind::Transaction(TxControl::Savepoint),
        _ => StatementKind::Other,
    };

    let modifies = match kind {
        StatementKind::Dml | StatementKind::Ddl => true,
        StatementKind::Query | StatementKind::Transaction(_) => false,
        // CALL, DO, COPY, LOAD, VACUUM...: assume the worst, except session settings.
        StatementKind::Other => !matches!(keyword.as_str(), "SET" | "USE" | "RESET" | "SHOW" | ""),
    };

    let implicit_commit = dialect == Dialect::MySql
        && match kind {
            // CREATE/DROP TEMPORARY TABLE stay inside the transaction.
            StatementKind::Ddl => {
                !(matches!(keyword.as_str(), "CREATE" | "DROP")
                    && words.word(main_ix + 1).as_deref() == Some("TEMPORARY"))
            }
            _ => match keyword.as_str() {
                "LOCK" => words.word(main_ix + 1).as_deref() != Some("INSTANCE"),
                "ANALYZE" | "OPTIMIZE" | "REPAIR" | "FLUSH" | "CACHE" => true,
                _ => false,
            },
        };

    Analysis {
        kind,
        keyword,
        modifies,
        danger,
        implicit_commit,
    }
}

/// The first table after a top-level `FROM` (`schema.table`, quotes removed),
/// used to name the target of exported INSERT statements.
pub fn source_table(sql: &str, dialect: Dialect) -> Option<String> {
    source_parts(sql, dialect).map(|parts| parts.join("."))
}

/// The table whose rows a query returns one-to-one, so its result can be
/// edited: `[schema, table]` or `[table]`. The error says why not.
pub fn editable_source(sql: &str, dialect: Dialect) -> Result<Vec<String>, String> {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !t.is_trivia())
        .collect();
    let words = Words {
        sql,
        tokens: &tokens,
    };
    if words.word(0).as_deref() != Some("SELECT") {
        return Err("only plain SELECT results can be edited".into());
    }
    let mut froms = 0;
    for (_, t) in words.top_level(0) {
        if t.kind != TokenKind::Word {
            continue;
        }
        let w = t.text(sql).to_ascii_uppercase();
        let reason = match w.as_str() {
            "JOIN" => "the query joins tables",
            "UNION" | "INTERSECT" | "EXCEPT" => "the query combines results",
            "GROUP" | "HAVING" => "the query groups rows",
            "DISTINCT" => "the query uses DISTINCT",
            "FROM" => {
                froms += 1;
                continue;
            }
            _ => continue,
        };
        return Err(reason.into());
    }
    // `FROM a, b` (a comma at the top level after FROM).
    let mut depth = 0i32;
    let mut in_from = false;
    for t in &tokens {
        match (t.kind, t.text(sql)) {
            (TokenKind::Punct, "(") => depth += 1,
            (TokenKind::Punct, ")") => depth -= 1,
            (TokenKind::Punct, ",") if depth == 0 && in_from => {
                return Err("the query reads several tables".into());
            }
            (TokenKind::Word, w) if depth == 0 => {
                if w.eq_ignore_ascii_case("FROM") {
                    in_from = true;
                } else if [
                    "WHERE", "ORDER", "LIMIT", "OFFSET", "FETCH", "FOR", "WINDOW",
                ]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
                {
                    in_from = false;
                }
            }
            _ => {}
        }
    }
    match froms {
        0 => Err("the query reads no table".into()),
        1 => source_parts(sql, dialect).ok_or_else(|| "the rows do not come from a table".into()),
        _ => Err("the query reads several tables".into()),
    }
}

fn source_parts(sql: &str, dialect: Dialect) -> Option<Vec<String>> {
    let tokens: Vec<Token> = Lexer::new(sql, dialect)
        .filter(|t| !t.is_trivia())
        .collect();
    let words = Words {
        sql,
        tokens: &tokens,
    };
    let (from_ix, _) = words.top_level(0).find(|(_, t)| t.is_word(sql, "FROM"))?;

    let mut parts = Vec::new();
    let mut ix = from_ix + 1;
    loop {
        let t = tokens.get(ix)?;
        let name = match t.kind {
            TokenKind::Word => t.text(sql).to_owned(),
            TokenKind::QuotedIdent => {
                let raw = t.text(sql);
                let inner = &raw[1..raw.len().saturating_sub(1).max(1)];
                let q = &raw[..1];
                inner.replace(&format!("{q}{q}"), q)
            }
            _ => return None,
        };
        parts.push(name);
        match tokens.get(ix + 1) {
            Some(dot) if dot.kind == TokenKind::Punct && dot.text(sql) == "." => ix += 2,
            // `FROM generate_series(...)` is a function, not a table.
            Some(paren) if paren.kind == TokenKind::Punct && paren.text(sql) == "(" => return None,
            _ => break,
        }
    }
    Some(parts)
}

struct Words<'a> {
    sql: &'a str,
    tokens: &'a [Token],
}

impl Words<'_> {
    fn word(&self, ix: usize) -> Option<String> {
        let t = self.tokens.get(ix)?;
        (t.kind == TokenKind::Word).then(|| t.text(self.sql).to_ascii_uppercase())
    }

    /// Paren depth of every token from `from` on, paired with the token.
    fn top_level(&self, from: usize) -> impl Iterator<Item = (usize, &Token)> {
        let mut depth = 0i32;
        self.tokens
            .iter()
            .enumerate()
            .skip(from)
            .filter(move |(_, t)| {
                if t.kind == TokenKind::Punct {
                    match t.text(self.sql) {
                        "(" => depth += 1,
                        ")" => depth -= 1,
                        _ => {}
                    }
                    return false;
                }
                depth == 0
            })
    }

    fn has_top_level(&self, from: usize, word: &str) -> bool {
        self.top_level(from + 1)
            .any(|(_, t)| t.is_word(self.sql, word))
    }

    /// The main statement keyword after `WITH a AS (...), b AS (...)`.
    fn main_after_with(&self) -> Option<(String, usize)> {
        const MAIN: [&str; 7] = [
            "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "TABLE",
        ];
        self.top_level(1).find_map(|(ix, t)| {
            let w = t.text(self.sql).to_ascii_uppercase();
            (t.kind == TokenKind::Word && MAIN.contains(&w.as_str())).then_some((w, ix))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(sql: &str) -> Analysis {
        analyze(sql, Dialect::Postgres)
    }

    #[test]
    fn mysql_ddl_commits_implicitly() {
        let m = |sql| analyze(sql, Dialect::MySql).implicit_commit;
        for sql in [
            "ALTER TABLE t ADD c int",
            "create index i on t(c)",
            "DROP TABLE t",
            "TRUNCATE t",
            "RENAME TABLE a TO b",
            "GRANT SELECT ON t TO u",
            "LOCK TABLES t WRITE",
            "OPTIMIZE TABLE t",
        ] {
            assert!(m(sql), "{sql}");
        }
        for sql in [
            "CREATE TEMPORARY TABLE x (a int)",
            "DROP TEMPORARY TABLE x",
            "DELETE FROM t WHERE id = 1",
            "SELECT 1",
            "SET autocommit = 0",
        ] {
            assert!(!m(sql), "{sql}");
        }
        // PostgreSQL DDL is transactional.
        assert!(!a("ALTER TABLE t ADD c int").implicit_commit);
    }

    #[test]
    fn queries_are_safe() {
        for sql in [
            "SELECT * FROM t",
            "  -- c\nselect 1",
            "EXPLAIN SELECT 1",
            "SHOW search_path",
            "VALUES (1)",
        ] {
            let r = a(sql);
            assert_eq!(r.kind, StatementKind::Query, "{sql}");
            assert!(!r.modifies && r.danger.is_none(), "{sql}");
        }
    }

    #[test]
    fn update_delete_without_where() {
        assert!(a("DELETE FROM t").danger.is_some());
        assert!(a("UPDATE t SET a = 1").danger.is_some());
        assert!(a("delete from t where id = 1").danger.is_none());
        // A WHERE inside a subquery does not count.
        assert!(
            a("UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = 1)")
                .danger
                .is_some()
        );
        // A WHERE in a string does not count either.
        assert!(a("DELETE FROM t -- WHERE id = 1").danger.is_some());
        assert!(a("UPDATE t SET note = 'where'").danger.is_some());
    }

    #[test]
    fn with_clause_main_statement() {
        let r = a("WITH old AS (SELECT id FROM t WHERE x) DELETE FROM t");
        assert_eq!(r.keyword, "DELETE");
        assert!(r.danger.is_some());
        let r = a("WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x");
        assert_eq!(r.keyword, "SELECT");
    }

    #[test]
    fn ddl_dangers() {
        assert_eq!(
            a("DROP TABLE users").danger.as_deref(),
            Some("DROP TABLE cannot be undone")
        );
        assert!(a("TRUNCATE logs").danger.is_some());
        assert!(a("ALTER TABLE t DROP COLUMN c").danger.is_some());
        let r = a("ALTER TABLE t ADD COLUMN c int");
        assert!(r.danger.is_none() && r.modifies && r.kind == StatementKind::Ddl);
        assert!(a("CREATE TABLE t (id int)").danger.is_none());
    }

    #[test]
    fn transaction_control() {
        use TxControl::*;
        let kind = |sql| a(sql).kind;
        assert_eq!(kind("BEGIN"), StatementKind::Transaction(Begin));
        assert_eq!(kind("START TRANSACTION"), StatementKind::Transaction(Begin));
        assert_eq!(kind("commit work"), StatementKind::Transaction(Commit));
        assert_eq!(kind("END"), StatementKind::Transaction(Commit));
        assert_eq!(kind("ROLLBACK"), StatementKind::Transaction(Rollback));
        assert_eq!(
            kind("ROLLBACK TO SAVEPOINT s"),
            StatementKind::Transaction(Savepoint)
        );
        assert_eq!(kind("SAVEPOINT s"), StatementKind::Transaction(Savepoint));
    }

    #[test]
    fn finds_source_table() {
        let t = |sql| source_table(sql, Dialect::Postgres);
        assert_eq!(
            t("SELECT * FROM users WHERE id = 1").as_deref(),
            Some("users")
        );
        assert_eq!(
            t("select a from \"Sales\".\"Order\"\"s\" o").as_deref(),
            Some("Sales.Order\"s")
        );
        assert_eq!(
            t("SELECT (SELECT 1 FROM inner_t) FROM outer_t").as_deref(),
            Some("outer_t")
        );
        assert_eq!(t("SELECT 1"), None);
        assert_eq!(t("SELECT * FROM (SELECT 1) x"), None);
        assert_eq!(t("SELECT g FROM generate_series(1, 3) g"), None);
        assert_eq!(t("SELECT * FROM pg_catalog.unnest(ARRAY[1])"), None);
        assert_eq!(
            source_table("SELECT * FROM `db`.`t`", Dialect::MySql).as_deref(),
            Some("db.t")
        );
    }

    #[test]
    fn editable_sources() {
        let e = |sql| editable_source(sql, Dialect::Postgres);
        assert_eq!(
            e("SELECT * FROM users WHERE id > 3 ORDER BY id LIMIT 10"),
            Ok(vec!["users".to_string()])
        );
        assert_eq!(
            e("select id, (select 1) from app.\"Users\" u"),
            Ok(vec!["app".to_string(), "Users".to_string()])
        );
        // Subqueries in WHERE are fine.
        assert!(e("SELECT * FROM t WHERE id IN (SELECT id FROM u JOIN v ON true)").is_ok());
        for sql in [
            "SELECT * FROM a JOIN b ON a.id = b.id",
            "SELECT * FROM a, b",
            "SELECT DISTINCT x FROM a",
            "SELECT x, count(*) FROM a GROUP BY x",
            "SELECT 1 FROM a UNION SELECT 2 FROM b",
            "SELECT * FROM (SELECT 1) s",
            "SELECT * FROM generate_series(1, 3)",
            "SELECT 1",
            "UPDATE t SET a = 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
        ] {
            assert!(e(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn other_statements() {
        assert!(!a("SET search_path = x").modifies);
        assert!(a("CALL do_things()").modifies);
        assert!(a("INSERT INTO t VALUES (1)").modifies);
        assert_eq!(a("").kind, StatementKind::Other);
        assert!(!a("").modifies);
        assert_eq!(a("SELECT * INTO new_t FROM t").kind, StatementKind::Ddl);
    }
}
