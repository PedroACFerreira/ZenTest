//! Cross-platform OS primitives, private `0600`/`0700` cache file operations,
//! user cache/config directory resolution (strictly refusing `/tmp` ramdisks), Windows/Unix file IDs,
//! bounded non-hanging locks, OS CSPRNG, and endian helpers.

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::simd::find_byte;

static TEMP_SEQ: AtomicU32 = AtomicU32::new(1);
static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);
#[cfg(unix)]
static CACHED_EUID: AtomicU32 = AtomicU32::new(u32::MAX);
static CACHED_SETID: AtomicU8 = AtomicU8::new(0);
static STDOUT_KIND: AtomicU8 = AtomicU8::new(0);
static STDIN_PIPED: AtomicU8 = AtomicU8::new(0);
#[cfg(unix)]
static FILE_SIZE_SIG_SET: AtomicBool = AtomicBool::new(false);
static VALIDATED_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[inline(always)]
pub(crate) fn le_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

#[cfg(unix)]
#[inline]
pub(crate) fn euid() -> u32 {
    let cached = CACHED_EUID.load(Ordering::Relaxed);
    if cached != u32::MAX {
        return cached;
    }
    let v = unsafe { libc::geteuid() };
    CACHED_EUID.store(v, Ordering::Relaxed);
    v
}

#[inline]
fn is_elevated_setid() -> bool {
    let cached = CACHED_SETID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached == 2;
    }
    #[cfg(unix)]
    let elevated = unsafe {
        let eu = euid();
        let base = libc::getuid() != eu || libc::getgid() != libc::getegid();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let extra = libc::getauxval(libc::AT_SECURE) != 0;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        let extra = libc::issetugid() != 0;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        let extra = false;
        base || extra
    };
    #[cfg(not(unix))]
    let elevated = false;
    CACHED_SETID.store(if elevated { 2 } else { 1 }, Ordering::Relaxed);
    elevated
}

fn ignore_file_size_signal() {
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

pub(crate) fn restore_file_size_signal() {
    #[cfg(unix)]
    if FILE_SIZE_SIG_SET.swap(false, Ordering::Relaxed) {
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
        }
    }
}

#[inline]
pub(crate) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let (first, last, nlen) = (needle[0], needle[needle.len() - 1], needle.len());
    let limit = haystack.len() - nlen + 1;
    let mut off = 0usize;
    while off < limit {
        let Some(r) = find_byte(&haystack[off..limit], first) else {
            return false;
        };
        let idx = off + r;
        if haystack[idx + nlen - 1] == last && &haystack[idx..idx + nlen] == needle {
            return true;
        }
        off = idx + 1;
    }
    false
}

/// Returns `2` if `STDOUT` is a FIFO/pipe, `3` if a socket, or `1` otherwise.
#[inline]
pub(crate) fn stdout_pipe_or_socket_kind() -> u8 {
    let cached = STDOUT_KIND.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    #[cfg(unix)]
    let kind = {
        use std::{mem::ManuallyDrop, os::unix::fs::FileTypeExt, os::unix::io::FromRawFd};
        let f = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDOUT_FILENO) });
        f.metadata().map_or(1, |m| {
            let ft = m.file_type();
            if ft.is_fifo() {
                2
            } else if ft.is_socket() {
                3
            } else {
                1
            }
        })
    };
    #[cfg(windows)]
    let kind = if win_std_handle_file_type(-11i32 as u32) == 3 { 2 } else { 1 };
    STDOUT_KIND.store(kind, Ordering::Relaxed);
    kind
}

