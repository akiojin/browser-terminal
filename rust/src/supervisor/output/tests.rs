use super::*;
use crate::supervisor::replay::TAIL;
use base64::{engine::general_purpose::STANDARD, Engine};

const BIRTH: Birth = [7; 16];
const AFTER: u64 = 1 << 42;

const MEMORY: usize = LIMITS.memory;

/// In memory only, and exact to the byte.
fn output(memory: usize) -> Output {
    parts(memory, if memory < 100_000 { 1 } else { LIMITS.part })
}
fn parts(memory: usize, part: usize) -> Output {
    let limits = Limits {
        memory,
        disk: memory,
        part,
        ..LIMITS
    };
    Output::new(BIRTH, AFTER, limits, Keep::Memory)
}
fn next(o: &mut Output, max: usize) -> Option<Chunk> {
    match o.next(max) {
        Next::Chunk(chunk) => Some(chunk),
        Next::Fetch(_) => panic!("a file without persistence"),
        Next::Nothing => None,
    }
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
        while let Some(chunk) = next(o, max) {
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
    let one = next(&mut o, CHUNK).unwrap();
    o.push(b"two ");
    let two = next(&mut o, CHUNK).unwrap();
    assert_eq!(
        (&one.bytes[..], &two.bytes[..]),
        (&b"one "[..], &b"two "[..])
    );
    assert!(next(&mut o, CHUNK).is_none());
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
    assert_eq!(next(&mut o, CHUNK).unwrap().bytes, b"three");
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
        assert!(
            next(&mut o, CHUNK).is_none(),
            "a part of an image was given"
        );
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
            let first = next(&mut o, 2000).unwrap();
            o.push(&[b'A' + round]);
            all.push(b'A' + round);
            let _ = next(&mut o, 2000);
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
    let more = next(&mut o, CHUNK).unwrap();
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
    assert!(next(&mut o, CHUNK).is_none());
    assert!(o.attach(Some(host.record.clone())));
    assert_eq!(next(&mut o, CHUNK).unwrap().bytes, b"more");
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
    o.push(&[b'x'; 5000]);
    assert_eq!((o.kept(), o.lost()), (1000, 4000));
}

#[test]
fn what_a_host_already_has_is_not_lost_when_the_holder_drops_it() {
    let mut o = output(10);
    o.push(b"0123456789");
    let first = next(&mut o, CHUNK).unwrap();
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
    next(&mut o, CHUNK).unwrap();
    o.push(b"abcdefghij");
    let mut second = old;
    second.attach(&mut o);
    assert_eq!(o.lost(), 10);
    second.drain(&mut o, CHUNK);
    assert_eq!(
        (second.history.as_slice(), second.lost),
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
    // What came before it does not wait for its end.
    let mut host = Host::new();
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"text");
    o.push(&[b'A'; 300]);
    let n = o.notice().unwrap();
    assert_eq!((n.from, n.resume), (4, None));
    assert!(next(&mut o, CHUNK).is_none());
    o.push(b"\x07ok");
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"textok");
    // The seat ended inside an image: its last words are given, and what
    // was no image is not.
    o.push(b"bye\x1b]1337;File=inline=1:AAAA");
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"textokbye");
    assert_ne!(host.record.raw, o.raw);
    o.finish();
    host.drain(&mut o, CHUNK);
    assert_eq!(host.history, b"textokbye");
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
        assert!(next(&mut o, CHUNK).is_none() && !o.over());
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
    let most = crate::image::STRING_MAX;
    for block in vec![b'q'; most - 3].chunks(64 * 1024) {
        o.push(block);
    }
    assert_eq!(o.notice().unwrap().resume, None);
    o.push(b"q");
    assert_eq!(o.notice().unwrap().resume, Some(most as u64));
    // The very next byte is no part of it, for the images as for the rest.
    o.push(&osc());
    o.push(b"after");
    host.drain(&mut o, CHUNK);
    let text = String::from_utf8(host.history).unwrap();
    assert!(text.starts_with("\x1b]7373;bt;image;") && text.ends_with("\x07after"));
    assert_eq!(host.lost as usize, most);
}

