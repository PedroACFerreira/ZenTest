<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo-lockup-dark.svg">
  <img alt="ZenTest" src="assets/brand/logo-lockup-light.svg" height="52">
</picture>

**A drop-in test wrapper that keeps the failures and folds everything that passed.**

[![ci](https://github.com/PedroACFerreira/ZenTest/actions/workflows/ci.yml/badge.svg)](https://github.com/PedroACFerreira/ZenTest/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/PedroACFerreira/ZenTest)](https://github.com/PedroACFerreira/ZenTest/releases)
[![license](https://img.shields.io/badge/license-MIT%20%2F%20Unlicense-blue)](#credits-and-license)

</div>

<br>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/bench-hero-dark.svg">
    <img alt="ZenTest cuts passing test output by up to 99.9% (12,616 to 9 estimated tokens) and failing test output by up to 95.8% while keeping 100% of failures across our Rust, Python, Vitest, Go parallel subtest, and crash fixtures, running affected tests up to 2.5x faster and warm cross-worktree checks up to 62x faster." src="assets/brand/bench-hero-light.svg" width="760">
  </picture>
</p>

`ztest` runs your existing `pytest`, `cargo test`, `cargo nextest`, `vitest`, `jest`, or `go test` across Linux, macOS, Windows, and BSDs and prints a short result with the exact exit code. It ships as a `~1 MiB` Rust binary (`832 to 944 KiB` Windows `ARM64`/`x64`, `990 KiB` static Linux `ARM64`, `1,048 KiB` Linux `gnu`, `1,137 KiB` static Linux `musl`). In an interactive terminal or when JSON/JUnit output is requested, `ztest` hands straight off to your stock runner unchanged.

- **Less to read, with the failures intact.** Output shrinks by up to `99.9%` on passing runs (`12,616` to `9` estimated tokens) and up to `95.8%` on failing runs, keeping every compiler error, assertion diff, panic, parallel Go subtest log, and crash tail in our test fixtures while saving up to `64 MiB` of raw output per run in `~/.cache/ztest/runs`.
- **Shorter waits between edits.** `ztest quick` runs the tests your edit can reach ordered by historical co-failure (`436 ms` vs `1,110 ms` full `pytest`, up to `2.5x` faster on a 2,000-test repo). `ztest check` runs missed polyglot linters concurrently and skips `cargo clippy`, `ruff`, `ty`, `oxlint`, `tsc`, `sqruff`, and `go vet` runs that already passed on the same code and lockfile state across worktrees (warm hits under `1 ms` vs `29.3 ms` `ruff + ty`, up to `62x` faster with zero child processes).
- **Built for multi-OS coding agents and massive swarms.** `ztest --audit-agents --fix` installs a short skill file for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor without editing `AGENTS.md` or touching `rg`, `find`, `cat`, or `git`. Identical concurrent bursts coalesce onto a single test run, while distinct worktree runs share a crash-safe concurrency slot pool (`ZTEST_MAX_CONCURRENT`) that right-sizes runner thread counts and records wait-free shared-memory telemetry (`stats.bin`).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/PedroACFerreira/ZenTest/main/scripts/install.sh | bash
```

This installs `ztest` into `~/.local/bin` and wires agent skill files without wrapping any system runner. To also install loop-safe shims for `pytest`, `vitest`, `jest`, and `nextest` so headless agents benefit automatically:

```sh
curl -fsSL https://raw.githubusercontent.com/PedroACFerreira/ZenTest/main/scripts/install.sh | bash -s -- --auto
```

On Windows (`x86_64` or `ARM64`), run in PowerShell:

```powershell
irm https://raw.githubusercontent.com/PedroACFerreira/ZenTest/main/scripts/install.ps1 | iex
```

Build from source or grab prebuilt archives for Linux (`x86_64` and `aarch64`, static `musl` and `gnu`), macOS 11+ (`arm64` and `x86_64`), Windows (`x86_64` and `aarch64`), and FreeBSD (`x86_64`) from [releases](https://github.com/PedroACFerreira/ZenTest/releases):

```sh
cargo install --locked --git https://github.com/PedroACFerreira/ZenTest zentest
```

## Quick tour

```sh
# Run affected tests first, rerun exact failures, or verify incremental lint and typechecks
ztest quick
ztest failed
ztest check

# Wrap any explicit test or build command, or inspect saved raw spillover output
ztest run pytest
ztest run go test ./...
ztest log latest --lines 1:80

# Check workspace wiring, inspect local telemetry, wire coding agents, or benchmark 100 MiB streams
ztest --doctor
ztest --stats
ztest --audit-agents --fix
ztest --bench
```

Re-running `install.sh` with `--uninstall` (or `install.ps1 -Uninstall` on Windows) removes `ztest` shims, restores any `.bak-pre-ztest` backup, and deletes installed skill files. Set `ZTEST_RAW=1` or `ZTEST_BYPASS=1` to bypass distillation for one command, or `ZTEST_TELEMETRY=0` to disable local `~/.cache/ztest/v1/stats.bin` counters.

## Updates

`ztest update` downloads the archive for this machine from GitHub Releases, checks it against `SHA256SUMS`, and swaps the `ztest` binary plus any copied runner shims with an atomic rename. `--check` only reports whether a newer release exists. `--force` installs even when the version string already matches.

```sh
ztest update --check
ztest update
ztest update --force
ztest auto-update status
ztest auto-update off
ztest auto-update on
```

Background checks are on by default. A normal command may start one detached check at most every 24 hours, and that check does not block the command in front of it. `ZTEST_NO_AUTO_UPDATE=1` skips the check for the current process. `ztest auto-update off` records a lasting opt-out (`on` turns it back on, `status` prints the effective setting). The installers accept the same opt-out up front: `--no-auto-update` on `install.sh`, and `-NoAutoUpdate` on `install.ps1`.

## Benchmarks

| Workload | Baseline | `ztest` 0.1.0 | Gain |
| :--- | :--- | ---: | ---: |
| 1,000 passing `cargo test` lines | 50,464 B (~12,616 tok) | **38 B (~9 tok)** | **up to 99.9% fewer tokens** |
| 500 `pytest` tests, 1 `AssertionError`, 47 warnings | 34,820 B (~8,705 tok) | **1,460 B (~365 tok)** | **up to 95.8% fewer tokens** |
| Parallel `go test -v` (`=== PAUSE` / `=== CONT` fail) | `rtk` 1.4.0 (dropped error) | **412 B (kept `raft_test.go:89`)** | **100% fixture recall** |
| CLI startup (`hyperfine -N`) & binary size vs `rtk` 1.4.0 | 0.83 ms / 13.8 MiB | **0.18 ms min (`musl`) / 0.81 to 1.11 MiB** | **up to 4.6x faster / 16x smaller** |
| 100 MiB noisy ANSI stream (`ztest --bench`, `AVX-512BW`) | 6.29 MiB (`rtk` startup RSS) | **~20 ms (`5.0 GiB/s`) / ~2.2 MiB RSS** | **-49% instructions (923M to 471M), -50% cycles** |
| `ztest run /usr/bin/true` wrapper overhead | n/a | **3.1 ms (0.35 ms user CPU)** | foreground wrapper cost |
| 2-file edit on 2,000-test repo (`ztest quick` vs `pytest`) | 1,109.9 ms | **436.3 ms** | **up to 2.5x faster** |
| Warm cross-worktree Python check (`ruff` + `ty`) | 29.3 ms | **< 1 ms** | **up to 62x faster** |

Measured on AMD Ryzen 9 9950X3D (Linux `x86_64`) with `hyperfine 2.0.0` and `/usr/bin/time -v`. Full methodology and per-scenario tables live in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## How it works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/how-it-works-dark.svg">
    <img alt="ZenTest routes interactive TTYs and JSON callers straight to the stock runner, streams raw output into ~/.cache/ztest/runs while distilling failures via SIMD parsers, and shares authenticated cross-worktree import and check stamps in ~/.cache/ztest/v1." src="assets/brand/how-it-works-light.svg" width="760">
  </picture>
</p>

1. **Direct handoff for humans and JSON callers.** Interactive terminals and machine flags (`--json`, `--junit-xml`, `--message-format=json`, `-json`) `exec` straight into your stock tool with zero bytes altered.
2. **SIMD streaming distiller plus spillover log.** Raw pipe bytes write untouched to `~/.cache/ztest/runs/<id>.log` (`0600`, up to `64 MiB` per run, 24h expiry) while per-language state machines fold passing noise and keep compiler diagnostics, diffs, panics, Go parallel subtest buffers, and crash tails (up to `4 MiB` inline).
3. **Cross-worktree authenticated cache.** Static reverse-import graphs (`ZTESTIDX`), co-failure history (`ZTCOFAIL`), and lockfile-aware check stamps (`ZTESTCHK`) live in `~/.cache/ztest/v1` keyed by `git-common-dir` and protected by a per-user MAC key, never touching `/tmp` or `.git/`.
4. **Headless process guard.** Identical concurrent agent runs coalesce onto one execution (`ZTESTFLT`), and abandoned agent pipes reap their child process group cleanly via `pidfd`, `kqueue`, `SIGCHLD`, or Windows Job Objects.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for binary formats and safety invariants.

## When ztest won't help

- **Small, quiet test suites.** If your runner already prints ten lines, there is very little output to fold.
- **One slow monolithic test.** `ztest` skips unrelated test files and folds output; it cannot speed up code inside a single slow test.
- **Edits that reach everything.** Changes to shared configs, lockfiles, root `conftest.py`, or single-crate Rust workspaces run the full suite.
- **Dynamic imports and reflection.** `ztest quick` traces static imports, so runtime plugin loading can be missed; always run the full suite in CI.
- **Machine-readable reporters and oversized logs.** `--json` and `--junit-xml` runs pass through untouched, and saved spillover logs cap at `64 MiB` per run for 24 hours.

## Companion tools

ZenTest is part of a small family of drop-in Rust CLI accelerators with external caches and strict caller safety:

- **[ZenGrep (`zrg`)](https://github.com/PedroACFerreira/ZenGrep)**: drop-in `rg` accelerator with an automatic trigram cache (`1 ms` warm symbol searches).
- **[ZenFind (`zf` / `zfd`)](https://github.com/PedroACFerreira/ZenFind)**: sub-millisecond file discovery and `fd`-compatible search.
- **[ZenGit (`zgit`)](https://github.com/PedroACFerreira/ZenGit)**: drop-in `git` accelerator for millisecond history search (`git log -S` and `-G`) with stock `git` output parity.

## Credits and license

ZenTest delegates test execution, linting, and typechecking to your installed toolchain (`cargo`, `nextest`, `pytest`, `ruff`, `ty`, `vitest`, `jest`, `oxlint`, `sqruff`, and `go`).

ZenTest is copyright (c) 2026 Pedro Ferreira and is dual-licensed under the [MIT license](LICENSE-MIT) or [The Unlicense](UNLICENSE), at your option (see [COPYING](COPYING)).
