// SPDX-License-Identifier: GPL-3.0-or-later
//! What the first hub (Python) did with values, kept exactly so devices see the same bytes and the same answers:
//! its JSON text, `str()`, truthiness, `int()`, `urlencode` and `quote`.

use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

/// `json.dumps(value)`: `", "` and `": "` between items; with `ascii`, everything outside printable ASCII escaped.
pub fn dumps(value: &Value, ascii: bool) -> String {
    let mut out = String::new();
    write(&mut out, value, ascii);
    out
}

fn write(out: &mut String, value: &Value, ascii: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_str(out, text, ascii),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write(out, item, ascii);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_str(out, key, ascii);
                out.push_str(": ");
                write(out, item, ascii);
            }
            out.push('}');
        }
    }
}

fn write_str(out: &mut String, text: &str, ascii: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 || (ascii && (ch as u32) > 0x7e) => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// `str(value)` of a JSON value, as the first hub turned what devices sent into text.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
        other => dumps(other, false),
    }
}

/// `str(object.get(key, default))`.
pub fn text_of(object: &Object, key: &str, default: &str) -> String {
    object.get(key).map_or_else(|| default.to_string(), text)
}

/// Python's truthiness.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn truthy_of(object: &Object, key: &str) -> bool {
    object.get(key).is_some_and(truthy)
}

/// `isinstance(value, int)` (a JSON integer), and its value.
pub fn int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

/// `int(value)`: an integer, a float cut to one, a bool, or text holding an integer.
pub fn to_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|n| n.is_finite() && n.abs() < 9.2e18)
                .map(|n| n.trunc() as i64)
        }),
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::String(text) => parse_int(text),
        _ => None,
    }
}

/// `int(text)`.
pub fn parse_int(text: &str) -> Option<i64> {
    let cleaned: String = text.trim().chars().filter(|ch| *ch != '_').collect();
    cleaned.parse().ok()
}

/// `int(object.get(key) or default)`; what cannot be read as a number is the default too.
pub fn int_or(object: &Object, key: &str, default: i64) -> i64 {
    match object.get(key) {
        Some(value) if truthy(value) => to_int(value).unwrap_or(default),
        _ => default,
    }
}

/// `text[:count]`, counted in characters.
pub fn cut(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// `text.strip()[:count]`.
pub fn clean(text: &str, count: usize) -> String {
    cut(text.trim(), count)
}

/// Python's `round()`: halves to the even neighbour.
pub fn round(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// `urllib.parse.quote_plus`.
pub fn quote_plus(text: &str) -> String {
    escape(text, b"", true)
}

/// `urllib.parse.quote` (with `/` left as it is).
pub fn quote(text: &str) -> String {
    escape(text, b"/", false)
}

fn escape(text: &str, safe: &[u8], plus: bool) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) || safe.contains(&byte) {
            out.push(byte as char);
        } else if plus && byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `urllib.parse.urlencode(pairs)`.
pub fn urlencode<K: AsRef<str>, V: AsRef<str>>(pairs: impl IntoIterator<Item = (K, V)>) -> String {
    pairs
        .into_iter()
        .map(|(key, value)| format!("{}={}", quote_plus(key.as_ref()), quote_plus(value.as_ref())))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dumps_like_python() {
        let value = json!({"a": [1, true, null], "b": "Привет \"x\"\n", "c": 1.25});
        assert_eq!(
            dumps(&value, false),
            r#"{"a": [1, true, null], "b": "Привет \"x\"\n", "c": 1.25}"#
        );
        assert_eq!(dumps(&json!("é😀"), true), r#""\u00e9\ud83d\ude00\u007f""#);
    }

    #[test]
    fn rounds_halves_to_even() {
        assert_eq!(round(2.5), 2);
        assert_eq!(round(3.5), 4);
        assert_eq!(round(24.6), 25);
    }
}