#[test]
fn what_was_cut_off_by_a_loss_does_not_swallow_what_follows() {
    for cut in [&b"\x1b[38;5;1"[..], b"\x1b(", b"\xe5\xbd", b"\x1b[?"] {
        let mut o = output(20);
        o.push(b"text");
        o.push(cut);
        let first = next(&mut o, CHUNK).unwrap();
        o.push(&[b'x'; 40]);
        o.push(b"ABC");
        let more = next(&mut o, CHUNK).unwrap();
        assert!(first.bytes.ends_with(cut) && more.loss.is_some());
        let mut head = Head::default();
        head.consume(first.bytes.iter().chain(CLOSED).copied());
        assert!(head.complete() && more.bytes.starts_with(CLOSED));
        assert!(more.bytes.ends_with(b"ABC"));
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
    while let Some(chunk) = next(&mut o, CHUNK) {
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
    let mut o = parts(18_000, 9);
    let mut all: Vec<u8> = vec![];
    for i in 0..GIVEN + 100 {
        let line = format!("{i:07}\r\n");
        all.extend(line.as_bytes());
        o.push(line.as_bytes());
        assert_eq!(next(&mut o, CHUNK).unwrap().bytes, line.as_bytes());
        assert!(o.given.len() <= GIVEN + 1);
    }
    let mut host = Host::new();
    assert!(o.attach(None));
    while let Some(chunk) = next(&mut o, CHUNK) {
        host.save(&chunk);
    }
    let lost = all.len() - 18_000;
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
        let mut o = parts(700, 10);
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
                    if let Some(chunk) = next(&mut o, random(300) as usize) {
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
        while let Some(chunk) = next(&mut o, CHUNK) {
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

/// The files, and a thread that serves them, as far as `Output` can tell.
struct Disk {
    files: std::collections::HashMap<File, Arc<Vec<u8>>>,
    writes: usize,
    fails: bool,
}
impl Disk {
    fn new() -> Self {
        Self {
            files: Default::default(),
            writes: 0,
            fails: false,
        }
    }
    /// The file of the part that begins there.
    fn at(&self, at: u64) -> Option<File> {
        self.files.keys().find(|f| f.at == at).copied()
    }
    fn serve(&mut self, o: &mut Output) {
        while let Some(work) = o.work() {
            match work {
                Work::Write(at, bytes) => {
                    if !self.fails {
                        assert!(self.files.insert(at, bytes).is_none());
                        self.writes += 1;
                    }
                    o.wrote(at, !self.fails);
                    if self.fails {
                        break; // (the thread rests)
                    }
                }
                Work::Remove(at) => {
                    self.files.remove(&at);
                    o.cleared(at, true);
                }
            }
        }
    }
    fn next(&mut self, o: &mut Output, max: usize) -> Option<Chunk> {
        loop {
            match o.next(max) {
                Next::Chunk(chunk) => return Some(chunk),
                Next::Fetch(at) => {
                    o.fetched(at, self.files.get(&at).map(|b| b.to_vec()));
                }
                Next::Nothing => return None,
            }
        }
    }
}

const SMALL: Limits = Limits {
    memory: 1000,
    disk: 5000,
    part: 100,
    spacing: 0,
};

/// Every byte tells its place, and no two hundred of them are alike.
fn text(from: usize, n: usize) -> Vec<u8> {
    (from..from + n)
        .map(|i| b'0' + ((i / 97 * 31 + i) % 75) as u8)
        .collect()
}

#[test]
fn what_memory_has_no_room_for_waits_in_files_and_goes_when_it_is_saved() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let mut disk = Disk::new();
    for i in 0..50 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
        assert!(o.unsaved(Part::in_memory) <= SMALL.memory / 8 + SMALL.part);
    }
    // Exactly full: nothing is lost, and it is all there for the next host.
    assert_eq!((o.kept(), o.lost()), (5000, 0));
    assert!(disk.files.len() >= 48);
    let mut host = Host::new();
    while let Some(chunk) = disk.next(&mut o, 333) {
        host.save(&chunk);
        // A new host each time, and the notice only sometimes.
        host.attach(&mut o);
        if chunk.after.raw % 3 == 0 {
            assert!(o.saved(chunk.after.raw, chunk.after.out));
            disk.serve(&mut o);
        }
    }
    assert!(host.history == text(0, 5000) && host.lost == 0);
    assert!(o.saved(host.record.raw, host.record.out));
    disk.serve(&mut o);
    assert!(disk.files.is_empty() && o.kept() == 0);
    // One byte more than there is room for costs the oldest part.
    for i in 50..100 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    assert_eq!(o.lost(), 0);
    o.push(b"x");
    disk.serve(&mut o);
    assert_eq!((o.kept(), o.lost()), (4901, 100));
    assert!(disk.at(5000).is_none());
}

#[test]
fn a_host_that_keeps_up_needs_no_files() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let (mut disk, mut host) = (Disk::new(), Host::new());
    for i in 0..200 {
        o.push(&text(i * 100, 100));
        host.drain(&mut o, CHUNK);
        disk.serve(&mut o);
    }
    assert_eq!((disk.writes, host.history.len()), (0, 20_000));
}

#[test]
fn a_disk_that_fails_costs_only_what_memory_cannot_hold() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let mut disk = Disk::new();
    for i in 0..20 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    disk.fails = true;
    for i in 0..20 {
        o.push(&text(2000 + i * 100, 100));
        disk.serve(&mut o);
        assert!(!o.crowded(), "the reader would wait again");
        assert!(o.unsaved(Part::in_memory) <= SMALL.memory);
    }
    // What was in files already is still given, then the gap, then the rest.
    let mut host = Host::new();
    let mut gaps = vec![];
    while let Some(chunk) = disk.next(&mut o, CHUNK) {
        gaps.extend(chunk.loss.map(|l| l.resume - l.from));
        host.save(&chunk);
    }
    assert_eq!(host.lost, o.lost());
    assert_eq!(host.history.len() as u64 + host.lost, 4000);
    assert_eq!(gaps, [4000 - 1000 - disk.files.len() as u64 * 100]);
    assert!(host.history.ends_with(&text(3000, 1000)));
    // The disk is back.
    disk.fails = false;
    disk.serve(&mut o);
    assert!(o.unsaved(Part::in_memory) <= SMALL.memory / 8 + SMALL.part);
}

#[test]
fn a_file_that_is_not_what_was_written_is_lost_and_nothing_else() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let mut disk = Disk::new();
    for i in 0..20 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    disk.files.remove(&disk.at(500).unwrap());
    let mut host = Host::new();
    let mut losses = vec![];
    while let Some(chunk) = disk.next(&mut o, CHUNK) {
        losses.extend(chunk.loss);
        host.save(&chunk);
    }
    let loss = Loss {
        from: 500,
        evicted_to: 600,
        resume: 600,
    };
    assert_eq!((losses, o.lost()), (vec![loss], 100));
    assert!(host.history == [text(0, 500), text(600, 1400)].concat());
}

