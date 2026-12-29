//! Loop-safe wrapper shim resolution (`ZTEST_SELF7C3E9A`), PID-tagged `ZTEST_SEEN_BINS`
//! recursion breaker, `.bak-pre-ztest` fallback, and repo-local `.venv` / `node_modules/.bin` lookup.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{
    auth::{cache_secret, keyed_fast_hash64},
    sys::{
        cache_v1_dir, contains_subslice, is_executable_file, open_nonblocking_ro, open_private_ro,
        open_private_rw, read_exact_at_file, write_all_at_file,
    },
};

/// Embedded `.rodata` marker recognizing another `ztest` binary up to `16 MiB` (`black_box` in `main`).
#[used]
pub(crate) static ZTEST_SELF_MARKER: [u8; 16] = *b"ZTEST_SELF7C3E9A";

pub(crate) const SHIM_SCRIPT_MARKER: &[u8] = b"# ztest-managed-shim";

#[inline]
pub(crate) fn same_file_identity(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        return ma.dev() == mb.dev() && ma.ino() == mb.ino();
    }
    #[cfg(not(unix))]
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

/// Parses `ZTEST_SEEN_BINS` (`<pid>=<path1>:<path2>...`), honoring ONLY entries created by our
/// own PID (`execvp` shim chain) or our immediate parent PID (`ztest` -> wrapper shim), so
/// legitimate nested `cargo`/`pytest` invocations inside test suites never hit false exit-127 skips!
pub(crate) fn parse_seen_bins_env() -> Vec<PathBuf> {
    let Some(raw) = env::var_os("ZTEST_SEEN_BINS") else { return Vec::new() };
    let bytes = raw.as_encoded_bytes();
    let Some(eq_pos) = bytes.iter().position(|&b| b == b'=') else {
        return env::split_paths(&raw).filter(|p| !p.as_os_str().is_empty()).collect();
    };
    let lhs = &bytes[..eq_pos];
    if lhs.is_empty() || !lhs.iter().all(u8::is_ascii_digit) {
        return env::split_paths(&raw).filter(|p| !p.as_os_str().is_empty()).collect();
    }
    let Ok(origin_pid) = std::str::from_utf8(lhs).ok().unwrap_or("").parse::<u32>() else {
        return Vec::new();
    };
    let my_pid = std::process::id();
    #[cfg(unix)]
    let my_ppid = unsafe { libc::getppid() as u32 };
    #[cfg(not(unix))]
    let my_ppid = origin_pid;

    if origin_pid != my_pid && origin_pid != my_ppid {
        return Vec::new();
    }
    // Reconstruct the OsStr tail losslessly after `=`
    let s = raw.to_string_lossy();
    let tail = s.split_once('=').map_or("", |(_, r)| r);
    env::split_paths(tail).filter(|p| !p.as_os_str().is_empty()).collect()
}

pub(crate) fn encode_seen_bins_env(seen: &[PathBuf]) -> Option<OsString> {
    if seen.is_empty() {
        return None;
    }
    let mut out = OsString::from(format!("{}=", std::process::id()));
    out.push(env::join_paths(seen).ok()?);
    Some(out)
}

fn clean_bin_slot(p: &Path, meta: &fs::Metadata) -> Option<(PathBuf, u64, u64)> {
    let v1 = cache_v1_dir().filter(|d| d.is_dir())?;
    let secret = cache_secret()?;
    let mut raw = Vec::with_capacity(128);
    raw.extend_from_slice(p.as_os_str().as_encoded_bytes());
    raw.push(0);
    raw.extend_from_slice(&meta.len().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for v in [meta.dev(), meta.ino()] {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        for v in [meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()] {
            raw.extend_from_slice(&(v as u64).to_le_bytes());
        }
    }
    #[cfg(not(unix))]
    if let Ok(mt) = meta.modified()
        && let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH)
    {
        raw.extend_from_slice(&d.as_nanos().to_le_bytes());
    }
    let key = keyed_fast_hash64(&secret, &raw) | 1;
    Some((v1.join("stock-tool-bins"), key, (key % 1024) * 8))
}

