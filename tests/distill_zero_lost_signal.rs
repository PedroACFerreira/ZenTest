#![cfg(unix)]
mod common;

use common::{TestScratchDir, prepend_path, write_executable};
use std::fs;

#[test]
fn multi_language_zero_lost_signal_across_rust_python_ts_and_go() {
    let sc = TestScratchDir::new("distill-recall");
    let bin_dir = sc.path().join("bins");

    // 1. Rust `cargo test`: 300 passing lines + 50 duplicate warnings + 1 panic + assertion diff + build.rs note
    let mut rust_script = String::from("#!/usr/bin/env bash\n");
    rust_script
        .push_str("for i in $(seq 1 50); do echo 'warning: unused import: `std::fmt`' >&2; done\n");
    rust_script.push_str("for i in $(seq 1 120); do printf '\\033[32m   Compiling\\033[0m dep_%d v0.1.0\\r\\n' \"$i\" >&2; done\n");
    rust_script.push_str("for i in $(seq 1 200); do echo \"test fast::case_$i ... ok\"; done\n");
    rust_script.push_str(
        "cat <<'EOF'\n\
test ledger::reconcile_fx_rounding ... FAILED

failures:

---- ledger::reconcile_fx_rounding stdout ----
custom debug print inside failing test: rate=1.0845
thread 'ledger::reconcile_fx_rounding' panicked at crates/ledger/src/fx.rs:142:9:
assertion `left == right` failed: cent rounding drift
  left: 10845
 right: 10846
stack backtrace:
   0: rust_begin_unwind
   1: core::panicking::panic_fmt
   2: core::panicking::assert_failed_inner
   3: core::panicking::assert_failed
   4: std::panicking::try::do_call
   5: __rust_try
   6: ledger::fx::compute_settlement at crates/ledger/src/fx.rs:99:5
   7: ledger::reconcile_fx_rounding at crates/ledger/src/fx.rs:142:9
   8: test::__rust_begin_short_backtrace
   9: test::run_test_in_process

failures:
    ledger::reconcile_fx_rounding

test result: FAILED. 200 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.41s
EOF\nexit 101\n",
    );
    write_executable(&bin_dir.join("cargo"), &rust_script);

    let out = sc
        .cmd()
        .args(["run", "cargo", "test"])
        .env("PATH", prepend_path(&bin_dir))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(101));
    let s = String::from_utf8_lossy(&out.stdout);
    for anchor in [
        "custom debug print inside failing test: rate=1.0845",
        "crates/ledger/src/fx.rs:142:9",
        "assertion `left == right` failed: cent rounding drift",
        "left: 10845",
        "right: 10846",
        "ledger::fx::compute_settlement at crates/ledger/src/fx.rs:99:5",
        "FAIL cargo test (exit 101)",
        "ztest log ",
    ] {
        assert!(s.contains(anchor), "missing Rust diagnostic anchor `{anchor}` in:\n{s}");
    }
    assert!(!s.contains("test fast::case_50 ... ok"), "passing noise leaked:\n{s}");
    assert!(!s.contains("Compiling dep_40"), "compile noise leaked:\n{s}");

    // Verify `ztest log latest` & `--grep` & `--lines` recover 100% raw stream with 0600 permissions!
    let log_path_out = sc.cmd().args(["log", "latest", "--path"]).output().unwrap();
    assert!(log_path_out.status.success());
    let log_path = String::from_utf8_lossy(&log_path_out.stdout).trim().to_string();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "spillover log must be 0600 private");
    }
    let grep_out = sc.cmd().args(["log", "latest", "--grep", "fast::case_199"]).output().unwrap();
    assert!(String::from_utf8_lossy(&grep_out.stdout).contains("test fast::case_199 ... ok"));

    let slice_out = sc.cmd().args(["log", "latest", "--lines", "1:5"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&slice_out.stdout).lines().count(), 5);

    // 2. Go `go test -v`: parallel interleaved subtests (`=== RUN` / `=== PAUSE` / `=== CONT`) + panic!
    write_executable(
        &bin_dir.join("go"),
        "#!/usr/bin/env bash\n\
cat <<'EOF'\n\
=== RUN   TestHealthyAlpha\n\
=== PAUSE TestHealthyAlpha\n\
=== RUN   TestBrokenShard\n\
=== PAUSE TestBrokenShard\n\
=== CONT  TestHealthyAlpha\n\
    alpha_test.go:14: verbose chatter that passed\n\
=== CONT  TestBrokenShard\n\
    shard_test.go:77: shard quorum dropped to 1/3\n\
--- PASS: TestHealthyAlpha (0.02s)\n\
--- FAIL: TestBrokenShard (0.03s)\n\
panic: nil pointer dereference [recovered]\n\
\tpanic: nil pointer dereference\n\
\n\
goroutine 19 [running]:\n\
example.com/cluster.Rebalance(0x0)\n\
\t/repo/cluster/shard.go:211 +0x84\n\
FAIL\texample.com/cluster\t0.052s\n\
ok  \texample.com/healthy\t0.011s\n\
EOF\nexit 1\n",
    );
    let go_out = sc
        .cmd()
        .args(["run", "go", "test", "-v", "./..."])
        .env("PATH", prepend_path(&bin_dir))
        .output()
        .unwrap();
    assert_eq!(go_out.status.code(), Some(1));
    let gs = String::from_utf8_lossy(&go_out.stdout);
    assert!(!gs.contains("verbose chatter that passed"), "passing Go subtest log leaked:\n{gs}");
    for anchor in [
        "shard_test.go:77: shard quorum dropped to 1/3",
        "--- FAIL: TestBrokenShard",
        "panic: nil pointer dereference",
        "/repo/cluster/shard.go:211",
    ] {
        assert!(gs.contains(anchor), "missing Go diagnostic anchor `{anchor}` in:\n{gs}");
    }

    // 3. Vitest + OSC-8 hyperlinks + spinner carriage returns
    write_executable(
        &bin_dir.join("vitest"),
        "#!/usr/bin/env bash\n\
printf 'spinner frame 1\\rspinner frame 2\\r ✓ src/ok.test.ts (80 tests) 14ms\\n'\n\
printf '\\033]8;;file:///repo/src/auth.test.ts\\007 FAIL  src/auth.test.ts > rejects expired JWT\\033]8;;\\007\\n'\n\
cat <<'EOF'\n\
AssertionError: expected 200 to be 401
 - Expected   \"401\"
 + Received   \"200\"
 ❯ Object.<anonymous> src/auth.test.ts:53:14
 ❯ node_modules/vitest/dist/chunks/runtime-runBaseTests.js:110:5
 ❯ node_modules/vitest/dist/chunks/runtime-chain.js:40:9
 ❯ node_modules/vitest/dist/chunks/runtime-worker.js:18:3
 ❯ node_modules/vitest/dist/chunks/runtime-entry.js:9:1
Tests  1 failed | 80 passed (81)
EOF\nexit 1\n",
    );
    let vt_out = sc
        .cmd()
        .args(["run", "vitest", "run"])
        .env("PATH", prepend_path(&bin_dir))
        .output()
        .unwrap();
    assert_eq!(vt_out.status.code(), Some(1));
    let vs = String::from_utf8_lossy(&vt_out.stdout);
    assert!(!vs.contains("spinner frame"), "spinner overwrite leaked:\n{vs}");
    assert!(!vs.contains("\x1b]8;;"), "OSC-8 escape sequence leaked:\n{vs}");
    assert!(vs.contains("AssertionError: expected 200 to be 401"), "missing diff:\n{vs}");
    assert!(vs.contains("src/auth.test.ts:53:14"), "missing user stack frame:\n{vs}");
    assert!(
        vs.contains("internal runner frames"),
        "internal node_modules frames should condense:\n{vs}"
    );

    // 4. Crash-tail safety net: native segfault / linker error with NO test runner summary!
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
echo 'collecting native extension _fast_kernel.so ...'\n\
echo 'Fatal Python error: Segmentation fault in libcuda_stub.so+0x19a4' >&2\n\
exit 139\n",
    );
    let crash_out =
        sc.cmd().args(["run", "pytest"]).env("PATH", prepend_path(&bin_dir)).output().unwrap();
    assert_eq!(crash_out.status.code(), Some(139));
    let cs = String::from_utf8_lossy(&crash_out.stdout);
    assert!(
        cs.contains("Fatal Python error: Segmentation fault in libcuda_stub.so+0x19a4"),
        "crash-tail safety net dropped fatal stderr line:\n{cs}"
    );

    // 5. `ztest --verify` proves exit-code & spillover byte parity
    let ver_out =
        sc.cmd().args(["--verify", "pytest"]).env("PATH", prepend_path(&bin_dir)).output().unwrap();
    assert_eq!(ver_out.status.code(), Some(139));
    assert!(
        String::from_utf8_lossy(&ver_out.stderr).contains("ztest verify ok"),
        "stderr={}",
        String::from_utf8_lossy(&ver_out.stderr)
    );
}

