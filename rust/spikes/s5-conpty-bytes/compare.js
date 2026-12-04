// compare.js: S5 comparison tool. ASCII-only source.
//
//   node compare.js dump <evidence-dir>
//       For every capture <name>.bin/.json: write <name>.escaped.txt, the
//       stream split at the recorded step offsets, bytes shown escaped
//       (\e = ESC, \r, \n, \xNN for everything else outside printable ASCII).
//   node compare.js diff <evidence-dir> <out.txt> <a> <b> [<a> <b> ...]
//       Step-by-step byte comparison of capture pairs: identical, or the
//       differing region (common prefix/suffix lengths, absolute offsets,
//       hex and escaped excerpts of what each side has in between).
//   node compare.js jp <evidence-dir> <out.txt> <name> [...]
//       Extract every [[JP<id>:...]] line and report its exact bytes and
//       whether they are valid UTF-8 for the expected string.
'use strict';
const fs = require('fs');
const path = require('path');

function load(dir, name) {
  const bytes = fs.readFileSync(path.join(dir, name + '.bin'));
  const summary = JSON.parse(fs.readFileSync(path.join(dir, name + '.json'), 'utf8'));
  const steps = summary.steps.map((s, i) => {
    const end = i + 1 < summary.steps.length ? summary.steps[i + 1].offset : bytes.length;
    return { name: s.name, start: s.offset, end, bytes: bytes.subarray(s.offset, end) };
  });
  return { name, bytes, summary, steps };
}

function esc(buf) {
  let out = '';
  for (const b of buf) {
    if (b === 0x1b) out += '\\e';
    else if (b === 0x0d) out += '\\r';
    else if (b === 0x0a) out += '\\n';
    else if (b === 0x5c) out += '\\\\';
    else if (b >= 0x20 && b <= 0x7e) out += String.fromCharCode(b);
    else out += '\\x' + b.toString(16).padStart(2, '0');
  }
  return out;
}

const hex = (buf) => Array.from(buf, (b) => b.toString(16).padStart(2, '0')).join(' ');

function dump(dir) {
  for (const f of fs.readdirSync(dir).filter((x) => x.endsWith('.bin')).sort()) {
    const c = load(dir, f.slice(0, -4));
    const lines = ['capture=' + c.name + ' bytes=' + c.bytes.length + ' sha256=' + c.summary.sha256, 'facts=' + c.summary.facts, ''];
    for (const s of c.steps) {
      lines.push('--- step ' + s.name + ' offsets ' + s.start + '..' + s.end + ' (' + s.bytes.length + ' bytes)');
      // One output line per LF in the stream, to keep the dump readable.
      for (const part of esc(s.bytes).split('\\n')) lines.push(part === '' ? '' : part + '\\n');
      if (lines[lines.length - 1] === '') lines.pop();
      else lines[lines.length - 1] = lines[lines.length - 1].slice(0, -2);
      lines.push('');
    }
    fs.writeFileSync(path.join(dir, c.name + '.escaped.txt'), lines.join('\n'));
  }
}

function diff(dir, outFile, names) {
  const out = [];
  for (let i = 0; i + 1 < names.length; i += 2) {
    const a = load(dir, names[i]);
    const b = load(dir, names[i + 1]);
    const whole = a.bytes.equals(b.bytes);
    out.push('=== ' + a.name + ' (' + a.bytes.length + ' bytes) vs ' + b.name + ' (' + b.bytes.length + ' bytes): ' + (whole ? 'IDENTICAL' : 'DIFFERENT'));
    for (let s = 0; s < Math.max(a.steps.length, b.steps.length); s++) {
      const x = a.steps[s];
      const y = b.steps[s];
      if (!x || !y) { out.push('  step ' + (x || y).name + ': present on one side only'); continue; }
      if (x.bytes.equals(y.bytes)) { out.push('  step ' + x.name + ': identical (' + x.bytes.length + ' bytes)'); continue; }
      let p = 0;
      while (p < x.bytes.length && p < y.bytes.length && x.bytes[p] === y.bytes[p]) p++;
      let q = 0;
      while (q < x.bytes.length - p && q < y.bytes.length - p && x.bytes[x.bytes.length - 1 - q] === y.bytes[y.bytes.length - 1 - q]) q++;
      const mx = x.bytes.subarray(p, x.bytes.length - q);
      const my = y.bytes.subarray(p, y.bytes.length - q);
      out.push('  step ' + x.name + ': DIFFERENT (' + x.bytes.length + ' vs ' + y.bytes.length + ' bytes); common prefix ' + p + ', common suffix ' + q);
      out.push('    A ' + a.name + ' @' + (x.start + p) + ' len ' + mx.length + ': ' + hex(mx.subarray(0, 96)) + (mx.length > 96 ? ' ...' : ''));
      out.push('      ' + esc(mx.subarray(0, 240)) + (mx.length > 240 ? ' ...' : ''));
      out.push('    B ' + b.name + ' @' + (y.start + p) + ' len ' + my.length + ': ' + hex(my.subarray(0, 96)) + (my.length > 96 ? ' ...' : ''));
      out.push('      ' + esc(my.subarray(0, 240)) + (my.length > 240 ? ' ...' : ''));
    }
    out.push('');
  }
  fs.writeFileSync(outFile, out.join('\n'));
  console.log(out.filter((l) => l.startsWith('===') || l.includes('DIFFERENT')).join('\n'));
}

