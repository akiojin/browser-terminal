//! The title a program gives its terminal (OSC 0 and OSC 2; Issue #184).
//!
//! `ESC ] 0 ; text` and `ESC ] 2 ; text` are found in the session's output
//! by [`crate::readers`]; the last one is the session's title, which
//! `/sessions` lists. Here is how its text is kept.

/// The most bytes of a title that are read (what follows is dropped).
const READ_MAX: usize = 1024;
/// The most characters of a title that are kept.
pub const TITLE_MAX: usize = 256;

/// A title as it is kept: its text (what is not UTF-8 is replaced),
/// without control characters, without the blanks around it, and no
/// longer than [`TITLE_MAX`] characters. An empty one takes the title away.
pub(crate) fn clean(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(READ_MAX)]);
    let shown: String = text.chars().filter(|c| !c.is_control()).collect();
    shown.trim().chars().take(TITLE_MAX).collect::<String>().trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_kept_clean_and_short() {
        // Control characters go; the blanks around it go; what is not UTF-8 is replaced.
        assert_eq!(clean(b"  a\tb\rc\x7f  "), "abc");
        assert_eq!(clean(b"x\xff\xfey"), "x\u{fffd}\u{fffd}y");
        assert_eq!(clean(b"   "), "");
        // No longer than 256 characters, however long it was written (and what is read of it has an end).
        let kept = clean("あ".repeat(5000).as_bytes());
        assert_eq!(kept.chars().count(), TITLE_MAX);
        assert!(kept.chars().all(|c| c == 'あ'));
        assert_eq!(clean(&[&[b' '; READ_MAX][..], b"past what is read"].concat()), "");
    }
}
