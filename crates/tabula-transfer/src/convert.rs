//! Per-column value conversion for imports: text from a file → the type the
//! target column wants, with an error message a user can act on.

use tabula_core::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Conversion {
    /// Send the value as it is (the database converts it).
    #[default]
    Keep,
    Text,
    Integer,
    Decimal,
    Float,
    Boolean,
    /// `YYYY-MM-DD` (also `YYYY/MM/DD`, a date-time's date part, or an Excel
    /// serial day number).
    Date,
    /// `YYYY-MM-DD HH:MM[:SS[.fff]]` (a `T` separator and a zone suffix are
    /// accepted; a date alone is midnight; Excel serial numbers too).
    Timestamp,
}

impl Conversion {
    pub const ALL: [Conversion; 8] = [
        Conversion::Keep,
        Conversion::Text,
        Conversion::Integer,
        Conversion::Decimal,
        Conversion::Float,
        Conversion::Boolean,
        Conversion::Date,
        Conversion::Timestamp,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Conversion::Keep => "as is",
            Conversion::Text => "text",
            Conversion::Integer => "integer",
            Conversion::Decimal => "decimal",
            Conversion::Float => "float",
            Conversion::Boolean => "boolean",
            Conversion::Date => "date",
            Conversion::Timestamp => "timestamp",
        }
    }

    /// Stable name (presets).
    pub fn key(self) -> &'static str {
        match self {
            Conversion::Keep => "keep",
            other => other.label(),
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == key)
    }

    /// The conversion a column of SQL type `type_name` wants.
    pub fn for_type(type_name: &str) -> Self {
        let t = type_name.trim().to_ascii_lowercase();
        let base = t.split('(').next().unwrap_or("").trim();
        let base = base.trim_end_matches(" unsigned").trim();
        if t.starts_with("tinyint(1)") || matches!(base, "bool" | "boolean" | "bit") {
            Conversion::Boolean
        } else if matches!(
            base,
            "int"
                | "integer"
                | "smallint"
                | "bigint"
                | "tinyint"
                | "mediumint"
                | "int2"
                | "int4"
                | "int8"
                | "serial"
                | "bigserial"
                | "smallserial"
                | "year"
        ) {
            Conversion::Integer
        } else if matches!(base, "numeric" | "decimal" | "money") {
            Conversion::Decimal
        } else if matches!(
            base,
            "real" | "float" | "double" | "double precision" | "float4" | "float8"
        ) {
            Conversion::Float
        } else if base == "date" {
            Conversion::Date
        } else if base.starts_with("timestamp") || base.starts_with("datetime") {
            Conversion::Timestamp
        } else if base.contains("char") || base.contains("text") || base == "clob" {
            Conversion::Text
        } else {
            Conversion::Keep
        }
    }

    /// Convert `value`; the error says what was wrong with it. An empty (or
    /// blank) text becomes NULL for every typed conversion.
    pub fn apply(self, value: Value) -> Result<Value, String> {
        if matches!(self, Conversion::Keep) || value.is_null() {
            return Ok(value);
        }
        if self == Conversion::Text {
            return Ok(match value {
                Value::Text(_) => value,
                other => Value::Text(other.display().into_owned()),
            });
        }
        if let Value::Text(s) = &value
            && s.trim().is_empty()
        {
            return Ok(Value::Null);
        }
        match self {
            Conversion::Integer => to_int(value),
            Conversion::Decimal => to_decimal(value),
            Conversion::Float => to_float(value),
            Conversion::Boolean => to_bool(value),
            Conversion::Date => to_date(value),
            Conversion::Timestamp => to_timestamp(value),
            Conversion::Keep | Conversion::Text => unreachable!(),
        }
    }
}

fn shown(v: &Value) -> String {
    let s = v.display();
    let mut out: String = s.chars().take(40).collect();
    if s.chars().count() > 40 {
        out.push('…');
    }
    format!("“{out}”")
}

