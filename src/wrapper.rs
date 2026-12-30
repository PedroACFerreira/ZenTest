//! Safe `PATH` next-binary resolver (zero-`canonicalize` fast path), `ZTEST_SEEN_BINS` bounded
//! loop breaker, cross-OS Windows `PATHEXT`/`.cmd`/`.exe` shim resolution, and 4-way set-associative
//! stock-tool content hash cache (queried lazily by `--doctor` only, zero syscalls on hot runs).

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use crate::{
    auth::fast_hash64,
    sys::{
        atomic_write_private, cache_v1_dir_ref, open_private_rw, path_unique_id,
        same_file_identity, try_lock_bounded,
    },
};

pub const SEEN_BINS_ENV: &str = "ZTEST_SEEN_BINS";
const MAX_WRAPPER_HOPS: usize = 6;

/// Default opt-in wrapper tools (deliberately excludes `pytest` unless explicitly named, and NEVER
/// overwrites any non-`ztest` file or script such as `~/.local/bin/pytest`!).
pub const DEFAULT_WRAPPER_TOOLS: &[&str] =
    &["cargo", "cargo-nextest", "vitest", "jest", "go", "ruff", "ty", "oxlint"];

struct SelfExeIdentity {
    canon: Option<PathBuf>,
    tag: u64,
    unique_id: Option<(u64, u64)>,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    content_hash: OnceLock<Option<u64>>,
}

fn self_exe_identity() -> &'static SelfExeIdentity {
    static SELF_ID: OnceLock<SelfExeIdentity> = OnceLock::new();
    SELF_ID.get_or_init(|| {
        let exe = env::current_exe().ok();
        #[cfg(target_os = "linux")]
        let canon = exe
            .as_deref()
            .and_then(|p| {
                if fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink()) {
                    Some(p.to_path_buf())
                } else {
                    fs::canonicalize(p).ok()
                }
            })
            .or(exe);
        #[cfg(not(target_os = "linux"))]
        let canon = exe
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .or(exe)
            .map(crate::sys::strip_windows_verbatim);

        let unique_id = canon.as_deref().and_then(path_unique_id);
        let tag = unique_id.map_or_else(
            || canon.as_deref().map_or(0, |p| fast_hash64(p.to_string_lossy().as_bytes())),
            |(d, i)| {
                let mut b = [0u8; 16];
                b[..8].copy_from_slice(&d.to_le_bytes());
                b[8..].copy_from_slice(&i.to_le_bytes());
                fast_hash64(&b)
            },
        );
        #[cfg(not(unix))]
        let len = canon.as_deref().and_then(|p| fs::metadata(p).ok()).map_or(0, |m| m.len());
        SelfExeIdentity {
            canon,
            tag,
            unique_id,
            #[cfg(not(unix))]
            len,
            #[cfg(not(unix))]
            content_hash: OnceLock::new(),
        }
    })
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedTool {
    pub path: PathBuf,
    pub meta: fs::Metadata,
    pub next_seen: OsString,
    pub nested_reentry: bool,
}

/// Resolves the next real executable for `tool_name` along `PATH` without ever re-entering `ztest`
/// or looping across wrapper chains (`<= 6` hops), using direct `(dev, ino)` / Win32 file-ID checks
/// and zero `stock-tool-bins.v2` reads on the hot path!
pub(crate) fn resolve_real_tool(tool_name: &str) -> Result<ResolvedTool, String> {
    resolve_real_tool_os(OsStr::new(tool_name))
}

#[cfg(windows)]
fn win_has_explicit_launchable_ext(name: &OsStr) -> bool {
    let b = name.as_encoded_bytes();
    if b.len() < 4 {
        return false;
    }
    let tail = &b[b.len() - 4..];
    tail.eq_ignore_ascii_case(b".exe")
        || tail.eq_ignore_ascii_case(b".com")
        || tail.eq_ignore_ascii_case(b".cmd")
        || tail.eq_ignore_ascii_case(b".bat")
}

