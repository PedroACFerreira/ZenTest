# ZenTest Architecture

`ZenTest` (`ztest`) is a single-binary multi-OS Rust verification wrapper (`edition = "2024"`, `rust-version = "1.89"`, `libc` on Unix, zero external crates on Windows; compile-verified across 12 OS/architecture targets covering Linux `x86_64`/`aarch64`/`i686`/`s390x`/Android, Windows `x86_64`/`ARM64`, macOS `arm64`/`x86_64`, FreeBSD, NetBSD, OpenBSD, DragonFly, and illumos).

## 1. Strict Multi-OS Caller Routing (`src/cli.rs`, `src/wrapper.rs`, `src/sys.rs`)

1. **Interactive TTYs (`IsTerminal` on `stdout` with no explicit `ztest` subcommand):** `ztest` hands off directly (`execvp` on Unix, inherited-console spawn + full 32-bit exit code propagation on Windows) so colors, progress bars, and interactive debuggers (`--pdb`, `--nocapture`) behave identically to running without `ztest`.
2. **Machine-format and stdin-stream callers:** Structured output flags (`--json`, `--format=json`, `--message-format=json`, `--junit-xml`, `-json`, `--list`, `-`, `--stdin-filename`) and `ZTEST_RAW=1` / `ZTEST_BYPASS=1` bypass distillation completely.
3. **Loop-safe multi-hop & cross-OS shim resolution:** Every `ztest` binary tags `ZTEST_SEEN_BINS` with `<self_tag_hex>:<hops>:<paths>` (`MAX_WRAPPER_HOPS = 6`), resolves file identity via `(st_dev, st_ino)` on Unix and `GetFileInformationByHandle` (rejecting zero file indices on FAT32/exFAT/ReFS-128) plus lazy `(len, fast_hash64)` fallback on Windows, probes `PATHEXT` extensions (`.exe`, `.com`, `.cmd`, `.bat`) before extensionless npm scripts to avoid Win32 Error 193, uses atomic `.exe` copies on Windows so `SEC_IMAGE` locks never block `uninstall-wrappers`, and strips `\\?\` verbatim prefixes so `cmd.exe` batch runners never fail.

## 2. Leaf-Batched Multi-Tier SIMD Distiller (`src/simd.rs`, `src/distill/`)

- **Byte-exact raw spillover:** As child `stdout` and `stderr` arrive over pipes, raw bytes stream untouched into `~/.cache/ztest/runs/<run_id>.log` (`0600` on Unix, private user directory on Windows, `512 MiB` ring budget, 24h TTL) before any ANSI stripping.
- **Leaf-batched multi-tier SIMD scanner:** `src/simd.rs` (`scan_lines_batch`, 128 lines per SIMD call with zero cross-line `vzeroupper` transitions) dispatches at runtime to **`x86_64-avx512bw`** (`64 B/iter`), **`x86_64-avx2`** (`32 B/iter`), **`x86_64-sse2`** (`16 B/iter`), or **`aarch64-neon`** (`16 B/iter` nibble-mask `vshrn_n_u16::<4>`), precomputing exact `first_ctl` offsets for zero-copy CRLF trimming and single-needle `\x1b` SGR fast-skip (`5.0 GiB/s`, `~20 ms` per `100 MiB`, on a Ryzen 9 9950X3D: `471M` instructions, down from `923M`, `-49%`, and `-50%` cycles, at `~2.2 MiB` RSS).
- **Verdict, exit-code, and tail invariants:** An exit code of `0` always produces a `PASS` header; any non-zero exit code preserves the full 32-bit process exit code on Windows (`exit /b 256` and `NTSTATUS` crash codes never truncate to `0`) and maps non-zero `(code & 0xff) == 0` to `1` on Unix, preserves compiler/assertion/panic/race blocks across Rust, Python, JS/TS, and Go, appends up to 64 unseen `crash_tail` lines on unstructured crashes, and prints `raw: ztest log <run_id>`.

## 3. Authenticated Cross-Worktree Cache & Wait-Free Telemetry (`src/auth.rs`, `src/cache/mod.rs`, `src/select/mod.rs`, `src/check.rs`, `src/stats.rs`)

All cache files live in `~/.cache/ztest/v1` (or `%LOCALAPPDATA%\ztest\cache\v1` on Windows) keyed by `git-common-dir` and hashed via 4-lane `64 B/iter` `rapidhash`-style mixing:

- `ZTESTIDX2` (`<common_id>.ztidx`): Metadata-gated reverse-import index across Rust (distinguishing workspace crates from external registry crates), Python (`.py`/`.pyi`), TypeScript/JS, and Go, with lazy case-insensitive import resolution on APFS and NTFS and network-FS `mmap` safety checks (`fstatfs`).
- `ZTCOFAIL` & `ZTFAILED`: Lock-merged historical co-failure priority ledger and per-worktree failed-target state.
- `ZTESTCHK` (`<common_id>.ztchk`): 128-bit clean stamps `(config_hash ^ tool_binary_identity, transitive_source_blob_hash)` checked *before* lazily invoking `git status`, delivering warm hits under `1 ms` with zero child processes and concurrent `std::thread::scope` execution of missed read-only polyglot linters (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint` + `tsc`, `sqruff`, `go vet`). `ztest run /usr/bin/true` adds `3.1 ms` of wrapper time (`0.35 ms` user CPU) on the same host.
- `ZTSTATS3` (`stats.bin`): In-process `[AtomicU64; 14]` counters flushed once at process exit via `MAP_SHARED` `mmap` (Unix) or `CreateFileMappingW` + `MapViewOfFile` (Windows) `AtomicU64::fetch_add`, eliminating cross-agent lock contention under 256+ agent storms.