#[test]
fn without_persistence_there_are_no_files_and_a_pause_leaves_them_alone() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Memory);
    let mut disk = Disk::new();
    for i in 0..30 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    assert_eq!((disk.writes, o.kept(), o.lost()), (0, 1000, 2000));

    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    for i in 0..20 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    let there = disk.files.clone();
    let writes = disk.writes;
    o.keep(Keep::Paused);
    for i in 20..200 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
        assert!(o.unsaved(Part::in_memory) <= SMALL.memory);
    }
    assert!(disk.files == there && disk.writes == writes);
    assert!(o.marks.len() < 100 && o.parts.len() < 40);
    let first = there.len() as u64 * 100;
    let mut host = Host::new();
    while let Some(chunk) = disk.next(&mut o, CHUNK) {
        if let Some(loss) = chunk.loss {
            assert_eq!((loss.from, loss.resume), (first, 19_000));
        }
        host.save(&chunk);
    }
    assert_eq!((host.lost, o.lost()), (19_000 - first, 19_000 - first));
    disk.serve(&mut o);
    assert!(disk.files == there);
    // Persistence was turned off: they go once a host has them.
    host = Host::new();
    assert!(o.attach(None));
    o.keep(Keep::Memory);
    disk.serve(&mut o);
    assert!(disk.files == there);
    while let Some(chunk) = disk.next(&mut o, CHUNK) {
        host.save(&chunk);
        disk.serve(&mut o);
    }
    assert!(disk.files.is_empty());
    assert!(host.history.starts_with(&text(0, first as usize)));
}

