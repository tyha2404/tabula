//! SQL text utilities that do not need a database: a dialect-aware lexer,
//! a script splitter, and a lightweight statement classifier.
//!
//! These are deliberately forgiving: they never fail, and they work on
//! half-typed SQL so the editor can use them on every keystroke.

mod ai;
mod analyze;
mod complete;
mod format;
mod inspect;
mod lexer;
mod parser;
mod query_builder;
mod refactor;
mod rewrite;
mod selection;
mod split;
mod write_target;

pub use ai::{
    AiForeignKey, AiSqlValidation, SchemaContext, build_focused_schema_context,
    build_schema_context, validate_generated_sql,
};
pub use analyze::{Analysis, StatementKind, TxControl, analyze, editable_source, source_table};
pub use complete::{
    Catalog, ColumnMeta, Completion, Item, ItemKind, Lookup, SchemaMeta, TableMeta, complete,
    complete_in, quote_if_needed,
};
pub use format::{CommaStyle, FormatOptions, KeywordCase, format_sql};
pub use inspect::{Diagnostic, QuickFix, Severity, inspect};
pub use lexer::{Lexer, Token, TokenKind};
pub use parser::{
    Clause, ClauseKind, ColumnRef, CteDef, ParamKind, ParamRef, ParsedStatement, SyntaxError,
    TableRef, extract_params, parse_statement, rewrite_params_for_dialect,
};
pub use query_builder::{
    AggregateFn, ConditionNode, JoinKind, LogicalOp, QbColumn, QbJoin, QbRawJoin, QbTable,
    QueryModel, SortDir,
};
pub use refactor::{
    NavigationTarget, expand_star, qualify_columns, rename_alias_or_cte, resolve_target_at,
};
pub use rewrite::{
    ColumnFilterSpec, FilterOp, SortDirection, SortSpec, build_count_query, build_table_query,
    rewrite_query, rewrite_query_keyset, split_json_filter, table_view_query,
};
pub use selection::partial_selection_warnings;
pub use split::{Statement, split, statement_at};
pub use write_target::{WriteKind, WriteTarget, write_target};

/// SQL flavor, which changes quoting, comments and statement delimiters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Dialect {
    #[default]
    Generic,
    Postgres,
    MySql,
    Sqlite,
}

/// 1-based line and column (in characters) of a byte offset in `text`.
pub fn line_col(text: &str, byte_offset: usize) -> (usize, usize) {
    let offset = floor_char_boundary(text, byte_offset.min(text.len()));
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].chars().count() + 1;
    (line, col)
}

/// Byte offset of the 1-based character position `char_pos` in `text`
/// (PostgreSQL reports error positions in characters).
pub fn char_pos_to_byte(text: &str, char_pos: usize) -> usize {
    text.char_indices()
        .nth(char_pos.saturating_sub(1))
        .map(|(i, _)| i)
        .unwrap_or(text.len())
}

fn floor_char_boundary(text: &str, mut i: usize) -> usize {
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_and_column() {
        let text = "SELECT 1;\nSELECT\n  nope";
        assert_eq!(line_col(text, 0), (1, 1));
        assert_eq!(line_col(text, 10), (2, 1));
        assert_eq!(line_col(text, text.find("nope").unwrap()), (3, 3));
        assert_eq!(line_col("é x", 3), (1, 3)); // 2 characters before it, not 3 bytes
    }

    #[test]
    fn char_positions() {
        assert_eq!(char_pos_to_byte("SELECT nope", 8), 7);
        assert_eq!(char_pos_to_byte("é nope", 3), 3);
        assert_eq!(char_pos_to_byte("ab", 99), 2);
    }
}
