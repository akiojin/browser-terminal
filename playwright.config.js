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
    // No browser window opens on the machine that runs the tests. Said
    // here and not left to Playwright's default, so that it is the
    // project's choice; `--headed` on the command line still overrides it.
    headless: true,
    channel: process.env.PW_CHANNEL || "chrome",
    // (1100 px of terminal beside the 240 px of the sidebar: BT-009 FR-46.)
    viewport: { width: 1340, height: 720 },
    screenshot: "only-on-failure",
  },
});
