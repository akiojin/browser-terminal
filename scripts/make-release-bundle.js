#!/usr/bin/env node
// Build the release code bundle for browser-terminal:
//   dist/browser-terminal-v<version>.tar.gz
//
// The bundle contains exactly the entries an update replaces
// (src/update-core.js SWAP_ENTRIES), laid out at the archive root so
// the tray's update flow can extract and swap them in place. If a
// CI-built universal macOS tray helper is present at
// native/macos/BtTray it rides along inside native/ (the tray prefers
// the bundled binary over compiling from source).
//
// Usage: node scripts/make-release-bundle.js [--allow-dirty]
// See docs/releasing.md for the full release procedure.

'use strict';

const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');
const { SWAP_ENTRIES, codeBundleAssetName } = require('../src/update-core');

const REPO_DIR = path.join(__dirname, '..');

function main() {
  const allowDirty = process.argv.includes('--allow-dirty');
  const pkg = JSON.parse(fs.readFileSync(path.join(REPO_DIR, 'package.json'), 'utf8'));
  const version = pkg.version;
  if (!version) throw new Error('package.json has no version');

  const git = spawnSync('git', ['status', '--porcelain'], { cwd: REPO_DIR, encoding: 'utf8' });
  if (!git.error && git.stdout.trim() && !allowDirty) {
    throw new Error('working tree is not clean; commit first or pass --allow-dirty');
  }

  const entries = SWAP_ENTRIES.filter((e) => fs.existsSync(path.join(REPO_DIR, e)));
  const helperBundled = fs.existsSync(path.join(REPO_DIR, 'native', 'macos', 'BtTray'));
  const distDir = path.join(REPO_DIR, 'dist');
  fs.mkdirSync(distDir, { recursive: true });
  const out = path.join(distDir, codeBundleAssetName(version));
  try { fs.rmSync(out); } catch (_) { /* fresh build */ }
  const tar = spawnSync('tar', ['-czf', out, ...entries], {
    cwd: REPO_DIR,
    encoding: 'utf8',
    shell: process.platform === 'win32',
  });
  if (tar.error || tar.status !== 0) {
    throw new Error(`tar failed: ${tar.error ? tar.error.message : (tar.stderr || '').trim()}`);
  }
  const size = fs.statSync(out).size;
  console.log(`wrote ${path.relative(REPO_DIR, out)} (${size} bytes)`);
  console.log(`entries: ${entries.join(', ')}`);
  console.log(`macOS universal tray helper bundled: ${helperBundled ? 'yes' : 'NO — macOS installs will compile from source with swiftc'}`);
}

try {
  main();
} catch (e) {
  console.error(e.message);
  process.exit(1);
}
