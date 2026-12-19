//! A controlled OSC interruption on the first seat. All unconverted bytes
//! and the splice history stay in memory, including across a host crash.
use super::picture_input::{cut_input, input, Guide};
use super::*;
use browser_terminal::supervisor::replay::{Birth, Decoder, Loss, Memory, Point};
use std::sync::Mutex;

const TEXT_LIMIT: usize = 9 * 1024 * 1024;
const LIMIT: usize = 2 * 1024 * 1024 + TEXT_LIMIT;

// A provisional message has no payload, no resume offset and no reply.
// Its lower bound may increase while the same broken sequence is open.
#[derive(Serialize, Deserialize)]
enum Offer<T> {
    Waiting {
        published: Point,
        evicted_to: u64,
        proof: [u8; 32],
    },
    Data(T),
}

fn waiting_proof(point: &Point, end: u64, converted: bool) -> [u8; 32] {
    point.proof(
        end,
        if converted {
            b"waiting-converted"
        } else {
            b"waiting-raw"
        },
    )
}

/// Runs below the shell, on the PTY. Hold the second OSC open until the
/// driver has observed the decoder and killed the intended process.
pub fn emit(out: &mut impl Write) -> io::Result<()> {
    let observed = Path::new("probe-observed").is_file();
    if observed {
        wire::enable_vt()?;
    }
    let cut = Path::new("probe-cut").is_file();
    for (gate, part) in ["send-first", "send-half", "send-rest"]
        .into_iter()
        .zip(if cut { cut_input() } else { input() }.1)
    {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !Path::new(gate).is_file() {
            require(Instant::now() < deadline, "image gate timeout")?;
            thread::sleep(Duration::from_millis(20));
        }
        out.write_all(&part)?;
        out.flush()?;
        if observed && gate == "send-half" {
            fs::write("wrote-half", [])?;
        }
    }
    let guide: Guide = read(Path::new("probe-images"))?;
    require(guide.text <= TEXT_LIMIT, "oversized text probe")?;
    if guide.text != 0 {
        out.write_all(&super::picture_input::text(guide.text))?;
        out.flush()?;
    }
    if observed {
        // The printable delimiter is outside the base64/text alphabets.
        thread::sleep(Duration::from_millis(250));
        out.write_all(b"~")?;
        out.flush()?;
    }
    if cut {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !Path::new("send-live").is_file() {
            require(Instant::now() < deadline, "live output timeout")?;
            thread::sleep(Duration::from_millis(20));
        }
        out.write_all(b"live")?;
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
fn cache(decoder: &Decoder, origin: u64, guide: &Guide, lost_second: bool) -> Cache {
    let mut count = 0;
    let mut valid = true;
    for i in 0..guide.hashes.len() {
        if let Some(bytes) = decoder.image(origin + i as u64 + 1) {
            count += 1;
            // If image 2 was lost before extraction the next allocated
            // number must refer to image 3. No fourth image was emitted.
            let source = if lost_second && i >= 1 { i + 1 } else { i };
            valid &= guide
                .hashes
                .get(source)
                .is_some_and(|expected| format!("{:x}", Sha256::digest(bytes)) == *expected);
        }
    }
    Cache {
        count,
        valid,
        missing_first: decoder.image(origin + 1).is_none(),
    }
}

// Keep each Point in a separate bounded frame. Binary payloads carry
// either raw or converted bytes, never both. None go into trace files.
#[derive(Serialize, Deserialize)]
struct Envelope {
    published: Point,
    origin: u64,
    seen: usize,
    from: u64,
    size: usize,
    cache: Option<Cache>,
    lost: u64,
    loss: Option<Loss>,
    pending: usize,
    proof: [u8; 32],
}

/// Only the connected raw decoder knows this much. Never publish or
/// retire a partial sequence, even if an earlier loss was reported.
#[derive(Clone, Copy)]
pub struct ReadAhead {
    next: u64,
    loss: Option<Loss>,
}

pub struct Capture {
    observed: bool,
    ended: bool,
    cut: Option<String>,
    birth: Birth,
    guide: Guide,
    seen: usize,
    origin: u64,
    published: Point,
    // Both placements charge unacknowledged bytes against the same limit.
    // Offsets are in the stream actually retained, independent of the tail.
    reader: Option<Decoder>,
    backlog: Memory,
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
            observed: dir.join("probe-observed").is_file(),
            ended: false,
            cut: if dir.join("probe-cut").is_file() {
                Some(fs::read_to_string(dir.join("probe-cut"))?)
            } else {
                None
            },
            birth,
            guide,
            seen: 0,
            origin,
            published: reader.checkpoint().unwrap(),
            reader: on_holder.then_some(reader),
            backlog: Memory::default(),
        })
    }
    pub fn bytes(&mut self, mut bytes: &[u8]) {
        let end = if self.observed {
            LIMIT
        } else {
            self.guide.end + if self.cut.is_some() { 4 } else { 0 }
        };
        if self.seen == end || self.ended {
            return;
        }
        if self.seen == 0 {
            let Some(start) = bytes.iter().position(|b| *b == b'~') else {
                return;
            };
            bytes = &bytes[start..];
        }
        if self.observed {
            let skip = usize::from(self.seen == 0);
            if let Some(n) = bytes[skip..].iter().position(|b| *b == b'~') {
                bytes = &bytes[..skip + n];
                self.ended = bytes.len() <= end - self.seen;
            }
        }
        let part = &bytes[..bytes.len().min(end - self.seen)];
        if let Some(reader) = &mut self.reader {
            let converted = reader
                .feed(self.seen as u64, part)
                .expect("contiguous bounded PTY sample");
            self.backlog.push(self.birth, &converted);
        } else {
            self.backlog.push(self.birth, part);
        }
        self.seen += part.len();
        if self.seen == self.guide.end && !part.is_empty() {
            if let Some(case) = self.cut.clone() {
                self.inject(&case).expect("fixed gap workload");
            }
        }
    }
    /// The driver chooses a semantic location, never a recovery offset.
    /// Find that point in the actual stream of this placement. The normal
    /// eviction scanner alone determines where reading can resume.
    fn inject(&mut self, case: &str) -> io::Result<()> {
        let from = if self.reader.is_some() {
            self.published.out
        } else {
            self.published.raw
        };
        let bytes = self
            .backlog
            .read(self.birth, from, LIMIT)
            .map_err(|_| io::Error::other("unexpected prior loss"))?;
        let find = |s: &[u8]| {
            bytes
                .windows(s.len())
                .position(|w| w == s)
                .ok_or_else(|| io::Error::other("missing cut target"))
        };
        let count = match case {
            "image" => 12,
            "reference" => {
                if self.reader.is_some() {
                    (find(b"\x07")? + 1) / 2
                } else {
                    (find(b"\x1b\\")? + 2) / 2
                }
            }
            "csi" => find(b"\x1b[38;5;45m")? + 5,
            "utf8" => find("彩".as_bytes())? + 1,
            "text" => find(b"abcdefpppp")? + 3,
            _ => return Err(io::Error::other("unknown cut target")),
        };
        self.backlog.evict_prefix(self.birth, count)
    }
    pub fn complete(&self) -> bool {
        if self.observed {
            self.ended
        } else {
            self.seen >= self.guide.end
        }
    }
    pub fn stats(&self, rss: u64) -> io::Result<Value> {
        let mut stats = json!({"rss":rss,"pending":self.backlog.pending(self.birth),"lost":self.backlog.lost(self.birth)});
        if self.observed {
            // Sample RSS before taking the verification copy. Only counts
            // and a digest leave the fixture. The text is what the PTY
            // actually supplied, including any inserted cursor controls.
            let (packet, cooked, bytes) = self.snapshot(None)?;
            let advanced = if self.reader.is_some() {
                cooked
                    .ok_or_else(|| io::Error::other("incomplete final image"))?
                    .out
                    - self.published.out
            } else {
                self.seen as u64 - self.published.raw
            };
            let mut expected = Sha256::new().chain_update(&self.published.tail);
            if self.reader.is_none() && packet.loss.is_none() {
                let [_, half, rest] = input().1;
                let images = [half, rest].concat();
                require(
                    bytes.starts_with(&images),
                    "ConPTY rewrote the image sequence",
                )?;
                let reference = |n: u64| {
                    format!(
                        "\x1b]7373;bt;image;{};256;256;auto;auto;1;0\x07",
                        self.origin + n
                    )
                };
                expected.update(format!("{}next{}after", reference(2), reference(3)));
                expected.update(&bytes[images.len()..]);
            } else {
                // The lossy workloads retain only text after the last
                // damaged image. The receiver must not emit a reference.
                expected.update(&bytes);
            }
            stats["observed"] = json!(self.seen);
            stats["advanced"] = json!(advanced);
            stats["expected"] = json!(format!("{:x}", expected.finalize()));
        }
        Ok(stats)
    }
    fn snapshot(&self, ahead: Option<ReadAhead>) -> io::Result<(Envelope, Option<Point>, Vec<u8>)> {
        let cooked = self.reader.as_ref().and_then(Decoder::checkpoint);
        let lost = self.backlog.lost(self.birth);
        let published = if self.reader.is_some() {
            self.published.out
        } else {
            self.published.raw
        };
        let mut loss = self.backlog.loss(self.birth, published)?;
        let from = if let Some(cursor) = ahead {
            require(cursor.loss == loss, "eviction during partial transfer")?;
            loss = None;
            cursor.next
        } else {
            loss.map_or(published, |gap| gap.resume)
        };
        // A raw decoder can read ahead but cannot release a partial OSC.
        let bytes = if self.reader.is_some() && cooked.is_none() {
            if loss.is_some() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            vec![]
        } else {
            self.backlog
                .read(self.birth, from, LIMIT)
                .map_err(|_| io::Error::other("invalid backlog offset"))?
        };
        let cache = self
            .reader
            .as_ref()
            .map(|r| cache(r, self.origin, &self.guide, false));
        Ok((
            Envelope {
                published: self.published.clone(),
                origin: self.origin,
                seen: self.seen,
                from,
                size: bytes.len(),
                cache,
                lost,
                loss,
                pending: self.backlog.pending(self.birth),
                proof: [0; 32],
            },
            cooked,
            bytes,
        ))
    }
}

