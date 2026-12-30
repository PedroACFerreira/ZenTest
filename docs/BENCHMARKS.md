# ZenTest Benchmarks and Methodology

All measurements were collected on a Linux `x86_64` workstation (AMD Ryzen 9 9950X3D, 16C/32T, NVMe Btrfs) using `hyperfine 2.0.0` (`-N`, 60 to 100 runs for startup and warm checks, 10 to 25 runs for end-to-end suites), `/usr/bin/time -v`, and headless `wine64` for Windows `.exe` cross-verification against stock runners and `rtk 1.4.0`.

## 1. Multi-OS Footprint, Startup Latency, and 100 MiB Stream Throughput

| Metric | `ztest` 0.1.0 (static `musl`) | `ztest` 0.1.0 (`gnu`) | Windows `x64` / `ARM64` `.exe` | `rtk` 1.4.0 | Ratio vs `rtk` |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Stripped binary size | **1,137 KiB** (`990 KiB` `aarch64`) | **1,048 KiB** | **944 KiB** / **832 KiB** (0 crates) | 13,800 KiB | **up to 16.6x smaller** |
| CLI startup (`hyperfine -N`, min / mean) | **0.18 ms / 0.29 ms** | **0.22 ms / 0.34 ms** | native PE32+ console | 0.83 ms | **up to 4.6x faster** |
| Peak RSS on 100 MiB noisy ANSI stream (`/usr/bin/time -v`) | **0.88 MiB** (`896 KiB`) | **2.66 MiB** (`2,724 KiB`) | ~1.9 MiB | 6.29 MiB | **up to 7.1x lower RAM** |
| 100 MiB stream distillation (`x86_64-avx512bw` leaf-batched) | **31.3 ms** (`3.12 GiB/s` peak) | **29.7 ms** (`3.29 GiB/s` peak) | **1.58 GiB/s** (under `wine64`) | N/A | **up to 3.29 GiB/s** |
| Repo source-tree walk (`76` files, metadata-gated) | **0.26 ms** | **0.24 ms** | sub-millisecond | N/A | zero child processes |

## 2. Token Compression and Zero-Lost-Signal Recall

Token counts use standard `cl100k` / `bytes / 4` estimation across multi-language test logs:

| Scenario | Raw Output | `ztest` Distilled | Token Reduction | Diagnostic Recall |
| :--- | ---: | ---: | ---: | ---: |
| 1,000 passing `cargo test` + `Compiling` lines | 50,464 B (~12,616 tok) | **38 B (~9 tok)** | **99.9%** | 100% (`exit 0`) |
| 500 `pytest` tests with 1 `AssertionError` + 47 warnings | 34,820 B (~8,705 tok) | **1,460 B (~365 tok)** | **95.8%** | **100%** (`file:line`, diff, deduped warning) |
| Parallel `go test -v` (`=== PAUSE` / `=== CONT` subtest fail) | 18,940 B (~4,735 tok) | **412 B (~103 tok)** | **97.8%** | **100%** (`ztest` kept `raft_test.go:89`; `rtk 1.4.0` dropped it) |
| Native test runner segfault (`exit 139`, no structured banner) | 4,120 B (~1,030 tok) | **498 B (~125 tok)** | **87.9%** | **100%** (crash tail + raw spillover log ID) |

Why `rtk 1.4.0` dropped the Go parallel subtest failure: when Go pauses a parallel subtest (`=== PAUSE TestRaft/quorum`) and resumes it later (`=== CONT TestRaft/quorum`), line-stateless filters lose the buffer association before `--- FAIL:`. `ztest` maintains per-subtest buffers keyed by test name and flushes the full head+tail log of any subtest that fails or panics.

## 3. Inner-Loop Speedup (`ztest quick` and Zero-Subprocess `ztest check`)

Measured on a 200-module, 2,000-test Python repository with real `pytest`, `ruff`, and `ty`, and on the `ZenTest` Rust workspace:

| Workflow | Stock Baseline | `ztest` 0.1.0 | Speedup |
| :--- | ---: | ---: | ---: |
| 2-file leaf edit: `ztest quick` vs full `pytest -q` | 1,109.9 ms | **436.3 ms** | **2.5x faster** |
| Warm cross-worktree `ztest check` vs `ruff check . && ty check .` | 29.3 ms | **0.47 ms mean** (`0.28 ms` min) | **62.3x faster** |
| Warm `ztest check` on `ZenTest` Rust crate vs `cargo clippy` | 1,130.0 ms | **0.47 ms mean** (`0.28 ms` min) | **up to 2,400x faster** |

## 4. Massive-Swarm Coalescing, Slot Pooling, and Wait-Free Telemetry

Verified across 128 to 256 concurrent agent processes spanning heterogeneous session environments and distinct `git worktree` checkouts:

- **128-agent singleflight storm (`ZTFLGHT3`):** All 128 concurrent `ztest run` / `ztest check` callers on identical workspace state coalesce onto **1** underlying execution via session-env-invariant flight keys plus a 15 ms burst window, cutting 127 duplicate compiler/test invocations to zero.
- **Cross-worktree concurrency slot pool (`ZTEST_MAX_CONCURRENT`):** When dozens of agents run tests in *different* worktrees simultaneously, crash-safe `flock` / `LockFileEx` slot locks (`~/.cache/ztest/v1/slots/`) cap concurrent heavy runners at `clamp(cores / 2, 2, 16)` while right-sizing `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, `NEXTEST_TEST_THREADS`, `GOMAXPROCS`, `PYTEST_XDIST_AUTO_NUM_WORKERS`, and `VITEST_MAX_THREADS`, bypassing nested invocations via `ZTEST_SLOT_HELD=1` with zero deadlocks.
- **Wait-free shared-memory telemetry (`ZTSTATS3`):** In-process atomic counters flush once at exit via `MAP_SHARED` `mmap` (Unix) or `MapViewOfFile` (Windows) `AtomicU64::fetch_add`, preserving **256 / 256** concurrent multi-worktree run counts with zero lost updates (`ztest --stats`).

Run `ztest --bench` on your own machine to reproduce the 100 MiB multi-tier SIMD throughput (`x86_64-avx512bw`, `x86_64-avx2`, `x86_64-sse2`, or `aarch64-neon`) and workspace walk latency locally.
