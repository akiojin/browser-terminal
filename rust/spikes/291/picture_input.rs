//! Fixed test program input. Real PNGs with distinct contents, a BEL and
//! an ST terminator. No filesystem access or terminal escape fixtures on disk.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize, Clone)]
pub struct Guide {
    pub first: usize,
    pub half: usize,
    pub end: usize,
    pub text: usize,
    pub hashes: [String; 3],
}

// Printable, position-dependent bytes. No CR/LF translation, OSC or
// counter markers. The receiver compares all bytes, including the prefix
// that will have fallen outside the final 64 KiB verification tail.
pub fn text(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| b'a' + ((i ^ (i >> 13)) % 26) as u8)
        .collect()
}

pub fn input() -> (Guide, [Vec<u8>; 3]) {
    let png = |color| {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, 256, 256);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_compression(png::Compression::NoCompression);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[color, 33, 166, 255].repeat(256 * 256))
            .unwrap();
        file
    };
    let images = [png(32), png(96), png(224)];
    let hashes = images
        .each_ref()
        .map(|v| format!("{:x}", Sha256::digest(v)));
    let [a, b, c] = images.map(|v| STANDARD.encode(v));
    let (left, right) = b.split_at(b.len() / 2);
    // '~' is the start marker in the counter's otherwise numeric stream.
    let first = format!("~before\x1b]1337;File=inline=1:{a}\x07between").into_bytes();
    let half = format!("\x1b]1337;File=inline=1:{left}").into_bytes();
    let rest = format!("{right}\x1b\\next\x1b]1337;File=inline=1:{c}\x07after").into_bytes();
    let guide = Guide {
        first: first.len(),
        half: first.len() + half.len(),
        end: first.len() + half.len() + rest.len(),
        text: 0,
        hashes,
    };
    (guide, [first, half, rest])
}

// Keep image 2 interrupted. The lost mode change must not be inferred
// from the later redraw. Leave enough text to exceed the verification tail.
#[cfg(target_os = "macos")]
pub fn cut_input() -> (Guide, [Vec<u8>; 3]) {
    let (mut guide, mut parts) = input();
    let rest = &mut parts[2];
    let pos = rest.windows(2).position(|w| w == b"\x1b\\").unwrap() + 2 + "next".len();
    let insert = format!(
        "\x1b[?2004h\x1b[38;5;45m彩abcdef{}\x1b[0m\x1b[2J\x1b[H",
        "p".repeat(65536)
    );
    guide.end += insert.len();
    rest.splice(pos..pos, insert.bytes());
    (guide, parts)
}
