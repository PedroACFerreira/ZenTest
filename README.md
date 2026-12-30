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
    <img alt="ZenTest cuts passing test output by up to 99.9% and failing test output by up to 95.8% while keeping every failure across Rust, Python, TypeScript, and Go, running affected tests up to 2.5x faster and warm checks up to 62x faster." src="assets/brand/bench-hero-light.svg" width="760">
  </picture>
</p>

`ztest` (ZenTest) wraps your existing `pytest`, `cargo test`, `cargo nextest`, `vitest`, `jest`, or `go test` on **Linux, macOS, Windows, and BSDs**. When everything passes, a thousand lines become one short line. When something breaks, you get the compiler error, assertion diff, panic, or crash log without the surrounding noise, and with the exact exit code. In a human terminal or when JSON or JUnit output is requested, `ztest` steps aside and runs your tool unchanged.

- **Short summaries, whole failures.** Passing runs shrink by up to 99.9% and failing runs by up to 95.8% while keeping every failure intact, including interleaved parallel Go subtests and unexpected crashes. The untouched output from each run is saved locally for 24 hours (`ztest log latest`) in case you ever want to read the raw lines.
- **Faster edits and repeat checks.** `ztest quick` runs only the tests your edit can reach, starting with tests that have failed together before (up to 2.5x faster on a 2,000-test repo). `ztest check` runs your project's linters and typecheckers (`cargo clippy`, `ruff`, `ty`, `oxlint`, `tsc`, `sqruff`, `go vet`) in parallel and skips anything that already passed on the same files and lockfiles, even across separate Git worktrees (under 1 ms when warm).
- **Ready for coding agents working in parallel.** Installing ZenTest adds skill guides for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor without editing `AGENTS.md` or touching `rg`, `find`, `cat`, or `git`. When multiple agents fire the exact same test or check at once, ZenTest runs it once and shares the result; when an agent times out and disconnects, ZenTest cleans up its child test processes automatically.

## Install

On **Linux** or **macOS**:

```sh
curl -fsSL https://raw.githubusercontent.com/PedroACFerreira/ZenTest/main/scripts/install.sh | bash
```

On **Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/PedroACFerreira/ZenTest/main/scripts/install.ps1 | iex
```

The installer places the ~1 MB `ztest` binary in `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows), installs coding-agent skill guides, and keeps your install current as new [GitHub Releases](https://github.com/PedroACFerreira/ZenTest/releases) ship (verifying SHA-256 checksums before replacing anything). Pass `--auto` to `install.sh` (or run `ztest --audit-agents --fix --shims`) if you also want transparent stand-ins for `pytest`, `vitest`, `jest`, and `nextest` so agents use ZenTest automatically even when they forget `ztest` exists. Run `ztest update` anytime to update on demand, `ztest auto-update off` (or `--no-auto-update` / `-NoAutoUpdate`) to opt out of daily background checks, and `--uninstall` (`-Uninstall`) to remove everything cleanly. Source builds work via Cargo (`Cargo.toml`, Rust 1.89+).

## Everyday Commands

| What you want | Command |
| :--- | :--- |
| Run only tests affected by your current edits | `ztest quick` |
| Re-run only the tests that failed last time | `ztest failed` |
| Run changed lint and type checks across the repo | `ztest check` |
| Wrap any specific test or build command | `ztest run pytest` or `ztest run cargo test` |
| Inspect the untouched log from the last run | `ztest log latest` |
| Check setup health, local savings, or updates | `ztest --doctor`, `ztest --stats`, or `ztest update` |

## Benchmarks

| Task | Baseline | ZenTest | Result |
| :--- | ---: | ---: | ---: |
| 1,000 passing `cargo test` lines | 50.5 KB (~12,616 tokens) | **38 B (~9 tokens)** | **99.9% smaller** |
| 500 `pytest` tests, 1 failure, 47 repeated warnings | 34.8 KB (~8,705 tokens) | **1.46 KB (~365 tokens)** | **95.8% smaller, 100% of failures kept** |
| Parallel `go test -v` with paused subtest failure | `rtk` 1.4 (dropped error) | **412 B** | **Kept failing `raft_test.go:89` log** |
| Two-file edit in a 2,000-test Python repo | 1,110 ms (`pytest`) | **436 ms (`ztest quick`)** | **2.5x faster** |
| Repeat lint + typecheck across Git worktrees | 29.3 ms (`ruff` + `ty`) | **< 1 ms (`ztest check`)** | **62x faster** |
| Wrapper startup and binary size vs `rtk` 1.4 | 0.83 ms / 13.8 MB | **0.18 ms / ~1 MB** | **4.6x faster startup, 13x smaller** |

Measured on Fedora Linux (AMD Ryzen 9 9950X3D) against stock runners and `rtk` 1.4. Full methodology and numbers are in [docs/BENCHMARKS.md](docs/BENCHMARKS.md), or run `ztest --bench` on your own machine.

## Good to Know

- **Small, quiet test suites.** If your runner already prints ten lines, there is very little left to fold.
- **One slow test.** ZenTest skips unrelated test files and trims noise, so it cannot speed up work inside a single slow test.
- **Shared config edits.** Editing lockfiles, shared configs, root `conftest.py`, or a single-crate Rust project runs the full suite so nothing affected is missed.
- **Dynamic imports.** `ztest quick` traces normal imports in source files, so plugins loaded dynamically by name at runtime can be missed. Always run your full suite in CI.
- **Raw output anytime.** Set `ZTEST_RAW=1` to bypass ZenTest for a single command, or `ZTEST_TELEMETRY=0` to turn off local savings counters.

## How It Works

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/how-it-works-dark.svg">
    <img alt="ZenTest passes human terminals and JSON callers straight to the underlying runner, saves the untouched log in ~/.cache/ztest/runs while keeping failures, and shares clean check results across Git worktrees." src="assets/brand/how-it-works-light.svg" width="760">
  </picture>
</p>

ZenTest checks first whether a human terminal or a machine-readable flag (`--json`, `--junit-xml`) is calling; if so, it hands straight off to your installed runner untouched. Otherwise it saves the runner's raw output in your user cache (`~/.cache/ztest` on Unix, `%LOCALAPPDATA%\ztest` on Windows, up to 64 MB per run for 24 hours) while language-aware parsers collapse passing progress lines and keep errors, assertion diffs, panics, and crash tails. Import maps, past failure history, and clean check results live in the same private user cache rather than inside your repository, so linked Git worktrees share warm results right away. Design details are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and on the [project site](https://pedroacferreira.github.io/ZenTest/).

## Companion Tools

- **[ZenGrep (`zrg`)](https://github.com/PedroACFerreira/ZenGrep)**: A drop-in `ripgrep` that remembers your repo (~1 ms repeat searches).
- **[ZenFind (`zf` / `zfd`)](https://github.com/PedroACFerreira/ZenFind)**: Instant whole-disk file search and `fd`-compatible lookup.
- **[ZenGit (`zgit`)](https://github.com/PedroACFerreira/ZenGit)**: A drop-in `git` wrapper for millisecond commit history search (`git log -S` and `-G`).

## Credits and License

ZenTest runs your installed test runners, linters, and typecheckers (`cargo`, `nextest`, `pytest`, `ruff`, `ty`, `vitest`, `jest`, `oxlint`, `sqruff`, and `go`). Copyright (c) 2026 Pedro Ferreira, dual-licensed under the [MIT license](LICENSE-MIT) or [The Unlicense](UNLICENSE), at your option (see [COPYING](COPYING)).
