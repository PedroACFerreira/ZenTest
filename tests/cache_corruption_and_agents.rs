mod common;

use common::{
    TestScratchDir, git_commit_all, init_git_repo, prepend_path, write_executable, ztest_bin,
};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

#[test]
fn corrupted_cache_files_and_bad_permissions_recover_without_panicking() {
    let sc = TestScratchDir::new("corrupt-cache");
    let repo = sc.path().join("repo");
    let bin_dir = sc.path().join("bins");

    init_git_repo(&repo);
    fs::write(repo.join("pyproject.toml"), "[project]\nname = \"c\"\nversion = \"0.1.0\"\n")
        .unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();
    fs::write(repo.join("tests/test_ok.py"), "def test_ok():\n    assert 1 == 1\n").unwrap();
    git_commit_all(&repo, "init");

    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\necho '=== 1 failed, 0 passed in 0.01s ==='\necho 'FAILED tests/test_ok.py::test_ok - AssertionError'\nexit 1\n",
    );
    write_executable(
        &bin_dir.join("ruff"),
        "#!/usr/bin/env bash\necho 'All checks passed!'\nexit 0\n",
    );

    let path_env = prepend_path(&bin_dir);

    // Populate `.ztidx`, `.ztcofail`, `.ztfail`, `.ztchk`, `stats.bin`, and `ztest.key`
    fs::write(repo.join("tests/test_ok.py"), "def test_ok():\n    assert 1 == 2\n").unwrap();
    let _ = sc.cmd().args(["--stats", "--enable"]).output().unwrap();
    let _ = sc.cmd().arg("quick").current_dir(&repo).env("PATH", &path_env).output().unwrap();
    let _ = sc.cmd().arg("check").current_dir(&repo).env("PATH", &path_env).output().unwrap();

    let v1_dir = sc.cache_dir.join("v1");
    assert!(v1_dir.is_dir());

    // Corrupt every cache artifact with truncated garbage, bit-flips, and oversized counts!
    let corrupt_dir = |dir: &Path| {
        for ent in fs::read_dir(dir).unwrap().flatten() {
            let p = ent.path();
            if p.is_file() {
                let name = p.file_name().unwrap().to_string_lossy();
                if name == "ztest.key" {
                    // Loosen permissions to 0644 (must be rejected & regenerated as 0600!)
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
                    }
                } else {
                    // Write forged header with huge count + invalid MAC
                    let mut bad = fs::read(&p).unwrap_or_default();
                    if bad.len() >= 24 {
                        bad[12] ^= 0xff; // flip MAC byte
                        bad[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
                    } else {
                        bad = b"CORRUPT".to_vec();
                    }
                    fs::write(&p, bad).unwrap();
                }
            }
        }
    };
    corrupt_dir(&sc.cache_dir);
    corrupt_dir(&v1_dir);

    // Must recover silently without panicking and heal `ztest.key` back to 0600!
    let r1 = sc.cmd().arg("quick").current_dir(&repo).env("PATH", &path_env).output().unwrap();
    assert_eq!(r1.status.code(), Some(1));
    let r2 = sc.cmd().arg("check").current_dir(&repo).env("PATH", &path_env).output().unwrap();
    assert_eq!(r2.status.code(), Some(0));
    let r3 =
        sc.cmd().args(["--doctor"]).current_dir(&repo).env("PATH", &path_env).output().unwrap();
    assert!(r3.status.success());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode =
            fs::metadata(sc.cache_dir.join("ztest.key")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "ztest.key should heal back to 0600");
    }
}

