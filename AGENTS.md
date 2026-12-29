# ZenTest (`ztest`) Repository Guide

`ZenTest` is a lean Rust (`src/`, 1 direct Unix crate dependency `libc`, stripped LTO `gnu` and static `musl` targets) verification accelerator, lossless-on-failure test/build output distiller, cross-worktree incremental gate, and headless coding-agent process supervisor.

## Architecture Map

- `src/main.rs`: Minimal top-level entrypoint, `.rodata` self-shim loop guard, fast TTY/machine-format passthrough handoff, route dispatch, and opt-in local telemetry.
- `src/sys.rs` & `src/auth.rs`: Cross-platform OS primitives (`O_NOFOLLOW | O_NONBLOCK`, `0700`/`0600` private cache files, setuid/setgid guard, endian helpers, ramdisk `/tmp` refusal) and keyed cache authentication (8-lane superscalar NH-SipHash-2-4, SipHash-2-4, FNV-1a, OS CSPRNG `ztest.key`).
- `src/simd.rs`: Architecture-tuned SIMD (`x86_64` SSE2/AVX2, `aarch64` NEON, SWAR fallback) byte scanner and zero-copy ANSI CSI/OSC + carriage-return progress stripper.
- `src/cli.rs` & `src/wrapper.rs`: `argv[0]` shim classifier (`pytest`, `vitest`, `jest`, `nextest`, `cargo`, `go`), strict machine-readable caller guard (`--message-format=json`, `--format=json`, `--reporter=json`, `--junit-xml`, `-json`, `--list`, `--version`, `--help`, `ZTEST_RAW=1`), `ZTEST_SELF_7C3E9A` `.rodata` self-marker, and `.bak-pre-ztest` / `.venv` / `node_modules/.bin` binary resolution.
- `src/guard/`: Direct `execvp` TTY handoff, `pidfd` / `SIGCHLD` / `kqueue` / Windows Job Object headless orphan process-group reaper (preserving active-reader background jobs), and Herlihy-Wing linearizable `ZTESTFLT1` singleflight burst coalescer.
- `src/distill/`: Streaming lossless-on-failure parsers for Rust (`cargo test`, `cargo nextest`, `cargo check`/`clippy`/`build`), Python (`pytest`, `unittest`, `ruff`, `ty`, `pyright`), TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`), and Go (`go test`, `go vet`), paired with byte-exact raw spillover logs (`~/.cache/ztest/runs/<run_id>.log`, `ztest log`).
- `src/cache/`, `src/select/`, & `src/check.rs`: External `ZTESTIDX1` cross-worktree static import index, `ZTCOFAIL` historical co-failure ledger, `ZTFAILED` rerun-failed state (`ztest failed`), `ztest quick` affected-test selector, and `ZTESTCHK` content-addressed cross-worktree `ztest check` pre-flight gate.
- `src/tools.rs`, `src/agents.rs`, & `src/stats.rs`: `--doctor`, `--verify`, `--bench`, `--cache`, `--stats`, and `--audit-agents [--fix]` safe shim + 8-agent skill installer.

## Invariants

1. Never write inside `.git/`, never mutate `AGENTS.md`, never intercept `rg`/`grep`/`find`/`cat`/`git`, and never write to `/tmp` or call `std::env::temp_dir()`.
2. Interactive human TTYs (without explicit `ztest` subcommands) and machine-readable caller flags (`--json`, `-json`, `--message-format=json`, `--reporter=json`, `--junit-xml`, `--list`, `--version`, `--help`, `ZTEST_RAW=1`, `ZTEST_BYPASS=1`) must pass `stdout`, `stderr`, and exit status through 100% untouched.
3. On any failure or compiler error, preserve 100% of failing test names, compiler/type diagnostics, assertion diffs, panic messages, and failing-test captured output while streaming the byte-exact raw log to `~/.cache/ztest/runs/<run_id>.log`.
4. Run `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `TMPDIR=/home/pedro/.cache/scratch cargo test --locked --release` after every change.