#[cfg(windows)]
fn win_strip_exe_for_shim_stem(name: &OsStr) -> Option<OsString> {
    let s = name.to_str()?;
    if s.len() > 4 && s[s.len() - 4..].eq_ignore_ascii_case(".exe") {
        Some(OsString::from(&s[..s.len() - 4]))
    } else {
        None
    }
}

pub(crate) fn resolve_real_tool_os(tool_name: &OsStr) -> Result<ResolvedTool, String> {
    let disp = tool_name.to_string_lossy();
    let self_id = self_exe_identity();
    let (prior_hops, mut seen) = parse_seen_bins(&env::var_os(SEEN_BINS_ENV), self_id.tag);
    let nested_reentry = prior_hops >= 1;
    if prior_hops >= MAX_WRAPPER_HOPS {
        return Err(format!(
            "ztest wrapper recursion limit ({MAX_WRAPPER_HOPS} hops) exceeded while resolving `{disp}`"
        ));
    }
    if let Some(ref sc) = self_id.canon
        && !seen.iter().any(|p| p == sc)
    {
        seen.push(sc.clone());
    }

    // Explicit path with separator (`./script.sh`, `/usr/bin/cargo`, `node_modules\.bin\vitest`, etc.)
    let req_path = Path::new(tool_name);
    if req_path.components().count() > 1 {
        let exts = candidate_extensions_for_name(tool_name);
        for ext in &exts {
            let cand_path = if ext.is_empty() {
                req_path.to_path_buf()
            } else {
                let mut os = tool_name.to_os_string();
                os.push(ext);
                PathBuf::from(os)
            };
            let Ok(meta) = fs::metadata(&cand_path) else { continue };
            if !is_executable_meta(&cand_path, &meta) {
                continue;
            }
            if is_self_or_seen(&cand_path, &meta, self_id, &seen) {
                return Err(format!("ztest: `{disp}` resolves back to ztest itself"));
            }
            let canon = match fs::symlink_metadata(&cand_path) {
                Ok(lm) if !lm.file_type().is_symlink() && cand_path.is_absolute() => {
                    cand_path.clone()
                }
                _ => fs::canonicalize(&cand_path).unwrap_or_else(|_| cand_path.clone()),
            };
            seen.push(canon);
            let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
            return Ok(ResolvedTool { path: cand_path, meta, next_seen, nested_reentry });
        }
        if fs::metadata(req_path).is_ok() {
            return Err(format!("ztest: `{disp}` is not executable"));
        }
        return Err(format!("ztest: `{disp}` not found"));
    }

    // On Windows, if invoked as `vitest.exe` shim, strip `.exe` to stem `vitest` so `PATHEXT`
    // probes `vitest.exe`, `vitest.com`, `vitest.cmd`, `vitest.bat` in order (discovering npm's `vitest.cmd`!).
    #[cfg(windows)]
    let stem_override = win_strip_exe_for_shim_stem(tool_name);
    #[cfg(windows)]
    let probe_name: &OsStr = stem_override.as_deref().unwrap_or(tool_name);
    #[cfg(not(windows))]
    let probe_name: &OsStr = tool_name;

    let path_var = env::var_os("PATH").unwrap_or_default();
    let exts = candidate_extensions_for_name(probe_name);
    let mut backup_fallback: Option<(PathBuf, fs::Metadata)> = None;
    let mut first_seen_non_self: Option<(PathBuf, fs::Metadata)> = None;

    #[allow(unused_mut)]
    let mut search_dirs: Vec<PathBuf> = env::split_paths(&path_var).collect();
    #[cfg(windows)]
    {
        // Mirror Win32 `CreateProcessW` implicit `%SystemRoot%\System32` & `%SystemRoot%` search
        // when `PATH` is stripped or overridden by minimal CI/Task-Scheduler/Wine environments!
        let sys_root = env::var_os("SystemRoot")
            .or_else(|| env::var_os("WINDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let sys32 = sys_root.join("System32");
        if !search_dirs.iter().any(|d| d == &sys32) {
            search_dirs.push(sys32);
        }
        if !search_dirs.iter().any(|d| d == &sys_root) {
            search_dirs.push(sys_root);
        }
    }

    for dir in search_dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let candidate = if ext.is_empty() {
                dir.join(probe_name)
            } else {
                let mut os = probe_name.to_os_string();
                os.push(ext);
                dir.join(os)
            };
            let Ok(meta) = fs::metadata(&candidate) else {
                continue;
            };
            if !is_executable_meta(&candidate, &meta) {
                continue;
            }
            if is_self_meta(&meta, &candidate, self_id) {
                // If `--shims` backed up the user's sole `<tool>` to `<tool>.bak-pre-ztest` in
                // this directory, remember it as a fallback if no other `PATH` entry exists!
                if backup_fallback.is_none() {
                    let mut bak_name = candidate.file_name().unwrap_or(probe_name).to_os_string();
                    bak_name.push(".bak-pre-ztest");
                    let bak_cand = dir.join(bak_name);
                    if let Ok(bm) = fs::metadata(&bak_cand)
                        && is_executable_meta(&bak_cand, &bm)
                        && !is_self_or_seen(&bak_cand, &bm, self_id, &seen)
                    {
                        backup_fallback = Some((bak_cand, bm));
                    }
                }
                continue;
            }
            if is_in_seen(&candidate, &meta, &seen) {
                if first_seen_non_self.is_none() {
                    first_seen_non_self = Some((candidate, meta));
                }
                continue;
            }
            let seen_entry = if seen.len() <= 1 {
                match fs::symlink_metadata(&candidate) {
                    Ok(lm) if !lm.file_type().is_symlink() => candidate.clone(),
                    _ => fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone()),
                }
            } else {
                let canon = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                if seen.iter().any(|p| p == &canon || same_file_identity(p, &canon)) {
                    if first_seen_non_self.is_none() {
                        first_seen_non_self = Some((candidate, meta));
                    }
                    continue;
                }
                canon
            };
            seen.push(seen_entry);
            let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
            return Ok(ResolvedTool { path: candidate, meta, next_seen, nested_reentry });
        }
    }

    if let Some((bak, bm)) = backup_fallback {
        seen.push(fs::canonicalize(&bak).unwrap_or_else(|_| bak.clone()));
        let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
        return Ok(ResolvedTool { path: bak, meta: bm, next_seen, nested_reentry });
    }

    // Subprocess re-entry (`cargo test` integration test invoking `cargo` again)
    if let Some((reentry_cand, reentry_meta)) = first_seen_non_self {
        let mut fresh_seen = Vec::with_capacity(2);
        if let Some(ref sc) = self_id.canon {
            fresh_seen.push(sc.clone());
        }
        fresh_seen.push(fs::canonicalize(&reentry_cand).unwrap_or_else(|_| reentry_cand.clone()));
        let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &fresh_seen);
        return Ok(ResolvedTool {
            path: reentry_cand,
            meta: reentry_meta,
            next_seen,
            nested_reentry,
        });
    }

    Err(format!(
        "ztest: could not locate real `{disp}` binary on PATH (checked all entries outside ztest)"
    ))
}

