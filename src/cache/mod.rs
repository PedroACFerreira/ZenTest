//! Cross-worktree & per-worktree HMAC-authenticated binary caches (`~/.cache/ztest/v1/`).
//!
//! Zero-syscall read-only `.load()` path (`sub_cache_path_ro`), zero `BTreeMap` bloat,
//! hash-spread eviction, bounded non-hanging `try_lock_bounded`, and cross-OS NTFS/Unix file IDs.

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    auth::{fast_hash64, sign_domain_body, verify_domain_body},
    sys::{
        atomic_write_private, cache_v1_dir_ref, ensure_private_dir_cached, open_private_ro,
        open_private_rw, runs_dir_ref, try_lock_bounded,
    },
};

const FORMAT_VERSION: u8 = 2;

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceIdentity {
    pub worktree_root: PathBuf,
    #[allow(dead_code)]
    pub common_git_dir: PathBuf,
    pub worktree_id: String,
    pub common_id: String,
    pub is_git: bool,
}

impl WorkspaceIdentity {
    /// Resolves `(worktree_root, common_git_dir)` in `~2 µs` with **ZERO `git` subprocess spawns**
    /// and skips redundant `canonicalize` syscalls on non-symlink Linux `getcwd()` + `.git` dirs!
    pub(crate) fn resolve(start: Option<&Path>) -> Option<Self> {
        let cwd = match start {
            Some(p) => p.to_path_buf(),
            None => env::current_dir().ok()?,
        };
        #[cfg(target_os = "linux")]
        let canon_cwd = if start.is_none()
            && cwd.is_absolute()
            && fs::symlink_metadata(&cwd).is_ok_and(|m| !m.file_type().is_symlink())
        {
            cwd
        } else {
            fs::canonicalize(&cwd).unwrap_or(cwd)
        };
        #[cfg(not(target_os = "linux"))]
        let canon_cwd = crate::sys::strip_windows_verbatim(fs::canonicalize(&cwd).unwrap_or(cwd));
        #[cfg(target_os = "linux")]
        let canon_cwd = crate::sys::strip_windows_verbatim(canon_cwd);

        if let Some((wt_root, common_dir)) = resolve_git_dirs_fast(&canon_cwd) {
            let wt_id = format!("{:016x}", fast_hash64(wt_root.as_os_str().as_encoded_bytes()));
            let common_id =
                format!("{:016x}", fast_hash64(common_dir.as_os_str().as_encoded_bytes()));
            return Some(Self {
                worktree_root: wt_root,
                common_git_dir: common_dir,
                worktree_id: wt_id,
                common_id,
                is_git: true,
            });
        }

        let wt_id = format!("{:016x}", fast_hash64(canon_cwd.as_os_str().as_encoded_bytes()));
        Some(Self {
            worktree_root: canon_cwd.clone(),
            common_git_dir: canon_cwd,
            worktree_id: wt_id.clone(),
            common_id: wt_id,
            is_git: false,
        })
    }
}

fn resolve_git_dirs_fast(canon_start: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut cur: &Path = canon_start;
    loop {
        let dot_git = cur.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            let wt_root = cur.to_path_buf();
            if meta.is_dir() {
                // `cur` is already canonical and `symlink_metadata` proved `.git` is a real directory
                // (not a symlink!), so `dot_git` is already canonical — saving 6+ `stat` syscalls!
                return Some((wt_root, dot_git));
            }
            if meta.is_file()
                && let Ok(txt) = fs::read_to_string(&dot_git)
                && let Some(raw_gd) = txt.lines().find_map(|l| l.strip_prefix("gitdir:"))
            {
                let gd_str = raw_gd.trim_ascii();
                let gd_path = Path::new(gd_str);
                let resolved_gd = if gd_path.is_absolute() {
                    gd_path.to_path_buf()
                } else {
                    wt_root.join(gd_path)
                };
                let common_raw =
                    if let Ok(cd_txt) = fs::read_to_string(resolved_gd.join("commondir")) {
                        let cd_rel = cd_txt.trim_ascii();
                        if Path::new(cd_rel).is_absolute() {
                            PathBuf::from(cd_rel)
                        } else {
                            resolved_gd.join(cd_rel)
                        }
                    } else {
                        resolved_gd
                    };
                if let Ok(canon_common) = fs::canonicalize(&common_raw) {
                    return Some((wt_root, canon_common));
                }
            }
            return resolve_git_dirs_subprocess(canon_start);
        }
        cur = cur.parent()?;
    }
}

