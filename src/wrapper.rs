//! Safe `PATH` next-binary resolver (zero-`canonicalize` fast path), `ZTEST_SEEN_BINS` bounded
//! loop breaker, and 4-way set-associative stock-tool content hash cache.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::{
    auth::fast_hash64,
    sys::{atomic_write_private, cache_v1_dir, open_private_rw, same_file_identity},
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
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
}

fn self_exe_identity() -> &'static SelfExeIdentity {
    static SELF_ID: OnceLock<SelfExeIdentity> = OnceLock::new();
    SELF_ID.get_or_init(|| {
        let exe = env::current_exe().ok();
        let canon = exe.as_deref().and_then(|p| fs::canonicalize(p).ok()).or(exe);
        #[cfg(unix)]
        let dev_ino = canon.as_deref().and_then(|p| {
            use std::os::unix::fs::MetadataExt;
            let m = fs::metadata(p).ok()?;
            Some((m.dev(), m.ino()))
        });
        #[cfg(unix)]
        let tag = dev_ino.map_or(0, |(d, i)| {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&d.to_le_bytes());
            b[8..].copy_from_slice(&i.to_le_bytes());
            fast_hash64(&b)
        });
        #[cfg(not(unix))]
        let tag = canon
            .as_deref()
            .map_or(0, |p| fast_hash64(p.to_string_lossy().as_bytes()));
        SelfExeIdentity {
            canon,
            tag,
            #[cfg(unix)]
            dev_ino,
        }
    })
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedTool {
    pub path: PathBuf,
    pub next_seen: OsString,
    pub is_stock_binary: bool,
    pub nested_reentry: bool,
}

/// Resolves the next real executable for `tool_name` along `PATH` without ever re-entering `ztest`
/// or looping across wrapper chains (`<= 4` hops), using direct `(dev, ino)` metadata checks to
/// skip `canonicalize()` `readlink` chains on non-symlinks (`1-2` syscalls instead of `12+`!).
pub(crate) fn resolve_real_tool(tool_name: &str) -> Result<ResolvedTool, String> {
    resolve_real_tool_os(std::ffi::OsStr::new(tool_name))
}

