#![cfg(unix)]
mod common;

use std::{fs, process::Stdio};

use common::{
    TestScratchDir, git_commit_all, init_git_repo, prepend_path, write_executable, ztest_bin,
};

#[test]
fn cross_worktree_concurrency_slot_pool_caps_parallelism_rightsizes_threads_and_never_deadlocks_nested()
 {
    let scratch = TestScratchDir::new("slots-pool");
    let bin_dir = scratch.path().join("fake-bin");
    let state_dir = scratch.path().join("slot-state");
    fs::create_dir_all(&state_dir).unwrap();
    let cur_file = state_dir.join("cur.txt");
    let max_file = state_dir.join("max.txt");
    let env_log = state_dir.join("env.log");
    fs::write(&cur_file, "0\n").unwrap();
    fs::write(&max_file, "0\n").unwrap();

    // Fake `cargo`:
    // 1. Tracks peak simultaneous runners across ALL worktrees via `flock`.
    // 2. Recursively invokes `ztest run echo nested-ok` while holding a slot (with `ZTEST_MAX_CONCURRENT=2`
    //    saturated by 2 concurrent leaders!) to prove `ZTEST_SLOT_HELD=1` prevents nested deadlock!
    // 3. Logs `ZTEST_SLOT_HELD` and right-sized `CARGO_BUILD_JOBS` / `RAYON_NUM_THREADS`.
    let zbin = ztest_bin();
    let nested_probe = bin_dir.join("cargo-probe");
    write_executable(
        &nested_probe,
        "#!/usr/bin/env bash\n\
         echo 'running 1 test'\n\
         echo 'test nested ... ok'\n\
         echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n",
    );
    let script = format!(
        "#!/usr/bin/env bash\n\
         set -e\n\
         while ! mkdir '{lock}' 2>/dev/null; do sleep 0.005; done\n\
         cur=$(cat '{cur}')\n\
         cur=$((cur + 1))\n\
         echo \"$cur\" > '{cur}'\n\
         mx=$(cat '{max}')\n\
         if [ \"$cur\" -gt \"$mx\" ]; then echo \"$cur\" > '{max}'; fi\n\
         echo \"held=$ZTEST_SLOT_HELD jobs=$CARGO_BUILD_JOBS rayon=$RAYON_NUM_THREADS nextest=$NEXTEST_TEST_THREADS\" >> '{env_log}'\n\
         rmdir '{lock}'\n\
         # Nested ztest invocation while outer slots are saturated:\n\
         '{zbin}' run '{probe}' >/dev/null\n\
         sleep 0.22\n\
         while ! mkdir '{lock}' 2>/dev/null; do sleep 0.005; done\n\
         cur=$(cat '{cur}')\n\
         echo $((cur - 1)) > '{cur}'\n\
         rmdir '{lock}'\n\
         echo 'running 2 tests'\n\
         echo 'test alpha ... ok'\n\
         echo 'test beta ... ok'\n\
         echo 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n",
        cur = cur_file.display(),
        max = max_file.display(),
        env_log = env_log.display(),
        lock = state_dir.join("cnt.lockdir").display(),
        zbin = zbin.display(),
        probe = nested_probe.display(),
    );
    write_executable(&bin_dir.join("cargo"), &script);
    let path_env = prepend_path(&bin_dir);

    // Create 6 distinct worktrees so singleflight does NOT coalesce them — all 6 compete for
    // the 2 global concurrency slots (`ZTEST_MAX_CONCURRENT=2`)!
    let mut repos = Vec::new();
    for i in 0..6usize {
        let r = scratch.path().join(format!("wt-{i}"));
        init_git_repo(&r);
        fs::write(
            r.join("Cargo.toml"),
            format!("[package]\nname = \"wt-{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::create_dir_all(r.join("src")).unwrap();
        fs::write(r.join("src/lib.rs"), format!("pub const ID: usize = {i};\n")).unwrap();
        git_commit_all(&r, "init");
        repos.push(r);
    }

    let mut children = Vec::new();
    for r in &repos {
        let mut c = scratch.cmd();
        c.current_dir(r)
            .env("PATH", &path_env)
            .env("ZTEST_MAX_CONCURRENT", "2")
            .env_remove("CARGO_BUILD_JOBS")
            .env_remove("RAYON_NUM_THREADS")
            .env_remove("NEXTEST_TEST_THREADS")
            .args(["run", "cargo", "test"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        children.push(c.spawn().unwrap());
    }

    for ch in children {
        let out = ch.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "slot-queued worktree failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("PASS cargo test"));
    }

    let peak: usize = fs::read_to_string(&max_file).unwrap().trim().parse().unwrap();
    assert!(
        (1..=2).contains(&peak),
        "expected cross-worktree concurrency slot pool to cap peak runners at <= 2, got {peak}"
    );
    let env_txt = fs::read_to_string(&env_log).unwrap();
    assert_eq!(env_txt.lines().count(), 6);
    assert!(
        env_txt.lines().all(|l| l.starts_with("held=1 ")),
        "expected ZTEST_SLOT_HELD=1 on every runner: {env_txt}"
    );
    assert!(
        env_txt.lines().any(|l| !l.contains("jobs= ")),
        "expected thread right-sizing when >= 2 slots are active simultaneously: {env_txt}"
    );
}

#[test]
fn wait_free_mmap_telemetry_survives_256_concurrent_multi_worktree_agents_with_zero_lost_runs() {
    let scratch = TestScratchDir::new("mmap-stats-256");
    let enable = scratch.cmd().args(["--stats", "--enable"]).output().unwrap();
    assert!(enable.status.success());

    let bin_dir = scratch.path().join("fake-bin");
    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
         sleep 0.08\n\
         echo '2 passed in 0.01s'\n",
    );
    let path_env = prepend_path(&bin_dir);

    // 4 worktrees x 64 agents = 256 concurrent `ztest` processes updating `stats.bin` via `MAP_SHARED`!
    let mut repos = Vec::new();
    for w in 0..4usize {
        let r = scratch.path().join(format!("py-wt-{w}"));
        init_git_repo(&r);
        fs::write(r.join("pyproject.toml"), format!("[project]\nname = 'w{w}'\n")).unwrap();
        fs::create_dir_all(r.join("tests")).unwrap();
        fs::write(r.join("tests/test_x.py"), format!("def test_x(): assert {w} >= 0\n")).unwrap();
        git_commit_all(&r, "init");
        repos.push(r);
    }

    let mut procs = Vec::with_capacity(256);
    for i in 0..256usize {
        let mut c = scratch.cmd();
        c.current_dir(&repos[i % 4])
            .env("PATH", &path_env)
            .env("ZTEST_MAX_CONCURRENT", "16")
            .args(["run", "pytest"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        procs.push(c.spawn().unwrap());
    }
    for p in procs {
        let o = p.wait_with_output().unwrap();
        assert!(o.status.success());
    }

    let st = scratch.cmd().args(["--stats", "--json"]).output().unwrap();
    assert!(st.status.success());
    let json = String::from_utf8_lossy(&st.stdout);
    let extract_u64 = |key: &str| -> u64 {
        let pat = format!("\"{key}\":");
        let after = &json[json.find(&pat).unwrap() + pat.len()..];
        let end = after.find([',', '}']).unwrap();
        after[..end].trim().parse().unwrap()
    };
    let runs_total = extract_u64("runs");
    let sf_followers = extract_u64("singleflight_coalesced");
    let explicit_runs = extract_u64("explicit_runs");
    assert_eq!(
        runs_total + sf_followers,
        256,
        "expected 0 lost runs across 256 concurrent agents (`MAP_SHARED` atomic fetch_add), got json={json}"
    );
    assert_eq!(explicit_runs, 256, "expected 256 explicit_runs, got json={json}");
    for w in 0..4usize {
        assert!(
            json.contains(&format!("\"project\":\"py-wt-{w}\"")),
            "expected project py-wt-{w} in breakdown: {json}"
        );
    }
}

#[test]
fn telemetry_rolls_up_linked_worktrees_splits_shim_vs_explicit_and_migrates_v3() {
    let scratch = TestScratchDir::new("telemetry-worktree-shim");

    // Seed a legacy 128-byte ZTSTATS3 file with enabled=1 and runs=5 to verify seamless upgrade.
    let v1_dir = scratch.cache_dir.join("v1");
    fs::create_dir_all(&v1_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&scratch.cache_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&v1_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut legacy = [0u8; 128];
    legacy[0..8].copy_from_slice(b"ZTSTATS3");
    legacy[8] = 1;
    legacy[16..24].copy_from_slice(&5u64.to_le_bytes());
    fs::write(v1_dir.join("stats.bin"), legacy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(v1_dir.join("stats.bin"), fs::Permissions::from_mode(0o600)).unwrap();
    }

    let main_repo = scratch.path().join("CanvasApp");
    init_git_repo(&main_repo);
    fs::write(main_repo.join("pyproject.toml"), "[project]\nname = 'canvas'\n").unwrap();
    fs::create_dir_all(main_repo.join("tests")).unwrap();
    fs::write(main_repo.join("tests/test_a.py"), "def test_a(): assert True\n").unwrap();
    git_commit_all(&main_repo, "init canvas");

    let wt_dir = scratch.path().join("worktrees").join("feat-lane-1");
    fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
    let wt_add = std::process::Command::new("git")
        .current_dir(&main_repo)
        .args(["worktree", "add", "-b", "feat-lane-1"])
        .arg(&wt_dir)
        .output()
        .unwrap();
    assert!(wt_add.status.success());

    let shim_dir = scratch.path().join("shims");
    let real_dir = scratch.path().join("real-bin");
    fs::create_dir_all(&shim_dir).unwrap();
    write_executable(&real_dir.join("pytest"), "#!/usr/bin/env bash\necho '10 passed in 0.02s'\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(common::ztest_bin(), shim_dir.join("pytest")).unwrap();
    #[cfg(windows)]
    fs::copy(common::ztest_bin(), shim_dir.join("pytest.exe")).unwrap();

    let path_env = format!(
        "{}:{}:{}",
        shim_dir.display(),
        real_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. Explicit `ztest run pytest` in `main_repo` (triggers ZTSTATS3 -> ZTSTATS4 upgrade!)
    let r1 = scratch
        .cmd()
        .current_dir(&main_repo)
        .env("PATH", &path_env)
        .args(["run", "pytest"])
        .output()
        .unwrap();
    assert!(r1.status.success());

    // 2. Automatic stand-in `pytest` inside linked worktree `feat-lane-1` (must roll up into `CanvasApp`!)
    let shim_bin =
        if cfg!(windows) { shim_dir.join("pytest.exe") } else { shim_dir.join("pytest") };
    let r2 = std::process::Command::new(&shim_bin)
        .current_dir(&wt_dir)
        .env("PATH", &path_env)
        .env("ZTEST_CACHE_DIR", &scratch.cache_dir)
        .env("TMPDIR", &scratch.tmp_dir)
        .env_remove("ZTEST_TELEMETRY")
        .env_remove("ZTEST_NO_STATS")
        .output()
        .unwrap();
    assert!(r2.status.success());

    let st = scratch.cmd().args(["--stats", "--json"]).output().unwrap();
    assert!(st.status.success());
    let json = String::from_utf8_lossy(&st.stdout);
    assert!(json.contains("\"runs\":7"), "5 legacy + 2 new runs expected: {json}");
    assert!(json.contains("\"explicit_runs\":1"), "expected 1 explicit run: {json}");
    assert!(json.contains("\"shim_runs\":1"), "expected 1 shim run: {json}");
    assert!(json.contains("\"runner\":\"pytest\",\"runs\":2"), "expected pytest=2: {json}");
    assert!(
        json.contains("\"project\":\"CanvasApp\",\"runs\":2,\"explicit_runs\":1,\"shim_runs\":1"),
        "expected linked worktree to roll up under CanvasApp with 1 explicit + 1 shim: {json}"
    );
}

#[test]
fn parallel_polyglot_check_and_sound_rust_workspace_external_crate_imports() {
    let scratch = TestScratchDir::new("parallel-check-and-rust-ws");

    // Part A: Parallel polyglot `ztest check` (`ruff` + `ty` + `oxlint` each sleeping 0.25s -> < 0.60s total!)
    let poly = scratch.path().join("poly");
    init_git_repo(&poly);
    fs::write(poly.join("pyproject.toml"), "[project]\nname = 'poly'\n").unwrap();
    fs::write(poly.join("app.py"), "def hi() -> int:\n    return 1\n").unwrap();
    fs::write(poly.join("package.json"), "{\"name\":\"poly\"}\n").unwrap();
    fs::write(poly.join("index.ts"), "export const x: number = 1;\n").unwrap();
    git_commit_all(&poly, "init poly");

    let bin_dir = scratch.path().join("fake-linters");
    let overlap_dir = scratch.path().join("linter-overlap");
    fs::create_dir_all(&overlap_dir).unwrap();
    let cur_l = overlap_dir.join("cur.txt");
    let max_l = overlap_dir.join("max.txt");
    fs::write(&cur_l, "0\n").unwrap();
    fs::write(&max_l, "0\n").unwrap();
    for tool in ["ruff", "ty", "oxlint"] {
        write_executable(
            &bin_dir.join(tool),
            &format!(
                "#!/usr/bin/env bash\n\
                 while ! mkdir '{lck}' 2>/dev/null; do sleep 0.005; done\n\
                 c=$(cat '{cur}')\n\
                 c=$((c + 1))\n\
                 echo \"$c\" > '{cur}'\n\
                 m=$(cat '{max}')\n\
                 if [ \"$c\" -gt \"$m\" ]; then echo \"$c\" > '{max}'; fi\n\
                 rmdir '{lck}'\n\
                 sleep 0.20\n\
                 while ! mkdir '{lck}' 2>/dev/null; do sleep 0.005; done\n\
                 c=$(cat '{cur}')\n\
                 echo $((c - 1)) > '{cur}'\n\
                 rmdir '{lck}'\n\
                 echo '0 issues'\n",
                cur = cur_l.display(),
                max = max_l.display(),
                lck = overlap_dir.join("l.lockdir").display(),
            ),
        );
    }
    let path_env = prepend_path(&bin_dir);

    let chk = scratch
        .cmd()
        .current_dir(&poly)
        .env("PATH", &path_env)
        .env("ZTEST_MAX_CONCURRENT", "8")
        .arg("check")
        .output()
        .unwrap();
    assert!(chk.status.success());
    let peak_linters: usize = fs::read_to_string(&max_l).unwrap().trim().parse().unwrap();
    assert_eq!(
        peak_linters, 3,
        "expected all 3 independent read-only checkers (`ruff`, `ty`, `oxlint`) to execute concurrently, peak={peak_linters}"
    );

    // Warm re-run hits all 3 cross-worktree stamps in < 50ms!
    let chk2 =
        scratch.cmd().current_dir(&poly).env("PATH", &path_env).arg("check").output().unwrap();
    assert!(chk2.status.success());
    assert!(
        String::from_utf8_lossy(&chk2.stdout)
            .contains("3 units verified from cross-worktree cache")
    );

    // Part B: Sound Rust workspace crate-name mapping (`use serde::...` does NOT spuriously link to root `src/lib.rs`!)
    let ws_repo = scratch.path().join("rust-ws");
    init_git_repo(&ws_repo);
    fs::write(
        ws_repo.join("Cargo.toml"),
        "[package]\nname = \"root-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\"]\n",
    )
    .unwrap();
    fs::create_dir_all(ws_repo.join("src")).unwrap();
    fs::write(ws_repo.join("src/lib.rs"), "pub fn root_fn() -> i32 { 1 }\n").unwrap();

    fs::create_dir_all(ws_repo.join("crates/alpha/src")).unwrap();
    fs::write(
        ws_repo.join("crates/alpha/Cargo.toml"),
        "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        ws_repo.join("crates/alpha/src/lib.rs"),
        "use root_app::root_fn;\npub fn a() -> i32 { root_fn() }\n",
    )
    .unwrap();

    fs::create_dir_all(ws_repo.join("crates/beta/src")).unwrap();
    fs::write(
        ws_repo.join("crates/beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // `beta` imports external `serde`, NOT `root_app`!
    fs::write(
        ws_repo.join("crates/beta/src/lib.rs"),
        "use serde::Serialize;\npub fn b() -> i32 { 2 }\n",
    )
    .unwrap();
    git_commit_all(&ws_repo, "init rust ws");

    let cargo_args_log = scratch.path().join("cargo-quick.args");
    write_executable(
        &bin_dir.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\n\
             echo \"$*\" > '{}'\n\
             echo 'running 1 test'\n\
             echo 'test it_works ... ok'\n\
             echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'\n",
            cargo_args_log.display()
        ),
    );
    // Ensure `cargo-nextest` isn't picked from system PATH so our fake `cargo` handles `cargo test`
    fs::write(ws_repo.join("src/lib.rs"), "pub fn root_fn() -> i32 { 2 }\n").unwrap();

    let isolated_path = format!("{}:/usr/bin:/bin", bin_dir.display());
    let q = scratch
        .cmd()
        .current_dir(&ws_repo)
        .env("PATH", &isolated_path)
        .arg("quick")
        .output()
        .unwrap();
    assert!(q.status.success());
    let logged = fs::read_to_string(&cargo_args_log).unwrap();
    assert!(
        logged.contains("-p alpha")
            && logged.contains("-p root-app")
            && !logged.contains("-p beta"),
        "expected `beta` (which only uses external `serde`) to be skipped! got args: {logged}"
    );
}

#[test]
fn v012_fleet_telemetry_upgrades_root_cause_dedup_nextest_scaffolding_scratch_clone_and_uv_shim() {
    let scratch = TestScratchDir::new("v012-fleet");
    assert!(scratch.cmd().args(["--stats", "enable"]).status().unwrap().success());
    let cache_dir = scratch.cache_dir.clone();
    let fake_bin = scratch.path().join("fake-bin");
    let shim_dir = scratch.path().join("shims");
    fs::create_dir_all(&fake_bin).unwrap();
    fs::create_dir_all(&shim_dir).unwrap();

    let zbin = ztest_bin();

    // 1. Automatic `uv` shim: non-test commands (`uv sync`, `uv run python ...`, `uv run -s ...`)
    //    must passthrough byte-for-byte with 0 stats runs, while `uv --directory . run -w pkg pytest`
    //    must distill AND record `shim_runs = 1` under `pytest`!
    let py_fixture = scratch.path().join("pytest_out.txt");
    let mut py_raw = String::from(
        "============================= test session starts ==============================\n",
    );
    py_raw.push_str("============================= FAILURES ==============================\n");
    for idx in 0..10 {
        py_raw.push_str(&format!(
            "_____________________ test_forbidden_token[{idx}] _____________________\n\
             tests/test_verify.py:412: in test_forbidden_token\n\
             \x20   run_verify(tar_path)\n\
             pkg/verify.py:1050: in run_verify\n\
             \x20   return raw.decode('utf-8')\n\
             E   AttributeError: 'str' object has no attribute 'decode'\n\
             pkg/verify.py:1050: AttributeError\n"
        ));
    }
    // Same file/line, DIFFERENT assertion value -> must NOT fold!
    py_raw.push_str(
        "_____________________ test_different_assertion _____________________\n\
         pkg/verify.py:1050: in run_verify\n\
         \x20   assert count == 99\n\
         E   AssertionError: assert 42 == 99\n\
         pkg/verify.py:1050: AssertionError\n",
    );
    // Same root cause WITH captured stdout -> must NOT fold!
    py_raw.push_str(
        "_____________________ test_with_captured_stdout _____________________\n\
         pkg/verify.py:1050: in run_verify\n\
         \x20   return raw.decode('utf-8')\n\
         E   AttributeError: 'str' object has no attribute 'decode'\n\
         pkg/verify.py:1050: AttributeError\n\
         --------------------------- Captured stdout call ---------------------------\n\
         USER_DIAG_PAYLOAD=777\n",
    );
    py_raw.push_str(
        "=========================== short test summary info ============================\n",
    );
    for idx in 0..10 {
        py_raw.push_str(&format!(
            "FAILED tests/test_verify.py::test_forbidden_token[{idx}] - AttributeError\n"
        ));
    }
    py_raw.push_str("FAILED tests/test_verify.py::test_different_assertion - AssertionError\n");
    py_raw.push_str("FAILED tests/test_verify.py::test_with_captured_stdout - AttributeError\n");
    py_raw.push_str(
        "!!!!!!!!!!!!!!!!!!!! Interrupted: stopping after 12 failures !!!!!!!!!!!!!!!!!!!!\n",
    );
    py_raw.push_str(
        "========================= 12 failed, 3 passed in 1.20s =========================\n",
    );
    fs::write(&py_fixture, &py_raw).unwrap();

    write_executable(
        &fake_bin.join("uv"),
        &format!(
            "#!/usr/bin/env bash\n\
             if [ \"$1\" = \"sync\" ]; then printf 'EXACT_UV_SYNC_BYTES\\n'; exit 0; fi\n\
             if [ \"$1\" = \"run\" ] && [ \"$2\" = \"python\" ]; then printf 'EXACT_UV_PY_SCRIPT\\n'; exit 0; fi\n\
             if [ \"$1\" = \"run\" ] && [ \"$2\" = \"-s\" ]; then printf 'EXACT_UV_PEP723\\n'; exit 0; fi\n\
             cat '{}'\n\
             exit 1\n",
            py_fixture.display()
        ),
    );
    std::os::unix::fs::symlink(&zbin, shim_dir.join("uv")).unwrap();
    std::os::unix::fs::symlink(&zbin, shim_dir.join("cargo-nextest")).unwrap();
    let path_env = format!("{}:{}", shim_dir.display(), prepend_path(&fake_bin));

    // Create `ZenGit` repo and clone it into a generic `.../scratch-w2/repo` folder!
    let origin_repo = scratch.path().join("ZenGit");
    init_git_repo(&origin_repo);
    fs::write(origin_repo.join("README.md"), "zengit\n").unwrap();
    git_commit_all(&origin_repo, "init");

    let worker_parent = scratch.path().join("zengit-w2r2-a1");
    fs::create_dir_all(&worker_parent).unwrap();
    let clone_status = std::process::Command::new("git")
        .args(["clone", "-q", origin_repo.to_str().unwrap(), "repo"])
        .current_dir(&worker_parent)
        .status()
        .unwrap();
    assert!(clone_status.success(), "git clone failed");
    let generic_clone_dir = worker_parent.join("repo");

    let run_shim = |bin: std::path::PathBuf, cwd: &std::path::Path, args: &[&str]| {
        std::process::Command::new(bin)
            .args(args)
            .current_dir(cwd)
            .env("PATH", &path_env)
            .env("ZTEST_CACHE_DIR", &cache_dir)
            .env("TMPDIR", &scratch.tmp_dir)
            .env_remove("ZTEST_PASSTHROUGH")
            .env_remove("ZTEST_RAW")
            .env_remove("ZTEST_BYPASS")
            .env_remove("ZTEST_SEEN_BINS")
            .env_remove("ZTEST_TELEMETRY")
            .env_remove("ZTEST_NO_STATS")
            .env_remove("CI")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    for (args, expected) in [
        (&["sync"][..], "EXACT_UV_SYNC_BYTES\n"),
        (&["run", "python", "train.py"][..], "EXACT_UV_PY_SCRIPT\n"),
        (&["run", "-s", "pep723.py"][..], "EXACT_UV_PEP723\n"),
    ] {
        let out = run_shim(shim_dir.join("uv"), &generic_clone_dir, args);
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }

    // Verify 0 telemetry runs recorded for non-test `uv` commands!
    let st0 = scratch.cmd().args(["--stats", "--json"]).output().unwrap();
    let st0_s = String::from_utf8_lossy(&st0.stdout);
    assert!(st0_s.contains("\"runs\":0"), "non-test uv commands must passthrough: {st0_s}");

    // Now run `uv --directory . run -w zstandard pytest -q` inside `generic_clone_dir`!
    let py_out = run_shim(
        shim_dir.join("uv"),
        &generic_clone_dir,
        &["--directory", ".", "run", "-w", "zstandard", "pytest", "-q"],
    );
    assert_eq!(py_out.status.code(), Some(1));
    let py_dist = String::from_utf8_lossy(&py_out.stdout);
    // Block 0 emitted once; blocks 1..9 folded to `[same failure as ...]`; distinct assertion & captured stdout preserved!
    assert_eq!(
        py_dist.matches("return raw.decode('utf-8')").count(),
        2,
        "expected exactly 2 full tracebacks (block 0 + captured-stdout block), got:\n{py_dist}"
    );
    assert_eq!(
        py_dist
            .matches(
                "[same failure as test_forbidden_token[0] -> pkg/verify.py:1050: AttributeError]"
            )
            .count(),
        9,
        "expected 9 deduplicated one-liners:\n{py_dist}"
    );
    assert!(
        py_dist.contains("assert 42 == 99"),
        "distinct assertion diff must be preserved:\n{py_dist}"
    );
    assert!(
        py_dist.contains("USER_DIAG_PAYLOAD=777"),
        "captured stdout block must be preserved:\n{py_dist}"
    );
    assert!(
        !py_dist.contains("Interrupted: stopping after"),
        "Interrupted banner should fold:\n{py_dist}"
    );
    for idx in 0..10 {
        assert!(
            py_dist.contains(&format!("FAILED tests/test_verify.py::test_forbidden_token[{idx}]"))
        );
    }

    // `ztest --verify` must pass 100% on the deduplicated pytest run!
    let ver1 = scratch.cmd().arg("--verify").output().unwrap();
    assert!(
        ver1.status.success(),
        "ztest --verify failed on pytest dedup: {}",
        String::from_utf8_lossy(&ver1.stderr)
    );

    // 2. `cargo nextest` empty-libtest `stdout ───` stripping + `RUST_BACKTRACE=1` + post-Summary recap folding,
    //    run from `origin_repo` (`ZenGit`) to prove `generic_clone_dir` (`repo`) merges into the same `ZenGit` slot!
    let nx_fixture = scratch.path().join("nextest_out.txt");
    fs::write(
        &nx_fixture,
        "    Starting 3 tests across 1 binary\n\
         \x20   FAIL [   0.004s] (1/3) zengit::bin cli::tests::empty_stdout_panic\n\
         \x20 stdout ───\n\
         \n\
         \x20   running 1 test\n\
         \x20   test cli::tests::empty_stdout_panic ... FAILED\n\
         \n\
         \x20   failures:\n\
         \n\
         \x20   failures:\n\
         \x20       cli::tests::empty_stdout_panic\n\
         \n\
         \x20   test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s\n\
         \x20 stderr ───\n\
         \n\
         \x20   thread 'cli::tests::empty_stdout_panic' panicked at src/cli.rs:88:9:\n\
         \x20   assertion `left == right` failed\n\
         \x20   note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\
         \x20 Cancelling due to test failure: 1 test still running\n\
         \x20   FAIL [   0.005s] (2/3) zengit::bin cli::tests::real_user_stdout\n\
         \x20 stdout ───\n\
         \x20   USER_PRINTLN_KEEP_ME=1\n\
         \x20   running 1 test\n\
         \x20   test cli::tests::real_user_stdout ... FAILED\n\
         \x20 stderr ───\n\
         \x20   thread 'cli::tests::real_user_stdout' panicked at src/cli.rs:99:5:\n\
         \x20   boom\n\
         ────────────\n\
         \x20    Summary [   0.010s] 2/3 tests run: 0 passed, 2 failed, 0 skipped\n\
         \x20       FAIL [   0.004s] (1/3) zengit::bin cli::tests::empty_stdout_panic\n\
         \x20       FAIL [   0.005s] (2/3) zengit::bin cli::tests::real_user_stdout\n\
         warning: 1/3 test was not run due to test failure (run with --no-fail-fast to run all tests, or run with --max-fail)\n\
         error: test run failed\n",
    )
    .unwrap();
    write_executable(
        &fake_bin.join("cargo-nextest"),
        &format!("#!/usr/bin/env bash\ncat '{}'\nexit 100\n", nx_fixture.display()),
    );

    let nx_out = run_shim(shim_dir.join("cargo-nextest"), &origin_repo, &["nextest", "run"]);
    assert_eq!(nx_out.status.code(), Some(100));
    let nx_dist = String::from_utf8_lossy(&nx_out.stdout);
    assert!(
        !nx_dist.contains("running 1 test\n    test cli::tests::empty_stdout_panic"),
        "empty libtest stdout must fold:\n{nx_dist}"
    );
    assert!(
        nx_dist.contains("USER_PRINTLN_KEEP_ME=1"),
        "real user stdout must be preserved:\n{nx_dist}"
    );
    assert!(!nx_dist.contains("RUST_BACKTRACE=1"), "RUST_BACKTRACE hint must fold:\n{nx_dist}");
    assert!(
        !nx_dist.contains("Cancelling due to test failure"),
        "Cancelling notice must fold:\n{nx_dist}"
    );
    assert!(
        !nx_dist.contains("not run due to test failure"),
        "post-Summary warning must fold:\n{nx_dist}"
    );
    assert!(
        !nx_dist.contains("error: test run failed"),
        "post-Summary error footer must fold:\n{nx_dist}"
    );
    assert_eq!(
        nx_dist.matches("cli::tests::empty_stdout_panic").count(),
        2,
        "expected 1 FAIL header + 1 panic thread line (no post-Summary duplicate FAIL):\n{nx_dist}"
    );

    let ver2 = scratch.cmd().arg("--verify").output().unwrap();
    assert!(
        ver2.status.success(),
        "ztest --verify failed on nextest: {}",
        String::from_utf8_lossy(&ver2.stderr)
    );

    // Verify `generic_clone_dir` (`.../zengit-w2r2-a1/repo`) and `origin_repo` (`.../ZenGit`) rolled into ONE `"ZenGit"` project!
    let st_final = scratch.cmd().args(["--stats", "--json"]).output().unwrap();
    let st_json = String::from_utf8_lossy(&st_final.stdout);
    assert!(
        st_json.contains("\"project\":\"ZenGit\",\"runs\":2,\"explicit_runs\":0,\"shim_runs\":2"),
        "expected scratch clone `repo` + `ZenGit` to merge into 1 `ZenGit` entry with 2 shim runs: {st_json}"
    );
    assert!(
        !st_json.contains("\"project\":\"repo\""),
        "generic `repo` label must never leak: {st_json}"
    );
}

#[test]
fn round1_wrapper_singleflight_quick_failed_and_check_soundness() {
    let scratch = TestScratchDir::new("r1-soundness");
    let zbin = ztest_bin();

    // 1. Cross-build copied-shim recursion immunity + backup tool precedence + uninstall restore!
    let dir_a = scratch.path().join("bin-a");
    let dir_b = scratch.path().join("bin-b");
    let dir_sys = scratch.path().join("bin-sys");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&dir_sys).unwrap();

    // Copy ztest to two distinct inodes via atomic stage+rename so multi-threaded `cargo test`
    // siblings calling `fork()` never inherit a writable FD on the target path (`ETXTBSY`)!
    let zcopy_a = dir_a.join("ztest-copy-a");
    let zcopy_b = dir_b.join("pytest");
    let zstage_a = dir_a.join(".ztest-copy-a.stage");
    let zstage_b = dir_b.join(".pytest.stage");
    fs::copy(&zbin, &zstage_a).unwrap();
    fs::copy(&zbin, &zstage_b).unwrap();
    fs::rename(&zstage_a, &zcopy_a).unwrap();
    fs::rename(&zstage_b, &zcopy_b).unwrap();

    // User had a custom `pytest` in `dir_a` backed up by `--shims`, while `dir_sys` has an older system `pytest`
    write_executable(
        &dir_a.join("pytest.bak-pre-ztest"),
        "#!/usr/bin/env bash\nif [ \"$1\" = \"--version\" ]; then echo 'USER_PYTEST_9'; exit 0; fi\necho '1 passed in 0.01s'\n",
    );
    std::os::unix::fs::symlink(&zcopy_a, dir_a.join("pytest")).unwrap();
    write_executable(
        &dir_sys.join("pytest"),
        "#!/usr/bin/env bash\necho 'WRONG_SYSTEM_PYTEST_6'\nexit 1\n",
    );

    let path_ab = format!(
        "{}:{}:{}:{}",
        dir_a.display(),
        dir_b.display(),
        dir_sys.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut ver_cmd = std::process::Command::new(dir_a.join("pytest"));
    ver_cmd
        .arg("--version")
        .env("PATH", &path_ab)
        .env("ZTEST_CACHE_DIR", &scratch.cache_dir)
        .env_remove("ZTEST_SEEN_BINS");
    let ver_out = loop {
        match ver_cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => break other.unwrap(),
        }
    };
    assert!(ver_out.status.success(), "copied ztest shims must not loop: {:?}", ver_out);
    assert_eq!(String::from_utf8_lossy(&ver_out.stdout).trim(), "USER_PYTEST_9");

    // `uninstall-wrappers` must restore `pytest.bak-pre-ztest` back to `pytest`!
    let uninst = scratch
        .cmd()
        .args(["uninstall-wrappers", "--dir", dir_a.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(uninst.status.success());
    assert!(dir_a.join("pytest").is_file() && !dir_a.join("pytest.bak-pre-ztest").exists());

    // 2. `ztest quick`: dirty README must not mask committed breakage (`Q1`), and `tsconfig.json` `paths` must resolve (`Q3`)!
    let ts_repo = scratch.path().join("ts-monorepo");
    init_git_repo(&ts_repo);
    fs::create_dir_all(ts_repo.join("packages/core/src")).unwrap();
    fs::create_dir_all(ts_repo.join("packages/app/tests")).unwrap();
    fs::write(
        ts_repo.join("package.json"),
        "{\"name\":\"root\",\"devDependencies\":{\"vitest\":\"1.0.0\"}}\n",
    )
    .unwrap();
    fs::write(
        ts_repo.join("tsconfig.json"),
        "{\"compilerOptions\":{\"baseUrl\":\".\",\"paths\":{\"@acme/core/*\":[\"packages/core/src/*\"]}}}\n",
    )
    .unwrap();
    fs::write(
        ts_repo.join("packages/core/src/math.ts"),
        "export const add = (a: number, b: number) => a + b;\n",
    )
    .unwrap();
    fs::write(
        ts_repo.join("packages/app/tests/app.test.ts"),
        "import { add } from '@acme/core/math';\n",
    )
    .unwrap();
    git_commit_all(&ts_repo, "initial clean ts repo");

    // Commit a breaking edit to `packages/core/src/math.ts`, then dirty ONLY `README.md`!
    fs::write(ts_repo.join("packages/core/src/math.ts"), "export const add = () => 999;\n")
        .unwrap();
    git_commit_all(&ts_repo, "break core math");
    fs::write(ts_repo.join("README.md"), "docs edit\n").unwrap();

    let fake_vitest_dir = scratch.path().join("fake-vitest");
    let vitest_args_log = scratch.path().join("vitest_args.txt");
    write_executable(
        &fake_vitest_dir.join("vitest"),
        &format!(
            "#!/usr/bin/env bash\necho \"$*\" > '{}'\necho ' Test Files  1 failed (1)'\nexit 1\n",
            vitest_args_log.display()
        ),
    );
    let q_out = scratch
        .cmd()
        .current_dir(&ts_repo)
        .env("PATH", prepend_path(&fake_vitest_dir))
        .arg("quick")
        .output()
        .unwrap();
    assert_eq!(
        q_out.status.code(),
        Some(1),
        "quick must catch committed @acme/core edit even with dirty README: {}",
        String::from_utf8_lossy(&q_out.stdout)
    );
    let v_args = fs::read_to_string(&vitest_args_log).unwrap_or_default();
    assert!(
        v_args.contains("app.test.ts"),
        "expected app.test.ts via tsconfig paths, got: {v_args}"
    );

    // 3. `ztest failed`: when a recorded Go test is renamed so `-run ^TestOld$` runs 0 tests,
    //    `ztest failed` must NOT report green — it must re-run the suite and catch `TestNew`!
    let go_repo = scratch.path().join("go-rename");
    init_git_repo(&go_repo);
    fs::write(go_repo.join("go.mod"), "module example.com/gorename\n\ngo 1.22\n").unwrap();
    fs::write(go_repo.join("calc_test.go"), "package gorename\n").unwrap();
    git_commit_all(&go_repo, "init go");

    let fake_go_dir = scratch.path().join("fake-go");
    let go_phase = scratch.path().join("go_phase.txt");
    fs::write(&go_phase, "fail_old").unwrap();
    write_executable(
        &fake_go_dir.join("go"),
        &format!(
            "#!/usr/bin/env bash\n\
             phase=$(cat '{}')\n\
             if [ \"$phase\" = \"fail_old\" ]; then\n\
               printf '=== RUN   TestOld\\n    calc_test.go:8: broken\\n--- FAIL: TestOld (0.00s)\\nFAIL\\nFAIL\\texample.com/gorename\\t0.01s\\n'\n\
               exit 1\n\
             fi\n\
             if [[ \"$*\" == *\"-run\"* ]] && [[ \"$*\" == *\"TestOld\"* ]]; then\n\
               printf 'testing: warning: no tests to run\\nPASS\\nok  \\texample.com/gorename\\t0.002s [no tests to run]\\n'\n\
               exit 0\n\
             fi\n\
             printf '=== RUN   TestNew\\n    calc_test.go:8: still broken after rename\\n--- FAIL: TestNew (0.00s)\\nFAIL\\nFAIL\\texample.com/gorename\\t0.01s\\n'\n\
             exit 1\n",
            go_phase.display()
        ),
    );
    let go_path = prepend_path(&fake_go_dir);
    let g1 =
        scratch.cmd().current_dir(&go_repo).env("PATH", &go_path).arg("test").output().unwrap();
    assert_eq!(g1.status.code(), Some(1));

    fs::write(&go_phase, "renamed").unwrap();
    let g2 =
        scratch.cmd().current_dir(&go_repo).env("PATH", &go_path).arg("failed").output().unwrap();
    assert_eq!(
        g2.status.code(),
        Some(1),
        "renamed Go test matching 0 tests must fall back to full suite and fail on TestNew: {}",
        String::from_utf8_lossy(&g2.stdout)
    );
}

#[test]
fn round2_cpu_headroom_oxlint_dedup_ruff_fix_and_cli_parity() {
    let scratch = TestScratchDir::new("r2-cpu-parity");
    let zbin = ztest_bin();
    let fake_bin = scratch.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();

    // 1. `oxlint` multi-file warning deduplication + `ztest --verify` on pure-warning log
    let mut oxlint_script = String::from("#!/usr/bin/env bash\n");
    for i in 1..=50 {
        oxlint_script.push_str(&format!(
            "printf 'src/client/mod_{i}.ts:{i}:12: warning unicorn(no-useless-spread): Using a spread operator here creates a new array unnecessarily.\\n'\n"
        ));
    }
    for i in 1..=30 {
        oxlint_script.push_str(&format!(
            "printf 'src/server/host_{i}.ts:{i}:8: warning typescript(unbound-method): Avoid referencing unbound methods.\\n'\n"
        ));
    }
    oxlint_script.push_str("exit 0\n");
    write_executable(&fake_bin.join("oxlint"), &oxlint_script);

    // 2. `ruff check --fix` reporting `(3 fixed)` + never coalesced away by singleflight
    let ruff_count = scratch.path().join("ruff_runs.txt");
    fs::write(&ruff_count, "0").unwrap();
    write_executable(
        &fake_bin.join("ruff"),
        &format!(
            "#!/usr/bin/env bash\n\
             c=$(cat '{}'); echo $((c + 1)) > '{}'\n\
             printf 'Found 3 errors (3 fixed, 0 remaining).\\n'\n\
             exit 0\n",
            ruff_count.display(),
            ruff_count.display()
        ),
    );

    // 3. `cargo-nextest` shim with `--no-capture` must passthrough raw uncaptured output!
    let shim_dir = scratch.path().join("shims");
    fs::create_dir_all(&shim_dir).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&zbin, shim_dir.join("cargo-nextest")).unwrap();
    write_executable(
        &fake_bin.join("cargo-nextest"),
        "#!/usr/bin/env bash\n\
         printf 'warning: ignoring --test-threads because --no-capture is specified\\nLIVE_UNCAPTURED_STDOUT_LINE\\n'\n\
         exit 0\n",
    );

    // 4. `uv run --module=unittest` classification parity
    write_executable(
        &fake_bin.join("uv"),
        "#!/usr/bin/env bash\n\
         printf '...\\n----------------------------------------------------------------------\\nRan 3 tests in 0.001s\\n\\nOK\\n'\n\
         exit 0\n",
    );

    let combined_path = format!(
        "{}:{}:{}",
        shim_dir.display(),
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let ox_out =
        scratch.cmd().env("PATH", &combined_path).args(["run", "oxlint", "src"]).output().unwrap();
    assert!(ox_out.status.success());
    let ox_stdout = String::from_utf8_lossy(&ox_out.stdout);
    assert!(
        ox_stdout.contains("[deduped 80 warnings -> 2]")
            && ox_stdout.contains("[x50] warning unicorn"),
        "expected cross-file oxlint warning deduplication, got: {ox_stdout}"
    );
    let ox_log_raw = scratch.cmd().args(["log", "latest", "--path"]).output().unwrap();
    let ox_log_path = String::from_utf8_lossy(&ox_log_raw.stdout).trim().to_string();
    let ox_ver = scratch.cmd().args(["--verify", &ox_log_path]).output().unwrap();
    assert!(
        ox_ver.status.success(),
        "ztest --verify must accept warning-only oxlint log: {}",
        String::from_utf8_lossy(&ox_ver.stderr)
    );

    let rf1 = scratch
        .cmd()
        .env("PATH", &combined_path)
        .args(["run", "ruff", "check", "--fix", "foo.py"])
        .output()
        .unwrap();
    let rf2 = scratch
        .cmd()
        .env("PATH", &combined_path)
        .args(["run", "ruff", "check", "--fix", "foo.py"])
        .output()
        .unwrap();
    assert!(rf1.status.success() && rf2.status.success());
    let rf_stdout = String::from_utf8_lossy(&rf1.stdout);
    assert!(
        rf_stdout.contains("(3 fixed)"),
        "expected `(3 fixed)` note in PASS ruff summary, got: {rf_stdout}"
    );
    assert_eq!(
        fs::read_to_string(&ruff_count).unwrap().trim(),
        "2",
        "fast linter / --fix runs must never skip execution"
    );
    let rf_log_raw = scratch.cmd().args(["log", "latest", "--path"]).output().unwrap();
    let rf_log_path = String::from_utf8_lossy(&rf_log_raw.stdout).trim().to_string();
    let rf_ver = scratch.cmd().args(["--verify", &rf_log_path]).output().unwrap();
    assert!(
        rf_ver.status.success(),
        "ztest --verify must recognize `Found 3 errors (3 fixed, 0 remaining).` as exit 0: {}",
        String::from_utf8_lossy(&rf_ver.stderr)
    );

    let nx_out = std::process::Command::new(shim_dir.join("cargo-nextest"))
        .env("PATH", &combined_path)
        .env("ZTEST_CACHE_DIR", &scratch.cache_dir)
        .args(["nextest", "run", "--no-capture"])
        .output()
        .unwrap();
    assert!(nx_out.status.success());
    let nx_stdout = String::from_utf8_lossy(&nx_out.stdout);
    assert!(
        nx_stdout.contains("LIVE_UNCAPTURED_STDOUT_LINE"),
        "`cargo-nextest nextest run --no-capture` must passthrough raw stdout, got: {nx_stdout}"
    );

    let uv_out = scratch
        .cmd()
        .env("PATH", &combined_path)
        .args(["run", "uv", "run", "--module=unittest"])
        .output()
        .unwrap();
    assert!(uv_out.status.success());
    let uv_stdout = String::from_utf8_lossy(&uv_out.stdout);
    assert!(
        uv_stdout.contains("PASS") && uv_stdout.contains("3 passed"),
        "expected `uv run --module=unittest` to distill cleanly, got: {uv_stdout}"
    );

    // 5. Warm `ztest check` caches `rustc -vV` with ZERO subprocess spawns until toolchain changes!
    let rust_repo = scratch.path().join("rust-warm-check");
    init_git_repo(&rust_repo);
    fs::write(
        rust_repo.join("Cargo.toml"),
        "[package]\nname = \"warmchk\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(rust_repo.join("src")).unwrap();
    fs::write(rust_repo.join("src/lib.rs"), "pub fn ok() -> usize { 42 }\n").unwrap();
    fs::write(rust_repo.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.85.0\"\n")
        .unwrap();
    git_commit_all(&rust_repo, "init rust");

    let rustc_calls = scratch.path().join("rustc_vv_calls.txt");
    fs::write(&rustc_calls, "0").unwrap();
    let fake_rust_bin = scratch.path().join("fake-rust-bin");
    fs::create_dir_all(&fake_rust_bin).unwrap();
    let fake_rustc = fake_rust_bin.join("rustc");
    write_executable(
        &fake_rustc,
        &format!(
            "#!/usr/bin/env bash\n\
             c=$(cat '{}'); echo $((c + 1)) > '{}'\n\
             cat rust-toolchain.toml 2>/dev/null || echo 'rustc 1.85.0'\n",
            rustc_calls.display(),
            rustc_calls.display()
        ),
    );
    write_executable(
        &fake_rust_bin.join("cargo"),
        "#!/usr/bin/env bash\nprintf '    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.01s\\n'\nexit 0\n",
    );
    let rust_only_path = format!("{}:/usr/bin:/bin", fake_rust_bin.display());

    let c1 = scratch
        .cmd()
        .current_dir(&rust_repo)
        .env("PATH", &rust_only_path)
        .env("RUSTC", &fake_rustc)
        .arg("check")
        .output()
        .unwrap();
    assert!(c1.status.success(), "cold check failed: {}", String::from_utf8_lossy(&c1.stderr));
    assert_eq!(fs::read_to_string(&rustc_calls).unwrap().trim(), "1");

    let c2 = scratch
        .cmd()
        .current_dir(&rust_repo)
        .env("PATH", &rust_only_path)
        .env("RUSTC", &fake_rustc)
        .arg("check")
        .output()
        .unwrap();
    assert!(c2.status.success());
    assert!(String::from_utf8_lossy(&c2.stdout).contains("verified from cross-worktree cache"));
    assert_eq!(
        fs::read_to_string(&rustc_calls).unwrap().trim(),
        "1",
        "warm `ztest check` must NOT spawn `rustc -vV` subprocesses!"
    );

    // Editing `rust-toolchain.toml` must immediately re-probe `rustc -vV` and invalidate check cache!
    fs::write(rust_repo.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.86.0\"\n")
        .unwrap();
    let c3 = scratch
        .cmd()
        .current_dir(&rust_repo)
        .env("PATH", &rust_only_path)
        .env("RUSTC", &fake_rustc)
        .arg("check")
        .output()
        .unwrap();
    assert!(c3.status.success());
    assert_eq!(
        fs::read_to_string(&rustc_calls).unwrap().trim(),
        "2",
        "editing `rust-toolchain.toml` must invalidate cached `rustc -vV` stamp!"
    );
}
