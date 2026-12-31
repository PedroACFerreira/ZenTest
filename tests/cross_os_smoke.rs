mod common;

use std::{
    fs,
    process::{Command, Stdio},
};

use common::{TestScratchDir, prepend_path, write_executable, ztest_bin};

#[test]
fn cross_os_self_marker_cli_wrappers_slots_telemetry_and_exit_codes() {
    let sc = TestScratchDir::new("cross-os");

    // 1. Binary carries `ZTEST_SELF7C3E9A` so `install.sh --uninstall` and `install.ps1 -Uninstall`
    //    safely identify copied shims across Linux, macOS, BSD, and Windows.
    let bin_bytes = fs::read(ztest_bin()).expect("read ztest binary");
    assert!(
        bin_bytes.windows(16).any(|w| w == b"ZTEST_SELF7C3E9A"),
        "compiled binary missing ZTEST_SELF7C3E9A shim marker"
    );

    // 2. `--version`, `--doctor`, and `--bench` execute cleanly on every OS/arch.
    let ver = sc.cmd().arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("ztest "));

    let doc = sc.cmd().arg("--doctor").output().unwrap();
    assert!(doc.status.success());
    let doc_s = String::from_utf8_lossy(&doc.stdout);
    assert!(doc_s.contains(" doctor ("), "doctor output:\n{doc_s}");

    let bench = sc.cmd().arg("--bench").output().unwrap();
    assert!(bench.status.success());
    let bench_s = String::from_utf8_lossy(&bench.stdout);
    assert!(bench_s.contains("GiB/s"), "bench output:\n{bench_s}");

    // 3. `--audit-agents --fix` populates isolated `ZTEST_AGENT_HOME` cleanly on all platforms.
    let agent_home = sc.path().join("agent-home");
    fs::create_dir_all(agent_home.join(".claude")).unwrap();
    let audit = sc
        .cmd()
        .args(["--audit-agents", "--fix"])
        .env("ZTEST_AGENT_HOME", &agent_home)
        .output()
        .unwrap();
    assert!(audit.status.success(), "audit failed: {}", String::from_utf8_lossy(&audit.stderr));
    assert!(agent_home.join(".claude").join("skills").join("zentest").join("SKILL.md").is_file());

    // 4. Full wrapper lifecycle (`install-wrappers` -> shim invocation -> idempotent re-run ->
    //    `uninstall-wrappers`) plus PATHEXT / UNIX script resolution and concurrency slot right-sizing.
    let real_bins = sc.path().join("real-bins");
    let shim_dir = sc.path().join("shims");
    fs::create_dir_all(&real_bins).unwrap();
    fs::create_dir_all(&shim_dir).unwrap();

    #[cfg(windows)]
    {
        // Place an extensionless Unix npm shim next to `vitest.cmd` (exact real-world npm layout)
        // to ensure Windows PATHEXT skips extensionless files instead of ERROR_BAD_EXE_FORMAT (193).
        fs::write(real_bins.join("vitest"), "#!/bin/sh\necho unix_stub\n").unwrap();
        write_executable(
            &real_bins.join("vitest.cmd"),
            "@echo off\r\necho SLOT=%ZTEST_SLOT_HELD% THREADS=%VITEST_MAX_THREADS%\r\necho  Tests  3 passed (3)\r\nexit /b 0\r\n",
        );
    }
    #[cfg(unix)]
    {
        write_executable(
            &real_bins.join("vitest"),
            "#!/bin/sh\necho \"SLOT=${ZTEST_SLOT_HELD:-0} THREADS=${VITEST_MAX_THREADS:-0}\"\necho \" Tests  3 passed (3)\"\nexit 0\n",
        );
    }

    let combined_path = {
        let mut parts = vec![shim_dir.clone(), real_bins.clone()];
        if let Some(cur) = std::env::var_os("PATH") {
            parts.extend(std::env::split_paths(&cur));
        }
        std::env::join_paths(parts).unwrap()
    };

    let inst1 = sc
        .cmd()
        .args(["install-wrappers", "--dir", shim_dir.to_str().unwrap(), "vitest"])
        .env("PATH", &combined_path)
        .output()
        .unwrap();
    assert!(inst1.status.success(), "install-wrappers 1 failed");

    let inst2 = sc
        .cmd()
        .args(["install-wrappers", "--dir", shim_dir.to_str().unwrap(), "vitest"])
        .env("PATH", &combined_path)
        .output()
        .unwrap();
    assert!(inst2.status.success(), "idempotent install-wrappers 2 failed");

    let vitest_shim =
        if cfg!(windows) { shim_dir.join("vitest.exe") } else { shim_dir.join("vitest") };
    assert!(vitest_shim.is_file(), "expected shim at {}", vitest_shim.display());

    // Enable opt-in telemetry in the isolated scratch cache, then spawn 12 concurrent shim runs
    // under `ZTEST_MAX_CONCURRENT=2` to verify cross-OS `LockFileEx`/`flock` slot pooling AND
    // `MapViewOfFile`/`mmap` atomic telemetry accounting!
    let enable_stats = sc.cmd().args(["--stats", "--enable"]).output().unwrap();
    assert!(enable_stats.status.success());

    let mut children = Vec::with_capacity(12);
    for _ in 0..12 {
        let mut c = Command::new(&vitest_shim);
        c.arg("run")
            .env("ZTEST_CACHE_DIR", &sc.cache_dir)
            .env("TMPDIR", &sc.tmp_dir)
            .env("PATH", &combined_path)
            .env("ZTEST_NO_SINGLEFLIGHT", "1")
            .env("ZTEST_MAX_CONCURRENT", "2")
            .env_remove("ZTEST_RAW")
            .env_remove("ZTEST_BYPASS")
            .env_remove("ZTEST_SEEN_BINS")
            .env_remove("ZTEST_SLOT_HELD")
            .env_remove("ZTEST_TELEMETRY")
            .env_remove("ZTEST_NO_STATS")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        children.push(c.spawn().expect("spawn shim"));
    }
    for ch in children {
        let out = ch.wait_with_output().expect("wait shim");
        assert!(
            out.status.success(),
            "shim failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stats_json = sc.cmd().args(["--stats", "--json"]).output().unwrap();
    assert!(stats_json.status.success());
    let sj = String::from_utf8_lossy(&stats_json.stdout);
    assert!(
        sj.contains("\"runs\":12") && sj.contains("\"passed\":12"),
        "expected 12 accounted runs in cross-OS shared-memory telemetry, got: {sj}"
    );

    let uninst = sc
        .cmd()
        .args(["uninstall-wrappers", "--dir", shim_dir.to_str().unwrap()])
        .env("PATH", &combined_path)
        .output()
        .unwrap();
    assert!(uninst.status.success(), "uninstall-wrappers failed");
    assert!(!vitest_shim.exists(), "shim must be cleanly removed after uninstall-wrappers");

    // 5. Exit-code fidelity: Windows preserves full 32-bit `exit /b 256` (never truncating `256 & 0xff`
    //    to `0`!), and Unix preserves child exit codes cleanly.
    #[cfg(windows)]
    {
        let out256 = sc
            .cmd()
            .args(["run", "cmd", "/c", "exit /b 256"])
            .env("PATH", prepend_path(&real_bins))
            .output()
            .unwrap();
        assert_eq!(
            out256.status.code(),
            Some(256),
            "Windows 32-bit exit code 256 must never truncate to 0"
        );
    }
    #[cfg(unix)]
    {
        let out42 = sc
            .cmd()
            .args(["run", "sh", "-c", "exit 42"])
            .env("PATH", prepend_path(&real_bins))
            .output()
            .unwrap();
        assert_eq!(out42.status.code(), Some(42));
    }
}