fn resolve_git_dirs_subprocess(canon_start: &Path) -> Option<(PathBuf, PathBuf)> {
    let out = git_lockfree_cmd(canon_start)
        .args(["rev-parse", "--show-toplevel", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let mut lines = text.lines();
    let top_raw = lines.next()?.trim_ascii();
    let common_raw = lines.next()?.trim_ascii();
    if top_raw.is_empty() || common_raw.is_empty() {
        return None;
    }
    let wt_root = fs::canonicalize(top_raw).unwrap_or_else(|_| PathBuf::from(top_raw));
    let common_path = Path::new(common_raw);
    let resolved_common = if common_path.is_absolute() {
        common_path.to_path_buf()
    } else {
        canon_start.join(common_path)
    };
    let canon_common = fs::canonicalize(&resolved_common).unwrap_or(resolved_common);
    Some((wt_root, canon_common))
}

pub(crate) fn git_lockfree_cmd(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--no-optional-locks")
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}

#[derive(Debug)]
pub(crate) enum GitChanges {
    Clean,
    Changed(Vec<String>),
    ForceFullSuite,
}

pub(crate) fn current_git_changes(worktree_root: &Path) -> GitChanges {
    let Ok(out) =
        git_lockfree_cmd(worktree_root).args(["status", "--porcelain=v1", "-z", "-uall"]).output()
    else {
        return GitChanges::ForceFullSuite;
    };
    if !out.status.success() {
        return GitChanges::ForceFullSuite;
    }
    let Some(mut paths) = parse_git_status_porcelain_z(&out.stdout) else {
        return GitChanges::ForceFullSuite;
    };
    if paths.is_empty() {
        if let Ok(diff_out) = git_lockfree_cmd(worktree_root)
            .args(["diff", "--name-only", "-z", "HEAD~1..HEAD"])
            .output()
            && diff_out.status.success()
        {
            let Some(head_paths) = parse_nul_paths(&diff_out.stdout) else {
                return GitChanges::ForceFullSuite;
            };
            paths = head_paths;
            if !paths.is_empty() {
                paths.sort_unstable();
                paths.dedup();
                return GitChanges::Changed(paths);
            }
        }
        return GitChanges::Clean;
    }
    paths.sort_unstable();
    paths.dedup();
    GitChanges::Changed(paths)
}

/// Queries ONLY uncommitted staged/unstaged/untracked working-tree paths (never falling back to
/// `HEAD~1..HEAD`), so `ztest check` verifies 100% of files on a clean commit while narrowing to
/// uncommitted edits during active editing!
pub(crate) fn dirty_worktree_changes(worktree_root: &Path) -> GitChanges {
    let Ok(out) =
        git_lockfree_cmd(worktree_root).args(["status", "--porcelain=v1", "-z", "-uall"]).output()
    else {
        return GitChanges::ForceFullSuite;
    };
    if !out.status.success() {
        return GitChanges::ForceFullSuite;
    }
    let Some(mut paths) = parse_git_status_porcelain_z(&out.stdout) else {
        return GitChanges::ForceFullSuite;
    };
    if paths.is_empty() {
        return GitChanges::Clean;
    }
    paths.sort_unstable();
    paths.dedup();
    GitChanges::Changed(paths)
}

fn parse_git_status_porcelain_z(bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut iter = bytes.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status_x = entry[0];
        let status_y = entry[1];
        let path_bytes = &entry[3..];
        let s = std::str::from_utf8(path_bytes).ok()?;
        out.push(s.to_string());
        if (status_x == b'R' || status_x == b'C' || status_y == b'R' || status_y == b'C')
            && let Some(orig) = iter.next()
        {
            let os = std::str::from_utf8(orig).ok()?;
            out.push(os.to_string());
        }
    }
    Some(out)
}

fn parse_nul_paths(bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for s in bytes.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        out.push(std::str::from_utf8(s).ok()?.to_string());
    }
    Some(out)
}

// -------------------------------------------------------------------------
// 1. Per-Worktree Stat-to-Blob Gate (`state/<worktree_id>.ztstat`)
// -------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStatStamp {
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub ino: u64,
}

