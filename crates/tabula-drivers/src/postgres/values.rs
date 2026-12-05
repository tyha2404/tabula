//! Decoding PostgreSQL binary-format values into [`Value`], and encoding
//! [`Value`] bind parameters.

use std::error::Error as StdError;
use std::fmt::Write as _;

use bytes::BytesMut;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use postgres_protocol::types as wire;
use tabula_core::Value;
use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type};

type BoxError = Box<dyn StdError + Sync + Send>;

/// Accepts any column type, so a single unknown type never fails a whole row.
pub(crate) struct PgValue(pub Value);

impl<'a> FromSql<'a> for PgValue {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        decode(ty, raw).map(PgValue)
    }

    fn from_sql_null(_: &Type) -> Result<Self, BoxError> {
        Ok(PgValue(Value::Null))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// A bind parameter. Values are sent in the *text* format and converted by
/// the server with the input function of the parameter type it inferred
/// (exactly like a quoted literal), so every type — dates, intervals, arrays,
/// `inet`, enums... — can be bound without a binary encoder for each.
/// Values are never spliced into the SQL text.
#[derive(Debug)]
pub(crate) struct PgParam<'a>(pub &'a Value);

/// How a parameter type wants booleans, numbers and bytes spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamClass {
    Integer,
    Number,
    Bytea,
    Other,
}

fn param_class(ty: &Type) -> ParamClass {
    match ty.oid() {
        oid::INT2 | oid::INT4 | oid::INT8 | oid::OID => ParamClass::Integer,
        oid::FLOAT4 | oid::FLOAT8 | oid::NUMERIC => ParamClass::Number,
        oid::BYTEA => ParamClass::Bytea,
        _ => match ty.kind() {
            Kind::Domain(base) => param_class(base),
            _ => ParamClass::Other,
        },
    }
}

