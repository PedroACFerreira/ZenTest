//! Cross-platform OS primitives, private `0600`/`0700` cache file operations,
//! user cache directory resolution (strictly refusing `/tmp` ramdisks), Windows/Unix file IDs,
//! bounded non-hanging locks, and endian helpers.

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
static CACHED_SETID: AtomicU8 = AtomicU8::new(0); // 0 = unknown, 1 = normal, 2 = elevated
static STDOUT_KIND: AtomicU8 = AtomicU8::new(0); // 0 = unknown, 1 = other, 2 = pipe, 3 = socket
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

/// True when running setuid, setgid, `issetugid`, or `AT_SECURE` (untrusted caller environment).
#[inline]
pub(crate) fn is_elevated_setid() -> bool {
    let cached = CACHED_SETID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached == 2;
    }
    let elevated = {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        unsafe {
            let eu = libc::geteuid();
            CACHED_EUID.store(eu, Ordering::Relaxed);
            libc::getauxval(libc::AT_SECURE) != 0
                || libc::getuid() != eu
                || libc::getgid() != libc::getegid()
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        unsafe {
            let eu = libc::geteuid();
            CACHED_EUID.store(eu, Ordering::Relaxed);
            libc::issetugid() != 0 || libc::getuid() != eu || libc::getgid() != libc::getegid()
        }
        #[cfg(all(
            unix,
            not(any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))
        ))]
        unsafe {
            let eu = libc::geteuid();
            CACHED_EUID.store(eu, Ordering::Relaxed);
            libc::getuid() != eu || libc::getgid() != libc::getegid()
        }
        #[cfg(not(unix))]
        {
            false
        }
    };
    CACHED_SETID.store(if elevated { 2 } else { 1 }, Ordering::Relaxed);
    elevated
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

/// Async-signal-safe restore right before `exec`ing a passthrough tool.
pub(crate) fn restore_file_size_signal() {
    #[cfg(unix)]
    if FILE_SIZE_SIG_SET.swap(false, Ordering::Relaxed) {
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
        }
    }
}

/// SIMD-accelerated byte subslice search (fast on glibc, static `musl`, macOS, and Windows).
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

/// Returns `2` if `STDOUT` is a FIFO/anonymous pipe, `3` if a socket, or `1` otherwise.
/// Uses 64-bit-inode-safe `BorrowedFd::metadata` on Unix (safe on 32-bit `i686` with >2 GiB files/64-bit inodes).
#[inline]
pub(crate) fn stdout_pipe_or_socket_kind() -> u8 {
    let cached = STDOUT_KIND.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let kind = {
        #[cfg(unix)]
        {
            use std::{mem::ManuallyDrop, os::unix::fs::FileTypeExt, os::unix::io::FromRawFd};
            // SAFETY: `STDOUT_FILENO` (1) is borrowed solely for `fstat` and wrapped in `ManuallyDrop` so it is never closed.
            let f = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDOUT_FILENO) });
            match f.metadata() {
                Ok(m) => {
                    let ft = m.file_type();
                    if ft.is_fifo() {
                        2
                    } else if ft.is_socket() {
                        3
                    } else {
                        1
                    }
                }
                Err(_) => 1,
            }
        }
        #[cfg(windows)]
        {
            if win_std_handle_file_type(-11i32 as u32) == 3 { 2 } else { 1 }
        }
        #[cfg(not(any(unix, windows)))]
        {
            1
        }
    };
    STDOUT_KIND.store(kind, Ordering::Relaxed);
    kind
}

