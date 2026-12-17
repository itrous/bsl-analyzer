#!/usr/bin/env bash
# Lints what the Linux clippy job cannot see: test code under #[cfg(windows)] in
# crates/bsl-analyzer. The CI form `--all-targets --all-features` is not usable on
# Windows (tikv-jemalloc-sys does not build on x86_64-pc-windows-msvc), so this stays
# narrow and passes no --all-features. Extra arguments go to cargo before `--`
# (e.g. `-j 8`). Run from Git Bash on Windows; CI's windows-analyzer job calls it too.
set -euo pipefail

cd "$(CDPATH= cd "$(dirname "${BASH_SOURCE[0]}")/.." >/dev/null && pwd)"

# Git for Windows ships /usr/bin/link (GNU coreutils) that can shadow MSVC link.exe under
# bash and fails every build script with "extra operand". Name the cause up front.
if [[ "$(command -v link 2>/dev/null || true)" == */usr/bin/link* ]]; then
    echo "warning: link resolves to Git's /usr/bin/link; if the build fails with 'extra operand'," >&2
    echo "  set CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER to the MSVC link.exe path." >&2
fi

cargo clippy -p bsl-analyzer --tests "$@" -- -D warnings