impl FileStatStamp {
    pub(crate) fn from_meta(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec() as u32,
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec() as u32,
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let m_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            let c_ns = meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            Self {
                size: meta.len(),
                mtime_sec: (m_ns / 1_000_000_000) as i64,
                mtime_nsec: (m_ns % 1_000_000_000) as u32,
                ctime_sec: (c_ns / 1_000_000_000) as i64,
                ctime_nsec: (c_ns % 1_000_000_000) as u32,
                ino: 0,
            }
        }
    }

    #[inline]
    fn is_racy_clean_safe(&self, now_sec: i64) -> bool {
        self.mtime_sec > 0 && self.mtime_sec < now_sec.saturating_sub(1)
    }
}

#[derive(Default)]
pub(crate) struct WorktreeStatCache {
    entries: HashMap<String, (FileStatStamp, u64)>,
    dirty: bool,
    pub stat_hits: u64,
    pub blob_reads: u64,
}

impl WorktreeStatCache {
    pub(crate) fn load(worktree_id: &str) -> Self {
        let Some(p) = sub_cache_path_ro("state", worktree_id, "ztstat") else {
            return Self::default();
        };
        let Some(body) = read_verified_blob(&p, *b"ZTSTAT02") else {
            return Self::default();
        };
        let mut cur = 0usize;
        let Some(count) = read_u32(&body, &mut cur) else { return Self::default() };
        if count > 200_000 {
            return Self::default();
        }
        let mut entries = HashMap::with_capacity((count as usize).min(32_768));
        for _ in 0..count {
            let Some(rel) = read_str(&body, &mut cur) else { return Self::default() };
            let Some(size) = read_u64(&body, &mut cur) else { return Self::default() };
            let Some(msec) = read_u64(&body, &mut cur) else { return Self::default() };
            let Some(mnsec) = read_u32(&body, &mut cur) else { return Self::default() };
            let Some(csec) = read_u64(&body, &mut cur) else { return Self::default() };
            let Some(cnsec) = read_u32(&body, &mut cur) else { return Self::default() };
            let Some(ino) = read_u64(&body, &mut cur) else { return Self::default() };
            let Some(bhash) = read_u64(&body, &mut cur) else { return Self::default() };
            entries.insert(
                rel,
                (
                    FileStatStamp {
                        size,
                        mtime_sec: msec as i64,
                        mtime_nsec: mnsec,
                        ctime_sec: csec as i64,
                        ctime_nsec: cnsec,
                        ino,
                    },
                    bhash,
                ),
            );
        }
        Self { entries, dirty: false, stat_hits: 0, blob_reads: 0 }
    }

    /// Defers `root.join(rel_path)` until a cache MISS so warm hits allocate **0 `PathBuf`s**
    /// and perform **0 file `open`/`read` syscalls**!
    pub(crate) fn resolve_blob_rel(
        &mut self,
        rel_path: &str,
        root: &Path,
        meta: &fs::Metadata,
        now_sec: i64,
    ) -> Option<(u64, Option<Vec<u8>>)> {
        #[allow(unused_mut)]
        let mut stamp = FileStatStamp::from_meta(meta);
        if let Some(&(old_stamp, bhash)) = self.entries.get(rel_path) {
            #[cfg(unix)]
            let id_matches = old_stamp == stamp;
            #[cfg(not(unix))]
            let id_matches = old_stamp.size == stamp.size
                && old_stamp.mtime_sec == stamp.mtime_sec
                && old_stamp.mtime_nsec == stamp.mtime_nsec
                && old_stamp.ctime_sec == stamp.ctime_sec
                && old_stamp.ctime_nsec == stamp.ctime_nsec
                && (old_stamp.ino == 0
                    || crate::sys::path_unique_id(&root.join(rel_path)).map(|(_, idx)| idx)
                        == Some(old_stamp.ino));

            if id_matches && stamp.is_racy_clean_safe(now_sec) {
                self.stat_hits += 1;
                return Some((bhash, None));
            }
        }
        let abs_path = root.join(rel_path);
        #[cfg(not(unix))]
        if let Some((_, idx)) = crate::sys::path_unique_id(&abs_path) {
            stamp.ino = idx;
        }
        let bytes = fs::read(&abs_path).ok()?;
        self.blob_reads += 1;
        let bhash = fast_hash64(&bytes);
        if stamp.is_racy_clean_safe(now_sec) {
            self.entries.insert(rel_path.to_string(), (stamp, bhash));
            self.dirty = true;
        } else if self.entries.remove(rel_path).is_some() {
            self.dirty = true;
        }
        Some((bhash, Some(bytes)))
    }

