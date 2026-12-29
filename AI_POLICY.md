# AI Contribution Policy

AI coding assistants may be used to draft code, benchmarks, or documentation, subject to strict human and automated verification:

1. Every pull request must pass `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` across Linux, macOS, and Windows targets, and the full differential parity, fuzz, process-group reaper, and singleflight suites.
2. Zero silent signal drops: any change to a language parser in `src/distill/` must prove 100% preservation of compiler errors, assertion diffs, panics, data races, and failing test output.
3. Keep the crate dependency-minimal (`libc` on Unix, zero third-party crates on Windows) and every `.rs` source file clean, direct, and under `120 KB`.
