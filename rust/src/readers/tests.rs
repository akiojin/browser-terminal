use super::*;

/// What a stream says, however it is cut: how often it rang (fed byte by
/// byte), the titles, the directories and the commands.
#[derive(Debug, Clone, PartialEq, Default)]
struct Told {
    rang: usize,
    titles: Vec<String>,
    cwds: Vec<String>,
    commands: Vec<(&'static str, Option<i64>, String, String)>,
}

fn fed<'a>(pieces: impl Iterator<Item = &'a [u8]>) -> Told {
    let mut readers = Readers::default();
    let mut told = Told::default();
    for piece in pieces {
        let read = readers.feed(piece);
        told.rang += usize::from(read.rang);
        told.titles.extend(read.title);
        told.cwds.extend(read.cwd);
    }
    told.commands = readers.commands.view(0).into_iter().map(|c| (c.state, c.exit, c.command, c.output)).collect();
    told
}

/// What a stream says — and the same is known of it at its end when it
/// comes whole, or in two pieces cut anywhere.
fn told(stream: &[u8]) -> Told {
    let told = fed(stream.chunks(1));
    let end = |t: Told| (t.rang > 0, t.titles.last().cloned(), t.cwds.last().cloned(), t.commands);
    for cut in 0..stream.len().min(4096) {
        let (a, b) = stream.split_at(cut);
        assert_eq!(end(fed([a, b].into_iter())), end(told.clone()), "{} cut at {cut}", stream.escape_ascii());
    }
    told
}

fn rings(stream: &[u8]) -> usize {
    told(stream).rang
}

fn titles(stream: &[u8]) -> Vec<String> {
    told(stream).titles
}

fn cwds(stream: &[u8]) -> Vec<String> {
    told(stream).cwds
}

/// What a command that wrote this is said to have written.
fn output(written: &[u8]) -> String {
    let stream = [b"\x1b]133;B\x07x\r\n\x1b]133;C\x07".as_slice(), written, b"\x1b]133;D;0\x07"].concat();
    let (state, exit, command, output) = told(&stream).commands.pop().unwrap();
    assert_eq!((state, exit, command.as_str()), ("done", Some(0), "x"));
    output
}

const NONE: [&str; 0] = [];

#[test]
fn a_bel_rings_where_it_is_not_part_of_a_string() {
    assert_eq!(rings(b"\x07"), 1);
    assert_eq!(rings(b"build done\x07\r\n"), 1);
    assert_eq!(rings(b"no bell here"), 0);
    // Colors around it change nothing; nor does text in UTF-8.
    assert_eq!(rings("\x1b[31m日本語\x1b[0m\x07".as_bytes()), 1);
    assert_eq!(rings(b"\x1b[2J\x1b[1;1H\x07"), 1);
    // It is acted on inside a control sequence, and before the last byte of an escape.
    assert_eq!(rings(b"\x1b[3\x071m"), 1);
    assert_eq!(rings(b"\x1b(\x07B"), 1);
    assert_eq!(rings(b"\x1bM\x07"), 1);
    assert_eq!(rings(b"\x1b#8\x07"), 1);
}

#[test]
fn the_bel_that_ends_an_osc_is_no_bell() {
    assert_eq!(rings(b"\x1b]0;a title\x07"), 0);
    assert_eq!(rings(b"\x1b]7;file://host/dir\x07PS> "), 0);
    assert_eq!(rings(b"\x1b]8;;https://example.com/\x07link\x1b]8;;\x07"), 0);
    // …and the bell after it is one.
    assert_eq!(rings(b"\x1b]0;a title\x07\x07"), 1);
    assert_eq!(rings(b"\x1b]0;a title\x1b\\\x07"), 1);
    // ESC ends the string, whatever follows it: the next BEL is a bell.
    assert_eq!(rings(b"\x1b]0;a\x1bb\x07\x07"), 2);
}

