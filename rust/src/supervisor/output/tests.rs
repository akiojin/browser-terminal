use super::*;
use crate::supervisor::replay::TAIL;
use base64::{engine::general_purpose::STANDARD, Engine};

const BIRTH: Birth = [7; 16];
const AFTER: u64 = 1 << 42;

fn output(limit: usize) -> Output {
    Output::new(BIRTH, AFTER, limit)
}

fn png() -> &'static [u8] {
    include_bytes!("../../../../assets/tray-icon.png")
}

fn osc() -> Vec<u8> {
    format!("\x1b]1337;File=inline=1:{}\x07", STANDARD.encode(png())).into_bytes()
}

/// A host: its history, and the record it writes after the history. Only
/// what is in here survives it.
#[derive(Clone)]
struct Host {
    /// Without what the holder puts after a loss.
    history: Vec<u8>,
    record: Point,
    lost: u64,
}
impl Host {
    fn new() -> Self {
        Self {
            history: vec![],
            record: Point::origin(BIRTH, AFTER),
            lost: 0,
        }
    }
    fn save(&mut self, chunk: &Chunk) {
        chunk
            .after
            .verify_append(&self.record, &chunk.bytes, &chunk.proof)
            .unwrap();
        self.history.extend(program(chunk));
        self.lost += chunk.loss.map_or(0, |l| l.resume - l.from);
        self.record = chunk.after.clone();
    }
    /// What a new process does with the record it finds.
    fn attach(&self, o: &mut Output) {
        let witness = o.witness(self.record.raw, self.record.out).unwrap();
        assert_eq!(witness, self.record.witness());
        assert!(o.attach(Some(self.record.clone())));
    }
    fn drain(&mut self, o: &mut Output, max: usize) {
        while let Some(chunk) = o.next(max) {
            self.save(&chunk);
            assert!(o.saved(chunk.after.raw, chunk.after.out));
        }
    }
}

/// What the program wrote of it.
fn program(chunk: &Chunk) -> &[u8] {
    match chunk.loss {
        Some(_) => chunk.bytes.strip_prefix(CLOSED).unwrap(),
        None => &chunk.bytes,
    }
}

#[test]
fn chunks_follow_each_other_and_only_a_save_releases_them() {
    let mut o = output(100);
    o.push(b"one ");
    let one = o.next(CHUNK).unwrap();
    o.push(b"two ");
    let two = o.next(CHUNK).unwrap();
    assert_eq!(
        (&one.bytes[..], &two.bytes[..]),
        (&b"one "[..], &b"two "[..])
    );
    assert!(o.next(CHUNK).is_none());
    assert_eq!(o.kept(), 8);
    // Not an end of a chunk, another count, and a boundary not given yet.
    o.push(b"three");
    for (raw, out) in [(3, 3), (4, 5), (13, 13)] {
        assert!(!o.saved(raw, out));
        assert!(o.witness(raw, out).is_none());
    }
    assert_eq!(o.kept(), 13);
    assert!(o.saved(4, 4) && o.saved(4, 4));
    assert_eq!(o.kept(), 9);
    assert!(o.saved(8, 8));
    assert!(!o.saved(4, 4), "an older notice moved the position back");
    assert_eq!(o.kept(), 5);
    assert_eq!(o.next(CHUNK).unwrap().bytes, b"three");
    assert_eq!(o.lost(), 0);
}

#[test]
fn an_image_split_by_a_change_of_hosts_becomes_one_reference() {
    let osc = osc();
    for cut in [1, 5, 14, osc.len() / 2, osc.len() - 1] {
        let mut o = output(MEMORY);
        let mut host = Host::new();
        o.push(b"before");
        host.drain(&mut o, CHUNK);
        o.push(&osc[..cut]);
        assert!(o.next(CHUNK).is_none(), "a part of an image was given");
        // The host is gone. The rest arrives, and then a new one.
        o.push(&osc[cut..]);
        o.push(b"after");
        host.attach(&mut o);
        host.drain(&mut o, CHUNK);
        let text = String::from_utf8(host.history.clone()).unwrap();
        let reference = format!("\x1b]7373;bt;image;{};", AFTER + 1);
        assert!(text.starts_with(&format!("before{reference}")), "{text:?}");
        assert!(text.ends_with("\x07after"));
        assert_eq!(text.matches("7373").count(), 1);
        assert_eq!(host.record.last_id, AFTER + 1);
        assert_eq!(host.record.raw, (11 + osc.len()) as u64);
        assert_eq!(*o.image(AFTER + 1).unwrap().bytes, png());
    }
}

