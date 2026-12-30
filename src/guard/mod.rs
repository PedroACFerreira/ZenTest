//! Supervised non-blocking streaming child execution + bounded stdout backpressure + passthrough `exec`.

pub(crate) mod orphan;
pub(crate) mod singleflight;

use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) use orphan::install_signal_forwarders;

use crate::wrapper::apply_child_wrapper_env;

const DEFAULT_IDLE_HANG_SECS: u64 = 180;
#[cfg(unix)]
const STDOUT_WRITE_STALL_SECS: u64 = 30;
#[cfg(unix)]
const POST_EXIT_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(150);

pub(crate) struct SupervisedRun {
    pub exit_code: i32,
    pub reaped_orphan: bool,
}

fn configured_idle_timeout() -> Option<Duration> {
    if let Some(raw) = env::var_os("ZTEST_IDLE_TIMEOUT_SECS")
        && let Some(s) = raw.to_str()
        && let Ok(n) = s.parse::<u64>()
    {
        return (n > 0).then(|| Duration::from_secs(n));
    }
    Some(Duration::from_secs(DEFAULT_IDLE_HANG_SECS))
}

/// Replaces the current `ztest` process via `execvp` on Unix (zero overhead, exact TTY/signal semantics)
/// or spawns with inherited stdio on Windows.
pub(crate) fn direct_exec_tool(
    bin: &Path,
    args: &[OsString],
    seen_bins: &std::ffi::OsStr,
) -> ! {
    crate::sys::restore_file_size_signal();
    let mut cmd = Command::new(bin);
    cmd.args(args);
    apply_child_wrapper_env(&mut cmd, seen_bins);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        let err = cmd.exec();
        let _ = writeln!(io::stderr(), "ztest: exec `{}` failed: {err}", bin.display());
        std::process::exit(127);
    }

    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(st) => std::process::exit(exit_code_from_status(st)),
            Err(err) => {
                let _ = writeln!(io::stderr(), "ztest: spawn `{}` failed: {err}", bin.display());
                std::process::exit(127);
            }
        }
    }
}

