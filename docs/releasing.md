# Releasing browser-terminal

Releases are the update channel for installed copies (Issue #4). The
tray checks GitHub Releases, offers a newer version in its menu, and
applies it only when the user picks it. Releases are automated with GitHub Actions (see below); the manual
procedure further down is the fallback.

## Branch layout and release flow (Git Flow, light)

- `main` — released code only. `develop` — integration branch and
  the repository default; it always carries the *next* version in
  `package.json`. Work happens on `feature/*` branches into develop.
- Every push to develop publishes a **release candidate**: the
  RC workflow tags `v<version>-rc.N` (N counting up per version) and
  attaches the bundle to a prerelease. The bundle is stamped with
  the full RC version, so an installed RC reports e.g. `0.3.8-rc.1`.
- Installed copies on the default `stable` channel never see RCs
  (the update check reads `/releases/latest`). An install opts into
  RCs with `update_channel = "rc"` in config.toml; its checks then
  consider the newest release overall, RCs included, and the final
  release is offered as the promotion over its RCs.
- Promotion: merge develop into main and tag `v<version>`; the
  release workflow publishes the full release. Once the final tag
  exists, RC publishing for that version stops until `package.json`
  on develop is bumped.

## Versioning

- The single source of truth is `version` in `package.json`.
- Release tags are `v<version>` (e.g. `v0.3.0`), and the release must
  carry one code-bundle asset named `browser-terminal-v<version>.tar.gz`.
  The tray looks for exactly that asset name; a release without it is
  reported as "no installable bundle" and cannot be applied.
- Use semver: patch for fixes, minor for features, major for breaking
  changes to the config file or the tray protocol.

## Procedure

1. **Bump and merge.** Update `version` in `package.json` on a branch,
   run `npm test`, and merge the PR. The release is cut from `main`
   at the merge commit.

2. **(macOS helper, optional but recommended)** Build the universal
   tray helper so macOS installs do not need Xcode Command Line Tools:

   ```sh
   # on a Mac, from the release checkout
   swiftc -O -target arm64-apple-macos11 -o /tmp/BtTray-arm64 native/macos/BtTray.swift
   swiftc -O -target x86_64-apple-macos11 -o /tmp/BtTray-x86_64 native/macos/BtTray.swift
   lipo -create -output native/macos/BtTray /tmp/BtTray-arm64 /tmp/BtTray-x86_64
   ```

   `native/macos/BtTray` is gitignored (never committed); the bundle
   script picks it up from the working tree. The CI workflow
   (`.github/workflows/tray-helper-macos.yml`) produces the same
   binary for release distributions. Without it, macOS installs fall
   back to compiling `BtTray.swift` locally with `swiftc`, and the
   cached build is keyed on the source's mtime, so an update that
   changes the Swift source rebuilds automatically.

3. **Build the bundle** from a clean checkout of the release commit:

   ```sh
   git checkout v<version>   # after tagging, or the merge commit
   node scripts/make-release-bundle.js
   # -> dist/browser-terminal-v<version>.tar.gz
   ```

   The script refuses a dirty tree (pass `--allow-dirty` only if you
   know why). The bundle contains the update swap set (`src`,
   `assets`, `native`, `scripts`, `docs`, `package.json`,
   `package-lock.json`, `README.md`, `LICENSE`) at the archive root —
   never `node_modules` (the update flow reinstalls dependencies in
   staging when the lockfile changed) and never user config.

4. **Tag and publish:**

   ```sh
   git tag v<version>
   git push origin v<version>
   gh release create v<version> dist/browser-terminal-v<version>.tar.gz \
     --title "v<version>" --notes "<what changed>"
   ```

   Do not mark the release as a draft or pre-release: the tray reads
   the *latest* published release.

5. **Verify.** On a machine running the previous version:
   - `node src/tray.js update` reports the new version as available.
   - The tray menu shows "Update available: v<version>".
   - Applying it restarts the server; `node src/tray.js status` then
     shows the new version, and the server answers `GET /version`
     with it.

## How applying works (and its limits)

- Download → SHA-256 check against the release asset digest (when
  the API provides one) → extract to `.update-staging/` → if
  `package-lock.json` changed, `npm install` runs *in staging* (a
  failure aborts before anything live is touched) → the old code is
  moved to `.update-backup/` and the new code swapped in → the
  server restarts → the tray confirms `GET /version` reports the
  new version. If it does not, the backup is restored and the old
  server restarted. After that confirmation the apply is final;
  the worker then settles the restart (Issue #68): the same PID
  must answer `/version` twice ~10s apart, otherwise the start is
  retried once through the autostart unit, and a restart that
  still cannot be confirmed is recorded as `outcome: "updated"`,
  `restart: "unconfirmed"` with a message that `status` shows.
  Every restart step (plan, spawned PID, answering PID per check)
  is written to `update.log`. This records the restart; it does
  not supervise the server afterwards.
- Existing terminal sessions do not survive the server restart —
  that is inherent to how bt sessions live (in server memory). The
  update never restarts on its own; it happens only when the user
  picks it, so the timing is theirs.
- Windows note: when the update includes a `node_modules` change,
  apply it from a shell with the tray icon closed
  (`node src/tray.js update apply`). The running tray loads helper
  files from `node_modules`, and Windows cannot rename files that
  are in use. Code-only updates are fine from the tray menu.
- Rollback by hand: stop the server, move `.update-backup/*` back
  over the install dir (the backup is kept only until an update is
  confirmed, so this works only for an interrupted update), restart.

## Settings (config.toml)

```toml
update_check = true          # automatic checks on/off (default true)
update_interval_hours = 1    # check interval (default 1, minimum 1)
update_channel = "stable"    # "rc" also offers release candidates
```

A manual check (`node src/tray.js update`, or the tray's own first
check after launch) is not blocked by `update_check = false`; the
setting governs the automatic, periodic checks only.
