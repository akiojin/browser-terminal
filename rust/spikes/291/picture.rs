//! A controlled OSC interruption on the first seat. All unconverted bytes
//! and the splice history stay in memory, including across a host crash.
use super::picture_input::{input, Guide};
use super::*;
use browser_terminal::supervisor::replay::{Birth, Decoder, Memory, Point};
use std::sync::Mutex;

const LIMIT: usize = 2 * 1024 * 1024;

/// Runs below the shell, on the PTY. Hold the second OSC open until the
/// driver has observed the decoder and killed the intended process.
pub fn emit(out: &mut impl Write) -> io::Result<()> {
    for (gate, part) in ["send-first", "send-half", "send-rest"]
        .into_iter()
        .zip(input().1)
    {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !Path::new(gate).is_file() {
            require(Instant::now() < deadline, "image gate timeout")?;
            thread::sleep(Duration::from_millis(20));
        }
        out.write_all(&part)?;
        out.flush()?;
    }
    let guide: Guide = read(Path::new("probe-images"))?;
    require(guide.text <= 9 * 1024 * 1024, "oversized text probe")?;
    if guide.text != 0 {
        out.write_all(&super::picture_input::text(guide.text))?;
        out.flush()?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Cache {
    count: usize,
    valid: bool,
    missing_first: bool,
}
fn cache(decoder: &Decoder, origin: u64, guide: &Guide) -> Cache {
    let mut count = 0;
    let mut valid = true;
    for (i, expected) in guide.hashes.iter().enumerate() {
        if let Some(bytes) = decoder.image(origin + i as u64 + 1) {
            count += 1;
            valid &= format!("{:x}", Sha256::digest(bytes)) == *expected;
        }
    }
    Cache {
        count,
        valid,
        missing_first: decoder.image(origin + 1).is_none(),
    }
}

// Only this envelope and its raw payload travel over the authenticated
// connection. Neither is included in a public trace or the link file.
#[derive(Serialize, Deserialize)]
struct Envelope {
    published: Point,
    origin: u64,
    seen: usize,
    from: u64,
    size: usize,
    cooked: Option<Point>,
    cache: Option<Cache>,
    lost: u64,
}

pub struct Capture {
    birth: Birth,
    guide: Guide,
    seen: usize,
    origin: u64,
    published: Point,
    // In the holder variant the incremental reader survives a disconnect.
    // In the host variant Memory keeps the raw suffix until handoff.
    reader: Option<Decoder>,
    raw: Memory,
}
impl Capture {
    pub fn open(dir: &Path, birth: Birth, on_holder: bool) -> io::Result<Self> {
        let guide: Guide = read(&dir.join("probe-images"))?;
        require(
            guide.first > 0
                && guide.first < guide.half
                && guide.half < guide.end
                && guide.end <= LIMIT,
            "invalid image bounds",
        )?;
        let origin = (1u64 << 41) + (Uuid::new_v4().as_u128() as u64 % (1 << 48));
        let reader = Decoder::new(birth, origin);
        Ok(Self {
            birth,
            guide,
            seen: 0,
            origin,
            published: reader.checkpoint().unwrap(),
            reader: on_holder.then_some(reader),
            raw: Memory::default(),
        })
    }
    pub fn bytes(&mut self, mut bytes: &[u8]) {
        if self.complete() {
            return;
        }
        if self.seen == 0 {
            let Some(start) = bytes.iter().position(|b| *b == b'~') else {
                return;
            };
            bytes = &bytes[start..];
        }
        let part = &bytes[..bytes.len().min(self.guide.end - self.seen)];
        if let Some(reader) = &mut self.reader {
            reader
                .feed(self.seen as u64, part)
                .expect("contiguous bounded PTY sample");
        } else {
            self.raw.push(self.birth, part);
        }
        self.seen += part.len();
    }
    pub fn complete(&self) -> bool {
        self.seen == self.guide.end
    }
    fn snapshot(&self, offset: Option<u64>) -> io::Result<(Envelope, Vec<u8>)> {
        let from = offset.unwrap_or(self.published.raw);
        let bytes = if self.reader.is_none() {
            self.raw
                .read(self.birth, from, LIMIT)
                .map_err(|_| io::Error::other("missing unconverted image bytes"))?
        } else {
            vec![]
        };
        let cooked = self.reader.as_ref().and_then(Decoder::checkpoint);
        let cache = self
            .reader
            .as_ref()
            .map(|r| cache(r, self.origin, &self.guide));
        Ok((
            Envelope {
                published: self.published.clone(),
                origin: self.origin,
                seen: self.seen,
                from,
                size: bytes.len(),
                cooked,
                cache,
                lost: self.raw.lost(self.birth),
            },
            bytes,
        ))
    }
}

/// The PTY pump never holds its lock across IPC. A broken connection
/// discards its tentative offset. A new owner starts at published.raw.
pub fn transfer(
    s: &mut os::Link,
    capture: &Mutex<Capture>,
    offset: &mut Option<u64>,
) -> io::Result<()> {
    let (packet, bytes) = capture.lock().unwrap().snapshot(*offset)?;
    write_frame(s, &packet)?;
    s.write_all(&bytes)?;
    let ack: Point = frame(s)?;
    let mut c = capture.lock().unwrap();
    ack.suffix(&c.published)?;
    if let Some(actual) = packet.cooked {
        require(
            ack.raw == actual.raw && ack.suffix(&actual)?.is_empty(),
            "wrong cooked receipt",
        )?;
    } else if ack.raw != c.published.raw {
        let birth = c.birth;
        require(
            c.reader.is_none() && ack.raw == packet.seen as u64 && c.raw.release(birth, ack.raw),
            "wrong raw receipt",
        )?;
    }
    c.published = ack;
    *offset = Some(packet.seen as u64);
    Ok(())
}

/// A new host has no old image cache. It learns the previous numbering
/// and the converted prefix over IPC, and never re-extracts that prefix.
#[derive(Default)]
pub struct Receiver {
    reader: Option<Decoder>,
    previous: Option<Point>,
    // Only the short, transformed history, never the raw OSC.
    history: Vec<u8>,
    resumed_from: u64,
    raw_transferred: usize,
}
impl Receiver {
    pub fn receive(
        &mut self,
        s: &mut os::Link,
        dir: &Path,
        row: &Value,
        on_holder: bool,
    ) -> io::Result<Value> {
        let mut env: Envelope = frame(s)?;
        if dir.join("bad-position").is_file() {
            // Fault injection at the receive boundary, never in the holder.
            env.published.out ^= 1;
        }
        let guide: Guide = read(&dir.join("probe-images"))?;
        let birth: Uuid = serde_json::from_value(row["seats"][0]["birth"].clone())?;
        env.published.verify(*birth.as_bytes())?;
        require(
            env.size <= LIMIT
                && env.seen <= guide.end
                && env.cache.is_some() == on_holder
                && env.lost == 0,
            "inconsistent image sample",
        )?;
        if let Some(prior) = &self.previous {
            require(
                env.published.suffix(prior)?.is_empty() && prior.raw == env.published.raw,
                "changed image checkpoint",
            )?;
        } else {
            self.resumed_from = env.published.out;
            self.history.clone_from(&env.published.tail);
            if !on_holder {
                self.reader = Some(Decoder::resume(*birth.as_bytes(), &env.published)?);
            }
        }
        let (next, cache) = if let Some(reader) = &mut self.reader {
            require(
                env.from.checked_add(env.size as u64) == Some(env.seen as u64),
                "non-contiguous raw sample",
            )?;
            let mut bytes = vec![0; env.size];
            s.read_exact(&mut bytes)?;
            self.raw_transferred += bytes.len();
            reader.feed(env.from, &bytes)?;
            (reader.checkpoint(), cache(reader, env.origin, &guide))
        } else {
            require(env.size == 0, "unexpected raw data")?;
            (env.cooked, env.cache.unwrap())
        };
        let partial = next.is_none();
        let point = next.unwrap_or_else(|| env.published.clone());
        self.history
            .extend_from_slice(point.suffix(&env.published)?);
        require(
            self.history.len() <= LIMIT && self.history.len() as u64 == point.out,
            "image history discontinuity",
        )?;
        write_frame(s, &point)?;
        let phase = match env.seen {
            0 => "idle",
            n if n == guide.first && !partial => "first",
            n if n == guide.half && partial => "partial",
            n if n == guide.end && !partial => "complete",
            _ => "reading",
        };
        let reference = |n: u64| {
            format!(
                "\x1b]7373;bt;image;{};256;256;auto;auto;1;0\x07",
                env.origin + n
            )
        };
        let expected = format!(
            "~before{}between{}next{}after",
            reference(1),
            reference(2),
            reference(3)
        );
        let exact = self.history == expected.as_bytes();
        let digest = format!("{:x}", Sha256::digest(&self.history));
        let extractor_pid = if on_holder {
            row["holder"]["pid"].clone()
        } else {
            json!(std::process::id())
        };
        let receipt = json!({"phase":phase,"seen":env.seen,"raw_safe":point.raw,"out":point.out,
            "origin":env.origin,"last_id":point.last_id,"partial":partial,"cached":cache.count,
            "pixels_ok":cache.valid,"missing_first":cache.missing_first,"exact":exact,"digest":digest,"lost":env.lost,"resumed_from":self.resumed_from,
            "raw_transferred":self.raw_transferred,"host_rss":os::resources()?.0,"extractor_pid":extractor_pid});
        self.previous = Some(point);
        Ok(receipt)
    }
}
