# Changelog

## 0.1.0 (2026-12-29)

Initial release of `ZenTest` (`ztest`).

- **Lossless-on-failure test and build distillation:** Fused single-pass AVX2/SSE2/NEON/SWAR streaming ANSI/progress stripper (`~2.50 GiB/s`, `0.53 MiB` static `musl` RSS) and structured parsers for Rust (`cargo test`, `cargo nextest`, `cargo clippy`/`check`/`build`), Python (`pytest`, `unittest`, `ruff`, `ty`), TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`), and Go (`go test` including parallel `=== PAUSE`/`=== CONT` subtests and `-race`, `go vet`).
- **Byte-exact raw spillover logs & local telemetry:** Every distilled run writes raw output to `~/.cache/ztest/runs/<run_id>.log` (`0600` mode, `512 MiB` ring cap, 24h TTL) inspectable via `ztest log [latest|<id>] [--lines A:B] [--grep <pat>]`, and records lock-merged local savings/hit telemetry in `~/.cache/ztest/v1/stats.bin` (`ztest --stats`, `ZTEST_TELEMETRY=0` opt-out).
- **Smart inner-loop commands:** `ztest quick` (metadata-gated static reverse-import graph + historical co-failure priority), `ztest failed` (exact failed-target reruns per worktree), and `ztest check` (cross-worktree lock-merged incremental lint and typecheck stamps with zero-subprocess warm hits).
- **Massive-swarm process guard:** Session-env-invariant singleflight storm coalescing (`ZTFLGHT3`, 15 ms burst window) verified across 128 concurrent agents plus `pidfd` / `kqueue` / `SIGCHLD` / Windows Job Object orphan process-group reaping when a headless caller closes its pipe.
- **Safe agent & shim wiring:** `ztest --audit-agents [--fix] [--shims]` installs skills for Claude Code, Codex, Cursor, Grok Build, Antigravity, OpenCode, Aider, and Raptor plus optional multi-hop loop-safe runner shims (coexisting cleanly with `kache` and `sccache`) without touching `AGENTS.md` or intercepting `rg`, `find`, `cat`, or `git`.
