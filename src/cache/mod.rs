//! Authenticated external cache (`~/.cache/ztest/v1`):
//! - `ZTESTIDX` (`<common_id>.ztidx`): content-addressed static import & test-file index
//! - `ZTCOFAIL` (`<common_id>.ztcofail`): cross-worktree historical co-failure ledger
//! - `ZTFAILED` (`<worktree_id>.ztfail`): per-worktree exact rerun-failed target store
//! - `ZTESTCHK` (`<common_id>.ztchk`): cross-worktree content-addressed `ztest check` stamp set
//! - `runs/<run_id>.log` viewer (`ztest log`)

use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{
    auth::{body_mac_tag, cache_secret, fnv1a_128},
    cli::{LogQuery, RunnerKind},
    guard::singleflight::find_workspace_root,
    sys::{
        atomic_write_private, cache_v1_dir, le_u16, le_u32, le_u64, now_epoch_secs,
        open_private_ro, open_private_ro_meta, read_bounded_regular_file, runs_dir,
    },
};

pub(crate) const FORMAT_VERSION: u32 = 1;
const IDX_MAGIC: &[u8; 8] = b"ZTESTIDX";
const COFAIL_MAGIC: &[u8; 8] = b"ZTCOFAIL";
const FAIL_MAGIC: &[u8; 8] = b"ZTFAILED";
const CHK_MAGIC: &[u8; 8] = b"ZTESTCHK";

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceIdentity {
    pub worktree_root: PathBuf,
    pub common_git_dir: Option<PathBuf>,
    pub common_id: String,
    pub worktree_id: String,
}

impl WorkspaceIdentity {
    pub(crate) fn resolve(start_dir: Option<&Path>) -> Option<Self> {
        let base = match start_dir {
            Some(d) => d.to_path_buf(),
            None => env::current_dir().ok()?,
        };
        let worktree_root = find_workspace_root(&base);
        let canon_wt = fs::canonicalize(&worktree_root).unwrap_or_else(|_| worktree_root.clone());
        let common_git_dir = resolve_common_git_dir(&canon_wt);

        let common_key_path = common_git_dir.as_deref().unwrap_or(&canon_wt);
        let common_id =
            format!("{:016x}", fnv1a_128(common_key_path.as_os_str().as_encoded_bytes()) as u64);
        let worktree_id =
            format!("{:016x}", fnv1a_128(canon_wt.as_os_str().as_encoded_bytes()) as u64);

        Some(Self { worktree_root: canon_wt, common_git_dir, common_id, worktree_id })
    }

    pub(crate) fn idx_path(&self) -> Option<PathBuf> {
        Some(cache_v1_dir()?.join(format!("{}.ztidx", self.common_id)))
    }

    pub(crate) fn cofail_path(&self) -> Option<PathBuf> {
        Some(cache_v1_dir()?.join(format!("{}.ztcofail", self.common_id)))
    }

    pub(crate) fn failed_path(&self) -> Option<PathBuf> {
        Some(cache_v1_dir()?.join(format!("{}.ztfail", self.worktree_id)))
    }

    pub(crate) fn check_path(&self) -> Option<PathBuf> {
        Some(cache_v1_dir()?.join(format!("{}.ztchk", self.common_id)))
    }
}

fn resolve_common_git_dir(wt_root: &Path) -> Option<PathBuf> {
    let dot_git = wt_root.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else if meta.is_file() {
        let raw = read_bounded_regular_file(&dot_git, 4096).ok()?;
        let rest = raw.strip_prefix(b"gitdir: ")?;
        let p = Path::new(std::str::from_utf8(rest.trim_ascii_end()).ok()?);
        if p.is_absolute() { p.to_path_buf() } else { wt_root.join(p) }
    } else {
        return None;
    };
    let canon_gd = fs::canonicalize(&git_dir).unwrap_or(git_dir);
    if let Ok(raw) = read_bounded_regular_file(&canon_gd.join("commondir"), 4096)
        && let Ok(s) = std::str::from_utf8(raw.trim_ascii_end())
        && !s.is_empty()
    {
        let p = Path::new(s);
        let joined = if p.is_absolute() { p.to_path_buf() } else { canon_gd.join(p) };
        return Some(fs::canonicalize(&joined).unwrap_or(joined));
    }
    Some(canon_gd)
}

