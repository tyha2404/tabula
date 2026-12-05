//! Structured cell values (JSON documents and PostgreSQL arrays) broken into
//! rows for a tree view, and the array literal syntax read and written back.

use serde_json::Value as Json;

/// One line of a JSON tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    /// JSON-pointer-like path (`/a/0/b`), unique per row; `""` is the root.
    pub path: String,
    pub depth: usize,
    /// Object key or `[index]`; empty for the root.
    pub key: String,
    /// Scalar text, or `{3 keys}` / `[2 items]` for containers.
    pub value: String,
    pub kind: TreeKind,
    /// Containers with at least one child can be folded.
    pub children: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

/// Rows of `json`, skipping the children of folded paths.
pub fn tree_rows(json: &Json, folded: &dyn Fn(&str) -> bool) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    walk(json, String::new(), 0, String::new(), folded, &mut rows);
    rows
}

fn walk(
    json: &Json,
    path: String,
    depth: usize,
    key: String,
    folded: &dyn Fn(&str) -> bool,
    rows: &mut Vec<TreeRow>,
) {
    let (kind, value, children) = match json {
        Json::Object(map) => (
            TreeKind::Object,
            plural(map.len(), "key", '{', '}'),
            map.len(),
        ),
        Json::Array(items) => (
            TreeKind::Array,
            plural(items.len(), "item", '[', ']'),
            items.len(),
        ),
        Json::String(s) => (TreeKind::String, format!("\"{s}\""), 0),
        Json::Number(n) => (TreeKind::Number, n.to_string(), 0),
        Json::Bool(b) => (TreeKind::Bool, b.to_string(), 0),
        Json::Null => (TreeKind::Null, "null".into(), 0),
    };
    let open = children > 0 && !folded(&path);
    rows.push(TreeRow {
        path: path.clone(),
        depth,
        key,
        value,
        kind,
        children,
    });
    if !open {
        return;
    }
    match json {
        Json::Object(map) => {
            for (k, v) in map {
                let child = format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
                walk(v, child, depth + 1, k.clone(), folded, rows);
            }
        }
        Json::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                walk(
                    v,
                    format!("{path}/{i}"),
                    depth + 1,
                    format!("[{i}]"),
                    folded,
                    rows,
                );
            }
        }
        _ => {}
    }
}

fn plural(n: usize, what: &str, open: char, close: char) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{open}{n} {what}{s}{close}")
}

/// The elements of a PostgreSQL array literal (`{1,"a b",NULL}`), nested
/// arrays as JSON arrays; `None` if `text` is not an array literal.
pub fn parse_pg_array(text: &str) -> Option<Json> {
    let mut chars = text.trim().chars().peekable();
    let value = parse_level(&mut chars)?;
    chars.next().is_none().then_some(value)
}

fn parse_level(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Json> {
    if chars.next()? != '{' {
        return None;
    }
    let mut items = Vec::new();
    if chars.peek() == Some(&'}') {
        chars.next();
        return Some(Json::Array(items));
    }
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let item = match chars.peek()? {
            '{' => parse_level(chars)?,
            '"' => {
                chars.next();
                let mut s = String::new();
                loop {
                    match chars.next()? {
                        '\\' => s.push(chars.next()?),
                        '"' => break,
                        c => s.push(c),
                    }
                }
                Json::String(s)
            }
            _ => {
                let mut s = String::new();
                while let Some(&c) = chars.peek() {
                    if c == ',' || c == '}' {
                        break;
                    }
                    s.push(c);
                    chars.next();
                }
                let s = s.trim();
                if s.eq_ignore_ascii_case("null") {
                    Json::Null
                } else {
                    Json::String(s.to_owned())
                }
            }
        };
        items.push(item);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next()? {
            ',' => continue,
            '}' => return Some(Json::Array(items)),
            _ => return None,
        }
    }
}

/// A PostgreSQL array literal from a JSON array (strings, numbers, bools,
/// nulls and nested arrays).
pub fn pg_array_literal(json: &Json) -> Option<String> {
    let Json::Array(items) = json else {
        return None;
    };
    let parts = items
        .iter()
        .map(|item| match item {
            Json::Array(_) => pg_array_literal(item),
            Json::Null => Some("NULL".into()),
            Json::String(s) => Some(quote_item(s)),
            Json::Number(n) => Some(n.to_string()),
            Json::Bool(b) => Some(b.to_string()),
            Json::Object(_) => Some(quote_item(&item.to_string())),
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("{{{}}}", parts.join(",")))
}

fn quote_item(s: &str) -> String {
    let plain = !s.is_empty()
        && !s.eq_ignore_ascii_case("null")
        && !s
            .chars()
            .any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace());
    if plain {
        s.to_owned()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Compact one-line form of a JSON document for a grid cell.
pub fn compact_json(text: &str) -> Option<String> {
    serde_json::from_str::<Json>(text)
        .ok()
        .map(|j| j.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tree_rows_list_every_node_and_respect_folding() {
        let doc = json!({"a": 1, "b": [true, null], "c": {"d": "x"}});
        let rows = tree_rows(&doc, &|_| false);
        let keys: Vec<_> = rows.iter().map(|r| (r.depth, r.key.as_str())).collect();
        assert_eq!(
            keys,
            [
                (0, ""),
                (1, "a"),
                (1, "b"),
                (2, "[0]"),
                (2, "[1]"),
                (1, "c"),
                (2, "d")
            ]
        );
        assert_eq!(rows[0].value, "{3 keys}");
        assert_eq!(rows[2].value, "[2 items]");
        assert_eq!(rows[6].path, "/c/d");
        assert_eq!(rows[6].value, "\"x\"");
        let folded = tree_rows(&doc, &|p| p == "/b");
        assert_eq!(folded.len(), 5);
    }

    #[test]
    fn pg_arrays_round_trip() {
        let parsed = parse_pg_array(r#"{1,"a b",NULL,"x\"y"}"#).unwrap();
        assert_eq!(parsed, json!(["1", "a b", null, "x\"y"]));
        assert_eq!(
            pg_array_literal(&parsed).unwrap(),
            r#"{1,"a b",NULL,"x\"y"}"#
        );
        assert_eq!(
            parse_pg_array("{{1,2},{3,4}}").unwrap(),
            json!([["1", "2"], ["3", "4"]])
        );
        assert_eq!(parse_pg_array("{}").unwrap(), json!([]));
        assert_eq!(parse_pg_array("plain"), None);
        assert_eq!(parse_pg_array("{1,2"), None);
        assert_eq!(
            pg_array_literal(&json!([1, "", true])).unwrap(),
            r#"{1,"",true}"#
        );
    }

    #[test]
    fn compact_json_drops_whitespace() {
        assert_eq!(
            compact_json("{ \"a\" : [1, 2] }").unwrap(),
            r#"{"a":[1,2]}"#
        );
        assert_eq!(compact_json("{oops"), None);
    }
}
