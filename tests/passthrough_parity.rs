#![cfg(unix)]
mod common;

use std::{
    fs,
    io::Read,
    os::unix::{fs::symlink, io::FromRawFd, process::CommandExt},
    process::{Command, Stdio},
};

use common::{TestScratchDir, prepend_path, write_executable, ztest_bin};

#[test]
fn machine_and_query_flags_preserve_stdout_and_stderr_byte_for_byte() {
    let sc = TestScratchDir::new("machine-flags");
    let bin_dir = sc.path().join("bins");
    let shim_dir = sc.path().join("shims");
    fs::create_dir_all(&shim_dir).unwrap();

    // Fixture runner that emits exact structured JSON + ANSI + raw `\r` bytes on stdout & stderr
    let fixture_body = "#!/usr/bin/env bash\n\
printf '{\"tool\":\"%s\",\"args\":\"%s\",\"ansi\":\"\\033[32mok\\033[0m\"}\\n' \"$(basename \"$0\")\" \"$*\"\n\
printf 'STDERR-EXACT:%s\\n' \"$*\" >&2\n\
exit 0\n";

    for tool in ["cargo", "pytest", "vitest", "jest", "go", "nextest"] {
        write_executable(&bin_dir.join(tool), fixture_body);
        symlink(ztest_bin(), shim_dir.join(tool)).unwrap();
    }

    let path_with_shims = format!("{}:{}", shim_dir.display(), prepend_path(&bin_dir));
    let path_stock_only = prepend_path(&bin_dir);

    let cases: &[(&str, &[&str])] = &[
        ("cargo", &["test", "--message-format=json"]),
        ("cargo", &["check", "--message-format", "json-diagnostic-rendered-ansi"]),
        ("cargo", &["test", "--", "--format=json"]),
        ("cargo", &["test", "--list"]),
        ("cargo", &["--version"]),
        ("pytest", &["--junit-xml=report.xml"]),
        ("pytest", &["--collect-only"]),
        ("pytest", &["--pdb"]),
        ("pytest", &["--help"]),
        ("vitest", &["run", "--reporter=json"]),
        ("vitest", &[]), // default watch mode -> must passthrough untouched!
        ("jest", &["--json"]),
        ("jest", &["--listTests"]),
        ("go", &["test", "-json", "./..."]),
        ("nextest", &["run", "--message-format", "libtest-json"]),
    ];

    for (tool, args) in cases {
        let stock = Command::new(bin_dir.join(tool))
            .args(*args)
            .env("PATH", &path_stock_only)
            .env_remove("CI")
            .output()
            .unwrap();

        let via_shim = Command::new(shim_dir.join(tool))
            .args(*args)
            .env("PATH", &path_with_shims)
            .env("ZTEST_CACHE_DIR", &sc.cache_dir)
            .env("TMPDIR", &sc.tmp_dir)
            .env_remove("CI")
            .output()
            .unwrap();

        assert_eq!(stock.status.code(), via_shim.status.code(), "exit mismatch on {tool} {args:?}");
        assert_eq!(stock.stdout, via_shim.stdout, "stdout byte mismatch on {tool} {args:?}");
        assert_eq!(stock.stderr, via_shim.stderr, "stderr byte mismatch on {tool} {args:?}");

        let via_ztest_run = sc
            .cmd()
            .arg("run")
            .arg(tool)
            .args(*args)
            .env("PATH", &path_stock_only)
            .env_remove("CI")
            .output()
            .unwrap();
        assert_eq!(
            stock.stdout, via_ztest_run.stdout,
            "ztest run stdout mismatch on {tool} {args:?}"
        );
        assert_eq!(
            stock.stderr, via_ztest_run.stderr,
            "ztest run stderr mismatch on {tool} {args:?}"
        );
    }

    // Also verify `ZTEST_RAW=1` and `ZTEST_BYPASS=1` force 100% raw passthrough even on plain `pytest`
    for env_key in ["ZTEST_RAW", "ZTEST_BYPASS"] {
        let stock = Command::new(bin_dir.join("pytest")).arg("-v").output().unwrap();
        let raw_out = sc
            .cmd()
            .args(["run", "pytest", "-v"])
            .env("PATH", &path_stock_only)
            .env(env_key, "1")
            .output()
            .unwrap();
        assert_eq!(stock.stdout, raw_out.stdout, "{env_key}=1 stdout mismatch");
        assert_eq!(stock.stderr, raw_out.stderr, "{env_key}=1 stderr mismatch");
    }
}

#[test]
fn interactive_pty_tty_hands_off_with_zero_altered_bytes() {
    let sc = TestScratchDir::new("pty-tty");
    let bin_dir = sc.path().join("bins");
    let shim_dir = sc.path().join("shims");
    fs::create_dir_all(&shim_dir).unwrap();

    write_executable(
        &bin_dir.join("pytest"),
        "#!/usr/bin/env bash\n\
printf '\\033[1;36mTTY-COLOR-BANNER\\033[0m\\n'\n\
printf '=== 42 passed in 0.12s ===\\n'\n\
exit 7\n",
    );
    symlink(ztest_bin(), shim_dir.join("pytest")).unwrap();

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");

    let slave_in = unsafe { fs::File::from_raw_fd(slave) };
    let slave_out = slave_in.try_clone().unwrap();
    let slave_err = slave_in.try_clone().unwrap();

    let mut cmd = Command::new(shim_dir.join("pytest"));
    cmd.env("PATH", format!("{}:{}", shim_dir.display(), prepend_path(&bin_dir)))
        .env("ZTEST_CACHE_DIR", &sc.cache_dir)
        .env("TMPDIR", &sc.tmp_dir)
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err));
    unsafe {
        cmd.pre_exec(move || {
            libc::close(master);
            Ok(())
        });
    }

    let mut child = cmd.spawn().unwrap();
    // Drop `cmd` immediately so the parent's cloned slave Stdio fds close and EOF arrives on exit!
    drop(cmd);
    let mut master_file = unsafe { fs::File::from_raw_fd(master) };
    let mut captured = Vec::new();
    let _ = master_file.read_to_end(&mut captured);
    let status = child.wait().unwrap();

    assert_eq!(status.code(), Some(7));
    let text = String::from_utf8_lossy(&captured);
    // If ztest had distilled instead of execvp passthrough on TTY, ANSI banner & raw pytest banner would be folded!
    assert!(
        text.contains("\x1b[1;36mTTY-COLOR-BANNER\x1b[0m"),
        "TTY ANSI sequences were altered: {text:?}"
    );
    assert!(
        text.contains("=== 42 passed in 0.12s ==="),
        "TTY raw pytest output was folded instead of passed through: {text:?}"
    );
}
