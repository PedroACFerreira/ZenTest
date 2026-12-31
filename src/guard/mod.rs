//! Supervised non-blocking streaming child execution + Win32 Job Object / Unix process-group
//! tree reaping + cross-worktree concurrency slot leasing + bounded stdout backpressure.

pub(crate) mod orphan;
pub(crate) mod singleflight;
pub(crate) mod slots;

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
#[cfg(unix)]
use crate::wrapper::backup_original_path;

/// Silence allowed before a run with no output, CPU, or I/O counts as hung.
/// `ZTEST_IDLE_TIMEOUT_SECS` overrides it, and `0` turns the check off.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 900;
const POST_EXIT_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(150);
/// Time a signalled child gets for fixtures and `finally` blocks before it is killed.
#[cfg(unix)]
const TEARDOWN_GRACE: Duration = Duration::from_millis(2_000);

pub(crate) struct SupervisedRun {
    pub exit_code: i32,
    /// Nobody is left to read the result (stdout reader gone, or a forwarded signal).
    pub aborted_downstream: bool,
    /// Killed by the idle-hang timeout (`exit_code == 124`); captured output must still be reported.
    pub timed_out: bool,
}

impl SupervisedRun {
    fn completed(exit_code: i32) -> Self {
        Self { exit_code, aborted_downstream: false, timed_out: false }
    }

    fn aborted(exit_code: i32) -> Self {
        Self { exit_code, aborted_downstream: true, timed_out: false }
    }

    fn idle_timeout() -> Self {
        Self { exit_code: 124, aborted_downstream: false, timed_out: true }
    }
}

/// Wait before the next exit check once both pipes hit EOF: fast for the usual immediate exit,
/// then few wakeups for a child that closed its output and keeps running.
fn post_eof_backoff_ms(polls: &mut usize) -> u8 {
    const STEPS: [u8; 4] = [1, 2, 5, 15];
    let ms = STEPS[(*polls).min(STEPS.len() - 1)];
    *polls += 1;
    ms
}

/// Returns `(idle_timeout, explicitly_configured_by_user)`.
fn configured_idle_timeout() -> (Option<Duration>, bool) {
    if let Some(raw) = env::var_os("ZTEST_IDLE_TIMEOUT_SECS")
        && let Some(s) = raw.to_str()
        && let Ok(n) = s.parse::<u64>()
    {
        return ((n > 0).then(|| Duration::from_secs(n)), true);
    }
    (Some(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS)), false)
}

/// Silence before CPU and I/O are first sampled: always well inside `limit`, so that even a short
/// timeout sees a busy child as busy.
fn activity_probe_delay(limit: Duration) -> Duration {
    (limit / 2).min(Duration::from_secs(5)).max(Duration::from_millis(100))
}

#[inline]
fn is_transient_exec_busy(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::ExecutableFileBusy
        || (cfg!(windows) && err.raw_os_error() == Some(32))
}

/// Replaces the current `ztest` process via `execvp` on Unix (zero overhead, exact TTY/signal semantics)
/// or spawns with inherited stdio on Windows (preserving full 32-bit exit codes!).
pub(crate) fn direct_exec_tool(bin: &Path, args: &[OsString], seen_bins: &std::ffi::OsStr) -> ! {
    crate::sys::restore_file_size_signal();
    let mut cmd = Command::new(bin);
    cmd.args(args);
    apply_child_wrapper_env(&mut cmd, seen_bins);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if let Some(original) = backup_original_path(bin) {
            cmd.arg0(original);
        }
        unsafe {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        let mut err = cmd.exec();
        for wait_ms in [2u64, 4, 8, 16, 25, 40] {
            if !is_transient_exec_busy(&err) {
                break;
            }
            std::thread::sleep(Duration::from_millis(wait_ms));
            err = cmd.exec();
        }
        let _ = writeln!(io::stderr(), "ztest: exec `{}` failed: {err}", bin.display());
        std::process::exit(127);
    }

    #[cfg(not(unix))]
    {
        let mut last_err = match cmd.status() {
            Ok(st) => std::process::exit(exit_code_from_status(st)),
            Err(e) => e,
        };
        for wait_ms in [2u64, 4, 8, 16, 25, 40] {
            if !is_transient_exec_busy(&last_err) {
                break;
            }
            std::thread::sleep(Duration::from_millis(wait_ms));
            match cmd.status() {
                Ok(st) => std::process::exit(exit_code_from_status(st)),
                Err(e) => last_err = e,
            }
        }
        let _ = writeln!(io::stderr(), "ztest: spawn `{}` failed: {last_err}", bin.display());
        std::process::exit(127);
    }
}

