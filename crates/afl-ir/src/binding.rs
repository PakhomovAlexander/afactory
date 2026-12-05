//! Canonical encoding for evaluated decision consumer arguments.

use serde_json::{Value, json};

/// Preserve a concrete type alongside its evaluated value, including the
/// selected alternative when a value is injected into a union.
pub fn tagged(ty: &Value, value: Value) -> Value {
    json!({"type": ty, "value": value})
}

/// JCS for AFL values, whose numeric domain consists of integers. Carry
/// integers outside the interoperable JSON range as decimal strings so
/// distinct AFL values never collide after IEEE 754 conversion.
pub fn canonical(value: &Value) -> Result<String, &'static str> {
    fn write(value: &Value, output: &mut String) -> Result<(), &'static str> {
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
                output.push('{');
                for (index, (name, value)) in fields.into_iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    output.push_str(&json!(name).to_string());
                    output.push(':');
                    write(value, output)?;
                }
                output.push('}');
            }
            Value::Array(items) => {
                output.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    write(item, output)?;
                }
                output.push(']');
            }
            Value::Number(number) => {
                let number = number.as_i64().ok_or("expected an AFL integer")?;
                if number.unsigned_abs() > (1 << 53) - 1 {
                    output.push_str(&json!(number.to_string()).to_string());
                } else {
                    output.push_str(&number.to_string());
                }
            }
            _ => output.push_str(&value.to_string()),
        }
        Ok(())
    }

    let mut result = String::new();
    write(value, &mut result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_arguments_use_utf16_keys_escaping_and_exact_integers() {
        let args = json!({"\u{e000}": 9_007_199_254_740_993_i64, "\u{10000}": 1, "q": "\n\""});
        assert_eq!(
            canonical(&args).unwrap(),
            "{\"q\":\"\\n\\\"\",\"\u{10000}\":1,\"\u{e000}\":\"9007199254740993\"}"
        );
    }
}