#[test]
fn chained_shims_break_recursion_and_stock_shebang_scripts_never_misclassify() {
    let sc = TestScratchDir::new("shim-loop");
    let d1 = sc.path().join("shim1");
    let d2 = sc.path().join("shim2");
    let d3 = sc.path().join("real-venv-bin");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::create_dir_all(&d3).unwrap();

    symlink(ztest_bin(), d1.join("pytest")).unwrap();
    symlink(ztest_bin(), d2.join("pytest")).unwrap();
    // Real `pytest` is a tiny Python `#!` entrypoint script (just like pip/uv installs!)
    write_executable(
        &d3.join("pytest"),
        "#!/usr/bin/env python3\nprint('=== 12 passed in 0.01s ===')\n",
    );

    let chained_path = format!("{}:{}:{}", d1.display(), d2.display(), prepend_path(&d3));
    let out = Command::new(d1.join("pytest"))
        .env("PATH", &chained_path)
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("PASS pytest: 12 passed"), "got: {stdout}");

    // 2. Coexistence with `kache`-style proxy shims (which re-enter `PATH` from index 0!) AND
    // nested subprocesses (`cargo test` / `pytest` spawning `pytest` again inside a test!).
    let d_kache = sc.path().join("kache-shims");
    let d_nested_real = sc.path().join("nested-real");
    fs::create_dir_all(&d_kache).unwrap();
    fs::create_dir_all(&d_nested_real).unwrap();

    // `d_kache/pytest` simulates `kache`: if `KACHE_SEEN` isn't set, sets it and calls `d1/pytest`
    // (top of PATH -> `ztest`!); if `KACHE_SEEN` IS set, delegates to `d_nested_real/pytest`? No:
    // `kache` skips ITSELF on PATH, so it invokes `d1/pytest` (`ztest`!), and `ztest` must skip
    // BOTH `d1/pytest` AND `d_kache/pytest` to reach `d_nested_real/pytest`!
    write_executable(
        &d_kache.join("pytest"),
        &format!(
            "#!/usr/bin/env bash\n# kache-like proxy re-scanning PATH from index 0 (hitting d1/pytest -> ztest)\nexec \"{}\" \"$@\"\n",
            d1.join("pytest").display()
        ),
    );
    write_executable(
        &d_nested_real.join("pytest"),
        "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"--inner\" ]; then\n  echo '=== 3 passed in 0.01s ==='\n  exit 0\nfi\npytest --inner >/dev/null\necho '=== 9 passed in 0.02s ==='\n",
    );

    let kache_path = format!(
        "{}:{}:{}",
        d1.display(),
        d_kache.display(),
        prepend_path(&d_nested_real)
    );
    let out_nested = Command::new(d1.join("pytest"))
        .env("PATH", &kache_path)
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .output()
        .unwrap();
    assert!(
        out_nested.status.success(),
        "nested + kache coexistence failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out_nested.stdout),
        String::from_utf8_lossy(&out_nested.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out_nested.stdout).contains("PASS pytest: 9 passed"),
        "got: {}",
        String::from_utf8_lossy(&out_nested.stdout)
    );

    // 3. Genuine broken shim cycle (no real tool anywhere on PATH) halts cleanly at MAX_WRAPPER_HOPS!
    let loop_path = format!("{}:{}:/usr/bin:/bin", d1.display(), d_kache.display());
    let out_loop = Command::new(d1.join("pytest"))
        .env("PATH", &loop_path)
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .output()
        .unwrap();
    assert!(!out_loop.status.success(), "broken cycle must fail cleanly");
    let loop_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out_loop.stdout),
        String::from_utf8_lossy(&out_loop.stderr)
    );
    assert!(
        loop_combined.contains("recursion limit"),
        "expected recursion limit error, got: {loop_combined}"
    );
}

