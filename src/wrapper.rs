//! Safe `PATH` next-binary resolver (zero-`canonicalize` fast path), any-build `ztest` detection,
//! `ZTEST_SEEN_BINS` bounded loop breaker, `.bak-pre-ztest` backup naming and lookup, cross-OS Windows
//! `PATHEXT`/`.cmd`/`.exe` shim resolution, copied-shim update sync, and a 4-way set-associative
//! binary classification cache.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use crate::sys::{
    atomic_write_private, cache_v1_dir_ref, open_private_rw, path_unique_id, same_file_identity,
    try_lock_bounded, user_home_dir,
};

pub const SEEN_BINS_ENV: &str = "ZTEST_SEEN_BINS";
const MAX_WRAPPER_HOPS: usize = 6;
const ZTEST_MARKER: &[u8; 16] = b"ZTEST_SELF7C3E9A";
/// Leads `ZTEST_SEEN_BINS`. The same for every build and copy, so mixed `ztest` versions and copied
/// shims all count hops together.
const SEEN_HEADER: &str = "ztest1";
const BACKUP_TAG: &str = ".bak-pre-ztest";
const MAX_BACKUPS: u32 = 1000;

pub const DEFAULT_WRAPPER_TOOLS: &[&str] = &[
    "cargo",
    "cargo-nextest",
    "nextest",
    "pytest",
    "uv",
    "uvx",
    "vitest",
    "jest",
    "go",
    "ruff",
    "ty",
    "oxlint",
];