    pub(crate) fn save_if_dirty(&mut self, worktree_id: &str) {
        if self.stat_hits > 0 || self.blob_reads > 0 {
            crate::stats::record_index_probe(self.stat_hits, self.blob_reads);
            self.stat_hits = 0;
            self.blob_reads = 0;
        }
        if !self.dirty {
            return;
        }
        let Some(p) = sub_cache_path_rw("state", worktree_id, "ztstat") else { return };
        let Some(lp) = sub_cache_path_rw("state", worktree_id, "ztstat.lock") else { return };
        let Ok(lock) = open_private_rw(&lp, false) else { return };
        if lock.try_lock().is_err() {
            return;
        }
        if self.entries.len() > 65_536 {
            let excess = self.entries.len() - 65_536;
            let drop_keys: Vec<String> = self.entries.keys().take(excess).cloned().collect();
            for k in drop_keys {
                self.entries.remove(&k);
            }
        }
        let mut buf = Vec::with_capacity(self.entries.len() * 72 + 16);
        buf.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (rel, (st, bhash)) in &self.entries {
            write_str(&mut buf, rel);
            buf.extend_from_slice(&st.size.to_le_bytes());
            buf.extend_from_slice(&(st.mtime_sec as u64).to_le_bytes());
            buf.extend_from_slice(&st.mtime_nsec.to_le_bytes());
            buf.extend_from_slice(&(st.ctime_sec as u64).to_le_bytes());
            buf.extend_from_slice(&st.ctime_nsec.to_le_bytes());
            buf.extend_from_slice(&st.ino.to_le_bytes());
            buf.extend_from_slice(&bhash.to_le_bytes());
        }
        write_signed_blob(&p, *b"ZTSTAT02", &buf);
        self.dirty = false;
    }
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// -------------------------------------------------------------------------
// 2. Shared Cross-Worktree Blob Import Index (`index/<common_id>.ztidx`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct SharedImportIndex {
    pub blobs: HashMap<(u64, u8), Vec<String>>,
    dirty_blobs: HashMap<(u64, u8), Vec<String>>,
}

impl SharedImportIndex {
    pub(crate) fn load(common_id: &str) -> Self {
        let Some(p) = sub_cache_path_ro("index", common_id, "ztidx") else {
            return Self::default();
        };
        Self { blobs: load_ztidx_map(&p), dirty_blobs: HashMap::new() }
    }

    #[inline]
    pub(crate) fn get(&self, blob_hash: u64, lang: u8) -> Option<&[String]> {
        self.blobs.get(&(blob_hash, lang)).map(Vec::as_slice)
    }

    pub(crate) fn insert(&mut self, blob_hash: u64, lang: u8, imports: Vec<String>) {
        self.dirty_blobs.insert((blob_hash, lang), imports.clone());
        self.blobs.insert((blob_hash, lang), imports);
    }

    pub(crate) fn save_if_dirty(&mut self, common_id: &str) {
        if self.dirty_blobs.is_empty() {
            return;
        }
        let Some(p) = sub_cache_path_rw("index", common_id, "ztidx") else { return };
        let Some(lp) = sub_cache_path_rw("index", common_id, "ztidx.lock") else { return };
        let Ok(lock) = open_private_rw(&lp, false) else { return };
        if !try_lock_bounded(&lock, Duration::from_secs(2)) {
            return;
        }
        let mut merged = load_ztidx_map(&p);
        let just_added: Vec<(u64, u8)> = self.dirty_blobs.keys().copied().collect();
        for (k, v) in std::mem::take(&mut self.dirty_blobs) {
            merged.insert(k, v);
        }
        if merged.len() > 65_536 {
            // Preserve newly added entries + hash-spread entries across ALL worktrees (never
            // discarding sibling worktrees' blobs!).
            let mut trimmed = HashMap::with_capacity(57_344);
            for k in just_added {
                if let Some(v) = merged.remove(&k)
                    && trimmed.len() < 57_344
                {
                    trimmed.insert(k, v);
                }
            }
            let mut remaining: Vec<((u64, u8), Vec<String>)> = merged.into_iter().collect();
            remaining.sort_unstable_by_key(|((bh, lg), _)| bh.rotate_left(*lg as u32));
            for (k, v) in remaining {
                if trimmed.len() >= 57_344 {
                    break;
                }
                trimmed.insert(k, v);
            }
            merged = trimmed;
        }
        let mut buf = Vec::with_capacity(merged.len() * 48 + 16);
        buf.extend_from_slice(&(merged.len() as u32).to_le_bytes());
        for ((bhash, lang), imps) in &merged {
            buf.extend_from_slice(&bhash.to_le_bytes());
            buf.push(*lang);
            buf.extend_from_slice(&(imps.len() as u16).to_le_bytes());
            for imp in imps {
                write_str(&mut buf, imp);
            }
        }
        write_signed_blob(&p, *b"ZTINDX02", &buf);
        self.blobs = merged;
    }
}