function jp(dir, outFile, names) {
  // U+65E5 U+672C U+8A9E, space, U+30C6 U+30B9 U+30C8
  const expected = Buffer.from(String.fromCharCode(0x65e5, 0x672c, 0x8a9e, 0x20, 0x30c6, 0x30b9, 0x30c8), 'utf8');
  const out = ['expected bytes (UTF-8): ' + hex(expected), ''];
  for (const n of names) {
    const c = load(dir, n);
    let from = 0;
    for (;;) {
      const i = c.bytes.indexOf('[[JP', from, 'latin1');
      if (i < 0) break;
      const colon = c.bytes.indexOf(':', i, 'latin1');
      // The line ends ' ocp=<N> icp=<N>'. A mis-decoded line can lose one of
      // its two closing brackets, so cut at ' ocp=' and strip what is left.
      let end = c.bytes.indexOf(' ocp=', i, 'latin1');
      if (colon < 0 || end < 0) break;
      const brackets = c.bytes[end - 2] === 0x5d ? 2 : 1;
      end -= brackets;
      const id = c.bytes.subarray(i + 4, colon).toString('latin1');
      const body = c.bytes.subarray(colon + 1, end);
      let valid = true;
      try { new TextDecoder('utf-8', { fatal: true }).decode(body); } catch (e) { valid = false; }
      out.push(n + ' id=' + id + ' offset=' + (colon + 1) + ' len=' + body.length + ' valid_utf8=' + valid + ' equals_expected=' + body.equals(expected) + ' closing_brackets=' + brackets + ' ' + c.bytes.subarray(end + brackets + 1, c.bytes.indexOf('\r', end, 'latin1')).toString('latin1'));
      out.push('    bytes: ' + hex(body));
      from = end + 2;
    }
  }
  fs.writeFileSync(outFile, out.join('\n') + '\n');
  console.log(out.join('\n'));
}

// The echo of a typed line is redrawn by PSReadLine in a varying number of
// frames, so it differs run to run. `parts` splits every step at the first
// CR LF (the Enter that ends the echo) and groups the captures by the exact
// bytes of each half, so that one can see which variants are shared.
function parts(dir, outFile, names) {
  const crypto = require('crypto');
  const caps = names.map((n) => load(dir, n));
  const out = [];
  for (let s = 0; s < caps[0].steps.length; s++) {
    const stepName = caps[0].steps[s].name;
    for (const half of ['echo (up to the first CR LF)', 'output (after the first CR LF)']) {
      const groups = new Map();
      for (const c of caps) {
        const b = c.steps[s].bytes;
        const i = b.indexOf('\r\n', 0, 'latin1');
        const cut = i < 0 ? b.length : i + 2;
        const piece = half.startsWith('echo') ? b.subarray(0, cut) : b.subarray(cut);
        const key = crypto.createHash('sha256').update(piece).digest('hex').slice(0, 12) + ' len=' + piece.length;
        if (!groups.has(key)) groups.set(key, { names: [], piece });
        groups.get(key).names.push(c.name);
      }
      out.push('step ' + stepName + ' / ' + half + ': ' + groups.size + ' variant(s)');
      for (const [key, g] of groups) {
        out.push('  ' + key + ' <- ' + g.names.join(', '));
        if (!half.startsWith('echo') && groups.size > 1) out.push('      ' + esc(g.piece.subarray(0, 200)) + (g.piece.length > 200 ? ' ...' : ''));
      }
    }
    out.push('');
  }
  fs.writeFileSync(outFile, out.join('\n'));
  console.log(out.join('\n'));
}

const [mode, dir, ...rest] = process.argv.slice(2);
if (mode === 'parts') { parts(dir, rest[0], rest.slice(1)); return; }
if (mode === 'dump') dump(dir);
else if (mode === 'diff') diff(dir, rest[0], rest.slice(1));
else if (mode === 'jp') jp(dir, rest[0], rest.slice(1));
else { console.error('usage: see the header of compare.js'); process.exit(2); }