#[test]
fn a_control_string_with_a_hole_in_it_is_lost_as_a_whole() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let mut disk = Disk::new();
    let string = [b"\x1b]52;c;".as_slice(), &[b'A'; 1200], b"\x07"].concat();
    o.push(b"before");
    for part in string.chunks(100) {
        o.push(part);
        disk.serve(&mut o);
    }
    o.push(b"after");
    disk.files.remove(&disk.at(600).unwrap());
    let mut host = Host::new();
    while let Some(chunk) = disk.next(&mut o, CHUNK) {
        host.save(&chunk);
    }
    assert_eq!(host.history, b"beforeafter");
    assert_eq!(
        (host.lost, o.lost()),
        (string.len() as u64, string.len() as u64)
    );
}

/// As `random_failures_never_lose_or_repeat_a_byte_silently`, with files
/// that are written late, fail, and get lost.
#[test]
fn random_failures_of_the_disk_are_all_accounted_for() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..30 {
        let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
        let (mut disk, mut host) = (Disk::new(), Host::new());
        let mut written: Vec<u8> = vec![];
        let mut history: Vec<u8> = vec![];
        let mut end = false;
        for step in 0..400 {
            match random(10) {
                0..=4 if step < 380 => {
                    let n = random(400) as usize;
                    let bytes = text(written.len(), n);
                    written.extend(&bytes);
                    o.push(&bytes);
                }
                5 => {
                    disk.fails = random(3) == 0;
                    disk.serve(&mut o);
                }
                6 if random(4) == 0 => {
                    let at = disk.files.keys().next().copied();
                    at.and_then(|at| disk.files.remove(&at));
                }
                7 => host.attach(&mut o),
                _ => end = step >= 380,
            }
            if random(4) == 0 || end {
                while let Some(chunk) = disk.next(&mut o, 1 + random(700) as usize) {
                    let from = chunk
                        .loss
                        .map_or(o.cursor_at - program(&chunk).len() as u64, |l| l.resume);
                    let from = from as usize;
                    assert!(program(&chunk) == &written[from..from + program(&chunk).len()]);
                    history.extend(program(&chunk));
                    host.save(&chunk);
                    if random(3) == 0 {
                        assert!(o.saved(chunk.after.raw, chunk.after.out));
                    }
                }
            }
            assert!(o.unsaved(Part::in_memory) <= SMALL.memory);
            assert!(o.kept() <= SMALL.disk);
        }
        while let Some(chunk) = disk.next(&mut o, CHUNK) {
            host.save(&chunk);
        }
        assert_eq!(host.lost as usize + host.history.len(), written.len());
        assert_eq!(o.lost(), host.lost);
        assert!(o.saved(host.record.raw, host.record.out));
        disk.fails = false;
        disk.serve(&mut o);
        assert!(disk.files.is_empty());
    }
}