#[inline]
fn is_self_meta(meta: &fs::Metadata, candidate: &Path, self_id: &SelfExeIdentity) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = candidate;
        self_id.unique_id == Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        if let (Some(sid), Some(cid)) = (self_id.unique_id, path_unique_id(candidate))
            && sid == cid
        {
            return true;
        }
        if self_id.canon.as_deref().is_some_and(|sc| same_file_identity(candidate, sc)) {
            return true;
        }
        // Cross-drive / FAT32 / exFAT `.exe` shim copy check: only hashes `candidate` when its
        // byte size equals `ztest.exe` (`0` reads for every non-matching tool on PATH!).
        if self_id.len > 0 && meta.len() == self_id.len {
            let sh = self_id.content_hash.get_or_init(|| {
                self_id.canon.as_deref().and_then(|p| fs::read(p).ok()).map(|b| fast_hash64(&b))
            });
            if let Some(self_h) = *sh
                && let Ok(cand_bytes) = fs::read(candidate)
            {
                return fast_hash64(&cand_bytes) == self_h;
            }
        }
        false
    }
}

#[inline]
fn is_in_seen(candidate: &Path, meta: &fs::Metadata, seen: &[PathBuf]) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if seen.len() <= 1 {
            return false;
        }
        let cand_di = (meta.dev(), meta.ino());
        for p in seen {
            if p == candidate {
                return true;
            }
            if let Ok(pm) = fs::metadata(p)
                && (pm.dev(), pm.ino()) == cand_di
            {
                return true;
            }
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        if seen.len() <= 1 {
            return false;
        }
        seen.iter().any(|p| p == candidate || same_file_identity(p, candidate))
    }
}

