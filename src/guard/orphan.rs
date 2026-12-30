//! Headless process-group & Win32 Job Object supervision, signal/console-ctrl forwarding,
//! broken-pipe detection (including macOS XNU `POLLHUP`), FreeBSD `PROC_PDEATHSIG_CTL`, and
//! O(tree) CPU/IO hang reaping across Linux, macOS, BSD, and Windows.
//!
//! Eliminates PID/PGID reuse hazards: on Unix, callers hold the child in un-reaped zombie state
//! (`waitid(..., WNOWAIT)`) until process-group termination + `ACTIVE_CHILD_PGID` reset finish;
//! on Windows, children are bound to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object!

use std::{
    process::{Child, Command},
    sync::{
        Once,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

use crate::sys::stdout_pipe_or_socket_kind;

static ACTIVE_CHILD_PGIDS: [AtomicI32; 8] = [
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
    AtomicI32::new(0),
];
static FORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_WIN_JOBS: [std::sync::atomic::AtomicIsize; 8] = [
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
    std::sync::atomic::AtomicIsize::new(0),
];

static HANDLERS_INSTALLED: Once = Once::new();

#[cfg(unix)]
#[inline(always)]
unsafe fn errno_ptr() -> *mut libc::c_int {
    #[cfg(any(target_os = "linux", target_os = "hurd", target_os = "emscripten"))]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        libc::__error()
    }
    #[cfg(any(target_os = "netbsd", target_os = "openbsd", target_os = "android"))]
    unsafe {
        libc::__errno()
    }
    #[cfg(any(target_os = "illumos", target_os = "solaris"))]
    unsafe {
        libc::___errno()
    }
}

#[cfg(unix)]
extern "C" fn forward_signal_handler(sig: libc::c_int) {
    let saved_errno = unsafe { *errno_ptr() };
    FORWARDED_SIGNAL.store(sig, Ordering::Relaxed);
    for slot in &ACTIVE_CHILD_PGIDS {
        let pgid = slot.load(Ordering::Acquire);
        if pgid > 1 {
            unsafe {
                let _ = libc::kill(-pgid, sig);
            }
        }
    }
    unsafe {
        *errno_ptr() = saved_errno;
    }
}

#[cfg(windows)]
unsafe extern "system" fn win_console_ctrl_handler(ctrl_type: u32) -> i32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn TerminateJobObject(hjob: *mut core::ffi::c_void, exit_code: u32) -> i32;
    }
    // 0 = CTRL_C_EVENT, 1 = CTRL_BREAK_EVENT -> SIGINT (2); 2/5/6 = CLOSE/LOGOFF/SHUTDOWN -> SIGTERM (15)
    let sig = if ctrl_type <= 1 { 2 } else { 15 };
    FORWARDED_SIGNAL.store(sig, Ordering::Relaxed);
    for slot in &ACTIVE_WIN_JOBS {
        let raw_job = slot.load(Ordering::Acquire);
        if raw_job != 0 {
            unsafe {
                let _ = TerminateJobObject(raw_job as *mut core::ffi::c_void, (128 + sig) as u32);
            }
        }
    }
    1
}

/// Installs `SIGPIPE = SIG_IGN` + async-signal-safe `SIGINT`/`SIGTERM`/`SIGHUP`/`SIGQUIT`
/// forwarders on Unix (preserving `SIG_IGN` under `nohup`!), and `SetConsoleCtrlHandler` on Windows.
pub(crate) fn install_signal_forwarders() {
    #[cfg(unix)]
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
                continue;
            }
            let _ = libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    });
    #[cfg(windows)]
    HANDLERS_INSTALLED.call_once(|| {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(win_console_ctrl_handler), 1);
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
    #[cfg(target_os = "freebsd")]
    unsafe {
        let expected_ppid = libc::getpid();
        cmd.pre_exec(move || {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            let mut sig: libc::c_int = libc::SIGTERM;
            let _ = libc::procctl(
                libc::P_PID,
                0,
                libc::PROC_PDEATHSIG_CTL,
                (&mut sig as *mut libc::c_int).cast(),
            );
            if libc::getppid() != expected_ppid {
                libc::_exit(143);
            }
            Ok(())
        });
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            Ok(())
        });
    }
}