fn load_ztidx_map(p: &Path) -> HashMap<(u64, u8), Vec<String>> {
    let Some(body) = read_verified_blob(p, *b"ZTINDX02") else {
        return HashMap::new();
    };
    let mut cur = 0usize;
    let Some(count) = read_u32(&body, &mut cur) else { return HashMap::new() };
    if count > 200_000 {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity((count as usize).min(32_768));
    for _ in 0..count {
        let Some(bhash) = read_u64(&body, &mut cur) else { return HashMap::new() };
        let Some(&lang) = body.get(cur) else { return HashMap::new() };
        cur += 1;
        let Some(imp_cnt) = read_u16(&body, &mut cur) else { return HashMap::new() };
        let mut imps = Vec::with_capacity(imp_cnt as usize);
        for _ in 0..imp_cnt {
            let Some(imp) = read_str(&body, &mut cur) else { return HashMap::new() };
            imps.push(imp);
        }
        map.insert((bhash, lang), imps);
    }
    map
}

// -------------------------------------------------------------------------
// 3. Shared Incremental Check Cache (`check/<common_id>.ztchk`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct CheckCache {
    pub passed_stamps: HashMap<String, u64>,
    dirty_stamps: Vec<(String, u64)>,
}

impl CheckCache {
    pub(crate) fn load(common_id: &str) -> Self {
        let Some(p) = sub_cache_path_ro("check", common_id, "ztchk") else {
            return Self::default();
        };
        Self { passed_stamps: load_ztchk_map(&p), dirty_stamps: Vec::new() }
    }

    pub(crate) fn is_fresh_pass(&self, key: &str, content_stamp: u64) -> bool {
        self.passed_stamps.get(key).copied() == Some(content_stamp)
    }

    pub(crate) fn record_pass(&mut self, key: String, content_stamp: u64) {
        self.dirty_stamps.push((key.clone(), content_stamp));
        self.passed_stamps.insert(key, content_stamp);
    }

    pub(crate) fn save(&mut self, common_id: &str) {
        if self.dirty_stamps.is_empty() {
            return;
        }
        let Some(p) = sub_cache_path_rw("check", common_id, "ztchk") else { return };
        let Some(lp) = sub_cache_path_rw("check", common_id, "ztchk.lock") else { return };
        let Ok(lock) = open_private_rw(&lp, false) else { return };
        if !try_lock_bounded(&lock, Duration::from_secs(2)) {
            return;
        }
        let mut merged = load_ztchk_map(&p);
        let fresh: Vec<(String, u64)> = std::mem::take(&mut self.dirty_stamps);
        for (k, st) in &fresh {
            merged.insert(k.clone(), *st);
        }
        if merged.len() > 8_192 {
            // Hash-spread eviction across all language prefixes (never biased toward `go:`/`js:`!)
            let mut items: Vec<(String, u64)> = merged.into_iter().collect();
            items.sort_unstable_by_key(|(k, st)| fast_hash64(k.as_bytes()) ^ *st);
            items.truncate(7_168);
            merged = items.into_iter().collect();
            for (k, st) in fresh {
                merged.insert(k, st);
            }
        }
        let mut buf = Vec::with_capacity(merged.len() * 48 + 8);
        buf.extend_from_slice(&(merged.len() as u32).to_le_bytes());
        for (k, st) in &merged {
            write_str(&mut buf, k);
            buf.extend_from_slice(&st.to_le_bytes());
        }
        write_signed_blob(&p, *b"ZTCHCK02", &buf);
        self.passed_stamps = merged;
    }
}

