#![cfg(unix)]
mod common;

use std::{
    fs,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use common::{TestScratchDir, git_commit_all, init_git_repo, prepend_path, write_executable};

#[test]
fn sixteen_parallel_agents_coalesce_via_ztestflt_and_invalidate_on_one_byte_edit() {
    let sc = TestScratchDir::new("singleflight-16");
    let repo = sc.path().join("repo");
    let bin_dir = sc.path().join("bins");
    let hits_log = sc.path().join("leader_executions.log");

    init_git_repo(&repo);
    fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n")
        .unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    git_commit_all(&repo, "init");

    // Fixture `cargo` records every actual execution atomically and sleeps 220ms so all 16 agents
    // arrive inside the singleflight window!
    write_executable(
        &bin_dir.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\n\
echo \"exec-$$\" >> \"{}\"\n\
sleep 0.22\n\
cat src/lib.rs >/dev/null\n\
echo 'test tests::it_works ... ok'\n\
echo 'test result: ok. 64 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.22s'\n\
exit 0\n",
            hits_log.display()
        ),
    );

    let path_env = prepend_path(&bin_dir);
    let barrier = Arc::new(Barrier::new(16));
    let mut handles = Vec::with_capacity(16);

    for _ in 0..16 {
        let b = Arc::clone(&barrier);
        let cache_dir = sc.cache_dir.clone();
        let tmp_dir = sc.tmp_dir.clone();
        let repo_dir = repo.clone();
        let p_env = path_env.clone();
        handles.push(thread::spawn(move || {
            b.wait();
            std::process::Command::new(common::ztest_bin())
                .args(["run", "cargo", "test"])
                .current_dir(&repo_dir)
                .env("PATH", &p_env)
                .env("ZTEST_CACHE_DIR", &cache_dir)
                .env("TMPDIR", &tmp_dir)
                .output()
                .unwrap()
        }));
    }

    let mut outputs = Vec::with_capacity(16);
    for h in handles {
        outputs.push(h.join().unwrap());
    }

    for (idx, out) in outputs.iter().enumerate() {
        assert_eq!(out.status.code(), Some(0), "agent {idx} failed");
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(s.contains("PASS cargo test: 64 passed"), "agent {idx} bad output: {s}");
    }

    let exec_count = fs::read_to_string(&hits_log).unwrap().lines().count();
    // Under Herlihy-Wing 2-lane coalescing: Slot A runs leader #1, contended waiters batch behind
    // leader #2 at most — so 16 concurrent agents trigger <= 2 executions instead of 16!
    assert!(
        (1..=2).contains(&exec_count),
        "expected 1..=2 coalesced executions across 16 parallel agents, got {exec_count}"
    );

    // Now edit 1 byte in `src/lib.rs` and immediately run `ztest run cargo test`:
    // worktree stamp MUST invalidate any flight payload and trigger a fresh execution!
    thread::sleep(Duration::from_millis(10));
    fs::write(repo.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b + 0 }\n")
        .unwrap();

    let post_edit = sc
        .cmd()
        .args(["run", "cargo", "test"])
        .current_dir(&repo)
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert!(post_edit.status.success());
    let new_exec_count = fs::read_to_string(&hits_log).unwrap().lines().count();
    assert_eq!(
        new_exec_count,
        exec_count + 1,
        "1-byte worktree edit must immediately invalidate singleflight and run fresh!"
    );
}
