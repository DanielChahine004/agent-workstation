//! Standard base64 decoding for the screenshots in a transcript (no crate for it: one function).

/// The bytes of a standard base64 text (padding optional, ASCII blanks ignored), or None when a character is not base64.
pub fn decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The standard base64 text of `data` (with padding).
pub fn encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        // fallback: a last group of one or two bytes is padded with zero bits, as base64 defines
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_like_python() {
        // python3 -c "import base64; print(base64.b64encode(b'hello world!'))" -> aGVsbG8gd29ybGQh
        assert_eq!(decode("aGVsbG8gd29ybGQh").unwrap(), b"hello world!");
        assert_eq!(decode("aGk=").unwrap(), b"hi");
        assert_eq!(decode("aGk").unwrap(), b"hi");
        assert!(decode("a*b").is_none());
    }

    #[test]
    fn encodes_like_python() {
        // python3 -c "import base64; print(base64.b64encode(b'hello world!'), base64.b64encode(b'hi'), base64.b64encode(b'h'), base64.b64encode(b''))"
        assert_eq!(encode(b"hello world!"), "aGVsbG8gd29ybGQh");
        assert_eq!(encode(b"hi"), "aGk=");
        assert_eq!(encode(b"h"), "aA==");
        assert_eq!(encode(b""), "");
        assert_eq!(decode(&encode(&(0u8..=255).collect::<Vec<_>>())).unwrap(), (0u8..=255).collect::<Vec<_>>());
    }
}