fn to_int(value: Value) -> Result<Value, String> {
    match &value {
        Value::Int(_) => Ok(value),
        Value::Bool(b) => Ok(Value::Int(i64::from(*b))),
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.2e18 => Ok(Value::Int(*f as i64)),
        Value::Text(s) | Value::Decimal(s) => {
            let t = s.trim();
            let t = t.strip_prefix('+').unwrap_or(t);
            if let Ok(n) = t.parse::<i64>() {
                return Ok(Value::Int(n));
            }
            let digits = t.strip_prefix('-').unwrap_or(t);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{} is out of the integer range", shown(&value)));
            }
            // "42.0" / "1e3" with no fractional part.
            match t.parse::<f64>() {
                Ok(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.2e18 => {
                    Ok(Value::Int(f as i64))
                }
                Ok(f) if f.is_finite() => Err(format!("{} is not a whole number", shown(&value))),
                _ => Err(format!("{} is not an integer", shown(&value))),
            }
        }
        _ => Err(format!("{} is not an integer", shown(&value))),
    }
}

fn is_decimal_text(t: &str) -> bool {
    let t = t.strip_prefix(['-', '+']).unwrap_or(t);
    let (mantissa, exp) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let mut parts = mantissa.splitn(2, '.');
    let int = parts.next().unwrap_or("");
    let frac = parts.next().unwrap_or("");
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (!int.is_empty() || !frac.is_empty())
        && digits(int)
        && digits(frac)
        && exp.is_none_or(|e| {
            let e = e.strip_prefix(['-', '+']).unwrap_or(e);
            !e.is_empty() && digits(e)
        })
}

fn to_decimal(value: Value) -> Result<Value, String> {
    match &value {
        Value::Decimal(_) => Ok(value),
        Value::Int(i) => Ok(Value::Decimal(i.to_string())),
        Value::Float(f) if f.is_finite() => Ok(Value::Decimal(format!("{f}"))),
        Value::Text(s) if is_decimal_text(s.trim()) => {
            Ok(Value::Decimal(s.trim().trim_start_matches('+').to_owned()))
        }
        _ => Err(format!("{} is not a decimal number", shown(&value))),
    }
}

fn to_float(value: Value) -> Result<Value, String> {
    match &value {
        Value::Float(_) => Ok(value),
        Value::Int(i) => Ok(Value::Float(*i as f64)),
        Value::Text(s) | Value::Decimal(s) => match s.trim().parse::<f64>() {
            Ok(f) => Ok(Value::Float(f)),
            Err(_) => Err(format!("{} is not a number", shown(&value))),
        },
        _ => Err(format!("{} is not a number", shown(&value))),
    }
}

fn to_bool(value: Value) -> Result<Value, String> {
    match &value {
        Value::Bool(_) => Ok(value),
        Value::Int(0) => Ok(Value::Bool(false)),
        Value::Int(1) => Ok(Value::Bool(true)),
        Value::Float(f) if *f == 0.0 || *f == 1.0 => Ok(Value::Bool(*f == 1.0)),
        Value::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" | "on" => Ok(Value::Bool(true)),
            "false" | "f" | "no" | "n" | "0" | "off" => Ok(Value::Bool(false)),
            _ => Err(format!(
                "{} is not a boolean (true/false, yes/no, 1/0)",
                shown(&value)
            )),
        },
        _ => Err(format!("{} is not a boolean", shown(&value))),
    }
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// `YYYY-MM-DD` or `YYYY/MM/DD` at the start of `s`; the rest of `s`.
fn parse_date(s: &str) -> Option<((i32, u32, u32), &str)> {
    let b = s.as_bytes();
    if b.len() < 8 {
        return None;
    }
    let sep = *b.get(4)?;
    if sep != b'-' && sep != b'/' {
        return None;
    }
    let y: i32 = s.get(..4)?.parse().ok()?;
    let rest = &s[5..];
    let m_end = rest.find(sep as char)?;
    let m: u32 = rest[..m_end].parse().ok()?;
    let rest = &rest[m_end + 1..];
    let d_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let d: u32 = rest[..d_end].parse().ok()?;
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) || d_end > 2 || m_end > 2 {
        return None;
    }
    Some(((y, m, d), &rest[d_end..]))
}

