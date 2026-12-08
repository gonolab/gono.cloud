//! Forms and query strings (`application/x-www-form-urlencoded`), as the server hands them to
//! `handle`.

/// The pairs of a query string or a form body, decoded. Invalid UTF-8 is replaced.
pub fn parse(input: &[u8]) -> Vec<(String, String)> {
    input
        .split(|&b| b == b'&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let mut parts = pair.splitn(2, |&b| b == b'=');
            let name = decode(parts.next().unwrap_or_default());
            let value = decode(parts.next().unwrap_or_default());
            (name, value)
        })
        .collect()
}

/// The first value of `name` in `pairs`.
pub fn get<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Encodes `pairs` as a query string or form body.
pub fn encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", encode_part(name), encode_part(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `text` encoded as one name or value of a query string: `a b&c` is `a+b%26c`.
pub fn encode_value(text: &str) -> String {
    encode_part(text)
}

fn decode(part: &[u8]) -> String {
    let mut out = Vec::with_capacity(part.len());
    let mut i = 0;
    while i < part.len() {
        match part[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < part.len() => match (hex_digit(part[i + 1]), hex_digit(part[i + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high << 4 | low);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

fn encode_part(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_decode_and_encode() {
        let pairs = parse(b"name=Ann+Lee&note=%E4%BD%A0%E5%A5%BD&empty=&flag&bad=%zz%4");
        assert_eq!(
            pairs,
            [
                ("name".to_owned(), "Ann Lee".to_owned()),
                ("note".to_owned(), "你好".to_owned()),
                ("empty".to_owned(), String::new()),
                ("flag".to_owned(), String::new()),
                ("bad".to_owned(), "%zz%4".to_owned()),
            ]
        );
        assert_eq!(get(&pairs, "note"), Some("你好"));
        assert_eq!(get(&pairs, "missing"), None);
        assert_eq!(
            encode(&[("a b", "c&d=e"), ("你", "~")]),
            "a+b=c%26d%3De&%E4%BD%A0=~"
        );
        assert_eq!(
            parse(encode(&[("x", "1 + 1")]).as_bytes()),
            [("x".to_owned(), "1 + 1".to_owned())]
        );
    }
}
