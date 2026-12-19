//! Replay five independent cuts on the bytes the PTY actually supplied.
//! Never infer ConPTY control sequences from what the child wrote.
use super::*;
use browser_terminal::supervisor::replay::{Decoder, Memory};
use std::process::{Command, Stdio};

fn find(bytes: &[u8], needle: &[u8]) -> io::Result<usize> {
    bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .ok_or_else(|| io::Error::other("renderer omitted the cut target"))
}

fn image(bytes: &[u8], raw: bool, index: usize) -> io::Result<(usize, usize)> {
    let marker: &[u8] = if raw {
        b"\x1b]1337;"
    } else {
        b"\x1b]7373;bt;image;"
    };
    let start = bytes
        .windows(marker.len())
        .enumerate()
        .filter(|(_, w)| *w == marker)
        .nth(index)
        .ok_or_else(|| io::Error::other("missing observed image"))?
        .0;
    let rest = &bytes[start + marker.len()..];
    let end = rest
        .iter()
        .position(|b| *b == 7 || *b == 27)
        .ok_or_else(|| io::Error::other("unterminated observed image"))?;
    let terminator = if rest[end] == 7 {
        1
    } else {
        require(rest[end..].starts_with(b"\x1b\\"), "bad OSC terminator")?;
        2
    };
    Ok((start, start + marker.len() + end + terminator))
}

pub fn compare(raw: Option<&[u8]>, control: &[u8]) -> io::Result<Value> {
    let source = raw.unwrap_or(control);
    let (start, end) = image(source, raw.is_some(), 1)?;
    let (prefix, middle) = image(control, false, 1)?;
    let (third, _) = image(source, raw.is_some(), 2)?;
    let between = &source[end..third];
    let glyph = find(between, "彩".as_bytes())?;
    let text = find(between, b"abcdef")?;
    // Use the colour sequence actually delivered before the UTF-8 glyph.
    // Its parameters need not be the ones in the test program.
    let sgr = between[..glyph]
        .windows(2)
        .enumerate()
        .rev()
        .find_map(|(i, w)| {
            if w != b"\x1b[" {
                return None;
            }
            let n = between[i + 2..glyph]
                .iter()
                .position(|b| (0x40..=0x7e).contains(b))?;
            (between[i + 2 + n] == b'm').then_some((i, i + 3 + n))
        })
        .ok_or_else(|| io::Error::other("missing observed SGR"))?;
    let seat = [1; 16];
    let mut first = Decoder::new(seat, 0);
    if raw.is_some() {
        require(
            first.feed(0, &source[..start])? == control[..prefix],
            "wrong initial reference",
        )?;
    }
    let point = first
        .checkpoint()
        .ok_or_else(|| io::Error::other("incomplete first image"))?;
    let mut samples = json!({});
    for (case, cut, expected) in [
        ("image", start + 12, end),
        ("reference", start + (end - start) / 2, end),
        ("csi", end + sgr.0 + 2, end + sgr.1),
        ("utf8", end + glyph + 1, end + glyph + "彩".len()),
        ("text", end + text + 3, end + text + 3),
    ] {
        let mut queue = Memory::default();
        queue.push(seat, source);
        require(
            queue.release(seat, start as u64),
            "missing acknowledged prefix",
        )?;
        queue.evict_prefix(seat, cut - start)?;
        let gap = queue
            .loss(seat, start as u64)?
            .ok_or_else(|| io::Error::other("no cut"))?;
        require(
            gap.resume == expected as u64 && gap.evicted_to == cut as u64,
            "unsafe restart",
        )?;
        let suffix = queue
            .read(seat, gap.resume, source.len())
            .map_err(|_| io::Error::other("lost suffix"))?;
        let (rest, last) = if raw.is_some() {
            let mut decoder = Decoder::after_loss(seat, &point, gap)?;
            let rest = decoder.feed(gap.resume, &suffix)?;
            let last = decoder
                .checkpoint()
                .ok_or_else(|| io::Error::other("partial final image"))?
                .last_id;
            (rest, last)
        } else {
            (suffix, 3)
        };
        // Compare every surviving byte with the uninterrupted conversion.
        // Only the number of the third image can differ.
        let mut wanted = control[middle + (expected - end)..].to_vec();
        if raw.is_some() {
            let digit = find(&wanted, b"\x1b]7373;bt;image;3;")? + b"\x1b]7373;bt;image;".len();
            wanted[digit] = b'2';
        }
        require(rest == wanted, "replayed output changed")?;
        require(
            queue.accept(seat, Some(gap), source.len() as u64),
            "receipt failed",
        )?;
        let data = [&control[..prefix], &rest].concat();
        samples[case] = json!({"data": data,
            "last":last,"skipped":expected-cut,"lost":expected-start,"remaining":queue.pending(seat)});
    }

    // Only fixed test code runs in Node. The samples stay on anonymous
    // pipes. No terminal data goes into the comparison trace.
    let mut child = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("spikes/291/renderer.cjs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let sent = serde_json::to_writer(
        child.stdin.take().unwrap(),
        &json!({"control":control,"samples":samples}),
    );
    let output = child.wait_with_output()?;
    sent?;
    require(output.status.success(), "TermCore comparison failed")?;
    Ok(serde_json::from_slice(&output.stdout)?)
}