/// Excel serial day number (1900 date system) → date and seconds of day.
fn excel_serial(f: f64) -> Option<((i32, u32, u32), u32)> {
    if !(1.0..2_958_466.0).contains(&f) {
        return None;
    }
    let days = f.floor() as i64;
    let secs = ((f - f.floor()) * 86_400.0).round() as u32;
    // Day 0 = 1899-12-30 (accounts for Excel's fictitious 1900-02-29).
    Some((civil_from_days(days - 25_569), secs.min(86_399)))
}

/// Days since 1970-01-01 → (year, month, day) (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

fn date_text((y, m, d): (i32, u32, u32)) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Decimal(s) => s.parse().ok(),
        _ => None,
    }
}

fn to_date(value: Value) -> Result<Value, String> {
    if let Some(f) = number(&value) {
        return excel_serial(f)
            .map(|(d, _)| Value::Text(date_text(d)))
            .ok_or_else(|| format!("{} is not a date", shown(&value)));
    }
    let s = value.display();
    let t = s.trim();
    match parse_date(t) {
        Some((d, rest)) if rest.is_empty() || rest.starts_with([' ', 'T']) => {
            Ok(Value::Text(date_text(d)))
        }
        _ => Err(format!("{} is not a date (YYYY-MM-DD)", shown(&value))),
    }
}

fn valid_time(t: &str) -> bool {
    let b = t.as_bytes();
    let two = |i: usize, max: u32| {
        t.get(i..i + 2)
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|n| n <= max)
            && b[i].is_ascii_digit()
            && b[i + 1].is_ascii_digit()
    };
    if b.len() < 5 || !two(0, 23) || b[2] != b':' || !two(3, 59) {
        return false;
    }
    let mut rest = &t[5..];
    if let Some(r) = rest.strip_prefix(':') {
        if r.len() < 2 || !two(6, 60) {
            return false;
        }
        rest = &r[2..];
        if let Some(frac) = rest.strip_prefix('.') {
            let n = frac.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return false;
            }
            rest = &frac[n..];
        }
    }
    let rest = rest.trim_start();
    rest.is_empty()
        || rest == "Z"
        || ((rest.starts_with('+') || rest.starts_with('-'))
            && rest[1..].bytes().all(|b| b.is_ascii_digit() || b == b':')
            && rest.len() >= 3)
}

