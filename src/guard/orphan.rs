#![cfg_attr(not(unix), allow(dead_code))]
//! Headless process-group supervision, signal forwarding, broken-pipe detection, and
//! CPU/IO-silent hang reaping across Linux, macOS, and Windows.
//!
//! Eliminates PID/PGID reuse hazards: callers hold the child in un-reaped zombie state
//! (`waitid(..., WNOWAIT)`) until process-group termination + `ACTIVE_CHILD_PGID` reset finish!

use std::{
    process::Command,
    sync::atomic::{AtomicI32, Ordering},
    time::Duration,
};

use crate::sys::stdout_pipe_or_socket_kind;

static ACTIVE_CHILD_PGID: AtomicI32 = AtomicI32::new(0);
static FORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
static HANDLERS_INSTALLED: std::sync::Once = std::sync::Once::new();

#[cfg(unix)]
#[inline(always)]
unsafe fn errno_ptr() -> *mut libc::c_int {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        libc::__error()
    }
    #[cfg(target_os = "netbsd")]
    unsafe {
        libc::__errno()
    }
}

#[cfg(unix)]
extern "C" fn forward_signal_handler(sig: libc::c_int) {
    // Preserve thread-local `errno` across async signal delivery!
    let saved_errno = unsafe { *errno_ptr() };
    FORWARDED_SIGNAL.store(sig, Ordering::Relaxed);
    let pgid = ACTIVE_CHILD_PGID.load(Ordering::Acquire);
    if pgid > 1 {
        unsafe {
            let _ = libc::kill(-pgid, sig);
        }
    }
    unsafe {
        *errno_ptr() = saved_errno;
    }
}

/// Installs `SIGPIPE = SIG_IGN` at startup so closed downstream agent pipes never trigger
/// uncontrolled abrupt process death mid-cache-write, and installs async-signal-safe
/// `SIGINT` / `SIGTERM` / `SIGHUP` / `SIGQUIT` forwarders (preserving `SIG_IGN` under `nohup`!).
#[cfg(unix)]
pub(crate) fn install_signal_forwarders() {
    HANDLERS_INSTALLED.call_once(|| unsafe {
        let _ = libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = forward_signal_handler as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            let mut old_sa: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old_sa) == 0
                && old_sa.sa_sigaction == libc::SIG_IGN
            {
                // Preserve `SIG_IGN` (e.g. `SIGHUP` under `nohup`)!
                continue;
            }
            let _ = libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    });
}

#[cfg(unix)]
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    #[cfg(target_os = "linux")]
    unsafe {
        let expected_ppid = libc::getpid();
        cmd.pre_exec(move || {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != expected_ppid {
                libc::_exit(143);
            }
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn install_signal_forwarders() {}

#[cfg(not(unix))]
pub(crate) fn configure_isolated_process_group(_cmd: &mut Command) {}

pub(crate) fn register_active_child(child_pid: u32) {
    if let Ok(pid_i32) = i32::try_from(child_pid)
        && pid_i32 > 1
    {
        ACTIVE_CHILD_PGID.store(pid_i32, Ordering::Release);
        // If a signal arrived just BEFORE `ACTIVE_CHILD_PGID` was stored, forward it immediately!
        #[cfg(unix)]
        {
            let sig = FORWARDED_SIGNAL.load(Ordering::Acquire);
            if sig != 0 {
                unsafe {
                    let _ = libc::kill(-pid_i32, sig);
                }
            }
        }
    }
}

pub(crate) fn clear_active_child() {
    ACTIVE_CHILD_PGID.store(0, Ordering::Release);
}

pub(crate) fn received_signal() -> Option<i32> {
    let s = FORWARDED_SIGNAL.load(Ordering::Acquire);
    (s != 0).then_some(s)
}

/// Checks whether OUR stdout (`fd 1`) is a pipe/socket whose read end has already closed (`POLLHUP`).
#[cfg(unix)]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    let kind = stdout_pipe_or_socket_kind();
    if kind < 2 {
        return false;
    }
    unsafe {
        let mut pfd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: 0,
            revents: 0,
        };
        if libc::poll(&mut pfd, 1, 0) <= 0 {
            return false;
        }
        (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0
            || ((pfd.revents & libc::POLLHUP) != 0 && (pfd.revents & libc::POLLOUT) == 0)
    }
}

#[cfg(not(unix))]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    let _ = stdout_pipe_or_socket_kind();
    false
}

/// Returns queued unread bytes in stdout (`FIONREAD` on FIFOs, `TIOCOUTQ` on Unix sockets) so
/// backpressure stalls distinguish a genuinely slow reader (`delta != 0`) from a wedged caller!
#[cfg(target_os = "linux")]
pub(crate) fn stdout_pipe_queued_bytes() -> Option<i32> {
    let kind = stdout_pipe_or_socket_kind();
    if kind < 2 {
        return None;
    }
    let req = if kind == 3 { libc::TIOCOUTQ } else { libc::FIONREAD };
    let mut n: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, req, &mut n) };
    (rc == 0).then_some(n)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn stdout_pipe_queued_bytes() -> Option<i32> {
    None
}

