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
    assert_eq!(
        runs_total + sf_followers,
        256,
        "expected 0 lost runs across 256 concurrent agents (`MAP_SHARED` atomic fetch_add), got json={json}"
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
