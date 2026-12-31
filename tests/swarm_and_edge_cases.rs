#![cfg(unix)]
mod common;

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

use common::{TestScratchDir, git_commit_all, init_git_repo, prepend_path, write_executable};

#[test]
fn swarm_128_heterogeneous_env_agents_coalesce_and_zero_lost_telemetry() {
    let scratch = TestScratchDir::new("swarm128");
    let repo = scratch.path().join("repo");
    init_git_repo(&repo);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    git_commit_all(&repo, "init");

    // Enable local telemetry inside isolated `scratch.cache_dir`!
    let enable = scratch.cmd().args(["--stats", "--enable"]).output().unwrap();
    assert!(enable.status.success());

    // Fake `cargo` binary that increments an atomic flock-guarded execution counter and sleeps 180ms
    // so 128 concurrent agents overlap on the singleflight lock!
    let bin_dir = scratch.path().join("fake-bin");
    let count_file = scratch.path().join("exec.count");
    fs::write(&count_file, "0\n").unwrap();
    let script = format!(
        "#!/usr/bin/env bash\n\
         while ! mkdir '{}.lockdir' 2>/dev/null; do sleep 0.005; done\n\
         c=$(cat '{}')\n\
         echo $((c + 1)) > '{}'\n\
         rmdir '{}.lockdir'\n\
         sleep 0.28\n\
         echo 'running 3 tests'\n\
         echo 'test a ... ok'\n\
         echo 'test b ... ok'\n\
         echo 'test c ... ok'\n\
         echo 'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n",
        count_file.display(),
        count_file.display(),
        count_file.display(),
        count_file.display()
    );
    write_executable(&bin_dir.join("cargo"), &script);
    let path_env = prepend_path(&bin_dir);

    let mut children = Vec::with_capacity(128);
    for i in 0..128usize {
        let mut c = scratch.cmd();
        c.current_dir(&repo)
            .env("PATH", &path_env)
            // Distinct agent/IDE session env vars & per-worker scratch TMPDIRs that previously busted singleflight keys!
            .env("TMPDIR", scratch.tmp_dir.join(format!("worker-tmp-{i}")))
            .env("CANVAS_SESSION_ID", format!("canvas-agent-{i}"))
            .env("CURSOR_TRACE_ID", format!("cursor-trace-{i}"))
            .env("__CURSOR_SANDBOX_ENV_RESTORE", format!("restore-{i}"))
            .env("CLAUDE_SESSION_ID", format!("claude-sess-{i}"))
            .env("CLAUDECODE", "1")
            .env("GROK_AGENT_ID", format!("grok-worker-{i}"))
            .env("GROKBOX_ACP_MODEL", format!("grok-4.7-{i}"))
            .env("MOLTEN_GLASS_SESSION_ID", format!("mg-sess-{i}"))
            .env("AGENT_TRANSCRIPTS", format!("/path/transcripts-{i}"))
            .env("NUM_JOBS", format!("{}", (i % 4) + 1))
            .env("TERM", if i % 2 == 0 { "xterm-256color" } else { "dumb" })
            .env("SHLVL", format!("{}", (i % 5) + 1))
            .args(["run", "cargo", "test"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        children.push(c.spawn().expect("spawn agent"));
    }

    for ch in children {
        let out = ch.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "agent failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("PASS") && stdout.contains("3 passed"), "unexpected: {stdout}");
    }

    let execs: usize = fs::read_to_string(&count_file).unwrap().trim().parse().unwrap();
    assert!(
        (1..=3).contains(&execs),
        "expected 128 agents to coalesce into 1..=3 underlying runs, got {execs}"
    );

    // Verify ZERO lost telemetry writes across all 128 concurrent agents:
    // Every single one of the 128 processes recorded either 1 leader `runs` or 1 follower
    // `singleflight_coalesced`, so `runs + singleflight_coalesced` MUST equal 128!
    let stats_out = scratch.cmd().args(["--stats", "--json"]).output().unwrap();
    assert!(stats_out.status.success());
    let stats_json = String::from_utf8_lossy(&stats_out.stdout);
    let extract_u64 = |key: &str| -> u64 {
        let needle = format!("\"{key}\":");
        let after = stats_json.split(&needle).nth(1).expect("key in stats json");
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().expect("u64 field")
    };
    let leader_runs = extract_u64("runs");
    let coalesced = extract_u64("singleflight_coalesced");
    assert_eq!(
        leader_runs + coalesced,
        128,
        "expected zero lost telemetry updates across 128 concurrent agents (runs + coalesced == 128), got: {stats_json}"
    );
    assert!(coalesced >= 120, "expected >=120 coalesced followers, got: {stats_json}");
}

#[test]
fn multi_worktree_log_isolation_and_wildcard_build_failure_rerun() {
    let scratch = TestScratchDir::new("wt-iso");
    let repo = scratch.path().join("primary");
    init_git_repo(&repo);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"wtdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    git_commit_all(&repo, "init");

    let wt_b = scratch.path().join("wt-b");
    let st = Command::new("git")
        .args(["worktree", "add", "-b", "feat-b", wt_b.to_str().unwrap()])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(st.success());

    let bin_dir = scratch.path().join("bins");
    // Fake `cargo` that emits a compile error (zero test targets!) in `primary` and a distinct panic in `wt-b`
    write_executable(
        &bin_dir.join("cargo"),
        "#!/usr/bin/env bash\n\
         if [[ \"$PWD\" == *\"primary\"* ]]; then\n\
           if [[ \"$*\" == *\"--verify-pass\"* ]]; then exit 0; fi\n\
           echo 'error[E0425]: cannot find value `PRIMARY_ONLY_MARKER` in this scope' >&2\n\
           echo ' --> src/lib.rs:1:1' >&2\n\
           exit 101\n\
         else\n\
           echo 'running 1 test'\n\
           echo 'test wt_b_only_test ... FAILED'\n\
           echo 'failures:'\n\
           echo \"thread 'wt_b_only_test' panicked at src/lib.rs:9:5:\"\n\
           echo 'WT_B_SECRET_MARKER'\n\
           echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out'\n\
           exit 101\n\
         fi\n",
    );
    let path_env = prepend_path(&bin_dir);

    // Run failing build in `primary` first, then failing test in `wt_b` second!
    let out_a = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "cargo", "test"])
        .output()
        .unwrap();
    assert!(!out_a.status.success());

    let out_b = scratch
        .cmd()
        .current_dir(&wt_b)
        .env("PATH", &path_env)
        .args(["run", "cargo", "test"])
        .output()
        .unwrap();
    assert!(!out_b.status.success());

    // 1. Worktree-scoped `ztest log latest`: `primary` MUST still see `PRIMARY_ONLY_MARKER`,
    // NOT `WT_B_SECRET_MARKER` written later by `wt_b`!
    let log_a = scratch.cmd().current_dir(&repo).args(["log", "latest"]).output().unwrap();
    assert!(log_a.status.success());
    let log_a_txt = String::from_utf8_lossy(&log_a.stdout);
    assert!(
        log_a_txt.contains("PRIMARY_ONLY_MARKER") && !log_a_txt.contains("WT_B_SECRET_MARKER"),
        "worktree latest log leaked across worktrees: {log_a_txt}"
    );

    // 2. Wildcard `"*"` build-failure sentinel: `primary` failed during compilation (0 named test targets),
    // so `ztest failed` in `primary` MUST NOT print "no previously failed test targets recorded"!
    let rerun_a =
        scratch.cmd().current_dir(&repo).env("PATH", &path_env).arg("failed").output().unwrap();
    assert!(!rerun_a.status.success());
    let rerun_txt = String::from_utf8_lossy(&rerun_a.stdout);
    assert!(
        rerun_txt.contains("PRIMARY_ONLY_MARKER"),
        "expected `ztest failed` after compile error to rerun full suite, got: {rerun_txt}"
    );
}