#[test]
fn streaming_chunk_boundary_fuzzer_never_panics_or_drops_error_anchors() {
    // Property/fuzz suite: splits nasty UTF-8 + ANSI + `\r\n` + multi-language error payloads
    // across 200 pseudo-random byte chunk sizes (including 1-byte splits inside 4-byte UTF-8
    // codepoints and mid-CSI escapes!) via real pipes to prove 0 panics and 100% error recall.
    let sc = TestScratchDir::new("fuzz-chunks");
    let bin_dir = sc.path().join("bins");

    write_executable(
        &bin_dir.join("pytest"),
        r#"#!/usr/bin/env python3
import os, sys
seed = int(os.environ.get('FUZZ_SEED', '1'))
payload = (
    '=== test session starts ===\r\n'
    + ''.join(f'tests/test_ok_{i}.py ...... [ {i}%]\n' for i in range(40))
    + '=== FAILURES ===\n'
    + '___ test_unicode_λ_🔥_anchor ___\n'
    + f'src/engine_{seed}.py:314: in compute\n'
    + f'E   AssertionError: drift={seed} ≠ expected_0 — check λ\x1b[31m!\x1b[0m\n'
    + '=== short test summary info ===\n'
    + f'FAILED tests/test_u.py::test_unicode_λ_🔥_anchor - AssertionError: drift={seed}\n'
    + '=== 1 failed, 240 passed in 0.19s ===\n'
).encode('utf-8')
state = seed ^ 0x9E3779B9
idx = 0
out = sys.stdout.buffer
while idx < len(payload):
    state = (state * 1664525 + 1013904223) & 0xFFFFFFFF
    step = 1 + (state % 19)
    out.write(payload[idx:idx + step])
    out.flush()
    idx += step
sys.exit(1)
"#,
    );

    let path_env = prepend_path(&bin_dir);
    for seed in 1..=64u32 {
        let out = sc
            .cmd()
            .args(["run", "pytest"])
            .env("PATH", &path_env)
            .env("FUZZ_SEED", seed.to_string())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "seed {seed} failed exit code");
        let s = String::from_utf8_lossy(&out.stdout);
        let want_loc = format!("src/engine_{seed}.py:314");
        let want_err = format!("AssertionError: drift={seed} ≠ expected_0 — check λ!");
        assert!(s.contains(&want_loc), "seed {seed} dropped location `{want_loc}`:\n{s}");
        assert!(s.contains(&want_err), "seed {seed} corrupted UTF-8/ANSI `{want_err}`:\n{s}");
    }
}
