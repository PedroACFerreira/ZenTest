//! Parent-death watcher (`pidfd` on Linux, `kqueue` on macOS) and abandoned-pipe detector.

#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(unix)]
use std::{
    env,
    sync::OnceLock,
    time::{Duration, Instant},
};

#[cfg(unix)]
use super::STDOUT_BYTES_WRITTEN;
#[cfg(unix)]
use std::sync::atomic::Ordering as AtomicOrdering;

#[cfg(unix)]
const DEFAULT_ORPHAN_STALL_SECS: u64 = 30;

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentWatch {
    Watched(libc::c_int),
    PollPpid(libc::pid_t),
    AlreadyDead,
    Unsupported,
}

#[cfg(unix)]
pub(crate) fn parent_watch() -> ParentWatch {
    static WATCH: OnceLock<ParentWatch> = OnceLock::new();
    *WATCH.get_or_init(open_parent_watch)
}

/// Returns `true` immediately when `STDOUT_FILENO` is a pipe/socket whose read end has closed
/// (`POLLERR | POLLHUP | POLLNVAL`). While at least one reader keeps the pipe open, returns `false`.
#[cfg(unix)]
#[inline]
pub(crate) fn stdout_pipe_reader_closed() -> bool {
    let mut pfd = libc::pollfd { fd: libc::STDOUT_FILENO, events: libc::POLLOUT, revents: 0 };
    unsafe {
        libc::poll(&mut pfd, 1, 0);
    }
    (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
}

#[cfg(unix)]
pub(crate) struct OrphanOutput {
    writer_pid: u32,
    stall_limit: Duration,
    last: Option<(bool, libc::c_int, u64)>,
    moved_at: Instant,
}

#[cfg(unix)]
impl OrphanOutput {
    pub(crate) fn new(writer_pid: u32) -> Self {
        let secs = env::var("ZTEST_ORPHAN_STALL_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&s| s > 0);
        Self {
            writer_pid,
            stall_limit: Duration::from_secs(secs.unwrap_or(DEFAULT_ORPHAN_STALL_SECS)),
            last: None,
            moved_at: Instant::now(),
        }
    }

    pub(crate) fn is_abandoned(&mut self, child_bytes_seen: u64) -> bool {
        let mut pfd = libc::pollfd { fd: libc::STDOUT_FILENO, events: libc::POLLOUT, revents: 0 };
        let mut queued: libc::c_int = 0;
        unsafe {
            libc::poll(&mut pfd, 1, 0);
            libc::ioctl(libc::STDOUT_FILENO, libc::FIONREAD, &mut queued);
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return true;
        }
        let writable = (pfd.revents & libc::POLLOUT) != 0;
        // CRITICAL: If the downstream pipe reader is STILL OPEN and the pipe buffer is NOT full
        // (`writable && queued == 0`), a legitimate reparented pipeline (`(ztest quick &) | cat`)
        // is actively waiting for our distilled summary — NEVER kill it!
        if writable && queued == 0 {
            self.moved_at = Instant::now();
            return false;
        }
        if writable && proc_in_disk_sleep(self.writer_pid) {
            self.moved_at = Instant::now();
            return false;
        }
        let activity = proc_cpu_and_io(self.writer_pid)
            .wrapping_add(STDOUT_BYTES_WRITTEN.load(AtomicOrdering::Relaxed))
            .wrapping_add(child_bytes_seen);
        let cur = Some((writable, queued, activity));
        if self.last != cur {
            self.last = cur;
            self.moved_at = Instant::now();
        }
        self.moved_at.elapsed() >= self.stall_limit
    }
}

/// Walks the entire descendant tree (`cargo` -> `cargo-nextest` -> test binaries) up to 256 PIDs.
#[cfg(target_os = "linux")]
fn linux_descendant_pids(root_pid: u32) -> Vec<u32> {
    let mut all = Vec::new();
    let mut q = VecDeque::from([root_pid]);
    while let Some(pid) = q.pop_front() {
        if all.len() >= 256 {
            break;
        }
        let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else { continue };
        for ent in rd.flatten() {
            if let Ok(txt) = fs::read_to_string(ent.path().join("children")) {
                for cpid in
                    txt.split_whitespace().filter_map(|t| t.parse::<u32>().ok()).filter(|&c| c > 0)
                {
                    if cpid != root_pid && !all.contains(&cpid) {
                        all.push(cpid);
                        q.push_back(cpid);
                    }
                }
            }
        }
    }
    all
}

#[cfg(target_os = "linux")]
fn proc_counter(pid: u32, file: &str, key: &str) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/{file}"))
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix(key)?.trim().parse().ok()))
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn proc_single_cpu_ticks(pid: u32) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let mut it = s.get(s.rfind(')')? + 2..)?.split_whitespace();
            let u: u64 = it.nth(11)?.parse().ok()?;
            Some(u.wrapping_add(it.next()?.parse().ok()?))
        })
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_in_disk_sleep(pid: u32) -> bool {
    let check_one = |p: u32| {
        fs::read_to_string(format!("/proc/{p}/stat"))
            .ok()
            .and_then(|s| s.get(s.rfind(')')? + 2..)?.chars().next())
            .is_some_and(|st| st == 'D')
    };
    check_one(pid) || linux_descendant_pids(pid).into_iter().any(check_one)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn proc_in_disk_sleep(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_cpu_and_io(pid: u32) -> u64 {
    let mut total = proc_single_cpu_ticks(pid)
        .wrapping_add(proc_counter(pid, "io", "rchar:"))
        .wrapping_add(proc_counter(pid, "io", "wchar:"));
    for cpid in linux_descendant_pids(pid) {
        total = total
            .wrapping_add(proc_single_cpu_ticks(cpid))
            .wrapping_add(proc_counter(cpid, "io", "wchar:"));
    }
    total
}

#[cfg(target_os = "macos")]
pub(crate) fn proc_cpu_and_io(pid: u32) -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct MacProcTaskInfo {
        pti_virtual_size: u64,
        pti_resident_size: u64,
        pti_total_user: u64,
        pti_total_system: u64,
        pti_threads_user: u64,
        pti_threads_system: u64,
        pti_policy: i32,
        pti_faults: i32,
        pti_pageins: i32,
        pti_cow_faults: i32,
        pti_messages_sent: i32,
        pti_messages_received: i32,
        pti_syscalls_mach: i32,
        pti_syscalls_unix: i32,
        pti_csw: i32,
        pti_threadnum: i32,
        pti_numrunning: i32,
        pti_priority: i32,
    }
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: libc::c_int,
            flv: libc::c_int,
            arg: u64,
            buf: *mut libc::c_void,
            sz: libc::c_int,
        ) -> libc::c_int;
    }
    let mut ti = MacProcTaskInfo::default();
    let need = std::mem::size_of::<MacProcTaskInfo>() as libc::c_int;
    let buf_ptr: *mut libc::c_void = (&raw mut ti).cast();
    if unsafe { proc_pidinfo(pid as libc::c_int, 4, 0, buf_ptr, need) } >= need {
        ti.pti_total_user
            .wrapping_add(ti.pti_total_system)
            .wrapping_add(ti.pti_syscalls_unix as u32 as u64)
    } else {
        0
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn proc_cpu_and_io(_pid: u32) -> u64 {
    0
}

#[cfg(target_os = "linux")]
fn is_adopted_by_reaper(ppid: libc::pid_t) -> bool {
    let me = std::process::id().to_string();
    if ppid <= 0 || !fs::read_link("/proc/self").is_ok_and(|p| p.to_str() == Some(me.as_str())) {
        return false;
    }
    if ppid == 1 {
        return fs::read_to_string("/proc/1/comm").is_ok_and(|c| {
            matches!(
                c.trim(),
                "systemd"
                    | "init"
                    | "tini"
                    | "dumb-init"
                    | "docker-init"
                    | "catatonit"
                    | "s6-svscan"
                    | "runit"
            )
        });
    }
    let Ok(cmd) = fs::read(format!("/proc/{ppid}/cmdline")) else { return false };
    let mut args = cmd.split(|&b| b == 0);
    args.next().is_some_and(|a0| a0 == b"systemd" || a0.ends_with(b"/systemd"))
        && args.any(|a| a == b"--user")
}

#[cfg(target_os = "linux")]
fn open_parent_watch() -> ParentWatch {
    unsafe {
        let ppid = libc::getppid();
        if ppid <= 0 {
            return ParentWatch::Unsupported;
        }
        if is_adopted_by_reaper(ppid) {
            return ParentWatch::AlreadyDead;
        }
        if ppid == 1 {
            return ParentWatch::Unsupported;
        }
        let fd = libc::syscall(libc::SYS_pidfd_open, ppid, libc::PIDFD_NONBLOCK as libc::c_uint);
        let fd =
            if fd < 0 { libc::syscall(libc::SYS_pidfd_open, ppid, 0 as libc::c_uint) } else { fd };
        if fd < 0 {
            return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                || libc::getppid() != ppid
            {
                ParentWatch::AlreadyDead
            } else {
                ParentWatch::PollPpid(ppid)
            };
        }
        let rfd = fd as libc::c_int;
        let fl = libc::fcntl(rfd, libc::F_GETFD);
        if fl >= 0 {
            let _ = libc::fcntl(rfd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
        }
        if libc::getppid() != ppid {
            libc::close(rfd);
            ParentWatch::AlreadyDead
        } else {
            ParentWatch::Watched(rfd)
        }
    }
}

#[cfg(target_os = "macos")]
fn open_parent_watch() -> ParentWatch {
    unsafe {
        let ppid = libc::getppid();
        if ppid <= 1 {
            return ParentWatch::AlreadyDead;
        }
        let kq = libc::kqueue();
        if kq < 0 {
            return ParentWatch::PollPpid(ppid);
        }
        let fl = libc::fcntl(kq, libc::F_GETFD);
        if fl >= 0 {
            let _ = libc::fcntl(kq, libc::F_SETFD, fl | libc::FD_CLOEXEC);
        }
        let kev = libc::kevent {
            ident: ppid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if libc::kevent(kq, &kev, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
            let esrch = std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            libc::close(kq);
            if esrch || libc::getppid() != ppid {
                ParentWatch::AlreadyDead
            } else {
                ParentWatch::PollPpid(ppid)
            }
        } else if libc::getppid() != ppid {
            libc::close(kq);
            ParentWatch::AlreadyDead
        } else {
            ParentWatch::Watched(kq)
        }
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn open_parent_watch() -> ParentWatch {
    let ppid = unsafe { libc::getppid() };
    if ppid <= 1 { ParentWatch::AlreadyDead } else { ParentWatch::PollPpid(ppid) }
}
