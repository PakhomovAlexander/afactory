<<<<<<< b4de0d3e8a65868ea2805e3c5c34796a010e007f
//! Canonical JSON encoding for the admitted numeric domain.
//!
//! Fractional values outside the decimal notation range are refused. Callers
//! using a narrower numeric domain must validate their inputs before encoding.
=======
//! Canonical JSON encoding shared by signed documents and Store identities.
//!
//! Integers must be admitted by the caller. The encoder refuses nonzero floating-point
//! numbers outside the range where it can format them without exponential notation.
>>>>>>> fc8831672de10bf4613e32bcae9bc51c768720dd

use serde_json::Value;
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalError {
    /// A number outside the range this canonicalizer will format exactly.
    UnrepresentableNumber(String),
    /// Non-finite, or otherwise not admissible JSON.
    InvalidNumber(String),
}

impl std::fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CanonicalError::UnrepresentableNumber(n) => write!(
                f,
                "{n}: outside the exactly-formattable range; represent it as a canonical string"
            ),
            CanonicalError::InvalidNumber(n) => write!(f, "{n}: not an admissible JSON number"),
        }
    }
}

impl std::error::Error for CanonicalError {}

<<<<<<< b4de0d3e8a65868ea2805e3c5c34796a010e007f
/// Serialize a value to RFC 8785 canonical JSON bytes.
=======
/// Serialize a value to canonical JSON bytes.
>>>>>>> fc8831672de10bf4613e32bcae9bc51c768720dd
pub fn canonicalize(value: &Value) -> Result<Vec<u8>, CanonicalError> {
    let mut out = Vec::new();
    write_value(value, &mut out)?;
    Ok(out)
}

/// Infallible sinks keep canonical errors independent of the destination. Hashing and
/// comparison never allocate a second serialized document.
pub trait Sink {
    fn extend_from_slice(&mut self, bytes: &[u8]);
    fn push(&mut self, byte: u8) {
        self.extend_from_slice(&[byte]);
    }
}

impl Sink for Vec<u8> {
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        Vec::extend_from_slice(self, bytes);
    }
}

struct FormatSink<'a, S>(&'a mut S);
impl<S: Sink> std::fmt::Write for FormatSink<'_, S> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

<<<<<<< b4de0d3e8a65868ea2805e3c5c34796a010e007f
=======
/// Write a canonical value to an infallible sink.
>>>>>>> fc8831672de10bf4613e32bcae9bc51c768720dd
pub fn write_value(value: &Value, out: &mut impl Sink) -> Result<(), CanonicalError> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => write_number(n, out)?,
        Value::String(s) => write_string(s, out),
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(fields) => {
            // Most parsed maps already have canonical order. Check it without assuming a
            // serde_json map implementation or allocating keys on that common path.
            if fields
                .keys()
                .zip(fields.keys().skip(1))
                .all(|(a, b)| utf16_cmp(a, b).is_le())
            {
                write_fields(fields.iter(), out)?;
            } else {
                // RFC 8785 orders by UTF-16, not UTF-8/scalar order for non-BMP keys.
                let mut keys: Vec<&String> = fields.keys().collect();
                keys.sort_by(|a, b| utf16_cmp(a, b));
                write_fields(keys.into_iter().map(|key| (key, &fields[key])), out)?;
            }
        }
    }
    Ok(())
}

fn write_fields<'a>(
    fields: impl IntoIterator<Item = (&'a String, &'a Value)>,
    out: &mut impl Sink,
) -> Result<(), CanonicalError> {
    out.push(b'{');
    for (index, (key, value)) in fields.into_iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_string(key, out);
        out.push(b':');
        write_value(value, out)?;
    }
    out.push(b'}');
    Ok(())
}

fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        return a.cmp(b);
    }
    a.encode_utf16().cmp(b.encode_utf16())
}

fn write_number(n: &serde_json::Number, out: &mut impl Sink) -> Result<(), CanonicalError> {
    // Canonical sinks cannot return I/O errors, and integer Display is infallible.
    if let Some(i) = n.as_i64() {
        write!(FormatSink(out), "{i}").expect("integer formatting into canonical sink cannot fail");
        return Ok(());
    }
    if let Some(u) = n.as_u64() {
        write!(FormatSink(out), "{u}").expect("integer formatting into canonical sink cannot fail");
        return Ok(());
    }
    let f = n
        .as_f64()
        .ok_or_else(|| CanonicalError::InvalidNumber(n.to_string()))?;
    if !f.is_finite() {
        return Err(CanonicalError::InvalidNumber(n.to_string()));
    }
    if f == 0.0 {
        out.extend_from_slice(b"0");
        return Ok(());
    }
    let magnitude = f.abs();
    if !(1e-6..1e21).contains(&magnitude) {
        return Err(CanonicalError::UnrepresentableNumber(n.to_string()));
    }
    // Rust's Display for f64 is shortest-round-trip, and inside this range it agrees with
    // ECMAScript's Number::toString: no exponent, no trailing zeros, no "+".
    let text = format!("{f}");
    debug_assert!(!text.contains('e') && !text.contains('E'));
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

<<<<<<< b4de0d3e8a65868ea2805e3c5c34796a010e007f
=======
/// Write a canonical string to an infallible sink.
>>>>>>> fc8831672de10bf4613e32bcae9bc51c768720dd
pub fn write_string(s: &str, out: &mut impl Sink) {
    out.push(b'"');
    // JSON escapes only these ASCII bytes. Preserve whole intervening UTF-8 spans instead
    // of decoding, encoding and extending the output separately for every scalar value.
    let bytes = s.as_bytes();
    let mut start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte >= 0x20 && byte != b'"' && byte != b'\\' {
            continue;
        }
        out.extend_from_slice(&bytes[start..index]);
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            control => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(control >> 4)],
                    HEX[usize::from(control & 0x0f)],
                ]);
            }
        }
        start = index + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}