/// File identity of the running binary: the cheapest way to recognise our own symlinked shims.
fn self_unique_id() -> Option<(u64, u64)> {
    static SELF_ID: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *SELF_ID.get_or_init(|| path_unique_id(&env::current_exe().ok()?))
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedTool {
    pub path: PathBuf,
    pub meta: fs::Metadata,
    pub next_seen: OsString,
    pub nested_reentry: bool,
}

pub(crate) fn resolve_real_tool(tool_name: &str) -> Result<ResolvedTool, String> {
    resolve_real_tool_os(OsStr::new(tool_name))
}

#[cfg(windows)]
fn win_has_explicit_launchable_ext(name: &OsStr) -> bool {
    let b = name.as_encoded_bytes();
    b.len() >= 4
        && [b".exe", b".com", b".cmd", b".bat"]
            .iter()
            .any(|e| b[b.len() - 4..].eq_ignore_ascii_case(*e))
}

#[cfg(windows)]
fn win_strip_exe_for_shim_stem(name: &OsStr) -> Option<OsString> {
    let s = name.to_str()?;
    let (stem, ext) = s.split_at_checked(s.len().checked_sub(4)?)?;
    (!stem.is_empty() && ext.eq_ignore_ascii_case(".exe")).then(|| OsString::from(stem))
}

fn current_cache_session_tag() -> String {
    match cache_v1_dir_ref() {
        Some(p) => format!("{:016x}", crate::auth::fast_hash64(p.as_os_str().as_encoded_bytes())),
        None => "none".to_string(),
    }
}

pub(crate) fn resolve_real_tool_os(tool_name: &OsStr) -> Result<ResolvedTool, String> {
    let (prior_hops, seen) = parse_seen_bins(env::var_os(SEEN_BINS_ENV).as_deref());
    if prior_hops >= MAX_WRAPPER_HOPS {
        return Err(format!(
            "ztest wrapper recursion limit ({MAX_WRAPPER_HOPS} hops) exceeded while resolving `{}`",
            tool_name.to_string_lossy()
        ));
    }
    let same_cache_session =
        env::var("ZTEST_OUTER_CACHE_TAG").map_or(true, |t| t == current_cache_session_tag());
    let resolved = |path: PathBuf, meta: fs::Metadata| {
        let mut chain = seen.clone();
        chain.push(std::path::absolute(&path).unwrap_or_else(|_| path.clone()));
        let next_seen = encode_seen_bins(prior_hops + 1, &chain);
        ResolvedTool {
            path,
            meta,
            next_seen,
            nested_reentry: prior_hops >= 1 && same_cache_session,
        }
    };

    let req_path = Path::new(tool_name);
    if req_path.components().count() > 1 {
        for ext in candidate_extensions_for_name(tool_name) {
            let cand_path = if ext.is_empty() {
                req_path.to_path_buf()
            } else {
                let mut os = tool_name.to_os_string();
                os.push(&ext);
                PathBuf::from(os)
            };
            let Ok(meta) = fs::metadata(&cand_path) else { continue };
            if !is_executable_meta(&cand_path, &meta) {
                continue;
            }
            if is_any_ztest_binary(&cand_path, &meta) {
                return Err(format!(
                    "ztest: `{}` resolves back to ztest itself",
                    tool_name.to_string_lossy()
                ));
            }
            return Ok(resolved(cand_path, meta));
        }
        let disp = tool_name.to_string_lossy();
        if fs::metadata(req_path).is_ok() {
            return Err(format!("ztest: `{disp}` is not executable"));
        }
        return Err(format!("ztest: `{disp}` not found"));
    }

    #[cfg(windows)]
    let stem_override = win_strip_exe_for_shim_stem(tool_name);
    #[cfg(windows)]
    let probe_name: &OsStr = stem_override.as_deref().unwrap_or(tool_name);
    #[cfg(not(windows))]
    let probe_name: &OsStr = tool_name;

    let path_var = env::var_os("PATH").unwrap_or_default();
    let exts = candidate_extensions_for_name(probe_name);
    let mut first_looping: Option<(PathBuf, fs::Metadata)> = None;

    #[cfg(windows)]
    let extra_win_dirs = {
        let sys_root = env::var_os("SystemRoot")
            .or_else(|| env::var_os("WINDIR"))
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        [sys_root.join("System32"), sys_root]
    };
    #[cfg(not(windows))]
    let extra_win_dirs: [PathBuf; 0] = [];

    for dir in env::split_paths(&path_var).chain(extra_win_dirs) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let mut file_name = probe_name.to_os_string();
            file_name.push(ext);
            let mut candidate = dir.join(&file_name);
            let Ok(mut meta) = fs::metadata(&candidate) else { continue };
            if !is_executable_meta(&candidate, &meta) {
                continue;
            }
            if is_any_ztest_binary(&candidate, &meta) {
                // The tool this shim replaced keeps its place in the user's `PATH` order.
                let Some(backup) = usable_backup(&dir, &file_name) else { continue };
                (candidate, meta) = backup;
            }
            // A tool may start itself by name (`cargo test` running `cargo`). Only one that keeps
            // coming back here is a proxy that restarts from the top of `PATH`, so step past it.
            if prior_hops >= 2 && times_seen(&candidate, &seen) >= 2 {
                first_looping.get_or_insert((candidate, meta));
                continue;
            }
            return Ok(resolved(candidate, meta));
        }
    }

    // Nothing else provides the tool: run the looping one again and let the hop limit decide.
    if let Some((path, meta)) = first_looping {
        return Ok(resolved(path, meta));
    }
    Err(format!(
        "ztest: could not locate real `{}` binary on PATH (checked all entries outside ztest)",
        tool_name.to_string_lossy()
    ))
}

fn times_seen(candidate: &Path, seen: &[PathBuf]) -> usize {
    seen.iter().filter(|p| same_file_identity(p, candidate)).count()
}

/// True for every `ztest` build, whatever its version or file name: a native executable that
/// carries the marker. Scripts and archives that only mention the marker do not count.
fn is_any_ztest_binary(path: &Path, meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if self_unique_id() == Some((meta.dev(), meta.ino())) {
            return true;
        }
    }
    #[cfg(not(unix))]
    if self_unique_id().is_some_and(|id| path_unique_id(path) == Some(id)) {
        return true;
    }
    if !(4096..=32 * 1024 * 1024).contains(&meta.len()) || !has_native_header(path) {
        return false;
    }
    let (k0, k1) = binary_meta_key(path, meta);
    // The table also holds `is_stock_binary_meta` answers for the same file.
    let key = (k0, (k1 ^ 0x5a54_4553_545f_4d4b).max(1));
    if let Some(cached) = lookup_binary_cache(key) {
        return cached;
    }
    let is_ztest = file_contains_ztest_marker(path);
    store_binary_cache(key, is_ztest);
    is_ztest
}