#[inline]
fn is_self_or_seen(
    candidate: &Path,
    meta: &fs::Metadata,
    self_id: &SelfExeIdentity,
    seen: &[PathBuf],
) -> bool {
    is_self_meta(meta, candidate, self_id) || is_in_seen(candidate, meta, seen)
}

fn candidate_extensions_for_name(name: &OsStr) -> Vec<String> {
    #[cfg(windows)]
    {
        // CRITICAL Windows invariant: NEVER try empty `""` before `PATHEXT` when `name` has no
        // launchable Win32 extension — otherwise npm's extensionless `#!/bin/sh` Unix script
        // (`node_modules/.bin/vitest`) is picked ahead of `vitest.cmd`, failing `CreateProcessW`
        // with `ERROR_BAD_EXE_FORMAT` (OS error 193)!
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

/// Checks whether `canon` is a genuine binary executable (ELF / Mach-O / PE, >= 4 KiB) rather than
/// a `#!` shell/python wrapper script. Called lazily by `ztest --doctor` ONLY!
#[cold]
pub(crate) fn is_stock_binary_meta(canon: &Path, meta: &fs::Metadata) -> bool {
    if !meta.is_file() || meta.len() < 4096 {
        return false;
    }
    let key = stock_meta_key(canon, meta);
    if let Some(cached) = lookup_stock_bin_cache(key) {
        return cached;
    }
    let Ok(mut f) = fs::File::open(canon) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    let is_bin = magic == [0x7f, b'E', b'L', b'F']
        || magic == [0xfe, 0xed, 0xfa, 0xce]
        || magic == [0xce, 0xfa, 0xed, 0xfe]
        || magic == [0xfe, 0xed, 0xfa, 0xcf]
        || magic == [0xcf, 0xfa, 0xed, 0xfe]
        || magic == [0xca, 0xfe, 0xba, 0xbe]
        || &magic[..2] == b"MZ";
    store_stock_bin_cache(key, is_bin);
    is_bin
}

const STOCK_SETS: usize = 64;
const STOCK_WAYS: usize = 4;
const STOCK_SLOT_BYTES: usize = 24;
const STOCK_TABLE_BYTES: usize = STOCK_SETS * STOCK_WAYS * STOCK_SLOT_BYTES;

fn stock_meta_key(path: &Path, meta: &fs::Metadata) -> (u64, u64) {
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
        let lo = (h as u64).max(1);
        let hi = ((h >> 64) as u64).max(1);
        (lo, hi)
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_nanos()) as u64;
        let (vol, idx) = path_unique_id(path).unwrap_or((0, 0));
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&vol.to_le_bytes());
        buf.extend_from_slice(&idx.to_le_bytes());
        buf.extend_from_slice(path.to_string_lossy().as_bytes());
        buf.extend_from_slice(&meta.len().to_le_bytes());
        buf.extend_from_slice(&mtime_ns.to_le_bytes());
        let h = crate::auth::fast_hash128(&buf);
        let lo = (h as u64).max(1);
        let hi = ((h >> 64) as u64).max(1);
        (lo, hi)
    }
}

const STOCK_CACHE_MAGIC: &[u8; 8] = b"ZTSTKB02";

fn stock_cache_file() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("stock-tool-bins.v2"))
}