/// Runs `bin` with isolated process-group / Win32 Job Object supervision and cross-worktree
/// concurrency slot right-sizing, streaming `stdout` and `stderr` chunks directly into
/// `on_chunk(is_stderr, bytes)` without buffering unbounded child output in memory.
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
    install_signal_forwarders();

    if let Some(sig) = orphan::received_signal() {
        return Ok(SupervisedRun::aborted(128 + (sig & 0x7f)));
    }
    if orphan::stdout_pipe_reader_closed() {
        crate::stats::record_orphan_reap();
        return Ok(SupervisedRun::aborted(143));
    }

    // Acquire a crash-safe cross-worktree concurrency slot right before spawning `bin`
    // (singleflight followers NEVER reach here, so followers hold 0 slots while waiting!).
    let slot_lease = match slots::acquire_execution_slot() {
        slots::SlotAcquire::Granted(lease) => lease,
        slots::SlotAcquire::Aborted(code) => {
            if code == 143 {
                crate::stats::record_orphan_reap();
            }
            return Ok(SupervisedRun::aborted(code));
        }
    };

    let mut cmd = Command::new(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if let Some(original) = backup_original_path(bin) {
            cmd.arg0(original);
        }
        // The child leads a background process group, where reading the terminal means being
        // stopped by `SIGTTIN` until the idle timeout. End-of-file is the honest answer.
        if io::IsTerminal::is_terminal(&io::stdin()) {
            cmd.stdin(Stdio::null());
        }
    }
    if let Some(dir) = cwd {
        #[cfg(windows)]
        {
            // Strip `\\?\` verbatim prefix so `cmd.exe` batch scripts (`vitest.cmd`) never reject `cwd`!
            let clean_dir = crate::sys::strip_windows_verbatim(dir.to_path_buf());
            cmd.current_dir(clean_dir);
        }
        #[cfg(not(windows))]
        {
            cmd.current_dir(dir);
        }
    }
    apply_child_wrapper_env(&mut cmd, seen_bins);
    slot_lease.apply_to_command(&mut cmd);
    orphan::configure_isolated_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(mut e) => {
            let mut spawned = None;
            for wait_ms in [2u64, 4, 8, 16, 25, 40] {
                if !is_transient_exec_busy(&e) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(wait_ms));
                match cmd.spawn() {
                    Ok(c) => {
                        spawned = Some(c);
                        break;
                    }
                    Err(ne) => e = ne,
                }
            }
            match spawned {
                Some(c) => c,
                None => return Err(e),
            }
        }
    };
    let child_pid = child.id();
    let tree_guard = orphan::ChildTreeGuard::attach(&child);
    orphan::register_active_child(child_pid);

    let res = stream_child_pipes(&mut child, child_pid, &tree_guard, &mut on_chunk);

    orphan::clear_active_child(child_pid);
    drop(tree_guard);
    drop(slot_lease);
    res
}