#[test]
fn a_bel_in_any_other_string_neither_rings_nor_ends_it() {
    for open in [&b"\x1bPq"[..], b"\x1bX", b"\x1b^", b"\x1b_"] {
        let with = |rest: &[u8]| [open, rest].concat();
        assert_eq!(rings(&with(b"a\x07b\x07\x07")), 0);
        for end in [&b"\x1b\\"[..], b"\x18", b"\x1a", b"\x1b[m"] {
            assert_eq!(rings(&with(&[b"a\x07", end, b"\x07"].concat())), 1, "{}", end.escape_ascii());
        }
    }
    // A DCS also ends at the byte 0x9C — one of the bytes of 本.
    assert_eq!(rings("\x1bPq本\x07\x1b\\".as_bytes()), 1);
}

#[test]
fn osc_0_and_osc_2_set_the_title_ended_by_bel_or_st() {
    assert_eq!(titles(b"a\x1b]0;vim README.md\x07b"), ["vim README.md"]);
    assert_eq!(titles(b"\x1b]2;me@host: ~/src\x1b\\rest"), ["me@host: ~/src"]);
    assert_eq!(titles("\x1b]0;日本語 のタイトル\x07".as_bytes()), ["日本語 のタイトル"]);
    assert_eq!(titles(b"\x1b]0;a;b\x07"), ["a;b"]);
    assert_eq!(titles(b"\x1b]0;one\x07\x1b]2;two\x07\x1b]0;three\x1b\\"), ["one", "two", "three"]);
    // Of several in one piece, the last.
    assert_eq!(Readers::default().feed(b"\x1b]0;one\x07\x1b]2;two\x07").title.as_deref(), Some("two"));
    // An empty title takes the title away.
    assert_eq!(titles(b"\x1b]0;\x07"), [""]);
    assert_eq!(titles(b"\x1b]2;   \x1b\\"), [""]);
    // The icon's name, the directory, a link, a colour, a mark of the shell.
    assert_eq!(titles(b"\x1b]1;icon\x07\x1b]7;file:///x\x07\x1b]8;;http://x\x1b\\t\x1b]8;;\x1b\\\x1b]10;?\x07\x1b]133;A\x07"), NONE);
    // Numbers that only begin like 0 or 2, or are no number; no text.
    assert_eq!(titles(b"\x1b]00x;a\x07\x1b]20;b\x07\x1b]02;c\x07\x1b]2x;d\x07\x1b];e\x07\x1b]99999999999999999999;f\x07\x1b]+2;g\x07\x1b]0\x07"), ["c"]);
    // Text that is no sequence; a CSI; a string of another kind.
    assert_eq!(titles(b"]0;not one\x07 \x1b[0;1m \x1bPq0;title\x1b\\ \x1b^0;x\x1b\\"), NONE);
}

#[test]
fn a_title_that_is_cut_off_sets_nothing_and_the_next_one_is_read() {
    // Cancelled; another sequence begun inside it; an escape that ends nothing; not ended.
    for cut in [&b"\x18"[..], b"\x1a", b"\x1b[0m", b"\x1bb", b"\x1b(\\", b"\x1b\x18\\", b"\x1b\r", b"\x1bPq\x1b\\", b"\x1b_\x1b", b""] {
        assert_eq!(titles(&[b"\x1b]0;gone", cut].concat()), NONE, "{}", cut.escape_ascii());
        assert_eq!(titles(&[b"\x1b]0;gone", cut, b"\x1b]2;kept\x07"].concat()), ["kept"], "{}", cut.escape_ascii());
    }
    // (A second ESC changes nothing: it still is the ST.)
    assert_eq!(titles(b"\x1b]0;t\x1b\x1b\\"), ["t"]);
}

#[test]
fn esc_ends_a_string_of_another_kind_and_what_follows_is_read() {
    for open in [&b"\x1bPq"[..], b"\x1bX", b"\x1b^", b"\x1b_", b"\x1bPtmux;\x1b"] {
        let with = |rest: &[u8]| [open, rest].concat();
        assert_eq!(titles(&with(b"\x1b]2;t\x07\x1b\\")), ["t"]);
        assert_eq!(cwds(&with(b"\x1b]7;file:///t\x07\x1b\\")), ["/t"]);
        assert_eq!(told(&with(b"\x1b]133;C\x07\x1b\\")).commands, [("running", None, String::new(), String::new())]);
        assert_eq!(titles(&with(b"\x18\x1b]2;t\x07")), ["t"]);
    }
}