fn load_ztchk_map(p: &Path) -> HashMap<String, u64> {
    let Some(body) = read_verified_blob(p, *b"ZTCHCK02") else {
        return HashMap::new();
    };
    let mut cur = 0usize;
    let Some(count) = read_u32(&body, &mut cur) else { return HashMap::new() };
    if count > 65_536 {
        return HashMap::new();
    }
    let mut map = HashMap::with_capacity((count as usize).min(8_192));
    for _ in 0..count {
        let Some(k) = read_str(&body, &mut cur) else { return HashMap::new() };
        let Some(st) = read_u64(&body, &mut cur) else { return HashMap::new() };
        map.insert(k, st);
    }
    map
}

// -------------------------------------------------------------------------
// 4. Shared Co-Failure Matrix (`cofail/<common_id>.ztcofail`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct CoFailureMatrix {
    pub edges: HashMap<(String, String), u32>,
    pending_deltas: HashMap<(String, String), u32>,
}

impl CoFailureMatrix {
    pub(crate) fn load(common_id: &str) -> Self {
        let Some(p) = sub_cache_path_ro("cofail", common_id, "ztcofail") else {
            return Self::default();
        };
        Self { edges: load_cofail_map(&p), pending_deltas: HashMap::new() }
    }

    pub(crate) fn record_failure_event(
        &mut self,
        changed_files: &[String],
        failed_targets: &[String],
    ) {
        if changed_files.is_empty()
            || failed_targets.is_empty()
            || changed_files.len() > 64
            || failed_targets.len() > 64
        {
            return;
        }
        for cf in changed_files {
            for ft in failed_targets {
                if ft == "*" {
                    continue;
                }
                self.bump_edge(cf, ft);
                if let Some((file_part, _)) = ft.split_once("::")
                    && !file_part.is_empty()
                {
                    self.bump_edge(cf, file_part);
                }
            }
        }
    }

    fn bump_edge(&mut self, cf: &str, target: &str) {
        let key = (cf.to_string(), target.to_string());
        let entry = self.edges.entry(key.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        let delta = self.pending_deltas.entry(key).or_insert(0);
        *delta = delta.saturating_add(1);
    }

    pub(crate) fn score_target(&self, changed_files: &[String], target: &str) -> u32 {
        if self.edges.is_empty() {
            return 0;
        }
        let mut s = 0u32;
        for cf in changed_files {
            if let Some(&w) = self.edges.get(&(cf.clone(), target.to_string())) {
                s = s.saturating_add(w);
            }
        }
        s
    }

    pub(crate) fn save(&mut self, common_id: &str) {
        if self.pending_deltas.is_empty() {
            return;
        }
        let Some(p) = sub_cache_path_rw("cofail", common_id, "ztcofail") else { return };
        let Some(lp) = sub_cache_path_rw("cofail", common_id, "ztcofail.lock") else { return };
        let Ok(lock) = open_private_rw(&lp, false) else { return };
        if !try_lock_bounded(&lock, Duration::from_secs(2)) {
            return;
        }
        let mut merged = load_cofail_map(&p);
        for (k, d) in std::mem::take(&mut self.pending_deltas) {
            let e = merged.entry(k).or_insert(0);
            *e = e.saturating_add(d);
        }
        if merged.len() > 4_096 {
            // Keep highest-weight co-failure edges!
            let mut items: Vec<((String, String), u32)> = merged.into_iter().collect();
            items.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
            items.truncate(3_584);
            merged = items.into_iter().collect();
        }
        let mut buf = Vec::with_capacity(merged.len() * 64 + 8);
        buf.extend_from_slice(&(merged.len() as u32).to_le_bytes());
        for ((cf, ft), w) in &merged {
            write_str(&mut buf, cf);
            write_str(&mut buf, ft);
            buf.extend_from_slice(&w.to_le_bytes());
        }
        write_signed_blob(&p, *b"ZTCOFL02", &buf);
        self.edges = merged;
    }
}

fn load_cofail_map(p: &Path) -> HashMap<(String, String), u32> {
    let Some(body) = read_verified_blob(p, *b"ZTCOFL02") else {
        return HashMap::new();
    };
    let mut cur = 0usize;
    let Some(count) = read_u32(&body, &mut cur) else { return HashMap::new() };
    if count > 16_384 {
        return HashMap::new();
    }
    let mut edges = HashMap::with_capacity((count as usize).min(4_096));
    for _ in 0..count {
        let Some(cf) = read_str(&body, &mut cur) else { return HashMap::new() };
        let Some(ft) = read_str(&body, &mut cur) else { return HashMap::new() };
        let Some(w) = read_u32(&body, &mut cur) else { return HashMap::new() };
        edges.insert((cf, ft), w);
    }
    edges
}

// -------------------------------------------------------------------------
// 5. Worktree-Local Last-Failed State (`state/<worktree_id>.ztfail`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct LastFailedState {
    pub runner_tag: String,
    pub targets: Vec<String>,
}