fn has_native_header(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    if fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_err() {
        return false;
    }
    matches!(
        magic,
        [0x7f, b'E', b'L', b'F']
            | [0xfe, 0xed, 0xfa, 0xce | 0xcf]
            | [0xce | 0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [b'M', b'Z', _, _]
    )
}

/// `N` when `name` is `file_name`'s backup number `N` (0 for the unnumbered first one).
fn backup_number(name: &str, file_name: &str) -> Option<u32> {
    let number = |s: &str| match s.strip_prefix('.') {
        Some(n) => n.parse().ok(),
        None => s.is_empty().then_some(0),
    };
    let after_tag = |base: &str| name.strip_prefix(base)?.strip_prefix(BACKUP_TAG);
    if let Some(n) = after_tag(file_name).and_then(number) {
        return Some(n);
    }
    let (stem, ext) = split_launchable_ext(file_name)?;
    after_tag(stem)?.strip_suffix(ext).and_then(number)
}

/// Splits `pytest.exe` into `("pytest", ".exe")`. Always `None` off Windows, where an extension has
/// no meaning.
fn split_launchable_ext(file_name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = file_name.split_at_checked(file_name.len().checked_sub(4)?)?;
    let launchable = [".exe", ".com", ".cmd", ".bat"].iter().any(|e| ext.eq_ignore_ascii_case(e));
    (cfg!(windows) && launchable && !stem.is_empty()).then_some((stem, ext))
}

/// Every backup of `dir/file_name`, newest (highest number) first. Includes dangling symlinks.
fn numbered_backups(dir: &Path, file_name: &OsStr) -> Vec<(u32, PathBuf)> {
    let Some(file_name) = file_name.to_str() else { return Vec::new() };
    let mut found: Vec<(u32, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((backup_number(e.file_name().to_str()?, file_name)?, e.path())))
        .collect();
    found.sort_unstable_by_key(|(n, _)| std::cmp::Reverse(*n));
    found
}

#[inline]
fn probe_backup_slot_path(dir: &Path, file_name: &OsStr, slot: u32) -> Option<PathBuf> {
    let s = file_name.to_str()?;
    let suffix = if slot == 0 { String::new() } else { format!(".{slot}") };
    let (stem, ext) = split_launchable_ext(s).unwrap_or_default();
    let mut name = if stem.is_empty() { file_name.to_os_string() } else { stem.into() };
    name.push(format!("{BACKUP_TAG}{suffix}{ext}"));
    Some(dir.join(name))
}

/// The newest backup of `original` that is not itself a `ztest` binary.
pub(crate) fn latest_backup(original: &Path) -> Option<PathBuf> {
    let (dir, file_name) = (original.parent()?, original.file_name()?);
    // Fast path: 99.99% of shims have either 0 backups or a single `.bak-pre-ztest` (slot 0).
    // Probing slots 0 and 1 via `symlink_metadata` avoids scanning `~/.local/bin` via `read_dir`!
    if let (Some(b0), Some(b1)) =
        (probe_backup_slot_path(dir, file_name, 0), probe_backup_slot_path(dir, file_name, 1))
        && fs::symlink_metadata(&b1).is_err()
        && !(cfg!(windows)
            && fs::symlink_metadata(dir.join(format!("{}{BACKUP_TAG}", file_name.to_str()?)))
                .is_ok())
    {
        if fs::symlink_metadata(&b0).is_ok()
            && !fs::metadata(&b0).is_ok_and(|m| is_any_ztest_binary(&b0, &m))
        {
            return Some(b0);
        }
        return None;
    }
    numbered_backups(dir, file_name)
        .into_iter()
        .map(|(_, p)| p)
        .find(|p| !fs::metadata(p).is_ok_and(|m| is_any_ztest_binary(p, &m)))
}

/// An unused backup path that sorts after every existing one.
pub(crate) fn next_backup_path(original: &Path) -> Option<PathBuf> {
    let (dir, file_name) = (original.parent()?, original.file_name()?);
    let next = numbered_backups(dir, file_name).first().map_or(0, |(n, _)| n.saturating_add(1));
    let number = if next == 0 { String::new() } else { format!(".{next}") };
    // Windows only starts files whose extension comes last.
    let (stem, ext) = file_name.to_str().and_then(split_launchable_ext).unwrap_or_default();
    let mut name = if stem.is_empty() { file_name.to_os_string() } else { stem.into() };
    name.push(format!("{BACKUP_TAG}{number}{ext}"));
    (next <= MAX_BACKUPS).then(|| dir.join(name))
}

/// The newest backup of `dir/file_name` that can actually run.
fn usable_backup(dir: &Path, file_name: &OsStr) -> Option<(PathBuf, fs::Metadata)> {
    // Fast path: avoid `fs::read_dir(dir)` on every shim call when slot 0 & slot 1 are absent
    // (or only slot 0 exists and is runnable)!
    if let (Some(b0), Some(b1)) =
        (probe_backup_slot_path(dir, file_name, 0), probe_backup_slot_path(dir, file_name, 1))
        && fs::symlink_metadata(&b1).is_err()
        && !(cfg!(windows)
            && file_name.to_str().is_some_and(|s| {
                fs::symlink_metadata(dir.join(format!("{s}{BACKUP_TAG}"))).is_ok()
            }))
    {
        let meta = fs::metadata(&b0).ok()?;
        let runnable = is_executable_meta(&b0, &meta) || (cfg!(windows) && has_native_header(&b0));
        return (runnable && !is_any_ztest_binary(&b0, &meta)).then_some((b0, meta));
    }
    numbered_backups(dir, file_name).into_iter().find_map(|(_, p)| {
        let meta = fs::metadata(&p).ok()?;
        // Backups named by older Windows versions lost the extension, but are real programs.
        let runnable = is_executable_meta(&p, &meta) || (cfg!(windows) && has_native_header(&p));
        (runnable && !is_any_ztest_binary(&p, &meta)).then_some((p, meta))
    })
}

/// The name a backed-up tool expects in `argv[0]`: multi-call programs such as `rustup` pick the
/// tool to run from it, and would not know `cargo.bak-pre-ztest`.
#[cfg(unix)]
pub(crate) fn backup_original_path(bin: &Path) -> Option<PathBuf> {
    let (original, _) = bin.file_name()?.to_str()?.split_once(BACKUP_TAG)?;
    Some(bin.with_file_name(original))
}

fn candidate_extensions_for_name(name: &OsStr) -> Vec<String> {
    #[cfg(windows)]
    {
        if win_has_explicit_launchable_ext(name) {
            return vec![String::new()];
        }
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut v = Vec::with_capacity(4);
        for ext in pathext.split(';').filter(|s| !s.is_empty()) {
            let low = ext.to_ascii_lowercase();
            if matches!(low.as_str(), ".exe" | ".com" | ".cmd" | ".bat") && !v.contains(&low) {
                v.push(low);
            }
        }
        for fallback in [".exe", ".com", ".cmd", ".bat"] {
            if !v.iter().any(|e| e == fallback) {
                v.push(fallback.to_string());
            }
        }
        v
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        vec![String::new()]
    }
}

#[inline]
fn is_executable_meta(path: &Path, meta: &fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(windows)]
    {
        win_has_explicit_launchable_ext(path.as_os_str())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        true
    }
}

