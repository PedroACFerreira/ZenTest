//! Headless process-group & Win32 Job Object supervision, signal/console-ctrl forwarding,
//! broken-pipe detection (including macOS XNU `POLLHUP`), FreeBSD `PROC_PDEATHSIG_CTL`, and
//! O(tree) CPU/IO hang reaping across Linux, macOS, BSD, and Windows.

use std::{
    process::{Child, Command},
    sync::{
        Once,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

use crate::sys::stdout_pipe_or_socket_kind;

static ACTIVE_CHILD_PGIDS: [AtomicI32; 8] = [const { AtomicI32::new(0) }; 8];
static FORWARDED_SIGNAL: AtomicI32 = AtomicI32::new(0);
#[cfg(windows)]
static ACTIVE_WIN_JOBS: [std::sync::atomic::AtomicIsize; 8] =
    [const { std::sync::atomic::AtomicIsize::new(0) }; 8];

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
    let sig = if ctrl_type <= 1 { 2 } else { 15 };
    FORWARDED_SIGNAL.store(sig, Ordering::Relaxed);
    for slot in &ACTIVE_WIN_JOBS {
        let raw_job = slot.load(Ordering::Acquire);
        if raw_job != 0 {
            win_job::terminate(raw_job as *mut core::ffi::c_void, (128 + sig) as u32);
        }
    }
    1
}

pub(crate) fn install_signal_forwarders() {
    #[cfg(unix)]
    HANDLERS_INSTALLED.call_once(|| unsafe {
        let _ = libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        // An inherited `SIGCHLD=SIG_IGN` auto-reaps children, so every wait would fail with `ECHILD`.
        let mut old_chld: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old_chld) == 0
            && old_chld.sa_sigaction == libc::SIG_IGN
        {
            let _ = libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        }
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
    unsafe {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let expected_ppid = libc::getpid();
        cmd.pre_exec(move || {
            let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let _ = libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
            #[cfg(target_os = "linux")]
            {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != expected_ppid {
                    libc::_exit(143);
                }
            }
            #[cfg(target_os = "freebsd")]
            {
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
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0000_0200);
}

pub(crate) struct ChildTreeGuard {
    #[cfg(windows)]
    job_handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for ChildTreeGuard {}

impl ChildTreeGuard {
    pub(crate) fn attach(child: &Child) -> Self {
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let job = win_job::create_kill_on_close(child.as_raw_handle());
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
                    win_job::terminate(job, (128 + sig) as u32);
                }
            }
            Self { job_handle: job }
        }
    }

    #[cfg(windows)]
    pub(crate) fn terminate_tree(&self, exit_code: u32) {
        if !self.job_handle.is_null() {
            win_job::terminate(self.job_handle, exit_code);
        }
    }

    #[cfg(windows)]
    pub(crate) fn sample_job_activity(&self) -> Option<u64> {
        (!self.job_handle.is_null()).then(|| win_job::query_activity(self.job_handle)).flatten()
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.job_handle.is_null() {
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
            win_job::close(self.job_handle);
            self.job_handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
mod win_job {
    use core::ffi::c_void;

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
    struct JobExtendedLimitInfo {
        basic: JobBasicLimitInfo,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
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
        fn CreateJobObjectW(sec: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            hjob: *mut c_void,
            cls: u32,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(hjob: *mut c_void, hproc: *mut c_void) -> i32;
        fn TerminateJobObject(hjob: *mut c_void, code: u32) -> i32;
        fn QueryInformationJobObject(
            hjob: *mut c_void,
            cls: u32,
            info: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    pub(super) fn create_kill_on_close(proc_handle: *mut c_void) -> *mut c_void {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                return std::ptr::null_mut();
            }
            let mut ext: JobExtendedLimitInfo = std::mem::zeroed();
            ext.basic.limit_flags = 0x0000_2000 | 0x0000_0800;
            if SetInformationJobObject(
                job,
                9,
                (&ext as *const JobExtendedLimitInfo).cast(),
                core::mem::size_of::<JobExtendedLimitInfo>() as u32,
            ) == 0
                || AssignProcessToJobObject(job, proc_handle) == 0
            {
                let _ = CloseHandle(job);
                return std::ptr::null_mut();
            }
            job
        }
    }

    pub(super) fn terminate(job: *mut c_void, exit_code: u32) {
        unsafe {
            let _ = TerminateJobObject(job, exit_code);
        }
    }

    pub(super) fn close(job: *mut c_void) {
        unsafe {
            let _ = CloseHandle(job);
        }
    }

    pub(super) fn query_activity(job: *mut c_void) -> Option<u64> {
        unsafe {
            let mut info: JobBasicAndIoAccounting = std::mem::zeroed();
            if QueryInformationJobObject(
                job,
                1,
                (&mut info as *mut JobBasicAndIoAccounting).cast(),
                core::mem::size_of::<JobBasicAndIoAccounting>() as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return None;
            }
            let ticks = info
                .total_user_time
                .saturating_add(info.total_kernel_time)
                .saturating_add(info.io.read_transfer_count >> 10)
                .saturating_add(info.io.write_transfer_count >> 10);
            (ticks > 0).then_some(ticks)
        }
    }
}

pub(crate) fn register_active_child(child_pid: u32) {
    if let Ok(pid_i32) = i32::try_from(child_pid)
        && pid_i32 > 1
    {
        if !ACTIVE_CHILD_PGIDS
            .iter()
            .any(|s| s.compare_exchange(0, pid_i32, Ordering::AcqRel, Ordering::Relaxed).is_ok())
        {
            ACTIVE_CHILD_PGIDS[0].store(pid_i32, Ordering::Release);
        }
        #[cfg(unix)]
        if let Some(sig) = received_signal() {
            unsafe {
                let _ = libc::kill(-pid_i32, sig);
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
        libc::poll(&mut pfd, 1, 0) > 0
            && (pfd.revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP)) != 0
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
        WriteFile(h, std::ptr::null(), 0, &mut written, std::ptr::null_mut()) == 0
            && matches!(GetLastError(), 109 | 232)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn stdout_pipe_queued_bytes() -> Option<i32> {
    let kind = stdout_pipe_or_socket_kind();
    if kind < 2 {
        return None;
    }
    let req = if kind == 3 { libc::TIOCOUTQ } else { libc::FIONREAD };
    let mut n: libc::c_int = 0;
    (unsafe { libc::ioctl(libc::STDOUT_FILENO, req, &mut n) } == 0).then_some(n)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn stdout_pipe_queued_bytes() -> Option<i32> {
    None
}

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
        if rc != 0 {
            return *errno_ptr() == libc::ECHILD; // Already reaped elsewhere.
        }
        info.si_pid() == (child_pid as libc::pid_t)
    }
}

#[cfg(unix)]
pub(crate) fn terminate_process_group(child_pid: u32, grace: Duration) {
    let Ok(pgid) =
        i32::try_from(child_pid).map_err(|_| ()).and_then(|p| (p > 1).then_some(p).ok_or(()))
    else {
        return;
    };
    unsafe {
        let _ = libc::kill(-pgid, libc::SIGTERM);
        let _ = libc::kill(pgid, libc::SIGTERM);
    }
    let leader_already_zombie = peek_child_exited_nowait(child_pid);
    let eff_grace =
        if leader_already_zombie { grace.min(Duration::from_millis(25)) } else { grace };
    let deadline = std::time::Instant::now() + eff_grace;
    while std::time::Instant::now() < deadline {
        if unsafe { libc::kill(-pgid, 0) != 0 } {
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
    if ACTIVE_WIN_JOBS.iter().any(|s| s.load(Ordering::Acquire) != 0) {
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

#[cfg(target_os = "linux")]
pub(crate) fn sample_process_group_activity(pgid: u32) -> Option<u64> {
    use std::fs;
    // Breadth-first worklist, doubling as the visited set. The cap limits growth, never sampling.
    let mut pids = vec![pgid];
    let (mut total, mut alive_any, mut head) = (0u64, false, 0usize);

    while head < pids.len() {
        let pid = pids[head];
        head += 1;
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some(rparen) = stat.rfind(')') else { continue };
        alive_any = true;
        let mut it = stat[rparen + 1..].split_ascii_whitespace();
        let utime = it.nth(11).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let stime = it.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        total = total.saturating_add(utime).saturating_add(stime);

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
                if let Ok(ch_txt) = fs::read_to_string(tent.path().join("children")) {
                    for tok in ch_txt.split_ascii_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>()
                            && pids.len() < 512
                            && !pids.contains(&cpid)
                        {
                            pids.push(cpid);
                        }
                    }
                }
            }
        }
    }
    alive_any.then_some(total)
}

#[cfg(target_os = "macos")]
pub(crate) fn sample_process_group_activity(pgid: u32) -> Option<u64> {
    const PROC_PGRP_ONLY: u32 = 2;
    // Sum the whole group: a busy test binary often runs under an idle `cargo` leader.
    let mut pids: [libc::pid_t; 1024] = [0; 1024];
    let filled = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            pgid,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    let count = if filled > 0 {
        (filled as usize / std::mem::size_of::<libc::pid_t>()).min(pids.len())
    } else {
        pids[0] = pgid as libc::pid_t;
        1
    };
    let (mut total, mut alive_any) = (0u64, false);
    for &pid in pids[..count].iter().filter(|&&p| p > 0) {
        unsafe {
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            if libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V2 as libc::c_int,
                (&mut info as *mut libc::rusage_info_v2).cast(),
            ) != 0
            {
                continue;
            }
            alive_any = true;
            let cpu = info.ri_user_time.saturating_add(info.ri_system_time) >> 16;
            let disk = info.ri_diskio_bytesread.saturating_add(info.ri_diskio_byteswritten) >> 10;
            total = total.saturating_add(cpu).saturating_add(disk);
        }
    }
    alive_any.then_some(total)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn sample_process_group_activity(_pgid: u32) -> Option<u64> {
    None
}
