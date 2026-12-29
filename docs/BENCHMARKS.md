# ZenTest Benchmarks and Methodology

All measurements were collected on a Linux `x86_64` workstation (AMD Ryzen 9 9950X3D, 16C/32T, NVMe Btrfs) using `hyperfine 2.0.0` (`-N`, 100 runs for startup, 10 to 25 runs for end-to-end suites) and `/usr/bin/time -v` against stock runners and `rtk 1.4.0`.

## 1. Wrapper Footprint, Startup Latency, and 100 MiB Stream Throughput

| Metric | `ztest` 0.1.0 (static `musl`) | `ztest` 0.1.0 (`gnu`) | `rtk` 1.4.0 | Ratio vs `rtk` |
| :--- | ---: | ---: | ---: | ---: |
| Stripped binary size | **1,013 KiB** (0 dynamic libs) | **925 KiB** | 13,800 KiB | **up to 14.9x smaller** |
| CLI startup (`hyperfine -N`, median) | **0.14 ms** | **0.32 ms** | 0.83 ms | **up to 5.8x faster** |
| Startup CPU instructions | **19,797** | 84,110 | 1,498,163 | **up to 75x fewer** |
| Peak RSS on 100 MiB noisy ANSI stream | **3.39 MiB** | **3.66 MiB** | 6.29 MiB | **1.8x lower RAM** |
| 100 MiB stream distillation time | **81.6 ms** (1.20 GiB/s) | **94.6 ms** (1.03 GiB/s) | N/A | > 1 GiB/s single-pass |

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
| Warm `ztest check` on `ZenTest` Rust crate vs `cargo clippy` | 1,130.0 ms | **0.78 ms** | **up to 1,400x faster** |

Run `ztest --bench` on your own machine to reproduce the 100 MiB streaming throughput, failure-recall check, and startup comparison locally.