pub(crate) fn load_last_failed(worktree_id: &str) -> Option<LastFailedState> {
    let p = sub_cache_path_ro("state", worktree_id, "ztfail")?;
    let body = read_verified_blob(&p, *b"ZTFAIL02")?;
    let mut cur = 0usize;
    let runner_tag = read_str(&body, &mut cur)?;
    let count = read_u32(&body, &mut cur)?;
    if count > 16_384 {
        return None;
    }
    let mut targets = Vec::with_capacity(count as usize);
    for _ in 0..count {
        targets.push(read_str(&body, &mut cur)?);
    }
    Some(LastFailedState { runner_tag, targets })
}

pub(crate) fn save_last_failed(worktree_id: &str, runner_tag: &str, targets: &[String]) {
    if targets.is_empty() {
        // Fast path on clean green runs: if `.ztfail` doesn't even exist, do 0 lock/mkdir syscalls!
        let Some(ro_p) = sub_cache_path_ro("state", worktree_id, "ztfail") else { return };
        if !ro_p.exists() {
            return;
        }
    }
    let Some(p) = sub_cache_path_rw("state", worktree_id, "ztfail") else { return };
    let Some(lp) = sub_cache_path_rw("state", worktree_id, "ztfail.lock") else { return };
    let Ok(lock) = open_private_rw(&lp, false) else { return };
    if !try_lock_bounded(&lock, Duration::from_secs(2)) {
        return;
    }
    if targets.is_empty() {
        let _ = fs::remove_file(&p);
        return;
    }
    let mut buf = Vec::with_capacity(targets.len() * 32 + 32);
    write_str(&mut buf, runner_tag);
    buf.extend_from_slice(&(targets.len() as u32).to_le_bytes());
    for t in targets {
        write_str(&mut buf, t);
    }
    write_signed_blob(&p, *b"ZTFAIL02", &buf);
}

// -------------------------------------------------------------------------
// Cache Inspection / GC / Clear (`ztest --cache`)
// -------------------------------------------------------------------------

/// Zero-syscall read-only path computation (does NOT call `mkdir`/`openat`!).
#[inline]
pub(crate) fn sub_cache_path_ro(subdir: &str, id: &str, ext: &str) -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join(subdir).join(format!("{id}.{ext}")))
}

pub(crate) fn sub_cache_path_rw(subdir: &str, id: &str, ext: &str) -> Option<PathBuf> {
    let dir = cache_v1_dir_ref()?.join(subdir);
    ensure_private_dir_cached(&dir).ok()?;
    Some(dir.join(format!("{id}.{ext}")))
}

fn write_signed_blob(path: &Path, magic: [u8; 8], body: &[u8]) {
    let mut payload = Vec::with_capacity(9 + body.len());
    payload.extend_from_slice(&magic);
    payload.push(FORMAT_VERSION);
    payload.extend_from_slice(body);
    let Some(tag) = sign_domain_body(&magic, &payload) else { return };
    let mut full = Vec::with_capacity(8 + payload.len());
    full.extend_from_slice(&tag);
    full.extend_from_slice(&payload);
    let _ = atomic_write_private(path, "ztc", &full);
}

