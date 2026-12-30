#![cfg(unix)]
mod common;

use common::{TestScratchDir, git_commit_all, init_git_repo, prepend_path, write_executable};
use std::{fs, process::Command};

#[test]
fn affected_selection_cofailure_priority_failed_rerun_and_cross_worktree_check() {
    let sc = TestScratchDir::new("worktree-select");
    let repo_a = sc.path().join("repo-a");
    let repo_b = sc.path().join("repo-b");
    let bin_dir = sc.path().join("bins");

    init_git_repo(&repo_a);
    fs::write(repo_a.join("pyproject.toml"), "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n")
        .unwrap();
    fs::create_dir_all(repo_a.join("pkg")).unwrap();
    fs::create_dir_all(repo_a.join("tests")).unwrap();

    fs::write(repo_a.join("pkg/__init__.py"), "").unwrap();
    fs::write(repo_a.join("pkg/core.py"), "def scale(x: int) -> int:\n    return x * 2\n").unwrap();
    fs::write(
        repo_a.join("pkg/billing.py"),
        "from pkg.core import scale\n\ndef invoice_total(x: int) -> int:\n    return scale(x) + 10\n",
    )
    .unwrap();
    fs::write(repo_a.join("pkg/unrelated.py"), "def ping() -> str:\n    return 'pong'\n").unwrap();

    fs::write(
        repo_a.join("tests/test_alpha.py"),
        "from pkg.billing import invoice_total\n\ndef test_alpha():\n    assert invoice_total(5) == 20\n",
    )
    .unwrap();
    fs::write(
        repo_a.join("tests/test_zed_hot.py"),
        "from pkg.billing import invoice_total\n\ndef test_zed_hot():\n    assert invoice_total(3) == 16\n",
    )
    .unwrap();
    fs::write(
        repo_a.join("tests/test_unrelated.py"),
        "from pkg.unrelated import ping\n\ndef test_unrelated():\n    assert ping() == 'pong'\n",
    )
    .unwrap();
    git_commit_all(&repo_a, "initial polyglot python repo");

    // Fixture `pytest`, `ruff`, and `ty` binaries that log exact arguments so we can assert
    // selection, co-failure ordering, `ztest failed` node IDs, and 0-relint cross-worktree cache hits!
    let log_dir = sc.path().join("invocations");
    fs::create_dir_all(&log_dir).unwrap();

    write_executable(
        &bin_dir.join("pytest"),
        &format!(
            "#!/usr/bin/env bash\n\
echo \"$*\" >> \"{}/pytest.log\"\n\
if [[ \"${{FAIL_ZED:-0}}\" == \"1\" ]] && [[ \"$*\" == *\"test_zed_hot\"* ]]; then\n\
  cat <<'EOF'\n\
=== test session starts ===\n\
=== FAILURES ===\n\
___ test_zed_hot ___\n\
tests/test_zed_hot.py:4: in test_zed_hot\n\
    assert invoice_total(3) == 16\n\
E   AssertionError: assert 999 == 16\n\
=== short test summary info ===\n\
FAILED tests/test_zed_hot.py::test_zed_hot - AssertionError: assert 999 == 16\n\
=== 1 failed, 1 passed in 0.05s ===\n\
EOF\n\
  exit 1\n\
fi\n\
echo '=== 2 passed in 0.03s ==='\n\
exit 0\n",
            log_dir.display()
        ),
    );

    write_executable(
        &bin_dir.join("ruff"),
        &format!(
            "#!/usr/bin/env bash\n\
echo \"$*\" >> \"{}/ruff.log\"\n\
echo 'All checks passed!'\n\
exit 0\n",
            log_dir.display()
        ),
    );
    write_executable(
        &bin_dir.join("ty"),
        &format!(
            "#!/usr/bin/env bash\n\
echo \"$*\" >> \"{}/ty.log\"\n\
echo 'All checks passed!'\n\
exit 0\n",
            log_dir.display()
        ),
    );

    let path_env = prepend_path(&bin_dir);

    // 1. Clean working tree -> `ztest quick` returns immediately without spawning `pytest`
    let clean_out =
        sc.cmd().arg("quick").current_dir(&repo_a).env("PATH", &path_env).output().unwrap();
    assert!(clean_out.status.success());
    assert!(!log_dir.join("pytest.log").exists(), "clean tree should skip runner");

    // 2. Edit `pkg/core.py` (imported by `pkg/billing.py` -> imported by `test_alpha.py` & `test_zed_hot.py`,
    // NOT by `test_unrelated.py`!). Fail `test_zed_hot.py` twice to build co-failure score!
    fs::write(
        repo_a.join("pkg/core.py"),
        "def scale(x: int) -> int:\n    return x * 2  # touched\n",
    )
    .unwrap();

    for _ in 0..2 {
        let fail_run = sc
            .cmd()
            .arg("quick")
            .current_dir(&repo_a)
            .env("PATH", &path_env)
            .env("FAIL_ZED", "1")
            .output()
            .unwrap();
        assert_eq!(fail_run.status.code(), Some(1));
    }

    // 3. Now run `ztest quick` again:
    // - `tests/test_unrelated.py` MUST NOT be passed!
    // - `tests/test_zed_hot.py` MUST be ordered BEFORE `tests/test_alpha.py` (despite `alpha` < `zed`
    //   alphabetically!) because `ZTCOFAIL` recorded `test_zed_hot.py` co-failing with `pkg/core.py`!
    let ranked_run =
        sc.cmd().arg("quick").current_dir(&repo_a).env("PATH", &path_env).output().unwrap();
    assert!(ranked_run.status.success());

    let pytest_calls = fs::read_to_string(log_dir.join("pytest.log")).unwrap();
    let last_call = pytest_calls.lines().last().unwrap();
    assert!(
        !last_call.contains("test_unrelated.py"),
        "unrelated test should be pruned by ZTESTIDX1: {last_call}"
    );
    assert_eq!(
        last_call, "tests/test_zed_hot.py tests/test_alpha.py",
        "co-failure ledger should rank test_zed_hot.py ahead of alphabetical test_alpha.py!"
    );

    // 4. Trigger one failure, then run `ztest failed` -> must invoke exact node ID `tests/test_zed_hot.py::test_zed_hot`!
    let _ = sc
        .cmd()
        .arg("quick")
        .current_dir(&repo_a)
        .env("PATH", &path_env)
        .env("FAIL_ZED", "1")
        .output()
        .unwrap();
    let rerun_failed =
        sc.cmd().arg("failed").current_dir(&repo_a).env("PATH", &path_env).output().unwrap();
    assert!(rerun_failed.status.success());
    let calls_after_failed = fs::read_to_string(log_dir.join("pytest.log")).unwrap();
    assert_eq!(
        calls_after_failed.lines().last().unwrap(),
        "tests/test_zed_hot.py::test_zed_hot",
        "`ztest failed` must pass exact failing pytest node ID"
    );

    // 5. Commit in Worktree A, run `ztest check` (populates shared `<common_id>.ztchk`),
    // then create linked `git worktree add ../repo-b` and verify ZERO re-lints in Worktree B!
    git_commit_all(&repo_a, "stabilize core");
    let chk_a = sc.cmd().arg("check").current_dir(&repo_a).env("PATH", &path_env).output().unwrap();
    assert!(chk_a.status.success());
    assert_eq!(fs::read_to_string(log_dir.join("ruff.log")).unwrap().lines().count(), 1);
    assert_eq!(fs::read_to_string(log_dir.join("ty.log")).unwrap().lines().count(), 1);

    let wt_status = Command::new("git")
        .args(["worktree", "add", "-b", "feat-wt", repo_b.to_str().unwrap()])
        .current_dir(&repo_a)
        .status()
        .unwrap();
    assert!(wt_status.success());

    // Run `ztest check` inside brand-new `repo_b` worktree -> 100% cache hit, 0 ruff/ty calls!
    let chk_b = sc.cmd().arg("check").current_dir(&repo_b).env("PATH", &path_env).output().unwrap();
    assert!(chk_b.status.success());
    let chk_b_stdout = String::from_utf8_lossy(&chk_b.stdout);
    assert!(
        chk_b_stdout.contains("verified from cross-worktree cache"),
        "expected cross-worktree cache hit in repo_b, got: {chk_b_stdout}"
    );
    assert_eq!(
        fs::read_to_string(log_dir.join("ruff.log")).unwrap().lines().count(),
        1,
        "ruff must NOT re-run in fresh worktree when all blobs match ZTESTCHK"
    );
    assert_eq!(
        fs::read_to_string(log_dir.join("ty.log")).unwrap().lines().count(),
        1,
        "ty must NOT re-run in fresh worktree when all blobs match ZTESTCHK"
    );

    // Now edit ONLY `pkg/unrelated.py` in `repo_b`:
    // - `ruff` checks ONLY `pkg/unrelated.py` (1 file, not 7!)
    // - `ty` checks ONLY `pkg/unrelated.py` + its importer `tests/test_unrelated.py` (2 files, not 7!)
    fs::write(repo_b.join("pkg/unrelated.py"), "def ping() -> str:\n    return 'pong-v2'\n")
        .unwrap();
    let chk_b_inc =
        sc.cmd().arg("check").current_dir(&repo_b).env("PATH", &path_env).output().unwrap();
    assert!(chk_b_inc.status.success());
    let ruff_last =
        fs::read_to_string(log_dir.join("ruff.log")).unwrap().lines().last().unwrap().to_string();
    assert_eq!(ruff_last, "check pkg/unrelated.py");

    let ty_last =
        fs::read_to_string(log_dir.join("ty.log")).unwrap().lines().last().unwrap().to_string();
    assert!(ty_last.contains("pkg/unrelated.py") && ty_last.contains("tests/test_unrelated.py"));
    assert!(!ty_last.contains("pkg/billing.py") && !ty_last.contains("tests/test_alpha.py"));
}