/// Cached single-syscall check for whether `STDIN` carries piped/socket/non-empty file input.
#[inline]
pub(crate) fn stdin_is_piped_or_nonempty() -> bool {
    let cached = STDIN_PIPED.load(Ordering::Relaxed);
    if cached != 0 {
        return cached == 2;
    }
    #[cfg(unix)]
    let piped = {
        use std::{mem::ManuallyDrop, os::unix::fs::FileTypeExt, os::unix::io::FromRawFd};
        let f = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDIN_FILENO) });
        f.metadata().is_ok_and(|m| {
            let ft = m.file_type();
            if ft.is_file() {
                return m.len() > 0;
            }
            if !(ft.is_fifo() || ft.is_socket()) {
                return false;
            }
            // Agent harnesses and CI runners routinely attach a closed empty pipe (`POLLHUP`, 0 bytes)
            // to `stdin`; treat an already-EOF empty pipe like `/dev/null` so singleflight coalesces!
            unsafe {
                let mut pfd =
                    libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
                let rc = libc::poll(&mut pfd, 1, 0);
                if rc == 0 {
                    true
                } else if rc < 0 || (pfd.revents & libc::POLLNVAL) != 0 {
                    false
                } else if (pfd.revents & libc::POLLHUP) != 0 {
                    #[cfg(not(target_os = "illumos"))]
                    {
                        let mut avail: libc::c_int = 0;
                        libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut avail) == 0
                            && avail > 0
                    }
                    #[cfg(target_os = "illumos")]
                    {
                        (pfd.revents & libc::POLLIN) != 0
                    }
                } else {
                    true
                }
            }
        })
    };
    #[cfg(windows)]
    let piped = unsafe {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
            fn GetFileSizeEx(h: *mut core::ffi::c_void, sz: *mut i64) -> i32;
            fn PeekNamedPipe(
                h: *mut core::ffi::c_void,
                buf: *mut core::ffi::c_void,
                sz: u32,
                read: *mut u32,
                avail: *mut u32,
                left: *mut u32,
            ) -> i32;
        }
        let h = GetStdHandle(-10i32 as u32);
        match win_std_handle_file_type(-10i32 as u32) {
            3 => {
                PeekNamedPipe(
                    h,
                    core::ptr::null_mut(),
                    0,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                ) != 0
            }
            1 => {
                let mut sz = 0i64;
                GetFileSizeEx(h, &mut sz) != 0 && sz > 0
            }
            _ => false,
        }
    };
    STDIN_PIPED.store(if piped { 2 } else { 1 }, Ordering::Relaxed);
    piped
}

#[cfg(windows)]
fn win_std_handle_file_type(std_id: u32) -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
        fn GetFileType(h: *mut core::ffi::c_void) -> u32;
    }
    unsafe {
        let h = GetStdHandle(std_id);
        if h.is_null() || h == (-1isize as *mut core::ffi::c_void) { 0 } else { GetFileType(h) }
    }
}

pub(crate) fn try_lock_bounded(file: &File, max_wait: Duration) -> bool {
    if file.try_lock().is_ok() {
        return true;
    }
    let deadline = Instant::now() + max_wait;
    let mut sleep_ms = 1u64;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(sleep_ms));
        if file.try_lock().is_ok() {
            return true;
        }
        sleep_ms = (sleep_ms * 2).min(16);
    }
    false
}