/// Envelope writer: `[magic: 8B][version: u32][mac_tag: u64][body...]`
fn write_authenticated_blob(path: &Path, magic: &[u8; 8], body: &[u8]) -> bool {
    let Some(secret) = cache_secret() else { return false };
    let tag = body_mac_tag(&secret, magic, body);
    let mut out = Vec::with_capacity(20 + body.len());
    out.extend_from_slice(magic);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(body);
    atomic_write_private(path, "zt", &out).is_ok()
}

fn read_authenticated_blob(path: &Path, magic: &[u8; 8], max_bytes: usize) -> Option<Vec<u8>> {
    let (f, meta) = open_private_ro_meta(path)?;
    let file_len = meta.len();
    if !(20..=max_bytes as u64).contains(&file_len) {
        return None;
    }
    let len = file_len as usize;
    let mut raw = Vec::with_capacity(len);
    f.take((max_bytes as u64).saturating_add(1)).read_to_end(&mut raw).ok()?;
    (raw.len() == len && &raw[0..8] == magic && le_u32(&raw, 8) == FORMAT_VERSION).then_some(())?;
    let want_tag = le_u64(&raw, 12);
    let body = &raw[20..];
    let secret = cache_secret()?;
    (body_mac_tag(&secret, magic, body) == want_tag).then(|| body.to_vec())
}

// ---------------------------------------------------------------------------
// 1. Content-Addressed Import Index (`ZTESTIDX`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct CachedFileFacts {
    pub blob_hash: u64,
    pub lang: u8,
    pub is_test: bool,
    pub imports: Vec<String>,
}

/// Keyed by `(rel_path, blob_hash)` in-memory via `rel_path -> CachedFileFacts` so switching
/// git worktrees reuses `imports` whenever `blob_hash` matches!
#[derive(Default)]
pub(crate) struct ImportIndexCache {
    pub entries: HashMap<String, CachedFileFacts>,
}

impl ImportIndexCache {
    pub(crate) fn load(ws: &WorkspaceIdentity) -> Self {
        let Some(path) = ws.idx_path() else { return Self::default() };
        let Some(body) = read_authenticated_blob(&path, IDX_MAGIC, 32 * 1024 * 1024) else {
            return Self::default();
        };
        let mut cur = 0usize;
        if body.len() < 4 {
            return Self::default();
        }
        let count = le_u32(&body, 0) as usize;
        if count > 65_536 {
            return Self::default();
        }
        cur += 4;
        let mut entries = HashMap::with_capacity(count.min(16_384));
        for _ in 0..count {
            let Some(rel) = read_str(&body, &mut cur) else { return Self::default() };
            if cur + 12 > body.len() {
                return Self::default();
            }
            let blob_hash = le_u64(&body, cur);
            let lang = body[cur + 8];
            let is_test = body[cur + 9] != 0;
            let imp_n = le_u16(&body, cur + 10) as usize;
            cur += 12;
            let mut imports = Vec::with_capacity(imp_n.min(256));
            for _ in 0..imp_n {
                let Some(imp) = read_str(&body, &mut cur) else { return Self::default() };
                imports.push(imp);
            }
            entries.insert(rel, CachedFileFacts { blob_hash, lang, is_test, imports });
        }
        Self { entries }
    }

    pub(crate) fn save(&self, ws: &WorkspaceIdentity) {
        let Some(path) = ws.idx_path() else { return };
        let mut body = Vec::with_capacity(self.entries.len().min(65_536) * 64 + 8);
        let capped: Vec<_> = self.entries.iter().take(65_536).collect();
        body.extend_from_slice(&(capped.len() as u32).to_le_bytes());
        for (rel, facts) in capped {
            write_str(&mut body, rel);
            body.extend_from_slice(&facts.blob_hash.to_le_bytes());
            body.push(facts.lang);
            body.push(u8::from(facts.is_test));
            let imps = &facts.imports[..facts.imports.len().min(u16::MAX as usize)];
            body.extend_from_slice(&(imps.len() as u16).to_le_bytes());
            for imp in imps {
                write_str(&mut body, imp);
            }
        }
        let _ = write_authenticated_blob(&path, IDX_MAGIC, &body);
    }
}