/// The audit of #381: the write that is under way when files are no longer
/// wanted, and a wrong file that is found while they are not to be touched.
#[test]
fn a_change_of_persistence_catches_what_is_under_way() {
    for keep in [Keep::Memory, Keep::Paused] {
        let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
        let mut disk = Disk::new();
        o.push(&text(0, 500));
        let Some(Work::Write(at, bytes)) = o.work() else {
            panic!("no write");
        };
        o.keep(keep);
        disk.files.insert(at, bytes);
        o.wrote(at, true);
        disk.serve(&mut o);
        assert!(disk.files.is_empty());
        let mut host = Host::new();
        while let Some(chunk) = disk.next(&mut o, CHUNK) {
            host.save(&chunk);
        }
        assert!(host.history == text(0, 500) && o.lost() == 0);
    }
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let mut disk = Disk::new();
    for i in 0..20 {
        o.push(&text(i * 100, 100));
        disk.serve(&mut o);
    }
    o.keep(Keep::Paused);
    let wrong = disk.at(500).unwrap();
    o.fetched(wrong, None);
    disk.serve(&mut o);
    assert!(disk.at(500).is_some());
    o.keep(Keep::Disk);
    disk.serve(&mut o);
    assert!(disk.at(500).is_none());
}

/// Strings and images one directly after the other, so that no read ends
/// between two of them, and a host that takes everything: nothing waits for
/// a pause, and nothing is lost.
#[test]
fn strings_without_a_pause_reach_a_host_that_keeps_up() {
    let sixel = [b"\x1b[H\x1bPq".as_slice(), &[b'~'; 20_000], b"\x1b\\"].concat();
    let image = osc();
    // One string that memory alone could not hold.
    let long = [b"\x1bPq".as_slice(), &vec![b'~'; 12 << 20], b"\x1b\\"].concat();
    for (one, times, most_allowed) in [
        (sixel, 200, 30_000),
        (image, 3000, 64),
        (long, 1, (1 << 20) + 9000),
    ] {
        let mut o = Output::new(BIRTH, AFTER, LIMITS, Keep::Memory);
        let mut lift = Images::numbered_after(AFTER);
        let (mut host, mut expected) = (Host::new(), vec![]);
        let mut most = 0;
        // (Reads of a length that no end of a string fits.)
        for piece in one
            .iter()
            .copied()
            .cycle()
            .take(one.len() * times)
            .collect::<Vec<_>>()
            .chunks(8191)
        {
            o.push(piece);
            expected.extend(lift.lift(piece));
            while let Next::Chunk(chunk) = o.next(CHUNK) {
                host.save(&chunk);
                assert!(o.saved(chunk.after.raw, chunk.after.out));
            }
            most = most.max(expected.len() - host.history.len());
        }
        assert_eq!((o.lost(), host.lost), (0, 0));
        assert!(host.history == expected);
        assert!(most < most_allowed, "{most} bytes waited");
    }
}