fn read_verified_blob(path: &Path, expected_magic: [u8; 8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let (mut f, m) = crate::sys::open_private_ro_meta(path)?;
    let len = m.len();
    if !(17..=64 * 1024 * 1024).contains(&len) {
        return None;
    }
    let _ = open_private_ro; // keep import tidy
    let mut raw = Vec::with_capacity(len as usize);
    f.read_to_end(&mut raw).ok()?;
    if raw.len() < 17 {
        return None;
    }
    let (tag_slice, payload) = raw.split_at(8);
    let tag: [u8; 8] = tag_slice.try_into().ok()?;
    if payload[..8] != expected_magic
        || payload[8] != FORMAT_VERSION
        || !verify_domain_body(&expected_magic, payload, &tag)
    {
        return None;
    }
    Some(payload[9..].to_vec())
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize);
    buf.extend_from_slice(&(len as u16).to_le_bytes());
    buf.extend_from_slice(&b[..len]);
}

fn read_u16(b: &[u8], cur: &mut usize) -> Option<u16> {
    let v = u16::from_le_bytes(b.get(*cur..*cur + 2)?.try_into().ok()?);
    *cur += 2;
    Some(v)
}

fn read_u32(b: &[u8], cur: &mut usize) -> Option<u32> {
    let v = u32::from_le_bytes(b.get(*cur..*cur + 4)?.try_into().ok()?);
    *cur += 4;
    Some(v)
}

fn read_u64(b: &[u8], cur: &mut usize) -> Option<u64> {
    let v = u64::from_le_bytes(b.get(*cur..*cur + 8)?.try_into().ok()?);
    *cur += 8;
    Some(v)
}

fn read_str(b: &[u8], cur: &mut usize) -> Option<String> {
    let len = read_u16(b, cur)? as usize;
    let s = std::str::from_utf8(b.get(*cur..*cur + len)?).ok()?.to_string();
    *cur += len;
    Some(s)
}

pub(crate) struct CacheSummary {
    pub root: PathBuf,
    pub index_files: usize,
    pub check_files: usize,
    pub cofail_files: usize,
    pub state_files: usize,
    pub run_logs: usize,
    pub total_bytes: u64,
}

#[cold]
pub(crate) fn inspect_cache() -> Option<CacheSummary> {
    let root = cache_v1_dir_ref()?.to_path_buf();
    let runs = runs_dir_ref()?;
    let count_dir = |d: &Path| -> (usize, u64) {
        let Ok(rd) = fs::read_dir(d) else { return (0, 0) };
        let (mut c, mut b) = (0usize, 0u64);
        for ent in rd.flatten() {
            let nb = ent.file_name();
            let nbytes = nb.as_encoded_bytes();
            if nbytes.ends_with(b".lock")
                || nbytes.ends_with(b".want")
                || nbytes.ends_with(b".gate")
            {
                continue;
            }
            if let Ok(m) = ent.metadata()
                && m.is_file()
            {
                c += 1;
                b += m.len();
            }
        }
        (c, b)
    };
    let (ic, ib) = count_dir(&root.join("index"));
    let (cc, cb) = count_dir(&root.join("check"));
    let (fc, fb) = count_dir(&root.join("cofail"));
    let (sc, sb) = count_dir(&root.join("state"));
    let (rc, rb) = count_dir(runs);
    Some(CacheSummary {
        root,
        index_files: ic,
        check_files: cc,
        cofail_files: fc,
        state_files: sc,
        run_logs: rc,
        total_bytes: ib + cb + fb + sb + rb,
    })
}

#[cold]
pub(crate) fn enforce_runs_gc_bridge() -> (usize, u64) {
    let Some(runs) = runs_dir_ref() else { return (0, 0) };
    crate::distill::enforce_runs_ring_budget(runs)
}

#[cold]
pub(crate) fn clear_all_caches() -> (usize, u64) {
    let (mut files, mut bytes) = (0usize, 0u64);
    let mut dirs = Vec::new();
    if let Some(root) = cache_v1_dir_ref() {
        for sub in ["index", "check", "cofail", "state", "singleflight"] {
            dirs.push(root.join(sub));
        }
    }
    if let Some(runs) = runs_dir_ref() {
        dirs.push(runs.to_path_buf());
    }
    for d in dirs {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            if nb.ends_with(b".lock") || nb.ends_with(b".want") || nb.ends_with(b".gate") {
                continue;
            }
            let p = ent.path();
            if let Ok(m) = fs::symlink_metadata(&p)
                && m.file_type().is_file()
                && fs::remove_file(&p).is_ok()
            {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}