#[test]
fn a_title_is_read_only_so_far() {
    let long = [b"\x1b]0;".as_slice(), "あ".repeat(5000).as_bytes(), b"\x07"].concat();
    let kept = titles(&long);
    assert_eq!((kept.len(), kept[0].chars().count()), (1, crate::title::TITLE_MAX));
    // vte gives 16 fields: the number and 15 of the text.
    assert_eq!(titles(&[b"\x1b]0;".as_slice(), &b"x;".repeat(20), b"end\x07"].concat()), [["x"; 15].join(";")]);
}

#[test]
fn osc_7_says_where_the_shell_is_ended_by_bel_or_st() {
    assert_eq!(cwds(b"out\x1b]7;file:///a\x07more"), ["/a"]);
    assert_eq!(cwds(b"\x1b]7;file:///b\x1b\\"), ["/b"]);
    assert_eq!(cwds(b"\x1b]7;file:///one\x07\x1b]7;file:///two;2%20x\x07"), ["/one", "/two;2 x"]);
    assert_eq!(Readers::default().feed(b"\x1b]7;file:///one\x07\x1b]7;file:///two\x07").cwd.as_deref(), Some("/two"));
    assert_eq!(cwds(b"plain output \x1b]7;http://x/y\x07\x1b]07;file:///no\x07\x1b]7\x07"), NONE);
}

#[test]
fn a_directory_that_was_cut_is_not_used() {
    // Cut off by the program, or by another sequence.
    for cut in [&b"\x18"[..], b"\x1a", b"\x1b[0m", b"\x1b]0;t"] {
        assert_eq!(cwds(&[b"\x1b]7;file:///a", cut, b"\x07"].concat()), NONE, "{}", cut.escape_ascii());
    }
    // As long as it may be, and one byte longer.
    let long = |n: usize| [b"\x1b]7;file:///".as_slice(), &vec![b'a'; n], b"\x07"].concat();
    let most = OSC_MAX - 1 - b"7file:///".len();
    assert_eq!(fed(long(most).chunks(1)).cwds, [format!("/{}", "a".repeat(most))]);
    assert_eq!(fed(long(most + 1).chunks(1)).cwds, NONE);
    assert_eq!(fed(long(100_000).chunks(4096)).cwds, NONE);
    // As many fields as it may have, and one more.
    let fields = |n: usize| [b"\x1b]7;file:///".as_slice(), &b"x;".repeat(n), b"end\x07"].concat();
    assert_eq!(cwds(&fields(13)), [format!("/{}end", "x;".repeat(13))]);
    assert_eq!(cwds(&fields(14)), NONE);
    assert_eq!(cwds(&fields(40)), NONE);
}

#[test]
fn a_mark_that_was_cut_off_is_none() {
    for cut in [&b"\x18"[..], b"\x1a", b"\x1b[0m"] {
        let told = told(&[b"\x1b]133;C\x07o\x1b]133;D;0", cut].concat());
        assert_eq!(told.commands, [("running", None, String::new(), "o".to_string())], "{}", cut.escape_ascii());
    }
    // However long what follows its letter is.
    let long = [b"\x1b]133;C;k=".as_slice(), &[b'a'; 20_000], b"\x07o"].concat();
    assert_eq!(fed(long.chunks(4096)).commands, [("running", None, String::new(), "o".to_string())]);
}

#[test]
fn the_output_of_a_command_is_its_text() {
    assert_eq!(output(b"\x1b[31mhi\x1b[0m\r\n"), "hi\r\n");
    assert_eq!(output("日本語\r\n".as_bytes()), "日本語\r\n");
    // Of the control characters, the ends of lines and the tab.
    assert_eq!(output(b"a\x08\x0b\x0c\tb\x7f\r\n"), "a\tb\r\n");
    assert_eq!(output(b"a\x1b[3\r1mb"), "a\rb");
    assert_eq!(output("a\u{85}b\u{9b}c".as_bytes()), "abc");
    // What is not UTF-8 is replaced, but for a lone byte that is a control character.
    assert_eq!(output(b"a\xff\xe6\x97b"), "a\u{fffd}\u{fffd}b");
    assert_eq!(output(b"a\xe6\x97\x1b[0mb"), "a\u{fffd}b");
    assert_eq!(output(b"a\x9bb"), "ab");
    // An escape is read to its last byte.
    assert_eq!(output(b"a\x1b(Bb\x1b%Gc\x1b Fd\x1b#8e"), "abcde");
}