/// Non-reaping exit peek (`waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)` on Unix):
/// Returns `true` as soon as the child exits while KEEPING the zombie pinned in the kernel
/// process table so its PID/PGID (`child_pid`) can NEVER be recycled before we signal `-child_pid`!
#[cfg(unix)]
pub(crate) fn peek_child_exited_nowait(child_pid: u32) -> bool {
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            child_pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        rc == 0 && info.si_pid() == (child_pid as libc::pid_t)
    }
}

/// Gracefully (`SIGTERM` -> `grace` -> `SIGKILL`) reaps the entire child process group `-pgid`
/// AND direct `pgid` BEFORE the caller reaps the pinned zombie via `child.wait()`.
#[cfg(unix)]
pub(crate) fn terminate_process_group(child_pid: u32, grace: Duration) {
    let Ok(pgid) = i32::try_from(child_pid) else {
        return;
    };
    if pgid <= 1 {
        return;
    }
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGTERM);
        let _ = libc::kill(pgid, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + grace;
    while std::time::Instant::now() < deadline {
        // Check if any non-zombie member of `-pgid` is still alive (`peek_child_exited_nowait`
        // tells us if leader is already a zombie; if leader is already a zombie and no other member
        // exists, we can send SIGKILL immediately or finish).
        let group_alive = unsafe { libc::kill(-pgid, 0) == 0 };
        if !group_alive {
            return;
        }
        // If leader itself already exited (zombie), give background grandchildren at most 50ms
        // before SIGKILLing lingering leaked daemons!
        if peek_child_exited_nowait(child_pid) {
            std::thread::sleep(Duration::from_millis(15));
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGKILL);
        let _ = libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(windows)]
pub(crate) fn terminate_process_group(child_pid: u32, _grace: Duration) {
    let _ = Command::new("taskkill")
        .args(["/PID", &child_pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Sends `SIGKILL` to any lingering background grandchild left in `-child_pid` right after a normal
/// child exit (called BEFORE `child.wait()` reaps the zombie so `child_pid` is guaranteed unrecycled!).
#[cfg(unix)]
pub(crate) fn kill_lingering_pgrp_while_pinned(child_pid: u32) {
    if let Ok(pgid) = i32::try_from(child_pid)
        && pgid > 1
    {
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_lingering_pgrp_while_pinned(_child_pid: u32) {}

/// Samples total CPU ticks + read/write I/O bytes across all processes in process group `pgid`
/// or descending from `pgid` in a single allocation-light `/proc` pass (rate-limited by caller to <= 1 Hz).
#[cfg(target_os = "linux")]
pub(crate) fn sample_process_group_activity(pgid: u32) -> Option<u64> {
    use std::{collections::HashSet, fs};
    let rd = fs::read_dir("/proc").ok()?;
    let mut raw_procs: Vec<(u32, u32, u32, u64)> = Vec::with_capacity(64);
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = s.parse::<u32>() else { continue };
        let Ok(stat) = fs::read_to_string(format!("/proc/{s}/stat")) else { continue };
        let Some(rparen) = stat.rfind(')') else { continue };
        let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
        if fields.len() < 13 {
            continue;
        }
        let ppid = fields[1].parse::<u32>().unwrap_or(0);
        let pgrp = fields[2].parse::<u32>().unwrap_or(0);
        let utime = fields[11].parse::<u64>().unwrap_or(0);
        let stime = fields[12].parse::<u64>().unwrap_or(0);
        let cputicks = utime.saturating_add(stime);
        raw_procs.push((pid, ppid, pgrp, cputicks));
    }

    let mut matched: HashSet<u32> = HashSet::with_capacity(8);
    for &(pid, _, pgrp, _) in &raw_procs {
        if pid == pgid || pgrp == pgid {
            matched.insert(pid);
        }
    }
    loop {
        let mut grew = false;
        for &(pid, ppid, _, _) in &raw_procs {
            if !matched.contains(&pid) && matched.contains(&ppid) {
                matched.insert(pid);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    if matched.is_empty() {
        return None;
    }

    let mut total = 0u64;
    for &(pid, _, _, ticks) in &raw_procs {
        if matched.contains(&pid) {
            total = total.saturating_add(ticks);
            if let Ok(io_txt) = fs::read_to_string(format!("/proc/{pid}/io")) {
                for line in io_txt.lines() {
                    if let Some(v) = line
                        .strip_prefix("rchar: ")
                        .or_else(|| line.strip_prefix("wchar: "))
                        .or_else(|| line.strip_prefix("read_bytes: "))
                        .or_else(|| line.strip_prefix("write_bytes: "))
                        && let Ok(n) = v.trim().parse::<u64>()
                    {
                        total = total.saturating_add(n >> 10);
                    }
                }
            }
        }
    }
    Some(total)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn sample_process_group_activity(_pgid: u32) -> Option<u64> {
    None
}