Every disk cache file carries `[magic: 8B][version: u32][keyed_mac: u64][body]`; any bit flip, truncation, or foreign ownership fails closed and rebuilds cleanly.

## 4. Massive-Swarm Coalescer, Slot Pool, and Multi-OS Tree Reaper (`src/guard/`)

- **Singleflight (`ZTFLGHT3`):** Session-env-invariant flight keys coalesce 100+ identical concurrent agent bursts onto one execution via shared OS locks (`flock` / `LockFileEx`) without polling loops.
- **Cross-worktree concurrency slot pool (`src/guard/slots.rs`):** Acquired immediately before `cmd.spawn()` (never held by singleflight followers and bypassed when `ZTEST_SLOT_HELD=1`), `slot_00..{K-1}.lock` caps simultaneous heavy runners across worktrees (`K = ZTEST_MAX_CONCURRENT` or `clamp(cores / 2, 2, 16)`) and right-sizes runner worker threads (`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, `NEXTEST_TEST_THREADS`, `GOMAXPROCS`, `PYTEST_XDIST_AUTO_NUM_WORKERS`, `VITEST_MAX_THREADS`).
- **Multi-OS tree reaper (`src/guard/orphan.rs`):** Tracks up to 8 concurrent child process groups (`setpgid(0, 0)` + Linux `PR_SET_PDEATHSIG` / FreeBSD `PROC_PDEATHSIG_CTL`, macOS `proc_pid_rusage` CPU/IO sampling, XNU `POLLHUP` broken-pipe detection) and Win32 Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK` + `SetConsoleCtrlHandler` + post-exit grandchild pipe drain cap) so neither abandoned agent pipes nor background grandchild processes ever leak or hang `ztest`.

## 5. GitHub Releases Self-Update

`ztest update [--check] [--force]` fetches `ztest-<target>.tar.gz` (or `.zip` on Windows) and `SHA256SUMS` from this repository's GitHub Releases. It accepts the archive only when the SHA-256 matches that `SHA256SUMS` line, then writes the new binary beside the installed one and renames it into place. Copied runner shims in the same directory are swapped the same way, so a partial failure does not leave `ztest` new and the shims old.

`ztest auto-update [on|off|status]` stores whether background checks are allowed. When they are on, a normal invocation may spawn one detached update at most every 24 hours. The foreground command does not wait for it. `ZTEST_NO_AUTO_UPDATE=1` forces that check off for the current process. `install.sh --no-auto-update` and `install.ps1 -NoAutoUpdate` record the opt-out at install time. `--check` prints availability and does not swap binaries. `--force` swaps even when the version string already matches.