#[test]
fn a_character_cut_by_the_pieces_takes_nothing_with_it() {
    // (Every cut is tried by `told`. What follows the cut character within
    // three bytes is what vte alone would lose.)
    assert_eq!(rings("é\x07日".as_bytes()), 1);
    assert_eq!(output("éb日c𠮷éé\r\n".as_bytes()), "éb日c𠮷éé\r\n");
    assert_eq!(titles("é\x1b]0;é日\x07日".as_bytes()), ["é日"]);
    // In pieces of any size; and bytes that are no character's.
    let text = "aé日𠮷\u{301}ßb\r\n".repeat(9);
    let stream = [b"\x1b]133;C\x07".as_slice(), text.as_bytes(), b"\xe6\xf0\x9f\x98\xc3\x80\x80\x80\x80|"].concat();
    let whole = fed([stream.as_slice()].into_iter());
    for size in 1..=9 {
        assert_eq!(fed(stream.chunks(size)), whole, "in pieces of {size}");
    }
    assert!(whole.commands[0].3.starts_with(&text));
}

#[test]
fn the_cursor_put_somewhere_is_a_line_drawn_again() {
    let typed = |sequence: &[u8]| told(&[b"\x1b]133;B\x07old", sequence, b"new"].concat()).commands.pop().unwrap().2;
    assert_eq!(typed(b"\x1b[H"), "new");
    assert_eq!(typed(b"\x1b[3;4f"), "new");
    assert_eq!(typed(b"\x1b[C"), "oldnew");
    // (A sequence that is malformed says nothing.)
    assert_eq!(typed(b"\x1b[1?H"), "oldnew");
}

#[test]
fn a_shell_started_again_is_read_anew() {
    for open in [&b"\x1b"[..], b"\x1b[3", b"\x1b]0;old", b"\x1b]0;old\x1b", b"\x1bPq", b"\xe6\x97"] {
        let mut readers = Readers::default();
        readers.feed(open);
        readers.shell_restarted();
        assert_eq!(readers.feed(b"\\\x07"), Read { rang: true, ..Read::default() }, "{}", open.escape_ascii());
    }
    // Nor does a character the old shell left begun take the new one's.
    let mut readers = Readers::default();
    readers.feed(b"\xe6\x97");
    readers.shell_restarted();
    assert!(readers.begun.is_empty());
}

#[test]
fn a_long_piece_is_read_as_its_bytes_are() {
    // In pieces that a character, a sequence and a held OSC lie across.
    let mut stream = b"\x1b]133;B\x07x\r\n\x1b]133;C\x07".to_vec();
    for n in 0..PIECE {
        stream.extend_from_slice(if n % 3 == 0 { "日".as_bytes() } else { b"\x1b[1mab" });
        if n % 100 == 0 {
            stream.extend_from_slice(format!("\x1b]2;{n}\x1b\\").as_bytes());
        }
    }
    let bytes = fed(stream.chunks(1));
    let whole = fed([stream.as_slice()].into_iter());
    assert_eq!(whole.commands, bytes.commands);
    assert_eq!(whole.titles.last(), bytes.titles.last());
    // (A character that lies across takes nothing along with it either.)
    let across = [&vec![b'a'; PIECE - 1][..], "é\x07日".as_bytes()].concat();
    assert_eq!(fed([across.as_slice()].into_iter()).rang, 1);
}

#[test]
fn a_character_begun_behind_another_that_was_begun_holds_nothing_up() {
    // (Of two at the end of a piece only the last may still go on.)
    for stream in [&b"\xe6\x97\xe6"[..], b"\xe6\xe6\xe6", b"\xf0\x9f\x9a\xc3", b"\xc3\xe6\x97\xf0\x9f\x9a"] {
        assert_eq!(rings(&[stream, b"\x07"].concat()), 1, "{}", stream.escape_ascii());
        assert_eq!(output(&[stream, b"a"].concat()).chars().last(), Some('a'), "{}", stream.escape_ascii());
    }
}