/// What the thread of the files, the reader, a host and a change of `Keep` do
/// comes in every order: a write or a removal is under way for a while, ends
/// well or not, and a failed write leaves something behind or nothing.
#[test]
fn the_files_are_accounted_for_in_every_order() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let known = |o: &Output| {
        let body = |p: &Part| match p.body {
            Body::File(file, _) => Some(file),
            Body::Memory(_) => None,
        };
        let parts: Vec<_> = o.parts.iter().filter_map(body).collect();
        let waiting = o.removed.iter().chain(&o.spared).chain(&o.stuck);
        let all = waiting.chain(&o.writing).chain(&parts).copied();
        (parts.clone(), all.collect::<Vec<_>>())
    };
    for round in 0..400 {
        let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
        let (mut disk, mut host) = (Disk::new(), Host::new());
        let (mut written, mut busy) = (0, None);
        for _ in 0..200 {
            match random(12) {
                0..=3 => {
                    let n = random(300) as usize;
                    // (The reader waited as long as it does.)
                    if o.crowded() {
                        o.stall();
                    }
                    o.push(&text(written, n));
                    written += n;
                }
                4..=6 => match busy.take() {
                    None => busy = o.work(),
                    Some(Work::Write(file, bytes)) => {
                        let done = random(4) != 0;
                        if done || random(2) == 0 {
                            assert!(disk.files.insert(file, bytes).is_none());
                        }
                        o.wrote(file, done);
                    }
                    Some(Work::Remove(file)) => {
                        let done = random(3) != 0;
                        if done {
                            disk.files.remove(&file);
                        }
                        o.cleared(file, done);
                    }
                },
                7 => o.again(),
                8 if random(3) == 0 => {
                    o.keep([Keep::Disk, Keep::Memory, Keep::Paused][random(3) as usize]);
                }
                9 => host.attach(&mut o),
                10 | 11 => {
                    if let Some(chunk) = disk.next(&mut o, 1 + random(900) as usize) {
                        host.save(&chunk);
                        if random(2) == 0 {
                            assert!(o.saved(chunk.after.raw, chunk.after.out));
                        }
                    }
                }
                _ => {}
            }
            let (parts, mut all) = known(&o);
            if let Some(Work::Remove(file)) = &busy {
                all.push(*file);
            }
            let once: std::collections::HashSet<_> = all.iter().collect();
            assert_eq!(
                once.len(),
                all.len(),
                "round {round}: one file in two places"
            );
            assert!(
                parts.iter().all(|f| disk.files.contains_key(f)),
                "round {round}: gone"
            );
            assert!(
                disk.files.keys().all(|f| once.contains(f)),
                "round {round}: forgotten"
            );
        }
        // The disk is well, and used again.
        match busy.take() {
            Some(Work::Write(file, _)) => o.wrote(file, false),
            Some(Work::Remove(file)) => o.cleared(file, false),
            None => {}
        }
        o.keep(Keep::Disk);
        o.again();
        disk.serve(&mut o);
        let lost = o.lost();
        for i in 0..20 {
            o.push(&text(written + i * 100, 100));
            disk.serve(&mut o);
        }
        written += 2000;
        assert!(o.unsaved(Part::in_memory) <= SMALL.memory / 8 + SMALL.part);
        while let Some(chunk) = disk.next(&mut o, CHUNK) {
            host.save(&chunk);
        }
        assert!(host.history.ends_with(&text(written - 2000, 2000)));
        assert_eq!(host.lost as usize + host.history.len(), written);
        assert_eq!((o.lost(), host.lost), (o.lost().max(lost), o.lost()));
        assert!(o.saved(host.record.raw, host.record.out));
        disk.serve(&mut o);
        assert!(disk.files.is_empty(), "round {round}: files stay");
    }
}

/// Files that cannot be removed count: the disk is not filled up with them.
#[test]
fn files_that_stay_take_no_more_than_their_share_of_the_disk() {
    let mut o = Output::new(BIRTH, AFTER, SMALL, Keep::Disk);
    let (mut disk, mut host, mut n) = (Disk::new(), Host::new(), 0);
    let mut round = |o: &mut Output, disk: &mut Disk, sticks: bool| {
        for _ in 0..8 {
            assert!(!o.crowded());
            o.push(&text(n, 100));
            n += 100;
            for _ in 0..4 {
                match o.work() {
                    Some(Work::Write(file, bytes)) => {
                        disk.files.insert(file, bytes);
                        o.wrote(file, true);
                    }
                    Some(Work::Remove(file)) => {
                        if !sticks {
                            disk.files.remove(&file);
                        }
                        o.cleared(file, !sticks);
                    }
                    None => {}
                }
            }
        }
        while let Some(chunk) = disk.next(o, CHUNK) {
            host.save(&chunk);
            assert!(o.saved(chunk.after.raw, chunk.after.out));
        }
        o.again();
        assert_eq!(host.lost, 0);
        disk.files.values().map(|b| b.len()).sum::<usize>()
    };
    let most = (0..50).map(|_| round(&mut o, &mut disk, true)).max();
    let most = most.unwrap();
    assert!(
        (SMALL.disk - 2 * SMALL.part..=SMALL.disk).contains(&most),
        "{most}"
    );
    for _ in 0..50 {
        round(&mut o, &mut disk, false);
    }
    while let Some(Work::Remove(file)) = o.work() {
        disk.files.remove(&file);
        o.cleared(file, true);
    }
    assert!(!o.stuck() && disk.files.is_empty());
}
