//! Headless process-group supervisor, direct `execvp` passthrough, streaming child pipe pump,
//! abandoned-pipe orphan reaper (`orphan`), and linearizable singleflight coalescer (`singleflight`).

pub(crate) mod orphan;
pub(crate) mod singleflight;

#[cfg(unix)]
use std::time::{Duration, Instant};
use std::{
    env,
    ffi::OsString,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
};

#[cfg(unix)]
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering as AtomicOrdering};

#[cfg(unix)]
use crate::sys::{has_stdio_tty, stdout_is_pipe_or_socket};
use crate::{sys::restore_file_size_signal, wrapper::encode_seen_bins_env};

#[cfg(unix)]
pub(super) static FORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
pub(super) static ACTIVE_CHILD_PGID: AtomicI32 = AtomicI32::new(0);
#[cfg(unix)]
pub(super) static STDOUT_BYTES_WRITTEN: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
extern "C" fn record_signal(sig: libc::c_int) {
    FORWARDED_SIGNAL.store(sig, AtomicOrdering::Relaxed);
    let pgid = ACTIVE_CHILD_PGID.load(AtomicOrdering::Acquire);
    if pgid > 1 {
        unsafe {
            let _ = libc::kill(-pgid, sig);
        }
    }
}

pub(crate) fn scrub_internal_ztest_env(cmd: &mut Command, seen_bins: &[PathBuf]) {
    for k in [
        "ZTEST_SEEN_BINS",
        "ZTEST_BYPASS",
        "ZTEST_RAW",
        "ZTEST_REPORT_ROUTE_FILE",
        "ZTEST_NO_STATS",
    ] {
        cmd.env_remove(k);
    }
    if let Some(tagged) = encode_seen_bins_env(seen_bins) {
        cmd.env("ZTEST_SEEN_BINS", tagged);
    }
}

/// Restores `SIGCHLD` (`SIG_DFL`, clearing `SA_NOCLDWAIT`) if a parent launcher left `SIGCHLD` ignored.
pub(crate) fn normalize_sigchld() {
    #[cfg(unix)]
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old) == 0
            && (old.sa_sigaction == libc::SIG_IGN || (old.sa_flags & libc::SA_NOCLDWAIT) != 0)
        {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            let _ = libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
        }
    }
}

#[inline]
pub(crate) fn reset_sigpipe_default() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(unix)]
pub(super) fn signal_is_ignored(sig: libc::c_int) -> bool {
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
    }
}

/// True whenever `STDOUT_FILENO` is a pipe/socket and `ZTEST_NO_GUARD` is unset (even under partial PTYs like `pytest | head`).
#[inline]
pub(crate) fn should_watch_pipe_close() -> bool {
    #[cfg(unix)]
    {
        env::var_os("ZTEST_NO_GUARD").is_none() && stdout_is_pipe_or_socket()
    }
    #[cfg(not(unix))]
    false
}

#[cfg(unix)]
pub(crate) fn configured_stall_timeout() -> Option<Duration> {
    if has_stdio_tty() {
        return None;
    }
    let secs: u64 = env::var_os("ZTEST_PIPE_STALL_SECS")?.to_string_lossy().trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Zero-overhead `execvp` handoff into the stock binary (interactive TTYs, `--json`, `--list`, `--version`, `-`, etc.).
pub(crate) fn direct_exec_tool(bin: &Path, args: &[OsString], seen_bins: &[PathBuf]) -> ! {
    reset_sigpipe_default();
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
    restore_file_size_signal();
    let mut cmd = Command::new(bin);
    scrub_internal_ztest_env(&mut cmd, seen_bins);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut err = cmd.exec();
        for attempt in 0..6u32 {
            if err.raw_os_error() != Some(libc::ETXTBSY) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2u64 << attempt.min(4)));
            err = cmd.exec();
        }
        let _ = writeln!(io::stderr(), "ztest: failed to exec {}: {err}", bin.display());
        std::process::exit(127);
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(st) => std::process::exit(propagate_exit_status(st)),
        Err(err) => {
            let _ = writeln!(io::stderr(), "ztest: failed to exec {}: {err}", bin.display());
            std::process::exit(127);
        }
    }
}

