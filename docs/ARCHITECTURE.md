# ZenTest Architecture

`ZenTest` (`ztest`) is a single-binary multi-platform Rust test and lint wrapper (`edition = "2024"`, `rust-version = "1.89"`, `libc` on Unix, zero external crates on Windows; verified across Linux `x86_64`/`ARM64`/`i686`/`s390x`/Android, macOS Apple Silicon and Intel, Windows `x64` and `ARM64`, FreeBSD, NetBSD, and illumos).

## 1. Caller Routing (`src/cli.rs`, `src/wrapper.rs`, `src/sys.rs`)

1. **Interactive terminals:** When standard output is a terminal and no explicit `ztest` subcommand was requested, ZenTest hands straight off to the underlying runner (`execvp` on Unix, inherited-console spawn with full 32-bit exit code preservation on Windows) so colors, progress bars, and interactive debuggers behave as usual.
2. **Machine-readable output and piped input:** Flags such as `--json`, `--format=json`, `--message-format=json`, `--junit-xml`, `-json`, `--list`, `-`, and `--stdin-filename`, along with `ZTEST_RAW=1` or `ZTEST_BYPASS=1`, bypass output folding completely.
3. **Loop-safe runner shims:** Optional runner stand-ins record visited binaries in `ZTEST_SEEN_BINS` (capped at 6 hops) so ZenTest coexists cleanly with compiler wrappers such as `kache` and `sccache` on Unix and Windows without infinite loops.

## 2. Streaming Failure Parser (`src/simd.rs`, `src/distill/`)

- **Saved raw logs:** Child `stdout` and `stderr` write untouched into `~/.cache/ztest/runs/<run_id>.log` (`%LOCALAPPDATA%\ztest\runs` on Windows, up to 64 MB per run within a 512 MB 24-hour ring budget) before any ANSI escape stripping.
- **Hardware-accelerated line scanning:** `src/simd.rs` scans 128 lines per batch using runtime `AVX-512BW`, `AVX2`, `SSE2`, or `ARM64 NEON` vector instructions (~3.5 GB/s at ~2.8 MB of wrapper memory on an AMD Ryzen 9 9950X3D), stripping terminal progress bars and duplicate compiler or deprecation warnings in a single pass.
- **Language-aware failure retention:** Per-language state machines for Rust (`cargo test`, `nextest`, `clippy`), Python (`pytest`, `unittest`, `ruff`, `ty`), TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`), and Go (`go test` including paused parallel subtests and `-race`, `go vet`) keep every failure block, assertion diff, panic, and up to 64 crash-tail lines on unexpected exits, and print `raw: ztest log <run_id>` so callers can inspect any line slice on demand.

## 3. Cross-Worktree Cache and Local Counters (`src/cache/mod.rs`, `src/select/mod.rs`, `src/check.rs`, `src/stats.rs`)

All cache files live in `~/.cache/ztest/v1` (`%LOCALAPPDATA%\ztest\cache\v1` on Windows), keyed by Git's shared repository root so linked worktrees reuse results immediately:

- **Import graph and failure history:** `ztest quick` maintains a timestamp-gated static reverse-import map across Rust workspace crates, Python modules, TypeScript/JS files, and Go packages, ordering affected tests by historical failures.
- **Incremental lint and typecheck stamps:** `ztest check` hashes source files, linter configs, lockfiles, and tool versions before calling `git status`, returning in under 1 ms with zero child processes when nothing relevant changed and running missed checkers in parallel when files did change.
- **Local savings counters:** `ztest --stats` updates shared-memory atomic counters once at process exit (`~/.cache/ztest/v1/stats.bin`), keeping accurate totals even when hundreds of agent processes finish at the same time.

Every cache file carries a keyed integrity tag derived from a private per-user key; corrupted or modified files are discarded and rebuilt cleanly.

## 4. Parallel Agent Coordination (`src/guard/`)

- **Duplicate burst sharing (`src/guard/singleflight.rs`):** Identical concurrent test or check invocations on unchanged code share a single underlying run (treating closed empty `stdin` pipes from CI runners and agent harnesses like `/dev/null`, while passing live piped `stdin` straight through).
- **Concurrency slot pool (`src/guard/slots.rs`):** Separate worktree runs acquire a crash-safe file lock from a bounded pool (`ZTEST_MAX_CONCURRENT`, defaulting to a quarter of logical CPU threads between 2 and 8) and right-size worker thread counts (`CARGO_BUILD_JOBS`, `RAYON_NUM_THREADS`, `NEXTEST_TEST_THREADS`, `GOMAXPROCS`, `VITEST_MAX_THREADS`, reserving desktop CPU headroom and honoring `ZTEST_MAX_THREADS`) without deadlocking nested calls (`ZTEST_SLOT_HELD`).
- **Child process cleanup (`src/guard/orphan.rs`):** Process-group tracking on Unix and Job Objects on Windows terminate child and grandchild test processes cleanly if an upstream caller closes its output pipe mid-run.

## 5. GitHub Releases Self-Update (`src/update.rs`)

`ztest update [--check] [--force]` downloads `SHA256SUMS` and the matching platform archive from this repository's GitHub Releases, verifies the SHA-256 digest in pure Rust, checks archive entries for path traversal or links before unpacking, smoke-tests `--version` (falling back to the static `musl` Linux build on older `glibc` hosts), atomically swaps `ztest` and any copied runner shims, and refreshes installed agent skill guides. `ztest auto-update [on|off|status]` controls a non-blocking background check limited to once every 24 hours (`ZTEST_NO_AUTO_UPDATE=1` skips it for a single command).
