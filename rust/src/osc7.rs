//! What a working-directory report says (OSC 7: `ESC ] 7 ; file://…`), as
//! `src/cwd.js` read it. The report is found in the output by
//! [`crate::readers`].
//! On Windows this is the only cwd source the Node server has: the cwd stays
//! at the spawn directory unless the shell reports it.

/// `decodeURIComponent`: `None` for a malformed escape or invalid UTF-8.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            // Exactly two hex digits. (`from_str_radix` alone would also
            // take a sign: "%+1" must not decode.)
            let hex = bytes.get(i + 1..i + 3)?;
            let digit = |b: u8| (b as char).to_digit(16);
            out.push((digit(hex[0])? * 16 + digit(hex[1])?) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse one OSC 7 payload (`file://host/path`, without the introducer and
/// the terminator). Returns the decoded path, or `None` for anything that is
/// not a local file URL.
pub fn parse_osc7_payload(payload: &str, windows: bool) -> Option<String> {
    let rest = payload.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && host != "localhost" {
        return None;
    }
    let mut path = percent_decode(&rest[slash..])?;
    let b = path.as_bytes();
    if windows && b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        path.remove(0);
    }
    (!path.is_empty()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_parsing() {
        assert_eq!(parse_osc7_payload("file:///home/u/dir", false).as_deref(), Some("/home/u/dir"));
        assert_eq!(parse_osc7_payload("file://localhost/tmp/a%20b", false).as_deref(), Some("/tmp/a b"));
        assert_eq!(parse_osc7_payload("file:///C:/Users/me", true).as_deref(), Some("C:/Users/me"));
        assert_eq!(parse_osc7_payload("file:///C:/Users/me", false).as_deref(), Some("/C:/Users/me"));
        assert_eq!(parse_osc7_payload("file://otherhost/tmp", false), None);
        assert_eq!(parse_osc7_payload("http://localhost/tmp", false), None);
        assert_eq!(parse_osc7_payload("file://nohostslash", false), None);
        assert_eq!(parse_osc7_payload("file:///bad%zzescape", false), None);
        // A sign is not a hex digit, and an escape needs both digits.
        assert_eq!(percent_decode("%+1"), None);
        assert_eq!(percent_decode("%-1"), None);
        assert_eq!(percent_decode("%4"), None);
        assert_eq!(percent_decode("%"), None);
        assert_eq!(percent_decode("%4a%4A").as_deref(), Some("JJ"));
        assert_eq!(parse_osc7_payload("file:///%E6%97%A5%E6%9C%AC", false).as_deref(), Some("/日本"));
    }
}
