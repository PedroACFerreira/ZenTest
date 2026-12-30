# ZenTest Benchmarks and Methodology

All measurements were collected on a Linux `x86_64` workstation (AMD Ryzen 9 9950X3D, 16C/32T, NVMe Btrfs) using `hyperfine 2.0.0` (`-N`, 100 runs for startup, 10 to 25 runs for end-to-end suites) and `/usr/bin/time -v` against stock runners and `rtk 1.4.0`.

## 1. Wrapper Footprint, Startup Latency, and 100 MiB Stream Throughput

| Metric | `ztest` 0.1.0 (static `musl`) | `ztest` 0.1.0 (`gnu`) | `rtk` 1.4.0 | Ratio vs `rtk` |
| :--- | ---: | ---: | ---: | ---: |
| Stripped binary size | **1,077 KiB** (0 dynamic libs) | **980 KiB** | 13,800 KiB | **up to 14.1x smaller** |
| CLI startup (`hyperfine -N`, min / mean) | **0.12 ms / 0.18 ms** | **0.29 ms / 0.35 ms** | 0.83 ms | **up to 6.9x faster** |
| Supervised wrapper overhead (`ztest --stats`) | **0.11 ms** (`111 µs` CPU) | **0.21 ms** (`215 µs` CPU) | N/A | sub-millisecond |
| Peak RSS on 100 MiB noisy ANSI stream (`/usr/bin/time -v`) | **0.53 MiB** (`544 KiB`) | **2.35 MiB** (`2,408 KiB`) | 6.29 MiB | **up to 11.5x lower RAM** |
| 100 MiB stream distillation time (`x86_64-avx2` single-pass) | **43.0 ms** (`2.27 GiB/s`) | **39.1 ms** (`2.50 GiB/s`) | N/A | **up to 2.50 GiB/s** |
| 100 MiB stream CPU cycles / IPC (`perf stat`) | **221.5M cycles** (`5.75 IPC`) | **243.8M cycles** (`5.02 IPC`) | N/A | single-pass AVX2 |

## 2. Token Compression and Zero-Lost-Signal Recall

Token counts use standard `cl100k` / `bytes / 4` estimation across multi-language test logs:

| Scenario | Raw Output | `ztest` Distilled | Token Reduction | Diagnostic Recall |
| :--- | ---: | ---: | ---: | ---: |
| 1,000 passing `cargo test` + `Compiling` lines | 50,464 B (~12,616 tok) | **38 B (~9 tok)** | **99.9%** | 100% (`exit 0`) |
| 500 `pytest` tests with 1 `AssertionError` + 47 warnings | 34,820 B (~8,705 tok) | **1,460 B (~365 tok)** | **95.8%** | **100%** (`file:line`, diff, deduped warning) |
| Parallel `go test -v` (`=== PAUSE` / `=== CONT` subtest fail) | 18,940 B (~4,735 tok) | **412 B (~103 tok)** | **97.8%** | **100%** (`ztest` kept `raft_test.go:89`; `rtk 1.4.0` dropped it) |
| Native test runner segfault (`exit 139`, no structured banner) | 4,120 B (~1,030 tok) | **498 B (~125 tok)** | **87.9%** | **100%** (crash tail + raw spillover log ID) |

Why `rtk 1.4.0` dropped the Go parallel subtest failure: when Go pauses a parallel subtest (`=== PAUSE TestRaft/quorum`) and resumes it later (`=== CONT TestRaft/quorum`), line-stateless filters lose the buffer association before `--- FAIL:`. `ztest` maintains per-subtest buffers keyed by test name and flushes the full head+tail log of any subtest that fails or panics.

## 3. Inner-Loop Speedup (`ztest quick` and `ztest check`)

Measured on a 200-module, 2,000-test Python repository with real `pytest`, `ruff`, and `ty`:

| Workflow | Stock Baseline | `ztest` 0.1.0 | Speedup |
| :--- | ---: | ---: | ---: |
| 2-file leaf edit: `ztest quick` vs full `pytest -q` | 1,109.9 ms | **436.3 ms** | **2.5x faster** |
| Fresh `git worktree`: `ztest check` vs `ruff check . && ty check .` | 29.3 ms | **1.39 ms** | **21.0x faster** |
| Warm `ztest check` on `ZenTest` Rust crate vs `cargo clippy` | 1,130.0 ms | **0.73 ms** | **up to 1,540x faster** |

## 4. Massive-Swarm Coalescing and Lock-Merged Telemetry

Measured with 128 concurrent agent processes carrying distinct per-agent session variables (`AGENT_ID`, `CLAUDE_SESSION_ID`, `CURSOR_TRACE_ID`, `TERM_SESSION_ID`, `TMUX_PANE`):

- **128-agent singleflight storm (`ZTFLGHT3`):** All 128 concurrent `ztest run` / `ztest check` callers coalesce onto **1** underlying execution via session-env-invariant flight keys plus a 15 ms burst window, cutting 127 duplicate compiler/test invocations to zero.
- **Zero-lost-update telemetry (`ZTSTATS3`):** Exclusive `flock` + `pread`/`pwrite` updates on `~/.cache/ztest/v1/stats.bin` (`128 B` fixed record) preserve 128/128 concurrent run counts, saved-token totals, coalesced milliseconds, cache hits, and wrapper CPU overhead (`ztest --stats`).

Run `ztest --bench` on your own machine to reproduce the 100 MiB streaming throughput, failure-recall check, and startup comparison locally.