#[test]
fn parser_edge_cases_nextest_flaky_xdist_parametrized_vitest_go_and_rustc_gutter() {
    let scratch = TestScratchDir::new("parsers");
    let repo = scratch.path().join("repo");
    init_git_repo(&repo);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    git_commit_all(&repo, "init");

    let bin_dir = scratch.path().join("bins");

    // 1. Nextest `TRY 1 FAIL` -> `TRY 2 PASS` / `FLAKY 2/3` + rustc 2-digit unindented warning gutter (`14 | ...`)
    write_executable(
        &bin_dir.join("cargo-nextest"),
        "#!/usr/bin/env bash\n\
         echo 'warning: unused import `std::io`' >&2\n\
         echo '  --> src/lib.rs:14:5' >&2\n\
         echo '   |' >&2\n\
         echo '14 | use std::io;' >&2\n\
         echo '   |     ^^^^^^^' >&2\n\
         echo '        TRY 1 FAIL [   0.012s] demo::bin flaky_network_case'\n\
         echo '        TRY 2 PASS [   0.008s] demo::bin flaky_network_case'\n\
         echo '     FLAKY 2/3 [   0.020s] demo::bin flaky_network_case'\n\
         echo '        PASS [   0.004s] demo::bin steady_case'\n\
         echo '     Summary [   0.024s] 2 tests run: 2 passed (1 flaky), 0 skipped'\n",
    );
    write_executable(
        &bin_dir.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\n\
             if [[ \"$1\" == \"nextest\" ]]; then shift; exec '{}' \"$@\"; fi\n\
             exit 0\n",
            bin_dir.join("cargo-nextest").display()
        ),
    );

    // 2. pytest-xdist `[gw0]` + bracket-hyphen parametrized failure `test_sub[10 - 3] - AssertionError`
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
         if [[ \"$*\" == *\"test_sub[10 - 3]\"* ]]; then\n\
           echo '1 passed in 0.01s'\n\
           exit 0\n\
         fi\n\
         echo '============================= test session starts =============================='\n\
         echo '[gw0] [ 50%] PASSED tests/test_math.py::test_add'\n\
         echo '[gw1] [100%] FAILED tests/test_math.py::test_sub[10 - 3]'\n\
         echo '=================================== FAILURES ==================================='\n\
         echo '___________________________ test_sub[10 - 3] ___________________________'\n\
         echo 'E   AssertionError: expected 7'\n\
         echo '=========================== short test summary info ============================'\n\
         echo 'FAILED tests/test_math.py::test_sub[10 - 3] - AssertionError: expected 7'\n\
         echo '========================= 1 failed, 1 passed in 0.05s =========================='\n\
         exit 1\n",
    );

    // 3. Vitest `❯` suite failure + `Snapshots: 1 failed` + `error TS2322`
    write_executable(
        &bin_dir.join("vitest"),
        "#!/usr/bin/env bash\n\
         if [[ $# -eq 0 ]]; then\n\
           echo 'WATCH_MODE_PASSTHROUGH_OK'\n\
           exit 0\n\
         fi\n\
         echo ' RUN  v2.1.0 /repo'\n\
         echo ' ❯ src/Button.test.tsx (2 tests | 1 failed) 14ms'\n\
         echo '   × renders snapshot'\n\
         echo 'src/Button.tsx(19,7): error TS2322: Type number is not assignable to string.'\n\
         echo ' Snapshots:  1 failed | 1 total'\n\
         echo ' Test Files  1 failed (1)'\n\
         echo '      Tests  1 failed | 1 passed (2)'\n\
         exit 1\n",
    );

    // 4. Go subtest with spaces (`TestAuth/token with spaces (0.01s)`)
    write_executable(
        &bin_dir.join("go"),
        "#!/usr/bin/env bash\n\
         echo '=== RUN   TestAuth'\n\
         echo '=== RUN   TestAuth/token_with_spaces'\n\
         echo '    auth_test.go:42: token expired early'\n\
         echo '--- FAIL: TestAuth (0.02s)'\n\
         echo '    --- FAIL: TestAuth/token with spaces (0.01s)'\n\
         echo 'FAIL\texample.com/auth\t0.021s'\n\
         exit 1\n",
    );

    let path_env = prepend_path(&bin_dir);

    // Verify Nextest flaky retry passed -> `ztest failed` has NO stale failed targets!
    let nx = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "cargo", "nextest", "run"])
        .output()
        .unwrap();
    assert!(nx.status.success());
    let nx_txt = String::from_utf8_lossy(&nx.stdout);
    assert!(nx_txt.contains("PASS") && nx_txt.contains("2 passed") && !nx_txt.contains("14 |"));

    let after_flaky =
        scratch.cmd().current_dir(&repo).env("PATH", &path_env).arg("failed").output().unwrap();
    assert!(after_flaky.status.success());
    assert!(String::from_utf8_lossy(&after_flaky.stdout).contains("no failed tests recorded"));

    // Verify pytest parametrized `[10 - 3]` failure records exact node ID (not truncated at ` - ` inside brackets!)
    fs::write(repo.join("pyproject.toml"), "[project]\nname='demo'\n").unwrap();
    let py = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "pytest"])
        .output()
        .unwrap();
    assert!(!py.status.success());
    let py_rerun =
        scratch.cmd().current_dir(&repo).env("PATH", &path_env).arg("failed").output().unwrap();
    assert!(
        py_rerun.status.success(),
        "expected `ztest failed` to pass exact `tests/test_math.py::test_sub[10 - 3]` node ID, got: {}",
        String::from_utf8_lossy(&py_rerun.stdout)
    );

    // Verify bare `vitest` passes through untouched while `vitest run` distills `❯` + `Snapshots:` + `TS2322`!
    let vt_watch = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "vitest"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&vt_watch.stdout).trim(), "WATCH_MODE_PASSTHROUGH_OK");

    let vt_run = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "vitest", "run"])
        .output()
        .unwrap();
    assert!(!vt_run.status.success());
    let vt_txt = String::from_utf8_lossy(&vt_run.stdout);
    assert!(
        vt_txt.contains("src/Button.test.tsx")
            && vt_txt.contains("Snapshots:")
            && vt_txt.contains("TS2322"),
        "missing vitest diagnostics: {vt_txt}"
    );

    // Verify Go subtest with spaces preserves `auth_test.go:42: token expired early`!
    let go_run = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "go", "test", "./..."])
        .output()
        .unwrap();
    assert!(!go_run.status.success());
    let go_txt = String::from_utf8_lossy(&go_run.stdout);
    assert!(go_txt.contains("auth_test.go:42: token expired early"), "go output: {go_txt}");
}

