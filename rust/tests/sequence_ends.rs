//! How a control sequence ends, and how it is cut off, is one rule for the
//! page and the server (BT-009 FR-53). The page's own test reads the same
//! inputs (`tests/term-core.test.js`): what a reader here takes from each
//! of them is what the page takes.

use browser_terminal::plain::PlainText;
use browser_terminal::readers::Readers;
use browser_terminal::scrollback::scrollback_cut_offset;

#[derive(serde::Deserialize)]
struct Ends {
    name: String,
    text: String,
    /// The first row of the page's screen.
    row: String,
    bells: usize,
    /// The OSCs that said something.
    said: Vec<String>,
}

#[test]
fn a_sequence_ends_on_the_server_where_it_ends_on_the_page() {
    let inputs: Vec<Ends> = serde_json::from_str(include_str!("../../tests/sequence-ends.json")).unwrap();
    assert!(inputs.len() >= 20);
    for Ends { name, text, row, bells, said } in inputs {
        let bytes = text.as_bytes();
        let titles: Vec<&str> = said.iter().filter_map(|osc| osc.strip_prefix("0;").or(osc.strip_prefix("2;"))).collect();
        for cut in 0..bytes.len() {
            let mut readers = Readers::default();
            let (mut rang, mut set) = (0, Vec::new());
            // (By the byte behind the cut: a piece tells of one bell at most.)
            for piece in std::iter::once(&bytes[..cut]).chain(bytes[cut..].chunks(1)) {
                let read = readers.feed(piece);
                rang += usize::from(read.rang);
                set.extend(read.title);
            }
            assert!(rang == bells || cut > 0 && rang <= bells, "{name}: {rang} bells, cut at {cut}");
            assert!(set == titles || cut > 0 && set.last().map(String::as_str) == titles.last().copied(), "{name}: {set:?}, cut at {cut}");

            let (mut plain, mut out) = (PlainText::new(20, 3), String::new());
            plain.feed(&bytes[..cut], &mut out);
            plain.feed(&bytes[cut..], &mut out);
            plain.finish(&mut out);
            // (The plain text says a line-drawing character as it came.)
            assert_eq!(out.trim_end_matches('\n'), row.replace('\u{2500}', "q"), "{name}: the plain text, cut at {cut}");
        }
        // The history may be cut right behind it: nothing is open there.
        let kept = [bytes, b"end"].concat();
        assert_eq!(scrollback_cut_offset(&kept, 3), bytes.len(), "{name}: the cut of the history");
    }
}