#[test]
fn installer_and_audit_agents_wire_all_eight_agents_preserve_backups_and_never_touch_agents_md_or_rg_git()
 {
    let sc = TestScratchDir::new("install-safety");
    let fake_home = sc.path().join("home");
    let install_dir = fake_home.join(".local/bin");
    fs::create_dir_all(&install_dir).unwrap();

    // Create all 8 coding agent directories + sacred files (`AGENTS.md`, `CLAUDE.md`) + stock `pytest`, `rg`, `git`
    for dir in [
        ".claude",
        ".codex",
        ".cursor",
        ".grok",
        ".gemini",
        ".config/opencode",
        ".config",
        ".raptor",
    ] {
        fs::create_dir_all(fake_home.join(dir)).unwrap();
    }

    let agents_md = fake_home.join("AGENTS.md");
    let claude_md = fake_home.join(".claude/CLAUDE.md");
    fs::write(&agents_md, "# SACRED USER AGENTS.MD - DO NOT EDIT\n").unwrap();
    fs::write(&claude_md, "# SACRED USER CLAUDE.MD - DO NOT EDIT\n").unwrap();

    let orig_pytest = "#!/usr/bin/env bash\necho 'ORIGINAL-STOCK-PYTEST'\n";
    write_executable(&install_dir.join("pytest"), orig_pytest);
    write_executable(&install_dir.join("rg"), "#!/usr/bin/env bash\necho 'STOCK-RG'\n");
    write_executable(&install_dir.join("git"), "#!/usr/bin/env bash\necho 'STOCK-GIT'\n");

    // Copy pre-built `ztest` binary into `install_dir/ztest` and run `--audit-agents --fix --shims`
    fs::copy(ztest_bin(), install_dir.join("ztest")).unwrap();
    let audit = Command::new(install_dir.join("ztest"))
        .args(["--audit-agents", "--fix", "--shims"])
        .env("HOME", &fake_home)
        .env("ZTEST_AGENT_HOME", &fake_home)
        .env("ZTEST_INSTALL_DIR", &install_dir)
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .output()
        .unwrap();
    assert!(audit.status.success(), "audit failed: {}", String::from_utf8_lossy(&audit.stderr));

    // Verify all 8 agent skill files exist!
    for rel in [
        ".claude/skills/zentest/SKILL.md",
        ".codex/skills/zentest/SKILL.md",
        ".cursor/skills/zentest/SKILL.md",
        ".grok/skills/zentest/SKILL.md",
        ".gemini/antigravity/skills/zentest/SKILL.md",
        ".config/opencode/skills/zentest/SKILL.md",
        ".config/ztest/aider/CONVENTIONS.zentest.md",
        ".raptor/skills/zentest/SKILL.md",
    ] {
        assert!(fake_home.join(rel).is_file(), "missing agent skill {rel}");
    }

    // Verify sacred files and `rg`/`git`/`cat`/`find` are 100% untouched!
    assert_eq!(fs::read_to_string(&agents_md).unwrap(), "# SACRED USER AGENTS.MD - DO NOT EDIT\n");
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# SACRED USER CLAUDE.MD - DO NOT EDIT\n");
    assert_eq!(
        fs::read_to_string(install_dir.join("rg")).unwrap(),
        "#!/usr/bin/env bash\necho 'STOCK-RG'\n"
    );
    assert_eq!(
        fs::read_to_string(install_dir.join("git")).unwrap(),
        "#!/usr/bin/env bash\necho 'STOCK-GIT'\n"
    );
    assert!(!install_dir.join("find").exists() && !install_dir.join("cat").exists());

    // Verify `pytest.bak-pre-ztest` exists AND running `install.sh --uninstall` restores `pytest` byte-for-byte!
    assert_eq!(fs::read_to_string(install_dir.join("pytest.bak-pre-ztest")).unwrap(), orig_pytest);

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let uninstall = Command::new("bash")
        .arg(repo_root.join("scripts/install.sh"))
        .arg("--uninstall")
        .env("HOME", &fake_home)
        .env("ZTEST_AGENT_HOME", &fake_home)
        .env("ZTEST_INSTALL_DIR", &install_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .output()
        .unwrap();
    assert!(
        uninstall.status.success(),
        "uninstall stderr={}",
        String::from_utf8_lossy(&uninstall.stderr)
    );
    assert!(!install_dir.join("ztest").exists(), "ztest binary should be removed");
    assert!(!install_dir.join("pytest").symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(
        fs::read_to_string(install_dir.join("pytest")).unwrap(),
        orig_pytest,
        "original pytest must be restored byte-for-byte on --uninstall"
    );
}