pub(crate) fn configure_child_process_group(cmd: &mut Command, own_pgrp: bool) {
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        let expected_ppid = libc::getpid();
        cmd.pre_exec(move || {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            restore_file_size_signal();
            if own_pgrp {
                let _ = libc::setpgid(0, 0);
            }
            #[cfg(target_os = "linux")]
            {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                // Close the `fork -> prctl` SIGKILL race: if parent already died before `prctl`, exit immediately!
                if own_pgrp && libc::getppid() != expected_ppid {
                    libc::_exit(143);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = expected_ppid;
            Ok(())
        });
    }
    #[cfg(not(unix))]
    let _ = (cmd, own_pgrp);
}

#[cfg(unix)]
pub(super) fn install_signal_forwarders() {
    FORWARDED_SIGNAL.store(0, AtomicOrdering::Relaxed);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = record_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // Do NOT set SA_RESTART so poll/write wakes immediately on Ctrl-C / SIGTERM!
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            if !signal_is_ignored(sig) {
                let _ = libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

#[derive(Debug)]
pub(crate) struct SupervisedRunResult {
    pub exit_code: i32,
    pub reaped_orphan: bool,
}

/// Spawns `bin` with piped `stdout` and `stderr`, streaming chunks to `on_chunk(is_stderr, bytes)`
/// in bounded `32 KiB` stack buffers while watching for parent death AND downstream pipe abandonment
/// (`POLLERR | POLLHUP` on `STDOUT_FILENO`), reaping `-child_pgid` cleanly with 0 leaked grandchildren.
pub(crate) fn run_supervised_streaming<F>(
    bin: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &[PathBuf],
    mut on_chunk: F,
) -> io::Result<SupervisedRunResult>
where
    F: FnMut(bool, &[u8]),
{
    #[cfg(unix)]
    let own_pgrp = !has_stdio_tty();
    #[cfg(not(unix))]
    let own_pgrp = true;

    let watch_pipe_close = should_watch_pipe_close();
    let watch_parent_orphan = watch_pipe_close && own_pgrp;
    #[cfg(unix)]
    let parent =
        if watch_parent_orphan { orphan::parent_watch() } else { orphan::ParentWatch::Unsupported };
    #[cfg(unix)]
    install_signal_forwarders();

    let mut cmd = Command::new(bin);
    scrub_internal_ztest_env(&mut cmd, seen_bins);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if watch_parent_orphan && env::var_os("CI").is_none() {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
    // Inherit stdin when stdin is NOT a TTY (e.g. piped input), else `/dev/null` so headless runners never hang on TTY reads!
    #[cfg(unix)]
    let stdin_cfg = if unsafe { libc::isatty(libc::STDIN_FILENO) == 1 } {
        Stdio::null()
    } else {
        Stdio::inherit()
    };
    #[cfg(not(unix))]
    let stdin_cfg = Stdio::inherit();

    cmd.args(args).stdin(stdin_cfg).stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_child_process_group(&mut cmd, own_pgrp);

    let mut child = cmd.spawn()?;
    #[cfg(windows)]
    let win_job = attach_child_to_kill_on_close_job(&child);

    #[cfg(unix)]
    {
        supervise_unix_pipes(
            &mut child,
            own_pgrp,
            watch_pipe_close,
            watch_parent_orphan,
            parent,
            &mut on_chunk,
        )
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        let res = supervise_portable_pipes(&mut child, win_job, &mut on_chunk);
        #[cfg(not(windows))]
        let res = supervise_portable_pipes(&mut child, 0, &mut on_chunk);
        res
    }
}

#[cfg(unix)]
fn supervise_unix_pipes<F>(
    child: &mut Child,
    own_pgrp: bool,
    watch_pipe_close: bool,
    watch_parent_orphan: bool,
    parent: orphan::ParentWatch,
    on_chunk: &mut F,
) -> io::Result<SupervisedRunResult>
where
    F: FnMut(bool, &[u8]),
{
    use std::os::fd::AsRawFd;

    let child_pid = child.id() as libc::pid_t;
    if own_pgrp {
        ACTIVE_CHILD_PGID.store(child_pid, AtomicOrdering::Release);
    }

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    if let Some(ref o) = out_pipe {
        set_fd_nonblock(o.as_raw_fd(), true);
    }
    if let Some(ref e) = err_pipe {
        set_fd_nonblock(e.as_raw_fd(), true);
    }

    let stall_limit = configured_stall_timeout();
    let mut stall_deadline = stall_limit.map(|d| Instant::now() + d);
    let mut last_activity = 0u64;
    let mut child_bytes_seen = 0u64;
    let mut orphan_mon = (watch_parent_orphan && parent == orphan::ParentWatch::AlreadyDead)
        .then(|| orphan::OrphanOutput::new(child_pid as u32));

    let mut buf = [0u8; 32 * 1024];
    let mut reaped_orphan = false;
    let mut killed_sig: Option<libc::c_int> = None;
    let mut exited_status: Option<ExitStatus> = None;

    while out_pipe.is_some() || err_pipe.is_some() {
        // 1. Check forwarded signals (`SIGINT` / `SIGTERM` / `SIGHUP`)
        let sig = FORWARDED_SIGNAL.swap(0, AtomicOrdering::Relaxed);
        if sig != 0 {
            let _ = terminate_with_grace(child, child_pid, sig, own_pgrp, 128 + sig);
            killed_sig = Some(sig);
            break;
        }

        // 2. Check immediate downstream stdout pipe closure (`POLLERR | POLLHUP` when piped)
        if watch_pipe_close && orphan::stdout_pipe_reader_closed() {
            reaped_orphan = true;
            crate::stats::record_orphan_reap();
            let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
            break;
        }

        // 3. Check parent-death + abandoned-output state
        if watch_parent_orphan
            && orphan_mon.is_none()
            && let orphan::ParentWatch::PollPpid(orig_ppid) = parent
            && unsafe { libc::getppid() } != orig_ppid
        {
            orphan_mon = Some(orphan::OrphanOutput::new(child_pid as u32));
        }
        if orphan_mon.as_mut().is_some_and(|m| m.is_abandoned(child_bytes_seen)) {
            reaped_orphan = true;
            crate::stats::record_orphan_reap();
            let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
            break;
        }

        // 4. Optional pipe-stall timeout
        if let Some(limit) = stall_limit {
            let act = orphan::proc_cpu_and_io(child_pid as u32).wrapping_add(child_bytes_seen);
            if act != last_activity || orphan::proc_in_disk_sleep(child_pid as u32) {
                last_activity = act;
                stall_deadline = Some(Instant::now() + limit);
            } else if stall_deadline.is_some_and(|dl| Instant::now() >= dl) {
                reaped_orphan = true;
                crate::stats::record_orphan_reap();
                let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
                break;
            }
        }

        // 5. Check if direct `child` already exited while a grandchild holds stdout/stderr open!
        if exited_status.is_none()
            && let Ok(Some(st)) = child.try_wait()
        {
            exited_status = Some(st);
            let _ =
                drain_nonblocking(&mut out_pipe, false, &mut buf, &mut child_bytes_seen, on_chunk);
            let _ =
                drain_nonblocking(&mut err_pipe, true, &mut buf, &mut child_bytes_seen, on_chunk);
            if own_pgrp && child_pid > 1 {
                reap_lingering_pgrp(child_pid);
            }
            break;
        }

        // 6. Poll child stdout, child stderr, our own STDOUT_FILENO (for reader close!), and parent pidfd
        let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 4];
        let mut nfds = 0usize;
        let out_idx = out_pipe.as_ref().map(|o| {
            let idx = nfds;
            pfds[nfds] = libc::pollfd { fd: o.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
            idx
        });
        let err_idx = err_pipe.as_ref().map(|e| {
            let idx = nfds;
            pfds[nfds] = libc::pollfd { fd: e.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
            idx
        });
        let caller_out_idx = watch_pipe_close.then(|| {
            let idx = nfds;
            pfds[nfds] = libc::pollfd { fd: libc::STDOUT_FILENO, events: 0, revents: 0 };
            nfds += 1;
            idx
        });
        let parent_idx = if let orphan::ParentWatch::Watched(pfd) = parent
            && orphan_mon.is_none()
        {
            let idx = nfds;
            pfds[nfds] = libc::pollfd { fd: pfd, events: libc::POLLIN, revents: 0 };
            nfds += 1;
            Some(idx)
        } else {
            None
        };

        let wait_ms = if orphan_mon.is_some() || stall_limit.is_some() { 50 } else { 100 };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, wait_ms) };
        if rc < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        if let Some(pi) = parent_idx
            && (pfds[pi].revents & libc::POLLIN) != 0
        {
            orphan_mon = Some(orphan::OrphanOutput::new(child_pid as u32));
        }
        if let Some(ci) = caller_out_idx
            && (pfds[ci].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
        {
            reaped_orphan = true;
            crate::stats::record_orphan_reap();
            let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
            break;
        }

        if let Some(oi) = out_idx
            && pfds[oi].revents != 0
            && drain_nonblocking(&mut out_pipe, false, &mut buf, &mut child_bytes_seen, on_chunk)
            && let Some(limit) = stall_limit
        {
            stall_deadline = Some(Instant::now() + limit);
        }
        if let Some(ei) = err_idx
            && pfds[ei].revents != 0
            && drain_nonblocking(&mut err_pipe, true, &mut buf, &mut child_bytes_seen, on_chunk)
            && let Some(limit) = stall_limit
        {
            stall_deadline = Some(Instant::now() + limit);
        }
    }

    drop(out_pipe);
    drop(err_pipe);

    let exit_code = if reaped_orphan {
        143
    } else if let Some(sig) = killed_sig {
        ACTIVE_CHILD_PGID.store(0, AtomicOrdering::Release);
        reraise_fatal_signal(sig);
    } else if let Some(st) = exited_status {
        exit_code_from_status(st)
    } else {
        let st = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {}
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(_) => break None,
            }
            let sig = FORWARDED_SIGNAL.swap(0, AtomicOrdering::Relaxed);
            if sig != 0 {
                let _ = terminate_with_grace(child, child_pid, sig, own_pgrp, 128 + sig);
                ACTIVE_CHILD_PGID.store(0, AtomicOrdering::Release);
                reraise_fatal_signal(sig);
            }
            if watch_pipe_close && orphan::stdout_pipe_reader_closed() {
                reaped_orphan = true;
                crate::stats::record_orphan_reap();
                let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
                break None;
            }
            if orphan_mon.as_mut().is_some_and(|m| m.is_abandoned(child_bytes_seen)) {
                reaped_orphan = true;
                crate::stats::record_orphan_reap();
                let _ = terminate_with_grace(child, child_pid, libc::SIGTERM, own_pgrp, 143);
                break None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if reaped_orphan { 143 } else { st.map(exit_code_from_status).unwrap_or(1) }
    };

    if own_pgrp && child_pid > 1 {
        reap_lingering_pgrp(child_pid);
    }
    ACTIVE_CHILD_PGID.store(0, AtomicOrdering::Release);
    Ok(SupervisedRunResult { exit_code, reaped_orphan })
}

#[cfg(unix)]
fn reap_lingering_pgrp(pgid: libc::pid_t) {
    if unsafe { libc::kill(-pgid, libc::SIGTERM) } == 0 {
        for _ in 0..20 {
            if unsafe { libc::kill(-pgid, 0) } != 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn drain_nonblocking<R: Read, F: FnMut(bool, &[u8])>(
    pipe_slot: &mut Option<R>,
    is_stderr: bool,
    buf: &mut [u8],
    bytes_counter: &mut u64,
    on_chunk: &mut F,
) -> bool {
    let mut read_any = false;
    let Some(r) = pipe_slot.as_mut() else { return false };
    loop {
        match r.read(buf) {
            Ok(0) => {
                *pipe_slot = None;
                break;
            }
            Ok(n) => {
                read_any = true;
                *bytes_counter = bytes_counter.wrapping_add(n as u64);
                on_chunk(is_stderr, &buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                *pipe_slot = None;
                break;
            }
        }
    }
    read_any
}

#[cfg(not(unix))]
fn supervise_portable_pipes<F>(
    child: &mut Child,
    win_job: usize,
    on_chunk: &mut F,
) -> io::Result<SupervisedRunResult>
where
    F: FnMut(bool, &[u8]),
{
    use std::sync::mpsc;
    let out_pipe = child.stdout.take();
    let err_pipe = child.stderr.take();
    let (tx, rx) = mpsc::sync_channel::<(bool, Vec<u8>)>(64);
    let mut st_opt = None;
    std::thread::scope(|s| {
        if let Some(mut o) = out_pipe {
            let tx_o = tx.clone();
            s.spawn(move || {
                let mut b = [0u8; 32 * 1024];
                while let Ok(n) = o.read(&mut b) {
                    if n == 0 || tx_o.send((false, b[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
        }
        if let Some(mut e) = err_pipe {
            let tx_e = tx.clone();
            s.spawn(move || {
                let mut b = [0u8; 32 * 1024];
                while let Ok(n) = e.read(&mut b) {
                    if n == 0 || tx_e.send((true, b[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok((is_err, bytes)) => on_chunk(is_err, &bytes),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if st_opt.is_none()
                        && let Ok(Some(st)) = child.try_wait()
                    {
                        st_opt = Some(st);
                        // Closing the per-run Job Object terminates lingering grandchildren holding stdout/stderr open!
                        close_win_job(win_job);
                    }
                }
            }
        }
    });
    let st = match st_opt {
        Some(s) => s,
        None => {
            let s = child.wait()?;
            close_win_job(win_job);
            s
        }
    };
    Ok(SupervisedRunResult { exit_code: exit_code_from_status(st), reaped_orphan: false })
}

#[cfg(unix)]
pub(super) fn set_fd_nonblock(fd: libc::c_int, on: bool) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(
                fd,
                libc::F_SETFL,
                if on { fl | libc::O_NONBLOCK } else { fl & !libc::O_NONBLOCK },
            );
        }
    }
}

#[cfg(unix)]
pub(super) fn terminate_with_grace(
    child: &mut Child,
    pid: libc::pid_t,
    sig: libc::c_int,
    own_pgrp: bool,
    rc: i32,
) -> i32 {
    if pid > 1 {
        unsafe {
            if !own_pgrp || libc::kill(-pid, sig) != 0 {
                let _ = libc::kill(pid, sig);
            }
        }
    }
    for _ in 0..50 {
        if let Ok(Some(_)) = child.try_wait() {
            if own_pgrp && pid > 1 {
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                }
            }
            return rc;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if pid > 1 {
        unsafe {
            if !own_pgrp || libc::kill(-pid, libc::SIGKILL) != 0 {
                let _ = libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.wait();
    rc
}

#[cfg(unix)]
pub(super) fn reraise_fatal_signal(sig: libc::c_int) -> ! {
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, sig);
        let _ = libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
        libc::raise(sig);
    }
    std::process::exit(128 + sig)
}

pub(crate) fn exit_code_from_status(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

#[cfg(not(unix))]
pub(super) fn propagate_exit_status(status: ExitStatus) -> i32 {
    exit_code_from_status(status)
}

pub(crate) fn write_stdout_patient(buf: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut buf = buf;
        let mut out = io::stdout().lock();
        while !buf.is_empty() {
            if FORWARDED_SIGNAL.load(AtomicOrdering::Relaxed) != 0 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "signaled"));
            }
            match out.write(buf) {
                Ok(0) => {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "short stdout write"));
                }
                Ok(n) => {
                    STDOUT_BYTES_WRITTEN.fetch_add(n as u64, AtomicOrdering::Relaxed);
                    buf = &buf[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd =
                        libc::pollfd { fd: libc::STDOUT_FILENO, events: libc::POLLOUT, revents: 0 };
                    unsafe {
                        let _ = libc::poll(&mut pfd, 1, 100);
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        out.flush()
    }
    #[cfg(not(unix))]
    {
        let mut out = io::stdout().lock();
        out.write_all(buf)?;
        out.flush()
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
fn attach_child_to_kill_on_close_job(child: &Child) -> usize {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct IoCounters {
        counts: [u64; 6],
    }
    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        limits: [usize; 4],
    }
    unsafe extern "system" {
        fn CreateJobObjectW(
            attrs: *mut core::ffi::c_void,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn SetInformationJobObject(
            h: *mut core::ffi::c_void,
            cls: i32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(
            h: *mut core::ffi::c_void,
            proc_h: *mut core::ffi::c_void,
        ) -> i32;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    }

    unsafe {
        let h = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if h.is_null() {
            return 0;
        }
        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = 0x0000_2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        let len = std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32;
        let info_ptr: *const core::ffi::c_void = (&raw const info).cast();
        if SetInformationJobObject(h, 9, info_ptr, len) == 0 {
            let _ = CloseHandle(h);
            return 0;
        }
        let _ = AssignProcessToJobObject(h, child.as_raw_handle());
        h as usize
    }
}

#[cfg(all(windows, not(target_pointer_width = "64")))]
fn attach_child_to_kill_on_close_job(_child: &Child) -> usize {
    0
}

#[cfg(not(unix))]
fn close_win_job(job_addr: usize) {
    #[cfg(all(windows, target_pointer_width = "64"))]
    if job_addr != 0 {
        unsafe extern "system" {
            fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
        }
        unsafe {
            let _ = CloseHandle(job_addr as *mut core::ffi::c_void);
        }
    }
    #[cfg(not(all(windows, target_pointer_width = "64")))]
    let _ = job_addr;
}