pub(crate) fn is_local_mmap_safe_fs(file: &File, path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = path;
        unsafe {
            let mut sfs: libc::statfs = std::mem::zeroed();
            libc::fstatfs(file.as_raw_fd(), &mut sfs) == 0
                && !matches!(
                    // `f_type` is a signed 32-bit word on `i686`: widening directly would sign-extend.
                    sfs.f_type as u32,
                    0x6969
                        | 0x517b
                        | 0xfe534d42
                        | 0xff534d42
                        | 0x65735546
                        | 0x65735543
                        | 0x01021997
                        | 0x00c36400
                        | 0x5346414f
                        | 0x73757245
                        | 0x786f4256 // vboxsf
                        | 0x0bd00bd0 // Lustre
                        | 0x47504653 // GPFS (virtiofs reports the FUSE magic above)
                )
        }
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::fd::AsRawFd;
        let _ = path;
        unsafe {
            let mut sfs: libc::statfs = std::mem::zeroed();
            if libc::fstatfs(file.as_raw_fd(), &mut sfs) != 0 {
                return false;
            }
            let raw: &[u8] = core::slice::from_raw_parts(
                sfs.f_fstypename.as_ptr().cast::<u8>(),
                sfs.f_fstypename.len(),
            );
            let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
            ![
                "nfs", "smb", "cifs", "afp", "fuse", "osxfuse", "macfuse", "webdav", "virtiofs",
                "vboxsf", "vboxvfs", "lustre", "gpfs",
            ]
            .iter()
            .any(|p| name.starts_with(p.as_bytes()))
        }
    }
    #[cfg(target_os = "netbsd")]
    {
        use std::os::fd::AsRawFd;
        let _ = path;
        unsafe {
            let mut sfs: libc::statvfs = std::mem::zeroed();
            if libc::fstatvfs(file.as_raw_fd(), &mut sfs) != 0 {
                return false;
            }
            let raw: &[u8] = core::slice::from_raw_parts(
                sfs.f_fstypename.as_ptr().cast::<u8>(),
                sfs.f_fstypename.len(),
            );
            let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
            ![
                "nfs", "smbfs", "cifs", "afp", "puffs", "fuse", "webdav", "virtiofs", "vboxsf",
                "lustre", "gpfs",
            ]
            .iter()
            .any(|p| name.starts_with(p.as_bytes()))
        }
    }
    #[cfg(windows)]
    {
        let _ = file;
        let b = path.as_os_str().as_encoded_bytes();
        !(b.starts_with(b"\\\\") && !b.starts_with(b"\\\\?\\") || b.starts_with(b"\\\\?\\UNC\\"))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        windows
    )))]
    {
        let _ = (file, path);
        false
    }
}

#[cfg(unix)]
fn validate_and_tighten_private_file(f: &File) -> io::Result<fs::Metadata> {
    let m = f.metadata()?;
    if !m.is_file() || m.uid() != euid() {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "untrusted cache file"));
    }
    let mode = m.permissions().mode();
    if (mode & 0o022) != 0 || ((mode & 0o077) != 0 && m.nlink() > 1) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unsafe group/world or hardlinked cache file permissions",
        ));
    }
    if (mode & 0o777) != 0o600 && m.nlink() <= 1 {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(m)
}

pub(crate) fn open_private_rw(path: &Path, truncate: bool) -> io::Result<File> {
    ignore_file_size_signal();
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                ensure_private_dir_cached(parent)?;
            }
            opts.open(path)?
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    validate_and_tighten_private_file(&f)?;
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
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let f = opts.open(path).ok()?;
    #[cfg(unix)]
    let m = validate_and_tighten_private_file(&f).ok()?;
    #[cfg(not(unix))]
    let m = f.metadata().ok().filter(|m| m.is_file())?;
    Some((f, m))
}

pub(crate) fn open_private_temp(target: &Path, tag: &str) -> io::Result<(File, PathBuf)> {
    ignore_file_size_signal();
    let pid = std::process::id();
    for attempt in 0..16u8 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = os_csprng_u64() as u32;
        let tmp = target.with_extension(format!("{tag}.tmp.{pid}.{seq}.{nonce:08x}"));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        match opts.open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == ErrorKind::NotFound && attempt == 0 => {
                if let Some(parent) = target.parent() {
                    ensure_private_dir_cached(parent)?;
                }
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(ErrorKind::AlreadyExists, "exhausted temp slots"))
}

