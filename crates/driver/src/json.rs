//! JSON as Go's `encoding/json` writes it. serde_json and Go agree on everything the driver writes except that Go
//! also escapes `<`, `>`, `&`, U+2028 and U+2029, which can only occur inside strings.

use serde::Serialize;

/// `value` encoded as Go encodes it, without a trailing newline.
pub fn go_encode<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    let plain = serde_json::to_string(value)?;
    let mut encoded = String::with_capacity(plain.len());
    for char in plain.chars() {
        match char {
            '<' => encoded.push_str("\\u003c"),
            '>' => encoded.push_str("\\u003e"),
            '&' => encoded.push_str("\\u0026"),
            '\u{2028}' => encoded.push_str("\\u2028"),
            '\u{2029}' => encoded.push_str("\\u2029"),
            char => encoded.push(char),
        }
    }
    Ok(encoded)
}

/// The length of [`go_encode`], which the Go driver uses to keep a grid within its byte budget.
pub fn go_encoded_len<T: Serialize + ?Sized>(value: &T) -> usize {
    go_encode(value).map_or(usize::MAX, |encoded| encoded.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_escaped_as_in_go() {
        // Go 1.27: {"a":"\u003c\u003e\u0026\u2028\u2029\b\f\u0001\t\"\\é"} with U+007F written as is.
        assert_eq!(
            go_encode(&serde_json::json!({"a": "<>&\u{2028}\u{2029}\u{8}\u{c}\u{1}\u{7f}\t\"\\é"})).unwrap(),
            "{\"a\":\"\\u003c\\u003e\\u0026\\u2028\\u2029\\b\\f\\u0001\u{7f}\\t\\\"\\\\é\"}"
        );
    }
}
