//! Just-enough JSON handling for the gateway.
//!
//! Chat request bodies are passed through mostly untouched; the gateway only
//! needs to (a) read the top-level `model` and `stream` fields and (b) rewrite
//! `model` to the upstream model name for each fallback attempt. Error bodies
//! from upstreams are forwarded verbatim.

/// Scan a JSON object body and return the byte span `(start, end)` of the
/// value of a top-level field, or `None` if the field is absent.
///
/// Only objects are scanned; strings, escapes, and nested structures are
/// handled so that keys inside nested objects are not mistaken for top-level
/// keys.
pub fn top_level_value_span(body: &[u8], field: &str) -> Option<(usize, usize)> {
    let mut i = skip_ws(body, 0);
    if i >= body.len() || body[i] != b'{' {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(body, i);
        if i >= body.len() {
            return None;
        }
        if body[i] == b'}' {
            return None; // end of object, field not found
        }
        if body[i] != b'"' {
            return None; // malformed
        }
        let (key, after) = scan_string(body, i)?;
        i = skip_ws(body, after);
        if i >= body.len() || body[i] != b':' {
            return None;
        }
        i = skip_ws(body, i + 1);
        let (vstart, vend) = scan_value(body, i)?;
        if key == field.as_bytes() {
            return Some((vstart, vend));
        }
        i = skip_ws(body, vend);
        if i >= body.len() {
            return None;
        }
        if body[i] == b',' {
            i += 1;
            continue;
        }
        if body[i] == b'}' {
            return None;
        }
        return None;
    }
}

/// Extract a top-level boolean field (`true`/`false` only).
pub fn top_level_bool(body: &[u8], field: &str) -> Option<bool> {
    let (s, e) = top_level_value_span(body, field)?;
    let v = std::str::from_utf8(&body[s..e]).ok()?;
    match v {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Extract a top-level string field (unescaped value).
pub fn top_level_string(body: &[u8], field: &str) -> Option<String> {
    let (s, e) = top_level_value_span(body, field)?;
    let raw = &body[s..e];
    if raw.first() != Some(&b'"') || raw.last() != Some(&b'"') || raw.len() < 2 {
        return None;
    }
    unescape_json(&raw[1..raw.len() - 1])
}

/// Replace a top-level string field with a new value. If the field is absent
/// (or the body is not a JSON object), the body is returned unchanged.
pub fn replace_top_level_string(body: &[u8], field: &str, new_value: &str) -> Vec<u8> {
    let Some((s, e)) = top_level_value_span(body, field) else {
        return body.to_vec();
    };
    let mut out = Vec::with_capacity(body.len() + new_value.len());
    out.extend_from_slice(&body[..s]);
    out.push(b'"');
    escape_json_into(new_value, &mut out);
    out.push(b'"');
    out.extend_from_slice(&body[e..]);
    out
}

/// Extract a top-level array-of-strings field (unescaped values).
pub fn top_level_string_array(body: &[u8], field: &str) -> Option<Vec<String>> {
    let (s, e) = top_level_value_span(body, field)?;
    let raw = &body[s..e];
    if raw.first() != Some(&b'[') || raw.last() != Some(&b']') || raw.len() < 2 {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1; // inside '['
    let end = raw.len() - 1; // index of ']'
    loop {
        i = skip_ws(raw, i);
        if i >= end || raw[i] == b']' {
            break;
        }
        if raw[i] != b'"' {
            return None; // only arrays of strings are accepted
        }
        let (val, after) = scan_string(raw, i)?;
        out.push(unescape_json(val)?);
        i = skip_ws(raw, after);
        if i < end && raw[i] == b',' {
            i += 1;
            continue;
        }
        if i < end {
            return None; // junk between elements
        }
        break;
    }
    Some(out)
}

/// Does the body look like a JSON object?
pub fn looks_like_json_object(body: &[u8]) -> bool {
    matches!(body.first(), Some(b'{'))
}

/// Append `s` as a JSON string body (without surrounding quotes), escaping
/// control characters, quotes, and backslashes.
pub fn escape_json_into(s: &str, out: &mut Vec<u8>) {
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
}

/// Escape `s` and wrap it in double quotes, ready to splice into a JSON
/// document as a string value.
pub fn escape_json(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len() + 2);
    out.push(b'"');
    escape_json_into(s, &mut out);
    out.push(b'"');
    String::from_utf8(out).unwrap_or_default()
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

/// Given `i` at the opening quote, return (string_bytes_without_quotes, index_after_closing_quote).
fn scan_string(b: &[u8], i: usize) -> Option<(&[u8], usize)> {
    debug_assert_eq!(b.get(i), Some(&b'"'));
    let start = i + 1;
    let mut j = start;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some((&b[start..j], j + 1)),
            _ => j += 1,
        }
    }
    None
}

/// Given `i` at the start of a value, return (start, end_exclusive).
fn scan_value(b: &[u8], i: usize) -> Option<(usize, usize)> {
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'"' => {
            let (_, after) = scan_string(b, i)?;
            Some((i, after))
        }
        b'{' | b'[' => {
            let open = b[i];
            let close = if open == b'{' { b'}' } else { b']' };
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        let (_, after) = scan_string(b, j)?;
                        j = after;
                        continue;
                    }
                    c if c == open => depth += 1,
                    c if c == close => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((i, j + 1));
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            // number / true / false / null — until `,` `}` `]` or whitespace
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                j += 1;
            }
            if j == i {
                None
            } else {
                Some((i, j))
            }
        }
    }
}

