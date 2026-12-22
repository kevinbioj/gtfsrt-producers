//! Lecture tolérante des nombres : un préfixe numérique suffit, le reste s'ignore.

/// L'entier qu'ouvre le texte : « 12 min » → 12.
pub fn leading_integer(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let length = digits.bytes().take_while(u8::is_ascii_digit).count();
    text[..text.len() - digits.len() + length].parse().ok()
}

/// Le nombre décimal qu'ouvre le texte : « 49.44 N » → 49.44.
pub fn leading_float(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let digits_from = |from: usize| bytes[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();

    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let mut end = sign + digits_from(sign);
    let mut mantissa = end - sign;
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits_from(end + 1);
        mantissa += fraction;
        if mantissa > 0 {
            end += 1 + fraction;
        }
    }
    if mantissa == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits_from((end + 1 + sign).min(bytes.len()));
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    text[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_stop_at_the_first_foreign_character() {
        assert_eq!(leading_integer("12abc"), Some(12));
        assert_eq!(leading_integer(" -3"), Some(-3));
        assert_eq!(leading_integer("abc"), None);
        assert_eq!(leading_float("49.44N"), Some(49.44));
        assert_eq!(leading_float(".5"), Some(0.5));
        assert_eq!(leading_float("-1.2e-3x"), Some(-0.0012));
        assert_eq!(leading_float("3."), Some(3.0));
        assert_eq!(leading_float("1e"), Some(1.0));
        assert_eq!(leading_float("."), None);
        assert_eq!(leading_float(""), None);
    }
}
