"use strict";

// Preload for the tray GUI tests (`node --require <this file>`):
// redirects require('systray2') to a scripted test double so the
// real GUI code in src/tray.js can run headless. Everything else
// resolves as usual (including 'systray2/package.json').
const Module = require("node:module");
const path = require("node:path");

const fakePath = path.join(__dirname, "fake-systray2.cjs");
const origResolve = Module._resolveFilename;
Module._resolveFilename = function (request, ...rest) {
  if (request === "systray2") return fakePath;
  return origResolve.call(this, request, ...rest);
};
