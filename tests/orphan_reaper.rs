#![cfg(unix)]
mod common;

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use common::{TestScratchDir, prepend_path, write_executable, ztest_bin};

fn pid_is_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    // On Linux, also treat zombie ('Z') as already dead if waiting for reap
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(rp) = stat.rfind(')')
        && stat.get(rp + 2..).and_then(|s| s.chars().next()) == Some('Z')
    {
        return false;
    }
    true
}

#[test]
fn pipe_close_reaps_entire_child_and_grandchild_process_group_with_zero_leaks() {
    let sc = TestScratchDir::new("orphan-reap");
    let bin_dir = sc.path().join("bins");
    let pid_file = sc.path().join("pids.txt");

    // Fixture `pytest` spawns a stubborn grandchild worker that traps SIGPIPE, writes both PIDs,
    // emits one line so the parent knows the tree is live, and sleeps 30s!
    write_executable(
        &bin_dir.join("pytest"),
        &format!(
            "#!/usr/bin/env bash\n\
python3 -c 'import os, signal, time; signal.signal(signal.SIGPIPE, signal.SIG_IGN); time.sleep(30)' &\n\
GPID=$!\n\
printf '%d\\n%d\\n' \"$$\" \"$GPID\" > \"{}\"\n\
echo 'READY_STREAMING'\n\
sleep 30\n",
            pid_file.display()
        ),
    );

    let mut child = sc
        .cmd()
        .args(["run", "pytest"])
        .env("PATH", prepend_path(&bin_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let reader = BufReader::new(stdout);
    // Wait until pid_file is populated (`ztest` holds stdout until summary, so poll pid_file!)
    let t0 = Instant::now();
    while !pid_file.is_file()
        || fs::read_to_string(&pid_file).unwrap_or_default().lines().count() < 2
    {
        assert!(t0.elapsed() < Duration::from_secs(5), "fixture runner never started");
        thread::sleep(Duration::from_millis(15));
    }
    let pids: Vec<i32> = fs::read_to_string(&pid_file)
        .unwrap()
        .lines()
        .map(|l| l.trim().parse::<i32>().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    assert!(pid_is_alive(pids[0]) && pid_is_alive(pids[1]), "child & grandchild should be alive");

    // Simulate timed-out coding agent dropping its read end of stdout!
    drop(reader);

    let reap_start = Instant::now();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(143), "ztest should exit 143 after orphan reap");

    while (pid_is_alive(pids[0]) || pid_is_alive(pids[1]))
        && reap_start.elapsed() < Duration::from_secs(2)
    {
        thread::sleep(Duration::from_millis(20));
    }

    assert!(!pid_is_alive(pids[0]), "child runner PID {} leaked after agent closed pipe!", pids[0]);
    assert!(
        !pid_is_alive(pids[1]),
        "grandchild worker PID {} leaked after agent closed pipe!",
        pids[1]
    );
    assert!(
        reap_start.elapsed() < Duration::from_millis(1500),
        "reap took too long: {:?}",
        reap_start.elapsed()
    );
}

#[test]
fn reparented_pipeline_with_active_reader_survives_and_delivers_summary() {
    let sc = TestScratchDir::new("active-reader");
    let bin_dir = sc.path().join("bins");

    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
sleep 0.25\n\
echo '=== 19 passed in 0.25s ==='\n\
exit 0\n",
    );

    // Spawn a subshell `(ztest run pytest &)` whose immediate parent exits instantly (reparenting
    // `ztest`), while our Rust test keeps reading the pipe! `ztest` MUST NOT kill the active run!
    let shell_cmd = format!("(\"{}\" run pytest &)", ztest_bin().display());
    let out = Command::new("bash")
        .args(["-c", &shell_cmd])
        .env("PATH", prepend_path(&bin_dir))
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let text = String::from_utf8_lossy(&out.stdout);
    let mut reader_lines = BufReader::new(out.stdout.as_slice()).lines();
    assert!(reader_lines.next().is_some(), "active reader received empty output");
    assert!(
        text.contains("PASS pytest: 19 passed"),
        "active background reader should receive full distilled summary, got: {text:?}"
    );
}
