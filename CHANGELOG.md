# Changelog

## 0.1.0 (2026-12-30)

First public release of `ZenTest` (`ztest`) for Linux, macOS, Windows, and BSDs.

Highlights:

- **Short test summaries with whole failures:** Wraps `cargo test`, `cargo nextest`, `pytest`, `unittest`, `vitest`, `jest`, and `go test` (including paused parallel Go subtests and `-race`), collapsing passing noise by up to 99.9% while keeping every compiler error, assertion diff, panic, and crash tail intact. Interactive terminals and JSON or JUnit flags pass straight through to the underlying tool unchanged.
- **Saved raw logs and local savings counters:** Saves up to 64 MB of untouched runner output per run for 24 hours in `~/.cache/ztest/runs` (`%LOCALAPPDATA%\ztest` on Windows) so `ztest log latest` can inspect any slice without re-running tests, alongside local-only token and time savings in `ztest --stats`.
- **Faster edit-and-check loops:** `ztest quick` runs only the tests reachable from your edited files, ordered by tests that have failed together before; `ztest failed` re-runs the exact broken tests from your last run; and `ztest check` runs changed linters and typecheckers (`cargo clippy`, `ruff`, `ty`, `oxlint`, `tsc`, `sqruff`, `go vet`) in parallel while skipping checks that already passed on the same files and lockfiles across Git worktrees.
- **Built for parallel coding agents:** `ztest --audit-agents --fix` installs skill guides for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor (plus optional runner stand-ins via `--shims`) without editing `AGENTS.md` or touching `rg`, `find`, `cat`, or `git`. Concurrent identical runs share a single test execution, separate worktrees share a bounded runner pool so dozens of agents do not overload the machine, and disconnected pipes clean up their child processes automatically.
- **Verified GitHub Release updates:** `ztest update` (and non-blocking 24-hour background checks controlled by `ztest auto-update on|off|status`) verifies release archives against `SHA256SUMS` before replacing `ztest` and any installed stand-ins. Prebuilt ~1 MB binaries ship for Linux (`x86_64` and `ARM64`, both `gnu` and static `musl`), macOS (Apple Silicon and Intel), and Windows (`x64` and `ARM64`).
