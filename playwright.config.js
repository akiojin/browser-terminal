// End-to-end tests of the page in a real browser (`npm run test:e2e`),
// against the Rust server built in rust/ (`cargo build` first).
// They use the Chrome installed on the machine (no browser download);
// set PW_CHANNEL to another channel ("msedge", "chromium") to change that.
const { defineConfig } = require("@playwright/test");

module.exports = defineConfig({
  testDir: "tests/e2e",
  timeout: 60000,
  workers: 1,
  reporter: "list",
  outputDir: "test-results",
  use: {
    channel: process.env.PW_CHANNEL || "chrome",
    viewport: { width: 1100, height: 720 },
    screenshot: "only-on-failure",
  },
});