pub(crate) fn atomic_replace_file(staged: &Path, target: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(staged, target)
    }
    #[cfg(windows)]
    {
        for attempt in 0..6u8 {
            match fs::rename(staged, target) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let raw = e.raw_os_error().unwrap_or(0);
                    if (raw == 5 || raw == 32 || raw == 33) && attempt < 5 {
                        std::thread::sleep(Duration::from_millis(1 << attempt));
                        continue;
                    }
                    if (raw == 5 || raw == 32) && target.exists() {
                        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                        let retired =
                            target.with_extension(format!("retire.{}.{seq}", std::process::id()));
                        let _ = fs::remove_file(&retired);
                        if fs::rename(target, &retired).is_ok() {
                            match fs::rename(staged, target) {
                                Ok(()) => {
                                    let _ = fs::remove_file(&retired);
                                    return Ok(());
                                }
                                Err(re) => {
                                    let _ = fs::rename(&retired, target);
                                    return Err(re);
                                }
                            }
                        }
                    }
                    return Err(e);
                }
            }
        }
        fs::rename(staged, target)
    }
}

pub(crate) fn atomic_write_private(target: &Path, tag: &str, payload: &[u8]) -> io::Result<()> {
    let (mut f, tmp) = open_private_temp(target, tag)?;
    let res = f.write_all(payload);
    drop(f);
    let res = res.and_then(|()| atomic_replace_file(&tmp, target));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn atomic_write_public_file(target: &Path, tag: &str, payload: &[u8]) -> io::Result<()> {
    let Some(parent) = target.parent() else {
        return Err(io::Error::new(ErrorKind::InvalidInput, "missing parent dir"));
    };
    let stop_root = user_home_dir();
    let mut via_symlink = false;
    for anc in parent.ancestors() {
        if anc.as_os_str().is_empty()
            || stop_root.as_deref() == Some(anc)
            || anc.parent().is_some_and(|p| p.parent().is_none())
        {
            break;
        }
        if let Ok(m) = fs::symlink_metadata(anc)
            && m.file_type().is_symlink()
        {
            // Dotfile managers link `~/.claude` and friends; only the user's own links are trusted.
            if !owned_by_us(&m) {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "refusing parent directory symlinked by another user",
                ));
            }
            via_symlink = true;
        }
    }
    fs::create_dir_all(parent)?;
    // Write through the resolved folder, so a link swapped later cannot redirect the file.
    let real_parent = if via_symlink { fs::canonicalize(parent)? } else { parent.to_path_buf() };
    let real_meta = fs::symlink_metadata(&real_parent)?;
    if real_meta.file_type().is_symlink() || (via_symlink && !owned_by_us(&real_meta)) {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "untrusted parent directory"));
    }
    let target = &real_parent.join(target.file_name().ok_or(ErrorKind::InvalidInput)?);
    if fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "refusing symlinked target file"));
    }
    let (mut f, tmp) = open_private_temp(target, tag)?;
    let res = f.write_all(payload);
    #[cfg(unix)]
    if res.is_ok() {
        let _ = f.set_permissions(fs::Permissions::from_mode(0o644));
    }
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
}

pub(crate) fn ensure_private_dir_cached(dir: &Path) -> io::Result<()> {
    if let Ok(g) = VALIDATED_DIRS.lock()
        && g.iter().any(|p| p == dir)
    {
        return Ok(());
    }
    create_private_dir_all(dir)?;
    if let Ok(mut g) = VALIDATED_DIRS.lock()
        && g.len() < 24
        && !g.iter().any(|p| p == dir)
    {
        g.push(dir.to_path_buf());
    }
    Ok(())
}

pub(crate) fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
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
    ["HOME", "USERPROFILE"].iter().find_map(|k| env_path(k).filter(|p| p.is_absolute()))
}

#[cfg(unix)]
fn owned_by_us(m: &fs::Metadata) -> bool {
    m.uid() == euid()
}

#[cfg(not(unix))]
fn owned_by_us(_: &fs::Metadata) -> bool {
    true
}

