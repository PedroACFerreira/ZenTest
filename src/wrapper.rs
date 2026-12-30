//! Safe `PATH` next-binary resolver (zero-`canonicalize` fast path), `ZTEST_SEEN_BINS` bounded
//! loop breaker, cross-OS Windows `PATHEXT`/`.cmd`/`.exe` shim resolution, copied-shim update sync,
//! and 4-way set-associative stock-tool content hash cache.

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
        same_file_identity, try_lock_bounded, user_home_dir,
    },
};

pub const SEEN_BINS_ENV: &str = "ZTEST_SEEN_BINS";
const MAX_WRAPPER_HOPS: usize = 6;
const ZTEST_MARKER: &[u8; 16] = b"ZTEST_SELF7C3E9A";

pub const DEFAULT_WRAPPER_TOOLS: &[&str] =
    &["cargo", "cargo-nextest", "uv", "vitest", "jest", "go", "ruff", "ty", "oxlint"];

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
                fs::symlink_metadata(p)
                    .is_ok_and(|m| !m.file_type().is_symlink())
                    .then(|| p.to_path_buf())
                    .or_else(|| fs::canonicalize(p).ok())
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

pub(crate) fn resolve_real_tool_os(tool_name: &OsStr) -> Result<ResolvedTool, String> {
    let self_id = self_exe_identity();
    let (prior_hops, mut seen) = parse_seen_bins(&env::var_os(SEEN_BINS_ENV), self_id.tag);
    let nested_reentry = prior_hops >= 1;
    if prior_hops >= MAX_WRAPPER_HOPS {
        return Err(format!(
            "ztest wrapper recursion limit ({MAX_WRAPPER_HOPS} hops) exceeded while resolving `{}`",
            tool_name.to_string_lossy()
        ));
    }
    if let Some(ref sc) = self_id.canon
        && !seen.iter().any(|p| p == sc)
    {
        seen.push(sc.clone());
    }
    #[cfg(unix)]
    let seen_di: Vec<(u64, u64)> = if seen.len() > 1 {
        use std::os::unix::fs::MetadataExt;
        seen.iter().filter_map(|p| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))).collect()
    } else {
        Vec::new()
    };
    #[cfg(not(unix))]
    let seen_di: Vec<(u64, u64)> = Vec::new();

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
            if is_self_meta(&meta, &cand_path, self_id)
                || is_in_seen(&cand_path, &meta, &seen, &seen_di)
            {
                return Err(format!(
                    "ztest: `{}` resolves back to ztest itself",
                    tool_name.to_string_lossy()
                ));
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
    let mut backup_fallback: Option<(PathBuf, fs::Metadata)> = None;
    let mut first_seen_non_self: Option<(PathBuf, fs::Metadata)> = None;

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
            let candidate = if ext.is_empty() {
                dir.join(probe_name)
            } else {
                let mut os = probe_name.to_os_string();
                os.push(ext);
                dir.join(os)
            };
            let Ok(meta) = fs::metadata(&candidate) else { continue };
            if !is_executable_meta(&candidate, &meta) {
                continue;
            }
            if is_self_meta(&meta, &candidate, self_id) {
                if backup_fallback.is_none() {
                    let mut bak_name = candidate.file_name().unwrap_or(probe_name).to_os_string();
                    bak_name.push(".bak-pre-ztest");
                    let bak_cand = dir.join(bak_name);
                    if let Ok(bm) = fs::metadata(&bak_cand)
                        && is_executable_meta(&bak_cand, &bm)
                        && !is_self_meta(&bm, &bak_cand, self_id)
                        && !is_in_seen(&bak_cand, &bm, &seen, &seen_di)
                    {
                        backup_fallback = Some((bak_cand, bm));
                    }
                }
                continue;
            }
            if is_in_seen(&candidate, &meta, &seen, &seen_di) {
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
        "ztest: could not locate real `{}` binary on PATH (checked all entries outside ztest)",
        tool_name.to_string_lossy()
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
fn is_in_seen(
    candidate: &Path,
    meta: &fs::Metadata,
    seen: &[PathBuf],
    seen_di: &[(u64, u64)],
) -> bool {
    if seen.len() <= 1 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let cand_di = (meta.dev(), meta.ino());
        seen.iter().any(|p| p == candidate) || seen_di.contains(&cand_di)
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, seen_di);
        seen.iter().any(|p| p == candidate || same_file_identity(p, candidate))
    }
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
    let key = stock_meta_key(canon, meta);
    if let Some(cached) = lookup_stock_bin_cache(key) {
        return cached;
    }
    let Ok(mut f) = fs::File::open(canon) else { return false };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    let is_bin = magic == [0x7f, b'E', b'L', b'F']
        || matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
        || &magic[..2] == b"MZ";
    store_stock_bin_cache(key, is_bin);
    is_bin
}

const STOCK_SETS: usize = 64;
const STOCK_WAYS: usize = 4;
const STOCK_SLOT_BYTES: usize = 24;
const STOCK_TABLE_BYTES: usize = STOCK_SETS * STOCK_WAYS * STOCK_SLOT_BYTES;
const STOCK_CACHE_MAGIC: &[u8; 8] = b"ZTSTKB02";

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