// ---------------------------------------------------------------------------
// 2. Historical Co-Failure Ledger (`ZTCOFAIL`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct CoFailHit {
    pub target: String,
    pub count: u32,
    pub last_epoch: u64,
}

#[derive(Default)]
pub(crate) struct CoFailureLedger {
    pub by_file: HashMap<String, Vec<CoFailHit>>,
}

impl CoFailureLedger {
    pub(crate) fn load(ws: &WorkspaceIdentity) -> Self {
        let Some(path) = ws.cofail_path() else { return Self::default() };
        let Some(body) = read_authenticated_blob(&path, COFAIL_MAGIC, 8 * 1024 * 1024) else {
            return Self::default();
        };
        if body.len() < 4 {
            return Self::default();
        }
        let mut cur = 4usize;
        let files_n = le_u32(&body, 0) as usize;
        if files_n > 16_384 {
            return Self::default();
        }
        let mut by_file = HashMap::with_capacity(files_n.min(2048));
        for _ in 0..files_n {
            let Some(f) = read_str(&body, &mut cur) else { return Self::default() };
            if cur + 2 > body.len() {
                return Self::default();
            }
            let hits_n = le_u16(&body, cur) as usize;
            cur += 2;
            let mut hits = Vec::with_capacity(hits_n.min(32));
            for _ in 0..hits_n {
                let Some(target) = read_str(&body, &mut cur) else { return Self::default() };
                if cur + 12 > body.len() {
                    return Self::default();
                }
                let count = le_u32(&body, cur);
                let last_epoch = le_u64(&body, cur + 4);
                cur += 12;
                hits.push(CoFailHit { target, count, last_epoch });
            }
            by_file.insert(f, hits);
        }
        Self { by_file }
    }

    pub(crate) fn record_co_failures(&mut self, dirty_files: &[String], failed_targets: &[String]) {
        if dirty_files.is_empty() || failed_targets.is_empty() {
            return;
        }
        let now = now_epoch_secs();
        for df in dirty_files.iter().take(64) {
            let list = self.by_file.entry(df.clone()).or_default();
            for ft in failed_targets.iter().take(16) {
                if let Some(existing) = list.iter_mut().find(|h| h.target == *ft) {
                    existing.count = existing.count.saturating_add(1);
                    existing.last_epoch = now;
                } else {
                    list.push(CoFailHit { target: ft.clone(), count: 1, last_epoch: now });
                }
            }
            list.sort_unstable_by(|a, b| {
                b.count.cmp(&a.count).then_with(|| b.last_epoch.cmp(&a.last_epoch))
            });
            list.truncate(16);
        }
    }

    pub(crate) fn priority_scores(&self, changed_files: &[String]) -> HashMap<String, u32> {
        let mut scores: HashMap<String, u32> = HashMap::new();
        for cf in changed_files {
            if let Some(hits) = self.by_file.get(cf) {
                for h in hits {
                    let entry = scores.entry(h.target.clone()).or_default();
                    *entry = entry.saturating_add(h.count);
                }
            }
        }
        scores
    }

    pub(crate) fn save(&self, ws: &WorkspaceIdentity) {
        let Some(path) = ws.cofail_path() else { return };
        let mut body = Vec::new();
        let items: Vec<_> = self.by_file.iter().take(2048).collect();
        body.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for (f, hits) in items {
            write_str(&mut body, f);
            let slice = &hits[..hits.len().min(16)];
            body.extend_from_slice(&(slice.len() as u16).to_le_bytes());
            for h in slice {
                write_str(&mut body, &h.target);
                body.extend_from_slice(&h.count.to_le_bytes());
                body.extend_from_slice(&h.last_epoch.to_le_bytes());
            }
        }
        let _ = write_authenticated_blob(&path, COFAIL_MAGIC, &body);
    }
}

// ---------------------------------------------------------------------------
// 3. Per-Worktree Last-Failed Targets (`ZTFAILED`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct FailedSuiteRecord {
    pub kind_tag: u8,
    pub tool_name: String,
    pub targets: Vec<String>,
}