/// `~/.cache`, resolved once when the user made it a symlink (say, to a bigger disk).
fn user_cache_home() -> Option<PathBuf> {
    let dir = user_home_dir().filter(|p| is_safe_cache_path(p))?.join(".cache");
    let Ok(link) = fs::symlink_metadata(&dir) else { return Some(dir) };
    if !link.file_type().is_symlink() {
        return Some(dir);
    }
    let real = strip_windows_verbatim(fs::canonicalize(&dir).ok()?);
    let trusted = owned_by_us(&link)
        && fs::metadata(&real).is_ok_and(|m| owned_by_us(&m))
        && is_safe_cache_path(&real);
    trusted.then_some(real)
}

pub(crate) fn user_config_dir() -> Option<PathBuf> {
    if let Some(custom) = env_path("ZTEST_CONFIG_DIR").filter(|p| is_safe_cache_path(p)) {
        return Some(custom);
    }
    #[cfg(windows)]
    if let Some(appdata) = env_path("APPDATA").filter(|p| is_safe_cache_path(p)) {
        return Some(appdata.join("ztest"));
    }
    if let Some(xdg) = env_path("XDG_CONFIG_HOME").filter(|p| is_safe_cache_path(p)) {
        return Some(xdg.join("ztest"));
    }
    Some(user_home_dir()?.join(".config").join("ztest"))
}

fn is_ramdisk_prefix(p: &Path) -> bool {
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

struct CacheDirs {
    base: PathBuf,
    v1: PathBuf,
    runs: PathBuf,
}

fn resolved_cache_dirs() -> Option<&'static CacheDirs> {
    static DIRS: OnceLock<Option<CacheDirs>> = OnceLock::new();
    DIRS.get_or_init(|| {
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

        let base =
            if let Some(custom) = env_path("ZTEST_CACHE_DIR").filter(|p| is_safe_cache_path(p)) {
                check_owner(custom)?
            } else if let Some(xdg) = env_path("XDG_CACHE_HOME").filter(|p| is_safe_cache_path(p)) {
                check_owner(xdg.join("ztest"))?
            } else {
                #[cfg(windows)]
                if let Some(la) = env_path("LOCALAPPDATA").filter(|p| is_safe_cache_path(p)) {
                    let base = la.join("ztest");
                    let v1 = base.join("v1");
                    let runs = base.join("runs");
                    return Some(CacheDirs { base, v1, runs });
                }
                check_owner(user_cache_home()?.join("ztest"))?
            };
        let v1 = base.join("v1");
        let runs = base.join("runs");
        Some(CacheDirs { base, v1, runs })
    })
    .as_ref()
}

#[inline]
pub(crate) fn cache_base_dir_ref() -> Option<&'static Path> {
    resolved_cache_dirs().map(|d| d.base.as_path())
}

#[inline]
pub(crate) fn cache_v1_dir_ref() -> Option<&'static Path> {
    resolved_cache_dirs().map(|d| d.v1.as_path())
}

#[inline]
pub(crate) fn runs_dir_ref() -> Option<&'static Path> {
    resolved_cache_dirs().map(|d| d.runs.as_path())
}

pub(crate) fn path_unique_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = fs::metadata(path).ok()?;
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    win_path_file_id(path)
}

fn file_handle_unique_id(file: &File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = file.metadata().ok()?;
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        win_raw_handle_file_id(file.as_raw_handle())
    }
}

#[cfg(windows)]
fn win_raw_handle_file_id(handle: *mut core::ffi::c_void) -> Option<(u64, u64)> {
    #[repr(C)]
    struct ByHandleFileInfo {
        file_attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h: *mut core::ffi::c_void,
            info: *mut ByHandleFileInfo,
        ) -> i32;
    }
    unsafe {
        let mut info: ByHandleFileInfo = std::mem::zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return None;
        }
        let idx = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
        (idx != 0).then_some((info.volume_serial_number as u64, idx))
    }
}