#[cold]
pub(crate) fn is_stock_binary_meta(canon: &Path, meta: &fs::Metadata) -> bool {
    if !meta.is_file() || meta.len() < 4096 {
        return false;
    }
    let key = binary_meta_key(canon, meta);
    if let Some(cached) = lookup_binary_cache(key) {
        return cached;
    }
    let is_bin = has_native_header(canon);
    store_binary_cache(key, is_bin);
    is_bin
}

const STOCK_SETS: usize = 64;
const STOCK_WAYS: usize = 4;
const STOCK_SLOT_BYTES: usize = 24;
const STOCK_TABLE_BYTES: usize = STOCK_SETS * STOCK_WAYS * STOCK_SLOT_BYTES;
const STOCK_CACHE_MAGIC: &[u8; 8] = b"ZTSTKB02";

fn binary_meta_key(path: &Path, meta: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        let mut buf = [0u8; 48];
        buf[0..8].copy_from_slice(&meta.dev().to_le_bytes());
        buf[8..16].copy_from_slice(&meta.ino().to_le_bytes());
        buf[16..24].copy_from_slice(&meta.len().to_le_bytes());
        buf[24..32].copy_from_slice(&(meta.mtime() as u64).to_le_bytes());
        buf[32..40].copy_from_slice(&(meta.mtime_nsec() as u64).to_le_bytes());
        buf[40..48]
            .copy_from_slice(&((meta.ctime() as u64) ^ (meta.ctime_nsec() as u64)).to_le_bytes());
        let h = crate::auth::fast_hash128(&buf);
        ((h as u64).max(1), ((h >> 64) as u64).max(1))
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0u64, |d| d.as_nanos() as u64);
        let (vol, idx) = path_unique_id(path).unwrap_or((0, 0));
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&vol.to_le_bytes());
        buf.extend_from_slice(&idx.to_le_bytes());
        buf.extend_from_slice(path.to_string_lossy().as_bytes());
        buf.extend_from_slice(&meta.len().to_le_bytes());
        buf.extend_from_slice(&mtime_ns.to_le_bytes());
        let h = crate::auth::fast_hash128(&buf);
        ((h as u64).max(1), ((h >> 64) as u64).max(1))
    }
}

