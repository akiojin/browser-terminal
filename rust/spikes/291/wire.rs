//! Measure the REAL PTY output between two printable sentinels. A missing
//! or rewritten OSC is a result, never replaced with the fixture bytes.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

fn workload(dir: &Path) -> io::Result<Option<usize>> {
    let path = dir.join("probe-large");
    if !path.is_file() {
        return Ok(None);
    }
    let n = fs::read_to_string(path)?
        .parse::<usize>()
        .map_err(io::Error::other)?;
    require(n <= 9 * 1024 * 1024, "oversized text probe")?;
    Ok(Some(n))
}

fn sample() -> (Vec<u8>, Vec<u8>) {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 1, 1);
    encoder.set_color(png::ColorType::Rgba);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[40, 80, 160, 255])
        .unwrap();
    let osc = format!("\x1b]1337;File=inline=1:{}\x07", STANDARD.encode(&png));
    (png, osc.into_bytes())
}

pub fn enable_vt() -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::*;
        // SAFETY: this test child owns its console output, and mode is
        // writable for GetConsoleMode. Fail if VT output is unavailable.
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0;
            if GetConsoleMode(h, &mut mode) == 0
                || SetConsoleMode(
                    h,
                    mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

pub fn emit(out: &mut impl Write) -> io::Result<()> {
    enable_vt()?;
    let text = workload(Path::new("."))?;
    let [first, left, right] = if text.is_some() {
        picture_input::input().1
    } else {
        let (_, mut osc) = sample();
        let right = osc.split_off(osc.len() / 2);
        [vec![], osc, right]
    };
    out.write_all(b"~L")?;
    out.flush()?;
    thread::sleep(Duration::from_millis(150));
    if !first.is_empty() {
        out.write_all(&first)?;
        out.flush()?;
        thread::sleep(Duration::from_millis(250));
    }
    out.write_all(&left)?;
    out.flush()?;
    fs::write("wire-half", [])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !Path::new("finish-wire").is_file() {
        require(Instant::now() < deadline, "wire timeout")?;
        thread::sleep(Duration::from_millis(20));
    }
    if Path::new("probe-screen").is_file() {
        // Give the renderer time to emit the coloured glyphs before
        // clearing the screen. It is free to rewrite these sequences.
        let i = right.windows(2).position(|w| w == b"\x1b\\").unwrap() + 2;
        out.write_all(&right[..i])?;
        out.write_all("\x1b[?2004h\x1b[31m彩abcdef\x1b[0m".as_bytes())?;
        out.flush()?;
        thread::sleep(Duration::from_millis(250));
        out.write_all(b"\x1b[2J\x1b[H")?;
        out.write_all(&right[i..])?;
    } else {
        out.write_all(&right)?;
    }
    if let Some(len) = text {
        out.write_all(&picture_input::text(len))?;
        out.flush()?;
        thread::sleep(Duration::from_millis(250));
    }
    out.write_all(b"R~")?;
    out.flush()
}

#[derive(Default)]
pub struct Extractor {
    images: Images,
    converted: Vec<u8>,
    consumed: usize,
    raw: Vec<u8>,
    last: Option<(usize, Value)>,
    screen: Option<Value>,
}
impl Extractor {
    fn observe(&mut self, bytes: &[u8], text: Option<usize>) -> Value {
        if let Some((n, last)) = &self.last {
            if *n == bytes.len() {
                return last.clone();
            }
        }
        self.feed(bytes);
        let marker = b"\x1b]7373;bt;image;";
        let refs = self
            .converted
            .windows(marker.len())
            .filter(|w| *w == marker)
            .count();
        let result = if let Some(n) = text {
            let (guide, parts) = picture_input::input();
            let expected = parts.concat();
            let pixels = guide.hashes.iter().enumerate().all(|(i, hash)| {
                self.images
                    .get(i as u64 + 1)
                    .is_some_and(|img| format!("{:x}", Sha256::digest(&*img.bytes)) == *hash)
            });
            let exact = bytes.starts_with(&expected);
            json!({"extractor":std::process::id(),"size":bytes.len(),"large":true,
                "prefix": bytes==&expected[..guide.half], "first":bytes==&expected[..guide.first],
                "images_intact":exact,"intact":exact && bytes[guide.end..]==picture_input::text(n),
                "pixels":pixels,"references":refs,"converted":self.converted.len(),
                "duplicate":self.images.get(4).is_some()})
        } else {
            let (png, osc) = sample();
            json!({"extractor":std::process::id(),"size":bytes.len(),
            "osc_prefix":bytes.windows(7).any(|w| w==b"\x1b]1337;"),
            "intact":bytes.windows(osc.len()).any(|w|w==osc),
            "pixels":self.images.get(1).is_some_and(|i|*i.bytes==png),
            "references":refs,
            "duplicate":self.images.get(2).is_some()})
        };
        self.last = Some((bytes.len(), result.clone()));
        result
    }
    fn feed(&mut self, bytes: &[u8]) {
        self.converted
            .extend(self.images.lift(&bytes[self.consumed..]));
        self.consumed = bytes.len();
    }
    pub fn receive(
        &mut self,
        s: &mut os::Link,
        on_holder: bool,
        screen: bool,
    ) -> io::Result<Value> {
        let packet: Packet = frame(s)?;
        let mut result = match packet.payload {
            Payload::Result(row, sample) if on_holder => {
                if let Some(bytes) = sample {
                    require(
                        screen && packet.complete && self.screen.is_none(),
                        "unexpected screen sample",
                    )?;
                    self.converted = bytes;
                }
                row
            }
            Payload::Raw(len) if !on_holder && len <= LIMIT - self.raw.len() => {
                let mut data = std::mem::take(&mut self.raw);
                let start = data.len();
                data.resize(start + len, 0);
                s.read_exact(&mut data[start..])?;
                let result = self.observe(&data, packet.text);
                self.raw = data;
                result
            }
            _ => return Err(io::Error::other("invalid image probe")),
        };
        if screen && packet.complete {
            // The extra SGR, UTF-8 and redraw are intentional. Equality
            // with the plain three-image workload is not a measurement.
            result.as_object_mut().unwrap().remove("images_intact");
            result.as_object_mut().unwrap().remove("intact");
            if self.screen.is_none() {
                let raw = (!on_holder).then_some(self.raw.as_slice());
                self.screen = Some(renderer::compare(raw, &self.converted)?);
            }
            result["screen"] = self.screen.clone().unwrap();
        }
        result["started"] = json!(packet.started);
        result["complete"] = json!(packet.complete);
        Ok(result)
    }
}

// Distinct control frame. Raw bytes are never part of a link record.
// Bounded measuring instrument, independent of the replay FIFO. Send
// only actual new PTY bytes outside the bounded metadata frame.
const LIMIT: usize = 12 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
enum Payload {
    Raw(usize),
    Result(Value, Option<Vec<u8>>),
}
#[derive(Serialize, Deserialize)]
pub struct Packet {
    text: Option<usize>,
    started: bool,
    complete: bool,
    payload: Payload,
}

pub struct Capture {
    screen: bool,
    text: Option<usize>,
    data: Vec<u8>,
    start: Option<usize>,
    pub complete: bool,
    extractor: Option<Extractor>,
}
impl Capture {
    pub fn new(dir: &Path, on_holder: bool) -> io::Result<Self> {
        Ok(Self {
            screen: dir.join("probe-screen").is_file(),
            text: workload(dir)?,
            data: vec![],
            start: None,
            complete: false,
            extractor: on_holder.then(Extractor::default),
        })
    }
    pub fn push(&mut self, bytes: &[u8]) {
        if self.complete {
            return;
        }
        let previous = self.data.len().saturating_sub(1);
        self.data
            .extend_from_slice(&bytes[..bytes.len().min(LIMIT - self.data.len())]);
        if self.start.is_none() {
            self.start = self.data.windows(2).position(|w| w == b"~L").map(|i| i + 2);
            if self.start.is_none() {
                self.data.drain(..self.data.len().saturating_sub(1));
                return;
            }
        }
        let start = self.start.unwrap();
        let scan = previous.max(start);
        if let Some(end) = self.data[scan..].windows(2).position(|w| w == b"R~") {
            self.data.truncate(scan + end);
            self.complete = true;
        }
        let end = self.end_index();
        if let Some(reader) = &mut self.extractor {
            reader.feed(&self.data[start..end]);
        }
    }
    fn end_index(&self) -> usize {
        let start = self.start.unwrap_or(self.data.len());
        // A trailing R could be the first byte of the closing sentinel.
        if !self.complete && self.data[start..].ends_with(b"R") {
            self.data.len() - 1
        } else {
            self.data.len()
        }
    }
    pub fn packet(&mut self, offset: &mut usize) -> (Packet, Vec<u8>) {
        let start = self.start.unwrap_or(self.data.len());
        let end = self.end_index();
        let data = &self.data[start..end];
        let (payload, bytes) = match &mut self.extractor {
            Some(observer) => {
                let row = observer.observe(data, self.text);
                // Send the compact converted control once per connection.
                // Never persist the sample in a link record.
                let sample = (self.screen && self.complete && *offset == 0).then(|| {
                    *offset = data.len();
                    observer.converted.clone()
                });
                (Payload::Result(row, sample), vec![])
            }
            None => {
                let part = data[*offset..].to_vec();
                *offset = data.len();
                (Payload::Raw(part.len()), part)
            }
        };
        (
            Packet {
                text: self.text,
                started: self.start.is_some(),
                complete: self.complete,
                payload,
            },
            bytes,
        )
    }
}