/// Decode the escapes of a JSON string body.
fn unescape_json(raw: &[u8]) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'\\' => {
                i += 1;
                let e = *raw.get(i)?;
                match e {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'u' => {
                        let hex = std::str::from_utf8(raw.get(i + 1..i + 5)?).ok()?;
                        let cp = u32::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        out.push(char::from_u32(cp)?);
                    }
                    _ => return None,
                }
                i += 1;
            }
            _ => {
                // Copy one full UTF-8 sequence.
                let len = match raw[i] {
                    0x00..=0x7F => 1,
                    0xC0..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF7 => 4,
                    _ => return None, // stray continuation byte
                };
                out.push_str(std::str::from_utf8(raw.get(i..i + len)?).ok()?);
                i += len;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_simple_field() {
        let b = br#"{"model":"gpt-4o","stream":true,"temperature":0.5}"#;
        assert_eq!(top_level_string(b, "model").as_deref(), Some("gpt-4o"));
        assert_eq!(top_level_bool(b, "stream"), Some(true));
        assert_eq!(top_level_bool(b, "nope"), None);
    }

    #[test]
    fn ignores_nested_keys() {
        let b = br#"{"model":"a","nested":{"model":"inner","stream":false},"stream":true}"#;
        assert_eq!(top_level_string(b, "model").as_deref(), Some("a"));
        assert_eq!(top_level_bool(b, "stream"), Some(true));
    }

    #[test]
    fn handles_escapes_and_braces_in_strings() {
        let b = br#"{"model":"say \"hi\" {ok}","stream":false,"note":"a,b}"}"#;
        assert_eq!(
            top_level_string(b, "model").as_deref(),
            Some("say \"hi\" {ok}")
        );
        assert_eq!(top_level_bool(b, "stream"), Some(false));
    }

    #[test]
    fn replaces_model_preserving_layout() {
        let b = br#"{"model":"alias-x","messages":[{"role":"user","content":"hi"}],"stream":false}"#;
        let out = replace_top_level_string(b, "model", "real/model-1");
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains(r#""model":"real/model-1""#), "got: {s}");
        assert!(s.contains(r#"alias-x"#) == false);
        assert!(s.contains(r#"messages"#));
        assert_eq!(top_level_bool(s.as_bytes(), "stream"), Some(false));
    }

    #[test]
    fn replace_noop_when_field_missing() {
        let b = br#"{"messages":[]}"#;
        let out = replace_top_level_string(b, "model", "x");
        assert_eq!(out, b.to_vec());
    }

    #[test]
    fn replace_escapes_new_value() {
        let b = br#"{"model":"old"}"#;
        let out = replace_top_level_string(b, "model", "we\"ird\\model");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"{"model":"we\"ird\\model"}"#
        );
    }

    #[test]
    fn model_with_unicode() {
        let b = "{\"model\":\"旧\"}".as_bytes();
        assert_eq!(top_level_string(b, "model").as_deref(), Some("旧"));
        let out = replace_top_level_string(b, "model", "新しいモデル");
        assert_eq!(
            top_level_string(&out, "model").as_deref(),
            Some("新しいモデル")
        );
    }

    #[test]
    fn scan_value_handles_arrays() {
        let b = br#"{"a":[1,2,{"b":3}],"c":4}"#;
        let (s, e) = top_level_value_span(b, "a").unwrap();
        assert_eq!(&b[s..e], b"[1,2,{\"b\":3}]");
        assert_eq!(top_level_value_span(b, "c").map(|(s, e)| &b[s..e]), Some(&b"4"[..]));
    }

    #[test]
    fn not_json_returns_none() {
        assert!(top_level_string(b"hello", "model").is_none());
        assert!(top_level_bool(b"[1,2]", "stream").is_none());
    }
}