#[cfg(unix)]
fn stream_child_pipes<F>(
    child: &mut Child,
    child_pid: u32,
    _tree_guard: &orphan::ChildTreeGuard,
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

    let (idle_limit, explicit_idle) = configured_idle_timeout();
    let mut last_activity = Instant::now();
    let mut last_proc_probe = last_activity;
    let mut last_exit_peek = last_activity;
    let mut last_proc_sample = 0u64;
    let mut have_proc_baseline = false;
    let mut child_exited_at: Option<Instant> = None;
    let mut eof_polls = 0usize;
    let mut buf = [0u8; 32_768];

    loop {
        if let Some(sig) = orphan::received_signal() {
            await_teardown(child_pid, [out_fd, err_fd], &mut buf);
            orphan::terminate_process_group(child_pid, Duration::from_millis(250));
            orphan::clear_active_child(child_pid);
            let _ = child.wait();
            return Ok(SupervisedRun::aborted(128 + (sig & 0x7f)));
        }

        if out_fd < 0 && err_fd < 0 && orphan::peek_child_exited_nowait(child_pid) {
            break;
        }

        let poll_ms = if out_fd < 0 && err_fd < 0 {
            i32::from(post_eof_backoff_ms(&mut eof_polls))
        } else if child_exited_at.is_some() {
            10
        } else {
            250
        };
        let stdout_broken = poll_two_fds_and_stdout(out_fd, err_fd, poll_ms);
        if stdout_broken {
            orphan::terminate_process_group(child_pid, Duration::from_millis(200));
            orphan::clear_active_child(child_pid);
            let _ = child.wait();
            crate::stats::record_orphan_reap();
            return Ok(SupervisedRun::aborted(143));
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

        if out_fd < 0
            && err_fd < 0
            && (child_exited_at.is_some() || orphan::peek_child_exited_nowait(child_pid))
        {
            break;
        }

        let now = Instant::now();
        if read_any {
            last_activity = now;
        }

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
            if post >= Duration::from_secs(1) || (!read_any && post >= POST_EXIT_PIPE_DRAIN_GRACE) {
                break;
            }
        } else if !read_any && let Some(limit) = idle_limit {
            let probe_delay = activity_probe_delay(limit);
            if now.duration_since(last_activity) >= probe_delay
                && now.duration_since(last_proc_probe) >= probe_delay.min(Duration::from_secs(1))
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
            // Only kill on the default timeout when the OS CPU/IO sampler is supported
            // (`have_proc_baseline`), OR when the user explicitly set `ZTEST_IDLE_TIMEOUT_SECS`!
            let can_idle_reap = explicit_idle
                || have_proc_baseline
                || cfg!(any(target_os = "linux", target_os = "macos"));
            if can_idle_reap && now.duration_since(last_activity) >= limit {
                orphan::terminate_process_group(child_pid, Duration::from_millis(300));
                orphan::clear_active_child(child_pid);
                let _ = child.wait();
                crate::stats::record_orphan_reap();
                let _ = writeln!(
                    io::stderr(),
                    "ztest: reaped hung process group (0 output & 0 CPU/IO for {}s)",
                    limit.as_secs()
                );
                return Ok(SupervisedRun::idle_timeout());
            }
        }
    }

    drop(out_pipe);
    drop(err_pipe);
    orphan::kill_lingering_pgrp_while_pinned(child_pid);
    orphan::clear_active_child(child_pid);
    let status = child.wait()?;
    Ok(SupervisedRun::completed(exit_code_from_status(status)))
}

