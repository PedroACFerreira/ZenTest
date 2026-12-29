# Changelog

## 0.1.0 (2026-12-29)

Initial release of `ZenTest` (`ztest`).

- **Lossless-on-failure test and build distillation:** Streaming SIMD ANSI/progress stripper and structured parsers for Rust (`cargo test`, `cargo nextest`, `cargo clippy`/`check`/`build`), Python (`pytest`, `unittest`, `ruff`, `ty`), TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`), and Go (`go test` including parallel `=== PAUSE`/`=== CONT` subtests and `-race`, `go vet`).
- **Byte-exact raw spillover logs:** Every distilled run writes raw output to `~/.cache/ztest/runs/<run_id>.log` (`0600` mode, `512 MiB` ring cap, 24h TTL) inspectable via `ztest log [latest|<id>] [--lines A:B] [--grep <pat>]`.
- **Smart inner-loop commands:** `ztest quick` (static reverse-import graph + historical co-failure priority), `ztest failed` (exact failed-target reruns per worktree), and `ztest check` (cross-worktree content-addressed incremental lint and typecheck stamps).
- **Headless process guard:** Singleflight storm coalescing (`ZTESTFLT`) for simultaneous identical agent runs plus `pidfd` / `kqueue` / `SIGCHLD` / Windows Job Object orphan process-group reaping when a headless caller closes its pipe.
- **Safe agent wiring:** `ztest --audit-agents [--fix] [--shims]` installs skills for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor plus optional loop-safe runner shims without touching `AGENTS.md` or intercepting `rg`, `find`, `cat`, or `git`.