fn lookup_stock_bin_cache(key: (u64, u64)) -> Option<bool> {
    let p = stock_cache_file()?;
    let mut f = crate::sys::open_private_ro(&p)?;
    let mut raw = Vec::with_capacity(STOCK_TABLE_BYTES + 24);
    f.read_to_end(&mut raw).ok()?;
    if raw.len() != STOCK_TABLE_BYTES + 24 || &raw[0..8] != STOCK_CACHE_MAGIC {
        return None;
    }
    let tag: [u8; 8] = raw[8..16].try_into().ok()?;
    let body = &raw[16..];
    if !crate::auth::verify_domain_body(STOCK_CACHE_MAGIC, body, &tag) {
        return None;
    }
    let table = &body[8..];
    let set_off = ((key.0 as usize) & (STOCK_SETS - 1)) * STOCK_WAYS * STOCK_SLOT_BYTES;
    for way in 0..STOCK_WAYS {
        let off = set_off + way * STOCK_SLOT_BYTES;
        let k0 = u64::from_le_bytes(table[off..off + 8].try_into().ok()?);
        let k1 = u64::from_le_bytes(table[off + 8..off + 16].try_into().ok()?);
        if (k0, k1) == key {
            let v = u64::from_le_bytes(table[off + 16..off + 24].try_into().ok()?);
            return Some(v == 1);
        }
    }
    None
}

fn store_stock_bin_cache(key: (u64, u64), is_bin: bool) {
    let Some(p) = stock_cache_file() else { return };
    if let Some(parent) = p.parent() {
        let _ = crate::sys::ensure_private_dir_cached(parent);
    }
    let lock_path = p.with_extension("v2.lock");
    let Ok(lf) = open_private_rw(&lock_path, false) else { return };
    if !try_lock_bounded(&lf, Duration::from_millis(250)) {
        return;
    }

    let mut table = vec![0u8; STOCK_TABLE_BYTES];
    if let Some(mut ef) = crate::sys::open_private_ro(&p) {
        let mut raw = Vec::with_capacity(STOCK_TABLE_BYTES + 24);
        if ef.read_to_end(&mut raw).is_ok()
            && raw.len() == STOCK_TABLE_BYTES + 24
            && &raw[0..8] == STOCK_CACHE_MAGIC
            && let Ok(tag) = raw[8..16].try_into()
            && crate::auth::verify_domain_body(STOCK_CACHE_MAGIC, &raw[16..], &tag)
        {
            table.copy_from_slice(&raw[24..]);
        }
    }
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

    let mut body = Vec::with_capacity(8 + STOCK_TABLE_BYTES);
    body.extend_from_slice(&(STOCK_SETS as u64).to_le_bytes());
    body.extend_from_slice(&table);
    let Some(mac) = crate::auth::sign_domain_body(STOCK_CACHE_MAGIC, &body) else { return };
    let mut out = Vec::with_capacity(24 + STOCK_TABLE_BYTES);
    out.extend_from_slice(STOCK_CACHE_MAGIC);
    out.extend_from_slice(&mac);
    out.extend_from_slice(&body);
    let _ = atomic_write_private(&p, "stk", &out);
    drop(lf);
}

fn encode_seen_bins(self_tag: u64, hops: usize, paths: &[PathBuf]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let hdr = format!("{self_tag:016x}:{}:", hops.min(MAX_WRAPPER_HOPS));
        let mut out = hdr.into_bytes();
        for (idx, p) in paths.iter().take(MAX_WRAPPER_HOPS).enumerate() {
            if idx > 0 {
                out.push(b':');
            }
            out.extend_from_slice(p.as_os_str().as_bytes());
        }
        OsString::from_vec(out)
    }
    #[cfg(not(unix))]
    {
        let joined = env::join_paths(paths.iter().take(MAX_WRAPPER_HOPS)).unwrap_or_default();
        let mut out = OsString::from(format!("{self_tag:016x}:{}:", hops.min(MAX_WRAPPER_HOPS)));
        out.push(joined);
        out
    }
}