fn lookup_stock_bin_cache(key: (u64, u64)) -> Option<bool> {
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

fn store_stock_bin_cache(key: (u64, u64), is_bin: bool) {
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

fn encode_seen_bins(self_tag: u64, hops: usize, paths: &[PathBuf]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut out = format!("{self_tag:016x}:{}:", hops.min(MAX_WRAPPER_HOPS)).into_bytes();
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
        let mut out = OsString::from(format!("{self_tag:016x}:{}:", hops.min(MAX_WRAPPER_HOPS)));
        out.push(env::join_paths(paths.iter().take(MAX_WRAPPER_HOPS)).unwrap_or_default());
        out
    }
}

fn parse_seen_bins(raw: &Option<OsString>, self_tag: u64) -> (usize, Vec<PathBuf>) {
    let Some(val) = raw else { return (0, Vec::new()) };
    let bytes = val.as_os_str().as_encoded_bytes();
    let mut parts = bytes.splitn(3, |&b| b == b':');
    let (Some(tag_b), Some(hops_b), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return (0, Vec::new());
    };
    let (Ok(tag_s), Ok(hops_s)) = (std::str::from_utf8(tag_b), std::str::from_utf8(hops_b)) else {
        return (0, Vec::new());
    };
    let (Ok(parsed_tag), Ok(hops)) = (u64::from_str_radix(tag_s, 16), hops_s.parse::<usize>())
    else {
        return (0, Vec::new());
    };
    if parsed_tag != self_tag {
        return (0, Vec::new());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let paths = rest
            .split(|&b| b == b':')
            .filter(|seg| !seg.is_empty())
            .take(MAX_WRAPPER_HOPS)
            .map(|seg| PathBuf::from(OsStr::from_bytes(seg)))
            .collect();
        (hops, paths)
    }
    #[cfg(not(unix))]
    {
        let Some(rest_s) = std::str::from_utf8(rest).ok() else { return (0, Vec::new()) };
        let paths = env::split_paths(OsStr::new(rest_s))
            .filter(|p| !p.as_os_str().is_empty())
            .take(MAX_WRAPPER_HOPS)
            .collect();
        (hops, paths)
    }
}

pub(crate) fn apply_child_wrapper_env(cmd: &mut std::process::Command, next_seen: &OsStr) {
    for k in ["ZTEST_FORCE_DISTILL", "ZTEST_PASSTHROUGH", "ZTEST_RAW", "ZTEST_BYPASS"] {
        cmd.env_remove(k);
    }
    if next_seen.is_empty() {
        cmd.env_remove(SEEN_BINS_ENV);
    } else {
        cmd.env(SEEN_BINS_ENV, next_seen);
    }
}

pub(crate) fn platform_shim_filename(tool: &str) -> String {
    #[cfg(windows)]
    {
        if tool.len() > 4 && tool.as_bytes()[tool.len() - 4..].eq_ignore_ascii_case(b".exe") {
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

    let (mut installed, mut skipped) = (Vec::new(), Vec::new());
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
        .and_then(|p| fs::canonicalize(&p).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else { return Ok((dir, removed)) };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        let stem = crate::cli::tool_basename(&name);
        if stem.eq_ignore_ascii_case("ztest")
            || stem.eq_ignore_ascii_case("zentest")
            || name.contains(".bak-pre-ztest")
            || name.starts_with('.')
        {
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
    for wait_ms in [20u64, 50, 100, 200] {
        std::thread::sleep(Duration::from_millis(wait_ms));
        match fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn file_contains_ztest_marker(path: &Path, len: u64) -> bool {
    if !(4096..=32 * 1024 * 1024).contains(&len) {
        return false;
    }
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

pub(crate) fn is_existing_ztest_shim(path: &Path, lmeta: &fs::Metadata, self_exe: &Path) -> bool {
    if lmeta.file_type().is_symlink() {
        return same_file_identity(path, self_exe);
    }
    if lmeta.is_file() {
        if same_file_identity(path, self_exe) {
            return true;
        }
        #[cfg(windows)]
        {
            let sid = self_exe_identity();
            if sid.len > 0 && lmeta.len() == sid.len && is_self_meta(lmeta, path, sid) {
                return true;
            }
        }
        return file_contains_ztest_marker(path, lmeta.len());
    }
    false
}

/// Keeps any regular-file copied shims (`cargo.exe`, `vitest.exe`, etc.) in `bin_dir` byte-synced
/// with a newly installed `ztest` release binary during self-update!
#[cold]
pub(crate) fn refresh_copied_shims_in_dir(
    bin_dir: &Path,
    old_self_exe: &Path,
    new_exe: &Path,
) -> usize {
    let Ok(rd) = fs::read_dir(bin_dir) else { return 0 };
    let mut refreshed = 0usize;
    for ent in rd.flatten() {
        let p = ent.path();
        let name = ent.file_name().to_string_lossy().into_owned();
        let stem = crate::cli::tool_basename(&name);
        if stem.eq_ignore_ascii_case("ztest")
            || stem.eq_ignore_ascii_case("zentest")
            || name.starts_with('.')
            || name.contains(".bak-pre-ztest")
            || name.contains(".old.")
            || name.contains(".retire.")
        {
            continue;
        }
        let Ok(lmeta) = fs::symlink_metadata(&p) else { continue };
        if !lmeta.file_type().is_file() || !is_existing_ztest_shim(&p, &lmeta, old_self_exe) {
            continue;
        }
        let stage = bin_dir.join(format!(".{name}.ztupd.{}", std::process::id()));
        if fs::copy(new_exe, &stage).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&stage, fs::Permissions::from_mode(0o755));
            }
            if crate::sys::atomic_replace_file(&stage, &p).is_ok() {
                refreshed += 1;
            } else {
                #[cfg(windows)]
                {
                    let old = bin_dir.join(format!(".{name}.old.{}", std::process::id()));
                    let _ = fs::remove_file(&old);
                    if fs::rename(&p, &old).is_ok() {
                        if fs::rename(&stage, &p).is_ok() {
                            let _ = fs::remove_file(&old);
                            refreshed += 1;
                        } else {
                            let _ = fs::rename(&old, &p);
                        }
                    }
                }
                let _ = fs::remove_file(&stage);
            }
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