#[test]
fn cli_cwd_uv_unwrap_log_slicing_traversal_guard_and_public_agent_perms() {
    let scratch = TestScratchDir::new("cli-sec");
    let sub = scratch.path().join("nested-proj");
    init_git_repo(&sub);
    fs::write(sub.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
    git_commit_all(&sub, "init");

    let bin_dir = scratch.path().join("bins");
    write_executable(
        &bin_dir.join("uv"),
        "#!/usr/bin/env bash\n\
         # `uv run pytest` wrapper\n\
         echo 'line-one-alpha'\n\
         echo 'line-two-bravo'\n\
         echo 'line-three-charlie'\n\
         echo 'FAILED tests/test_uv.py::test_one - ValueError: boom'\n\
         echo '========================= 1 failed in 0.02s ========================='\n\
         exit 1\n",
    );
    let path_env = prepend_path(&bin_dir);

    // 1. Global `-C <dir>` + `uv run pytest` unwrapping to Pytest distiller!
    let out = scratch
        .cmd()
        .env("PATH", &path_env)
        .args(["-C", sub.to_str().unwrap(), "run", "uv", "run", "pytest"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let txt = String::from_utf8_lossy(&out.stdout);
    assert!(txt.contains("FAIL") && txt.contains("1 failed"), "expected Pytest summary: {txt}");

    // 2. `ztest -C <dir> log latest --path` and `--lines 2:3`
    let path_out = scratch
        .cmd()
        .args(["-C", sub.to_str().unwrap(), "log", "latest", "--path"])
        .output()
        .unwrap();
    assert!(path_out.status.success());
    let log_path = String::from_utf8_lossy(&path_out.stdout).trim().to_string();
    assert!(std::path::Path::new(&log_path).is_file(), "expected log file path, got {log_path}");

    let slice_out = scratch
        .cmd()
        .args(["-C", sub.to_str().unwrap(), "log", "latest", "--lines", "2:3"])
        .output()
        .unwrap();
    assert!(slice_out.status.success());
    let slice_txt = String::from_utf8_lossy(&slice_out.stdout);
    assert!(
        slice_txt.contains("line-two-bravo")
            && slice_txt.contains("line-three-charlie")
            && !slice_txt.contains("line-one-alpha"),
        "unexpected slice: {slice_txt}"
    );

    // 3. Path traversal rejection on `ztest log`!
    let trav = scratch.cmd().args(["log", "../../etc/passwd"]).output().unwrap();
    assert!(!trav.status.success(), "expected path traversal to fail closed!");

    // 4. `--audit-agents --fix` under `ZTEST_AGENT_HOME` preserves `0755` directory mode and writes `0644` configs!
    let fake_home = scratch.path().join("agent-home");
    let claude_dir = fake_home.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::set_permissions(&claude_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let audit_fix = scratch
        .cmd()
        .env("ZTEST_AGENT_HOME", &fake_home)
        .env("ZTEST_INSTALL_DIR", scratch.path().join("install-bin"))
        .args(["--audit-agents", "--fix"])
        .output()
        .unwrap();
    assert!(
        audit_fix.status.success(),
        "audit fix failed: {}",
        String::from_utf8_lossy(&audit_fix.stderr)
    );
    let claude_dir_mode = fs::metadata(&claude_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        claude_dir_mode, 0o755,
        "agent config write must NOT tighten ~/.claude from 0755 to 0700!"
    );
    let claude_skill_mode =
        fs::metadata(claude_dir.join("skills/zentest/SKILL.md")).unwrap().permissions().mode()
            & 0o777;
    assert_eq!(claude_skill_mode, 0o644, "public agent skill file should be 0644");

    // 5. Reversed `--lines 5:3` must fail closed instead of silently clamping!
    let rev_lines = scratch
        .cmd()
        .args(["-C", sub.to_str().unwrap(), "log", "latest", "--lines", "5:3"])
        .output()
        .unwrap();
    assert!(!rev_lines.status.success(), "reversed line range 5:3 must be rejected!");
}

#[test]
fn convergence_round_regressions_early_eof_noisy_grandchild_go_crash_and_narrowed_failed() {
    let scratch = TestScratchDir::new("conv-reg");
    let repo = scratch.path().join("repo");
    init_git_repo(&repo);
    fs::write(repo.join("pyproject.toml"), "[project]\nname='conv'\n").unwrap();
    fs::create_dir_all(repo.join("pkg")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("pkg/a.py"), "def a(): return 1\n").unwrap();
    fs::write(repo.join("pkg/b.py"), "def b(): return 2\n").unwrap();
    fs::write(repo.join("tests/test_a.py"), "from pkg.a import a\ndef test_a(): assert a() == 1\n")
        .unwrap();
    fs::write(repo.join("tests/test_b.py"), "from pkg.b import b\ndef test_b(): assert b() == 2\n")
        .unwrap();
    git_commit_all(&repo, "init");

    let bin_dir = scratch.path().join("bins");

    // 1. Child closes stdout & stderr BEFORE finishing userspace work + exiting 0:
    //    `ztest` must NOT prematurely SIGKILL (exit 137) the child!
    let marker_file = scratch.path().join("teardown.done");
    write_executable(
        &bin_dir.join("early-close"),
        &format!(
            "#!/usr/bin/env bash\n\
             echo 'running 1 test'\n\
             echo 'test ok_case ... ok'\n\
             echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n\
             exec 1>&- 2>&-\n\
             sleep 0.12\n\
             echo 'DONE' > '{}'\n\
             exit 0\n",
            marker_file.display()
        ),
    );

    // 2. Leaked background grandchild continuously spamming stdout after main child exits 0:
    //    `ztest` must enforce the 1s post-exit cap, reap the spammer, and return promptly!
    write_executable(
        &bin_dir.join("noisy-leak"),
        "#!/usr/bin/env bash\n\
         (while :; do echo 'spam-from-grandchild'; sleep 0.01; done) &\n\
         echo 'running 1 test'\n\
         echo 'test main_done ... ok'\n\
         echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n\
         exit 0\n",
    );

    // 3. Go package crash (`log.Fatal` without `--- FAIL`) in pkg A followed by same-named PASS in pkg B + `# pkg [pkg.test]`
    write_executable(
        &bin_dir.join("go"),
        "#!/usr/bin/env bash\n\
         echo '# example.com/broken [example.com/broken.test]'\n\
         echo './broken_test.go:9:2: undefined: MissingSym'\n\
         echo '=== RUN   TestShared'\n\
         echo '    a_test.go:12: FATAL_PKG_A_CRASH_SIGNAL'\n\
         echo 'FAIL\texample.com/pkga\t0.010s'\n\
         echo '=== RUN   TestShared'\n\
         echo '    b_test.go:5: goroutine pool started cleanly'\n\
         echo '--- PASS: TestShared (0.00s)'\n\
         echo 'ok  \texample.com/pkgb\t0.004s'\n\
         exit 1\n",
    );

    // 4. `ruff server` LSP passthrough & `pytest` narrowed-pass preserving un-rerun `test_b` failure!
    write_executable(
        &bin_dir.join("ruff"),
        "#!/usr/bin/env bash\n\
         if [[ \"$1\" == \"server\" ]]; then\n\
           echo 'RAW_RUFF_LSP_FRAME'\n\
           exit 0\n\
         fi\n\
         echo 'All checks passed!'\n",
    );
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
         if [[ ( $# -eq 0 || \"$*\" == *\"test_b\"* ) && \"${FAIL_B:-0}\" == \"1\" ]]; then\n\
           echo 'FAILED tests/test_b.py::test_b - AssertionError: b broke'\n\
           echo '=== 1 failed in 0.01s ==='\n\
           exit 1\n\
         fi\n\
         echo '=== 1 passed in 0.01s ==='\n\
         exit 0\n",
    );

    let path_env = prepend_path(&bin_dir);

    // Check #1: early-close child finishes teardown cleanly with exit 0!
    let ec = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "early-close"])
        .output()
        .unwrap();
    assert!(ec.status.success(), "early stdout/stderr close got killed: {:?}", ec.status);
    assert!(marker_file.is_file(), "child userspace teardown after closing stdio was killed!");

    // Check #2: noisy leaked grandchild reaped within ~1s (never hangs)!
    let t0 = std::time::Instant::now();
    let nl = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "noisy-leak"])
        .output()
        .unwrap();
    assert!(nl.status.success());
    assert!(t0.elapsed().as_secs() < 5, "noisy grandchild hung ztest for {:?}", t0.elapsed());

    // Check #3: Go crashed package `FATAL_PKG_A_CRASH_SIGNAL` + `MissingSym` preserved even after `pkgb.TestShared` passes!
    let go_out = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "go", "test", "./..."])
        .output()
        .unwrap();
    assert!(!go_out.status.success());
    let go_txt = String::from_utf8_lossy(&go_out.stdout);
    assert!(
        go_txt.contains("FATAL_PKG_A_CRASH_SIGNAL") && go_txt.contains("MissingSym"),
        "lost Go crashed package or test-compile error: {go_txt}"
    );

    // Check #4: `ruff server` passes through raw LSP frame untouched!
    let lsp = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .args(["run", "ruff", "server"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&lsp.stdout).trim(), "RAW_RUFF_LSP_FRAME");

    // Check #5: Fail `tests/test_b.py::test_b`, then touch ONLY `pkg/a.py` and run `ztest quick`
    // (which runs ONLY `tests/test_a.py` and passes) -> `tests/test_b.py::test_b` MUST STILL BE IN `ztest failed`!
    let fail_b = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .env("FAIL_B", "1")
        .arg("test")
        .output()
        .unwrap();
    assert!(!fail_b.status.success());

    fs::write(repo.join("pkg/a.py"), "def a(): return 1 # edit a only\n").unwrap();
    let quick_a =
        scratch.cmd().current_dir(&repo).env("PATH", &path_env).arg("quick").output().unwrap();
    assert!(quick_a.status.success());

    // Now run `ztest failed` with `FAIL_B=1` -> must STILL re-run `tests/test_b.py::test_b` and fail!
    let still_failed = scratch
        .cmd()
        .current_dir(&repo)
        .env("PATH", &path_env)
        .env("FAIL_B", "1")
        .arg("failed")
        .output()
        .unwrap();
    assert!(
        !still_failed.status.success(),
        "narrowed `ztest quick` on `a.py` wiped un-rerun `test_b.py` failure!"
    );

    // Check #6: Full-suite `pytest -v --maxfail=5` & `cargo nextest run --release` clear `.ztfail` on exit 0!
    let clear_repo = scratch.path().join("clear-repo");
    init_git_repo(&clear_repo);
    fs::write(clear_repo.join("pyproject.toml"), "[project]\nname='clr'\n").unwrap();
    fs::create_dir_all(clear_repo.join("tests")).unwrap();
    fs::write(clear_repo.join("tests/test_b.py"), "def test_b(): assert 1 == 1\n").unwrap();
    git_commit_all(&clear_repo, "init clear-repo");

    let fail_once = scratch
        .cmd()
        .current_dir(&clear_repo)
        .env("PATH", &path_env)
        .env("FAIL_B", "1")
        .args(["run", "pytest"])
        .output()
        .unwrap();
    assert!(!fail_once.status.success());

    let full_pass = scratch
        .cmd()
        .current_dir(&clear_repo)
        .env("PATH", &path_env)
        .args(["run", "pytest", "-v", "--maxfail=5"])
        .output()
        .unwrap();
    assert!(full_pass.status.success());
    let cleared = scratch
        .cmd()
        .current_dir(&clear_repo)
        .env("PATH", &path_env)
        .env("FAIL_B", "1")
        .arg("failed")
        .output()
        .unwrap();
    assert!(cleared.status.success());
    assert!(
        String::from_utf8_lossy(&cleared.stdout).contains("no failed tests recorded"),
        "expected full-suite `pytest -v --maxfail=5` green run to clear `.ztfail`, got: {}",
        String::from_utf8_lossy(&cleared.stdout)
    );
}