#[test]
fn a_host_lost_at_any_step_is_followed_without_a_gap_or_a_repeat() {
    // 0: given, not written. 1: history and record written, no notice.
    // 2: the notice arrived, its answer did not.
    for lost_at in 0..3 {
        let mut o = output(MEMORY);
        let mut host = Host::new();
        let mut all = vec![];
        for round in 0..20u8 {
            let bytes = vec![b'a' + round; 3000 * (round as usize + 1)];
            all.extend(&bytes);
            o.push(&bytes);
            // Two chunks are under way when it dies.
            let first = o.next(2000).unwrap();
            o.push(&[b'A' + round]);
            all.push(b'A' + round);
            let _ = o.next(2000);
            if lost_at > 0 {
                host.save(&first);
            }
            if lost_at > 1 {
                assert!(o.saved(first.after.raw, first.after.out));
            }
            host.attach(&mut o);
        }
        host.drain(&mut o, 5000);
        assert!(host.history == all, "lost at {lost_at}");
        assert_eq!((host.lost, o.lost(), o.kept()), (0, 0, 0));
    }
}

#[test]
fn a_record_that_the_holder_cannot_prove_is_no_place_to_go_on() {
    let mut o = output(MEMORY);
    let mut host = Host::new();
    o.push(b"saved");
    host.drain(&mut o, CHUNK);
    o.push(b"more");
    let more = o.next(CHUNK).unwrap();
    // The same counts over another text, another start of the PTY, a
    // boundary nobody was given, and the beginning, which is released.
    let origin = Point::origin(BIRTH, AFTER);
    let other = origin.append(5, AFTER, b"SAVED");
    let reborn = Point::origin([8; 16], AFTER).append(5, AFTER, b"saved");
    let ahead = host.record.append(8, AFTER, b"mor");
    for bad in [Some(other), Some(reborn), Some(ahead), Some(origin), None] {
        assert!(!o.attach(bad));
    }
    // A refusal changes nothing.
    assert!(o.next(CHUNK).is_none());
    assert!(o.attach(Some(host.record.clone())));
    assert_eq!(o.next(CHUNK).unwrap().bytes, b"more");
    assert!(o.saved(more.after.raw, more.after.out));
}

#[test]
fn the_limit_is_exact_and_what_was_lost_is_counted_once() {
    for (extra, gone) in [(0, 0), (1, 1), (500, 500)] {
        let mut o = output(1000);
        o.push(&[b'x'; 999]);
        assert_eq!((o.kept(), o.lost()), (999, 0));
        o.push(b"x");
        assert_eq!((o.kept(), o.lost()), (1000, 0));
        o.push(&vec![b'y'; extra]);
        assert_eq!((o.kept(), o.lost()), (1000, gone));
        assert_eq!(o.notice().map(|n| n.evicted_to), (gone > 0).then_some(gone));
        let mut host = Host::new();
        host.drain(&mut o, CHUNK);
        assert_eq!(host.history.len(), 1000);
        assert_eq!((host.lost, o.lost()), (gone, gone));
        assert_eq!(host.record.raw, 1000 + extra as u64);
        let closed = if gone > 0 { CLOSED.len() } else { 0 };
        assert_eq!(host.record.out as usize, 1000 + closed);
        // Saved room can be used again, and nothing more was lost.
        o.push(&[b'z'; 1000]);
        host.drain(&mut o, CHUNK);
        assert_eq!((host.history.len(), o.lost()), (2000, gone));
    }
}

#[test]
fn more_than_the_limit_at_once_is_read_to_the_end() {
    let mut o = output(1000);
    o.push(&[b'x'; 64 * 1024]);
    assert_eq!((o.kept(), o.lost()), (1000, 64 * 1024 - 1000));
}

#[test]
fn what_a_host_already_has_is_not_lost_when_the_holder_drops_it() {
    let mut o = output(10);
    o.push(b"0123456789");
    let first = o.next(CHUNK).unwrap();
    o.push(b"abcdefghij");
    assert_eq!((o.lost(), o.notice()), (0, None));
    let mut host = Host::new();
    let old = host.clone();
    host.save(&first);
    assert!(o.saved(10, 10));
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"0123456789abcdefghij");
    assert_eq!(o.lost(), 0);
    // Had that host died before its save, it would have been.
    let mut o = output(10);
    o.push(b"0123456789");
    o.next(CHUNK).unwrap();
    o.push(b"abcdefghij");
    let mut next = old;
    next.attach(&mut o);
    assert_eq!(o.lost(), 10);
    next.drain(&mut o, CHUNK);
    assert_eq!(
        (next.history.as_slice(), next.lost),
        (&b"abcdefghij"[..], 10)
    );
}

