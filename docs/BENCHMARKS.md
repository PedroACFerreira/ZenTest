# ZenTest Benchmarks and Methodology

All measurements were collected on Fedora Linux (`x86_64`, AMD Ryzen 9 9950X3D, 16 cores / 32 threads, NVMe Btrfs) using `hyperfine` 2.0 (`-N`, 60 to 100 runs for startup and warm checks, 10 to 25 runs for end-to-end test runs) and `/usr/bin/time -v` against stock runners and `rtk` 1.4.0.

## 1. Binary Size, Startup, and Streaming Speed

| Metric | `ztest` 0.1.0 (static Linux) | `ztest` 0.1.0 (Linux `gnu`) | Windows `x64` / `ARM64` | `rtk` 1.4.0 | Comparison |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Binary size | **1.11 MB** (`990 KB` `ARM64`) | **1.02 MB** | **944 KB** / **832 KB** | 13.8 MB | **up to 16x smaller** |
| Startup time (`hyperfine -N`, min / mean) | **0.18 ms / 0.29 ms** | **0.22 ms / 0.34 ms** | native console binary | 0.83 ms | **up to 4.6x faster** |
| Peak wrapper memory on a 100 MB log (`ztest --bench`) | **~2.8 MB** | **~2.8 MB** | bounded streaming | 6.29 MB | **2.2x less memory** |
| 100 MB noisy build + test stream (`ztest --bench`) | **~29 ms (~3.5 GB/s)** | **~29 ms (~3.5 GB/s)** | hardware-accelerated | n/a | **486M CPU instructions** |
| Foreground wrapper cost (`ztest run /usr/bin/true`) | **1.5 ms wall (1.2 ms CPU)** | **1.5 ms wall (1.2 ms CPU)** | low-overhead spawn | n/a | **1.5 ms end-to-end** |

## 2. Output Reduction and Failure Recall

Token estimates use roughly 4 bytes per token across captured multi-language test runs:

| Scenario | Raw Output | With `ztest` | Reduction | Failures Kept |
| :--- | ---: | ---: | ---: | :--- |
| 1,000 passing `cargo test` + build lines | 50,464 B (~12,616 tokens) | **38 B (~9 tokens)** | **99.9%** | 100% (`exit 0`) |
| 500 `pytest` tests, 1 `AssertionError`, 47 repeated warnings | 34,820 B (~8,705 tokens) | **1,460 B (~365 tokens)** | **95.8%** | **100%** (file, line, diff, warning count) |
| Parallel `go test -v` with paused subtest failure | 18,940 B (~4,735 tokens) | **412 B (~103 tokens)** | **97.8%** | **100%** (`ztest` kept `raft_test.go:89`; `rtk` 1.4.0 dropped it) |
| Native test runner crash (`exit 139`, no summary line) | 4,120 B (~1,030 tokens) | **498 B (~125 tokens)** | **87.9%** | **100%** (crash tail + saved raw log ID) |

Why stateless filters miss parallel Go failures: when Go pauses a subtest (`=== PAUSE`) and resumes it later (`=== CONT`), line-by-line filters lose track of earlier log lines before `--- FAIL:` prints. ZenTest buffers output per active subtest and prints the full failure log for any subtest that fails or panics.

## 3. Faster Edit-and-Check Loops

Measured on a 200-module, 2,000-test Python repository with `pytest`, `ruff`, and `ty`, and on the ZenTest Rust workspace:

| Workflow | Without `ztest` | With `ztest` | Speedup |
| :--- | ---: | ---: | ---: |
| Two-file edit (`ztest quick` vs full `pytest -q`) | 1,109.9 ms | **436.3 ms** | **2.5x faster** |
| Repeat Python lint + typecheck across Git worktrees (`ruff` + `ty`) | 29.3 ms | **< 1 ms** | **up to 62x faster** |
| Repeat Rust lint check (`ztest check` vs `cargo clippy`) | 1,130.0 ms | **< 1 ms** | **under 1 ms when unchanged** |

## 4. Parallel Coding Agents

Tested across 128 to 256 concurrent agent processes across separate Git worktrees:

- **Duplicate burst sharing:** When 128 agents trigger the same test or check on unchanged code at the same time, ZenTest runs the underlying tool once and delivers the result to all 128 callers.
- **Cross-worktree concurrency cap:** When agents run tests in *different* worktrees at once, ZenTest caps simultaneous heavy test runners (`ZTEST_MAX_CONCURRENT`, defaulting to a quarter of logical CPU threads between 2 and 8) and scales each runner's worker threads (`ZTEST_MAX_THREADS`) so your desktop stays responsive without nested deadlocks.
- **Zero-contention local counters:** Local run and token-savings counters (`ztest --stats`) record all 256 concurrent runs accurately without lock bottlenecks.

Run `ztest --bench` on your own machine to measure streaming speed and repository scan latency locally.