fn read_verified_stock_table(p: &Path) -> Option<Vec<u8>> {
    let mut f = crate::sys::open_private_ro(p)?;
    let mut raw = Vec::with_capacity(STOCK_TABLE_BYTES + 24);
    f.read_to_end(&mut raw).ok()?;
    if raw.len() != STOCK_TABLE_BYTES + 24 || &raw[0..8] != STOCK_CACHE_MAGIC {
        return None;
    }
    let tag: [u8; 8] = raw[8..16].try_into().ok()?;
    crate::auth::verify_domain_body(STOCK_CACHE_MAGIC, &raw[16..], &tag).then(|| raw[24..].to_vec())
}

fn lookup_binary_cache(key: (u64, u64)) -> Option<bool> {
    let table = read_verified_stock_table(&cache_v1_dir_ref()?.join("stock-tool-bins.v2"))?;
    let set_off = ((key.0 as usize) & (STOCK_SETS - 1)) * STOCK_WAYS * STOCK_SLOT_BYTES;
    for way in 0..STOCK_WAYS {
        let off = set_off + way * STOCK_SLOT_BYTES;
        let k0 = u64::from_le_bytes(table[off..off + 8].try_into().ok()?);
        let k1 = u64::from_le_bytes(table[off + 8..off + 16].try_into().ok()?);
        if (k0, k1) == key {
            return Some(u64::from_le_bytes(table[off + 16..off + 24].try_into().ok()?) == 1);
        }
    }
    None
}

fn store_binary_cache(key: (u64, u64), is_bin: bool) {
    let Some(dir) = cache_v1_dir_ref() else { return };
    let _ = crate::sys::ensure_private_dir_cached(dir);
    let p = dir.join("stock-tool-bins.v2");
    let Ok(lf) = open_private_rw(&p.with_extension("v2.lock"), false) else { return };
    if !try_lock_bounded(&lf, Duration::from_millis(250)) {
        return;
    }
    let mut table = read_verified_stock_table(&p).unwrap_or_else(|| vec![0u8; STOCK_TABLE_BYTES]);
    let set_off = ((key.0 as usize) & (STOCK_SETS - 1)) * STOCK_WAYS * STOCK_SLOT_BYTES;
    let mut target_way = ((key.1 as usize) ^ (key.0 as usize >> 8)) & (STOCK_WAYS - 1);
    for way in 0..STOCK_WAYS {
        let off = set_off + way * STOCK_SLOT_BYTES;
        let k0 = u64::from_le_bytes(table[off..off + 8].try_into().unwrap());
        let k1 = u64::from_le_bytes(table[off + 8..off + 16].try_into().unwrap());
        if (k0, k1) == key || (k0 == 0 && k1 == 0) {
            target_way = way;
            break;
        }
    }
    let off = set_off + target_way * STOCK_SLOT_BYTES;
    table[off..off + 8].copy_from_slice(&key.0.to_le_bytes());
    table[off + 8..off + 16].copy_from_slice(&key.1.to_le_bytes());
    table[off + 16..off + 24].copy_from_slice(&u64::from(is_bin).to_le_bytes());

    let mut out = Vec::with_capacity(24 + STOCK_TABLE_BYTES);
    out.extend_from_slice(STOCK_CACHE_MAGIC);
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&(STOCK_SETS as u64).to_le_bytes());
    out.extend_from_slice(&table);
    let Some(mac) = crate::auth::sign_domain_body(STOCK_CACHE_MAGIC, &out[16..]) else { return };
    out[8..16].copy_from_slice(&mac);
    let _ = atomic_write_private(&p, "stk", &out);
}

