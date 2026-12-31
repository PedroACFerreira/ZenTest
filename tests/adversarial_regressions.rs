#![cfg(unix)]
mod common;

use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Barrier},
    thread,
};

use common::{TestScratchDir, write_executable, ztest_bin};

#[test]
fn rust_python_go_js_adversarial_parser_edge_cases_preserve_100_percent_signal() {
    let scratch = TestScratchDir::new("adv-parsers");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();

    // 1. Rust 1.101 `(tid)` panic + captured `Checking`/`warning:` inside test + multi-binary counts + SIGABRT Caused by
    write_executable(
        &bin_dir.join("cargo"),
        "#!/usr/bin/env bash
if [[ \"$1\" == \"nextest\" ]]; then
  cat <<'EOF'
        PASS [   0.004s] app::ok_1
   TRY 1 FAIL [   0.012s] app::flaky_abort
  stdout ───
    Checking invariant 3: DRIFT_DETECTED
    warning: inner runtime alert must not be swallowed
    test result: FAILED. 0 passed; 1 failed
    thread 'app::flaky_abort' (99812) panicked at src/engine.rs:77:5:
    invariant broken: expected 0 drift
     SIGUSR1 [   0.008s] app::sig_killed
────────────
     Summary [   0.025s] 3 tests run: 1 passed, 2 failed, 0 skipped
        FAIL [   0.012s] app::flaky_abort
     SIGUSR1 [   0.008s] app::sig_killed
EOF
  exit 100
fi
cat <<'EOF'
     Running unittests src/lib.rs
..
test result: ok. 2 passed; 0 failed; 0 ignored

     Running tests/it_a.rs
...
test result: ok. 3 passed; 0 failed; 0 ignored

     Running tests/it_b.rs
test crash_case ... FAILED

failures:

---- crash_case stdout ----
Checking live state: CORRUPT_PAGE_42
warning: inner subsystem diagnostic line
thread 'crash_case' (44120) panicked at tests/it_b.rs:19:9:
boom_anchor_rust_1101

failures:
    crash_case

test result: FAILED. 0 passed; 1 failed; 0 ignored
EOF
cat >&2 <<'EOF'
error: test failed, to rerun pass `--test it_b`

Caused by:
  process didn't exit successfully: `/repo/target/debug/deps/it_b` (signal: 6, SIGABRT: process abort signal)
EOF
exit 101
",
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

    let r_nextest = Command::new(ztest_bin())
        .args(["run", "cargo", "nextest", "run"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_nextest.status.code(), Some(100));
    let s_nx = String::from_utf8_lossy(&r_nextest.stdout);
    assert!(s_nx.contains("2 failed, 1 passed"), "nextest must not double-count summary: {s_nx}");
    assert!(s_nx.contains("DRIFT_DETECTED"), "captured Checking line dropped: {s_nx}");
    assert!(
        s_nx.contains("inner runtime alert must not be swallowed"),
        "captured warning line dropped: {s_nx}"
    );
    assert!(s_nx.contains("src/engine.rs:77:5"), "Rust 1.101 (tid) panic dropped: {s_nx}");
    assert!(s_nx.contains("SIGUSR1"), "SIGUSR1 failure dropped: {s_nx}");

    let r_cargo = Command::new(ztest_bin())
        .args(["run", "cargo", "test"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_cargo.status.code(), Some(101));
    let s_ct = String::from_utf8_lossy(&r_cargo.stdout);
    assert!(s_ct.contains("1 failed, 5 passed"), "multi-binary counts must sum to 5: {s_ct}");
    assert!(s_ct.contains("CORRUPT_PAGE_42"), "captured Checking line dropped: {s_ct}");
    assert!(s_ct.contains("inner subsystem diagnostic line"), "captured warning dropped: {s_ct}");
    assert!(s_ct.contains("boom_anchor_rust_1101"), "Rust 1.101 panic dropped: {s_ct}");
    assert!(s_ct.contains("SIGABRT"), "Cargo Caused by SIGABRT dropped: {s_ct}");

    // 2. Pytest `===` inside assertion + `-- Docs:` before coverage fail + >60s `(0:01:15)` banner
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash
if [[ \"$1\" == \"--xpass-ok\" ]]; then
  cat <<'EOF'
============================= test session starts ==============================
collected 2 items
tests/test_ok.py::test_a PASSED                                          [ 50%]
tests/test_ok.py::test_b XPASS                                           [100%]
========================= 1 passed, 1 xpassed in 0.12s =========================
EOF
  exit 0
fi
cat <<'EOF'
============================= test session starts ==============================
collected 3 items
tests/test_hdr.py ..F                                                    [100%]
=================================== FAILURES ===================================
_____________________________ test_markdown_banner _____________________________
tests/test_hdr.py:14: in test_markdown_banner
=== expected section ===
E   AssertionError: banner_mismatch_anchor_99
=============================== warnings summary ===============================
tests/test_hdr.py::test_markdown_banner
  /repo/tests/test_hdr.py:9: UserWarning: deprecated flag
-- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html
FAIL Required test coverage of 80.0% not reached. Total coverage: 61.50%
=========================== short test summary info ============================
FAILED tests/test_hdr.py::test_markdown_banner - AssertionError: banner_mismatch_anchor_99
=================== 1 failed, 2 passed in 75.20s (0:01:15) =====================
EOF
exit 1
",
    );

    let r_py_ok = Command::new(ztest_bin())
        .args(["run", "pytest", "--xpass-ok"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_py_ok.status.code(), Some(0));
    let s_py_ok = String::from_utf8_lossy(&r_py_ok.stdout);
    assert!(s_py_ok.starts_with("PASS "), "exit 0 with non-strict XPASS must PASS: {s_py_ok}");

    let r_py_fail = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_py_fail.status.code(), Some(1));
    let s_py_fail = String::from_utf8_lossy(&r_py_fail.stdout);
    assert!(
        s_py_fail.contains("banner_mismatch_anchor_99"),
        "=== inside failure must not truncate traceback: {s_py_fail}"
    );
    assert!(
        s_py_fail.contains("Required test coverage of 80.0% not reached"),
        "coverage failure after -- Docs: must not be swallowed: {s_py_fail}"
    );
    assert!(
        s_py_fail.contains("1 failed, 2 passed"),
        ">60s pytest banner must parse counts: {s_py_fail}"
    );

    // 3. Go `=== NAME`, non-`-v` multi-line testify diff, `WARNING: DATA RACE`, and >1,100 log lines
    write_executable(
        &bin_dir.join("go"),
        "#!/usr/bin/env bash
cat <<'EOF'
=== RUN   TestParent
=== RUN   TestParent/SubPass
--- PASS: TestParent/SubPass (0.00s)
=== NAME  TestParent
    parent_test.go:44: parent_post_subtest_failure_anchor
--- FAIL: TestParent (0.01s)
--- FAIL: TestQuietMultiLine (0.00s)
    quiet_test.go:18:
        Error Trace: quiet_test.go:18
        Error:       Not equal:
                     expected: \"alpha_expected_anchor\"
                     actual  : \"beta_actual_anchor\"
==================
WARNING: DATA RACE
Write at 0x00c000102030 by goroutine 8:
  pkg/cache.Store()
      /repo/cache.go:55 +0x84
==================
EOF
echo '=== RUN   TestChattyFail'
for i in $(seq 1 1200); do
  echo \"    chatty_test.go:10: noise line $i\"
done
echo '    chatty_test.go:99: final_assertion_after_1200_lines'
echo '--- FAIL: TestChattyFail (0.02s)'
echo 'FAIL	example.com/pkg	0.045s'
exit 1
",
    );

    let r_go = Command::new(ztest_bin())
        .args(["run", "go", "test", "./..."])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_go.status.code(), Some(1));
    let s_go = String::from_utf8_lossy(&r_go.stdout);
    assert!(
        s_go.contains("parent_post_subtest_failure_anchor"),
        "=== NAME parent log dropped: {s_go}"
    );
    assert!(
        s_go.contains("alpha_expected_anchor") && s_go.contains("beta_actual_anchor"),
        "non-v multi-line testify diff dropped: {s_go}"
    );
    assert!(s_go.contains("WARNING: DATA RACE"), "Go race report dropped: {s_go}");
    assert!(
        s_go.contains("final_assertion_after_1200_lines"),
        "Go >1024-line tail assertion dropped: {s_go}"
    );
}

#[test]
fn log_path_traversal_piped_stdin_and_single_execution_coalescing() {
    let scratch = TestScratchDir::new("adv-security-sf");
    let cache_dir = scratch.path().join("cache");
    let runs = cache_dir.join("runs");
    fs::create_dir_all(&runs).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&runs, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // 1. Poison `runs/latest` with `../secret` and verify `ztest log latest` rejects it!
    let secret = cache_dir.join("secret.log");
    fs::write(&secret, "TOP_SECRET_DATA\n").unwrap();
    fs::write(runs.join("latest"), "../secret\n").unwrap();

    let bad_latest = Command::new(ztest_bin())
        .args(["log", "latest"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_ne!(bad_latest.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&bad_latest.stdout).contains("TOP_SECRET_DATA"));

    let bad_explicit = Command::new(ztest_bin())
        .args(["log", "../secret"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(bad_explicit.status.code(), Some(2));

    // 2. Piped stdin (`ztest run <tool>` reading stdin) must inherit stdin and NOT coalesce!
    let bin_dir = scratch.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_executable(
        &bin_dir.join("stdin_echo_fail"),
        "#!/usr/bin/env bash
PAYLOAD=\"$(cat)\"
echo \"STDIN_PAYLOAD=$PAYLOAD\"
exit 1
",
    );
    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

    for payload in ["first_secret_input", "second_distinct_input"] {
        let mut child = Command::new(ztest_bin())
            .args(["run", "stdin_echo_fail"])
            .env("PATH", &path_env)
            .env("ZTEST_CACHE_DIR", &cache_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(txt.contains(payload), "piped stdin payload was lost or coalesced: {txt}");
    }

    // 3. 16-agent cold singleflight storm runs the underlying test suite ONCE (`count == 1`)!
    let repo = scratch.path().join("repo");
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("pyproject.toml"), "[project]\nname = \"sf\"\n").unwrap();
    fs::write(repo.join("tests/test_one.py"), "def test_one(): assert True\n").unwrap();

    let counter_file = scratch.path().join("cold_count.txt");
    write_executable(
        &bin_dir.join("pytest"),
        &format!(
            "#!/usr/bin/env bash
echo x >> '{}'
sleep 0.18
echo '=== test session starts ==='
echo 'tests/test_one.py . [100%]'
echo '=== 1 passed in 0.18s ==='
",
            counter_file.display()
        ),
    );

    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::new();
    for _ in 0..16 {
        let bar = Arc::clone(&barrier);
        let r = repo.clone();
        let c = cache_dir.clone();
        let p = path_env.clone();
        handles.push(thread::spawn(move || {
            bar.wait();
            let out = Command::new(ztest_bin())
                .arg("pytest")
                .current_dir(&r)
                .env("PATH", &p)
                .env("ZTEST_CACHE_DIR", &c)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(0));
            assert!(String::from_utf8_lossy(&out.stdout).contains("PASS"));
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let execs = fs::read_to_string(&counter_file).unwrap_or_default().lines().count();
    assert_eq!(
        execs, 1,
        "16 simultaneous cold agents should execute runner exactly 1 time, got {execs}"
    );
}

#[test]
fn round2_cr_escapes_overlong_lines_pytester_and_relative_imports() {
    let scratch = TestScratchDir::new("adv-round2");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

    // 1. CR + `tput sgr0` (`\x1b(B\x1b[m`) + OSC8 + >256KiB un-rewound line + distinct generic warnings
    let overlong =
        format!("HEAD_ANCHOR_R2_{}_TAIL_ANCHOR_R2\r\x1b(B\x1b[m\n", "x".repeat(300 * 1024));
    let stream_file = scratch.path().join("r2_stream.bin");
    let mut payload = Vec::new();
    payload.extend_from_slice(b"error: tput_sgr0_preserved\r\x1b(B\x1b[m\n");
    payload.extend_from_slice(b"error: osc8_close_preserved\r\x1b]8;;\x07\n");
    payload.extend_from_slice(b"a.py:3: DeprecationWarning: shared_msg\n");
    payload.extend_from_slice(b"b.py:9: DeprecationWarning: shared_msg\n");
    payload.extend_from_slice(overlong.as_bytes());
    fs::write(&stream_file, &payload).unwrap();

    write_executable(
        &bin_dir.join("r2_generic_fail"),
        &format!("#!/usr/bin/env bash\ncat '{}'\nexit 1\n", stream_file.display()),
    );

    let r_gen = Command::new(ztest_bin())
        .args(["run", "r2_generic_fail"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_gen.status.code(), Some(1));
    let s_gen = String::from_utf8_lossy(&r_gen.stdout);
    assert!(s_gen.contains("tput_sgr0_preserved"), "CR + ESC(B wiped line: {s_gen}");
    assert!(s_gen.contains("osc8_close_preserved"), "CR + OSC8 wiped line: {s_gen}");
    assert!(
        s_gen.contains("a.py:3: DeprecationWarning")
            && s_gen.contains("b.py:9: DeprecationWarning"),
        "distinct generic warning locations dropped: {s_gen}"
    );
    assert!(
        s_gen.contains("HEAD_ANCHOR_R2_") && s_gen.contains("_TAIL_ANCHOR_R2"),
        ">256KiB line lost head or tail: {s_gen}"
    );

    // 2. Nested FAILING `pytester` banners inside `--- Captured stdout call ---` must not end outer FAILURES!
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash
cat <<'EOF'
============================= test session starts ==============================
collected 2 items
tests/test_plugin.py FF                                                  [100%]
=================================== FAILURES ===================================
_______________________________ test_first_inner _______________________________
tests/test_plugin.py:12: in test_first_inner
E   AssertionError: outer_first_failure_anchor
----------------------------- Captured stdout call -----------------------------
============================= test session starts ==============================
=================================== FAILURES ===================================
______________________________ test_nested_boom ________________________________
E   AssertionError: inner_pytester_boom
=========================== short test summary info ============================
FAILED test_nested.py::test_nested_boom - AssertionError
========================= 1 failed in 0.01s ====================================
______________________________ test_second_outer _______________________________
tests/test_plugin.py:44: in test_second_outer
E   AssertionError: outer_second_failure_anchor_after_pytester
=========================== short test summary info ============================
FAILED tests/test_plugin.py::test_first_inner - AssertionError
FAILED tests/test_plugin.py::test_second_outer - AssertionError
========================= 2 failed in 0.09s ====================================
EOF
exit 1
",
    );

    let r_pyt = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_pyt = String::from_utf8_lossy(&r_pyt.stdout);
    assert!(
        s_pyt.contains("outer_first_failure_anchor")
            && s_pyt.contains("outer_second_failure_anchor_after_pytester"),
        "nested pytester banners truncated outer FAILURES: {s_pyt}"
    );

    // 3. `from . import helper`, multi-line `from pkg import (\n sub,\n)`, and transitive `conftest.py` helper!
    let py_repo = scratch.path().join("py_repo");
    fs::create_dir_all(py_repo.join("pkg")).unwrap();
    fs::create_dir_all(py_repo.join("tests/api")).unwrap();
    fs::write(py_repo.join("pyproject.toml"), "[project]\nname = \"r2\"\n").unwrap();
    fs::write(py_repo.join("pkg/__init__.py"), "").unwrap();
    fs::write(py_repo.join("pkg/leaf.py"), "X = 1\n").unwrap();
    fs::write(py_repo.join("pkg/mid.py"), "from . import ( leaf )\n").unwrap();
    fs::write(py_repo.join("tests/conftest_helper.py"), "from pkg import(\n    mid,\n)\n").unwrap();
    fs::write(py_repo.join("tests/api/conftest.py"), "from tests import conftest_helper\n")
        .unwrap();
    fs::write(py_repo.join("tests/api/test_routes.py"), "def test_r(): assert True\n").unwrap();

    Command::new("git").args(["init", "-q"]).current_dir(&py_repo).status().unwrap();
    Command::new("git")
        .args(["config", "user.email", "t@example.com"])
        .current_dir(&py_repo)
        .status()
        .unwrap();
    Command::new("git").args(["config", "user.name", "T"]).current_dir(&py_repo).status().unwrap();
    Command::new("git").args(["add", "."]).current_dir(&py_repo).status().unwrap();
    Command::new("git").args(["commit", "-qm", "init"]).current_dir(&py_repo).status().unwrap();

    // Edit `pkg/leaf.py`: flows `pkg/leaf.py` -> `from . import leaf` (`pkg/mid.py`) ->
    // multi-line `from pkg import (\n mid,\n)` (`tests/conftest_helper.py`) ->
    // `tests/api/conftest.py` -> `tests/api/test_routes.py`!
    fs::write(py_repo.join("pkg/leaf.py"), "X = 2\n").unwrap();

    let args_log = scratch.path().join("pytest_args.txt");
    write_executable(
        &bin_dir.join("pytest"),
        &format!(
            "#!/usr/bin/env bash\necho \"$@\" > '{}'\necho '=== 1 passed in 0.01s ==='\n",
            args_log.display()
        ),
    );

    let r_quick = Command::new(ztest_bin())
        .arg("quick")
        .current_dir(&py_repo)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(r_quick.status.code(), Some(0));
    let recorded = fs::read_to_string(&args_log).unwrap_or_default();
    assert!(
        recorded.contains("tests/api/test_routes.py"),
        "expected relative + multiline + transitive conftest chain to select test_routes.py, got '{recorded}'"
    );
}

#[test]
fn telemetry_round10_go_klog_rustc_frames_ruff_pytest_setup_and_singleflight() {
    let scratch = TestScratchDir::new("zt_round10_telemetry");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    let path_env = common::prepend_path(&bin_dir);

    // 1. Non-`-v` Go test with Kubernetes `klog` (`I1231`/`E1231`) chatter before AND after `--- FAIL:`!
    // Must fold passing `klog` lines, keep `--- FAIL:` + indented test details, and pass `ztest --verify`!
    write_executable(
        &bin_dir.join("go"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
go: downloading sigs.k8s.io/cloud-provider-azure v1.30.0
I1231 03:14:20.111111 3889890 controllerserver.go:101] passing_before_info_noise
E1231 03:14:21.222222 3889890 controllerserver.go:349] failed to get source volume, error: error parsing volume id
--- FAIL: TestNodeStageVolume (0.04s)
    controllerserver_test.go:2038: expected nil error, got rpc error: code = Internal
    controllerserver_test.go:2039: stage volume failed
I1231 03:14:22.333333 3889890 nodeserver.go:88] trailing_passing_test_info_spam
E1231 03:14:23.921917 3889890 controllerserver.go:349] trailing_passing_test_error_spam, error: error parsing id
FAIL
EOF
printf 'FAIL\tsigs.k8s.io/blob-csi-driver/pkg/blob\t0.412s\n'
exit 1
"#,
    );

    let go_r = Command::new(ztest_bin())
        .args(["run", "go", "test", "./pkg/blob"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(go_r.status.code(), Some(1));
    let go_s = String::from_utf8_lossy(&go_r.stdout);
    assert!(go_s.contains("--- FAIL: TestNodeStageVolume"), "{go_s}");
    assert!(go_s.contains("controllerserver_test.go:2038:"), "{go_s}");
    assert!(!go_s.contains("go: downloading "), "module download leaked: {go_s}");
    assert!(!go_s.contains("passing_before_info_noise"), "pre-fail klog leaked: {go_s}");
    assert!(!go_s.contains("trailing_passing_test_info_spam"), "post-fail klog leaked: {go_s}");
    assert!(!go_s.contains("trailing_passing_test_error_spam"), "post-fail klog leaked: {go_s}");

    // Uncontested run must create ZERO `.want` files in `v1/singleflight`!
    let sf_dir = cache_dir.join("v1/singleflight");
    if sf_dir.exists() {
        let want_count = fs::read_dir(&sf_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".want"))
            .count();
        assert_eq!(want_count, 0, "uncontested run must not create .want files");
    }

    // 2. Verbose `go test -v` omits duplicate `=== RUN` right above `--- FAIL:` and folds `klog.Info` floods
    // while keeping `E`/`W` `klog` lines and `.go:` assertions!
    write_executable(
        &bin_dir.join("go"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
=== RUN   TestDriverMount
I1231 03:14:01.000001 111 driver.go:80] info_one_kept
I1231 03:14:01.000002 111 driver.go:81] info_two_folded
I1231 03:14:01.000003 111 driver.go:82] info_three_folded
I1231 03:14:01.000004 111 driver.go:83] info_four_folded
E1231 03:14:01.000005 111 driver.go:90] klog_err_inside_failing_test_kept
    driver_test.go:55: mount failed: permission denied
--- FAIL: TestDriverMount (0.01s)
FAIL
EOF
printf 'FAIL\tsigs.k8s.io/blob-csi-driver/pkg/blob\t0.020s\n'
exit 1
"#,
    );
    let gov_r = Command::new(ztest_bin())
        .args(["run", "go", "test", "-v", "./pkg/blob"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let gov_s = String::from_utf8_lossy(&gov_r.stdout);
    assert!(!gov_s.contains("=== RUN   TestDriverMount"), "redundant === RUN leaked: {gov_s}");
    assert!(gov_s.contains("--- FAIL: TestDriverMount"), "{gov_s}");
    assert!(gov_s.contains("info_one_kept"), "{gov_s}");
    assert!(!gov_s.contains("info_four_folded"), "excess klog.Info not folded: {gov_s}");
    assert!(gov_s.contains("klog_err_inside_failing_test_kept"), "{gov_s}");
    assert!(gov_s.contains("driver_test.go:55: mount failed"), "{gov_s}");

    // 3. Rust compiler error gutter & nextest `json-render-diagnostics` wrapper folding!
    write_executable(
        &bin_dir.join("cargo"),
        r#"#!/usr/bin/env bash
cat <<'EOF' >&2
   Compiling demo v0.1.0 (/repo)
error[E0308]: mismatched types
  --> src/lib.rs:42:20
   |
42 |     let ok: bool = Some(1);
   |             ----   ^^^^^^^ expected `bool`, found `Option<{integer}>`
   |
help: use `Option::is_some` to test if the `Option` has a value
   |
42 |     let ok: bool = Some(1).is_some();
   |                           ++++++++++

For more information about this error, try `rustc --explain E0308`.
error: could not compile `demo` (lib test) due to 1 previous error
error: command `/usr/bin/cargo test --no-run --message-format=json-render-diagnostics` exited with code 101
EOF
exit 101
"#,
    );
    let rs_r = Command::new(ztest_bin())
        .args(["run", "cargo", "nextest", "run"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rs_s = String::from_utf8_lossy(&rs_r.stdout);
    assert!(rs_s.contains("error[E0308]: mismatched types"), "{rs_s}");
    assert!(rs_s.contains("--> src/lib.rs:42:20"), "{rs_s}");
    assert!(rs_s.contains("expected `bool`, found `Option<{integer}>`"), "{rs_s}");
    assert!(rs_s.contains("Some(1).is_some()"), "{rs_s}");
    assert!(!rs_s.contains("++++++++++"), "suggestion plus-row not folded: {rs_s}");
    assert!(!rs_s.contains("rustc --explain"), "explain footer not folded: {rs_s}");
    assert!(!rs_s.contains("json-render-diagnostics"), "nextest wrapper error not folded: {rs_s}");

    // 4. Ruff multiline `| _____^` span connectors + `unsafe fix` footer + compact `PASS ruff` (`<= 19 B`)!
    write_executable(
        &bin_dir.join("ruff"),
        r#"#!/usr/bin/env bash
if [ "$2" = "clean.py" ]; then
  echo 'All checks passed!'
  exit 0
fi
cat <<'EOF'
F841 Local variable `x` is assigned to but never used
  --> pkg/a.py:10:5
   |
10 |       x = (
   |  _____^
11 | |         1 + 2
12 | |     )
   | |_____^
   |
help: Remove assignment to unused variable `x`
Found 1 error.
No fixes available (1 hidden fix can be enabled with the `--unsafe-fixes` option).
1 unsafe fix available with `--fix --unsafe-fixes`.
EOF
exit 1
"#,
    );
    let rf_clean = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "clean.py"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(rf_clean.status.code(), Some(0));
    assert!(
        rf_clean.stdout.len() <= 19,
        "clean ruff summary should not expand past `All checks passed!\\n` (19B), got {}B: {:?}",
        rf_clean.stdout.len(),
        String::from_utf8_lossy(&rf_clean.stdout)
    );

    let rf_fail = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "pkg/a.py"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rf_s = String::from_utf8_lossy(&rf_fail.stdout);
    assert!(rf_s.contains("F841 Local variable `x`"), "{rf_s}");
    assert!(rf_s.contains("--> pkg/a.py:10:5"), "{rf_s}");
    assert!(!rf_s.contains("_____^"), "multiline connector not folded: {rf_s}");
    assert!(!rf_s.contains("1 unsafe fix available"), "unsafe fix footer not folded: {rf_s}");

    // 5. Pytest long function-body setup folding (`>= 7` lines above `>   assert ...`) + `--verify --all`!
    write_executable(
        &bin_dir.join("pytest"),
        r#"#!/usr/bin/env bash
if [ "$1" = "-q" ]; then
  echo '.                                                                        [100%]'
  exit 0
fi
cat <<'EOF'
============================= test session starts ==============================
collected 1 item
tests/test_big.py F                                                      [100%]
=================================== FAILURES ===================================
______________________________ test_long_setup _________________________________

    def test_long_setup():
        s1 = 1
        s2 = 2
        s3 = 3
        s4 = 4
        s5 = 5
        s6 = 6
        s7 = 7
        s8 = 8
        near_1 = 9
        near_2 = 10
        near_3 = s1 + near_2
>       assert near_3 == 999
E       assert 11 == 999

tests/test_big.py:16: AssertionError
=========================== short test summary info ============================
FAILED tests/test_big.py::test_long_setup - assert 11 == 999
============================== 1 failed in 0.02s ===============================
EOF
exit 1
"#,
    );
    let py_fail = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let py_s = String::from_utf8_lossy(&py_fail.stdout);
    assert!(py_s.contains("def test_long_setup():"), "{py_s}");
    assert!(py_s.contains("setup lines folded]"), "expected setup lines folded: {py_s}");
    assert!(!py_s.contains("s4 = 4"), "middle setup line should be folded: {py_s}");
    assert!(py_s.contains("near_3 = s1 + near_2"), "{py_s}");
    assert!(py_s.contains(">       assert near_3 == 999"), "{py_s}");
    assert!(py_s.contains("E       assert 11 == 999"), "{py_s}");

    let py_q = Command::new(ztest_bin())
        .args(["run", "pytest", "-q"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(py_q.status.code(), Some(0));

    // Verify ALL logs captured in this test (`go`, `go -v`, `cargo nextest`, `ruff`, `pytest`, `pytest -q`)!
    let ver = Command::new(ztest_bin())
        .args(["--verify", "--all"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        ver.status.success(),
        "ztest --verify --all failed: {}",
        String::from_utf8_lossy(&ver.stderr)
    );

    // 6. Round 11: `go.mod` manifest project name attribution (`repo/` scratch folder) AND
    // `ztest failed go test ./pkg/blob` preserves explicit `./pkg/blob` without appending `./...`!
    let go_scratch_repo = scratch.path().join("repo");
    fs::create_dir_all(go_scratch_repo.join("pkg/blob")).unwrap();
    fs::write(go_scratch_repo.join("go.mod"), "module sigs.k8s.io/blob-csi-driver/v2\n\ngo 1.22\n")
        .unwrap();
    let go_argv_log = scratch.path().join("go_argv.txt");
    write_executable(
        &bin_dir.join("go"),
        &format!(
            r#"#!/usr/bin/env bash
printf '%s\n' "$*" > '{}'
if echo "$*" | grep -q -- '-run'; then
  echo '=== RUN   TestScopedOnly'
  echo '--- PASS: TestScopedOnly (0.00s)'
  echo 'PASS'
  printf 'ok  \tsigs.k8s.io/blob-csi-driver/v2/pkg/blob\t0.001s\n'
  exit 0
fi
echo '--- FAIL: TestScopedOnly (0.01s)'
echo '    scoped_test.go:9: boom'
echo 'FAIL'
printf 'FAIL\tsigs.k8s.io/blob-csi-driver/v2/pkg/blob\t0.010s\n'
exit 1
"#,
            go_argv_log.display()
        ),
    );
    let _ = Command::new(ztest_bin())
        .args(["--stats", "--enable"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let _ = Command::new(ztest_bin())
        .args(["run", "go", "test", "./pkg/blob"])
        .current_dir(&go_scratch_repo)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let gf = Command::new(ztest_bin())
        .args(["failed", "go", "test", "./pkg/blob"])
        .current_dir(&go_scratch_repo)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(gf.status.code(), Some(0));
    let recorded_go_argv = fs::read_to_string(&go_argv_log).unwrap_or_default();
    assert!(
        recorded_go_argv.contains("./pkg/blob") && !recorded_go_argv.contains("./..."),
        "explicit `ztest failed go test ./pkg/blob` must not widen to `./...`, got: {recorded_go_argv}"
    );
    let stats_out = Command::new(ztest_bin())
        .arg("--stats")
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let stats_s = String::from_utf8_lossy(&stats_out.stdout);
    assert!(
        stats_s.contains("blob-csi-driver"),
        "expected go.mod module name `blob-csi-driver` in --stats, got:\n{stats_s}"
    );

    // 7. Round 12: `uv --directory packages/sub run pytest` from repo root must NOT wipe out
    // recorded `.ztfail` failures from other packages in the monorepo!
    let mono = scratch.path().join("uv_mono");
    fs::create_dir_all(mono.join("packages/sub")).unwrap();
    fs::create_dir_all(mono.join("tests")).unwrap();
    fs::write(mono.join("pyproject.toml"), "[project]\nname = \"uvmono\"\n").unwrap();
    fs::write(mono.join("tests/test_root.py"), "def test_r(): assert False\n").unwrap();
    Command::new("git").args(["init", "-q"]).current_dir(&mono).status().unwrap();
    write_executable(
        &bin_dir.join("uv"),
        r#"#!/usr/bin/env bash
if echo "$*" | grep -q -- '--directory'; then
  echo '=== test session starts ==='
  echo '=== 1 passed in 0.01s ==='
  exit 0
fi
echo '=== test session starts ==='
echo '=== short test summary info ==='
echo 'FAILED tests/test_root.py::test_r - AssertionError'
echo '=== 1 failed in 0.01s ==='
exit 1
"#,
    );
    let _ = Command::new(ztest_bin())
        .args(["run", "uv", "run", "pytest", "tests/test_root.py"])
        .current_dir(&mono)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    // Passing `--directory packages/sub` run from repo root must NOT wipe `tests/test_root.py::test_r`!
    let sub_ok = Command::new(ztest_bin())
        .args([
            "run",
            "uv",
            "--cache-dir",
            "/var/empty",
            "--directory",
            "packages/sub",
            "run",
            "pytest",
        ])
        .current_dir(&mono)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(sub_ok.status.code(), Some(0));
    let zf_after = Command::new(ztest_bin())
        .args(["failed", "uv", "run", "pytest"])
        .current_dir(&mono)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(
        zf_after.status.code(),
        Some(1),
        "`uv --directory sub run pytest` must not clear root `.ztfail` target"
    );
}
