//! Cross-platform OS primitives, private `0600`/`0700` cache file operations,
//! user cache directory resolution (strictly refusing `/tmp` ramdisks), and endian readers.

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

static TEMP_SEQ: AtomicU32 = AtomicU32::new(1);
#[cfg(unix)]
static FILE_SIZE_SIG_SET: AtomicBool = AtomicBool::new(false);

macro_rules! int_at {
    ($name:ident, $ty:ty, $conv:ident, $n:literal) => {
        #[inline(always)]
        pub(crate) fn $name(b: &[u8], off: usize) -> $ty {
            <$ty>::$conv(b[off..off + $n].try_into().unwrap())
        }
    };
}
int_at!(le_u16, u16, from_le_bytes, 2);
int_at!(le_u32, u32, from_le_bytes, 4);
int_at!(le_i32, i32, from_le_bytes, 4);
int_at!(le_u64, u64, from_le_bytes, 8);

#[cfg(unix)]
#[inline]
pub(crate) fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

/// True when running setuid, setgid, or `AT_SECURE` (untrusted caller environment).
#[inline]
pub(crate) fn is_elevated_setid() -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        libc::getauxval(libc::AT_SECURE) != 0
            || libc::getuid() != libc::geteuid()
            || libc::getgid() != libc::getegid()
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    unsafe {
        libc::getuid() != libc::geteuid() || libc::getgid() != libc::getegid()
    }
    #[cfg(not(unix))]
    false
}

/// Ignore `SIGXFSZ` during internal cache/log writes so small `ulimit -f` degrades cache writes cleanly.
pub(crate) fn ignore_file_size_signal() {
    #[cfg(unix)]
    if !FILE_SIZE_SIG_SET.load(Ordering::Relaxed) {
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGXFSZ, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction != libc::SIG_IGN
            {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                FILE_SIZE_SIG_SET.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Async-signal-safe restore before `exec`ing or spawning user commands.
pub(crate) fn restore_file_size_signal() {
    #[cfg(unix)]
    if FILE_SIZE_SIG_SET.load(Ordering::Relaxed) {
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
        }
    }
}

/// Fast `memchr`-accelerated byte subslice search.
pub(crate) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let (first, limit, mut off) = (needle[0], haystack.len() - needle.len() + 1, 0usize);
    while off < limit {
        #[cfg(unix)]
        let rel = unsafe {
            let base = haystack.as_ptr().add(off);
            let found = libc::memchr(base.cast(), i32::from(first), limit - off);
            (!found.is_null()).then(|| (found as usize) - (base as usize))
        };
        #[cfg(not(unix))]
        let rel = haystack[off..limit].iter().position(|&b| b == first);
        let Some(r) = rel else { return false };
        let idx = off + r;
        if &haystack[idx..idx + needle.len()] == needle {
            return true;
        }
        off = idx + 1;
    }
    false
}

#[inline]
pub(crate) fn stdout_is_tty() -> bool {
    #[cfg(unix)]
    unsafe {
        libc::isatty(libc::STDOUT_FILENO) == 1
    }
    #[cfg(windows)]
    {
        win_handle_is_console(-11i32 as u32)
    }
    #[cfg(not(any(unix, windows)))]
    false
}

#[inline]
pub(crate) fn has_stdio_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| {
        #[cfg(unix)]
        unsafe {
            libc::isatty(libc::STDIN_FILENO) == 1
                || libc::isatty(libc::STDOUT_FILENO) == 1
                || libc::isatty(libc::STDERR_FILENO) == 1
        }
        #[cfg(windows)]
        {
            win_handle_is_console(-10i32 as u32)
                || win_handle_is_console(-11i32 as u32)
                || win_handle_is_console(-12i32 as u32)
        }
        #[cfg(not(any(unix, windows)))]
        false
    })
}

#[inline]
pub(crate) fn stdout_is_pipe_or_socket() -> bool {
    #[cfg(unix)]
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(libc::STDOUT_FILENO, &mut st) == 0
            && matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
    }
    #[cfg(windows)]
    {
        win_handle_is_pipe(-11i32 as u32)
    }
    #[cfg(not(any(unix, windows)))]
    false
}

