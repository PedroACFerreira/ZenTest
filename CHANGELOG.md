# Changelog

## 0.1.2 (2026-12-30)

- **Root-cause traceback deduplication in `pytest`:** When multiple tests or parametrized cases fail with the exact same file, line, and exception text (and have no captured test output), `ztest` prints the full traceback once on the first failure and collapses later identical tracebacks to a single reference line while keeping every `FAILED` node ID in the summary and every distinct assertion diff in full.
- **Tighter `cargo nextest` failure output:** Strips empty per-test `libtest` `stdout` boilerplate (`running 1 test` .. `test result: FAILED`), repeated `RUST_BACKTRACE=1` hints, and duplicate post-`Summary` failure recaps while preserving any real user `stdout` and `failure-output = "final"` diagnostics.
- **Smart repository attribution for scratch clones:** When tests run inside generic temporary directories such as `repo`, `worktree`, or `checkout`, `ztest --stats` resolves the real repository name from `.git/config` (`remote.origin.url`) or package manifests (`Cargo.toml`, `pyproject.toml`, `package.json`) so worker clones roll into their parent project instead of showing up as `repo`.
- **Safe automatic `uv` wrapper support:** `ztest` stand-ins for `uv` now pass non-test commands (`uv sync`, `uv lock`, `uv pip`, `uv add`, `uv run script.py`, `uv run -s ...`) straight through to `uv` untouched while automatically unwrapping and distilling `uv run pytest`, `uv run -m pytest`, `uv run -w <pkg> pytest`, `uv run ruff check`, and `uv run ty check`.

## 0.1.1 (2026-12-30)

- **Per-project, per-runner, and invocation-mode telemetry:** `ztest --stats` (and `--json`) now breaks local runs and token savings down by project (rolling linked Git worktrees up to their shared repository name), by test runner or checker, and by explicit `ztest` calls versus automatic runner stand-ins, while migrating existing `0.1.0` stats files seamlessly.
- **Automatic `cargo nextest` stand-in and formatter passthrough:** `ztest --audit-agents --fix --shims` (and `install.sh --auto`) now links `cargo-nextest` alongside `nextest` so `cargo nextest run` routes through ZenTest automatically without wrapping `cargo`, and `ruff format` / `biome format` pass straight through untouched when shimmed.

## 0.1.0 (2026-12-30)

First public release of `ZenTest` (`ztest`) for Linux, macOS, Windows, and BSDs.

Highlights:

- **Short test summaries with whole failures:** Wraps `cargo test`, `cargo nextest`, `pytest`, `unittest`, `vitest`, `jest`, and `go test` (including paused parallel Go subtests and `-race`), collapsing passing noise by up to 99.9% while keeping every compiler error, assertion diff, panic, and crash tail intact. Interactive terminals and JSON or JUnit flags pass straight through to the underlying tool unchanged.
- **Saved raw logs and local savings counters:** Saves up to 64 MB of untouched runner output per run for 24 hours in `~/.cache/ztest/runs` (`%LOCALAPPDATA%\ztest` on Windows) so `ztest log latest` can inspect any slice without re-running tests, alongside local-only token and time savings in `ztest --stats`.
- **Faster edit-and-check loops:** `ztest quick` runs only the tests reachable from your edited files, ordered by tests that have failed together before; `ztest failed` re-runs the exact broken tests from your last run; and `ztest check` runs changed linters and typecheckers (`cargo clippy`, `ruff`, `ty`, `oxlint`, `tsc`, `sqruff`, `go vet`) in parallel while skipping checks that already passed on the same files and lockfiles across Git worktrees.
- **Built for parallel coding agents:** `ztest --audit-agents --fix` installs skill guides for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor (plus optional runner stand-ins via `--shims`) without editing `AGENTS.md` or touching `rg`, `find`, `cat`, or `git`. Concurrent identical runs share a single test execution, separate worktrees share a bounded runner pool so dozens of agents do not overload the machine, and disconnected pipes clean up their child processes automatically.
- **Verified GitHub Release updates:** `ztest update` (and non-blocking 24-hour background checks controlled by `ztest auto-update on|off|status`) verifies release archives against `SHA256SUMS` before replacing `ztest` and any installed stand-ins. Prebuilt ~1 MB binaries ship for Linux (`x86_64` and `ARM64`, both `gnu` and static `musl`), macOS (Apple Silicon and Intel), and Windows (`x64` and `ARM64`).
