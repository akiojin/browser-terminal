//! Measure the REAL PTY output between two printable sentinels. A missing
//! or rewritten OSC is a result, never replaced with the fixture bytes.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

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

pub fn emit(out: &mut impl Write) -> io::Result<()> {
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
    let (_, osc) = sample();
    let (left, right) = osc.split_at(osc.len() / 2);
    out.write_all(b"~L")?;
    out.flush()?;
    thread::sleep(Duration::from_millis(150));
    out.write_all(left)?;
    out.flush()?;
    fs::write("wire-half", [])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !Path::new("finish-wire").is_file() {
        require(Instant::now() < deadline, "wire timeout")?;
        thread::sleep(Duration::from_millis(20));
    }
    out.write_all(right)?;
    out.write_all(b"R~")?;
    out.flush()
}

#[derive(Default)]
pub struct Extractor {
    images: Images,
    converted: Vec<u8>,
    consumed: usize,
}
impl Extractor {
    fn observe(&mut self, bytes: &[u8]) -> Value {
        let (png, osc) = sample();
        self.feed(bytes);
        let marker = b"\x1b]7373;bt;image;";
        json!({"extractor":std::process::id(),"size":bytes.len(),
            "osc_prefix":bytes.windows(7).any(|w| w==b"\x1b]1337;"),
            "intact":bytes.windows(osc.len()).any(|w|w==osc),
            "pixels":self.images.get(1).is_some_and(|i|*i.bytes==png),
            "references":self.converted.windows(marker.len()).filter(|w|*w==marker).count(),
            "duplicate":self.images.get(2).is_some()})
    }
    fn feed(&mut self, bytes: &[u8]) {
        self.converted
            .extend(self.images.lift(&bytes[self.consumed..]));
        self.consumed = bytes.len();
    }
    pub fn receive(&mut self, s: &mut os::Link, on_holder: bool) -> io::Result<Value> {
        let packet: Packet = frame(s)?;
        let mut result = match packet.payload {
            Payload::Result(row) if on_holder => row,
            Payload::Raw(data) if !on_holder && (self.consumed..=LIMIT).contains(&data.len()) => {
                self.observe(&data)
            }
            _ => return Err(io::Error::other("invalid image probe")),
        };
        result["started"] = json!(packet.started);
        result["complete"] = json!(packet.complete);
        Ok(result)
    }
}

// Distinct control frame. Raw bytes are never part of a link record.
const LIMIT: usize = 8192;
#[derive(Serialize, Deserialize)]
enum Payload {
    Raw(Vec<u8>),
    Result(Value),
}
#[derive(Serialize, Deserialize)]
pub struct Packet {
    started: bool,
    complete: bool,
    payload: Payload,
}

pub struct Capture {
    data: Vec<u8>,
    start: Option<usize>,
    pub complete: bool,
    extractor: Option<Extractor>,
}
impl Capture {
    pub fn new(on_holder: bool) -> Self {
        Self {
            data: vec![],
            start: None,
            complete: false,
            extractor: on_holder.then(Extractor::default),
        }
    }
    pub fn push(&mut self, bytes: &[u8]) {
        if self.complete {
            return;
        }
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
        if let Some(end) = self.data[start..].windows(2).position(|w| w == b"R~") {
            self.data.truncate(start + end);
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
    pub fn packet(&mut self) -> Packet {
        let start = self.start.unwrap_or(self.data.len());
        let end = self.end_index();
        let data = &self.data[start..end];
        let payload = match &mut self.extractor {
            Some(observer) => Payload::Result(observer.observe(data)),
            None => Payload::Raw(data.to_vec()),
        };
        Packet {
            started: self.start.is_some(),
            complete: self.complete,
            payload,
        }
    }
}
