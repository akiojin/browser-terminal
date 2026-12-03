#!/usr/bin/env node
// Generate the tray icons without any image tooling: a ">_" glyph
// drawn from a tiny bitmap and encoded as PNG by hand (zlib is in
// the Node stdlib). Three outputs, one per platform convention:
//
//   assets/tray-icon.png        colour icon (dark square, green
//                               glyph) — used by systray2 on Linux.
//   assets/tray-icon.ico        the same colour icon, PNG-compressed
//                               ICO entry (Vista+) — Windows tray.
//   assets/tray-icon-macos.png  macOS template image: the glyph in
//                               a rounded-rectangle outline (like a
//                               terminal window), black with alpha
//                               only, transparent background, 36x36
//                               px shown at 18x18 pt (@2x). The
//                               Swift helper marks it isTemplate =
//                               true, so the system renders it
//                               monochrome and inverts it for
//                               light/dark menu bars, like other
//                               macOS menu bar icons.
//
//   node scripts/generate-tray-icons.js

'use strict';

const fs = require('fs');
const path = require('path');
const zlib = require('zlib');

// --- CRC32 (PNG chunks) -----------------------------------------------------
const crcTable = [];
for (let n = 0; n < 256; n++) {
  let c = n;
  for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  crcTable[n] = c >>> 0;
}
function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const body = Buffer.concat([Buffer.from(type, 'ascii'), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(body));
  return Buffer.concat([len, body, crc]);
}

function encodePng(width, height, rgba) {
  const raw = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) {
    raw[y * (width * 4 + 1)] = 0; // filter: none
    rgba.copy(raw, y * (width * 4 + 1) + 1, y * width * 4, (y + 1) * width * 4);
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // color type RGBA
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ]);
}

// --- Glyph ------------------------------------------------------------------
// 5x7 bitmaps for ">" and "_".
const GLYPHS = {
  '>': ['11000', '01100', '00110', '00011', '00110', '01100', '11000'],
  _: ['00000', '00000', '00000', '00000', '00000', '00000', '11111'],
};

function drawIcon(size) {
  const px = Buffer.alloc(size * size * 4);
  const bg = [30, 30, 30, 255];
  const fg = [80, 230, 120, 255];
  for (let i = 0; i < size * size; i++) px.set(bg, i * 4);
  const text = '>_';
  const glyphW = 5;
  const glyphH = 7;
  const gap = 1;
  const totalW = text.length * glyphW + (text.length - 1) * gap;
  const scale = Math.max(1, Math.floor(size / 16));
  const x0 = Math.floor((size - totalW * scale) / 2);
  const y0 = Math.floor((size - glyphH * scale) / 2);
  [...text].forEach((ch, gi) => {
    const rows = GLYPHS[ch];
    for (let y = 0; y < glyphH; y++) {
      for (let x = 0; x < glyphW; x++) {
        if (rows[y][x] !== '1') continue;
        for (let dy = 0; dy < scale; dy++) {
          for (let dx = 0; dx < scale; dx++) {
            const pxX = x0 + (gi * (glyphW + gap) + x) * scale + dx;
            const pxY = y0 + y * scale + dy;
            px.set(fg, (pxY * size + pxX) * 4);
          }
        }
      }
    }
  });
  return px;
}

// Coverage mask (0/1 per pixel) of the ">_" glyph on a size x size
// canvas, shared by the template icon renderer.
function glyphMask(size, scale) {
  const mask = new Uint8Array(size * size);
  const text = '>_';
  const glyphW = 5;
  const glyphH = 7;
  const gap = 1;
  const totalW = text.length * glyphW + (text.length - 1) * gap;
  const x0 = Math.floor((size - totalW * scale) / 2);
  const y0 = Math.floor((size - glyphH * scale) / 2);
  [...text].forEach((ch, gi) => {
    const rows = GLYPHS[ch];
    for (let y = 0; y < glyphH; y++) {
      for (let x = 0; x < glyphW; x++) {
        if (rows[y][x] !== '1') continue;
        for (let dy = 0; dy < scale; dy++) {
          for (let dx = 0; dx < scale; dx++) {
            const pxX = x0 + (gi * (glyphW + gap) + x) * scale + dx;
            const pxY = y0 + y * scale + dy;
            if (pxX >= 0 && pxX < size && pxY >= 0 && pxY < size) mask[pxY * size + pxX] = 1;
          }
        }
      }
    }
  });
  return mask;
}