/// Returns `true` when `STDIN` is a live pipe, socket, or non-empty regular file redirect
/// (disabling singleflight coalescing so distinct stdin payloads never share cached results).
pub(crate) fn stdin_is_piped_or_nonempty() -> bool {
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        use std::os::{fd::BorrowedFd, unix::fs::FileTypeExt};
        if io::stdin().is_terminal() {
            return false;
        }
        let bfd = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
        if let Ok(owned) = bfd.try_clone_to_owned() {
            let f = fs::File::from(owned);
            if let Ok(m) = f.metadata() {
                let ft = m.file_type();
                return ft.is_fifo() || ft.is_socket() || (ft.is_file() && m.len() > 0);
            }
        }
        false
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
            fn GetFileType(h: *mut core::ffi::c_void) -> u32;
            fn GetFileSizeEx(h: *mut core::ffi::c_void, sz: *mut i64) -> i32;
        }
        unsafe {
            let h = GetStdHandle(-10i32 as u32);
            if h.is_null() || h == (-1isize as *mut core::ffi::c_void) {
                return false;
            }
            match GetFileType(h) {
                3 => true, // FILE_TYPE_PIPE
                1 => {
                    // FILE_TYPE_DISK (e.g. `< input.txt`; `NUL` is FILE_TYPE_CHAR = 2)
                    let mut sz = 0i64;
                    GetFileSizeEx(h, &mut sz) != 0 && sz > 0
                }
                _ => false,
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(windows)]
pub(crate) fn win_std_handle_file_type(std_id: u32) -> u32 {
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

/// Acquires an exclusive advisory lock with a strict wall-clock cap (`max_wait`) so wedged
/// NFS/SMB mounts or Windows mandatory-lock contention can NEVER hang `ztest` indefinitely.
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

/// Returns `true` when `file` lives on a local coherent filesystem safe for `MAP_SHARED` atomics
/// (rejecting NFS, CIFS, SMB, FUSE, 9p, AFS, Ceph, and Windows UNC network shares).
pub(crate) fn is_local_mmap_safe_fs(file: &File, path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = path;
        unsafe {
            let mut sfs: libc::statfs = std::mem::zeroed();
            if libc::fstatfs(file.as_raw_fd(), &mut sfs) != 0 {
                return false;
            }
            let t = sfs.f_type as u64;
            !matches!(
                t,
                0x6969       // NFS_SUPER_MAGIC
                | 0x517b     // SMB_SUPER_MAGIC
                | 0xfe534d42 // SMB2_MAGIC_NUMBER
                | 0xff534d42 // CIFS_MAGIC_NUMBER
                | 0x65735546 // FUSE_SUPER_MAGIC
                | 0x65735543 // FUSE_CTL_SUPER_MAGIC
                | 0x01021997 // V9FS_MAGIC (9p)
                | 0x00c36400 // CEPH_SUPER_MAGIC
                | 0x5346414f // AFS_SUPER_MAGIC
                | 0x73757245 // CODA_SUPER_MAGIC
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
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let name = &raw[..end];
            !(name.starts_with(b"nfs")
                || name.starts_with(b"smb")
                || name.starts_with(b"cifs")
                || name.starts_with(b"afp")
                || name.starts_with(b"fuse")
                || name.starts_with(b"osxfuse")
                || name.starts_with(b"macfuse")
                || name.starts_with(b"webdav"))
        }
    }
    #[cfg(windows)]
    {
        let _ = file;
        let b = path.as_os_str().as_encoded_bytes();
        // Reject `\\server\share` and `\\?\UNC\...` network shares; local drives (`C:\...`) are coherent.
        !(b.starts_with(b"\\\\") && !b.starts_with(b"\\\\?\\") || b.starts_with(b"\\\\?\\UNC\\"))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        windows
    )))]
    {
        let _ = (file, path);
        false
    }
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
    {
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
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let f = opts.open(path).ok()?;
    let m = f.metadata().ok().filter(|m| m.is_file())?;
    #[cfg(unix)]
    {
        if m.uid() != euid() {
            return None;
        }
        let mode = m.permissions().mode();
        if (mode & 0o022) != 0 {
            return None;
        }
        if (mode & 0o077) != 0 {
            if m.nlink() > 1 {
                return None;
            }
            if f.set_permissions(fs::Permissions::from_mode(0o600)).is_err() {
                return None;
            }
        }
    }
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
        // Use `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` with short backoff on Windows sharing
        // violations (error 5 / 32 / 33) so readers never observe a missing target file.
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
    if let Some(parent) = target.parent() {
        ensure_private_dir_cached(parent)?;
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

/// Writes an ordinary user file (`0644` on Unix) atomically via a sibling temp file WITHOUT
/// tightening existing parent directory permissions (`0755` -> `0700`) and refusing symlinks
/// inside the user's home/target subtree (while allowing OS-level `/home -> /usr/home` on FreeBSD!).
pub(crate) fn atomic_write_public_file(target: &Path, tag: &str, payload: &[u8]) -> io::Result<()> {
    let Some(parent) = target.parent() else {
        return Err(io::Error::new(ErrorKind::InvalidInput, "missing parent dir"));
    };
    let stop_root = user_home_dir();
    for anc in parent.ancestors() {
        if anc.as_os_str().is_empty() {
            break;
        }
        if stop_root.as_deref() == Some(anc) {
            break;
        }
        // Stop before top-level `/home` or `/Users` system symlinks (e.g. FreeBSD `/home -> /usr/home`).
        if anc.parent().is_some_and(|p| p.parent().is_none()) {
            break;
        }
        if let Ok(m) = fs::symlink_metadata(anc)
            && m.file_type().is_symlink()
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "refusing symlinked parent directory",
            ));
        }
    }
    fs::create_dir_all(parent)?;
    let m = fs::symlink_metadata(parent)?;
    if m.file_type().is_symlink() {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "symlinked directory"));
    }
    if let Ok(tm) = fs::symlink_metadata(target)
        && tm.file_type().is_symlink()
    {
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

pub(crate) fn ensure_private_dir_cached(dir: &Path) -> io::Result<()> {
    if let Ok(g) = VALIDATED_DIRS.lock()
        && g.iter().any(|p| p == dir)
        && dir.is_dir()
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

        let base = if let Some(custom) =
            env_path("ZTEST_CACHE_DIR").filter(|p| is_safe_cache_path(p))
        {
            check_owner(custom)?
        } else if let Some(xdg) = env_path("XDG_CACHE_HOME").filter(|p| is_safe_cache_path(p)) {
            check_owner(xdg.join("ztest"))?
        } else {
            #[cfg(windows)]
            if let Some(la) = env_path("LOCALAPPDATA").filter(|p| p.is_absolute()) {
                let v1 = la.join("ztest").join("v1");
                let runs = la.join("ztest").join("runs");
                return Some(CacheDirs { base: la.join("ztest"), v1, runs });
            }
            check_owner(user_home_dir().filter(|p| is_safe_cache_path(p))?.join(".cache/ztest"))?
        };
        let v1 = base.join("v1");
        let runs = base.join("runs");
        Some(CacheDirs { base, v1, runs })
    })
    .as_ref()
}