pub(crate) fn runner_kind_to_tag(k: RunnerKind) -> u8 {
    match k {
        RunnerKind::CargoTest => 1,
        RunnerKind::CargoNextest => 2,
        RunnerKind::Pytest => 3,
        RunnerKind::Unittest => 4,
        RunnerKind::Vitest => 5,
        RunnerKind::Jest => 6,
        RunnerKind::GoTest => 7,
        _ => 0,
    }
}

pub(crate) fn tag_to_runner_kind(t: u8) -> Option<RunnerKind> {
    match t {
        1 => Some(RunnerKind::CargoTest),
        2 => Some(RunnerKind::CargoNextest),
        3 => Some(RunnerKind::Pytest),
        4 => Some(RunnerKind::Unittest),
        5 => Some(RunnerKind::Vitest),
        6 => Some(RunnerKind::Jest),
        7 => Some(RunnerKind::GoTest),
        _ => None,
    }
}

pub(crate) fn save_last_failed(ws: &WorkspaceIdentity, records: &[FailedSuiteRecord]) {
    let Some(path) = ws.failed_path() else { return };
    if records.is_empty() || records.iter().all(|r| r.targets.is_empty()) {
        let _ = fs::remove_file(path);
        return;
    }
    let mut body = Vec::new();
    let non_empty: Vec<_> = records.iter().filter(|r| !r.targets.is_empty()).collect();
    body.extend_from_slice(&(non_empty.len() as u16).to_le_bytes());
    for rec in non_empty {
        body.push(rec.kind_tag);
        write_str(&mut body, &rec.tool_name);
        let ts = &rec.targets[..rec.targets.len().min(512)];
        body.extend_from_slice(&(ts.len() as u16).to_le_bytes());
        for t in ts {
            write_str(&mut body, t);
        }
    }
    let _ = write_authenticated_blob(&path, FAIL_MAGIC, &body);
}

pub(crate) fn load_last_failed(ws: &WorkspaceIdentity) -> Vec<FailedSuiteRecord> {
    let Some(path) = ws.failed_path() else { return Vec::new() };
    let Some(body) = read_authenticated_blob(&path, FAIL_MAGIC, 2 * 1024 * 1024) else {
        return Vec::new();
    };
    if body.len() < 2 {
        return Vec::new();
    }
    let count = le_u16(&body, 0) as usize;
    let mut cur = 2usize;
    let mut out = Vec::with_capacity(count.min(8));
    for _ in 0..count {
        if cur >= body.len() {
            return Vec::new();
        }
        let kind_tag = body[cur];
        cur += 1;
        let Some(tool_name) = read_str(&body, &mut cur) else { return Vec::new() };
        if cur + 2 > body.len() {
            return Vec::new();
        }
        let tn = le_u16(&body, cur) as usize;
        cur += 2;
        let mut targets = Vec::with_capacity(tn.min(512));
        for _ in 0..tn {
            let Some(t) = read_str(&body, &mut cur) else { return Vec::new() };
            targets.push(t);
        }
        out.push(FailedSuiteRecord { kind_tag, tool_name, targets });
    }
    out
}