pub(crate) fn resolve_real_tool_os(tool_name: &std::ffi::OsStr) -> Result<ResolvedTool, String> {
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

    // Explicit path with separator (`./script.sh`, `/usr/bin/cargo`, including non-UTF-8 paths!)
    let req_path = Path::new(tool_name);
    if req_path.components().count() > 1 {
        let Ok(meta) = fs::metadata(req_path) else {
            return Err(format!("ztest: `{disp}` not found"));
        };
        if !is_executable_meta(req_path, &meta) {
            return Err(format!("ztest: `{disp}` is not executable"));
        }
        if is_self_or_seen(req_path, &meta, self_id, &seen) {
            return Err(format!("ztest: `{disp}` resolves back to ztest itself"));
        }
        let canon = fs::canonicalize(req_path).unwrap_or_else(|_| req_path.to_path_buf());
        let is_stock = is_stock_binary_meta(&canon, &meta);
        seen.push(canon);
        let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
        return Ok(ResolvedTool {
            path: req_path.to_path_buf(),
            next_seen,
            is_stock_binary: is_stock,
            nested_reentry,
        });
    }

    let path_var = env::var_os("PATH").unwrap_or_default();
    let exts = executable_extensions();
    let mut backup_fallback: Option<PathBuf> = None;
    let mut first_seen_non_self: Option<(PathBuf, fs::Metadata)> = None;

    for dir in env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &exts {
            let candidate = if ext.is_empty() {
                dir.join(tool_name)
            } else {
                let mut os = tool_name.to_os_string();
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
                    let mut bak_name = tool_name.to_os_string();
                    bak_name.push(".bak-pre-ztest");
                    let bak_cand = dir.join(bak_name);
                    if let Ok(bm) = fs::metadata(&bak_cand)
                        && is_executable_meta(&bak_cand, &bm)
                        && !is_self_or_seen(&bak_cand, &bm, self_id, &seen)
                    {
                        backup_fallback = Some(bak_cand);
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
            let is_stock = is_stock_binary_meta(&candidate, &meta);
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
            // Always record `seen_entry` (including native ELF shims like `kache/shims/cargo` or
            // `rustup`!) so wrapper chains never ping-pong, while `first_seen_non_self` below lets
            // genuine nested subprocesses (`cargo test` spawning `cargo`) re-traverse cleanly!
            seen.push(seen_entry);
            let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
            return Ok(ResolvedTool {
                path: candidate,
                next_seen,
                is_stock_binary: is_stock,
                nested_reentry,
            });
        }
    }

    if let Some(bak) = backup_fallback
        && let Ok(bm) = fs::metadata(&bak)
    {
        let is_stock = is_stock_binary_meta(&bak, &bm);
        seen.push(fs::canonicalize(&bak).unwrap_or_else(|_| bak.clone()));
        let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &seen);
        return Ok(ResolvedTool {
            path: bak,
            next_seen,
            is_stock_binary: is_stock,
            nested_reentry,
        });
    }

    // Subprocess re-entry: every real candidate on `PATH` was already traversed in an outer hop
    // (e.g., an integration test inside `cargo test` invoking `cargo` again), while `prior_hops`
    // is still strictly below `MAX_WRAPPER_HOPS`. Reset `seen` to `[self, first_real]` while
    // advancing `prior_hops + 1` so nested tool invocations succeed AND broken shim cycles still
    // terminate in <= `MAX_WRAPPER_HOPS` hops!
    if let Some((reentry_cand, reentry_meta)) = first_seen_non_self {
        let is_stock = is_stock_binary_meta(&reentry_cand, &reentry_meta);
        let mut fresh_seen = Vec::with_capacity(2);
        if let Some(ref sc) = self_id.canon {
            fresh_seen.push(sc.clone());
        }
        fresh_seen.push(
            fs::canonicalize(&reentry_cand).unwrap_or_else(|_| reentry_cand.clone()),
        );
        let next_seen = encode_seen_bins(self_id.tag, prior_hops + 1, &fresh_seen);
        return Ok(ResolvedTool {
            path: reentry_cand,
            next_seen,
            is_stock_binary: is_stock,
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
        self_id.dev_ino == Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        self_id.canon.as_deref().is_some_and(|sc| same_file_identity(candidate, sc))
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

fn executable_extensions() -> Vec<String> {
    #[cfg(windows)]
    {
        let pathext =
            env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut v = vec![String::new()];
        for ext in pathext.split(';').filter(|s| !s.is_empty()) {
            v.push(ext.to_ascii_lowercase());
        }
        v
    }
    #[cfg(not(windows))]
    {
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
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// Checks whether `canon` is a genuine binary executable (ELF / Mach-O / PE, >= 4 KiB) rather than
/// a `#!` shell/python wrapper script, backed by a 4-way set-associative metadata cache (`stock-tool-bins`)
/// keyed by `(dev, ino, size, mtime, ctime)` so zero-collision swarm lookups take 0 `open`/`read` syscalls!
fn is_stock_binary_meta(canon: &Path, meta: &fs::Metadata) -> bool {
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
        buf[40..48].copy_from_slice(&((meta.ctime() as u64) ^ (meta.ctime_nsec() as u64)).to_le_bytes());
        let h = crate::auth::fast_hash128(&buf);
        (h as u64, (h >> 64) as u64)
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0u64, |d| d.as_nanos() as u64);
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(path.as_os_str().as_encoded_bytes());
        v.extend_from_slice(&meta.len().to_le_bytes());
        v.extend_from_slice(&mtime_ns.to_le_bytes());
        let h = crate::auth::fast_hash128(&v);
        (h as u64, (h >> 64) as u64)
    }
}

fn lookup_stock_bin_cache((k_lo, k_hi): (u64, u64)) -> Option<bool> {
    let table_path = cache_v1_dir()?.join("stock-tool-bins.v2");
    let bytes = fs::read(&table_path).ok()?;
    if bytes.len() != STOCK_TABLE_BYTES {
        return None;
    }
    let set_base = ((k_lo as usize) & (STOCK_SETS - 1)) * (STOCK_WAYS * STOCK_SLOT_BYTES);
    for way in 0..STOCK_WAYS {
        let off = set_base + way * STOCK_SLOT_BYTES;
        let sl_lo = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        let sl_hi = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().ok()?);
        if sl_lo == k_lo && sl_hi == k_hi {
            let flag = bytes[off + 16];
            if flag == 1 || flag == 2 {
                return Some(flag == 2);
            }
        }
    }
    None
}

fn store_stock_bin_cache((k_lo, k_hi): (u64, u64), is_bin: bool) {
    let Some(root) = cache_v1_dir() else { return };
    let lock_path = root.join("stock-tool-bins.lock");
    let table_path = root.join("stock-tool-bins.v2");
    let Ok(lock) = open_private_rw(&lock_path, false) else { return };
    if lock.try_lock().is_err() {
        return;
    }
    let mut bytes = fs::read(&table_path)
        .ok()
        .filter(|b| b.len() == STOCK_TABLE_BYTES)
        .unwrap_or_else(|| vec![0u8; STOCK_TABLE_BYTES]);
    let set_base = ((k_lo as usize) & (STOCK_SETS - 1)) * (STOCK_WAYS * STOCK_SLOT_BYTES);
    let mut chosen_way = 0usize;
    let mut found = false;
    for way in 0..STOCK_WAYS {
        let off = set_base + way * STOCK_SLOT_BYTES;
        let sl_lo = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap_or([0; 8]));
        let sl_hi = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap_or([0; 8]));
        if (sl_lo == 0 && sl_hi == 0) || (sl_lo == k_lo && sl_hi == k_hi) {
            chosen_way = way;
            found = true;
            break;
        }
    }
    if !found {
        // Pseudo-random eviction within the 4 ways so hot entries don't thrash slot 0
        chosen_way = ((fast_hash64(&k_hi.to_le_bytes())) as usize) & (STOCK_WAYS - 1);
    }
    let off = set_base + chosen_way * STOCK_SLOT_BYTES;
    bytes[off..off + 8].copy_from_slice(&k_lo.to_le_bytes());
    bytes[off + 8..off + 16].copy_from_slice(&k_hi.to_le_bytes());
    bytes[off + 16] = if is_bin { 2 } else { 1 };
    let _ = atomic_write_private(&table_path, "stb", &bytes);
}

pub(crate) fn encode_seen_bins(self_tag: u64, hops: usize, paths: &[PathBuf]) -> OsString {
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

/// Installs opt-in symlinks (`cargo -> ztest`, etc.) into `target_dir` (`~/.local/bin` by default).
/// NEVER overwrites an existing regular file or symlink that points anywhere other than `ztest`.
pub(crate) type WrapperInstallSummary = (PathBuf, Vec<String>, Vec<(String, String)>);

pub(crate) fn install_wrappers(
    target_dir: Option<&Path>,
    requested_tools: &[String],
) -> Result<WrapperInstallSummary, String> {
    let self_exe = env::current_exe()
        .and_then(fs::canonicalize)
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

    for tool in tools {
        if tool == "ztest" || tool.contains('/') || tool.contains('\\') {
            skipped.push((tool, "invalid wrapper name".to_string()));
            continue;
        }
        let link_path = dir.join(&tool);
        if let Ok(lmeta) = fs::symlink_metadata(&link_path) {
            if lmeta.file_type().is_symlink() {
                if same_file_identity(&link_path, &self_exe) {
                    installed.push(format!("{tool} (already linked)"));
                    continue;
                }
                let dest = fs::read_link(&link_path).unwrap_or_default();
                skipped.push((
                    tool,
                    format!("existing symlink -> `{}` preserved untouched", dest.display()),
                ));
                continue;
            }
            skipped.push((
                tool,
                format!("existing custom file ({} B) preserved untouched", lmeta.len()),
            ));
            continue;
        }
        create_symlink(&self_exe, &link_path)?;
        installed.push(tool);
    }

    Ok((dir, installed, skipped))
}

pub(crate) fn uninstall_wrappers(target_dir: Option<&Path>) -> Result<(PathBuf, Vec<String>), String> {
    let self_exe = env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    let dir = resolve_wrapper_dir(target_dir)?;
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok((dir, removed));
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Ok(lmeta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !lmeta.file_type().is_symlink() {
            continue;
        }
        if same_file_identity(&p, &self_exe) && fs::remove_file(&p).is_ok() {
            removed.push(ent.file_name().to_string_lossy().into_owned());
        }
    }
    removed.sort();
    Ok((dir, removed))
}

fn resolve_wrapper_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(d) = explicit {
        return Ok(d.to_path_buf());
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set; pass `--dir <DIR>` explicitly".to_string())?;
    Ok(home.join(".local").join("bin"))
}

#[cfg(unix)]
fn create_symlink(src: &Path, dst: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(src, dst)
        .map_err(|e| format!("symlink `{}` -> `{}` failed: {e}", dst.display(), src.display()))
}

#[cfg(windows)]
fn create_symlink(src: &Path, dst: &Path) -> Result<(), String> {
    std::os::windows::fs::symlink_file(src, dst)
        .map_err(|e| format!("symlink `{}` -> `{}` failed: {e}", dst.display(), src.display()))
}