/// The PTY pump never holds its lock across IPC. A broken connection
/// discards its tentative offset. A new owner starts at the published point.
pub fn transfer(
    s: &mut os::Link,
    capture: &Mutex<Capture>,
    ahead: &mut Option<ReadAhead>,
) -> io::Result<()> {
    let state = capture.lock().unwrap();
    let snapshot = state.snapshot(*ahead);
    let (mut packet, cooked, bytes) = match snapshot {
        // Keep polling the seats even when no safe byte has arrived yet.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            let converted = state.reader.is_some();
            let from = if converted {
                state.published.out
            } else {
                state.published.raw
            };
            let notice = state.backlog.notice(state.birth, from).ok_or(e)?;
            let published = state.published.clone();
            drop(state);
            return write_frame(
                s,
                &Offer::<Envelope>::Waiting {
                    proof: waiting_proof(&published, notice.evicted_to, converted),
                    published,
                    evicted_to: notice.evicted_to,
                },
            );
        }
        other => other?,
    };
    drop(state);
    packet.proof = match packet.loss {
        Some(loss) => packet.published.loss_proof(loss, &bytes),
        None => packet.published.proof(packet.from, &bytes),
    };
    write_frame(s, &Offer::Data(&packet))?;
    if packet.cache.is_some() {
        write_frame(s, &cooked)?;
    }
    s.write_all(&bytes)?;
    let (ack, proof): (Point, [u8; 32]) = frame(s)?;
    require(proof == packet.proof, "wrong transfer receipt")?;
    ack.advance(&packet.published)?;
    let through = if packet.cache.is_some() {
        let actual = cooked.as_ref().unwrap_or(&packet.published);
        require(
            ack.raw == actual.raw && ack.suffix(actual)?.is_empty(),
            "wrong cooked receipt",
        )?;
        ack.out
    } else {
        require(
            ack.raw == packet.published.raw || ack.raw == packet.seen as u64,
            "wrong raw receipt",
        )?;
        ack.raw
    };
    let mut c = capture.lock().unwrap();
    let loss = packet.loss.or_else(|| ahead.and_then(|cursor| cursor.loss));
    // The PTY may have advanced (and evicted bytes) during IPC.
    if ack.raw != c.published.raw {
        let birth = c.birth;
        require(
            c.backlog.lost(birth) == packet.lost && c.backlog.accept(birth, loss, through),
            "stale backlog receipt",
        )?;
    }
    *ahead = (packet.cache.is_none() && ack.raw < packet.seen as u64).then_some(ReadAhead {
        next: packet.seen as u64,
        loss,
    });
    c.published = ack;
    Ok(())
}