#[cfg(windows)]
fn win_handle_is_console(std_id: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
        fn GetConsoleMode(h: *mut core::ffi::c_void, mode: *mut u32) -> i32;
    }
    unsafe {
        let h = GetStdHandle(std_id);
        if h.is_null() || h == (-1isize as *mut core::ffi::c_void) {
            return false;
        }
        let mut mode = 0u32;
        GetConsoleMode(h, &mut mode) != 0
    }
}

#[cfg(windows)]
fn win_handle_is_pipe(std_id: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
        fn GetFileType(h: *mut core::ffi::c_void) -> u32;
    }
    unsafe {
        let h = GetStdHandle(std_id);
        !h.is_null() && h != (-1isize as *mut core::ffi::c_void) && GetFileType(h) == 3
    }
}

pub(crate) fn open_nonblocking_ro(p: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    opts.open(p)
}

pub(crate) fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else { return false };
    #[cfg(unix)]
    {
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

pub(crate) fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let file = open_nonblocking_ro(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return Err(io::Error::new(ErrorKind::InvalidData, "non-regular or oversize"));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((max_bytes + 1) as u64).read_to_end(&mut buf)?;
    (buf.len() <= max_bytes)
        .then_some(buf)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "oversize"))
}

pub(crate) fn open_private_rw(path: &Path, truncate: bool) -> io::Result<File> {
    ignore_file_size_signal();
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = opts.open(path)?;
    #[cfg(unix)]
    {
        let m = f.metadata()?;
        if !m.is_file() || m.uid() != euid() {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "untrusted cache file"));
        }
        if (m.permissions().mode() & 0o777) != 0o600 {
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "non-regular cache file"));
    }
    if truncate {
        f.set_len(0)?;
    }
    Ok(f)
}

pub(crate) fn open_private_ro(path: &Path) -> Option<File> {
    open_private_ro_meta(path).map(|(f, _)| f)
}

pub(crate) fn open_private_ro_meta(path: &Path) -> Option<(File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = opts.open(path).ok()?;
    let m = f.metadata().ok().filter(|m| m.is_file())?;
    #[cfg(unix)]
    {
        if m.uid() != euid() {
            return None;
        }
        let mode = m.permissions().mode();
        // Reject group/world-writable cache files outright.
        if (mode & 0o022) != 0 {
            return None;
        }
        if (mode & 0o077) != 0 && f.set_permissions(fs::Permissions::from_mode(0o600)).is_err() {
            return None;
        }
    }
    Some((f, m))
}

pub(crate) fn open_private_temp(target: &Path, tag: &str) -> io::Result<(File, PathBuf)> {
    ignore_file_size_signal();
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = target.with_extension(format!("{tag}.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(ErrorKind::AlreadyExists, "exhausted temp slots"))
}

pub(crate) fn atomic_replace_file(staged: &Path, target: &Path) -> io::Result<()> {
    match fs::rename(staged, target) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(e) if e.kind() == ErrorKind::PermissionDenied && target.exists() => {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let retired = target.with_extension(format!("retire.{}.{seq}", std::process::id()));
            let _ = fs::remove_file(&retired);
            fs::rename(target, &retired)?;
            match fs::rename(staged, target) {
                Ok(()) => {
                    let _ = fs::remove_file(&retired);
                    Ok(())
                }
                Err(re) => {
                    let _ = fs::rename(&retired, target);
                    Err(re)
                }
            }
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn atomic_write_private(target: &Path, tag: &str, payload: &[u8]) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        create_private_dir_all(parent)?;
    }
    let (mut f, tmp) = open_private_temp(target, tag)?;
    let res = f.write_all(payload);
    drop(f);
    let res = res.and_then(|()| atomic_replace_file(&tmp, target));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[inline]
pub(crate) fn read_exact_at_file(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, buf, offset);
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let (mut rem, mut cur_off) = (buf, offset);
        while !rem.is_empty() {
            match file.seek_read(rem, cur_off) {
                Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "short read")),
                Ok(n) => (rem, cur_off) = (&mut rem[n..], cur_off.saturating_add(n as u64)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        Err(io::Error::new(ErrorKind::Unsupported, "unsupported platform"))
    }
}

#[inline]
pub(crate) fn write_all_at_file(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, buf, offset);
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let (mut rem, mut cur_off) = (buf, offset);
        while !rem.is_empty() {
            match file.seek_write(rem, cur_off) {
                Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "short write")),
                Ok(n) => (rem, cur_off) = (&rem[n..], cur_off.saturating_add(n as u64)),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        Err(io::Error::new(ErrorKind::Unsupported, "unsupported platform"))
    }
}