/// `ztest1:<hops>:<path>:<path>...`, with `%`, `:` and `;` percent-encoded inside each path.
fn encode_seen_bins(hops: usize, paths: &[PathBuf]) -> OsString {
    let mut out = format!("{SEEN_HEADER}:{}", hops.min(MAX_WRAPPER_HOPS)).into_bytes();
    for p in paths.iter().take(MAX_WRAPPER_HOPS) {
        out.push(b':');
        for &b in p.as_os_str().as_encoded_bytes() {
            match b {
                b'%' => out.extend_from_slice(b"%25"),
                b':' => out.extend_from_slice(b"%3A"),
                b';' => out.extend_from_slice(b"%3B"),
                _ => out.push(b),
            }
        }
    }
    os_string_from_bytes(out)
}

fn os_string_from_bytes(bytes: Vec<u8>) -> OsString {
    #[cfg(unix)]
    return std::os::unix::ffi::OsStringExt::from_vec(bytes);
    #[cfg(not(unix))]
    String::from_utf8_lossy(&bytes).into_owned().into()
}

/// Returns the hop count and the tools already started. The hop count is what stops a loop, so it
/// survives headers written by other `ztest` versions (`<hex tag>:<hops>:<raw path list>`).
fn parse_seen_bins(raw: Option<&OsStr>) -> (usize, Vec<PathBuf>) {
    let none = (0, Vec::new());
    let Some(raw) = raw else { return none };
    let mut parts = raw.as_encoded_bytes().splitn(3, |&b| b == b':');
    let (header, hops) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let paths = parts.next().unwrap_or_default();
    let is_current = header == SEEN_HEADER.as_bytes();
    let is_legacy = header.len() == 16 && header.iter().all(u8::is_ascii_hexdigit);
    let Some(hops) = std::str::from_utf8(hops).ok().and_then(|h| h.parse::<usize>().ok()) else {
        return none;
    };
    if !is_current && !is_legacy {
        return none;
    }
    let separator = if is_legacy && cfg!(windows) { b';' } else { b':' };
    let seen = paths
        .split(|&b| b == separator)
        .filter(|seg| !seg.is_empty())
        .take(MAX_WRAPPER_HOPS)
        .map(|seg| if is_current { percent_decode(seg) } else { seg.to_vec() })
        .map(|bytes| PathBuf::from(os_string_from_bytes(bytes)))
        .collect();
    (hops, seen)
}

/// Undoes exactly what `encode_seen_bins` escapes.
fn percent_decode(mut seg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(seg.len());
    while let Some((&b, rest)) = seg.split_first() {
        let (byte, tail) = match seg.get(..3) {
            Some(b"%25") => (b'%', &seg[3..]),
            Some(b"%3A") => (b':', &seg[3..]),
            Some(b"%3B") => (b';', &seg[3..]),
            _ => (b, rest),
        };
        out.push(byte);
        seg = tail;
    }
    out
}

pub(crate) fn apply_child_wrapper_env(cmd: &mut std::process::Command, next_seen: &OsStr) {
    for k in ["ZTEST_FORCE_DISTILL", "ZTEST_PASSTHROUGH", "ZTEST_RAW", "ZTEST_BYPASS"] {
        cmd.env_remove(k);
    }
    if next_seen.is_empty() {
        cmd.env_remove(SEEN_BINS_ENV);
        cmd.env_remove("ZTEST_OUTER_CACHE_TAG");
    } else {
        cmd.env(SEEN_BINS_ENV, next_seen);
        cmd.env("ZTEST_OUTER_CACHE_TAG", current_cache_session_tag());
    }
}

pub(crate) fn platform_shim_filename(tool: &str) -> String {
    #[cfg(windows)]
    {
        let stem = match tool.len().checked_sub(4).and_then(|n| tool.split_at_checked(n)) {
            Some((s, ext))
                if !s.is_empty()
                    && [".exe", ".cmd", ".bat", ".com"]
                        .iter()
                        .any(|e| ext.eq_ignore_ascii_case(e)) =>
            {
                s
            }
            _ => tool,
        };
        format!("{stem}.exe")
    }
    #[cfg(not(windows))]
    {
        tool.to_string()
    }
}

pub(crate) type WrapperInstallSummary = (PathBuf, Vec<String>, Vec<(String, String)>);