/// Zero-allocation static path references for hot cache/run lookups.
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

/// Returns a unique `(volume_or_dev, file_index_or_ino)` pair for any file or directory
/// (using `GetFileInformationByHandle` with `FILE_FLAG_BACKUP_SEMANTICS` on Windows so hardlinks
/// and directory junctions are identified accurately without `len+mtime` collisions!).
pub(crate) fn path_unique_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let m = fs::metadata(path).ok()?;
        Some((m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        win_path_file_id(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

pub(crate) fn file_handle_unique_id(file: &File) -> Option<(u64, u64)> {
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
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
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
        // `idx == 0` occurs on FAT32/exFAT/ReFS-128/SMB/Wine volumes that do not expose 64-bit
        // file IDs; returning `None` prevents false `Some((vol, 0)) == Some((vol, 0))` collisions!
        if idx == 0 {
            return None;
        }
        Some((info.volume_serial_number as u64, idx))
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
        // `dwDesiredAccess = 0` queries attributes/ID without requiring read permission;
        // `FILE_FLAG_BACKUP_SEMANTICS` (0x0200_0000) supports directories and junctions!
        let h = CreateFileW(
            wide.as_ptr(),
            0,
            0x0000_0001 | 0x0000_0002 | 0x0000_0004,
            std::ptr::null_mut(),
            3, // OPEN_EXISTING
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

/// Verifies that an open `File` handle still refers to the current directory entry at `path`
/// (split-brain-free lock identity check across both Unix inodes and Windows NTFS/ReFS file IDs).
pub(crate) fn same_handle_and_path(file: &File, path: &Path) -> bool {
    if let (Some(hid), Some(pid)) = (file_handle_unique_id(file), path_unique_id(path)) {
        return hid == pid;
    }
    #[cfg(not(unix))]
    {
        if let (Ok(fm), Ok(pm)) = (file.metadata(), fs::metadata(path)) {
            return fm.len() == pm.len() && fm.modified().ok() == pm.modified().ok();
        }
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
    {
        if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
            return ca == cb;
        }
    }
    false
}

/// Strips Windows `\\?\` verbatim prefix for display or tools (`cmd.exe`) that reject verbatim paths,
/// while leaving `\\?\UNC\server\share` converted cleanly to `\\server\share` ONLY when not used as `cmd.exe` cwd.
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

/// Returns a per-call unique 64-bit random value seeded once per process from OS CSPRNG.
pub(crate) fn os_csprng_u64() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    let base = *SEED.get_or_init(|| {
        let mut b = [0u8; 8];
        let ok = {
            #[cfg(target_os = "linux")]
            unsafe {
                libc::getrandom(b.as_mut_ptr().cast(), 8, libc::GRND_NONBLOCK) == 8
            }
            #[cfg(all(unix, not(target_os = "linux")))]
            {
                use std::io::Read as _;
                OpenOptions::new()
                    .read(true)
                    .open("/dev/urandom")
                    .is_ok_and(|mut f| f.read_exact(&mut b).is_ok())
            }
            #[cfg(windows)]
            {
                #[link(name = "bcrypt")]
                unsafe extern "system" {
                    fn BCryptGenRandom(
                        h: *mut core::ffi::c_void,
                        p: *mut u8,
                        n: u32,
                        f: u32,
                    ) -> i32;
                }
                unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), 8, 2) == 0 }
            }
            #[cfg(not(any(unix, windows)))]
            {
                false
            }
        };
        if ok && b != [0u8; 8] {
            u64::from_le_bytes(b)
        } else {
            monotonic_nanos() ^ ((std::process::id() as u64).rotate_left(32))
        }
    });
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    crate::auth::mix64(base.wrapping_add(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
}

/// Strictly monotonic nanosecond clock (`CLOCK_MONOTONIC` on Unix, `QueryPerformanceCounter` on Windows).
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

/// Returns available logical CPU parallelism (`1..=256`).
#[inline]
pub(crate) fn logical_cpu_cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 256)))
}

/// Formats fixed-point `value / 100` (`2` decimal places) without pulling `core::fmt::float`
/// (~40 KiB of Dragonbox tables) into the binary!
#[inline]
pub(crate) fn write_fixed_2dp(out: &mut String, hundredths: u64) {
    use std::fmt::Write as _;
    let whole = hundredths / 100;
    let frac = hundredths % 100;
    let _ = write!(out, "{whole}.{frac:02}");
}

#[inline]
pub(crate) fn write_fixed_1dp(out: &mut String, tenths: u64) {
    use std::fmt::Write as _;
    let whole = tenths / 10;
    let frac = tenths % 10;
    let _ = write!(out, "{whole}.{frac}");
}