/// Runs `bin` with isolated process-group supervision, streaming `stdout` and `stderr` chunks
/// directly into `on_chunk(is_stderr, bytes)` without buffering unbounded child output in memory.
///
/// Reaps the entire child process group BEFORE `child.wait()` (preventing any PID/PGID reuse race!) if:
/// 1. `ztest` receives `SIGINT` / `SIGTERM` / `SIGHUP` / `SIGQUIT`,
/// 2. `ztest`'s own stdout pipe/socket closes (`POLLHUP` — caller agent timed out / died), or
/// 3. The child produces 0 output AND 0 CPU/IO activity for `ZTEST_IDLE_TIMEOUT_SECS`.
pub(crate) fn run_supervised_streaming<F>(
    bin: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &std::ffi::OsStr,
    mut on_chunk: F,
) -> io::Result<SupervisedRun>
where
    F: FnMut(bool, &[u8]),
{
    #[cfg(unix)]
    install_signal_forwarders();

    let mut cmd = Command::new(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    apply_child_wrapper_env(&mut cmd, seen_bins);
    orphan::configure_isolated_process_group(&mut cmd);

    if let Some(sig) = orphan::received_signal() {
        return Ok(SupervisedRun { exit_code: 128 + (sig & 0x7f), reaped_orphan: true });
    }
    if orphan::stdout_pipe_reader_closed() {
        crate::stats::record_orphan_reap();
        return Ok(SupervisedRun { exit_code: 143, reaped_orphan: true });
    }

    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    orphan::register_active_child(child_pid);

    let res = stream_child_pipes(&mut child, child_pid, &mut on_chunk);

    // Clear `ACTIVE_CHILD_PGID` inside `stream_child_pipes` BEFORE `child.wait()` reaps the zombie;
    // repeat here defensively for error paths.
    orphan::clear_active_child();
    res
}

#[cfg(unix)]
fn stream_child_pipes<F>(
    child: &mut Child,
    child_pid: u32,
    on_chunk: &mut F,
) -> io::Result<SupervisedRun>
where
    F: FnMut(bool, &[u8]),
{
    use std::os::fd::AsRawFd;

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let mut out_fd = out_pipe.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(-1);
    let mut err_fd = err_pipe.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(-1);

    set_nonblocking(out_fd);
    set_nonblocking(err_fd);

    let idle_limit = configured_idle_timeout();
    let mut last_activity = Instant::now();
    let mut last_proc_probe = last_activity;
    let mut last_exit_peek = last_activity;
    let mut last_proc_sample = 0u64;
    let mut have_proc_baseline = false;
    let mut child_exited_at: Option<Instant> = None;
    let mut buf = vec![0u8; 65_536];

    loop {
        if let Some(sig) = orphan::received_signal() {
            orphan::terminate_process_group(child_pid, Duration::from_millis(250));
            orphan::clear_active_child();
            let _ = child.wait();
            return Ok(SupervisedRun { exit_code: 128 + (sig & 0x7f), reaped_orphan: true });
        }

        // Only exit once BOTH pipes hit EOF AND `child` itself has entered zombie state
        // (`peek_child_exited_nowait`), so a child closing fd 1 & 2 early during teardown is
        // NEVER prematurely `SIGKILL`ed!
        if out_fd < 0 && err_fd < 0 && orphan::peek_child_exited_nowait(child_pid) {
            break;
        }

        let poll_ms = if child_exited_at.is_some() || (out_fd < 0 && err_fd < 0) { 25 } else { 250 };
        let stdout_broken = poll_two_fds_and_stdout(out_fd, err_fd, poll_ms);
        if stdout_broken {
            orphan::terminate_process_group(child_pid, Duration::from_millis(200));
            orphan::clear_active_child();
            let _ = child.wait();
            crate::stats::record_orphan_reap();
            return Ok(SupervisedRun { exit_code: 143, reaped_orphan: true });
        }

        let mut read_any = false;
        if out_fd >= 0 {
            match drain_fd_nonblocking(out_fd, &mut buf, |chunk| on_chunk(false, chunk)) {
                DrainOutcome::DataAndMore => read_any = true,
                DrainOutcome::DataAndEof => {
                    read_any = true;
                    out_fd = -1;
                }
                DrainOutcome::Eof => out_fd = -1,
                DrainOutcome::WouldBlock => {}
            }
        }
        if err_fd >= 0 {
            match drain_fd_nonblocking(err_fd, &mut buf, |chunk| on_chunk(true, chunk)) {
                DrainOutcome::DataAndMore => read_any = true,
                DrainOutcome::DataAndEof => {
                    read_any = true;
                    err_fd = -1;
                }
                DrainOutcome::Eof => err_fd = -1,
                DrainOutcome::WouldBlock => {}
            }
        }

        let now = Instant::now();
        if read_any {
            last_activity = now;
        }

        // Probe child exit independently of `read_any` so a noisy leaked grandchild spamming
        // stdout/stderr after `child` exits CANNOT keep `ztest` wedged past the 1s hard cap!
        if child_exited_at.is_none()
            && (!read_any || now.duration_since(last_exit_peek) >= Duration::from_millis(50))
        {
            last_exit_peek = now;
            if orphan::peek_child_exited_nowait(child_pid) {
                child_exited_at = Some(now);
            }
        }

        if let Some(ex_at) = child_exited_at {
            let post = now.duration_since(ex_at);
            if post >= Duration::from_secs(1)
                || (!read_any && post >= POST_EXIT_PIPE_DRAIN_GRACE)
            {
                break;
            }
        } else if !read_any
            && let Some(limit) = idle_limit
        {
            // Only probe `/proc` after `>= 5s` of complete pipe silence and at most once per `1s`!
            let silent_dur = now.duration_since(last_activity);
            if silent_dur >= Duration::from_secs(5)
                && now.duration_since(last_proc_probe) >= Duration::from_secs(1)
            {
                last_proc_probe = now;
                if let Some(sample) = orphan::sample_process_group_activity(child_pid)
                    && (!have_proc_baseline || sample != last_proc_sample)
                {
                    have_proc_baseline = true;
                    last_proc_sample = sample;
                    last_activity = now;
                }
            }
            if now.duration_since(last_activity) >= limit {
                orphan::terminate_process_group(child_pid, Duration::from_millis(300));
                orphan::clear_active_child();
                let _ = child.wait();
                crate::stats::record_orphan_reap();
                let _ = writeln!(
                    io::stderr(),
                    "ztest: reaped hung process group (0 output & 0 CPU/IO for {}s)",
                    limit.as_secs()
                );
                return Ok(SupervisedRun { exit_code: 124, reaped_orphan: true });
            }
        }
    }

    drop(out_pipe);
    drop(err_pipe);
    // Kill any leaked background grandchild WHILE `child_pid` is still pinned as a zombie,
    // clear `ACTIVE_CHILD_PGID`, and ONLY THEN reap `child` via `child.wait()`!
    orphan::kill_lingering_pgrp_while_pinned(child_pid);
    orphan::clear_active_child();
    let status = child.wait()?;
    Ok(SupervisedRun { exit_code: exit_code_from_status(status), reaped_orphan: false })
}

#[cfg(not(unix))]
fn stream_child_pipes<F>(
    child: &mut Child,
    child_pid: u32,
    on_chunk: &mut F,
) -> io::Result<SupervisedRun>
where
    F: FnMut(bool, &[u8]),
{
    use std::{io::Read, sync::mpsc, thread};

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (tx, rx) = mpsc::sync_channel::<(bool, Vec<u8>)>(64);

    let spawn_reader = |pipe: Option<std::process::ChildStdout>, tx: mpsc::SyncSender<(bool, Vec<u8>)>| {
        thread::spawn(move || {
            if let Some(mut r) = pipe {
                let mut buf = [0u8; 32_768];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 || tx.send((false, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        })
    };
    let spawn_err = |pipe: Option<std::process::ChildStderr>, tx: mpsc::SyncSender<(bool, Vec<u8>)>| {
        thread::spawn(move || {
            if let Some(mut r) = pipe {
                let mut buf = [0u8; 32_768];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 || tx.send((true, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        })
    };

    let h_out = spawn_reader(out_pipe, tx.clone());
    let h_err = spawn_err(err_pipe, tx);

    let idle_limit = configured_idle_timeout();
    let mut last_activity = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((is_err, bytes)) => {
                last_activity = Instant::now();
                on_chunk(is_err, &bytes);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(limit) = idle_limit
                    && last_activity.elapsed() >= limit
                {
                    orphan::terminate_process_group(child_pid, Duration::from_millis(300));
                    orphan::clear_active_child();
                    let _ = child.wait();
                    return Ok(SupervisedRun { exit_code: 124, reaped_orphan: true });
                }
            }
        }
    }
    let _ = h_out.join();
    let _ = h_err.join();
    orphan::clear_active_child();
    let status = child.wait()?;
    Ok(SupervisedRun { exit_code: exit_code_from_status(status), reaped_orphan: false })
}

#[cfg(unix)]
enum DrainOutcome {
    DataAndMore,
    DataAndEof,
    Eof,
    WouldBlock,
}

#[cfg(unix)]
fn set_nonblocking(fd: i32) {
    if fd < 0 {
        return;
    }
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn poll_two_fds_and_stdout(fd_a: i32, fd_b: i32, timeout_ms: i32) -> bool {
    let mut fds = [
        libc::pollfd { fd: fd_a, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: fd_b, events: libc::POLLIN, revents: 0 },
        libc::pollfd {
            fd: if crate::sys::stdout_pipe_or_socket_kind() >= 2 {
                libc::STDOUT_FILENO
            } else {
                -1
            },
            events: 0,
            revents: 0,
        },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout_ms) };
    if rc > 0 && fds[2].fd >= 0 {
        let rev = fds[2].revents;
        return (rev & (libc::POLLERR | libc::POLLNVAL)) != 0
            || ((rev & libc::POLLHUP) != 0 && (rev & libc::POLLOUT) == 0);
    }
    false
}

#[cfg(unix)]
fn drain_fd_nonblocking<F: FnMut(&[u8])>(
    fd: i32,
    buf: &mut [u8],
    mut on_bytes: F,
) -> DrainOutcome {
    let mut got_data = false;
    // Cap to 8 reads (`512 KiB`) per turn so `stream_child_pipes` always re-evaluates signals,
    // `STDOUT_FILENO` `POLLHUP`, `err_fd`, and the 1s post-exit drain cap even under pipe floods!
    for _ in 0..8 {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            got_data = true;
            let un = n as usize;
            on_bytes(&buf[..un]);
            if un < buf.len() {
                return DrainOutcome::DataAndMore;
            }
        } else if n == 0 {
            return if got_data { DrainOutcome::DataAndEof } else { DrainOutcome::Eof };
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return if got_data { DrainOutcome::DataAndMore } else { DrainOutcome::WouldBlock };
        }
    }
    DrainOutcome::DataAndMore
}

pub(crate) fn exit_code_from_status(st: std::process::ExitStatus) -> i32 {
    if let Some(c) = st.code() {
        return c;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = st.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Writes final distilled bytes to `stdout` without mutating shared `O_NONBLOCK` flags on
/// inherited `STDOUT_FILENO` open file descriptions (safe when parallel processes share a pipe!)
/// and without hanging forever if the downstream reader wedged!
pub(crate) fn write_stdout_patient(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let kind = crate::sys::stdout_pipe_or_socket_kind();
        if kind >= 2 {
            return write_polled_bounded(bytes, kind == 3);
        }
    }
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

#[cfg(unix)]
fn write_polled_bounded(mut bytes: &[u8], is_socket: bool) -> io::Result<()> {
    let mut last_progress = Instant::now();
    let mut last_queued = orphan::stdout_pipe_queued_bytes();
    while !bytes.is_empty() {
        if let Some(sig) = orphan::received_signal() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("interrupted by signal {sig}"),
            ));
        }
        let mut pfd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if rc > 0 && (pfd.revents & libc::POLLOUT) != 0 {
            let n = if is_socket {
                #[cfg(any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "freebsd",
                    target_os = "netbsd",
                    target_os = "openbsd"
                ))]
                let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
                #[cfg(not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "freebsd",
                    target_os = "netbsd",
                    target_os = "openbsd"
                )))]
                let flags = libc::MSG_DONTWAIT;
                unsafe {
                    libc::send(
                        libc::STDOUT_FILENO,
                        bytes.as_ptr().cast(),
                        bytes.len().min(65_536),
                        flags,
                    )
                }
            } else {
                // `PIPE_BUF` (4096 B) writes after `POLLOUT` are atomic and non-blocking on pipes
                // without ever mutating shared `O_NONBLOCK` on `STDOUT_FILENO`!
                unsafe {
                    libc::write(
                        libc::STDOUT_FILENO,
                        bytes.as_ptr().cast(),
                        bytes.len().min(libc::PIPE_BUF),
                    )
                }
            };
            if n > 0 {
                bytes = &bytes[n as usize..];
                last_progress = Instant::now();
                last_queued = orphan::stdout_pipe_queued_bytes();
                continue;
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted
                    && err.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(err);
                }
            }
        }
        if let Some(cur_q) = orphan::stdout_pipe_queued_bytes()
            && last_queued != Some(cur_q)
        {
            last_queued = Some(cur_q);
            last_progress = Instant::now();
            continue;
        }
        if last_progress.elapsed() >= Duration::from_secs(STDOUT_WRITE_STALL_SECS) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "stdout pipe stalled for >30s without reader progress",
            ));
        }
    }
    Ok(())
}