/// bytea hex input format: `\x` followed by two hex digits per byte.
fn hex_bytea(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("\\x");
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Text form of `value` for a parameter of type `ty` (`None` for NULL).
pub(crate) fn param_text(value: &Value, ty: &Type) -> Result<Option<String>, BoxError> {
    let class = param_class(ty);
    Ok(Some(match value {
        Value::Null => return Ok(None),
        Value::Bool(b) => match class {
            ParamClass::Integer | ParamClass::Number => if *b { "1" } else { "0" }.to_owned(),
            _ => if *b { "true" } else { "false" }.to_owned(),
        },
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_nan() => "NaN".to_owned(),
        Value::Float(f) if f.is_infinite() => {
            if *f > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
        }
        Value::Float(f) if class == ParamClass::Integer && f.fract() == 0.0 => format!("{f:.0}"),
        Value::Float(f) => format!("{f:?}"),
        Value::Decimal(s) => s.clone(),
        Value::Text(s) | Value::Json(s) => match class {
            // bytea's text input would interpret backslashes: send the bytes.
            ParamClass::Bytea => hex_bytea(s.as_bytes()),
            _ => s.clone(),
        },
        Value::Bytes(b) => match class {
            ParamClass::Bytea => hex_bytea(b),
            _ => String::from_utf8(b.clone()).map_err(|_| {
                format!(
                    "cannot bind binary data to a parameter of type {}",
                    ty.name()
                )
            })?,
        },
        Value::Unsupported(name) => {
            return Err(format!("cannot bind a value of unsupported type {name}").into());
        }
    }))
}

impl ToSql for PgParam<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        match param_text(self.0, ty)? {
            None => Ok(IsNull::Yes),
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxError> {
        self.to_sql(ty, out)
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }
}

// Built-in type OIDs (stable across PostgreSQL versions, see pg_type.dat).
mod oid {
    pub const BOOL: u32 = 16;
    pub const BYTEA: u32 = 17;
    pub const CHAR: u32 = 18;
    pub const NAME: u32 = 19;
    pub const INT8: u32 = 20;
    pub const INT2: u32 = 21;
    pub const INT4: u32 = 23;
    pub const TEXT: u32 = 25;
    pub const OID: u32 = 26;
    pub const JSON: u32 = 114;
    pub const XML: u32 = 142;
    pub const FLOAT4: u32 = 700;
    pub const FLOAT8: u32 = 701;
    pub const UNKNOWN: u32 = 705;
    pub const BPCHAR: u32 = 1042;
    pub const VARCHAR: u32 = 1043;
    pub const DATE: u32 = 1082;
    pub const TIME: u32 = 1083;
    pub const TIMESTAMP: u32 = 1114;
    pub const TIMESTAMPTZ: u32 = 1184;
    pub const INTERVAL: u32 = 1186;
    pub const NUMERIC: u32 = 1700;
    pub const UUID: u32 = 2950;
    pub const JSONB: u32 = 3802;
}

fn decode(ty: &Type, raw: &[u8]) -> Result<Value, BoxError> {
    let text =
        |raw: &[u8]| -> Result<String, BoxError> { Ok(wire::text_from_sql(raw)?.to_owned()) };

    Ok(match ty.oid() {
        oid::BOOL => Value::Bool(wire::bool_from_sql(raw)?),
        oid::INT2 => Value::Int(wire::int2_from_sql(raw)?.into()),
        oid::INT4 => Value::Int(wire::int4_from_sql(raw)?.into()),
        oid::INT8 => Value::Int(wire::int8_from_sql(raw)?),
        oid::OID => Value::Int(wire::oid_from_sql(raw)?.into()),
        oid::FLOAT4 => Value::Float(wire::float4_from_sql(raw)?.into()),
        oid::FLOAT8 => Value::Float(wire::float8_from_sql(raw)?),
        oid::NUMERIC => Value::Decimal(numeric_to_string(raw)?),
        oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::UNKNOWN | oid::XML => {
            Value::Text(text(raw)?)
        }
        oid::CHAR => Value::Text(char::from(wire::char_from_sql(raw)? as u8).to_string()),
        oid::JSON => Value::Json(text(raw)?),
        oid::JSONB => match raw.split_first() {
            Some((1, rest)) => Value::Json(text(rest)?),
            _ => return Err("unsupported jsonb version".into()),
        },
        oid::UUID => Value::Text(uuid::Uuid::from_bytes(wire::uuid_from_sql(raw)?).to_string()),
        oid::BYTEA => Value::Bytes(wire::bytea_from_sql(raw).to_vec()),
        oid::DATE => Value::Text(match wire::date_from_sql(raw)? {
            i32::MAX => "infinity".into(),
            i32::MIN => "-infinity".into(),
            _ => NaiveDate::from_sql(ty, raw)?.to_string(),
        }),
        oid::TIME => Value::Text(NaiveTime::from_sql(ty, raw)?.to_string()),
        oid::TIMESTAMP => Value::Text(match wire::timestamp_from_sql(raw)? {
            i64::MAX => "infinity".into(),
            i64::MIN => "-infinity".into(),
            _ => NaiveDateTime::from_sql(ty, raw)?.to_string(),
        }),
        oid::TIMESTAMPTZ => Value::Text(match wire::timestamp_from_sql(raw)? {
            i64::MAX => "infinity".into(),
            i64::MIN => "-infinity".into(),
            _ => DateTime::<Utc>::from_sql(ty, raw)?
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S%.f%:z")
                .to_string(),
        }),
        oid::INTERVAL => Value::Text(interval_to_string(raw)?),
        _ => match ty.kind() {
            Kind::Enum(_) => Value::Text(text(raw)?),
            Kind::Domain(base) => return decode(base, raw),
            Kind::Array(element) => Value::Text(array_to_literal(element, raw)?),
            _ => Value::Unsupported(ty.name().to_owned()),
        },
    })
}

/// Decode a binary array into PostgreSQL's array literal (`{1,2}`,
/// `{{a,"b c"},{NULL,d}}`), which the server reads back as the column type.
fn array_to_literal(element: &Type, raw: &[u8]) -> Result<String, BoxError> {
    use fallible_iterator::FallibleIterator as _;
    let array = wire::array_from_sql(raw)?;
    let dims: Vec<usize> = array
        .dimensions()
        .map(|d| Ok(d.len.max(0) as usize))
        .collect()?;
    let mut items = Vec::new();
    let mut values = array.values();
    while let Some(v) = values.next()? {
        items.push(match v {
            None => "NULL".to_owned(),
            Some(bytes) => array_item(&decode(element, bytes)?),
        });
    }
    if dims.is_empty() {
        return Ok("{}".into());
    }
    Ok(nest(&items, &dims))
}

fn nest(items: &[String], dims: &[usize]) -> String {
    let (first, rest) = dims.split_first().expect("dimensions");
    let chunk = rest.iter().product::<usize>().max(1);
    let parts: Vec<String> = (0..*first)
        .map(|i| {
            let slice = &items[(i * chunk).min(items.len())..((i + 1) * chunk).min(items.len())];
            if rest.is_empty() {
                slice.join(",")
            } else {
                nest(slice, rest)
            }
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// One element of an array literal, quoted when it needs to be.
fn array_item(value: &Value) -> String {
    let text = match value {
        Value::Null => return "NULL".into(),
        Value::Bytes(b) => hex_bytea(b),
        Value::Text(s) | Value::Json(s) | Value::Decimal(s) => s.clone(),
        v => v.display().into_owned(),
    };
    let plain = !text.is_empty()
        && !text.eq_ignore_ascii_case("null")
        && !text
            .chars()
            .any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace());
    if plain {
        text
    } else {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Decode the binary `numeric` format into an exact decimal string.
///
/// Layout: ndigits, weight, sign, dscale (all 16-bit), then `ndigits`
/// base-10000 digits. `weight` is the power of 10000 of the first digit.
fn numeric_to_string(raw: &[u8]) -> Result<String, BoxError> {
    let read = |at: usize| -> Result<i16, BoxError> {
        raw.get(at..at + 2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]))
            .ok_or_else(|| "truncated numeric".into())
    };
    let ndigits = read(0)? as usize;
    let weight = i32::from(read(2)?);
    let sign = read(4)? as u16;
    let dscale = read(6)? as u16 as usize;

    match sign {
        0x0000 | 0x4000 => {}
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()),
        0xF000 => return Ok("-Infinity".into()),
        _ => return Err("invalid numeric sign".into()),
    }
    let digit = |i: i32| -> Result<i16, BoxError> {
        if i >= 0 && (i as usize) < ndigits {
            read(8 + 2 * i as usize)
        } else {
            Ok(0)
        }
    };

    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    } else {
        for i in 0..=weight {
            let d = digit(i)?;
            if i == 0 {
                write!(out, "{d}")?;
            } else {
                write!(out, "{d:04}")?;
            }
        }
    }
    if dscale > 0 {
        let mut frac = String::with_capacity(dscale + 4);
        let mut i = weight + 1;
        while frac.len() < dscale {
            write!(frac, "{:04}", digit(i)?)?;
            i += 1;
        }
        frac.truncate(dscale);
        out.push('.');
        out.push_str(&frac);
    }
    Ok(out)
}

/// Format the binary `interval` (microseconds, days, months) like psql does.
fn interval_to_string(raw: &[u8]) -> Result<String, BoxError> {
    if raw.len() != 16 {
        return Err("invalid interval".into());
    }
    let micros = i64::from_be_bytes(raw[0..8].try_into()?);
    let days = i32::from_be_bytes(raw[8..12].try_into()?);
    let months = i32::from_be_bytes(raw[12..16].try_into()?);

    let mut parts = Vec::new();
    let mut unit = |n: i32, singular: &str, plural: &str| {
        if n != 0 {
            parts.push(format!(
                "{n} {}",
                if n.abs() == 1 { singular } else { plural }
            ));
        }
    };
    unit(months / 12, "year", "years");
    unit(months % 12, "mon", "mons");
    unit(days, "day", "days");

    if micros != 0 || parts.is_empty() {
        let sign = if micros < 0 { "-" } else { "" };
        let m = micros.unsigned_abs();
        let (secs, frac) = (m / 1_000_000, m % 1_000_000);
        let mut time = format!(
            "{sign}{:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        );
        if frac != 0 {
            let f = format!("{frac:06}");
            time.push('.');
            time.push_str(f.trim_end_matches('0'));
        }
        parts.push(time);
    }
    Ok(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(ndigits: i16, weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [ndigits, weight, sign as i16, dscale as i16]
            .into_iter()
            .chain(digits.iter().copied())
        {
            v.extend_from_slice(&x.to_be_bytes());
        }
        v
    }

    #[test]
    fn numeric_values() {
        assert_eq!(
            numeric_to_string(&numeric(3, 1, 0, 3, &[1, 2345, 6780])).unwrap(),
            "12345.678"
        );
        assert_eq!(
            numeric_to_string(&numeric(1, -1, 0x4000, 2, &[500])).unwrap(),
            "-0.05"
        );
        assert_eq!(
            numeric_to_string(&numeric(1, 2, 0, 0, &[7])).unwrap(),
            "700000000"
        );
        assert_eq!(
            numeric_to_string(&numeric(0, 0, 0, 2, &[])).unwrap(),
            "0.00"
        );
        assert_eq!(
            numeric_to_string(&numeric(0, 0, 0xC000, 0, &[])).unwrap(),
            "NaN"
        );
    }

    fn interval(micros: i64, days: i32, months: i32) -> Vec<u8> {
        let mut v = micros.to_be_bytes().to_vec();
        v.extend_from_slice(&days.to_be_bytes());
        v.extend_from_slice(&months.to_be_bytes());
        v
    }

    #[test]
    fn param_text_per_type() {
        let t = |v: Value, ty: Type| param_text(&v, &ty).unwrap();
        assert_eq!(t(Value::Null, Type::INT4), None);
        assert_eq!(t(Value::Bool(true), Type::BOOL).as_deref(), Some("true"));
        assert_eq!(t(Value::Bool(true), Type::INT4).as_deref(), Some("1"));
        assert_eq!(t(Value::Int(-7), Type::INT8).as_deref(), Some("-7"));
        assert_eq!(t(Value::Float(1.5), Type::FLOAT8).as_deref(), Some("1.5"));
        assert_eq!(t(Value::Float(3.0), Type::INT4).as_deref(), Some("3"));
        assert_eq!(
            t(Value::Float(f64::NEG_INFINITY), Type::FLOAT8).as_deref(),
            Some("-Infinity")
        );
        assert_eq!(
            t(Value::Decimal("12.50".into()), Type::NUMERIC).as_deref(),
            Some("12.50")
        );
        assert_eq!(
            t(Value::Text("a'b".into()), Type::TEXT).as_deref(),
            Some("a'b")
        );
        assert_eq!(
            t(Value::Bytes(vec![0, 0xff]), Type::BYTEA).as_deref(),
            Some(r"\x00ff")
        );
        assert_eq!(
            t(Value::Text(r"a\b".into()), Type::BYTEA).as_deref(),
            Some(r"\x615c62")
        );
        assert!(param_text(&Value::Bytes(vec![0xff]), &Type::TEXT).is_err());
        assert!(param_text(&Value::Unsupported("x".into()), &Type::TEXT).is_err());
    }

    #[test]
    fn interval_values() {
        assert_eq!(interval_to_string(&interval(0, 0, 0)).unwrap(), "00:00:00");
        assert_eq!(
            interval_to_string(&interval(3_723_500_000, 2, 14)).unwrap(),
            "1 year 2 mons 2 days 01:02:03.5"
        );
        assert_eq!(
            interval_to_string(&interval(-60_000_000, 1, 0)).unwrap(),
            "1 day -00:01:00"
        );
    }

    #[test]
    fn array_elements_are_quoted_like_postgres() {
        assert_eq!(array_item(&Value::Int(3)), "3");
        assert_eq!(array_item(&Value::Text("a b".into())), "\"a b\"");
        assert_eq!(array_item(&Value::Text("x\"y".into())), "\"x\\\"y\"");
        assert_eq!(array_item(&Value::Text("NULL".into())), "\"NULL\"");
        assert_eq!(array_item(&Value::Null), "NULL");
        let items: Vec<String> = ["1", "2", "3", "4"].map(String::from).to_vec();
        assert_eq!(nest(&items, &[2, 2]), "{{1,2},{3,4}}");
        assert_eq!(nest(&items, &[4]), "{1,2,3,4}");
    }
}
