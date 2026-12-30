---
name: zentest
description: Use ZenTest (ztest) for lossless-on-failure test/build output distillation, smart affected-test selection (ztest quick), instant failure reruns (ztest failed), cross-worktree incremental lint/typecheck gates (ztest check), and raw log inspection (ztest log).
---

# ZenTest (`ztest`) Agent Guide

`ztest` keeps verification fast and context-window clean across Rust, Python, TypeScript/JS, SQL, and Go without dropping compiler errors, assertion diffs, panics, or failing test logs.

## Core Commands

- Run affected tests ordered by historical co-failure priority:
  ```bash
  ztest quick
  ```
- Re-run only the exact tests that failed on the previous run:
  ```bash
  ztest failed
  ```
- Run incremental lint and typecheck (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint`, `sqruff`, `go vet`) using cross-worktree content-addressed stamps:
  ```bash
  ztest check
  ```
- Wrap any explicit test or build command (`pytest`, `cargo test`, `cargo nextest`, `vitest`, `jest`, `go test`):
  ```bash
  ztest run pytest
  ztest run cargo test
  ```
- Inspect the byte-exact raw spillover log from any failure, or check local token-savings telemetry:
  ```bash
  ztest log latest --lines 1:80
  ztest log <run_id> --grep AssertionError
  ztest --stats
  ```
