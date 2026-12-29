//! Small base64 codec for frame transport (no external dependency).
const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | input[i + 2] as u32;
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push(TABLE[(n >> 6 & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push(TABLE[(n >> 6 & 63) as usize] as char);
        out.push('=');
    }
    out
}

pub fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        if b == b'=' { pad += 1; continue; }
        if b == b'\r' || b == b'\n' || b == b' ' || b == b'\t' { continue; }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 byte {b}")),
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12) | ((vals[i + 2] as u32) << 6) | vals[i + 3] as u32;
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    let rem = vals.len() - i;
    if rem >= 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12)
            | if rem >= 3 { (vals[i + 2] as u32) << 6 } else { 0 };
        out.push((n >> 16) as u8);
        if rem >= 3 { out.push((n >> 8) as u8); }
    }
    let expected_pad = (4 - (vals.len() % 4)) % 4;
    if pad > expected_pad && pad > 2 { return Err("invalid base64 padding".into()); }
    // Strip bytes that were only padding placeholders.
    let real = (vals.len() * 6) / 8;
    out.truncate(real);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar", "\u{4f60}\u{597d}abc"] {
            let e = b64_encode(s.as_bytes());
            let d = b64_decode(&e).unwrap();
            assert_eq!(d, s.as_bytes(), "{}", e);
        }
    }
    #[test]
    fn known() {
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_decode("Zm8=").unwrap(), b"fo");
        assert_eq!(b64_decode("Zm9v").unwrap(), b"foo");
    }
}