/// Checks whether `p` is a `ztest` binary or a `ztest`-managed script shim (never rejecting
/// stock `#!` scripts like `pytest`, `vitest`, `jest`, or non-ztest shims like `kache`).
pub(crate) fn is_ztest_shim_binary(p: &Path) -> bool {
    if let Ok(tgt) = fs::read_link(p)
        && let Some(fname) = tgt.file_name().and_then(|n| n.to_str())
        && matches!(
            fname.to_ascii_lowercase().as_str(),
            "ztest" | "ztest.exe" | "zentest" | "zentest.exe"
        )
    {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(p)
        && let Some(fname) = canon.file_name().and_then(|n| n.to_str())
        && matches!(
            fname.to_ascii_lowercase().as_str(),
            "ztest" | "ztest.exe" | "zentest" | "zentest.exe"
        )
    {
        return true;
    }
    let Ok(meta) = fs::metadata(p) else { return false };
    if !meta.is_file() || !(16..=16 * 1024 * 1024).contains(&meta.len()) {
        return false;
    }
    let slot = clean_bin_slot(p, &meta);
    if let Some((ref table, key, at)) = slot {
        let mut seen = [0u8; 8];
        if open_private_ro(table).is_some_and(|f| {
            read_exact_at_file(&f, &mut seen, at).is_ok() && u64::from_le_bytes(seen) == key
        }) {
            return false;
        }
    }
    match open_nonblocking_ro(p).and_then(|mut f| stream_has_ztest_marker(&mut f)) {
        Ok(true) => true,
        Ok(false) => {
            if let Some((table, key, at)) = slot
                && let Ok(f) = open_private_rw(&table, false)
            {
                let _ = write_all_at_file(&f, &key.to_le_bytes(), at);
            }
            false
        }
        Err(_) => false,
    }
}

fn stream_has_ztest_marker(f: &mut fs::File) -> io::Result<bool> {
    let (mut chunk, mut carry, mut total, mut first) = ([0u8; 64 * 1024], 0usize, 0usize, true);
    while total <= 16 * 1024 * 1024 {
        match f.read(&mut chunk[carry..]) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                total += n;
                let filled = carry + n;
                let slice = &chunk[..filled];
                if first {
                    first = false;
                    if contains_subslice(slice, SHIM_SCRIPT_MARKER) {
                        return Ok(true);
                    }
                    // Shebang script (`pytest`, `vitest`, `jest`, etc.): ONLY ours if marked with `SHIM_SCRIPT_MARKER`.
                    if slice.starts_with(b"#!") {
                        return Ok(false);
                    }
                }
                if contains_subslice(slice, &ZTEST_SELF_MARKER) {
                    return Ok(true);
                }
                let next_carry = filled.min(16);
                chunk.copy_within(filled - next_carry..filled, 0);
                carry = next_carry;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Resolves the real executable for `tool_name`, skipping `ztest` shims and `seen_bins`.
/// When `allow_repo_local` is true, also checks `<repo_root>/.venv/bin/<tool>` and
/// `<repo_root>/node_modules/.bin/<tool>` if present.
pub(crate) fn resolve_real_tool_binary(
    tool_name: &str,
    seen_bins: &[PathBuf],
    repo_root: Option<&Path>,
    allow_repo_local: bool,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    let as_path = Path::new(tool_name);
    let self_exe = env::current_exe().ok();
    let is_skipped = |cand: &Path| -> bool {
        if self_exe.as_deref().is_some_and(|me| same_file_identity(cand, me)) {
            return true;
        }
        if is_ztest_shim_binary(cand) {
            return true;
        }
        seen_bins.iter().any(|s| same_file_identity(cand, s))
    };
    let finish = |chosen: PathBuf| -> (PathBuf, Vec<PathBuf>) {
        // Anchor relative paths onto current_dir so `Command::new` never triggers a bare `execvp` PATH loop!
        let anchored = if chosen.is_relative() {
            env::current_dir()
                .map_or_else(|_| PathBuf::from(".").join(&chosen), |d| d.join(&chosen))
        } else {
            chosen
        };
        let mut next_seen = seen_bins.to_vec();
        if let Some(me) = &self_exe
            && !next_seen.iter().any(|s| same_file_identity(s, me))
        {
            next_seen.push(me.clone());
        }
        if !next_seen.iter().any(|s| same_file_identity(s, &anchored)) {
            next_seen.push(anchored.clone());
        }
        (anchored, next_seen)
    };

    // Explicit path with directory separator (with `.bak-pre-ztest` + PATH fallback if pointing at a ztest shim!)
    if as_path.components().count() > 1 && is_executable_file(as_path) {
        if !is_skipped(as_path) {
            return Some(finish(as_path.to_path_buf()));
        }
        let mut bak_os = as_path.as_os_str().to_os_string();
        bak_os.push(".bak-pre-ztest");
        let bak = PathBuf::from(bak_os);
        if is_executable_file(&bak) && !is_skipped(&bak) {
            return Some(finish(bak));
        }
    } else if as_path.components().count() > 1 {
        return None;
    }

    let raw_name = as_path.file_name().and_then(|s| s.to_str()).unwrap_or(tool_name);
    let stem = strip_exe_suffix(raw_name);

    // Explicit env override: `ZTEST_PYTEST_BIN`, `ZTEST_CARGO_BIN`, etc.
    let env_key = format!(
        "ZTEST_{}_BIN",
        stem.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
            .collect::<String>()
    );
    if let Some(ov) = env::var_os(&env_key).map(PathBuf::from)
        && is_executable_file(&ov)
        && !is_skipped(&ov)
    {
        return Some(finish(ov));
    }

    // Repo-local `.venv` or `node_modules/.bin`
    if allow_repo_local && let Some(root) = repo_root {
        for rel_dir in local_bin_dirs(stem) {
            for cand_name in candidate_exe_names(stem) {
                let cand = root.join(rel_dir).join(&cand_name);
                if is_executable_file(&cand) && !is_skipped(&cand) {
                    return Some(finish(cand));
                }
            }
        }
    }

    // Standard `PATH` walk (mapping empty `""` entries to `"."`) with `.bak-pre-ztest` fallback
    if let Some(path_var) = env::var_os("PATH") {
        for raw_dir in env::split_paths(&path_var) {
            let dir = if raw_dir.as_os_str().is_empty() { PathBuf::from(".") } else { raw_dir };
            for cand_name in candidate_exe_names(stem) {
                let cand = dir.join(&cand_name);
                if is_executable_file(&cand) {
                    if !is_skipped(&cand) {
                        return Some(finish(cand));
                    }
                    let bak = dir.join(format!("{cand_name}.bak-pre-ztest"));
                    if is_executable_file(&bak) && !is_skipped(&bak) {
                        return Some(finish(bak));
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    for sys_dir in ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/bin"] {
        let cand = Path::new(sys_dir).join(stem);
        if is_executable_file(&cand) && !is_skipped(&cand) {
            return Some(finish(cand));
        }
    }
    None
}

fn strip_exe_suffix(s: &str) -> &str {
    let low = s.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat"] {
        if low.ends_with(ext) {
            return &s[..s.len() - ext.len()];
        }
    }
    s
}

fn local_bin_dirs(stem: &str) -> &'static [&'static str] {
    match stem {
        "pytest" | "py.test" | "python" | "python3" | "ruff" | "ty" | "pyright" => {
            if cfg!(windows) {
                &[".venv/Scripts", "venv/Scripts"]
            } else {
                &[".venv/bin", "venv/bin"]
            }
        }
        "vitest" | "jest" | "oxlint" | "tsc" => &["node_modules/.bin"],
        _ => &[],
    }
}

fn candidate_exe_names(stem: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![format!("{stem}.exe"), format!("{stem}.cmd"), format!("{stem}.bat"), stem.to_string()]
    }
    #[cfg(not(windows))]
    {
        vec![stem.to_string()]
    }
}