// Coverage mask (0/1 per pixel) of a rounded-rectangle outline on
// a hi x hi canvas — the frame around the glyph, drawn like a
// terminal window's border. Geometry is in final-icon pixels and
// scaled by the supersampling factor: the frame is inset 2 px from
// the canvas edge, its line is 3 px wide (1.5 pt at display size,
// heavy enough to survive the 18 pt menu bar slot) and its corners
// have a 6 px radius. Distances are measured with the standard
// rounded-box SDF at pixel centres.
function frameMask(hi, ss) {
  const inset = 2 * ss;
  const line = 3 * ss;
  const radius = 6 * ss;
  const c = hi / 2;
  const outerHalf = hi / 2 - inset;
  const innerHalf = outerHalf - line;
  const innerRadius = Math.max(radius - line, 0);
  const dist = (x, y, half, r) => {
    const qx = Math.abs(x - c) - (half - r);
    const qy = Math.abs(y - c) - (half - r);
    return Math.hypot(Math.max(qx, 0), Math.max(qy, 0)) + Math.min(Math.max(qx, qy), 0) - r;
  };
  const mask = new Uint8Array(hi * hi);
  for (let y = 0; y < hi; y++) {
    for (let x = 0; x < hi; x++) {
      const px = x + 0.5;
      const py = y + 0.5;
      if (dist(px, py, outerHalf, radius) <= 0 && dist(px, py, innerHalf, innerRadius) > 0) {
        mask[y * hi + x] = 1;
      }
    }
  }
  return mask;
}

// --- Update badge -------------------------------------------------------------
// A filled disc in the top-right corner with a "!" — shown when an
// update is available so the user notices without opening the menu.
// Colour icons: orange disc, white bang. Template icons: the disc
// is alpha and the bang is knocked OUT of it (template artwork is
// alpha-only; a transparent bang inside a solid disc reads in both
// light and dark menu bars).

const BANG = ['0110', '0110', '0110', '0110', '0110', '0000', '0110']; // 4x7, 2-wide bar (reads even at menu-bar size)

function badgeGeometry(size) {
  // Disc centre/radius in final-icon pixels.
  return { cx: size - Math.round(size * 0.24), cy: Math.round(size * 0.24), r: Math.round(size * 0.23) };
}

function drawColourBadge(px, size) {
  const { cx, cy, r } = badgeGeometry(size);
  const disc = [242, 140, 0, 255];
  const bang = [255, 255, 255, 255];
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      if (Math.hypot(x + 0.5 - cx, y + 0.5 - cy) <= r) px.set(disc, (y * size + x) * 4);
    }
  }
  const scale = Math.max(1, Math.round(r / 5));
  const bw = 4 * scale;
  const bh = 7 * scale;
  const x0 = cx - Math.floor(bw / 2);
  const y0 = cy - Math.floor(bh / 2);
  for (let gy = 0; gy < 7; gy++) {
    for (let gx = 0; gx < 4; gx++) {
      if (BANG[gy][gx] !== '1') continue;
      for (let dy = 0; dy < scale; dy++) {
        for (let dx = 0; dx < scale; dx++) {
          const X = x0 + gx * scale + dx;
          const Y = y0 + gy * scale + dy;
          if (X >= 0 && X < size && Y >= 0 && Y < size) px.set(bang, (Y * size + X) * 4);
        }
      }
    }
  }
  return px;
}

function drawIconWithBadge(size) {
  return drawColourBadge(drawIcon(size), size);
}

// Badge masks at supersampled resolution: disc filled, bang empty.
function badgeMasks(hi, ss) {
  const size = hi / ss;
  const { cx, cy, r } = badgeGeometry(size);
  const disc = new Uint8Array(hi * hi);
  const bang = new Uint8Array(hi * hi);
  const CCx = cx * ss;
  const CCy = cy * ss;
  const RR = r * ss;
  for (let y = 0; y < hi; y++) {
    for (let x = 0; x < hi; x++) {
      if (Math.hypot(x + 0.5 - CCx, y + 0.5 - CCy) <= RR) disc[y * hi + x] = 1;
    }
  }
  const scale = Math.max(1, Math.round(RR / 5));
  const bw = 4 * scale;
  const bh = 7 * scale;
  const x0 = Math.round(CCx - bw / 2);
  const y0 = Math.round(CCy - bh / 2);
  for (let gy = 0; gy < 7; gy++) {
    for (let gx = 0; gx < 4; gx++) {
      if (BANG[gy][gx] !== '1') continue;
      for (let dy = 0; dy < scale; dy++) {
        for (let dx = 0; dx < scale; dx++) {
          const X = x0 + gx * scale + dx;
          const Y = y0 + gy * scale + dy;
          if (X >= 0 && X < hi && Y >= 0 && Y < hi) bang[Y * hi + X] = 1;
        }
      }
    }
  }
  return { disc, bang };
}

