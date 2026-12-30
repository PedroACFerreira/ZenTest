---
name: zentest
description: Use ZenTest (ztest) across Linux, macOS, Windows, and BSDs for lossless-on-failure test/build output distillation, smart affected-test selection (ztest quick), instant failure reruns (ztest failed), zero-subprocess warm cross-worktree lint/typecheck gates (ztest check), swarm slot throttling, and raw log inspection (ztest log).
---

# ZenTest (`ztest`) Agent Guide

`ztest` keeps verification fast, cross-platform (Linux, macOS, Windows, BSDs), and context-window clean across Rust, Python, TypeScript/JS, SQL, and Go without dropping compiler errors, assertion diffs, panics, or failing test logs.

## Core Commands

- Run affected tests ordered by historical co-failure priority:
  ```bash
  ztest quick
  ```
- Re-run only the exact tests that failed on the previous run:
  ```bash
  ztest failed
  ```
- Run parallel incremental lint and typecheck (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint` + `tsc`, `sqruff`, `go vet`) using cross-worktree content-addressed stamps (`~0.3–0.5 ms` warm hit with zero child processes):
  ```bash
  ztest check
  ```
- Wrap any explicit test or build command (`pytest`, `cargo test`, `cargo nextest`, `vitest`, `jest`, `go test`):
  ```bash
  ztest run pytest
  ztest run cargo test
  ```
- Inspect the byte-exact raw spillover log from any failure, check wait-free swarm telemetry, or cap cross-worktree concurrency (`ZTEST_MAX_CONCURRENT=4`):
  ```bash
  ztest log latest --lines 1:80
  ztest log <run_id> --grep AssertionError
  ztest --stats
  ```