fn to_timestamp(value: Value) -> Result<Value, String> {
    if let Some(f) = number(&value) {
        return excel_serial(f)
            .map(|(d, secs)| {
                Value::Text(format!(
                    "{} {:02}:{:02}:{:02}",
                    date_text(d),
                    secs / 3600,
                    secs / 60 % 60,
                    secs % 60
                ))
            })
            .ok_or_else(|| format!("{} is not a timestamp", shown(&value)));
    }
    let s = value.display();
    let t = s.trim();
    let bad = || format!("{} is not a timestamp (YYYY-MM-DD HH:MM:SS)", shown(&value));
    let (d, rest) = parse_date(t).ok_or_else(bad)?;
    if rest.is_empty() {
        return Ok(Value::Text(format!("{} 00:00:00", date_text(d))));
    }
    let time = rest.strip_prefix(['T', ' ']).ok_or_else(bad)?.trim_start();
    if !valid_time(time) {
        return Err(bad());
    }
    Ok(Value::Text(format!("{} {time}", date_text(d))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn integers() {
        let c = Conversion::Integer;
        assert_eq!(c.apply(t(" 42 ")), Ok(Value::Int(42)));
        assert_eq!(c.apply(t("+7")), Ok(Value::Int(7)));
        assert_eq!(c.apply(t("42.0")), Ok(Value::Int(42)));
        assert_eq!(c.apply(Value::Float(3.0)), Ok(Value::Int(3)));
        assert_eq!(c.apply(t("")), Ok(Value::Null));
        assert!(c.apply(t("4.5")).unwrap_err().contains("whole number"));
        assert!(c.apply(t("abc")).unwrap_err().contains("not an integer"));
        assert!(
            c.apply(t("99999999999999999999"))
                .unwrap_err()
                .contains("range")
        );
    }

    #[test]
    fn decimals_floats_booleans() {
        assert_eq!(
            Conversion::Decimal.apply(t("-12.50")),
            Ok(Value::Decimal("-12.50".into()))
        );
        assert_eq!(
            Conversion::Decimal.apply(t("1e3")),
            Ok(Value::Decimal("1e3".into()))
        );
        assert!(Conversion::Decimal.apply(t("12,5")).is_err());
        assert!(Conversion::Decimal.apply(t(".")).is_err());
        assert_eq!(Conversion::Float.apply(t("2.5")), Ok(Value::Float(2.5)));
        assert_eq!(Conversion::Boolean.apply(t("Yes")), Ok(Value::Bool(true)));
        assert_eq!(Conversion::Boolean.apply(t("0")), Ok(Value::Bool(false)));
        assert!(
            Conversion::Boolean
                .apply(t("maybe"))
                .unwrap_err()
                .contains("not a boolean")
        );
        assert_eq!(Conversion::Text.apply(Value::Int(5)), Ok(t("5")));
        assert_eq!(Conversion::Keep.apply(t("x")), Ok(t("x")));
    }

    #[test]
    fn dates_and_timestamps() {
        let d = Conversion::Date;
        assert_eq!(d.apply(t("2024-02-29")), Ok(t("2024-02-29")));
        assert_eq!(d.apply(t("2024/3/5")), Ok(t("2024-03-05")));
        assert_eq!(d.apply(t("2024-03-05 10:00:00")), Ok(t("2024-03-05")));
        assert!(d.apply(t("2023-02-29")).is_err());
        assert!(d.apply(t("05/03/2024")).is_err());
        // Excel serial numbers: 45292 = 2024-01-01.
        assert_eq!(d.apply(Value::Float(45292.0)), Ok(t("2024-01-01")));
        let ts = Conversion::Timestamp;
        assert_eq!(
            ts.apply(t("2024-01-02T03:04:05.5Z")),
            Ok(t("2024-01-02 03:04:05.5Z"))
        );
        assert_eq!(ts.apply(t("2024-01-02")), Ok(t("2024-01-02 00:00:00")));
        assert_eq!(ts.apply(t("2024-01-02 03:04")), Ok(t("2024-01-02 03:04")));
        assert_eq!(
            ts.apply(Value::Float(45292.75)),
            Ok(t("2024-01-01 18:00:00"))
        );
        assert!(ts.apply(t("2024-01-02 25:00")).is_err());
        assert!(ts.apply(t("yesterday")).is_err());
    }

    #[test]
    fn defaults_per_column_type() {
        assert_eq!(Conversion::for_type("integer"), Conversion::Integer);
        assert_eq!(Conversion::for_type("INT UNSIGNED"), Conversion::Integer);
        assert_eq!(Conversion::for_type("tinyint(1)"), Conversion::Boolean);
        assert_eq!(Conversion::for_type("numeric(10,2)"), Conversion::Decimal);
        assert_eq!(Conversion::for_type("double precision"), Conversion::Float);
        assert_eq!(
            Conversion::for_type("timestamp without time zone"),
            Conversion::Timestamp
        );
        assert_eq!(Conversion::for_type("varchar(20)"), Conversion::Text);
        assert_eq!(Conversion::for_type("jsonb"), Conversion::Keep);
        for c in Conversion::ALL {
            assert_eq!(Conversion::from_key(c.key()), Some(c));
        }
    }
}
