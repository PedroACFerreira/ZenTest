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

#[test]
fn round15_16_fleet_telemetry_distill_monorepo_check_nextest_spaces_and_gc() {
    let scratch = TestScratchDir::new("r15-16-telemetry");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    let sys_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{sys_path}", bin_dir.display());

    // 1. Ruff `[*] ` redundant `help: Remove ...` folding vs informative `help:` preservation
    write_executable(
        &bin_dir.join("ruff"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
F401 [*] `scrapers.doc_sources.v2_portals.digitalnz_v2_r5_meta.norm_token` imported but unused
  --> src/a.py:12:40
   |
12 | from scrapers.doc_sources.v2_portals.digitalnz_v2_r5_meta import norm_token
   |                                                                  ^^^^^^^^^^
   |
help: Remove unused import: `scrapers.doc_sources.v2_portals.digitalnz_v2_r5_meta.norm_token`

UP035 [*] `typing.List` is deprecated, use `list` instead
  --> src/a.py:13:1
   |
13 | from typing import List
   | ^^^^^^^^^^^^^^^^^^^^^^^
   |
help: Import from `collections.abc` instead

Found 2 errors.
[*] 2 fixable with the `--fix` option.
EOF
exit 1
"#,
    );
    let ruff_out = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "src/a.py"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rs = String::from_utf8_lossy(&ruff_out.stdout);
    assert!(
        rs.contains("F401 [*] `scrapers.doc_sources.v2_portals.digitalnz_v2_r5_meta.norm_token`")
            && !rs.contains("help: Remove unused import:")
            && rs.contains("help: Import from `collections.abc` instead"),
        "expected redundant Remove help folded and informative help preserved, got:\n{rs}"
    );

    // 2. `uvx ruff check` distills via PythonCheck, while `uvx unknown-cli` passes through byte-for-byte
    write_executable(
        &bin_dir.join("uvx"),
        r#"#!/usr/bin/env bash
if [[ "$1" == "ruff" ]]; then
  echo "All checks passed!"
  exit 0
fi
printf 'RAW_UVX_TOOL:%s\n' "$*"
"#,
    );
    let uvx_ruff = Command::new(ztest_bin())
        .args(["run", "uvx", "ruff", "check", "."])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&uvx_ruff.stdout).starts_with("PASS "));
    let wrapper_dir = scratch.path().join("wrappers");
    let wrap_install = Command::new(ztest_bin())
        .args(["install-wrappers", "--dir"])
        .arg(&wrapper_dir)
        .arg("--tools")
        .arg("uvx,pytest-3.13")
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(wrap_install.status.success());
    assert!(
        wrapper_dir.join("pytest-3.13").exists()
            && !wrapper_dir.join("pytest-3.ztest-stage").exists(),
        "dotted wrapper name `pytest-3.13` must preserve full filename without clobbering extension"
    );
    let wrap_path = format!("{}:{path_env}", wrapper_dir.display());
    let uvx_other = Command::new(wrapper_dir.join("uvx"))
        .args(["cowsay", "hi"])
        .env("PATH", &wrap_path)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&uvx_other.stdout), "RAW_UVX_TOOL:cowsay hi\n");

    // 3. Pytest >9 identical root-cause cascade collapse, `_ _ _ _` folding, multi-line `def` sig,
    // `importlib` collection frame folding, and sub-expr vs full-stmt PEP-657 caret handling
    write_executable(
        &bin_dir.join("pytest"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
=== test session starts ===
collected 15 items
=== ERRORS ===
____________ ERROR collecting tests/test_bad_import.py _____________
ImportError while importing test module '/repo/tests/test_bad_import.py'.
Hint: make sure your test modules/packages have valid Python names.
Traceback:
/usr/lib64/python3.14/importlib/__init__.py:88: in import_module
    return _bootstrap._gcd_import(name[level:], package, level)
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
tests/test_bad_import.py:4: in <module>
    from missing_pkg import thing  # noqa: F401
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
E   ModuleNotFoundError: No module named 'missing_pkg'
=== FAILURES ===
________________________ test_multiline_sig ________________________

    def test_multiline_sig(
        fixture_alpha: int,
        fixture_beta: str,
    ) -> None:
        a = 1
        b = 2
        c = 3
        d = 4
        e = 5
        f = 6
        g = 7
>       assert (a + b) == (f + g)
E       assert 3 == 13
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _
helper.py:9: in check_sub
    return left.val + right.val
                      ^^^^^^^^^
E   AttributeError: 'NoneType' object has no attribute 'val'
EOF
for i in $(seq 1 14); do
cat <<EOF
________________________ test_dup_${i} ________________________

    def test_dup_${i}():
        x = 1
        y = 2
        z = 3
>       assert shared_helper() == 42
E       AssertionError: shared root cause boom

tests/test_dup.py:50: AssertionError
EOF
done
cat <<'EOF'
=== short test summary info ===
ERROR tests/test_bad_import.py
FAILED tests/test_sig.py::test_multiline_sig - AttributeError
EOF
for i in $(seq 1 14); do
  echo "FAILED tests/test_dup.py::test_dup_${i} - AssertionError"
done
echo "!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!"
echo "=== 15 failed, 1 error in 0.12s ==="
exit 1
"#,
    );
    let py_out = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let ps = String::from_utf8_lossy(&py_out.stdout);
    assert!(
        ps.contains("fixture_beta: str,")
            && ps.contains(") -> None:")
            && ps.contains("setup lines folded]")
            && !ps.contains("_ _ _ _ _ _ _ _ _ _")
            && !ps.contains("importlib/__init__.py:88: in import_module")
            && !ps.contains("Hint: make sure your test modules/packages")
            && !ps.contains("    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n")
            && ps.contains("                      ^^^^^^^^^")
            && ps.contains("[+4 more tests failed with same root cause as test_dup_1 -> tests/test_dup.py:50: AssertionError]")
            && ps.contains("FAILED tests/test_dup.py::test_dup_14"),
        "unexpected pytest Round 15/16 distillation:\n{ps}"
    );

    // 4. `cargo nextest` `stdout ───` outer libtest envelope strip + space-containing test names in `.ztfail`
    // + `rustc` per-file `ImportHelp` and global `DefinedHereNote` deduplication
    let mono_rs = scratch.path().join("mono_rs");
    fs::create_dir_all(mono_rs.join("core/src")).unwrap();
    fs::write(
        mono_rs.join("core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(mono_rs.join("core/src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    Command::new("git").args(["init", "-q"]).current_dir(&mono_rs).status().unwrap();
    Command::new("git")
        .args(["config", "user.email", "t@example.com"])
        .current_dir(&mono_rs)
        .status()
        .unwrap();
    Command::new("git").args(["config", "user.name", "T"]).current_dir(&mono_rs).status().unwrap();
    Command::new("git").args(["add", "."]).current_dir(&mono_rs).status().unwrap();
    Command::new("git")
        .args(["commit", "-qm", "init nested rust monorepo"])
        .current_dir(&mono_rs)
        .status()
        .unwrap();

    let cargo_log = scratch.path().join("cargo_argv.log");
    write_executable(
        &bin_dir.join("cargo"),
        &format!(
            r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> '{}'
if [[ "$1" == "clippy" ]]; then
  echo "    Checking core v0.1.0"
  echo "    Finished \`dev\` profile [unoptimized + debuginfo] target(s) in 0.01s"
  exit 0
fi
if [[ "$1" == "check" ]]; then
  cat <<'EOF'
error[E0433]: cannot find type `Command` in this scope
  --> tests/a.rs:10:13
   |
10 |     let _ = Command::new("ls");
   |             ^^^^^^^ use of undeclared type `Command`
   |
help: consider importing this struct
   |
 1 + use std::process::Command;
   |

error[E0433]: cannot find type `Command` in this scope
  --> tests/a.rs:20:13
   |
20 |     let _ = Command::new("pwd");
   |             ^^^^^^^ use of undeclared type `Command`
   |
help: consider importing this struct
   |
 1 + use std::process::Command;
   |

error[E0433]: cannot find type `Command` in this scope
  --> tests/b.rs:5:13
   |
 5 |     let _ = Command::new("id");
   |             ^^^^^^^ use of undeclared type `Command`
   |
help: consider importing this struct
   |
 1 + use std::process::Command;
   |

error[E0308]: mismatched types
  --> tests/a.rs:30:12
   |
30 |     helper(None);
   |     ------ ^^^^ expected `bool`, found `Option<_>`
note: function defined here
  --> src/lib.rs:48:8
   |
48 | pub fn helper(flag: bool) {{}}
   |        ^^^^^^

error[E0308]: mismatched types
  --> tests/b.rs:31:12
   |
31 |     helper(None);
   |     ------ ^^^^ expected `bool`, found `Option<_>`
note: function defined here
  --> src/lib.rs:48:8
   |
48 | pub fn helper(flag: bool) {{}}
   |        ^^^^^^

For more information about an error, try `rustc --explain E0308`.
error: could not compile `core` due to 5 previous errors
EOF
  exit 101
fi
if [[ "$1" == "nextest" ]]; then
  if echo "$*" | grep -q -- "queries/join.slt :: inner join"; then
    echo "     Summary [   0.004s] 1 test run: 1 passed, 0 skipped"
    exit 0
  fi
  cat <<'EOF'
        FAIL [   0.012s] ( 1/2) core::slt queries/join.slt :: inner join
  stdout ───

    running 1 test
    user diagnostic line: row mismatch on key=7
    test queries/join.slt :: inner join ... FAILED

    failures:

    failures:
        queries/join.slt :: inner join

    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

  stderr ───
    thread 'main' panicked at tests/slt.rs:14:5:
    slt failed
     Summary [   0.012s] 1/2 tests run: 0 passed, 1 failed, 0 skipped
EOF
  exit 100
fi
exit 0
"#,
            cargo_log.display()
        ),
    );
    write_executable(&bin_dir.join("cargo-nextest"), "#!/usr/bin/env bash\nexit 0\n");

    // 4a. `rustc` sub-block dedup: `1 + use std::process::Command;` emitted TWICE (once for `tests/a.rs`,
    // once for `tests/b.rs`, NOT 3 times!), and `src/lib.rs:48:8` emitted ONCE across the whole run!
    let rc_out = Command::new(ztest_bin())
        .args(["run", "cargo", "check"])
        .current_dir(&mono_rs)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rcs = String::from_utf8_lossy(&rc_out.stdout);
    assert_eq!(
        rcs.matches("use std::process::Command;").count(),
        2,
        "expected per-file ImportHelp emitted once for tests/a.rs and once for tests/b.rs:\n{rcs}"
    );
    assert_eq!(
        rcs.matches("--> src/lib.rs:48:8").count(),
        1,
        "expected DefinedHereNote `--> src/lib.rs:48:8` emitted once across run:\n{rcs}"
    );
    assert!(!rcs.contains("For more information about an error"));

    // 4b. `cargo nextest` space-containing custom-harness test name + `stdout ───` wrapper strip
    let nx_fail = Command::new(ztest_bin())
        .args(["test"])
        .current_dir(&mono_rs)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let nxs = String::from_utf8_lossy(&nx_fail.stdout);
    assert!(
        nxs.contains("user diagnostic line: row mismatch on key=7")
            && !nxs.contains("running 1 test")
            && !nxs.contains("test result: FAILED. 0 passed; 1 failed"),
        "expected outer libtest envelope stripped around user stdout:\n{nxs}"
    );
    let nx_rerun = Command::new(ztest_bin())
        .args(["failed"])
        .current_dir(&mono_rs)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(
        nx_rerun.status.code(),
        Some(0),
        "`ztest failed` must pass full space-containing nextest target `queries/join.slt :: inner join`, stdout:\n{}",
        String::from_utf8_lossy(&nx_rerun.stdout)
    );

    // 4c. `ztest check` discovers nested `core/Cargo.toml` in monorepo with no root `Cargo.toml`
    let chk1 = Command::new(ztest_bin())
        .args(["check"])
        .current_dir(&mono_rs)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert_eq!(chk1.status.code(), Some(0));
    let logged_cargo = fs::read_to_string(&cargo_log).unwrap_or_default();
    assert!(
        logged_cargo.contains("clippy --manifest-path") && logged_cargo.contains("core/Cargo.toml"),
        "expected `ztest check` to run clippy on nested `core/Cargo.toml`, got:\n{logged_cargo}"
    );

    // 4d. `ztest quick` narrows `--test alpha` inside nested `core/tests/` when only `core/tests/alpha.rs` changes
    fs::create_dir_all(mono_rs.join("core/tests")).unwrap();
    fs::write(mono_rs.join("core/tests/alpha.rs"), "#[test] fn a() {}\n").unwrap();
    fs::write(mono_rs.join("core/tests/beta.rs"), "#[test] fn b() {}\n").unwrap();
    Command::new("git").args(["add", "."]).current_dir(&mono_rs).status().unwrap();
    Command::new("git")
        .args(["commit", "-qm", "add nested integration tests"])
        .current_dir(&mono_rs)
        .status()
        .unwrap();
    fs::write(mono_rs.join("core/tests/alpha.rs"), "#[test] fn a() { assert_eq!(1, 1); }\n")
        .unwrap();
    let _ = fs::write(&cargo_log, "");
    let _ = Command::new(ztest_bin())
        .args(["quick"])
        .current_dir(&mono_rs)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let quick_logged = fs::read_to_string(&cargo_log).unwrap_or_default();
    assert!(
        quick_logged.contains("--test alpha") && !quick_logged.contains("--test beta"),
        "expected `ztest quick` on nested monorepo to narrow to `--test alpha`, got:\n{quick_logged}"
    );

    // 5. Go `stretchr/testify` redundant `Test:` + empty `<base>.go:<line>:` stub + `[build failed]` folding
    write_executable(
        &bin_dir.join("go"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
# example.com/pkg/broken
pkg/broken/bad.go:9:2: undefined: missingSym
FAIL	example.com/pkg/broken [build failed]
=== RUN   TestSuiteWidget
--- FAIL: TestSuiteWidget (0.01s)
    widget_test.go:44: 
        	Error Trace:	/work/pkg/ok/widget_test.go:44
        	Error:      	Not equal: 1 != 2
        	Test:       	TestSuiteWidget
FAIL
FAIL	example.com/pkg/ok	0.012s
EOF
exit 1
"#,
    );
    let go_out = Command::new(ztest_bin())
        .args(["run", "go", "test", "./..."])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let gs = String::from_utf8_lossy(&go_out.stdout);
    assert!(
        gs.contains("pkg/broken/bad.go:9:2: undefined: missingSym")
            && !gs.contains("[build failed]")
            && gs.contains("Error Trace:\t/work/pkg/ok/widget_test.go:44")
            && !gs.contains("widget_test.go:44: \n")
            && !gs.contains("Test:       \tTestSuiteWidget"),
        "unexpected Go testify/[build failed] distillation:\n{gs}"
    );

    // 6. `oxlint` per-site `help:` warning dedup + short-failure trailer omission
    write_executable(
        &bin_dir.join("oxlint"),
        r#"#!/usr/bin/env bash
if [[ "$1" == "--fail-short" ]]; then
  echo "src/x.ts:3:5: error eslint(no-debugger): `debugger` statement is not allowed"
  echo "Found 0 warnings and 1 error."
  exit 1
fi
echo "src/a.ts:10:5: warning unicorn(prefer-set-has): `ALLOWED_A` should be a `Set` help: Replace `ALLOWED_A.includes(x)` with `ALLOWED_A.has(x)`"
echo "src/b.ts:22:9: warning unicorn(prefer-set-has): `ALLOWED_A` should be a `Set` help: Replace `ALLOWED_A.includes(y)` with `ALLOWED_A.has(y)`"
echo "Found 2 warnings and 0 errors."
exit 0
"#,
    );
    let ox_pass = Command::new(ztest_bin())
        .args(["run", "oxlint"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let oxs = String::from_utf8_lossy(&ox_pass.stdout);
    assert!(
        oxs.contains("[x2] warning unicorn(prefer-set-has):") && !oxs.contains("help: Replace"),
        "expected per-site `help:` stripped so repeated rule collapses into [x2], got:\n{oxs}"
    );
    let ox_short_fail = Command::new(ztest_bin())
        .args(["run", "oxlint", "--fail-short"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let oxfs = String::from_utf8_lossy(&ox_short_fail.stdout);
    assert!(
        !oxfs.contains("[ztest:"),
        "1-error failure with <=2 folded lines must omit 50B `[ztest: ...]` trailer:\n{oxfs}"
    );

    // 7. `ztest --cache --gc` sweeps legacy `FORMAT_VERSION = 2` / corrupt `.ztfail` blobs immediately
    let state_dir = cache_dir.join("v1/state");
    fs::create_dir_all(&state_dir).unwrap();
    let legacy_blob = state_dir.join("deadbeef00000000.rust.ztfail");
    fs::write(&legacy_blob, b"ZTESTF\x02\x00legacy-v2-payload-bytes-0123456789abcdef").unwrap();
    assert!(legacy_blob.exists());
    let gc_out = Command::new(ztest_bin())
        .args(["--cache", "--gc"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(gc_out.status.success());
    assert!(
        !legacy_blob.exists(),
        "`ztest --cache --gc` must sweep unreadable / legacy FORMAT_VERSION < 3 `.ztfail` blobs"
    );

    // 8. Live 1h-loop telemetry regressions: Ruff multi-hunk `---` separator, unsafe-fix disclaimers,
    //    verbatim-headline `Convert to`/`Replace with`/`Remove` folding, per-rule `help:` dedup,
    //    consecutive identical Ruff headline grouping, `--verify` `"running "` source-line immunity,
    //    and nested `<Project>/staging/<lane>` git-clone telemetry rollup!
    let ruff_multi_log = scratch.path().join("ruff_grokbox_multi.log");
    fs::write(
        &ruff_multi_log,
        r#"I001 [*] Import block is un-sorted or un-formatted
  --> grokbox_zstd.py:15:1
   |
15 | / from __future__ import annotations
16 | | from collections import deque
   | |___________________________^
   |
help: Organize imports
   |
   - from collections import deque
17 | import ctypes
--------------------------------------------------------------------------------
26 | import time
27 + from collections import deque
28 | # worker is running background sync
   |

UP045 [*] Use `X | None` for type annotations
  --> staging/g112-staged/server.py:120:19
   |
120 | x: Optional[int] = None
    |    ^^^^^^^^^^^^^
    |
help: Convert to `X | None`

UP045 [*] Use `X | None` for type annotations
  --> staging/g112-staged/server.py:145:19
   |
145 | y: Optional[str] = None
    |    ^^^^^^^^^^^^^
    |
help: Convert to `X | None`

PLW1510 `subprocess.run` without explicit `check` argument
  --> scripts/a.py:10:5
   |
10 |     subprocess.run(["echo", "running check"])
   |     ^^^^^^^^^^^^^^
   |
help: Add explicit `check=False`
note: This suggestion may be incorrect or produce invalid syntax. It requires manual review and cannot be applied automatically

PLW1510 `subprocess.run` without explicit `check` argument
  --> scripts/a.py:20:5
   |
20 |     subprocess.run(["echo", "running next"])
   |     ^^^^^^^^^^^^^^
   |
help: Add explicit `check=False`
note: This is an unsafe fix and may change runtime behavior

Found 5 errors.
[*] 3 fixable with `--fix` (1 unsafe fix available with `--fix --unsafe-fixes`).
"#,
    )
    .unwrap();

    let ver_multi = Command::new(ztest_bin())
        .args(["--verify", ruff_multi_log.to_str().unwrap()])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let ver_s = format!(
        "{}{}",
        String::from_utf8_lossy(&ver_multi.stdout),
        String::from_utf8_lossy(&ver_multi.stderr)
    );
    assert!(
        ver_multi.status.success() && ver_s.contains("5/5 critical failure lines preserved"),
        "`--verify` must classify Ruff logs containing `\"running \"` in source snippets as PythonCheck (5/5 critical lines), got:\n{ver_s}"
    );

    write_executable(
        &bin_dir.join("ruff"),
        &format!("#!/usr/bin/env bash\ncat '{}'\nexit 1\n", ruff_multi_log.display()),
    );
    let rm_out = Command::new(ztest_bin())
        .args(["run", "ruff", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rms = String::from_utf8_lossy(&rm_out.stdout);
    assert!(
        !rms.contains("----------------")
            && !rms.contains("27 + from collections")
            && !rms.contains("help: Convert to `X | None`")
            && !rms.contains("This is an unsafe fix")
            && !rms.contains("This suggestion may be incorrect")
            && rms.matches("UP045 [*] Use `X | None` for type annotations").count() == 1
            && rms.matches("PLW1510 `subprocess.run`").count() == 1
            && rms.matches("help: Add explicit `check=False`").count() == 1
            && rms.contains("--> staging/g112-staged/server.py:120:19")
            && rms.contains("--> staging/g112-staged/server.py:145:19")
            && rms.contains("--> scripts/a.py:10:5")
            && rms.contains("--> scripts/a.py:20:5"),
        "unexpected multi-hunk / consecutive Ruff distillation:\n{rms}"
    );

    // Nested `<HubRepo>/staging/<lane>` git clone rolls up to `<HubRepo>` in `ztest --stats`!
    let hub_repo = scratch.path().join("GrokBox");
    let staged_clone = hub_repo.join("staging/g112-staged");
    fs::create_dir_all(&staged_clone).unwrap();
    assert!(
        Command::new("git").args(["init", "-q"]).current_dir(&hub_repo).status().unwrap().success()
    );
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&staged_clone)
            .status()
            .unwrap()
            .success()
    );
    let stats_cache = scratch.path().join("stats_hub_cache");
    assert!(
        Command::new(ztest_bin())
            .args(["--stats", "--enable"])
            .env("ZTEST_CACHE_DIR", &stats_cache)
            .status()
            .unwrap()
            .success()
    );
    write_executable(
        &bin_dir.join("ruff"),
        "#!/usr/bin/env bash\necho 'All checks passed!'\nexit 0\n",
    );
    let _ = Command::new(ztest_bin())
        .args(["run", "ruff", "check"])
        .current_dir(&staged_clone)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &stats_cache)
        .env_remove("ZTEST_TELEMETRY")
        .env_remove("ZTEST_NO_STATS")
        .output()
        .unwrap();
    let st_out = Command::new(ztest_bin())
        .args(["--stats"])
        .env("ZTEST_CACHE_DIR", &stats_cache)
        .output()
        .unwrap();
    let sts = String::from_utf8_lossy(&st_out.stdout);
    assert!(
        sts.contains("GrokBox 1") && !sts.contains("g112-staged"),
        "nested `<HubRepo>/staging/<lane>` clone must attribute telemetry to `GrokBox`, got:\n{sts}"
    );

    // 9. Tick #2 telemetry regressions: Cargo `generated N warning (...)` footers fold cleanly
    //    (`[1 warning]` instead of `[4 warnings]`), `cargo check` attaches `--> file:line:col`
    //    to `rustc` warning summaries, and non-git `/.cursor/projects/<slug>/canvases` rolls into `(scratch)`!
    write_executable(
        &bin_dir.join("cargo"),
        r#"#!/usr/bin/env bash
cat <<'EOF' >&2
   Checking zenlog v0.1.0 (/repo)
warning: unused import: `checked_non_volatile_dir`
  --> src/self_update.rs:17:68
   |
17 |         checked_non_volatile_dir,
   |         ^^^^^^^^^^^^^^^^^^^^^^^^
   |
   = note: `#[warn(unused_imports)]` on by default

warning: `zenlog` (lib) generated 1 warning (run `cargo fix --lib -p zenlog` to apply 1 suggestion)
warning: `zenlog` (lib) generated 1 warning (1 duplicate)
warning: `zenlog` (lib test) generated 1 warning (1 duplicate)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.42s
EOF
exit 0
"#,
    );
    let cc_out = Command::new(ztest_bin())
        .args(["run", "cargo", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let ccs = String::from_utf8_lossy(&cc_out.stdout);
    assert!(
        ccs.contains("src/self_update.rs:17:68: unused import: `checked_non_volatile_dir`")
            && ccs.contains("[1 warning]")
            && !ccs.contains("generated 1 warning"),
        "expected `[1 warning]` + attached `src/self_update.rs:17:68` location without Cargo footer inflation, got:\n{ccs}"
    );

    let ide_canvases = scratch.path().join(".cursor/projects/1798400528834/canvases");
    fs::create_dir_all(&ide_canvases).unwrap();
    let _ = Command::new(ztest_bin())
        .args(["run", "ruff", "check"])
        .current_dir(&ide_canvases)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &stats_cache)
        .env_remove("ZTEST_TELEMETRY")
        .env_remove("ZTEST_NO_STATS")
        .output()
        .unwrap();
    let st_out2 = Command::new(ztest_bin())
        .args(["--stats"])
        .env("ZTEST_CACHE_DIR", &stats_cache)
        .output()
        .unwrap();
    let sts2 = String::from_utf8_lossy(&st_out2.stdout);
    assert!(
        sts2.contains("(scratch) 1")
            && !sts2.contains("canvases")
            && !sts2.contains("1798400528834"),
        "non-git `.cursor/projects/<slug>/canvases` must roll into `(scratch)`, got:\n{sts2}"
    );
}

#[test]
fn round18_ty_bracketed_warning_folding_and_warning_only_dedup() {
    let scratch = TestScratchDir::new("r18_ty_warnings");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    write_executable(
        &bin_dir.join("ty"),
        r#"#!/usr/bin/env bash
if [[ "$2" == "--warn-only" ]]; then
  cat <<'EOF'
warning[deprecated]: The overload of `contextmanager` is deprecated
   --> pkg/a.py:126:2
    |
126 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

warning[deprecated]: The overload of `contextmanager` is deprecated
   --> pkg/a.py:658:2
    |
658 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

Found 2 diagnostics
EOF
  exit 1
fi
if [[ "$2" == "--warn-exit-zero" ]]; then
  cat <<'EOF'
warning[deprecated]: The overload of `contextmanager` is deprecated
   --> pkg/a.py:126:2
    |
126 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

warning[deprecated]: The overload of `contextmanager` is deprecated
   --> pkg/a.py:658:2
    |
658 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

Found 2 diagnostics
EOF
  exit 0
fi
cat <<'EOF'
error[import-not-found]: Cannot resolve imported module `compression`
  --> staging/g112-staged/grokbox_zstd.py:45:10
   |
45 |     from compression import zstd as _stdlib_zstd  # type: ignore[import-not-found]
   |          ^^^^^^^^^^^
info: The stdlib module `compression` is only available on Python 3.14+
info: Python 3.11 was assumed when resolving modules because it was specified on the command line

warning[deprecated]: The overload of `contextmanager` is deprecated
   --> staging/g112-staged/grokbox_zstd.py:126:2
    |
126 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

warning[deprecated]: The overload of `contextmanager` is deprecated
   --> staging/g112-staged/grokbox_zstd.py:658:2
    |
658 | @contextmanager
    |  ^^^^^^^^^^^^^^ Annotating the return type as `-> Iterator[Foo]` with `@contextmanager` is deprecated. Use `-> Generator[Foo]` instead.

Found 3 diagnostics
EOF
exit 1
"#,
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let mixed = Command::new(ztest_bin())
        .args(["run", "ty", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let ms = String::from_utf8_lossy(&mixed.stdout);
    assert!(
        ms.contains("error[import-not-found]: Cannot resolve imported module `compression`")
            && ms.contains("--> staging/g112-staged/grokbox_zstd.py:45:10")
            && ms.contains(
                "info: The stdlib module `compression` is only available on Python 3.14+"
            )
            && ms.contains("1 failed, 0 passed [2 warnings folded]")
            && !ms.contains("warning[deprecated]")
            && !ms.contains("was assumed when resolving modules"),
        "expected mixed `ty check` error+warnings to fold bracketed warnings into `[2 warnings folded]` and report `1 failed`, got:\n{ms}"
    );

    let warn_fail = Command::new(ztest_bin())
        .args(["run", "ty", "check", "--warn-only"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let wfs = String::from_utf8_lossy(&warn_fail.stdout);
    assert!(
        wfs.matches("warning[deprecated]").count() == 1
            && wfs.matches("Use `-> Generator[Foo]` instead.").count() == 1
            && wfs.contains("--> pkg/a.py:126:2")
            && wfs.contains("--> pkg/a.py:658:2")
            && !wfs.contains("warnings folded"),
        "warning-only `ty` exit 1 must deduplicate repeated headline/annotation while preserving all locations, got:\n{wfs}"
    );

    let warn_zero = Command::new(ztest_bin())
        .args(["run", "ty", "check", "--warn-exit-zero"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let wzs = String::from_utf8_lossy(&warn_zero.stdout);
    assert!(
        wzs.contains("[x2] warning[deprecated]: The overload of `contextmanager` is deprecated (e.g. pkg/a.py:126:2)")
            && wzs.contains("[deduped 2 warnings -> 1]"),
        "exit-zero `ty` warnings must attach `pkg/a.py:126:2` and dedup `[2 -> 1]`, got:\n{wzs}"
    );
}

#[test]
fn round19_pytest_collect_importerror_ruff_up012_scratch_stats_and_root_v1_gc() {
    let scratch = TestScratchDir::new("r19_telemetry");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    let mktemp_dir = scratch.path().join("o3bz");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::create_dir_all(&mktemp_dir).unwrap();

    write_executable(
        &bin_dir.join("pytest"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
==================================== ERRORS ====================================
_______________ ERROR collecting tests/test_recently_deleted.py ________________
ImportError while importing test module '/abs/repo/tests/test_recently_deleted.py'.
Hint: make sure your test modules/packages have valid Python names.
Traceback:
/usr/lib64/python3.14/importlib/__init__.py:88: in import_module
    return _bootstrap._gcd_import(name[level:], package, level)
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
tests/test_recently_deleted.py:12: in <module>
    import grokbox_trash
E   ModuleNotFoundError: No module named 'grokbox_trash'
=========================== short test summary info ============================
ERROR tests/test_recently_deleted.py
!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!!
1 error in 0.12s
EOF
exit 2
"#,
    );

    write_executable(
        &bin_dir.join("ruff"),
        r#"#!/usr/bin/env bash
if [[ "$2" == "--pass" ]]; then
  echo "All checks passed!"
  exit 0
fi
cat <<'EOF'
UP012 [*] Unnecessary UTF-8 `encoding` argument to `encode`
   --> scripts/step1_2_snapshot_reclaim.py:474:44
    |
474 |         chain = "sha256:" + hashlib.sha256(f"{chain} {diff_id}".encode("utf-8")).hexdigest()
    |                                            ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
    |
help: Remove unnecessary `encoding` argument
    |
    -         chain = "sha256:" + hashlib.sha256(f"{chain} {diff_id}".encode("utf-8")).hexdigest()
474 +         chain = "sha256:" + hashlib.sha256(f"{chain} {diff_id}".encode()).hexdigest()
    |

Found 1 error.
[*] 1 fixable with `--fix`.
EOF
exit 1
"#,
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

    let py_out = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let pys = String::from_utf8_lossy(&py_out.stdout);
    assert!(
        pys.contains("ERROR collecting tests/test_recently_deleted.py")
            && pys.contains("tests/test_recently_deleted.py:12: in <module>")
            && pys.contains("E   ModuleNotFoundError: No module named 'grokbox_trash'")
            && !pys.contains("ImportError while importing test module "),
        "expected redundant `ImportError while importing test module` wrapper folded under `ERROR collecting`, got:\n{pys}"
    );

    let rf_out = Command::new(ztest_bin())
        .args(["run", "ruff", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let rfs = String::from_utf8_lossy(&rf_out.stdout);
    assert!(
        rfs.contains("UP012 [*] Unnecessary UTF-8 `encoding` argument to `encode`")
            && rfs.contains("--> scripts/step1_2_snapshot_reclaim.py:474:44")
            && !rfs.contains("help: Remove unnecessary `encoding` argument"),
        "expected UP012 redundant `help: Remove unnecessary \\`encoding\\` argument` folded, got:\n{rfs}"
    );

    // Non-git manifestless temp directory (`o3bz` inside TMPDIR/scratch) rolls into `(scratch)` in `--stats`!
    assert!(
        Command::new(ztest_bin())
            .args(["--stats", "--enable"])
            .env("ZTEST_CACHE_DIR", &cache_dir)
            .status()
            .unwrap()
            .success()
    );
    let _ = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "--pass"])
        .current_dir(&mktemp_dir)
        .env("PATH", &path_env)
        .env("TMPDIR", scratch.path())
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .env_remove("ZTEST_TELEMETRY")
        .env_remove("ZTEST_NO_STATS")
        .output()
        .unwrap();
    let st_out = Command::new(ztest_bin())
        .arg("--stats")
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let sts = String::from_utf8_lossy(&st_out.stdout);
    assert!(
        sts.contains("(scratch) 1") && !sts.contains("o3bz"),
        "non-git manifestless scratch dir `o3bz` must roll into `(scratch)`, got:\n{sts}"
    );

    // Orphaned root-level `v1/*.zt*` blobs from pre-subdirectory releases are swept by `--gc` while `stats.bin` stays intact!
    let v1_dir = cache_dir.join("v1");
    fs::create_dir_all(&v1_dir).unwrap();
    let orphan_cofail = v1_dir.join("02fcfa76dba88b1c.ztcofail");
    let orphan_fail = v1_dir.join("0f8cd76bbbb697b1.ztfail");
    fs::write(&orphan_cofail, b"legacy-root-cofail").unwrap();
    fs::write(&orphan_fail, b"legacy-root-fail").unwrap();
    let gc_out = Command::new(ztest_bin())
        .args(["--cache", "--gc"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(gc_out.status.success());
    assert!(
        !orphan_cofail.exists() && !orphan_fail.exists(),
        "expected orphaned root `v1/*.zt*` blobs swept by `--gc`"
    );
}

#[test]
fn round20_ty_virtual_stdlib_defined_here_and_secondary_span_dedup() {
    let scratch = TestScratchDir::new("r20_ty_stdlib_spans");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    write_executable(
        &bin_dir.join("ty"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
error[no-matching-overload]: No overload of bound method `list.sort` matches arguments
   --> grokbox_cli_sessions.py:194:5
    |
194 |     rows.sort(key=lambda row: row["updated_at"], reverse=True)
    |     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
info: First overload defined here
    --> stdlib/builtins.pyi:3057:5
     |
3057 | /     @overload
3058 | |     def sort(self: list[SupportsRichComparisonT], *, key: None = None, reverse: bool = False) -> None:
3068 | |         """
     | |___________^ First overload defined here
info: Possible overloads for bound method `sort`:
info:   [SupportsRichComparisonT](self: list[SupportsRichComparisonT], *, key: None = None, reverse: bool = False) -> None
info:   (self, *, key: (_T@list, /) -> SupportsDunderLT[Any] | SupportsDunderGT[Any], reverse: bool = False) -> None

error[invalid-argument-type]: Argument to function `_title` is incorrect
   --> grokbox_cli_sessions.py:198:24
    |
198 |         title = _title(row.pop("path"))
    |                        ^^^^^^^^^^^^^^^ Expected `Path`, found `str | float | Path | None`
info: element `str` of union `str | int | float* | Path | None` is not assignable to `Path`
info: Function defined here
   --> grokbox_cli_sessions.py:138:5
    |
138 | def _title(path: Path) -> str:
    |     ^^^^^^ ---------- Parameter declared here

error[invalid-argument-type]: Argument to function `_title` is incorrect
   --> grokbox_cli_sessions.py:220:24
    |
220 |         title = _title(row.pop("alt"))
    |                        ^^^^^^^^^^^^^^ Expected `Path`, found `str | None`
info: Function defined here
   --> grokbox_cli_sessions.py:138:5
    |
138 | def _title(path: Path) -> str:
    |     ^^^^^^ ---------- Parameter declared here

Found 3 diagnostics
EOF
exit 1
"#,
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(ztest_bin())
        .args(["run", "ty", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        !s.contains("stdlib/builtins.pyi")
            && !s.contains("First overload defined here")
            && !s.contains("Parameter declared here")
            && s.contains("Possible overloads for bound method `sort`:")
            && s.contains("Expected `Path`, found `str | float | Path | None`")
            && s.matches("--> grokbox_cli_sessions.py:138:5").count() == 1
            && s.contains("--> grokbox_cli_sessions.py:220:24")
            && s.contains("3 failed, 0 passed"),
        "expected virtual `stdlib/*.pyi` span folded, `Parameter declared here` stripped, and user `defined here` deduplicated across calls, got:\n{s}"
    );
}

#[test]
fn round21_overlong_diag_elision_ruff_f541_e401_and_ty_consecutive_errors() {
    let scratch = TestScratchDir::new("r21_elision_f541_ty");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    // 1. Overlong single-line JSONL payload inside a `cargo nextest` panic (`47 KB` -> elided cleanly),
    //    while a `2,400 B` critical `E   AssertionError:` line (`<= 8,192 B`) stays 100% verbatim!
    let huge_sys_prompt = "S".repeat(47_000);
    let nextest_script = format!(
        r#"#!/usr/bin/env bash
cat <<'EOF'
    Starting 1 test across 1 binary
        FAIL [   0.042s] raptorcli acp::tests::failed_manual_compact_persists_billed_usage_to_journal
  stderr ───
    thread 'acp::tests::failed_manual_compact_persists_billed_usage_to_journal' panicked at crates/raptorcli/src/acp.rs:2652:9:
    expected billed usage row in journal, got:
    {{"seq":1,"kind":"system_prompt","content":"{huge_sys_prompt}","tail_marker":"SEQ1_END"}}
    {{"seq":22,"kind":"usage","input_tokens":1200,"output_tokens":340}}
  Canceling due to test failure
------------
     Summary [   0.042s] 1 test run: 0 passed, 1 failed, 0 skipped
        FAIL [   0.042s] raptorcli acp::tests::failed_manual_compact_persists_billed_usage_to_journal
error: test run failed
EOF
exit 100
"#
    );
    write_executable(&bin_dir.join("cargo-nextest"), &nextest_script);
    write_executable(
        &bin_dir.join("cargo"),
        "#!/usr/bin/env bash\nshift\nexec cargo-nextest \"$@\"\n",
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let out_nx = Command::new(ztest_bin())
        .args(["run", "cargo", "nextest", "run"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_nx = String::from_utf8_lossy(&out_nx.stdout);
    assert!(
        s_nx.len() < 2_500
            && s_nx.contains("B elided] ...")
            && s_nx.contains("\"seq\":1,\"kind\":\"system_prompt\"")
            && s_nx.contains("\"tail_marker\":\"SEQ1_END\"")
            && s_nx.contains("\"seq\":22,\"kind\":\"usage\""),
        "expected 47 KB single-line JSONL row elided with head+tail preserved, got len={}:\n{s_nx}",
        s_nx.len()
    );

    // Verify a 2,400 B critical `E   AssertionError:` line is preserved verbatim (`<= 8,192 B` invariant).
    let long_assert = format!("E   AssertionError: expected {} == 42", "A".repeat(2_350));
    let pytest_script = format!(
        r#"#!/usr/bin/env bash
cat <<'EOF'
============================= test session starts ==============================
collected 1 item
tests/test_big_assert.py F                                               [100%]
=================================== FAILURES ===================================
_______________________________ test_big_assert ________________________________
tests/test_big_assert.py:9: in test_big_assert
    assert actual == 42
{long_assert}
=========================== short test summary info ============================
FAILED tests/test_big_assert.py::test_big_assert - AssertionError
============================== 1 failed in 0.02s ===============================
EOF
exit 1
"#
    );
    write_executable(&bin_dir.join("pytest"), &pytest_script);
    let out_py = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_py = String::from_utf8_lossy(&out_py.stdout);
    assert!(
        s_py.contains(&long_assert) && !s_py.contains("B elided]"),
        "expected critical <=8 KiB `E   AssertionError:` line preserved verbatim, got:\n{s_py}"
    );

    // 2. Ruff `F541 [*] f-string...` (lowercase-starting rule message) + `E401 [*] Multiple imports...`
    write_executable(
        &bin_dir.join("ruff"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
F541 [*] f-string without any placeholders
   --> app/a.py:10:12
    |
 10 |     return f"static"
    |            ^^^^^^^^^
    |
help: Remove extraneous `f` prefix

F541 [*] f-string without any placeholders
   --> app/b.py:22:12
    |
 22 |     return f"also static"
    |            ^^^^^^^^^^^^^^
    |
help: Remove extraneous `f` prefix

E401 [*] Multiple imports on one line
  --> app/c.py:1:1
   |
 1 | import os, sys
   | ^^^^^^^^^^^^^^
   |
help: Split imports

Found 3 errors.
[*] 3 fixable with the `--fix` option.
EOF
exit 1
"#,
    );
    let out_rf = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "."])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_rf = String::from_utf8_lossy(&out_rf.stdout);
    assert!(
        s_rf.matches("F541 [*] f-string without any placeholders").count() == 1
            && s_rf.contains("--> app/a.py:10:12")
            && s_rf.contains("--> app/b.py:22:12")
            && !s_rf.contains("Remove extraneous `f` prefix")
            && !s_rf.contains("help: Split imports")
            && s_rf.contains("3 failed, 0 passed"),
        "expected consecutive `F541` grouped and redundant `F541`/`E401` help folded, got:\n{s_rf}"
    );

    // 3. `ty check` consecutive identical subline-free `error[missing-union-attribute]: ...` grouping
    write_executable(
        &bin_dir.join("ty"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
error[missing-union-attribute]: Attribute `get` is not defined on `None` in union `dict[str, Any] | None`
   --> pkg/client.py:40:13
    |
 40 |     val = d.get("k")
    |             ^^^
    |

error[missing-union-attribute]: Attribute `get` is not defined on `None` in union `dict[str, Any] | None`
   --> pkg/client.py:55:13
    |
 55 |     other = d.get("m")
    |               ^^^
    |

Found 2 diagnostics
EOF
exit 1
"#,
    );
    let out_ty = Command::new(ztest_bin())
        .args(["run", "ty", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_ty = String::from_utf8_lossy(&out_ty.stdout);
    assert!(
        s_ty.matches("error[missing-union-attribute]: Attribute `get`").count() == 1
            && s_ty.contains("--> pkg/client.py:40:13")
            && s_ty.contains("--> pkg/client.py:55:13")
            && s_ty.contains("2 failed, 0 passed"),
        "expected consecutive subline-free `ty` errors grouped above `-->` spans, got:\n{s_ty}"
    );

    // 4. Long-named `pytest` headers (`_ <76+ char title> _` with 1 or 2 underscores) deduplicate root causes!
    write_executable(
        &bin_dir.join("pytest"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
============================= test session starts ==============================
collected 2 items
tests/test_long.py EE                                                    [100%]
==================================== ERRORS ====================================
_ ERROR at setup of SettingsRouteTests.test_gitlab_boxes_show_it_locked_and_refuse_it _
tests/test_long.py:138: in setUpClass
    cls.server = importlib.import_module("server")
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ 
server.py:83: in <module>
    from grokbox_passkey import generate_options
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ 
>   from webauthn import generate_authentication_options
E   ModuleNotFoundError: No module named 'webauthn'

grokbox_passkey.py:19: ModuleNotFoundError
_ ERROR at setup of SettingsRouteTests.test_once_the_box_restarted_nothing_is_pending _
tests/test_long.py:138: in setUpClass
    cls.server = importlib.import_module("server")
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ 
server.py:83: in <module>
    from grokbox_passkey import generate_options
_ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ 
>   from webauthn import generate_authentication_options
E   ModuleNotFoundError: No module named 'webauthn'

grokbox_passkey.py:19: ModuleNotFoundError
=========================== short test summary info ============================
ERROR tests/test_long.py::SettingsRouteTests::test_gitlab_boxes_show_it_locked_and_refuse_it - ModuleNotFoundError: No module named 'webauthn'
ERROR tests/test_long.py::SettingsRouteTests::test_once_the_box_restarted_nothing_is_pending - ModuleNotFoundError: No module named 'webauthn'
============================== 2 errors in 0.05s ===============================
EOF
exit 1
"#,
    );
    let out_py_long = Command::new(ztest_bin())
        .args(["run", "pytest"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_py_long = String::from_utf8_lossy(&out_py_long.stdout);
    assert!(
        s_py_long.contains("[same failure as ERROR at setup of SettingsRouteTests.test_gitlab_boxes_show_it_locked_and_refuse_it -> grokbox_passkey.py:19: ModuleNotFoundError]")
            && s_py_long.matches("No module named 'webauthn'").count() == 3,
        "expected 1-underscore long-title pytest blocks recognized and root-cause deduplicated, got:\n{s_py_long}"
    );

    // Verify all 5 synthetic logs in `cache_dir` pass `ztest --verify --all`!
    let out_ver = Command::new(ztest_bin())
        .args(["--verify", "--all"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s_ver = format!(
        "{}{}",
        String::from_utf8_lossy(&out_ver.stdout),
        String::from_utf8_lossy(&out_ver.stderr)
    );
    assert!(
        out_ver.status.success() && s_ver.contains("5/5 captured logs verified"),
        "expected 5/5 captured logs verified, got:\n{s_ver}"
    );
}

#[test]
fn round22_interleaved_ruff_backrefs_e501_cascades_and_trailer_wording() {
    let scratch = TestScratchDir::new("r22_ruff_interleaved_e501");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    write_executable(
        &bin_dir.join("ruff"),
        r#"#!/usr/bin/env bash
cat <<'EOF'
I001 [*] Import block is un-sorted or un-formatted
    --> app/a.py:1009:1
     |
1009 | import sys, os
     | ^^^^^^^^^^^^^^
     |
help: Organize imports

BLE001 Do not catch blind exception: `Exception`
    --> app/a.py:1040:12
     |
1040 |     except Exception:
     |            ^^^^^^^^^
     |

I001 [*] Import block is un-sorted or un-formatted
 --> app/b.py:3:1
  |
3 | import re
  | ^^^^^^^^^
  |
help: Organize imports

BLE001 Do not catch blind exception: `Exception`
    --> app/b.py:1200:12
     |
1200 |     except Exception:
     |            ^^^^^^^^^
     |

BLE001 Do not catch blind exception: `Exception`
    --> app/b.py:1250:12
     |
1250 |     except Exception:
     |            ^^^^^^^^^
     |

UP006 [*] Use `dict` instead of `Dict` for type annotation
  --> app/b.py:10:5
   |
10 | x: Dict[str, int]
   |    ^^^^
   |

UP006 [*] Use `list` instead of `List` for type annotation
  --> app/b.py:11:5
   |
11 | y: List[str]
   |    ^^^^
   |

UP006 [*] Use `dict` instead of `Dict` for type annotation
  --> app/b.py:12:5
   |
12 | z: Dict[str, str]
   |    ^^^^
   |

E501 Line too long (92 > 88)
  --> app/c.py:10:89
   |
10 | x = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
   |                                                                                         ^^^^
   |

E501 Line too long (105 > 88)
  --> app/c.py:20:89
   |
20 | y = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
   |                                                                                         ^^^^^^^^^^^^^^^^^
   |

E501 Line too long (92 > 88)
  --> app/c.py:30:89
   |
30 | z = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
   |                                                                                         ^^^^
   |

Found 11 errors.
[*] 5 fixable with the `--fix` option.
EOF
exit 1
"#,
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(ztest_bin())
        .args(["run", "ruff", "check", "."])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        // Single-variant interleaved rules print full prose once, then `<CODE>:` / `<CODE> [*]:`
        s.matches("I001 [*] Import block is un-sorted or un-formatted").count() == 1
            && s.contains("\nI001 [*]:\n  --> app/b.py:3:1\n")
            && s.matches("help: Organize imports").count() == 1
            && s.matches("BLE001 Do not catch blind exception: `Exception`").count() == 1
            && s.contains("\nBLE001:\n  --> app/b.py:1200:12\n  --> app/b.py:1250:12\n")
            // Multi-variant rules (`dict` vs `list`) keep full disambiguating headline when interleaved
            && s.matches("UP006 [*] Use `dict` instead of `Dict` for type annotation").count() == 2
            && s.matches("UP006 [*] Use `list` instead of `List` for type annotation").count() == 1
            // Already-seen `E501` lengths collapse into consecutive `-->` spans
            && s.matches("E501 Line too long (92 > 88)").count() == 1
            && s.contains("  --> app/c.py:30:89")
            // Uniform 2-space `  -->` indentation and non-passing trailer wording
            && !s.contains("    --> ")
            && s.contains("lines folded | raw: ztest log ")
            && !s.contains("passing lines folded"),
        "expected compact interleaved Ruff back-refs, E501 dedup, 2-space `-->`, and `lines folded` trailer, got:\n{s}"
    );

    let out_ver = Command::new(ztest_bin())
        .args(["--verify", "--all"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        out_ver.status.success(),
        "`ztest --verify --all` failed:\n{}",
        String::from_utf8_lossy(&out_ver.stderr)
    );
}

#[test]
fn round23_rustc_e0425_similar_name_and_unlabeled_carets() {
    let scratch = TestScratchDir::new("r23_rustc_e0425");
    let bin_dir = scratch.path().join("bin");
    let cache_dir = scratch.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    write_executable(
        &bin_dir.join("cargo"),
        r#"#!/usr/bin/env bash
cat <<'EOF' >&2
   Compiling zentree v0.1.1 (/repo)
error[E0425]: cannot find function `user_cache_dir` in this scope
    --> src/sys.rs:2291:20
     |
2291 |         let base = user_cache_dir()
     |                    ^^^^^^^^^^^^^^ not found in this scope
     |
note: similarly named function `user_home_dir` defined here
    --> src/sys.rs:498:1
     |
 498 | pub fn user_home_dir() -> Option<PathBuf> {
     | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
help: a function with a similar name exists
     |
2291 -         let base = user_cache_dir()
2291 +         let base = user_home_dir()
     |

error[E0599]: no method named `is_empy` found for struct `String` in the current scope
    --> src/sys.rs:2300:15
     |
2300 |     if s.is_empy() {
     |          ^^^^^^^
     |
help: there is a method `is_empty` with a similar name
     |
2300 -     if s.is_empy() {
2300 +     if s.is_empty() {
     |

For more information about an error, try `rustc --explain E0425`.
error: could not compile `zentree` (lib test) due to 2 previous errors
EOF
exit 101
"#,
    );

    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(ztest_bin())
        .args(["run", "cargo", "check"])
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        // 1. E0425 keeps headline, 2-space `-->`, source line, and `note: similarly named ...` + signature,
        //    while folding `not found in this scope`, unlabeled `^^^`, and duplicate `help: a function with a similar name exists`!
        s.contains("error[E0425]: cannot find function `user_cache_dir` in this scope")
            && s.contains("\n  --> src/sys.rs:2291:20\n")
            && s.contains("note: similarly named function `user_home_dir` defined here")
            && s.contains("\n  --> src/sys.rs:498:1\n")
            && s.contains("pub fn user_home_dir() -> Option<PathBuf> {")
            && !s.contains("not found in this scope")
            && !s.contains("^^^^^^^^^^^^^^^^^^^^^^^^")
            && !s.contains("help: a function with a similar name exists")
            && !s.contains("2291 +         let base = user_home_dir()")
            // 2. E0599 (no `similarly named` note!) keeps its `help:` + `+` suggestion intact while folding unlabeled `^^^`!
            && s.contains("help: there is a method `is_empty` with a similar name")
            && s.contains("2300 +     if s.is_empty() {")
            && !s.contains("^^^^^^^"),
        "expected crisp rustc E0425 distillation with E0599 help preserved, got:\n{s}"
    );

    let out_ver = Command::new(ztest_bin())
        .args(["--verify", "--all"])
        .env("ZTEST_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        out_ver.status.success(),
        "`ztest --verify --all` failed:\n{}",
        String::from_utf8_lossy(&out_ver.stderr)
    );
}