#[cold]
pub(crate) fn install_wrappers(
    target_dir: Option<&Path>,
    requested_tools: &[String],
) -> Result<WrapperInstallSummary, String> {
    let self_exe = env::current_exe()
        .and_then(|p| fs::canonicalize(&p).map(crate::sys::strip_windows_verbatim).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create wrapper directory `{}`: {e}", dir.display()))?;

    let tools: Vec<String> = if requested_tools.is_empty() {
        DEFAULT_WRAPPER_TOOLS.iter().map(|s| (*s).to_string()).collect()
    } else {
        requested_tools.to_vec()
    };

    let (mut installed, mut skipped) = (Vec::new(), Vec::new());
    for raw_tool in tools {
        let stem = crate::cli::tool_basename(&raw_tool);
        if is_ztest_own_name(stem) || raw_tool.contains('/') || raw_tool.contains('\\') {
            skipped.push((raw_tool, "invalid wrapper name".to_string()));
            continue;
        }
        let shim_name = platform_shim_filename(stem);
        let link_path = dir.join(&shim_name);
        if let Ok(lmeta) = fs::symlink_metadata(&link_path) {
            if is_existing_ztest_shim(&link_path, &lmeta, &self_exe) {
                installed.push(format!("{shim_name} (already linked)"));
            } else if lmeta.file_type().is_symlink() {
                let dest = fs::read_link(&link_path).unwrap_or_default();
                skipped.push((
                    shim_name,
                    format!("existing symlink -> `{}` preserved untouched", dest.display()),
                ));
            } else {
                skipped.push((
                    shim_name,
                    format!("existing custom file ({} B) preserved untouched", lmeta.len()),
                ));
            }
            continue;
        }
        create_shim_link_or_copy(&self_exe, &link_path)?;
        installed.push(shim_name);
    }
    Ok((dir, installed, skipped))
}

#[cold]
pub(crate) fn uninstall_wrappers(
    target_dir: Option<&Path>,
) -> Result<(PathBuf, Vec<String>), String> {
    let self_exe = env::current_exe()
        .and_then(|p| fs::canonicalize(&p).map(crate::sys::strip_windows_verbatim).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else { return Ok((dir, removed)) };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        if is_ztest_own_name(&name) || name.contains(BACKUP_TAG) || name.starts_with('.') {
            continue;
        }
        let Ok(lmeta) = fs::symlink_metadata(&p) else { continue };
        if is_existing_ztest_shim(&p, &lmeta, &self_exe) {
            #[cfg(windows)]
            if lmeta.permissions().readonly() {
                let mut perms = lmeta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&p, perms);
            }
            match remove_shim_with_retry(&p) {
                Ok(()) => {
                    if let Some(backup) = latest_backup(&p)
                        && let Err(e) = fs::rename(&backup, &p)
                    {
                        eprintln!(
                            "ztest uninstall-wrappers: could not restore `{}`: {e}",
                            backup.display()
                        );
                    }
                    removed.push(name);
                }
                Err(e) => {
                    eprintln!("ztest uninstall-wrappers: could not remove `{}`: {e}", p.display())
                }
            }
        }
    }
    removed.sort();
    Ok((dir, removed))
}