pub(crate) fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let dir_fd = opts.open(dir)?;
        let m = dir_fd.metadata()?;
        if !m.is_dir() || m.uid() != euid() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "untrusted or symlinked private directory",
            ));
        }
        if (m.permissions().mode() & 0o077) != 0 {
            dir_fd.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|s| !s.is_empty()).map(PathBuf::from)
}

pub(crate) fn user_home_dir() -> Option<PathBuf> {
    env_path("HOME").or_else(|| env_path("USERPROFILE")).filter(|p| p.is_absolute())
}

pub(crate) fn is_ramdisk_prefix(p: &Path) -> bool {
    ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp", "/dev/shm", "/run/shm"]
        .iter()
        .any(|x| p.starts_with(x))
}

pub(crate) fn is_safe_cache_path(p: &Path) -> bool {
    if !p.is_absolute()
        || is_ramdisk_prefix(p)
        || p.components().any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let mut anc = p;
    while !anc.exists() {
        let Some(parent) = anc.parent() else { return false };
        anc = parent;
    }
    fs::canonicalize(anc).is_ok_and(|c| !is_ramdisk_prefix(&c))
}

/// Resolves the top-level `~/.cache/ztest` base directory (parent of `v1/` and `runs/`).
pub(crate) fn cache_base_dir() -> Option<PathBuf> {
    static BASE: OnceLock<Option<PathBuf>> = OnceLock::new();
    BASE.get_or_init(|| {
        if is_elevated_setid() {
            return None;
        }
        #[cfg(unix)]
        let check_owner = |p: PathBuf| -> Option<PathBuf> {
            let cur_euid = euid();
            let mut probe = p.clone();
            loop {
                if let Ok(dm) = fs::symlink_metadata(&probe) {
                    if dm.file_type().is_symlink() {
                        return None;
                    }
                    return (dm.file_type().is_dir() && dm.uid() == cur_euid).then_some(p);
                }
                if !probe.pop() {
                    return None;
                }
            }
        };
        #[cfg(not(unix))]
        let check_owner = |p: PathBuf| -> Option<PathBuf> { Some(p) };

        if let Some(custom) = env_path("ZTEST_CACHE_DIR").filter(|p| is_safe_cache_path(p)) {
            return check_owner(custom);
        }
        if let Some(xdg) = env_path("XDG_CACHE_HOME").filter(|p| is_safe_cache_path(p)) {
            return check_owner(xdg.join("ztest"));
        }
        #[cfg(windows)]
        if let Some(la) = env_path("LOCALAPPDATA").filter(|p| p.is_absolute()) {
            return Some(la.join("ztest"));
        }
        check_owner(user_home_dir().filter(|p| is_safe_cache_path(p))?.join(".cache/ztest"))
    })
    .clone()
}

/// Returns `~/.cache/ztest/v1` (index, co-failure ledger, check stamps, singleflight).
pub(crate) fn cache_v1_dir() -> Option<PathBuf> {
    cache_base_dir().map(|b| b.join("v1"))
}

/// Returns `~/.cache/ztest/runs` (byte-exact raw spillover logs, 512 MiB LRU / 24h TTL).
pub(crate) fn runs_dir() -> Option<PathBuf> {
    cache_base_dir().map(|b| b.join("runs"))
}

#[inline]
pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs()
}

#[inline]
pub(crate) fn monotonic_nanos() -> u64 {
    #[cfg(unix)]
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) == 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
    }
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}