pub(crate) fn record_single_runner_outcome(
    kind: RunnerKind,
    tool_name: &str,
    exit_code: i32,
    failed_targets: &[String],
) {
    let tag = runner_kind_to_tag(kind);
    if tag == 0 {
        return;
    }
    let Some(ws) = WorkspaceIdentity::resolve(None) else { return };
    if exit_code == 0 && failed_targets.is_empty() {
        save_last_failed(&ws, &[]);
        return;
    }
    if !failed_targets.is_empty() {
        save_last_failed(
            &ws,
            &[FailedSuiteRecord {
                kind_tag: tag,
                tool_name: tool_name.to_string(),
                targets: failed_targets.to_vec(),
            }],
        );
        if let GitChanges::Dirty(dirty) = git_changed_rel_files(&ws, None) {
            let mut ledger = CoFailureLedger::load(&ws);
            ledger.record_co_failures(&dirty, failed_targets);
            ledger.save(&ws);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Cross-Worktree Content-Addressed Check Stamp Store (`ZTESTCHK`)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct CheckStampStore {
    pub stamps: HashSet<u128>,
    order: Vec<u128>,
}

impl CheckStampStore {
    pub(crate) fn load(ws: &WorkspaceIdentity) -> Self {
        let Some(path) = ws.check_path() else { return Self::default() };
        let Some(body) = read_authenticated_blob(&path, CHK_MAGIC, 8 * 1024 * 1024) else {
            return Self::default();
        };
        if body.len() < 4 {
            return Self::default();
        }
        let n = le_u32(&body, 0) as usize;
        let Some(expected_len) = n.checked_mul(16).and_then(|v| v.checked_add(4)) else {
            return Self::default();
        };
        if n > 65_536 || body.len() != expected_len {
            return Self::default();
        }
        let mut stamps = HashSet::with_capacity(n);
        let mut order = Vec::with_capacity(n);
        for i in 0..n {
            let off = 4 + i * 16;
            let lo = le_u64(&body, off) as u128;
            let hi = le_u64(&body, off + 8) as u128;
            let v = lo | (hi << 64);
            if stamps.insert(v) {
                order.push(v);
            }
        }
        Self { stamps, order }
    }

    #[inline]
    pub(crate) fn contains(&self, stamp: u128) -> bool {
        self.stamps.contains(&stamp)
    }

    pub(crate) fn insert(&mut self, stamp: u128) {
        if self.stamps.insert(stamp) {
            self.order.push(stamp);
        }
    }

    pub(crate) fn save(&self, ws: &WorkspaceIdentity) {
        let Some(path) = ws.check_path() else { return };
        let keep_start = self.order.len().saturating_sub(65_536);
        let slice = &self.order[keep_start..];
        let mut body = Vec::with_capacity(4 + slice.len() * 16);
        body.extend_from_slice(&(slice.len() as u32).to_le_bytes());
        for &v in slice {
            body.extend_from_slice(&(v as u64).to_le_bytes());
            body.extend_from_slice(&((v >> 64) as u64).to_le_bytes());
        }
        let _ = write_authenticated_blob(&path, CHK_MAGIC, &body);
    }
}

// ---------------------------------------------------------------------------
// 5. Git Changed/Dirty File Discovery & Raw Log Viewer (`ztest log`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum GitChanges {
    Clean,
    Dirty(Vec<String>),
    Unavailable,
}

pub(crate) fn git_changed_rel_files(ws: &WorkspaceIdentity, base_rev: Option<&str>) -> GitChanges {
    if ws.common_git_dir.is_none() {
        return GitChanges::Unavailable;
    }
    let mut set = HashSet::new();

    // 1. Working tree staged + unstaged + untracked (`git status --porcelain=v1 -z -uall`)
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(&ws.worktree_root)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return GitChanges::Unavailable;
    };
    if !out.status.success() {
        return GitChanges::Unavailable;
    }

    let mut entries = out.stdout.split(|&b| b == 0).peekable();
    while let Some(rec) = entries.next() {
        if rec.len() < 4 {
            continue;
        }
        let status = &rec[0..2];
        let path_b = &rec[3..];
        if let Ok(s) = std::str::from_utf8(path_b) {
            set.insert(s.replace('\\', "/"));
        }
        // In `-z` porcelain v1, rename/copy (`R`/`C`) is followed by an extra NUL-terminated old path.
        if (status[0] == b'R' || status[0] == b'C' || status[1] == b'R' || status[1] == b'C')
            && let Some(old_b) = entries.next()
            && let Ok(os) = std::str::from_utf8(old_b)
        {
            set.insert(os.replace('\\', "/"));
        }
    }

    // 2. Optional explicit base revision (`--base main` or `--base HEAD~1`)
    if let Some(rev) = base_rev {
        if rev.starts_with('-') || rev.is_empty() {
            return GitChanges::Unavailable;
        }
        let Ok(diff_out) = Command::new("git")
            .arg("-C")
            .arg(&ws.worktree_root)
            .args(["diff", "--name-only", "-z", "--end-of-options", rev, "--"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return GitChanges::Unavailable;
        };
        if !diff_out.status.success() {
            return GitChanges::Unavailable;
        }
        for rec in diff_out.stdout.split(|&b| b == 0).filter(|b| !b.is_empty()) {
            if let Ok(s) = std::str::from_utf8(rec) {
                set.insert(s.replace('\\', "/"));
            }
        }
    }

    if set.is_empty() {
        GitChanges::Clean
    } else {
        let mut v: Vec<String> = set.into_iter().collect();
        v.sort();
        GitChanges::Dirty(v)
    }
}

fn read_private_latest_id(dir: &Path) -> Option<String> {
    let (f, meta) = open_private_ro_meta(&dir.join("latest"))?;
    if meta.len() == 0 || meta.len() > 128 {
        return None;
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    f.take(129).read_to_end(&mut raw).ok()?;
    String::from_utf8(raw).ok().map(|s| s.trim().to_string())
}

pub(crate) fn run_log_query(q: LogQuery) -> i32 {
    let LogQuery::Show { run_id, grep, lines, path_only, list } = q;
    let Some(dir) = runs_dir() else {
        let _ = writeln!(std::io::stderr(), "ztest: cannot resolve runs cache directory");
        return 1;
    };

    if list {
        let Ok(rd) = fs::read_dir(&dir) else {
            let _ = writeln!(std::io::stdout(), "ztest log: 0 saved runs in {}", dir.display());
            return 0;
        };
        let mut items = Vec::new();
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("log")
                && let Ok(m) = ent.metadata()
                && m.is_file()
            {
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
                items.push((
                    m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                    m.len(),
                    stem,
                ));
            }
        }
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut out = std::io::stdout().lock();
        for (_, len, id) in items.into_iter().take(25) {
            let _ = writeln!(out, "{id}  {:>8.1} KiB", len as f64 / 1024.0);
        }
        return 0;
    }

    let target_id = match run_id.as_deref() {
        None | Some("latest") | Some("last") => match read_private_latest_id(&dir) {
            Some(id) => id,
            None => {
                let _ = writeln!(std::io::stderr(), "ztest log: no recent run recorded yet");
                return 1;
            }
        },
        Some(explicit) => explicit.to_string(),
    };

    // Strict ID validation covers BOTH explicit IDs and `runs/latest` contents!
    if target_id.is_empty()
        || target_id.len() > 96
        || !target_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        let _ = writeln!(std::io::stderr(), "ztest log: invalid run id '{target_id}'");
        return 2;
    }

    let log_path = dir.join(format!("{target_id}.log"));
    if path_only {
        if open_private_ro(&log_path).is_some() {
            let _ = writeln!(std::io::stdout(), "{}", log_path.display());
            return 0;
        }
        let _ = writeln!(std::io::stderr(), "ztest log: run '{target_id}' not found");
        return 1;
    }

    let Some(mut file) = open_private_ro(&log_path) else {
        let _ = writeln!(
            std::io::stderr(),
            "ztest log: run '{target_id}' not found at {}",
            log_path.display()
        );
        return 1;
    };

    // Unfiltered `ztest log <run_id>`: stream exact raw bytes untouched!
    if grep.is_none() && lines.is_none() {
        let mut out = std::io::stdout().lock();
        let mut buf = [0u8; 64 * 1024];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            if out.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = out.flush();
        return 0;
    }

    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut out = std::io::stdout().lock();
    let mut scratch = Vec::with_capacity(1024);
    for (idx0, raw_res) in reader.split(b'\n').enumerate() {
        let Ok(raw_line) = raw_res else { break };
        let lno = idx0 + 1;
        if let Some((start, end)) = lines {
            if lno < start {
                continue;
            }
            if lno > end {
                break;
            }
        }
        let clean = crate::simd::sanitize_line(&raw_line, true, &mut scratch);
        let text = String::from_utf8_lossy(clean);
        if let Some(ref pat) = grep
            && !text.contains(pat.as_str())
        {
            continue;
        }
        if writeln!(out, "{lno:>6}: {text}").is_err() {
            break;
        }
    }
    let _ = out.flush();
    0
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize);
    buf.extend_from_slice(&(len as u16).to_le_bytes());
    buf.extend_from_slice(&b[..len]);
}

fn read_str(buf: &[u8], cur: &mut usize) -> Option<String> {
    if *cur + 2 > buf.len() {
        return None;
    }
    let len = le_u16(buf, *cur) as usize;
    *cur += 2;
    if *cur + len > buf.len() {
        return None;
    }
    let s = std::str::from_utf8(&buf[*cur..*cur + len]).ok()?.to_string();
    *cur += len;
    Some(s)
}
