//! The cases `tests/terminal-state.test.js` made from the page's terminal
//! (how to make them anew: there).
use super::hold::{Held, Hold, Witness};
use super::*;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{env, fs};

const E: &str = "\x1b";

#[derive(Deserialize)]
#[serde(untagged)]
enum Step {
    Text(String),
    Hex { hex: String },
    Size(u16, u16),
}
#[derive(Deserialize)]
struct Case {
    #[serde(default)]
    name: String,
    #[serde(default)]
    seed: u64,
    size: (u16, u16),
    steps: Vec<Step>,
    #[serde(default)]
    split: bool,
    safe: Option<u64>,
    state: Option<serde_json::Value>,
    digest: Option<String>,
    /// For some fonts; the state is known only where they agree.
    #[serde(default)]
    digests: Vec<String>,
}
#[derive(Deserialize)]
struct Modes {
    dec: Vec<u32>,
    ansi: Vec<u32>,
}
#[derive(Deserialize)]
struct Cases {
    cases: Vec<Case>,
    doubted: Vec<Case>,
    random: Vec<Case>,
    sweep: String,
    modes: Modes,
}
fn cases() -> Cases {
    serde_json::from_str(include_str!("cases.json")).unwrap()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(hex: &str) -> Vec<u8> {
    let digits = hex.as_bytes().chunks(2);
    digits
        .map(|d| u8::from_str_radix(std::str::from_utf8(d).unwrap(), 16).unwrap())
        .collect()
}
fn digest(state: &State) -> String {
    hex(&state.digest())
}

impl Case {
    fn run(&self, piece: usize) -> Follower {
        let mut f = Follower::new(self.size.0, self.size.1);
        let feed = |f: &mut Follower, b: &[u8]| b.chunks(piece).for_each(|b| f.feed(b));
        for step in &self.steps {
            match step {
                Step::Text(s) => feed(&mut f, s.as_bytes()),
                Step::Hex { hex } => feed(&mut f, &unhex(hex)),
                Step::Size(cols, rows) => f.resize(*cols, *rows),
            }
        }
        f
    }
    /// Go on from the record of some place in the middle.
    fn resumes_like(&self, end: &State) -> bool {
        let half = self.steps.len() / 2;
        let part = |steps: std::ops::Range<usize>, f: &mut Follower| {
            for step in &self.steps[steps] {
                match step {
                    Step::Size(cols, rows) => f.resize(*cols, *rows),
                    Step::Text(s) => f.feed(s.as_bytes()),
                    Step::Hex { hex } => f.feed(&unhex(hex)),
                }
            }
        };
        let mut f = Follower::new(self.size.0, self.size.1);
        part(0..half, &mut f);
        let Ok((at, state)) = f.state() else {
            return false;
        };
        // What is open there is read again. (Not with another size after it:
        // the page takes that in the middle of the sequence.)
        let mut open = Vec::new();
        let mut n = 0;
        for step in &self.steps[..half] {
            let bytes = match step {
                Step::Size(..) => continue,
                Step::Text(s) => s.clone().into_bytes(),
                Step::Hex { hex } => unhex(hex),
            };
            for b in bytes {
                n += 1;
                if n > at {
                    open.push(b);
                }
            }
        }
        let sized = self.steps[half..].iter();
        if !open.is_empty() && sized.take(2).any(|s| matches!(s, Step::Size(..))) {
            return false;
        }
        let mut f = Follower::resume(&state, at).unwrap();
        f.feed(&open);
        part(half..self.steps.len(), &mut f);
        assert_eq!(f.state().map(|s| s.1).as_ref(), Ok(end), "{}", self.label());
        true
    }
    fn label(&self) -> String {
        format!("{} {}", self.name, self.seed)
    }
    /// The follower gives what the page's terminal gave.
    fn check(&self, f: &Follower) -> Result<Option<State>, String> {
        let state = f.state();
        if !self.digests.is_empty() {
            return match state {
                Err(_) => Ok(None),
                Ok((_, s)) if self.digests.iter().all(|d| *d == digest(&s)) => Ok(Some(s)),
                Ok(_) => Err("known, but not the same with every font".into()),
            };
        }
        let (safe, state) = state.map_err(|e| e.to_string())?;
        if Some(safe) != self.safe {
            return Err(format!("safe at {safe}, not at {:?}", self.safe));
        }
        if let Some(want) = &self.state {
            let got = serde_json::to_value(&state).unwrap();
            if got != *want {
                return Err(format!("got  {got}\nwant {want}"));
            }
            let read = State::decode(want.to_string().as_bytes()).map_err(|e| e.to_string())?;
            state.compare(&read).map_err(|d| format!("{d:?}"))?;
        }
        if self.digest.as_ref().is_some_and(|d| *d != digest(&state)) {
            return Err(format!("got {}", serde_json::to_string(&state).unwrap()));
        }
        Ok(Some(state))
    }
}

#[test]
fn the_cases_of_the_page() {
    let all = cases();
    let mut failed = Vec::new();
    for c in all.cases.iter().chain(&all.random).chain(&all.doubted) {
        for piece in [usize::MAX, 1, 7] {
            if let Err(e) = c.check(&c.run(piece)) {
                failed.push(format!("{} in pieces of {piece}: {e}", c.label()));
                break;
            }
        }
    }
    assert!(
        failed.is_empty(),
        "{} failed\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// The next host reads on from the record: the same as if it had read all.
#[test]
fn a_recorded_state_goes_on_like_the_terminal_it_is_of() {
    let all = cases();
    for c in all.cases.iter().chain(&all.random) {
        let Ok((at, state)) = c.run(usize::MAX).state() else {
            panic!("{}", c.label())
        };
        let bytes = state.encode().unwrap();
        let mut next = Follower::resume(&State::decode(&bytes).unwrap(), at).unwrap();
        assert_eq!(next.state(), Ok((at, state.clone())), "{}", c.label());
        // What the record leaves out must not count from here on.
        let mut whole = c.run(usize::MAX);
        whole.lost_nothing_but_the_open_sequence();
        for more in [
            "x\u{301}",
            "\x1b[2b",
            "\r\n\x1b[Kend",
            "\x1b8\x1b[?1048lx",
            "\x1b[?1049l$",
            "\x1b[2;2Hあ\x1b[J",
        ] {
            whole.feed(more.as_bytes());
            next.feed(more.as_bytes());
            assert_eq!(
                whole.state().unwrap().1,
                next.state().unwrap().1,
                "{} and {more:?}",
                c.label()
            );
        }
    }
}
impl Follower {
    fn lost_nothing_but_the_open_sequence(&mut self) {
        self.parsing = Parsing::Ground;
        self.utf8 = Utf8::default();
        self.at = self.safe;
    }
}

#[test]
fn a_sequence_may_be_cut_anywhere() {
    for c in cases().cases.iter().filter(|c| c.split) {
        let bytes = match &c.steps[..] {
            [Step::Text(s)] => s.clone().into_bytes(),
            [Step::Hex { hex }] => unhex(hex),
            _ => panic!("{}", c.name),
        };
        let whole = c.run(usize::MAX).state().unwrap();
        for cut in 0..=bytes.len() {
            let mut f = Follower::new(c.size.0, c.size.1);
            f.feed(&bytes[..cut]);
            // The restart: only the record is left, and the output from there.
            let (at, state) = f.state().unwrap();
            assert!(at <= cut as u64);
            let mut f = Follower::resume(&state, at).unwrap();
            f.feed(&bytes[at as usize..]);
            assert_eq!(f.state().unwrap(), whole, "{} cut at {cut}", c.name);
        }
    }
}

/// How a sequence ends, and how it is cut off (BT-009 FR-54): the inputs the
/// page and the server's other readers are held to (`tests/sequence_ends.rs`).
#[test]
fn a_sequence_ends_where_it_ends_on_the_page() {
    #[derive(Deserialize)]
    struct Ends {
        name: String,
        text: String,
        row: String,
    }
    let inputs: Vec<Ends> =
        serde_json::from_str(include_str!("../../../../tests/sequence-ends.json")).unwrap();
    assert!(inputs.len() >= 20);
    for Ends { name, text, row } in inputs {
        let mut shown = Follower::new(20, 3);
        shown.feed(row.as_bytes());
        let shown = serde_json::to_value(shown.state().unwrap().1).unwrap();
        for cut in 0..=text.len() {
            let mut f = Follower::new(20, 3);
            f.feed(&text.as_bytes()[..cut]);
            f.feed(&text.as_bytes()[cut..]);
            assert_eq!(f.safe(), text.len() as u64, "{name}: nothing is open");
            let state = serde_json::to_value(f.state().unwrap().1).unwrap();
            assert_eq!(state["main"], shown["main"], "{name}, cut at {cut}");
        }
    }
}

#[test]
fn every_final_byte_does_what_it_does_on_the_page() {
    let start =
        format!("abcdefgh漢字\r\n{E}[31;44msecond line\r\nthird{E}[2;9H{E}7{E}[2;5r{E}[3;4H");
    let mut all = Sha256::new();
    let mut add = |seq: String| {
        let mut f = Follower::new(20, 6);
        f.feed(format!("{start}{seq}Z").as_bytes());
        all.update(digest(&f.state().unwrap().1));
    };
    for prefix in ["", "?", ">", "<", "="] {
        for inter in ["", " ", "$", "!"] {
            for params in ["", "2", "3;2"] {
                for f in '\u{40}'..='\u{7e}' {
                    add(format!("{E}[{prefix}{params}{inter}{f}"));
                }
            }
        }
    }
    for f in ('\u{20}'..='\u{7e}').filter(|f| !"P]X^_[".contains(*f)) {
        add(format!("{E}{f}0"));
    }
    for c in ('\0'..'\u{20}').filter(|c| *c != '\u{1b}') {
        add(c.to_string());
    }
    assert_eq!(hex(&all.finalize()), cases().sweep);
}

/// The page checks the same list against every mode there is: one that it
/// begins to act on fails there until it is followed here.
#[test]
fn the_modes_that_are_followed_are_those_the_page_acts_on() {
    let on = format!("{E}[?1;6;66;1000;1002;1003;1004;1006;2004;2026h{E}[?25;7l{E}[4h{E}[?1048h{E}[?47h{E}[4;4Hx");
    let starts = [format!("ab{E}[2;5H"), on].map(|s| {
        let mut f = Follower::new(20, 6);
        f.feed(s.as_bytes());
        (f.state().unwrap().1, f)
    });
    let changes = |mode: String| {
        starts.iter().any(|(was, f)| {
            ['h', 'l'].iter().any(|set| {
                let mut f = f.clone();
                f.feed(format!("{E}[{mode}{set}").as_bytes());
                f.state().unwrap().1 != *was
            })
        })
    };
    let modes = cases().modes;
    let dec: Vec<u32> = (0..=9999).filter(|n| changes(format!("?{n}"))).collect();
    let ansi: Vec<u32> = (0..=100).filter(|n| changes(n.to_string())).collect();
    assert_eq!((dec, ansi), (modes.dec, modes.ansi));
}

#[test]
fn what_a_gap_leaves_unknown_only_a_reset_makes_known() {
    let mut f = Follower::new(20, 6);
    f.feed(b"abc\x1b[31");
    f.lost(1000);
    let gap = Err(Unknown {
        reason: Reason::OutputGap,
    });
    for more in ["text", "\x1b[H\x1b[2J", "\x1b[?1049h", "\x1b[!p"] {
        f.feed(more.as_bytes());
        assert_eq!(f.state(), gap);
    }
    f.resize(30, 5);
    assert_eq!(f.state(), gap);
    f.feed(b"\x1bcnew");
    let mut new = Follower::new(30, 5);
    new.feed(b"new");
    let (at, state) = f.state().unwrap();
    assert_eq!(at, f.read());
    assert_eq!(state, new.state().unwrap().1);
}

#[test]
fn images_the_font_decides_about_are_not_guessed() {
    let image = |rest: &str| {
        let mut f = Follower::new(20, 6);
        f.feed(format!("{E}]7373;bt;image;1;90;60;{rest}\x07").as_bytes());
        f
    };
    for certain in ["3;2;0;0", "50%;2;0;0", "3;50%;0;1", "99;99;0;0"] {
        assert!(image(certain).state().is_ok(), "{certain}");
    }
    for not in [
        "auto;auto;1;0",
        "3;2;1;0",
        "30px;2;0;0",
        "3;auto;0;1",
        "",
        "0;2;0;0",
    ] {
        let mut f = image(not);
        let unknown = Err(Unknown {
            reason: Reason::ImageSize,
        });
        assert_eq!(f.state(), unknown, "{not}");
        f.feed(b"\r\n$ ");
        assert_eq!(f.state(), unknown, "{not}");
        f.feed(b"\x1b[H\x1b[2J$ ");
        assert!(f.state().is_ok(), "{not}");
    }
}

#[test]
fn what_is_too_large_is_not_followed() {
    let too_large = Err(Unknown {
        reason: Reason::TooLarge,
    });
    let mut f = Follower::new(u16::MAX, u16::MAX);
    assert_eq!(f.state(), too_large);
    f.resize(80, 24);
    assert_eq!(f.state(), too_large);
    f.feed(b"\x1bc");
    assert!(f.state().is_ok());

    f.feed(format!("e{}", "\u{301}".repeat(100_000)).as_bytes());
    assert_eq!(f.state(), too_large);
    f.feed(b"\x1b[H\x1b[2J");
    assert!(f.state().is_ok());

    f.feed(format!("{E}[{}m", "1;".repeat(PARAMS_MAX)).as_bytes());
    assert_eq!(f.state(), too_large);

    // A reset does not make a terminal known that is still too large.
    let mut f = Follower::new(1000, 1000);
    f.feed(b"\x1bcabc");
    assert_eq!(f.state(), too_large);
    f.resize(20, 6);
    assert_eq!(f.state(), too_large);
    f.feed(b"\x1bcabc");
    assert_eq!(f.state().unwrap().1.size(), (20, 6));
    f.resize(u16::MAX, u16::MAX);
    f.resize(20, 6);
    assert_eq!(f.state(), too_large);

    // A few bytes that repeat a long link in the record of every cell.
    let link = format!("{E}]8;;https://a.example/{}\x07", "a".repeat(2000));
    let mut f = Follower::new(200, 50);
    f.feed(link.as_bytes());
    f.feed("\x1b[1mx\x1b[mx".repeat(5000).as_bytes());
    assert_eq!(f.state(), too_large);

    // A sequence without an end: nothing is taken, the place stays.
    let mut f = Follower::new(80, 24);
    f.feed(b"abc\x1b]0;");
    f.feed(&vec![b'x'; 1 << 20]);
    assert_eq!(f.safe(), 3);
    assert!(f.text.len() <= STRING_MAX);
}

/// Output that asks for whole screens all the time is given up until a
/// reset, and only for as long as it goes on.
#[test]
fn the_work_for_an_output_is_bounded() {
    for costly in [
        "\x1b[999999999b",
        "\x1b[44m\x1b[2J\x1b[m\x1b[2J",
        "\x1bc",
        "\x1b[99S",
        "\x1b#8",
    ] {
        let mut f = Follower::new(1000, 250);
        f.feed(b"x");
        f.credit = WORK_SAVED / 64; // (all of it takes a minute without optimization)
        let mut n = 0;
        while f.away.is_none() {
            f.feed(costly.as_bytes());
            n += 1;
            assert!(n < 1000, "{costly:?}");
        }
        let why = Reason::TooMuchWork;
        assert_eq!(f.state(), Err(Unknown { reason: why }), "{costly:?}");
        assert!(n > 2, "{costly:?}: {n}");
        // It costs nothing any more, and counts the output as before.
        f.feed(costly.repeat(1000).as_bytes());
        assert_eq!(f.read(), 1 + (n + 1000) * costly.len() as u64);
        f.feed(&vec![b' '; WORK_SAVED as usize / WORK_PER_BYTE as usize]);
        f.feed(b"\x1bcnew");
        let mut new = Follower::new(1000, 250);
        new.feed(b"new");
        assert_eq!(f.state().unwrap().1, new.state().unwrap().1);
    }
}

/// What is erased again and again on a large window that is mostly blank
/// (a line that shows progress) is no work.
#[test]
fn a_blank_screen_erased_again_is_cheap() {
    let mut f = Follower::new(300, 100);
    f.feed(b"\x1b[2J");
    let credit = f.credit;
    for i in 0..5_000 {
        f.feed(format!("\r\x1b[J{i}").as_bytes());
        f.feed(b"\x1b[2J");
    }
    assert!(f.credit >= credit.min(WORK_SAVED - 1000));
}

/// Nor is a very wide window a way around it, where a row is only looked at.
#[test]
fn a_very_wide_row_is_work_to_look_at() {
    let cols = u16::MAX;
    let long = "x".repeat(cols.into()) + " ";
    for costly in ["\r ", "\r\x1b[X", "\x1b[3g\r\t", "\x1b[3g\x1b[9;65535H\x1b[Z"] {
        let mut f = Follower::new(cols, 4);
        f.feed(long.as_bytes());
        f.credit = WORK_SAVED / 64;
        let mut n = 0;
        while f.away.is_none() {
            f.feed(costly.as_bytes());
            n += 1;
            assert!(n < 1000, "{costly:?}");
        }
    }
    // At the widths there are it costs less than the output brings in.
    let mut f = Follower::new(1000, 250);
    f.feed(("x".repeat(1000) + " ").as_bytes());
    f.credit = 1000;
    f.feed("\r \x1b[3g\r\t".repeat(100).as_bytes());
    assert!(f.state().is_ok());
}

/// The person's reset is followed at once, the program's when it can be.
#[test]
fn a_reset_by_the_person_needs_no_credit() {
    let given_up = || {
        let mut f = Follower::new(200, 50);
        f.leave(200, 50, Reason::TooMuchWork);
        f.credit = 0;
        f
    };
    let mut f = given_up();
    f.feed(b"\x1bc");
    assert!(f.state().is_err());
    assert!(f.restart());
    f.feed(b"\x1b[44m\x1b[2J\x1b[m\x1b[2J\x1b[H");
    f.feed(b"new");
    let mut new = Follower::new(200, 50);
    new.feed(b"new");
    let (at, state) = f.state().unwrap();
    assert_eq!((at, &state), (24, &new.state().unwrap().1));

    let mut f = given_up();
    f.feed(b"\x1b[3");
    assert!(!f.restart(), "in the middle of a sequence");
    f.feed(&[b'0'; 200]);
    f.feed(b"m\x1bc");
    assert!(f.state().is_ok(), "enough output since");
    assert!(!Follower::new(1000, 1000).restart());
}

/// The one difference a page may have, and no other.
#[test]
fn a_witness_leaves_out_what_is_the_historys() {
    let state = |s: &str| {
        let mut f = Follower::new(20, 5);
        f.feed(s.as_bytes());
        f.state().unwrap().1
    };
    let pair = |a: &State, b: &State| (a == b, Witness::of(0, a) == Witness::of(0, b));
    let long = "x".repeat(20 * 7);
    let again = state(&format!("{long}\x1b[1;1Hxx\x1b[H"));
    let once = state(&format!("{long}\x1b[H"));
    let of = |s: &State| serde_json::to_value(s).unwrap();
    assert_eq!(of(&again)["main"][0]["same"], 2);
    let with = |field: &dyn Fn(&mut serde_json::Value)| {
        let mut other = of(&once);
        field(&mut other);
        State::decode(other.to_string().as_bytes()).unwrap()
    };
    let same = with(&|s| s["main"][0]["same"] = 2.into());
    assert_eq!(pair(&once, &same), (false, true));
    let not = with(&|s| s["joined"] = false.into());
    assert_eq!(pair(&once, &not), (false, true));
    let below = with(&|s| s["main"][1]["same"] = 2.into());
    assert_eq!(pair(&once, &below), (false, false));
}

/// Marks for a character far from the cursor: found once.
#[test]
fn marks_are_cheap_wherever_their_character_is() {
    let mut f = Follower::new(1000, 250);
    f.feed(b"\x1b[?1049h\x1b[250;1000Hx\x1b[H\x1b[?47l");
    let credit = f.credit;
    f.feed("\u{301}".repeat(100_000).as_bytes());
    assert!(f.credit >= credit || f.credit > WORK_SAVED - 1_000_000);
    let mut f = Follower::new(1000, 250);
    f.feed(b"\x1b[?1049h\x1b[250;1000Hx\x1b[H");
    f.feed("\u{301}".repeat(100_000).as_bytes());
    assert_eq!(f.state().unwrap_err().reason, Reason::TooLarge);
    assert!(f.credit > WORK_SAVED - 1_000_000);
    // Another character: looked for again.
    f.feed(b"\x1bcy");
    f.feed("\u{301}".as_bytes());
    assert!(f.state().is_ok());
}

/// A mark for a character that is gone is dropped, without a search for it
/// each time.
#[test]
fn a_mark_without_its_character_is_cheap() {
    let mut f = Follower::new(1000, 250);
    f.feed(b"x\r\x1b[K");
    let credit = f.credit;
    f.feed("\u{301}".repeat(10_000).as_bytes());
    assert!(f.credit >= credit);
    assert!(f.state().is_ok());
}

#[test]
fn a_record_that_is_not_one_is_refused() {
    let mut f = Follower::new(10, 3);
    f.feed("ab\x1b[31mあ\x1b[?1049h\x1b[?1000hx".as_bytes());
    let good = f.state().unwrap().1.encode().unwrap();
    let text = String::from_utf8(good.clone()).unwrap();
    let why = |t: &str| State::decode(t.as_bytes()).unwrap_err().reason;
    let with = |from: &str, to: &str| {
        assert!(text.contains(from), "{from} in {text}");
        why(&text.replacen(from, to, 1))
    };
    assert!(State::decode(&good).is_ok());
    assert_eq!(
        with("\"version\":1", "\"version\":2"),
        Reason::UnknownVersion
    );
    assert_eq!(with("\"wrap\":", "\"warp\":1,\"wrap\":"), Reason::Unlisted);
    assert_eq!(with("\"kitty\":false", "\"kitty\":true"), Reason::Unlisted);
    assert_eq!(with("\"depth\":0", "\"depth\":1"), Reason::Unlisted);
    assert_eq!(with("[1000]", "[1005]"), Reason::Damaged);
    assert_eq!(why(""), Reason::Damaged);
    assert_eq!(why("{}"), Reason::Damaged);
    assert_eq!(why(&text[..text.len() / 2]), Reason::Damaged);
    assert_eq!(why(&" ".repeat(STATE_MAX + 1)), Reason::TooLarge);
    for (from, to) in [
        ("\"cols\":10", "\"cols\":4294967295"),
        ("\"cols\":10", "\"cols\":1"),
        ("\"rows\":3", "\"rows\":60000"),
        ("\"region\":[0,2]", "\"region\":[2,1]"),
        ("\"region\":[0,2]", "\"region\":[0,3]"),
        ("\"x\":1,", "\"x\":10,"),
        ("\"shape\":1", "\"shape\":0"),
        ("\"at\":[1,0,0]", "\"at\":[2,0,0]"),
        ("\"at\":[1,0,0]", "\"at\":[1,0,99]"),
        ("\"at\":[1,0,0]", "\"at\":[1,0,5]"),
        ("[\"ab\"]", "[\"a\u{1b}b\"]"),
        ("[\"ab\"]", "[\"\u{301}ab\"]"),
        ("[\"ab\"]", "[\"\"]"),
        ("[\"ab\"]", "[]"),
        ("[\"ab\"]", "[\"abcdefghijk\"]"),
        ("[\"ab\"]", "[\"ab\",\"1;0\"]"),
        ("[\"ab\"]", "[\"ab\",\"\",\"javascript:1\"]"),
        ("[\"ab\"]", "[\"ab\"],[\"c\"]"),
        ("[\"ab\"]", "[\"ab  \"]"),
    ] {
        let t = text.replacen(from, to, 1);
        assert_ne!(t, text, "{from}");
        if to == "[\"ab  \"]" {
            // Blanks between two runs are text.
            assert!(State::decode(t.as_bytes()).is_ok());
            continue;
        }
        assert_eq!(why(&t), Reason::Damaged, "{from} to {to}");
    }
    // Any byte changed: refused or another state, never a panic.
    for i in 0..good.len() {
        for b in [b'0', b'9', b'"', b',', b']', b'}', 0xff] {
            let mut bad = good.clone();
            bad[i] = b;
            if let Ok(s) = State::decode(&bad) {
                assert_eq!(State::decode(&s.encode().unwrap()), Ok(s));
            }
        }
    }
}

#[test]
fn a_state_file_that_was_damaged_anywhere_is_refused() {
    let dir = std::env::temp_dir().join(format!("bt-state-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let key = file::Key { birth: [7; 16], raw: 40, out: 38 };
    let mut f = Follower::new(10, 3);
    f.feed(b"ab\x1b[31mc");
    let steps = vec![file::Step { at: 3, what: file::What::Size(10, 3) }];
    let about = file::About { first: (9, 3), size: (10, 3), steps, title: "name".into() };
    let mut terminal = file::Terminal { state: Ok(f.state().unwrap()), about };
    let path = dir.join(format!("{}.40-38.state", uuid::Uuid::from_bytes(key.birth)));
    for reason in [None, Some(Reason::ImageSize)] {
        if let Some(reason) = reason {
            terminal.state = Err(reason);
        }
        file::write(&dir, key, &terminal).unwrap();
        assert_eq!(file::read(&dir, key).as_ref(), Ok(&terminal));
        let good = std::fs::read(&path).unwrap();
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1;
            std::fs::write(&path, &bad).unwrap();
            let read = file::read(&dir, key);
            assert!(read.is_err(), "{i}: {}", String::from_utf8_lossy(&bad));
        }
        for cut in [0, 1, good.len() / 2, good.len() - 1] {
            std::fs::write(&path, &good[..cut]).unwrap();
            assert_eq!(file::read(&dir, key), Err(Reason::Damaged));
        }
    }
    // Sealed, but not to be used: a page would run out of memory.
    terminal.about.first = (65535, 65535);
    file::write(&dir, key, &terminal).unwrap();
    assert_eq!(file::read(&dir, key), Err(Reason::Damaged));
    // (What a list shows has no control characters.)
    (terminal.about.first, terminal.about.title) = ((9, 3), "na\u{1b}me\u{7}".into());
    file::write(&dir, key, &terminal).unwrap();
    assert_eq!(file::read(&dir, key).unwrap().about.title, "name");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_comparison_names_the_first_difference() {
    let state = |s: &str| {
        let mut f = Follower::new(20, 6);
        f.feed(s.as_bytes());
        f.state().unwrap().1
    };
    let base = state("");
    assert_eq!(base.compare(&base), Ok(()));
    for (s, item, what) in [
        ("\x1b[41m\x1b[J\x1b[0m", Item::Screen, "main"),
        ("\x1b[?1049h", Item::Screen, "active-screen"),
        ("\x1b[2;2H", Item::Screen, "cursor"),
        ("\x1b7", Item::Screen, "saved-cursor"),
        ("\x1b[3 q", Item::Screen, "cursor-look"),
        ("\x1b[2;5r\x1b[H", Item::TextAndMovement, "region"),
        ("\x1b[4h", Item::TextAndMovement, "insert"),
        ("\x1b[?7l", Item::TextAndMovement, "wrap"),
        ("\x1bH\x1b[3g", Item::TextAndMovement, "tabs"),
        ("\x1b[?6h", Item::TextAndMovement, "attributes"),
        ("\x0e", Item::TextAndMovement, "attributes"),
        ("\x1b[?2026h", Item::DisplayAndInput, "sync"),
        ("\x1b[?1h", Item::DisplayAndInput, "cursor-keys"),
        ("\x1b=", Item::DisplayAndInput, "keypad"),
        ("\x1b[?1004h", Item::DisplayAndInput, "focus"),
        ("\x1b[?1006h", Item::DisplayAndInput, "mouse"),
        ("\x1b[?2004h", Item::DisplayAndInput, "paste"),
    ] {
        assert_eq!(
            state(s).compare(&base),
            Err(Difference { item, what }),
            "{s:?}"
        );
    }
    let kept = "\x1b[?47h\x1b]7373;bt;keep-screen\x07";
    let what = |a: &State, b: &State| a.compare(b).unwrap_err().what;
    assert_eq!(what(&state(kept), &state("\x1b[?47h")), "keep-screen");
    // The same screen, after a row that goes on in it and after one that
    // does not. A page may differ in that; it holds no input.
    let end = "\x1b[?47h\x1b[?47l";
    let long = state(&format!("{}{end}", "x".repeat(20 * 7)));
    let mut short = serde_json::to_value(&long).unwrap();
    assert_eq!(short["joined"], true);
    short["joined"] = false.into();
    let short = State::decode(short.to_string().as_bytes()).unwrap();
    assert_eq!(what(&long, &short), "history-joined");
    assert_ne!(long.digest(), short.digest());
    assert_eq!(Witness::of(0, &long), Witness::of(0, &short));

    let mut keys = serde_json::to_value(&base).unwrap();
    keys["keys"]["flags"] = 1.into();
    let keys: State = serde_json::from_value(keys).unwrap();
    assert_eq!(keys.compare(&base).unwrap_err().item, Item::ExtendedKeys);
    // The screen looks the same, the modes are not: only the record tells.
    let modes = format!("{E}[?1;1002;1006;2004h");
    let frame = "\x1b[H\x1b[2Jframe";
    assert_eq!(
        state(&format!("{modes}{frame}"))
            .compare(&state(frame))
            .unwrap_err()
            .item,
        Item::DisplayAndInput
    );
}

#[test]
fn input_is_held_until_the_state_is_proven() {
    let mut f = Follower::new(20, 6);
    f.feed(b"abc");
    let (at, state) = f.state().unwrap();
    let ours = Witness::of(at, &state);
    let other = Witness { at: at + 1, ..ours };

    // The restore: proven at once, or held.
    let mut h = Hold::new(Reason::OutputGap);
    assert_eq!(h.why(), Some(Held::Unknown(Reason::OutputGap)));
    let before = h.case();
    assert!(!h.known(before, ours, other, || true));
    assert_eq!(h.why(), Some(Held::Mismatch));
    assert!(
        !h.known(before, ours, ours, || true),
        "that was for another hold"
    );
    let now = h.case();
    assert!(h.known(now, ours, ours, || true));
    assert!(!h.known(now, ours, ours, || true));
    assert_eq!(h.why(), None);
    assert_eq!(Hold::none().why(), None);

    // Another reason to hold ends a reset, and so does another seat's.
    let mut other_seat = Hold::new(Reason::OutputGap);
    let theirs = other_seat.reset(|| true).unwrap();
    let t = h.reset(|| true).unwrap();
    assert!(!h.confirm(theirs, ours, ours, || true));
    assert_eq!(h.why(), Some(Held::Resetting));
    h.hold(Held::Unknown(Reason::OutputGap));
    assert!(!h.confirm(t, ours, ours, || true));
    assert_eq!(h.why(), Some(Held::Unknown(Reason::OutputGap)));

    // A reset: one ticket, one confirmation.
    let first = h.reset(|| true).unwrap();
    let second = h.reset(|| true).unwrap();
    assert_eq!(h.why(), Some(Held::Resetting));
    assert!(
        !h.known(h.case(), ours, ours, || true),
        "only its ticket ends a reset"
    );
    assert!(!h.confirm(first, ours, ours, || true));
    assert_eq!(h.why(), Some(Held::Resetting));
    assert!(h.confirm(second, ours, ours, || true));
    assert_eq!(h.why(), None);

    // It fails: what is left is the restart, or another try.
    let t = h.reset(|| true).unwrap();
    assert!(!h.confirm(t, ours, other, || true));
    assert_eq!(h.why(), Some(Held::RestartNeeded));
    let t = h.reset(|| true).unwrap();
    h.failed(t);
    assert_eq!(h.why(), Some(Held::RestartNeeded));

    // The seat is another's, or another one, at any of the three moments.
    assert_eq!(h.reset(|| false), None);
    assert_eq!(h.why(), Some(Held::Refused));
    let t = h.reset(|| true).unwrap();
    assert!(!h.confirm(t, ours, ours, || false));
    assert_eq!(h.why(), Some(Held::Refused));
    assert!(
        !h.known(h.case(), ours, ours, || true),
        "a known state does not settle that"
    );
    let t = h.reset(|| true).unwrap();
    assert!(h.confirm(t, ours, ours, || true));
    assert_eq!(Held::Unknown(Reason::ImageSize).id(), "image-size");
}

/// More of the page's random output than is kept here; see the page's test.
#[test]
fn more_random_output() {
    let Some(dir) = env::var_os("BT_FUZZ_CASES") else {
        return;
    };
    let (mut good, mut unknown, mut bad, mut resumed) = (0, 0, 0, 0);
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("cases-") {
            continue;
        }
        for l in fs::read_to_string(&path).unwrap().lines() {
            let c: Case = serde_json::from_str(l).unwrap();
            let piece = if c.seed.is_multiple_of(2) {
                usize::MAX
            } else {
                3
            };
            match c.check(&c.run(piece)) {
                Ok(None) => unknown += 1,
                Ok(Some(state)) => {
                    good += 1;
                    assert_eq!(State::decode(&state.encode().unwrap()), Ok(state.clone()));
                    resumed += u32::from(c.resumes_like(&state));
                }
                Err(e) => {
                    bad += 1;
                    if bad <= 5 {
                        println!("{}\n{l}\n{e}\n", c.label());
                    }
                }
            }
        }
    }
    println!("{good} the same, {unknown} unknown, {bad} different; {resumed} resumed half-way");
    assert_eq!(bad, 0);
}

/// `cargo test --release --lib terminal::tests::speed -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn speed_and_size() {
    let mut color = 0u32;
    let mut full = |cols: usize, rows: usize| {
        let mut s = String::from("\x1b[H");
        for y in 0..rows {
            s += &format!("\x1b[{};1H", y + 1);
            for _ in 0..cols {
                color = color.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let c = color >> 8;
                s += &format!(
                    "\x1b[1;38;2;{};{};{};48;2;{};{};{}mx",
                    c & 255,
                    c >> 8 & 255,
                    c >> 16 & 255,
                    c >> 3 & 255,
                    c >> 11 & 255,
                    c >> 5 & 255
                );
            }
        }
        s
    };
    let plain = "The quick brown fox jumps over the lazy dog, 1234567890.\r\n".repeat(20_000);
    let agent = "\x1b[?2026h\r\x1b[2A\x1b[2K\x1b[2m· thinking… (12s)\x1b[22m\r\n\x1b[2K\x1b[7m \x1b[27m\r\n\x1b[?2026l"
        .repeat(10_000);
    let japanese = "日本語の文章が続きます。あいうえお\r\n".repeat(20_000);
    let colors = full(200, 50).repeat(4);
    for (name, s) in [
        ("plain", &plain),
        ("agent", &agent),
        ("japanese", &japanese),
        ("a colour for every cell", &colors),
    ] {
        for (cols, rows) in [(80, 24), (200, 50)] {
            let mut f = Follower::new(cols, rows);
            let t = std::time::Instant::now();
            let mut n = 0;
            while t.elapsed().as_millis() < 500 {
                f.feed(s.as_bytes());
                n += s.len();
            }
            let rate = n as f64 / t.elapsed().as_secs_f64() / 1e6;
            println!("{name}, {cols}x{rows}: {rate:.0} MB/s");
        }
    }
    // What the output can cost at the worst: from the start, and later on.
    for costly in [
        "\x1b[999999999b",
        "\x1b[44m\x1b[2J\x1b[m\x1b[2J",
        "\x1bc",
        "\x1b[99S",
        "\n",
        "\x1b[@",
        "\r ",
        "\r\x1b[X",
        "\x1b[3g\r\t",
    ] {
        for (cols, rows) in [(200, 50), (1000, 250), (2, 65535), (65535, 4)] {
            let s = costly.repeat((1 << 20) / costly.len());
            let mut f = Follower::new(cols, rows);
            // (The second row goes on from the first one, and is blank.)
            f.feed(("x".repeat(cols.into()) + " ").as_bytes());
            let mut took = [0; 3].map(|_| {
                let t = std::time::Instant::now();
                f.feed(s.as_bytes());
                t.elapsed().as_millis()
            });
            took[1] = took[1].max(took[2]);
            let given_up = f.away.is_some();
            println!(
                "{costly:?} at {cols}x{rows}: first MiB {} ms, then {} ms, given up {given_up}",
                took[0], took[1]
            );
        }
    }
    for (cols, rows) in [(80, 24), (200, 50)] {
        let mut f = Follower::new(cols, rows);
        let size = |f: &Follower| {
            let t = std::time::Instant::now();
            let n = f.state().unwrap().1.encode().unwrap().len();
            (n, t.elapsed())
        };
        let empty = size(&f).0;
        f.feed(plain.as_bytes());
        let text = size(&f).0;
        f.feed(full(cols.into(), rows.into()).as_bytes());
        let (worst, took) = size(&f);
        println!("{cols}x{rows}: {empty} bytes empty, {text} plain text, {worst} a colour for every cell ({took:?})");
    }
}

/// Many resets at the end of what is read again cost no more than they do on
/// the smallest screen: the next one makes the terminal known.
#[test]
fn what_follows_much_that_is_read_again_can_still_become_known() {
    let recent = b"\x1bc".repeat(32 * 1024);
    let end = recent.len() as u64;
    let mut f = Follower::unknown_after(500, 170, &recent, end, Reason::OutputGap);
    assert_eq!(f.state().unwrap_err().reason, Reason::OutputGap);
    f.feed(b"\x1bc");
    assert!(f.state().is_ok(), "{:?}", f.state().unwrap_err().reason);
}
