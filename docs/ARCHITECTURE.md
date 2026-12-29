# ZenTest Architecture

`ZenTest` (`ztest`) is a single-binary Rust verification wrapper (`edition = "2024"`, `rust-version = "1.89"`, `libc` on Unix, zero external crates on Windows) structured around four strict invariants.

## 1. Strict Caller Routing (`src/cli.rs`, `src/wrapper.rs`)

1. **Interactive TTYs (`isatty(stdout)` with no explicit `ztest` subcommand):** `ztest` calls `execvp` directly into the stock runner (`pytest`, `cargo`, `vitest`, `jest`, `go`) so colors, progress bars, and interactive debuggers (`--pdb`, `--nocapture`) behave identically to running without `ztest`.
2. **Machine-format and stdin-stream callers:** Structured output flags (`--json`, `--format=json`, `--message-format=json`, `--junit-xml`, `-json`, `--list`, `-`, `--stdin-filename`) and `ZTEST_RAW=1` / `ZTEST_BYPASS=1` bypass distillation completely.
3. **Loop-safe shim resolution:** Every `ztest` binary embeds `ZTEST_SELF7C3E9A` in `.rodata` and tracks visited `(pid, dev, ino)` pairs in `ZTEST_SEEN_BINS` so chained `PATH` shims never recurse and legitimate wrapper scripts (`pytest` Python entrypoints, npm `.cmd` launchers) are never misclassified as `ztest`.

## 2. Streaming Lossless-on-Failure Distiller (`src/simd.rs`, `src/distill/`)

- **Byte-exact raw spillover:** As child `stdout` and `stderr` arrive over non-blocking pipes, raw bytes stream untouched into `~/.cache/ztest/runs/<run_id>.log` (`0600`, `512 MiB` ring budget, 24h TTL) before any ANSI stripping.
- **SIMD fast path:** `src/simd.rs` scans 16-byte chunks (`SSE2` on `x86_64`, `NEON` on `aarch64`, portable SWAR elsewhere) to pass clean ASCII lines at memory bandwidth while stripping CSI/OSC/ISO-2022 escapes and collapsing transient `\r` progress spinners only when visible non-escape text follows.
- **Verdict and tail invariants:** An exit code of `0` always produces a `PASS` header; any non-zero exit code always produces `FAIL`, preserves structured compiler/assertion/panic/race blocks across Rust, Python, JS/TS, and Go, appends up to 64 unseen `crash_tail` lines if a runner died outside a structured block (such as `SIGSEGV`), and prints `raw: ztest log <run_id>`.

## 3. Authenticated External Cache (`src/auth.rs`, `src/cache/mod.rs`, `src/select/mod.rs`, `src/check.rs`)

All cache files live in `~/.cache/ztest/v1` (`0700` directory, `O_NOFOLLOW`) keyed by `git-common-dir` so linked `git worktree` checkouts share intelligence automatically:

- `ZTESTIDX` (`<common_id>.ztidx`): Content-addressed `(rel_path, blob_hash) -> (lang, is_test, raw_imports)` index across Rust, Python (`.py`/`.pyi`), TypeScript/JS, and Go.
- `ZTCOFAIL` (`<common_id>.ztcofail`): Historical `(changed_file -> failing_test_target)` co-failure ledger so `ztest quick` runs historically coupled tests first.
- `ZTFAILED` (`<worktree_id>.ztfail`): Exact failed test targets per worktree for instant `ztest failed` reruns.
- `ZTESTCHK` (`<common_id>.ztchk`): Content-addressed 128-bit clean stamps `(config_hash ^ tool_binary_identity, transitive_source_blob_hash)` for `ztest check` (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint`, `sqruff`, `go vet`).

Every file is wrapped in `[magic: 8B][version: u32][keyed_mac: u64][body]`. Any bit flip, truncation, or foreign ownership fails closed and rebuilds cleanly.

## 4. Singleflight Coalescer and Orphan Process-Group Reaper (`src/guard/`)

- **Singleflight (`ZTESTFLT`):** Concurrent identical agent test/check bursts acquire an exclusive per-key flock. While the leader runs in its own process group, followers register demand via a `.want` marker and wait cleanly; once finished, if the post-run workspace stamp still matches the pre-run stamp, followers receive the exact exit code, distilled summary, and `run_id` without spawning duplicate test suites.
- **Orphan reaper:** Children spawn in a dedicated process group (`setpgid(0, 0)` on Unix, `CREATE_SUSPENDED` + Kill-On-Job-Close Job Object on Windows). On headless pipes, `ztest` polls caller `stdout` (`POLLHUP` / `POLLERR` + Linux `TIOCOUTQ` drain verification so reparented pipelines with active readers are never killed prematurely) and sends `SIGTERM` followed by `SIGKILL` to `-pgid` when an abandoned agent turn closes its pipe.