/// Waits for a child that was just forwarded a signal to finish on its own. Returns early when a
/// second signal arrives. Its output is read and dropped, so a full pipe never blocks the teardown.
#[cfg(unix)]
fn await_teardown(child_pid: u32, mut fds: [i32; 2], buf: &mut [u8]) {
    let started = Instant::now();
    let mut signals = orphan::signals_received();
    while started.elapsed() < TEARDOWN_GRACE && !orphan::peek_child_exited_nowait(child_pid) {
        let received = orphan::signals_received();
        // `timeout` and some terminals deliver one request twice, back to back.
        if started.elapsed() < Duration::from_millis(100) {
            signals = received;
        } else if received != signals {
            return;
        }
        for fd in fds.iter_mut().filter(|fd| **fd >= 0) {
            if matches!(
                drain_fd_nonblocking(*fd, buf, |_| {}),
                DrainOutcome::Eof | DrainOutcome::DataAndEof
            ) {
                *fd = -1;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Hands over output still in flight for at most `limit`. The reader threads are never joined: a
/// process that escaped the job can hold a pipe open for as long as it likes.
#[cfg(windows)]
fn drain_readers(
    rx: std::sync::mpsc::Receiver<(bool, Vec<u8>)>,
    limit: Duration,
    on_chunk: &mut impl FnMut(bool, &[u8]),
) {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        match rx.recv_timeout(left) {
            Ok((is_err, bytes)) => on_chunk(is_err, &bytes),
            Err(_) => return,
        }
    }
}

#[cfg(windows)]
fn stream_child_pipes<F>(
    child: &mut Child,
    child_pid: u32,
    tree_guard: &orphan::ChildTreeGuard,
    on_chunk: &mut F,
) -> io::Result<SupervisedRun>
where
    F: FnMut(bool, &[u8]),
{
    use std::{io::Read, sync::mpsc, thread};

    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (tx, rx) = mpsc::sync_channel::<(bool, Vec<u8>)>(64);

    let spawn_reader = |pipe: Option<std::process::ChildStdout>,
                        tx: mpsc::SyncSender<(bool, Vec<u8>)>| {
        thread::Builder::new().name("zt-out".into()).spawn(move || {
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
    let spawn_err = |pipe: Option<std::process::ChildStderr>,
                     tx: mpsc::SyncSender<(bool, Vec<u8>)>| {
        thread::Builder::new().name("zt-err".into()).spawn(move || {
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

    spawn_reader(out_pipe, tx.clone())?;
    spawn_err(err_pipe, tx)?;

    let (idle_limit, explicit_idle) = configured_idle_timeout();
    let mut last_activity = Instant::now();
    let mut last_job_probe = last_activity;
    let mut last_exit_peek = last_activity;
    let mut last_job_sample = 0u64;
    let mut have_job_baseline = false;
    let mut child_exited: Option<(Instant, std::process::ExitStatus)> = None;
    let mut pipes_open = true;
    let mut eof_polls = 0usize;

    let status = loop {
        if let Some(sig) = orphan::received_signal() {
            tree_guard.kill_tree(child_pid, (128 + (sig & 0x7f)) as u32);
            orphan::clear_active_child(child_pid);
            let _ = child.wait();
            return Ok(SupervisedRun::aborted(128 + (sig & 0x7f)));
        }

        if orphan::stdout_pipe_reader_closed() {
            tree_guard.kill_tree(child_pid, 143);
            orphan::clear_active_child(child_pid);
            let _ = child.wait();
            crate::stats::record_orphan_reap();
            return Ok(SupervisedRun::aborted(143));
        }

        let mut read_any = false;
        if pipes_open {
            let wait_ms = if child_exited.is_some() { 25 } else { 150 };
            match rx.recv_timeout(Duration::from_millis(wait_ms)) {
                Ok((is_err, bytes)) => {
                    read_any = true;
                    on_chunk(is_err, &bytes);
                    // Drain up to 31 more queued chunks immediately before re-checking exit/signals
                    for _ in 0..31 {
                        match rx.try_recv() {
                            Ok((ie, b)) => on_chunk(ie, &b),
                            Err(_) => break,
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => pipes_open = false,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            // Both pipes closed normally: let the child finish on its own and keep its exit code.
            thread::sleep(Duration::from_millis(post_eof_backoff_ms(&mut eof_polls).into()));
        }

        let now = Instant::now();
        if read_any {
            last_activity = now;
        }

        // Poll `child.try_wait()` so leaked grandchildren holding inherited stdout/stderr pipes
        // NEVER hang `ztest.exe` past the 150ms quiet / 1s hard post-exit drain cap!
        if child_exited.is_none()
            && (!read_any || now.duration_since(last_exit_peek) >= Duration::from_millis(50))
        {
            last_exit_peek = now;
            if let Ok(Some(st)) = child.try_wait() {
                child_exited = Some((now, st));
            }
        }

        if let Some((ex_at, st)) = child_exited {
            let post = now.duration_since(ex_at);
            if !pipes_open
                || post >= Duration::from_secs(1)
                || (!read_any && post >= POST_EXIT_PIPE_DRAIN_GRACE)
            {
                break st;
            }
        } else if !read_any && let Some(limit) = idle_limit {
            let probe_delay = activity_probe_delay(limit);
            if now.duration_since(last_activity) >= probe_delay
                && now.duration_since(last_job_probe) >= probe_delay.min(Duration::from_secs(1))
            {
                last_job_probe = now;
                if let Some(sample) = tree_guard.sample_job_activity()
                    && (!have_job_baseline || sample != last_job_sample)
                {
                    have_job_baseline = true;
                    last_job_sample = sample;
                    last_activity = now;
                }
            }
            if (explicit_idle || have_job_baseline) && now.duration_since(last_activity) >= limit {
                tree_guard.kill_tree(child_pid, 124);
                orphan::clear_active_child(child_pid);
                let _ = child.wait();
                drain_readers(rx, Duration::from_millis(500), on_chunk);
                crate::stats::record_orphan_reap();
                let _ = writeln!(
                    io::stderr(),
                    "ztest: reaped hung process group (0 output & 0 CPU/IO for {}s)",
                    limit.as_secs()
                );
                return Ok(SupervisedRun::idle_timeout());
            }
        }
    };

    // The leader has exited: reap lingering grandchildren (they may still hold the pipes), then
    // drain any final in-flight channel messages.
    tree_guard.terminate_tree(1);
    drain_readers(rx, Duration::from_millis(500), on_chunk);
    orphan::clear_active_child(child_pid);
    Ok(SupervisedRun::completed(exit_code_from_status(status)))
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
    let stdout_kind = crate::sys::stdout_pipe_or_socket_kind();
    let mut fds = [
        libc::pollfd { fd: fd_a, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: fd_b, events: libc::POLLIN, revents: 0 },
        libc::pollfd {
            fd: if stdout_kind >= 2 { libc::STDOUT_FILENO } else { -1 },
            events: orphan::stdout_poll_events(stdout_kind),
            revents: 0,
        },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout_ms) };
    if rc > 0 && fds[2].fd >= 0 {
        let rev = fds[2].revents;
        return (rev & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP)) != 0;
    }
    false
}

#[cfg(unix)]
fn drain_fd_nonblocking<F: FnMut(&[u8])>(fd: i32, buf: &mut [u8], mut on_bytes: F) -> DrainOutcome {
    let mut got_data = false;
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
            if err.kind() == io::ErrorKind::WouldBlock {
                return if got_data { DrainOutcome::DataAndMore } else { DrainOutcome::WouldBlock };
            }
            // Permanent error (`EIO`, `EBADF`): close descriptor cleanly instead of spinning!
            return if got_data { DrainOutcome::DataAndEof } else { DrainOutcome::Eof };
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

/// Writes final distilled bytes to `stdout` without mutating shared `O_NONBLOCK` flags on the
/// inherited open file description. Waits for as long as the reader is alive; output that is lost
/// for any reason but a closed pipe is reported on `stderr`, with the raw log that still has it.
pub(crate) fn write_stdout_patient(bytes: &[u8]) -> io::Result<()> {
    let res = write_stdout_all(bytes);
    if let Err(ref e) = res
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]);
        let id = tail
            .rsplit_once("ztest log ")
            .and_then(|(_, rest)| rest.split([']', '`', ' ', '\n']).next())
            .filter(|id| !id.is_empty())
            .unwrap_or("latest");
        let _ = writeln!(
            io::stderr(),
            "ztest: output is incomplete ({e}); read the full log with `ztest log {id}`"
        );
    }
    res
}

fn write_stdout_all(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let kind = crate::sys::stdout_pipe_or_socket_kind();
        if kind >= 2 {
            return write_polled(bytes, kind == 3);
        }
    }
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

#[cfg(unix)]
fn write_polled(mut bytes: &[u8], is_socket: bool) -> io::Result<()> {
    while !bytes.is_empty() {
        if let Some(sig) = orphan::received_signal() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("interrupted by signal {sig}"),
            ));
        }
        let mut pfd = libc::pollfd { fd: libc::STDOUT_FILENO, events: libc::POLLOUT, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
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
                // `PIPE_BUF` (4096 B on Linux, 512 B on macOS/BSD) writes after `POLLOUT` are
                // guaranteed atomic and non-blocking without mutating shared `O_NONBLOCK`!
                #[allow(clippy::unnecessary_cast)]
                const PIPE_ATOM: usize = libc::PIPE_BUF as usize;
                unsafe {
                    libc::write(
                        libc::STDOUT_FILENO,
                        bytes.as_ptr().cast(),
                        bytes.len().min(PIPE_ATOM),
                    )
                }
            };
            if n > 0 {
                bytes = &bytes[n as usize..];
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
    }
    Ok(())
}
