//! Cross-platform OS primitives, private `0600`/`0700` cache file operations,
//! user cache directory resolution (strictly refusing `/tmp` ramdisks), and endian readers.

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
    time::{Duration, SystemTime, UNIX_EPOCH},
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

/// True when running setuid, setgid, or `AT_SECURE` (untrusted caller environment).
#[inline]
pub(crate) fn is_elevated_setid() -> bool {
    let cached = CACHED_SETID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached == 2;
    }
    let elevated = {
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

/// SIMD-accelerated byte subslice search (fast on both glibc and static `musl`).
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

/// Returns `2` if `STDOUT_FILENO` is a FIFO pipe, `3` if a socket, or `1` otherwise.
#[inline]
pub(crate) fn stdout_pipe_or_socket_kind() -> u8 {
    let cached = STDOUT_KIND.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let kind = {
        #[cfg(unix)]
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(libc::STDOUT_FILENO, &mut st) == 0 {
                match st.st_mode & libc::S_IFMT {
                    libc::S_IFIFO => 2,
                    libc::S_IFSOCK => 3,
                    _ => 1,
                }
            } else {
                1
            }
        }
        #[cfg(windows)]
        {
            if win_handle_is_pipe(-11i32 as u32) { 2 } else { 1 }
        }
        #[cfg(not(any(unix, windows)))]
        {
            1
        }
    };
    STDOUT_KIND.store(kind, Ordering::Relaxed);
    kind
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

pub(crate) fn open_private_rw(path: &Path, truncate: bool) -> io::Result<File> {
    ignore_file_size_signal();
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_private_dir_all(parent)?;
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
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        match opts.open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == ErrorKind::NotFound && attempt == 0 => {
                if let Some(parent) = target.parent() {
                    create_private_dir_all(parent)?;
                }
            }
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
/// tightening existing parent directory permissions (`0755` -> `0700`) and refusing symlinked parents.
pub(crate) fn atomic_write_public_file(target: &Path, tag: &str, payload: &[u8]) -> io::Result<()> {
    let Some(parent) = target.parent() else {
        return Err(io::Error::new(ErrorKind::InvalidInput, "missing parent dir"));
    };
    for anc in parent.ancestors() {
        if anc.as_os_str().is_empty() {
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

fn ensure_private_dir_cached(dir: &Path) -> io::Result<()> {
    if let Ok(g) = VALIDATED_DIRS.lock()
        && g.iter().any(|p| p == dir)
        && dir.is_dir()
    {
        return Ok(());
    }
    create_private_dir_all(dir)?;
    if let Ok(mut g) = VALIDATED_DIRS.lock()
        && g.len() < 16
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

pub(crate) fn same_metadata_identity(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

pub(crate) fn same_file_identity(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
            return ca == cb;
        }
        a == b
    }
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
                OpenOptions::new().read(true).open("/dev/urandom").is_ok_and(|mut f| f.read_exact(&mut b).is_ok())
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