fn parse_seen_bins(raw: &Option<OsString>, self_tag: u64) -> (usize, Vec<PathBuf>) {
    let Some(val) = raw else {
        return (0, Vec::new());
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = val.as_os_str().as_bytes();
        let mut parts = bytes.splitn(3, |&b| b == b':');
        let (Some(tag_b), Some(hops_b), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            return (0, Vec::new());
        };
        let Ok(tag_s) = std::str::from_utf8(tag_b) else { return (0, Vec::new()) };
        let Ok(hops_s) = std::str::from_utf8(hops_b) else { return (0, Vec::new()) };
        let Ok(parsed_tag) = u64::from_str_radix(tag_s, 16) else {
            return (0, Vec::new());
        };
        if parsed_tag != self_tag {
            return (0, Vec::new());
        }
        let Ok(hops) = hops_s.parse::<usize>() else {
            return (0, Vec::new());
        };
        let paths: Vec<PathBuf> = rest
            .split(|&b| b == b':')
            .filter(|seg| !seg.is_empty())
            .take(MAX_WRAPPER_HOPS)
            .map(|seg| PathBuf::from(OsStr::from_bytes(seg)))
            .collect();
        (hops, paths)
    }
    #[cfg(not(unix))]
    {
        let Some(s) = val.to_str() else {
            return (0, Vec::new());
        };
        let mut parts = s.splitn(3, ':');
        let (Some(tag_s), Some(hops_s), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            return (0, Vec::new());
        };
        let Ok(parsed_tag) = u64::from_str_radix(tag_s, 16) else {
            return (0, Vec::new());
        };
        if parsed_tag != self_tag {
            return (0, Vec::new());
        }
        let Ok(hops) = hops_s.parse::<usize>() else {
            return (0, Vec::new());
        };
        let paths: Vec<PathBuf> = env::split_paths(OsStr::new(rest))
            .filter(|p| !p.as_os_str().is_empty())
            .take(MAX_WRAPPER_HOPS)
            .collect();
        (hops, paths)
    }
}

/// Scrubs internal `ztest` control vars before invoking a downstream tool, while preserving
/// user-set `ZTEST_NO_STATS` so sub-invocations continue honoring telemetry opt-out!
pub(crate) fn apply_child_wrapper_env(cmd: &mut std::process::Command, next_seen: &OsStr) {
    cmd.env_remove("ZTEST_FORCE_DISTILL");
    cmd.env_remove("ZTEST_PASSTHROUGH");
    cmd.env_remove("ZTEST_RAW");
    cmd.env_remove("ZTEST_BYPASS");
    if next_seen.is_empty() {
        cmd.env_remove(SEEN_BINS_ENV);
    } else {
        cmd.env(SEEN_BINS_ENV, next_seen);
    }
}

pub(crate) fn platform_shim_filename(tool: &str) -> String {
    #[cfg(windows)]
    {
        if tool.len() > 4 && tool[tool.len() - 4..].eq_ignore_ascii_case(".exe") {
            tool.to_string()
        } else {
            format!("{tool}.exe")
        }
    }
    #[cfg(not(windows))]
    {
        tool.to_string()
    }
}

/// Installs opt-in shims (`cargo -> ztest` on Unix; `cargo.exe -> ztest.exe` symlink/hardlink/copy
/// on Windows without requiring Developer Mode or Admin!).
/// NEVER overwrites an existing regular file or symlink that points anywhere other than `ztest`.
pub(crate) type WrapperInstallSummary = (PathBuf, Vec<String>, Vec<(String, String)>);

