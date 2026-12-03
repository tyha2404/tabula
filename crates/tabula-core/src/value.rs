use std::borrow::Cow;
use std::fmt;

/// A single cell value, normalized across database backends.
///
/// Types without a dedicated variant (dates, UUIDs, enums...) are carried as
/// their canonical text representation so the UI can always display them.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Arbitrary-precision number, kept as its exact decimal string.
    Decimal(String),
    Text(String),
    Json(String),
    Bytes(Vec<u8>),
    /// A value whose type the driver cannot decode yet; holds the type name.
    Unsupported(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Whether the value should be right-aligned in a grid.
    pub fn is_numeric(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Float(_) | Value::Decimal(_))
    }

    /// Text used to render the value in a single grid cell.
    pub fn display(&self) -> Cow<'_, str> {
        match self {
            Value::Null => Cow::Borrowed("NULL"),
            Value::Bool(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
            Value::Int(i) => Cow::Owned(i.to_string()),
            Value::Float(f) => Cow::Owned(f.to_string()),
            Value::Decimal(s) | Value::Text(s) | Value::Json(s) => Cow::Borrowed(s),
            Value::Bytes(b) => Cow::Owned(format_bytes(b)),
            Value::Unsupported(ty) => Cow::Owned(format!("<{ty}>")),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// Hex preview of binary data, truncated for display.
fn format_bytes(bytes: &[u8]) -> String {
    const MAX: usize = 32;
    let mut out = String::with_capacity(2 + MAX * 2 + 16);
    out.push_str("0x");
    for b in bytes.iter().take(MAX) {
        out.push_str(&format!("{b:02x}"));
    }
    if bytes.len() > MAX {
        out.push_str(&format!("… ({} bytes)", bytes.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_values() {
        assert_eq!(Value::Null.display(), "NULL");
        assert_eq!(Value::Int(-42).display(), "-42");
        assert_eq!(Value::Bytes(vec![0xde, 0xad]).display(), "0xdead");
        assert_eq!(Value::Unsupported("int4[]".into()).display(), "<int4[]>");
    }

    #[test]
    fn long_bytes_are_truncated() {
        let shown = Value::Bytes(vec![0; 40]).display().into_owned();
        assert!(shown.ends_with("… (40 bytes)"), "{shown}");
    }
}