/// A new host has no old image cache. It learns the previous numbering
/// and the converted prefix over IPC, and never re-extracts that prefix.
#[derive(Default)]
pub struct Receiver {
    reader: Option<Decoder>,
    previous: Option<Point>,
    history: Sha256,
    out: u64,
    resumed_from: u64,
    raw_transferred: usize,
    cooked_transferred: usize,
    exact: Option<bool>,
    losses: Vec<Loss>,
    waiting: Option<([u8; 32], u64)>,
}
impl Receiver {
    pub fn receive(
        &mut self,
        s: &mut os::Link,
        dir: &Path,
        row: &Value,
        on_holder: bool,
    ) -> io::Result<Value> {
        let birth: Uuid = serde_json::from_value(row["seats"][0]["birth"].clone())?;
        let unit = if on_holder { "converted" } else { "raw" };
        let mut env = match frame::<Offer<Envelope>>(s)? {
            Offer::Waiting {
                published,
                evicted_to,
                proof,
            } => {
                published.verify(*birth.as_bytes())?;
                let from = if on_holder {
                    published.out
                } else {
                    published.raw
                };
                let witness = published.witness();
                require(
                    from < evicted_to
                        && evicted_to <= LIMIT as u64
                        && self
                            .previous
                            .as_ref()
                            .is_none_or(|p| p.witness() == witness)
                        && self
                            .waiting
                            .is_none_or(|(w, end)| w == witness && end <= evicted_to)
                        && proof == waiting_proof(&published, evicted_to, on_holder),
                    "inconsistent pending loss",
                )?;
                let mut event = json!({"birth":birth, "unit":unit, "provisional":true,
                    "gap":[from,evicted_to],"lost":evicted_to-from});
                if self.waiting != Some((witness, evicted_to)) {
                    record(&dir.join("loss-0.json"), &event)?;
                    self.waiting = Some((witness, evicted_to));
                }
                event["phase"] = json!("waiting");
                event["notices"] = json!(self.losses.len() + 1);
                event["input_hold"] = json!("waiting for a safe boundary after output loss");
                return Ok(event);
            }
            Offer::Data(env) => env,
        };
        if dir.join("bad-position").is_file() {
            // Fault injection at the receive boundary, never in the holder.
            env.published.out ^= 1;
        }
        let guide: Guide = read(&dir.join("probe-images"))?;
        let cut = dir.join("probe-cut").is_file();
        env.published.verify(*birth.as_bytes())?;
        if let Some((witness, end)) = self.waiting {
            require(
                env.published.witness() == witness
                    && env.loss.is_some_and(|gap| gap.evicted_to >= end),
                "pending loss disappeared",
            )?;
        }
        require(
            env.size <= LIMIT
                && guide.end <= LIMIT
                && env.seen <= guide.end + if cut { 4 } else { 0 }
                && guide.text <= TEXT_LIMIT
                && env.cache.is_some() == on_holder,
            "inconsistent image sample",
        )?;
        if let Some(prior) = &self.previous {
            require(
                env.published.suffix(prior)?.is_empty() && prior.raw == env.published.raw,
                "changed image checkpoint",
            )?;
        } else {
            self.resumed_from = env.published.out;
            // In this fixture the old host disappears just after image 1.
            // Do not invent a missing prefix for any other crash point.
            require(
                env.published.tail.len() as u64 == env.published.out,
                "missing initial history",
            )?;
            self.history.update(&env.published.tail);
            self.out = env.published.out;
            if !on_holder {
                self.reader = Some(Decoder::resume(*birth.as_bytes(), &env.published)?);
            }
        }
        let cooked: Option<Point> = if on_holder { frame(s)? } else { None };
        let mut bytes = vec![0; env.size];
        s.read_exact(&mut bytes)?;
        if !on_holder {
            require(
                env.from.checked_add(env.size as u64) == Some(env.seen as u64)
                    && (env.loss.is_some() || env.published.proof(env.from, &bytes) == env.proof),
                "non-contiguous raw sample",
            )?;
        }
        if let Some(loss) = env.loss {
            let start = if on_holder {
                env.published.out
            } else {
                env.published.raw
            };
            require(
                loss.from == start
                    && start < loss.evicted_to
                    && loss.evicted_to <= loss.resume
                    && env.from == loss.resume
                    // The whole queue can be lost, including the last
                    // fragment. Only the proved remainder may be empty.
                    && loss.resume.checked_sub(loss.evicted_to)
                        == (env.pending as u64).checked_sub(env.size as u64)
                    && env.published.loss_proof(loss, &bytes) == env.proof,
                "invalid loss or payload",
            )?;
            if on_holder {
                let actual = cooked
                    .as_ref()
                    .ok_or_else(|| io::Error::other("partial loss receipt"))?;
                actual.advance(&env.published)?;
                require(
                    actual.raw == env.seen as u64
                        && loss.resume.checked_add(env.size as u64) == Some(actual.out)
                        && actual
                            .tail
                            .ends_with(&bytes[bytes.len().saturating_sub(actual.tail.len())..]),
                    "wrong converted suffix",
                )?;
                self.out = loss.resume;
            } else {
                self.reader = Some(Decoder::after_loss(
                    *birth.as_bytes(),
                    &env.published,
                    loss,
                )?);
            }
            // Complete the same notice before import and before any release.
            // The lab records positions only, never terminal data.
            record(
                &dir.join("loss-0.json"),
                &json!({"birth":birth,"unit":unit,"provisional":false,
                "gap":[loss.from,loss.resume],"lost":loss.resume-loss.from}),
            )?;
            self.waiting = None;
            self.losses.push(loss);
        }
        let (next, cache) = if let Some(reader) = &mut self.reader {
            self.raw_transferred += bytes.len();
            let converted = reader.feed(env.from, &bytes)?;
            self.history.update(&converted);
            self.out += converted.len() as u64;
            let lost_second = cut && !self.losses.is_empty();
            (
                reader.checkpoint(),
                cache(reader, env.origin, &guide, lost_second),
            )
        } else {
            if env.loss.is_none() {
                require(env.from == env.published.out, "wrong converted offset")?;
                if let Some(point) = &cooked {
                    point.verify_append(&env.published, &bytes, &env.proof)?;
                } else {
                    require(bytes.is_empty(), "partial converted data")?;
                }
            }
            self.history.update(&bytes);
            self.out += bytes.len() as u64;
            self.cooked_transferred += bytes.len();
            (cooked, env.cache.unwrap())
        };
        let partial = next.is_none();
        let point = next.unwrap_or_else(|| env.published.clone());
        require(
            self.out <= LIMIT as u64
                && (partial || (self.out == point.out && point.raw == env.seen as u64)),
            "image history discontinuity",
        )?;
        write_frame(s, &(&point, env.proof))?;
        let phase = match env.seen {
            0 => "idle",
            n if n == guide.first && !partial => "first",
            n if n == guide.half && partial => "partial",
            n if n == guide.end + 4 && cut && !partial => "live",
            n if n == guide.end && !partial && !self.losses.is_empty() => "recovered",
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
        let hash = self.history.clone().finalize();
        if phase == "complete" && self.exact.is_none() {
            self.exact = Some(
                hash == Sha256::new()
                    .chain_update(expected)
                    .chain_update(super::picture_input::text(guide.text))
                    .finalize(),
            );
        }
        let digest = format!("{hash:x}");
        let extractor_pid = if on_holder {
            row["holder"]["pid"].clone()
        } else {
            json!(std::process::id())
        };
        let gap = self.losses.last();
        let skipped = gap.map_or(0, |g| g.resume - g.evicted_to);
        let receipt = json!({"phase":phase,"seen":env.seen,"raw_safe":point.raw,"out":point.out,
            "origin":env.origin,"last_id":point.last_id,"partial":partial,"cached":cache.count,
            "pixels_ok":cache.valid,"missing_first":cache.missing_first,"exact":self.exact,"digest":digest,"evicted":env.lost,"resumed_from":self.resumed_from,
            "unit":if on_holder {"converted"} else {"raw"},"gap":gap.map(|g|[g.from,g.resume]),
            "lost":gap.map_or(0,|g|g.resume-g.from),"skipped":skipped,"notices":self.losses.len(),
            "input_hold":gap.map(|_|"unproven terminal state after output loss"),
            "pending":env.pending,"cooked_transferred":self.cooked_transferred,
            "raw_transferred":self.raw_transferred,"host_rss":os::resources()?.0,"extractor_pid":extractor_pid});
        self.previous = Some(point);
        Ok(receipt)
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn quiet_seat_notifies_once_with_no_payload_and_then_accepts_live_output() {
        for on_holder in [false, true] {
            let id = Uuid::new_v4();
            let birth = *id.as_bytes();
            let dir = env::temp_dir().join(format!("bt291-{id}"));
            fs::create_dir(&dir).unwrap();
            record(&dir.join("probe-images"), &input().0).unwrap();
            let mut capture = Capture::open(&dir, birth, on_holder).unwrap();
            capture.bytes(b"~gone");
            capture.backlog.evict_prefix(birth, 5).unwrap();
            let capture = Mutex::new(capture);
            let mut receiver = Receiver::default();
            let mut ahead = None;
            let row = json!({"seats":[{"birth":id}]});
            let (mut host, mut holder) = os::Link::pair().unwrap();
            let mut exchange = || {
                thread::scope(|scope| {
                    let send = scope.spawn(|| transfer(&mut holder, &capture, &mut ahead));
                    let receipt = receiver.receive(&mut host, &dir, &row, on_holder).unwrap();
                    send.join().unwrap().unwrap();
                    receipt
                })
            };
            let first = exchange();
            assert_eq!(first["gap"], json!([0, 5]));
            assert_eq!(first["lost"], 5);
            assert_eq!(first["raw_safe"], 5);
            assert_eq!(first["raw_transferred"], 0);
            assert_eq!(first["cooked_transferred"], 0);
            assert!(first["input_hold"].is_string());
            assert_eq!(first["notices"], 1);
            let notice: Value = read(&dir.join("loss-0.json")).unwrap();
            assert_eq!(notice["birth"], row["seats"][0]["birth"]);
            assert_eq!(notice["gap"], first["gap"]);
            assert_eq!(notice["unit"], if on_holder { "converted" } else { "raw" });
            assert_eq!(exchange()["notices"], 1);
            capture.lock().unwrap().bytes(b"live");
            let end = exchange();
            assert_eq!(end["digest"], format!("{:x}", Sha256::digest(b"live")));
            assert_eq!(end["notices"], 1);
            assert_eq!(end["input_hold"], first["input_hold"]);
            assert_eq!(end["raw_safe"], 9);
            assert_eq!(capture.lock().unwrap().backlog.pending(birth), 0);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn invalid_loss_does_not_publish_a_notice_or_advance_the_backlog() {
        let id = Uuid::new_v4();
        let birth = *id.as_bytes();
        let dir = env::temp_dir().join(format!("bt291-{id}"));
        fs::create_dir(&dir).unwrap();
        record(&dir.join("probe-images"), &input().0).unwrap();
        let mut capture = Capture::open(&dir, birth, false).unwrap();
        capture.bytes(b"~dropped\x1b[0mkept");
        capture.backlog.evict_prefix(birth, 10).unwrap();
        let row = json!({"seats":[{"birth":id}]});
        let retained = capture.backlog.pending(birth);
        for corrupt in ["interval", "payload", "seen"] {
            let (mut packet, _, mut bytes) = capture.snapshot(None).unwrap();
            assert_eq!(bytes, b"kept");
            packet.proof = packet.published.loss_proof(packet.loss.unwrap(), &bytes);
            match corrupt {
                "interval" => packet.loss.as_mut().unwrap().evicted_to -= 1,
                "payload" => bytes[0] ^= 1,
                "seen" => packet.seen += 1,
                _ => unreachable!(),
            }
            let (mut host, mut holder) = os::Link::pair().unwrap();
            write_frame(&mut holder, &Offer::Data(&packet)).unwrap();
            holder.write_all(&bytes).unwrap();
            let mut receiver = Receiver::default();
            assert!(receiver.receive(&mut host, &dir, &row, false).is_err());
            drop(host);
            assert_eq!(holder.read(&mut [0]).unwrap(), 0);
            assert_eq!(capture.backlog.pending(birth), retained);
            assert!(!dir.join("loss-0.json").exists(), "{corrupt}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_invalid_wait_cannot_replace_or_retract_a_reported_gap() {
        let id = Uuid::new_v4();
        let dir = env::temp_dir().join(format!("bt291-{id}"));
        fs::create_dir(&dir).unwrap();
        record(&dir.join("probe-images"), &input().0).unwrap();
        let row = json!({"seats":[{"birth":id}]});
        let capture = Capture::open(&dir, *id.as_bytes(), false).unwrap();
        let published = &capture.published;
        let mut receiver = Receiver::default();
        let mut send = |offer: Offer<Envelope>| {
            let (mut host, mut holder) = os::Link::pair().unwrap();
            write_frame(&mut holder, &offer).unwrap();
            holder.shutdown(std::net::Shutdown::Write).unwrap();
            let r = receiver.receive(&mut host, &dir, &row, false);
            drop(host);
            assert_eq!(holder.read(&mut [0]).unwrap(), 0);
            r
        };
        let wait = |end, converted| Offer::Waiting {
            published: published.clone(),
            evicted_to: end,
            proof: waiting_proof(published, end, converted),
        };
        assert!(send(wait(0, false)).is_err());
        assert!(send(wait(5, true)).is_err());
        assert!(!dir.join("loss-0.json").exists());
        send(wait(5, false)).unwrap();
        let record = fs::read(dir.join("loss-0.json")).unwrap();
        assert!(send(wait(4, false)).is_err());
        let (mut clean, _, _) = capture.snapshot(None).unwrap();
        clean.proof = published.proof(0, &[]);
        assert!(send(Offer::Data(clean)).is_err());
        assert_eq!(fs::read(dir.join("loss-0.json")).unwrap(), record);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn waiting_reports_and_extends_one_gap_without_acknowledging_it() {
        for on_holder in [false, true] {
            let id = Uuid::new_v4();
            let birth = *id.as_bytes();
            let dir = env::temp_dir().join(format!("bt291-{id}"));
            fs::create_dir(&dir).unwrap();
            record(&dir.join("probe-images"), &input().0).unwrap();
            let mut capture = Capture::open(&dir, birth, on_holder).unwrap();
            capture.bytes(b"~\x1b[38;5;");
            capture.backlog.evict_prefix(birth, 5).unwrap();
            let capture = Mutex::new(capture);
            let mut receiver = Receiver::default();
            let mut ahead = None;
            let row = json!({"seats":[{"birth":id}]});
            let (mut host, mut holder) = os::Link::pair().unwrap();
            let mut exchange = || {
                thread::scope(|scope| {
                    let send = scope.spawn(|| transfer(&mut holder, &capture, &mut ahead));
                    let r = receiver.receive(&mut host, &dir, &row, on_holder).unwrap();
                    send.join().unwrap().unwrap();
                    r
                })
            };
            for end in [5, 5, 6] {
                if end == 6 {
                    capture
                        .lock()
                        .unwrap()
                        .backlog
                        .evict_prefix(birth, 1)
                        .unwrap();
                }
                let r = exchange();
                assert_eq!(r["phase"], "waiting");
                assert_eq!(r["gap"], json!([0, end]));
                assert_eq!(r["lost"], end);
                assert_eq!(r["notices"], 1);
                assert!(r["input_hold"].is_string());
                let event: Value = read(&dir.join("loss-0.json")).unwrap();
                assert_eq!(event["gap"], r["gap"]);
                assert_eq!(event["provisional"], true);
                assert_eq!(event["unit"], if on_holder { "converted" } else { "raw" });
                let c = capture.lock().unwrap();
                assert_eq!(c.published.raw, 0);
                assert_eq!(c.backlog.pending(birth), 8 - end);
            }
            capture.lock().unwrap().bytes(b"45mok");
            let recovered = exchange();
            assert_eq!(recovered["gap"], json!([0, 11]));
            assert_eq!(recovered["skipped"], 5);
            assert_eq!(recovered["notices"], 1);
            assert_eq!(recovered["digest"], format!("{:x}", Sha256::digest(b"ok")));
            assert!(recovered["input_hold"].is_string());
            let event: Value = read(&dir.join("loss-0.json")).unwrap();
            assert_eq!(event["provisional"], false);
            assert_eq!(event["lost"], 11);
            assert_eq!(capture.lock().unwrap().backlog.pending(birth), 0);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_second_partial_osc_after_loss_is_read_once_and_not_released_early() {
        let id = Uuid::new_v4();
        let birth = *id.as_bytes();
        let dir = env::temp_dir().join(format!("bt291-{id}"));
        fs::create_dir(&dir).unwrap();
        record(&dir.join("probe-images"), &input().0).unwrap();
        let mut capture = Capture::open(&dir, birth, false).unwrap();
        capture.bytes(b"~\x1b[38;5;");
        capture.backlog.evict_prefix(birth, 5).unwrap();
        let capture = Mutex::new(capture);
        let mut receiver = Receiver::default();
        let mut offset = None;
        let row = json!({"seats":[{"birth":id}]});
        let (mut host, mut holder) = os::Link::pair().unwrap();
        let mut exchange = || {
            thread::scope(|scope| {
                let send = scope.spawn(|| transfer(&mut holder, &capture, &mut offset));
                let r = receiver.receive(&mut host, &dir, &row, false).unwrap();
                send.join().unwrap().unwrap();
                r
            })
        };
        let waiting = exchange();
        assert_eq!(waiting["phase"], "waiting");
        assert!(waiting["input_hold"].is_string());
        assert_eq!(waiting["gap"], json!([0, 5]));
        assert_eq!(waiting["notices"], 1);
        capture.lock().unwrap().bytes(b"45mok\x1b]0;");
        let retained = capture.lock().unwrap().backlog.pending(birth);
        let first = exchange();
        assert_eq!(first["notices"], 1);
        assert_eq!(first["partial"], true);
        assert_eq!(first["raw_safe"], 0);
        // No receipt has advanced the published position. A *different*
        // owner would still have to start with this loss and suffix.
        assert!(capture
            .lock()
            .unwrap()
            .snapshot(None)
            .unwrap()
            .0
            .loss
            .is_some());
        let repeat = exchange();
        assert_eq!(repeat["notices"], 1);
        assert_eq!(repeat["raw_transferred"], first["raw_transferred"]);
        assert_eq!(capture.lock().unwrap().backlog.pending(birth), retained);
        capture.lock().unwrap().bytes(b"more\x07after");
        let end = exchange();
        assert_eq!(end["partial"], false);
        assert_eq!(end["notices"], 1);
        assert_eq!(
            end["digest"],
            format!("{:x}", Sha256::digest(b"ok\x1b]0;more\x07after"))
        );
        assert_eq!(capture.lock().unwrap().backlog.pending(birth), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