#[cold]
pub(crate) fn install_wrappers(
    target_dir: Option<&Path>,
    requested_tools: &[String],
) -> Result<WrapperInstallSummary, String> {
    let self_exe = env::current_exe()
        .and_then(|p| fs::canonicalize(&p).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create wrapper directory `{}`: {e}", dir.display()))?;

    let tools: Vec<String> = if requested_tools.is_empty() {
        DEFAULT_WRAPPER_TOOLS.iter().map(|s| (*s).to_string()).collect()
    } else {
        requested_tools.to_vec()
    };

    let mut installed = Vec::new();
    let mut skipped = Vec::new();

    for raw_tool in tools {
        let stem = crate::cli::tool_basename(&raw_tool);
        if stem.eq_ignore_ascii_case("ztest")
            || stem.eq_ignore_ascii_case("zentest")
            || raw_tool.contains('/')
            || raw_tool.contains('\\')
        {
            skipped.push((raw_tool, "invalid wrapper name".to_string()));
            continue;
        }
        let shim_name = platform_shim_filename(stem);
        let link_path = dir.join(&shim_name);
        if let Ok(lmeta) = fs::symlink_metadata(&link_path) {
            if is_existing_ztest_shim(&link_path, &lmeta, &self_exe) {
                installed.push(format!("{shim_name} (already linked)"));
                continue;
            }
            if lmeta.file_type().is_symlink() {
                let dest = fs::read_link(&link_path).unwrap_or_default();
                skipped.push((
                    shim_name,
                    format!("existing symlink -> `{}` preserved untouched", dest.display()),
                ));
                continue;
            }
            skipped.push((
                shim_name,
                format!("existing custom file ({} B) preserved untouched", lmeta.len()),
            ));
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
        .and_then(|p| fs::canonicalize(&p).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok((dir, removed));
    };
    let entries: Vec<fs::DirEntry> = rd.flatten().collect();
    for ent in entries {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        if crate::cli::tool_basename(&name).eq_ignore_ascii_case("ztest") {
            continue;
        }
        let Ok(lmeta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if is_existing_ztest_shim(&p, &lmeta, &self_exe) {
            #[cfg(windows)]
            if lmeta.permissions().readonly() {
                let mut perms = lmeta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&p, perms);
            }
            match remove_shim_with_retry(&p) {
                Ok(()) => removed.push(name),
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
    {
        for wait_ms in [20u64, 50, 100, 200] {
            std::thread::sleep(Duration::from_millis(wait_ms));
            match fs::remove_file(p) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            }
        }
    }
    Err(last_err)
}

pub(crate) fn is_existing_ztest_shim(path: &Path, lmeta: &fs::Metadata, self_exe: &Path) -> bool {
    if lmeta.file_type().is_symlink() {
        return same_file_identity(path, self_exe);
    }
    #[cfg(windows)]
    {
        if lmeta.is_file() {
            if same_file_identity(path, self_exe) {
                return true;
            }
            let sid = self_exe_identity();
            if sid.len > 0 && lmeta.len() == sid.len {
                return is_self_meta(lmeta, path, sid);
            }
        }
    }
    false
}

fn resolve_wrapper_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(d) = explicit {
        return Ok(d.to_path_buf());
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME/USERPROFILE is not set; pass `--dir <DIR>` explicitly".to_string())?;
    Ok(home.join(".local").join("bin"))
}

pub(crate) fn create_shim_link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let stage = dst.with_extension(format!("ztest-stage.{}", std::process::id()));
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
        // Use an independent `.exe` copy (NOT an NTFS hardlink to `ztest.exe`!): on Windows NT,
        // an executing binary's `SEC_IMAGE` section locks its entire MFT `FCB`, which causes
        // `DeleteFileW` on any hardlink (`ztest uninstall-wrappers`) to fail with `ERROR_ACCESS_DENIED (5)`
        // while `ztest.exe` itself is running! An atomic `.exe` copy (~930 KiB) requires zero
        // Admin / zero Developer Mode, works across drives/FAT32/ReFS/NTFS, and unlinks cleanly.
        let clean_src = crate::sys::strip_windows_verbatim(src.to_path_buf());
        let stage = dst.with_extension(format!("ztest-stage.{}.exe", std::process::id()));
        fs::copy(&clean_src, &stage).map_err(|e| {
            format!("copy shim `{}` -> `{}` failed: {e}", clean_src.display(), stage.display())
        })?;
        crate::sys::atomic_replace_file(&stage, dst).map_err(|e| {
            let _ = fs::remove_file(&stage);
            format!("replace shim `{}` failed: {e}", dst.display())
        })
    }
}