// macOS template image: RGB stays black everywhere and the artwork
// lives in the alpha channel only; the system supplies the actual
// colour (black on light menu bars, white on dark ones). The
// artwork is the ">_" glyph inside the rounded frame, so the icon
// reads as a tiny terminal window instead of a bare glyph.
// Rendered from a 4x supersampled mask so the edges come out
// anti-aliased instead of blocky at menu bar size. The glyph scale
// shrinks vs. the unframed icon so the glyph keeps clear padding
// inside the frame (frame inner edge to glyph: 2 px at final size).
function drawTemplateIcon(size, withBadge = false) {
  const SS = 4;
  const hi = size * SS;
  const scale = Math.max(1, Math.floor(hi / 18));
  const glyph = glyphMask(hi, scale);
  const frame = frameMask(hi, SS);
  const badge = withBadge ? badgeMasks(hi, SS) : null;
  const px = Buffer.alloc(size * size * 4); // all zeroes: transparent black
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      let covered = 0;
      let knocked = 0;
      for (let dy = 0; dy < SS; dy++) {
        for (let dx = 0; dx < SS; dx++) {
          const i = (y * SS + dy) * hi + (x * SS + dx);
          if (badge && badge.bang[i]) { knocked++; continue; }
          if (glyph[i] || frame[i] || (badge && badge.disc[i])) covered++;
        }
      }
      const a = knocked === SS * SS ? 0 : Math.round((covered / (SS * SS)) * 255);
      if (a > 0) px[(y * size + x) * 4 + 3] = a;
    }
  }
  return px;
}

function main() {
  const assetsDir = path.join(__dirname, '..', 'assets');
  fs.mkdirSync(assetsDir, { recursive: true });

  const size = 32;
  const png = encodePng(size, size, drawIcon(size));
  fs.writeFileSync(path.join(assetsDir, 'tray-icon.png'), png);

  // ICO: header + one PNG-compressed entry.
  const header = Buffer.alloc(6 + 16);
  header.writeUInt16LE(0, 0); // reserved
  header.writeUInt16LE(1, 2); // type: icon
  header.writeUInt16LE(1, 4); // image count
  header[6] = size; // width
  header[7] = size; // height
  header[8] = 0; // palette colors
  header[9] = 0; // reserved
  header.writeUInt16LE(1, 10); // color planes
  header.writeUInt16LE(32, 12); // bits per pixel
  header.writeUInt32LE(png.length, 14);
  header.writeUInt32LE(header.length, 18);
  fs.writeFileSync(path.join(assetsDir, 'tray-icon.ico'), Buffer.concat([header, png]));

  // Update-badge variants (shown when an update is available).
  const badgePng = encodePng(size, size, drawIconWithBadge(size));
  fs.writeFileSync(path.join(assetsDir, 'tray-icon-update.png'), badgePng);
  const badgeHeader = Buffer.from(header);
  badgeHeader.writeUInt32LE(badgePng.length, 14);
  fs.writeFileSync(path.join(assetsDir, 'tray-icon-update.ico'), Buffer.concat([badgeHeader, badgePng]));

  // macOS template image: 36x36 px, displayed at 18x18 pt (@2x) by
  // the Swift helper.
  const macSize = 36;
  const macPng = encodePng(macSize, macSize, drawTemplateIcon(macSize));
  fs.writeFileSync(path.join(assetsDir, 'tray-icon-macos.png'), macPng);
  const macBadgePng = encodePng(macSize, macSize, drawTemplateIcon(macSize, true));
  fs.writeFileSync(path.join(assetsDir, 'tray-icon-macos-update.png'), macBadgePng);

  console.log(
    `wrote assets/tray-icon.png (${png.length} bytes), assets/tray-icon.ico, ` +
      `assets/tray-icon-macos.png (${macPng.length} bytes) and the -update badge variants`,
  );
}

main();