fn remove_shim_with_retry(p: &Path) -> io::Result<()> {
    #[allow(unused_mut)]
    let mut last_err = match fs::remove_file(p) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    #[cfg(windows)]
    for wait_ms in [20u64, 50, 100, 200] {
        std::thread::sleep(Duration::from_millis(wait_ms));
        match fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn file_contains_ztest_marker(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut buf = [0u8; 65_536];
    let mut tail = [0u8; 16];
    let mut has_tail = false;
    while let Ok(n @ 1..) = f.read(&mut buf) {
        if has_tail {
            let mut seam = [0u8; 32];
            seam[..16].copy_from_slice(&tail);
            let k = n.min(16);
            seam[16..16 + k].copy_from_slice(&buf[..k]);
            if crate::sys::contains_subslice(&seam[..16 + k], ZTEST_MARKER) {
                return true;
            }
        }
        if crate::sys::contains_subslice(&buf[..n], ZTEST_MARKER) {
            return true;
        }
        if n >= 16 {
            tail.copy_from_slice(&buf[n - 16..n]);
            has_tail = true;
        } else {
            has_tail = false;
        }
    }
    false
}

/// Names that belong to `ztest` itself, its installers, and pinned copies (`ztest-0.1.1`).
fn is_ztest_own_name(file_name: &str) -> bool {
    let stem = crate::cli::tool_basename(file_name).to_ascii_lowercase();
    matches!(stem.as_str(), "ztest" | "zentest")
        || stem.starts_with("ztest-")
        || stem.starts_with("ztest.")
}

/// A regular file under a tool's name that holds a copy of some `ztest` build.
fn is_copied_ztest_shim(path: &Path, lmeta: &fs::Metadata) -> bool {
    lmeta.is_file()
        && !path.file_name().is_some_and(|n| is_ztest_own_name(&n.to_string_lossy()))
        && is_any_ztest_binary(path, lmeta)
}

pub(crate) fn is_existing_ztest_shim(path: &Path, lmeta: &fs::Metadata, self_exe: &Path) -> bool {
    if !lmeta.file_type().is_symlink() {
        return is_copied_ztest_shim(path, lmeta);
    }
    match fs::metadata(path) {
        Ok(m) => same_file_identity(path, self_exe) || is_any_ztest_binary(path, &m),
        // Left dangling by a removed `ztest`.
        Err(_) => fs::read_link(path).is_ok_and(|to| {
            to.file_name().is_some_and(|n| is_ztest_own_name(&n.to_string_lossy()))
        }),
    }
}

/// Keeps any regular-file copied shims (`cargo.exe`, `vitest.exe`, etc.) in `bin_dir` byte-synced
/// with a newly installed `ztest` release binary during self-update!
#[cold]
pub(crate) fn refresh_copied_shims_in_dir(bin_dir: &Path, new_exe: &Path) -> usize {
    let Ok(rd) = fs::read_dir(bin_dir) else { return 0 };
    let mut refreshed = 0usize;
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.contains(BACKUP_TAG) || name.contains(".retire.") {
            continue;
        }
        let Ok(lmeta) = fs::symlink_metadata(&p) else { continue };
        if !is_copied_ztest_shim(&p, &lmeta) {
            continue;
        }
        let stage = bin_dir.join(format!(".{name}.ztupd.{}", std::process::id()));
        let staged = fs::copy(new_exe, &stage).is_ok();
        #[cfg(unix)]
        if staged {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&stage, fs::Permissions::from_mode(0o755));
        }
        if staged && crate::sys::atomic_replace_file(&stage, &p).is_ok() {
            refreshed += 1;
        } else {
            let _ = fs::remove_file(&stage);
        }
    }
    refreshed
}

fn resolve_wrapper_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(d) = explicit {
        return Ok(d.to_path_buf());
    }
    user_home_dir()
        .map(|h| h.join(".local").join("bin"))
        .ok_or_else(|| "HOME/USERPROFILE is not set; pass `--dir <DIR>` explicitly".to_string())
}

pub(crate) fn create_shim_link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    let dir =
        dst.parent().ok_or_else(|| format!("missing parent directory for `{}`", dst.display()))?;
    let fname = dst
        .file_name()
        .ok_or_else(|| format!("missing file name for `{}`", dst.display()))?
        .to_string_lossy();
    let (pid, nonce) = (std::process::id(), crate::sys::os_csprng_u64() as u32);
    #[cfg(unix)]
    {
        let stage = dir.join(format!(".{fname}.ztest-stage.{pid}.{nonce:08x}"));
        let _ = fs::remove_file(&stage);
        std::os::unix::fs::symlink(src, &stage).map_err(|e| {
            format!("symlink `{}` -> `{}` failed: {e}", dst.display(), src.display())
        })?;
        fs::rename(&stage, dst).map_err(|e| {
            let _ = fs::remove_file(&stage);
            format!("atomic rename `{}` -> `{}` failed: {e}", stage.display(), dst.display())
        })
    }
    #[cfg(windows)]
    {
        let clean_src = crate::sys::strip_windows_verbatim(src.to_path_buf());
        let stage = dir.join(format!(".{fname}.ztest-stage.{pid}.{nonce:08x}.exe"));
        fs::copy(&clean_src, &stage).map_err(|e| {
            let _ = fs::remove_file(&stage);
            format!("copy shim `{}` -> `{}` failed: {e}", clean_src.display(), stage.display())
        })?;
        crate::sys::atomic_replace_file(&stage, dst).map_err(|e| {
            let _ = fs::remove_file(&stage);
            format!("replace shim `{}` failed: {e}", dst.display())
        })
    }
}
