# ZenTest Architecture

`ZenTest` (`ztest`) is a single-binary Rust verification wrapper (`edition = "2024"`, `rust-version = "1.89"`, `libc` on Unix, zero external crates on Windows) structured around four strict invariants.

## 1. Strict Caller Routing (`src/cli.rs`, `src/wrapper.rs`)

1. **Interactive TTYs (`isatty(stdout)` with no explicit `ztest` subcommand):** `ztest` calls `execvp` directly into the stock runner (`pytest`, `cargo`, `vitest`, `jest`, `go`) so colors, progress bars, and interactive debuggers (`--pdb`, `--nocapture`) behave identically to running without `ztest`.
2. **Machine-format and stdin-stream callers:** Structured output flags (`--json`, `--format=json`, `--message-format=json`, `--junit-xml`, `-json`, `--list`, `-`, `--stdin-filename`) and `ZTEST_RAW=1` / `ZTEST_BYPASS=1` bypass distillation completely.
3. **Loop-safe multi-hop shim resolution:** Every `ztest` binary tags `ZTEST_SEEN_BINS` with `<self_tag_hex>:<hops>:<paths>` (`MAX_WRAPPER_HOPS = 6`), resolves `(dev, ino)` directly without full `canonicalize`, falls back to `<tool>.bak-pre-ztest` when shims overlap, and switches automatically to `direct_exec_tool` passthrough when a supervised test suite spawns nested child invocations (`cargo` or `pytest` `pytester`), coexisting cleanly with external compiler shims (`kache`, `sccache`).

## 2. Streaming Lossless-on-Failure Distiller (`src/simd.rs`, `src/distill/`)

- **Byte-exact raw spillover:** As child `stdout` and `stderr` arrive over non-blocking pipes, raw bytes stream untouched into `~/.cache/ztest/runs/<run_id>.log` (`0600`, `512 MiB` ring budget, 24h TTL) before any ANSI stripping.
- **Fused single-pass SIMD scanner:** `src/simd.rs` (`for_each_line_classified`) scans 32-byte chunks via `AVX2` on `x86_64` (with `SSE2` / `NEON` / portable SWAR fallbacks) to find `\n`, detect control bytes (`\x1b`, `\r`, `\x08`, `\x07`), and validate 7-bit ASCII UTF-8 in a single memory pass (`~2.50 GiB/s`), using register-sized unaligned span copies (`fast_extend_bytes`) to strip CSI/OSC/DCS/ISO-2022 escapes without external `memcpy` startup overhead.
- **Verdict and tail invariants:** An exit code of `0` always produces a `PASS` header; any non-zero exit code always produces `FAIL`, preserves structured compiler/assertion/panic/race blocks across Rust, Python, JS/TS, and Go, appends up to 64 unseen `crash_tail` lines if a runner died outside a structured block (such as `SIGSEGV`), and prints `raw: ztest log <run_id>`.

## 3. Authenticated Lock-Merged External Cache (`src/auth.rs`, `src/cache/mod.rs`, `src/select/mod.rs`, `src/check.rs`, `src/stats.rs`)

All cache files live in `~/.cache/ztest/v1` (`0700` directory, `O_NOFOLLOW`) keyed by `git-common-dir` so linked `git worktree` checkouts share intelligence automatically without clobbering concurrent agent writes:

- `ZTESTIDX2` (`<common_id>.ztidx`): Metadata-gated `(mtime_sec, mtime_nsec, size, blob_hash) -> (lang, is_test, raw_imports)` index across Rust, Python (`.py`/`.pyi`), TypeScript/JS, and Go, avoiding file re-reads on unchanged trees.
- `ZTCOFAIL` (`<common_id>.ztcofail`): Exclusive-`flock`-merged `(changed_file -> failing_test_target)` co-failure ledger so `ztest quick` runs historically coupled tests first.
- `ZTFAILED` (`<worktree_id>.ztfail`): Exclusive-`flock`-merged failed test targets per worktree (preserving un-rerun failures across narrowed reruns) for instant `ztest failed`.
- `ZTESTCHK` (`<common_id>.ztchk`): Exclusive-`flock`-merged 128-bit clean stamps `(config_hash ^ tool_binary_identity, transitive_source_blob_hash)` for `ztest check` (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint`, `sqruff`, `go vet`), with lazy `git status` evaluation so warm full-workspace hits spawn zero child processes.
- `ZTSTATS3` (`stats.bin`): 128-byte fixed-layout local telemetry record updated via `flock` + `pread`/`pwrite` (`ZTEST_TELEMETRY=0` opt-out), tracking runs, saved bytes/tokens, singleflight coalesced ms, orphan reaps, cache hits, and wrapper CPU overhead (`µs`).

Every cache file is wrapped in `[magic: 8B][version: u32][keyed_mac: u64][body]`. Any bit flip, truncation, or foreign ownership fails closed and rebuilds cleanly.

## 4. Massive-Swarm Singleflight Coalescer and Orphan Process-Group Reaper (`src/guard/`)

- **Singleflight (`ZTFLGHT3`):** Flight keys strip per-agent session environment noise (`AGENT_ID`, `CLAUDE_SESSION_ID`, `CURSOR_TRACE_ID`, `TERM_SESSION_ID`, `TMUX_PANE`) while hashing semantic build/test variables (`RUSTFLAGS`, `PYTHONPATH`, `NODE_OPTIONS`, `CARGO_TARGET_DIR`, `VIRTUAL_ENV`). Concurrent 100+ agent bursts reuse a fresh stamp within a 15 ms coalescing window or wait passively on an OS `flock` (`LOCK_SH`) without polling loops; once finished, if the post-run workspace stamp matches the pre-run stamp, followers receive the exact exit code, distilled summary, leader duration, and `run_id` without spawning duplicate test suites.
- **Orphan reaper:** Children spawn in a dedicated process group (`setpgid(0, 0)` on Unix, `CREATE_SUSPENDED` + Kill-On-Job-Close Job Object on Windows). Pipe drains are bounded per turn (`512 KiB`) so signals, `POLLHUP` / `POLLERR` + Linux `TIOCOUTQ` drain checks, and the 1-second post-exit grandchild pipe timeout remain responsive even if a background daemon floods `stdout`.