#[test]
fn after_a_loss_the_output_goes_on_at_a_whole_character_or_sequence() {
    for (cut, rest) in [
        (&b"\x1b[38;5;"[..], &b"45m"[..]),
        (b"\x1b]0;tit", b"le\x07"),
        (&"\u{5f69}".as_bytes()[..1], &"\u{5f69}".as_bytes()[1..]),
        (b"\x1b]7373;bt;image;2", b"2;256;256\x07"),
    ] {
        let mut o = output(rest.len() + 4);
        o.push(&[cut, rest].concat());
        o.push(b"safe");
        let mut host = Host::new();
        host.drain(&mut o, CHUNK);
        assert_eq!(host.history, b"safe");
        assert_eq!(host.lost as usize, cut.len() + rest.len());
        // Lost in the middle of it: said at once, resumed when it ends.
        let mut o = output(rest.len());
        o.push(&[&[b'x'; 40][..], cut, &rest[..1]].concat());
        let n = o.notice().unwrap();
        assert_eq!(n.evicted_to as usize, 40 + cut.len() + 1 - rest.len());
        o.push(&[&rest[1..], &vec![b's'; rest.len()][..]].concat());
        let mut host = Host::new();
        host.drain(&mut o, CHUNK);
        assert_eq!(host.history, vec![b's'; rest.len()]);
    }
}

#[test]
fn an_unfinished_sequence_holds_back_the_chunk_but_not_the_reader() {
    let mut o = output(100);
    o.push(b"text\x1b]52;c;");
    assert!(o.next(CHUNK).is_none());
    o.push(&[b'A'; 300]);
    let n = o.notice().unwrap();
    assert_eq!((n.from, n.resume), (0, None));
    assert!(o.next(CHUNK).is_none());
    o.push(b"\x07ok");
    let mut host = Host::new();
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"ok");
    // The seat ended inside an image: its last words are given, and what
    // was no image is not.
    o.push(b"bye\x1b]1337;File=inline=1:AAAA");
    assert!(o.next(CHUNK).is_none());
    o.finish();
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"okbye");
    assert_eq!(host.record.raw, o.raw);
}

#[test]
fn a_control_string_without_an_end_does_not_keep_the_output_for_ever() {
    // The program ended in it. After it there is nothing to go on with.
    for open in [&b"\x1bP"[..], b"\x1b]52;c;", b"\x1b_"] {
        let mut o = output(1000);
        o.push(b"before");
        let mut host = Host::new();
        host.drain(&mut o, CHUNK);
        o.push(open);
        o.push(&[b'q'; 5000]);
        assert!(o.next(CHUNK).is_none() && !o.over());
        o.finish();
        assert!(!o.over(), "over before the loss was told");
        host.drain(&mut o, CHUNK);
        assert!(o.over() && o.notice().is_none());
        assert_eq!(host.history, b"before");
        assert_eq!(host.lost as usize, open.len() + 5000);
        assert_eq!((o.lost(), host.record.raw), (host.lost, o.raw));
        // Another host is told the same.
        host.attach(&mut o);
        assert!(o.over());
    }
    // It goes on, for longer than an image can be.
    let mut o = output(100_000);
    let mut host = Host::new();
    o.push(b"\x1bP");
    let block = [b'q'; 64 * 1024];
    let mut n = 2;
    while n <= crate::scrollback::cut::STRING_MAX + 2 * block.len() {
        o.push(&block);
        n += block.len();
    }
    o.push(b"after");
    host.drain(&mut o, CHUNK);
    assert!(host.history.ends_with(b"after"));
    assert_eq!(host.history.len() + host.lost as usize, n + 5);
    assert!(host.lost as usize >= crate::scrollback::cut::STRING_MAX);
}

#[test]
fn the_search_for_a_place_after_a_loss_follows_the_output_once() {
    let mut o = output(MEMORY);
    o.push(b"\x1bP");
    o.push(&vec![b'q'; MEMORY]);
    assert_eq!(o.notice().unwrap().resume, None);
    let at = o.seek.at;
    for _ in 0..1000 {
        o.push(b"q");
        assert!(o.next(CHUNK).is_none());
        assert_eq!(o.seek.at, o.end());
    }
    assert_eq!(o.seek.at, at + 1000);
}

#[test]
fn what_was_cut_off_by_a_loss_does_not_swallow_what_follows() {
    for cut in [&b"\x1b[38;5;1"[..], b"\x1b(", b"\xe5\xbd", b"\x1b[?"] {
        let mut o = output(20);
        o.push(b"text");
        o.push(cut);
        let first = o.next(CHUNK).unwrap();
        o.push(&[b'x'; 40]);
        o.push(b"ABC");
        let next = o.next(CHUNK).unwrap();
        assert!(first.bytes.ends_with(cut) && next.loss.is_some());
        let mut head = Head::default();
        head.consume(first.bytes.iter().chain(CLOSED).copied());
        assert!(head.complete() && next.bytes.starts_with(CLOSED));
        assert!(next.bytes.ends_with(b"ABC"));
    }
}