#[cfg(windows)]
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    // `CREATE_NEW_PROCESS_GROUP` (0x0000_0200) isolates Ctrl-Break / process-group signals.
    cmd.creation_flags(0x0000_0200);
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn configure_isolated_process_group(_cmd: &mut Command) {}

/// Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`:
/// guarantees kernel-enforced teardown of the entire process tree even if `ztest.exe` crashes!
pub(crate) struct ChildTreeGuard {
    #[cfg(windows)]
    job_handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for ChildTreeGuard {}

impl ChildTreeGuard {
    pub(crate) fn attach(child: &Child) -> Self {
        #[cfg(unix)]
        {
            let _ = child;
            Self {}
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let job = win_create_kill_on_close_job(child.as_raw_handle());
            if !job.is_null() {
                for slot in &ACTIVE_WIN_JOBS {
                    if slot
                        .compare_exchange(0, job as isize, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                }
                let sig = FORWARDED_SIGNAL.load(Ordering::Acquire);
                if sig != 0 {
                    win_terminate_job(job, (128 + sig) as u32);
                }
            }
            Self { job_handle: job }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            Self {}
        }
    }

    #[cfg(windows)]
    pub(crate) fn terminate_tree(&self, exit_code: u32) {
        if !self.job_handle.is_null() {
            win_terminate_job(self.job_handle, exit_code);
        }
    }

    #[cfg(windows)]
    pub(crate) fn sample_job_activity(&self) -> Option<u64> {
        if self.job_handle.is_null() {
            return None;
        }
        win_query_job_activity(self.job_handle)
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.job_handle.is_null() {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
            }
            for slot in &ACTIVE_WIN_JOBS {
                if slot
                    .compare_exchange(
                        self.job_handle as isize,
                        0,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    break;
                }
            }
            unsafe {
                let _ = CloseHandle(self.job_handle);
            }
            self.job_handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
fn win_create_kill_on_close_job(proc_handle: *mut core::ffi::c_void) -> *mut core::ffi::c_void {
    #[repr(C)]
    struct JobBasicLimitInfo {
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
    struct IoCounters {
        read_op_count: u64,
        write_op_count: u64,
        other_op_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }
    #[repr(C)]
    struct JobExtendedLimitInfo {
        basic: JobBasicLimitInfo,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(
            sec: *mut core::ffi::c_void,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn SetInformationJobObject(
            hjob: *mut core::ffi::c_void,
            cls: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(
            hjob: *mut core::ffi::c_void,
            hproc: *mut core::ffi::c_void,
        ) -> i32;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    }
    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            return std::ptr::null_mut();
        }
        let mut ext: JobExtendedLimitInfo = std::mem::zeroed();
        // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (0x2000) | JOB_OBJECT_LIMIT_BREAKAWAY_OK (0x0800)
        ext.basic.limit_flags = 0x0000_2000 | 0x0000_0800;
        let ok_set = SetInformationJobObject(
            job,
            9, // JobObjectExtendedLimitInformation
            (&ext as *const JobExtendedLimitInfo).cast(),
            core::mem::size_of::<JobExtendedLimitInfo>() as u32,
        );
        if ok_set == 0 || AssignProcessToJobObject(job, proc_handle) == 0 {
            let _ = CloseHandle(job);
            return std::ptr::null_mut();
        }
        job
    }
}

#[cfg(windows)]
fn win_terminate_job(job: *mut core::ffi::c_void, exit_code: u32) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn TerminateJobObject(hjob: *mut core::ffi::c_void, code: u32) -> i32;
    }
    unsafe {
        let _ = TerminateJobObject(job, exit_code);
    }
}

#[cfg(windows)]
fn win_query_job_activity(job: *mut core::ffi::c_void) -> Option<u64> {
    #[repr(C)]
    struct IoCounters {
        read_op_count: u64,
        write_op_count: u64,
        other_op_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }
    #[repr(C)]
    struct JobBasicAndIoAccounting {
        total_user_time: u64,
        total_kernel_time: u64,
        this_period_user: u64,
        this_period_kernel: u64,
        total_page_faults: u32,
        total_processes: u32,
        active_processes: u32,
        total_terminated_processes: u32,
        io: IoCounters,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryInformationJobObject(
            hjob: *mut core::ffi::c_void,
            cls: u32,
            info: *mut core::ffi::c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }
    unsafe {
        let mut info: JobBasicAndIoAccounting = std::mem::zeroed();
        let ok = QueryInformationJobObject(
            job,
            1, // JobObjectBasicAndIoAccountingInformation
            (&mut info as *mut JobBasicAndIoAccounting).cast(),
            core::mem::size_of::<JobBasicAndIoAccounting>() as u32,
            std::ptr::null_mut(),
        );
        if ok == 0 {
            return None;
        }
        let ticks = info
            .total_user_time
            .saturating_add(info.total_kernel_time)
            .saturating_add(info.io.read_transfer_count >> 10)
            .saturating_add(info.io.write_transfer_count >> 10);
        // Under Wine stubs where accounting stays 0, return `None` so silent busy builds are not false-killed.
        (ticks > 0).then_some(ticks)
    }
}

pub(crate) fn register_active_child(child_pid: u32) {
    if let Ok(pid_i32) = i32::try_from(child_pid)
        && pid_i32 > 1
    {
        let mut stored = false;
        for slot in &ACTIVE_CHILD_PGIDS {
            if slot.compare_exchange(0, pid_i32, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                stored = true;
                break;
            }
        }
        if !stored {
            ACTIVE_CHILD_PGIDS[0].store(pid_i32, Ordering::Release);
        }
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

pub(crate) fn clear_active_child(child_pid: u32) {
    if let Ok(pid_i32) = i32::try_from(child_pid)
        && pid_i32 > 1
    {
        for slot in &ACTIVE_CHILD_PGIDS {
            let _ = slot.compare_exchange(pid_i32, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
    }
}

pub(crate) fn received_signal() -> Option<i32> {
    let s = FORWARDED_SIGNAL.load(Ordering::Acquire);
    (s != 0).then_some(s)
}

/// Checks whether OUR stdout (`fd 1`) is a pipe/socket whose read end has already closed (`POLLHUP`).
/// On macOS/iOS XNU, passes `events: POLLHUP` on FIFOs so `EVFILT_READ` is registered!
#[cfg(unix)]
#[inline]
pub(crate) fn stdout_poll_events(kind: u8) -> libc::c_short {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        if kind == 2 { libc::POLLHUP } else { 0 }
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = kind;
        0
    }
}

#[cfg(unix)]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    let kind = stdout_pipe_or_socket_kind();
    if kind < 2 {
        return false;
    }
    unsafe {
        let mut pfd =
            libc::pollfd { fd: libc::STDOUT_FILENO, events: stdout_poll_events(kind), revents: 0 };
        if libc::poll(&mut pfd, 1, 0) <= 0 {
            return false;
        }
        (pfd.revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP)) != 0
    }
}

#[cfg(windows)]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    if stdout_pipe_or_socket_kind() < 2 {
        return false;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
        fn WriteFile(
            h: *mut core::ffi::c_void,
            buf: *const u8,
            len: u32,
            written: *mut u32,
            ov: *mut core::ffi::c_void,
        ) -> i32;
        fn GetLastError() -> u32;
    }
    unsafe {
        let h = GetStdHandle(-11i32 as u32);
        if h.is_null() || h == (-1isize as *mut core::ffi::c_void) {
            return false;
        }
        let mut written = 0u32;
        // 0-byte `WriteFile` on an anonymous pipe returns `ERROR_BROKEN_PIPE` (109) / `ERROR_NO_DATA` (232)
        // as soon as the reader closes its pipe handle, without emitting any bytes!
        if WriteFile(h, std::ptr::null(), 0, &mut written, std::ptr::null_mut()) == 0 {
            let err = GetLastError();
            return err == 109 || err == 232;
        }
        false
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    false
}

/// Returns queued unread bytes in stdout (`FIONREAD` on FIFOs, `TIOCOUTQ` on Unix sockets).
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

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn stdout_pipe_queued_bytes() -> Option<i32> {
    None
}

/// Non-reaping exit peek (`waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)` on Unix).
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

/// Gracefully (`SIGTERM` -> `grace` -> `SIGKILL`) reaps the entire child process group `-pgid`.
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
    // If leader is ALREADY a pinned zombie, don't waste the full `grace` sleeping on `kill(-pgid, 0)`!
    let leader_already_zombie = peek_child_exited_nowait(child_pid);
    let eff_grace =
        if leader_already_zombie { grace.min(Duration::from_millis(25)) } else { grace };
    let deadline = std::time::Instant::now() + eff_grace;
    while std::time::Instant::now() < deadline {
        let group_alive = unsafe { libc::kill(-pgid, 0) == 0 };
        if !group_alive {
            return;
        }
        if !leader_already_zombie && peek_child_exited_nowait(child_pid) {
            std::thread::sleep(Duration::from_millis(10));
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGKILL);
        let _ = libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(windows)]
pub(crate) fn terminate_process_group(child_pid: u32, _grace: Duration) {
    let mut any_job = false;
    for slot in &ACTIVE_WIN_JOBS {
        if slot.load(Ordering::Acquire) != 0 {
            any_job = true;
            break;
        }
    }
    if any_job {
        return;
    }
    let _ = Command::new("taskkill")
        .args(["/PID", &child_pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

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
#[allow(dead_code)]
pub(crate) fn kill_lingering_pgrp_while_pinned(_child_pid: u32) {}

/// O(tree_size) Linux CPU + I/O sampler via `/proc/<pid>/task/*/children` + `/proc/<pid>/stat` + `/proc/<pid>/io`!
/// Reads ~3 files per active child instead of scanning 5,000+ host PIDs in `/proc` (`1,000x` lower swarm load!).
#[cfg(target_os = "linux")]
pub(crate) fn sample_process_group_activity(pgid: u32) -> Option<u64> {
    use std::fs;
    let mut queue = Vec::with_capacity(16);
    let mut visited = Vec::with_capacity(16);
    queue.push(pgid);
    visited.push(pgid);

    let mut total = 0u64;
    let mut alive_any = false;
    let mut head = 0usize;

    while head < queue.len() && visited.len() < 128 {
        let pid = queue[head];
        head += 1;

        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rparen) = stat.rfind(')')
        {
            alive_any = true;
            // Fields after `) `: 0=state, 1=ppid, 2=pgrp, ..., 11=utime, 12=stime
            let mut it = stat[rparen + 1..].split_ascii_whitespace();
            let utime = it.nth(11).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let stime = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            total = total.saturating_add(utime).saturating_add(stime);
        } else {
            continue;
        }

        if let Ok(io_txt) = fs::read_to_string(format!("/proc/{pid}/io")) {
            for line in io_txt.lines() {
                if let Some(v) = line
                    .strip_prefix("rchar: ")
                    .or_else(|| line.strip_prefix("wchar: "))
                    .or_else(|| line.strip_prefix("read_bytes: "))
                    .or_else(|| line.strip_prefix("write_bytes: "))
                    && let Ok(n) = v.trim_ascii().parse::<u64>()
                {
                    total = total.saturating_add(n >> 10);
                }
            }
        }

        if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
            for tent in tasks.flatten() {
                let cpath = tent.path().join("children");
                if let Ok(ch_txt) = fs::read_to_string(cpath) {
                    for tok in ch_txt.split_ascii_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>()
                            && !visited.contains(&cpid)
                            && visited.len() < 128
                        {
                            visited.push(cpid);
                            queue.push(cpid);
                        }
                    }
                }
            }
        }
    }

    alive_any.then_some(total)
}

/// macOS `proc_pid_rusage(RUSAGE_INFO_V2)` CPU + disk I/O activity sampler!
#[cfg(target_os = "macos")]
pub(crate) fn sample_process_group_activity(pgid: u32) -> Option<u64> {
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let rc = libc::proc_pid_rusage(
            pgid as libc::c_int,
            libc::RUSAGE_INFO_V2 as libc::c_int,
            (&mut info as *mut libc::rusage_info_v2).cast(),
        );
        if rc != 0 {
            return None;
        }
        let cpu = info.ri_user_time.saturating_add(info.ri_system_time) >> 16;
        let disk = info.ri_diskio_bytesread.saturating_add(info.ri_diskio_byteswritten) >> 10;
        Some(cpu.saturating_add(disk))
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn sample_process_group_activity(_pgid: u32) -> Option<u64> {
    None
}
