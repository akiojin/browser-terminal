#!/usr/bin/env bash
# What a change can affect, from the names of the files that differ between
# two commits. Prints lines for $GITHUB_OUTPUT:
#
#   code=true|false    something other than documents changed
#   holder=true|false  something the holder's tests cover changed. Those run
#                      on Windows and macOS only: Linux has no holder
#
# Usage: .github/ci-scope.sh <base commit> <commit>
set -euo pipefail

files="$(git -c core.quotePath=false diff --name-only --no-renames "$1" "$2")"
code=false
holder=false
while IFS= read -r file; do
  case "$file" in
    '') ;;
    # (Nothing of these is compiled in or read by a test.)
    docs/* | specs/* | *.md | LICENSE) ;;
    # The checks themselves, so that a change of them is tried where it runs.
    .github/workflows/ci.yml | .github/ci-scope.sh | .github/windows-*) code=true holder=true ;;
    rust/Cargo.* | rust/build.rs | rust/rust-toolchain.toml) code=true holder=true ;;
    rust/src/supervisor.rs | rust/src/supervisor/* | rust/src/pty/* | rust/src/update/*) code=true holder=true ;;
    rust/src/coordinator.rs | rust/src/coordinator/* | rust/src/split.rs | rust/src/split/*) code=true holder=true ;;
    rust/src/main.rs | rust/src/server.rs | rust/src/guard.rs | rust/src/image.rs) code=true holder=true ;;
    rust/src/store.rs | rust/src/restore.rs | rust/src/scrollback.rs | rust/src/session_lock.rs) code=true holder=true ;;
    rust/src/install.rs | rust/src/launcher_swap.rs | rust/src/tabs.rs | rust/src/tray/service.rs) code=true holder=true ;;
    rust/install/* | rust/launcher/*) code=true holder=true ;;
    rust/tests/holder_e2e.rs | rust/tests/kept_e2e.rs | rust/tests/quit_e2e.rs) code=true holder=true ;;
    rust/tests/update_e2e.rs | rust/tests/support/* | rust/spikes/291/*.rs) code=true holder=true ;;
    *) code=true ;;
  esac
done <<< "$files"
echo "code=$code"
echo "holder=$holder"