#[test]
fn chunks_keep_to_the_size_asked_for_except_inside_one_sequence() {
    let mut o = output(MEMORY);
    let mut all = vec![];
    for i in 0..200u32 {
        let line = format!("{i}\r\n").repeat(1000);
        all.extend(line.as_bytes());
        o.push(line.as_bytes());
    }
    let long = [b"\x1b]52;c;".as_slice(), &[b'A'; 400_000], b"\x07"].concat();
    all.extend(&long);
    o.push(&long);
    let mut host = Host::new();
    let mut longest = 0;
    while let Some(chunk) = o.next(CHUNK) {
        if chunk.bytes.len() > CHUNK {
            assert!(chunk.bytes.ends_with(b"\x07"));
            longest = longest.max(chunk.bytes.len());
        }
        host.save(&chunk);
        assert!(o.saved(chunk.after.raw, chunk.after.out));
    }
    assert!(host.history == all);
    assert!(longest >= 400_000);
    assert!(host.record.tail.len() == TAIL && all.ends_with(&host.record.tail));
}

#[test]
fn without_a_save_the_next_host_gets_what_memory_still_holds() {
    let mut o = output(20_000);
    let mut all: Vec<u8> = vec![];
    for i in 0..GIVEN + 100 {
        let line = format!("{i:07}\r\n");
        all.extend(line.as_bytes());
        o.push(line.as_bytes());
        assert_eq!(o.next(CHUNK).unwrap().bytes, line.as_bytes());
        assert!(o.given.len() <= GIVEN + 1);
    }
    let mut host = Host::new();
    assert!(o.attach(None));
    while let Some(chunk) = o.next(CHUNK) {
        host.save(&chunk);
    }
    let lost = all.len() - 20_000;
    assert_eq!(host.lost as usize, lost);
    assert!(host.history == all[lost..]);
}

/// Any mix of output, chunks, saves, lost answers and lost hosts: what the
/// history holds is the output, less exactly what was reported as lost.
#[test]
fn random_failures_never_lose_or_repeat_a_byte_silently() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..200 {
        let mut o = output(700);
        let mut host = Host::new();
        // Text without sequences: `at` is `raw`, and each byte tells where
        // it was written.
        let mut written = vec![];
        let mut kept = vec![];
        let mut under_way: VecDeque<Chunk> = VecDeque::new();
        let mut from = 0;
        let mut place = VecDeque::new();
        for _ in 0..300 {
            match random(7) {
                0..=2 => {
                    let bytes: Vec<u8> =
                        (0..random(200)).map(|_| b'0' + random(75) as u8).collect();
                    written.extend(&bytes);
                    o.push(&bytes);
                }
                3 | 4 => {
                    if let Some(chunk) = o.next(random(300) as usize) {
                        let start = chunk.loss.map_or(from, |l| {
                            assert_eq!((l.from, l.evicted_to), (from, l.resume));
                            l.resume
                        });
                        from = start + program(&chunk).len() as u64;
                        place.push_back(start as usize..from as usize);
                        under_way.push_back(chunk);
                    }
                }
                5 => {
                    if let Some(chunk) = under_way.pop_front() {
                        host.save(&chunk);
                        kept.push(place.pop_front().unwrap());
                        if random(4) > 0 {
                            assert!(o.saved(chunk.after.raw, chunk.after.out));
                        }
                    }
                }
                _ => {
                    under_way.clear();
                    place.clear();
                    from = host.record.raw;
                    host.attach(&mut o);
                }
            }
            assert!(o.kept() <= 700);
        }
        under_way.clear();
        from = host.record.raw;
        host.attach(&mut o);
        while let Some(chunk) = o.next(CHUNK) {
            let start = chunk.loss.map_or(from, |l| l.resume);
            from = start + program(&chunk).len() as u64;
            kept.push(start as usize..from as usize);
            host.save(&chunk);
            assert!(o.saved(chunk.after.raw, chunk.after.out));
        }
        assert_eq!(from as usize, written.len());
        let expected: Vec<u8> = kept
            .iter()
            .flat_map(|r| &written[r.clone()])
            .copied()
            .collect();
        assert!(host.history == expected);
        assert_eq!(host.lost as usize, written.len() - expected.len());
        assert_eq!(o.lost(), host.lost);
    }
}