#[cfg(windows)]
fn win_path_file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *mut core::ffi::c_void,
            disp: u32,
            flags: u32,
            tmpl: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        let h = CreateFileW(
            wide.as_ptr(),
            0,
            0x0000_0001 | 0x0000_0002 | 0x0000_0004,
            std::ptr::null_mut(),
            3,
            0x0200_0000,
            std::ptr::null_mut(),
        );
        if h.is_null() || h == (-1isize as *mut core::ffi::c_void) {
            return None;
        }
        let id = win_raw_handle_file_id(h);
        CloseHandle(h);
        id
    }
}

pub(crate) fn same_handle_and_path(file: &File, path: &Path) -> bool {
    if let (Some(hid), Some(pid)) = (file_handle_unique_id(file), path_unique_id(path)) {
        return hid == pid;
    }
    #[cfg(not(unix))]
    if let (Ok(fm), Ok(pm)) = (file.metadata(), fs::metadata(path)) {
        return fm.len() == pm.len() && fm.modified().ok() == pm.modified().ok();
    }
    false
}

pub(crate) fn same_file_identity(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Some(ia), Some(ib)) = (path_unique_id(a), path_unique_id(b)) {
        return ia == ib;
    }
    #[cfg(not(unix))]
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

#[cfg(windows)]
pub(crate) fn strip_windows_verbatim(p: PathBuf) -> PathBuf {
    if let Some(s) = p.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

#[cfg(not(windows))]
#[inline(always)]
pub(crate) fn strip_windows_verbatim(p: PathBuf) -> PathBuf {
    p
}

#[inline]
pub(crate) fn now_epoch_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_millis() as u64
}

/// Fills `buf` from the operating system CSPRNG (`getrandom` / `/dev/urandom` / `BCryptGenRandom`).
pub(crate) fn fill_os_random(buf: &mut [u8]) -> bool {
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) == buf.len() as isize
            && buf.iter().any(|&b| b != 0)
        {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::io::Read as _;
        OpenOptions::new()
            .read(true)
            .open("/dev/urandom")
            .is_ok_and(|mut u| u.read_exact(buf).is_ok() && buf.iter().any(|&b| b != 0))
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        unsafe extern "system" {
            fn BCryptGenRandom(h: *mut core::ffi::c_void, p: *mut u8, n: u32, f: u32) -> i32;
        }
        let st =
            unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, 2) };
        st == 0 && buf.iter().any(|&b| b != 0)
    }
}

pub(crate) fn os_csprng_u64() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    let base = *SEED.get_or_init(|| {
        let mut b = [0u8; 8];
        if fill_os_random(&mut b) {
            u64::from_le_bytes(b)
        } else {
            monotonic_nanos() ^ ((std::process::id() as u64).rotate_left(32))
        }
    });
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    crate::auth::mix64(base.wrapping_add(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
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
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceCounter(cnt: *mut i64) -> i32;
            fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
        }
        static QPF: OnceLock<u64> = OnceLock::new();
        let freq = *QPF.get_or_init(|| {
            let mut f = 0i64;
            if unsafe { QueryPerformanceFrequency(&mut f) } != 0 && f > 0 { f as u64 } else { 0 }
        });
        if freq > 0 {
            let mut cnt = 0i64;
            if unsafe { QueryPerformanceCounter(&mut cnt) } != 0 && cnt >= 0 {
                return ((cnt as u128).saturating_mul(1_000_000_000) / (freq as u128)) as u64;
            }
        }
    }
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

#[inline]
pub(crate) fn logical_cpu_cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 256)))
}

#[inline]
pub(crate) fn write_fixed_2dp(out: &mut String, hundredths: u64) {
    use std::fmt::Write as _;
    let _ = write!(out, "{}.{:02}", hundredths / 100, hundredths % 100);
}

#[inline]
pub(crate) fn write_fixed_1dp(out: &mut String, tenths: u64) {
    use std::fmt::Write as _;
    let _ = write!(out, "{}.{}", tenths / 10, tenths % 10);
}
