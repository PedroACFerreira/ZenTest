//! Cross-worktree & per-worktree HMAC-authenticated binary caches (`~/.cache/ztest/v1/`).

use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    auth::{fast_hash64, fast_hash64_seeded, sign_domain_body, verify_domain_body},
    sys::{
        atomic_write_private, cache_v1_dir_ref, ensure_private_dir_cached, open_private_ro_meta,
        open_private_rw, runs_dir_ref, try_lock_bounded,
    },
};

/// Bumped whenever a stored blob's layout OR meaning changes: import lists written by an older
/// extractor and check passes earned under a weaker stamp must never be served again.
const FORMAT_VERSION: u8 = 3;

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceIdentity {
    pub worktree_root: PathBuf,
    pub worktree_id: String,
    pub common_id: String,
    pub is_git: bool,
}

impl WorkspaceIdentity {
    pub(crate) fn resolve(start: Option<&Path>) -> Option<Self> {
        let cwd = match start {
            Some(p) => p.to_path_buf(),
            None => env::current_dir().ok()?,
        };
        // Linux `getcwd` already returns a resolved path, so the common case skips `canonicalize`.
        let already_canon = cfg!(target_os = "linux")
            && start.is_none()
            && cwd.is_absolute()
            && fs::symlink_metadata(&cwd).is_ok_and(|m| !m.file_type().is_symlink());
        let canon_cwd = if already_canon {
            cwd
        } else {
            crate::sys::strip_windows_verbatim(fs::canonicalize(&cwd).unwrap_or(cwd))
        };

        if let Some((wt_root, common_dir)) = resolve_git_dirs_fast(&canon_cwd) {
            let common_id = path_id(&common_dir);
            // The checkout's birth is part of its identity, so a different repository (or a
            // re-added worktree) at the same path never inherits the old one's failed tests.
            let wt_id = format!(
                "{:016x}",
                fast_hash64_seeded(
                    format!("{}|{common_id}", path_id(&wt_root)).as_bytes(),
                    checkout_birth_id(&wt_root),
                )
            );
            return Some(Self {
                worktree_root: wt_root,
                worktree_id: wt_id,
                common_id,
                is_git: true,
            });
        }

        let wt_id = path_id(&canon_cwd);
        Some(Self {
            worktree_root: canon_cwd,
            worktree_id: wt_id.clone(),
            common_id: wt_id,
            is_git: false,
        })
    }
}

/// Hashes a path so every spelling of one Windows folder (`\\?\C:\Repo`, `C:\Repo`, `c:/Repo`)
/// gets the same 64-bit key.
pub(crate) fn path_hash64(p: &Path) -> u64 {
    #[cfg(windows)]
    {
        let raw = p.to_string_lossy();
        let mut s = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!("//{rest}")
        } else {
            raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
        }
        .replace('\\', "/");
        if s.as_bytes().get(1) == Some(&b':')
            && let Some(drive) = s.get_mut(..1)
        {
            drive.make_ascii_lowercase();
        }
        fast_hash64(s.as_bytes())
    }
    #[cfg(not(windows))]
    {
        fast_hash64(p.as_os_str().as_encoded_bytes())
    }
}

fn path_id(p: &Path) -> String {
    format!("{:016x}", path_hash64(p))
}

/// When the checkout's own `.git` entry was created (or its inode where the filesystem has no
/// birth time). Stable for the life of a clone or worktree, and never shared by its replacement.
fn checkout_birth_id(wt_root: &Path) -> u64 {
    let dot_git = wt_root.join(".git");
    let born = fs::symlink_metadata(&dot_git)
        .and_then(|m| m.created())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64);
    // NTFS hands a deleted folder's creation time to a quick same-named replacement.
    let need_file_id = cfg!(windows) || born.is_none();
    let file_id =
        if need_file_id { crate::sys::path_unique_id(&dot_git).map_or(0, |(_, i)| i) } else { 0 };
    born.unwrap_or(0) ^ file_id.rotate_left(32)
}

/// Resolves `(project_key_hash, project_label)` once per process, rolling linked Git worktrees
/// and generic scratch clones (`.../scratch/task-1/repo`) up to their real repository identity.
pub(crate) fn resolve_project_identity() -> Option<(u64, String)> {
    static PROJ: std::sync::OnceLock<Option<(u64, String)>> = std::sync::OnceLock::new();
    PROJ.get_or_init(|| {
        let cwd = env::current_dir().ok()?;
        resolve_project_identity_from(&cwd)
    })
    .clone()
}

pub(crate) fn resolve_project_identity_from(cwd: &Path) -> Option<(u64, String)> {
    let already_canon = cfg!(target_os = "linux")
        && cwd.is_absolute()
        && fs::symlink_metadata(cwd).is_ok_and(|m| !m.file_type().is_symlink());
    let canon_cwd = if already_canon {
        cwd.to_path_buf()
    } else {
        crate::sys::strip_windows_verbatim(
            fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
        )
    };
    let git_dirs = resolve_git_dirs_fast(&canon_cwd);
    let root = if let Some((ref wt_root, ref common_dir)) = git_dirs {
        if common_dir.file_name().is_some_and(|n| n == ".git") {
            common_dir.parent().map_or_else(|| wt_root.clone(), Path::to_path_buf)
        } else {
            common_dir.clone()
        }
    } else {
        canon_cwd
    };
    let raw_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.strip_suffix(".git").filter(|p| !p.is_empty()).unwrap_or(s))
        .filter(|s| !s.is_empty())
        .unwrap_or("root");

    let in_scratch = is_ephemeral_scratch_path(&root);
    // 1. Canonical `[remote "origin"]` wins for scratch clones and generic branch/checkout folders.
    if (in_scratch || is_generic_checkout_dirname(raw_name))
        && let Some((_, ref common_dir)) = git_dirs
        && let Some((origin_hash, origin_name)) = resolve_git_origin_identity(common_dir, false)
    {
        return Some((origin_hash.max(2), truncate_utf8(&origin_name, 31)));
    }

    // 1b. Nested isolated staging/worktree git clones inside an enclosing parent git repository
    //     (e.g. `<Project>/staging/g112-staged` or `<Project>/worktrees/feat-x` created via local clone)
    //     roll up to `<Project>` in telemetry while retaining isolated `.ztfail`/singleflight worktree IDs.
    if let Some(container_dir) = root.parent()
        && let Some(container_name) = container_dir.file_name().and_then(|n| n.to_str())
        && matches!(
            container_name.to_ascii_lowercase().as_str(),
            "staging" | "worktrees" | "worktree" | ".worktrees" | "clones" | ".claude"
        )
        && let Some(hub_dir) = container_dir.parent()
        && resolve_git_dirs_fast(hub_dir).is_some_and(|(hub_wt, _)| hub_wt == hub_dir)
    {
        return resolve_project_identity_from(hub_dir);
    }

    if git_dirs.is_none()
        && (is_ide_ephemeral_workspace(&root)
            || (in_scratch && resolve_manifest_project_name(&root).is_none()))
    {
        let scratch_hash = fast_hash64(b"ztest:ephemeral-scratch").max(2);
        return Some((scratch_hash, "(scratch)".to_string()));
    }

    if is_generic_checkout_dirname(raw_name) {
        // 2. Outside scratch, a multi-branch project hub like `<Project>/dev` or `<Project>/main`
        //    (e.g. `.../Canvas/dev` + `.../Canvas/worktrees/*`) gets its enclosing hub folder!
        if !in_scratch
            && let Some(parent) = root.parent()
            && let Some(parent_name) = parent
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty() && !is_generic_parent_dirname(s))
        {
            let hash = path_hash64(parent).max(2);
            return Some((hash, truncate_utf8(parent_name, 31)));
        }
        // 3. Inside scratch (or if parent is generic like `/repos/main`), try any non-origin git remote,
        //    then package manifest name, then parent folder name.
        if in_scratch
            && let Some((_, ref common_dir)) = git_dirs
            && let Some((origin_hash, origin_name)) = resolve_git_origin_identity(common_dir, true)
        {
            return Some((origin_hash.max(2), truncate_utf8(&origin_name, 31)));
        }
        if let Some(pkg_name) =
            resolve_manifest_project_name(&root).filter(|n| !is_generic_checkout_dirname(n))
        {
            let hash = path_hash64(&root).max(2);
            return Some((hash, truncate_utf8(&pkg_name, 31)));
        }
        if let Some(parent_name) = root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && !is_generic_parent_dirname(s))
        {
            let hash = path_hash64(&root).max(2);
            return Some((hash, truncate_utf8(parent_name, 31)));
        }
        // Bare `/tmp/repo` or `/.cache/scratch/repo` with no remote, manifest, or named parent:
        // roll into a single shared `(scratch)` bucket instead of leaking `"repo"`.
        let scratch_hash = fast_hash64(b"ztest:ephemeral-scratch").max(2);
        return Some((scratch_hash, "(scratch)".to_string()));
    }

    let hash = path_hash64(&root).max(2);
    Some((hash, truncate_utf8(raw_name, 31)))
}

fn is_ide_ephemeral_workspace(path: &Path) -> bool {
    let low = path.to_string_lossy().to_ascii_lowercase();
    [
        "/.cursor/projects/",
        "/.grok/agent-host-daemon/",
        "\\.cursor\\projects\\",
        "\\.grok\\agent-host-daemon\\",
    ]
    .iter()
    .any(|p| low.contains(p))
}

fn is_ephemeral_scratch_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let low = s.to_ascii_lowercase();
    if [
        "/.cache/scratch/",
        "/.cursor/projects/",
        "/.grok/agent-host-daemon/",
        "/tmp/",
        "/var/tmp/",
        "/private/tmp/",
        "\\appdata\\local\\temp\\",
        "\\windows\\temp\\",
        "/build-tmp/",
    ]
    .iter()
    .any(|p| low.contains(p))
    {
        return true;
    }
    env::var_os("TMPDIR").filter(|t| !t.is_empty()).is_some_and(|t| path.starts_with(Path::new(&t)))
}

fn is_generic_checkout_dirname(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "repo"
            | "repository"
            | "worktree"
            | "workspace"
            | "checkout"
            | "clone"
            | "main"
            | "master"
            | "dev"
            | "develop"
            | "integration"
            | "staging"
            | "prod"
            | "production"
            | "trunk"
            | "default"
            | "primary"
            | "tree"
            | "head"
            | "src"
            | "app"
            | "code"
            | "project"
            | "current"
            | "build"
            | "canvases"
    )
}

fn is_generic_parent_dirname(name: &str) -> bool {
    is_generic_checkout_dirname(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "tmp"
                | "temp"
                | "scratch"
                | "worktrees"
                | "repos"
                | "clones"
                | "cache"
                | "runs"
                | "desktop"
                | "documents"
                | "downloads"
                | "home"
                | "users"
                | "projects"
                | "personal_projects"
                | "random"
                | "_parked"
        )
}

fn resolve_git_origin_identity(common_dir: &Path, allow_any_remote: bool) -> Option<(u64, String)> {
    let cfg = fs::read_to_string(common_dir.join("config")).ok()?;
    let mut in_origin = false;
    let mut in_any_remote = false;
    let mut origin_url: Option<&str> = None;
    let mut fallback_url: Option<&str> = None;
    for raw_line in cfg.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_origin = line == "[remote \"origin\"]";
            in_any_remote = allow_any_remote && line.starts_with("[remote \"");
            continue;
        }
        if (in_origin || in_any_remote)
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let u = v.trim().trim_matches('"');
            if !u.is_empty() {
                if in_origin {
                    origin_url = Some(u);
                    break;
                } else if fallback_url.is_none() {
                    fallback_url = Some(u);
                }
            }
        }
    }
    let url = origin_url.or(fallback_url)?;
    let stripped_scheme = url.strip_prefix("file://").unwrap_or(url);
    let clean = stripped_scheme.trim_end_matches(['/', '\\']);
    let no_git = clean.strip_suffix(".git").filter(|s| !s.is_empty()).unwrap_or(clean);
    let repo_name = no_git
        .rsplit(['/', '\\', ':'])
        .next()
        .filter(|s| !s.is_empty() && !is_generic_checkout_dirname(s))?;

    // If cloned from a local directory on disk (e.g. `/home/.../ZenGit`), roll up into its exact key!
    let candidate_local = Path::new(stripped_scheme);
    let resolved_local = if candidate_local.is_absolute() {
        Some(candidate_local.to_path_buf())
    } else if !url.contains("://") && !url.contains('@') {
        Some(common_dir.join(candidate_local))
    } else {
        None
    };
    if let Some(lp) = resolved_local
        && let Ok(canon) = fs::canonicalize(&lp)
    {
        let canon = crate::sys::strip_windows_verbatim(canon);
        let target_root = if canon.file_name().is_some_and(|n| n == ".git") {
            canon.parent().map_or(canon.clone(), Path::to_path_buf)
        } else {
            canon
        };
        let local_name = target_root
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.strip_suffix(".git").filter(|p| !p.is_empty()).unwrap_or(s))
            .filter(|s| !s.is_empty() && !is_generic_checkout_dirname(s))
            .unwrap_or(repo_name);
        return Some((path_hash64(&target_root), local_name.to_string()));
    }

    let mut norm_key = String::from("git-remote:");
    norm_key.push_str(&no_git.to_ascii_lowercase());
    Some((fast_hash64(norm_key.as_bytes()), repo_name.to_string()))
}

fn resolve_manifest_project_name(root: &Path) -> Option<String> {
    for toml_name in ["Cargo.toml", "pyproject.toml"] {
        if let Ok(txt) = fs::read_to_string(root.join(toml_name)) {
            let mut in_pkg = false;
            for raw in txt.lines().take(120) {
                let line = raw.trim();
                if line.starts_with('[') && line.ends_with(']') {
                    in_pkg = matches!(line, "[package]" | "[project]" | "[tool.poetry]");
                    continue;
                }
                if in_pkg
                    && let Some((k, v)) = line.split_once('=')
                    && k.trim() == "name"
                {
                    let val = v.split('#').next().unwrap_or(v).trim().trim_matches(['"', '\'']);
                    if !val.is_empty() && !is_generic_checkout_dirname(val) {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }
    if let Ok(txt) = fs::read_to_string(root.join("package.json")) {
        for raw in txt.lines().take(60) {
            let line = raw.trim();
            if let Some(rest) = line.strip_prefix("\"name\"")
                && let Some((_, rhs)) = rest.split_once(':')
            {
                let val = rhs.trim().trim_end_matches(',').trim().trim_matches('"');
                let short = val.rsplit('/').next().unwrap_or(val);
                if !short.is_empty() && !is_generic_checkout_dirname(short) {
                    return Some(short.to_string());
                }
            }
        }
    }
    if let Ok(txt) = fs::read_to_string(root.join("go.mod")) {
        for raw in txt.lines().take(40) {
            let line = raw.split("//").next().unwrap_or(raw).trim();
            if let Some(rest) = line.strip_prefix("module ") {
                let mut mod_path = rest.trim().trim_matches('"').trim_end_matches('/');
                // Strip Go major-version module suffix (`/v2`, `/v3`, ...).
                if let Some((prefix, last)) = mod_path.rsplit_once('/')
                    && let Some(ver) = last.strip_prefix('v')
                    && !ver.is_empty()
                    && ver.bytes().all(|b| b.is_ascii_digit())
                {
                    mod_path = prefix;
                }
                let short = mod_path.rsplit('/').next().unwrap_or(mod_path);
                if !short.is_empty() && !is_generic_checkout_dirname(short) {
                    return Some(short.to_string());
                }
            }
        }
    }
    None
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn resolve_git_dirs_fast(canon_start: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut cur: &Path = canon_start;
    loop {
        let dot_git = cur.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            let wt_root = cur.to_path_buf();
            if meta.is_dir() {
                // A stray or backup `.git` folder is not a repository, so keep looking upwards.
                // (`HEAD` may be a dangling symlink in an old repository with no commits yet.)
                if dot_git.join("HEAD").is_file() || dot_git.join("HEAD").is_symlink() {
                    return Some((wt_root, dot_git));
                }
                cur = cur.parent()?;
                continue;
            }
            if meta.is_file()
                && let Ok(txt) = fs::read_to_string(&dot_git)
                && let Some(raw_gd) = txt.lines().find_map(|l| l.strip_prefix("gitdir:"))
            {
                let resolved_gd = wt_root.join(raw_gd.trim_ascii());
                let common_raw = fs::read_to_string(resolved_gd.join("commondir"))
                    .map_or_else(|_| resolved_gd.clone(), |cd| resolved_gd.join(cd.trim_ascii()));
                if let Ok(canon_common) = fs::canonicalize(&common_raw) {
                    return Some((wt_root, crate::sys::strip_windows_verbatim(canon_common)));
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
    let (top_raw, common_raw) = (lines.next()?.trim_ascii(), lines.next()?.trim_ascii());
    if top_raw.is_empty() || common_raw.is_empty() {
        return None;
    }
    let wt_root = crate::sys::strip_windows_verbatim(
        fs::canonicalize(top_raw).unwrap_or_else(|_| PathBuf::from(top_raw)),
    );
    let resolved_common = canon_start.join(common_raw);
    Some((
        wt_root,
        crate::sys::strip_windows_verbatim(
            fs::canonicalize(&resolved_common).unwrap_or(resolved_common),
        ),
    ))
}

fn git_lockfree_cmd(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--no-optional-locks")
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        // The folder decides the repository; an inherited override would describe another one.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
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
    match dirty_worktree_changes(worktree_root) {
        GitChanges::Clean => head_last_commit_changes(worktree_root),
        other => other,
    }
}

/// Files changed by the last commit (`HEAD~1..HEAD`). `Clean` when `HEAD` is the first commit.
pub(crate) fn head_last_commit_changes(worktree_root: &Path) -> GitChanges {
    // `--no-renames` lists a moved file under its old name too: whatever imported that is affected.
    let Ok(out) = git_lockfree_cmd(worktree_root)
        .args(["diff", "--name-only", "--no-renames", "-z", "HEAD~1..HEAD"])
        .output()
    else {
        return GitChanges::ForceFullSuite;
    };
    if !out.status.success() {
        // A shallow clone (typical CI checkout) hides the parent commit, so its diff is unknown.
        let is_shallow = resolve_git_dirs_fast(worktree_root)
            .is_some_and(|(_, common)| common.join("shallow").is_file());
        return if is_shallow { GitChanges::ForceFullSuite } else { GitChanges::Clean };
    }
    let paths: Option<Vec<String>> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| std::str::from_utf8(s).ok().map(str::to_string))
        .collect();
    match paths {
        None => GitChanges::ForceFullSuite,
        Some(p) if p.is_empty() => GitChanges::Clean,
        Some(mut p) => {
            p.sort_unstable();
            p.dedup();
            GitChanges::Changed(p)
        }
    }
}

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
        out.push(std::str::from_utf8(&entry[3..]).ok()?.to_string());
        if (matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C'))
            && let Some(orig) = iter.next()
        {
            out.push(std::str::from_utf8(orig).ok()?.to_string());
        }
    }
    Some(out)
}

// -------------------------------------------------------------------------
// 1. Per-Worktree Stat-to-Blob Gate (`state/<worktree_id>.ztstat`)
// -------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStatStamp {
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    ctime_sec: i64,
    ctime_nsec: u32,
    ino: u64,
}

impl FileStatStamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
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
    stat_hits: u64,
    blob_reads: u64,
}

impl WorktreeStatCache {
    pub(crate) fn load(worktree_id: &str) -> Self {
        let Some(p) = sub_cache_path_ro("state", worktree_id, "ztstat") else {
            return Self::default();
        };
        with_verified_blob(&p, *b"ZTSTAT02", |r| {
            let count = r.u32().filter(|&c| c <= 200_000)?;
            let mut entries = HashMap::with_capacity((count as usize).min(32_768));
            for _ in 0..count {
                let rel = r.str()?;
                let st = FileStatStamp {
                    size: r.u64()?,
                    mtime_sec: r.u64()? as i64,
                    mtime_nsec: r.u32()?,
                    ctime_sec: r.u64()? as i64,
                    ctime_nsec: r.u32()?,
                    ino: r.u64()?,
                };
                entries.insert(rel, (st, r.u64()?));
            }
            Some(Self { entries, dirty: false, stat_hits: 0, blob_reads: 0 })
        })
        .unwrap_or_default()
    }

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
        with_locked_cache_rw("state", worktree_id, "ztstat", false, |p| {
            if self.entries.len() > 65_536 {
                let drop_keys: Vec<String> =
                    self.entries.keys().take(self.entries.len() - 65_536).cloned().collect();
                for k in drop_keys {
                    self.entries.remove(&k);
                }
            }
            write_signed_blob(p, *b"ZTSTAT02", self.entries.len() * 72 + 16, |buf| {
                buf.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
                for (rel, (st, bhash)) in &self.entries {
                    write_str(buf, rel);
                    buf.extend_from_slice(&st.size.to_le_bytes());
                    buf.extend_from_slice(&(st.mtime_sec as u64).to_le_bytes());
                    buf.extend_from_slice(&st.mtime_nsec.to_le_bytes());
                    buf.extend_from_slice(&(st.ctime_sec as u64).to_le_bytes());
                    buf.extend_from_slice(&st.ctime_nsec.to_le_bytes());
                    buf.extend_from_slice(&st.ino.to_le_bytes());
                    buf.extend_from_slice(&bhash.to_le_bytes());
                }
            });
            self.dirty = false;
        });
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
    blobs: HashMap<(u64, u8), Vec<String>>,
    dirty_keys: HashSet<(u64, u8)>,
}

impl SharedImportIndex {
    pub(crate) fn load(common_id: &str) -> Self {
        let blobs = sub_cache_path_ro("index", common_id, "ztidx")
            .map_or_else(HashMap::new, |p| load_ztidx_map(&p));
        Self { blobs, dirty_keys: HashSet::new() }
    }

    #[inline]
    pub(crate) fn get(&self, blob_hash: u64, lang: u8) -> Option<&[String]> {
        self.blobs.get(&(blob_hash, lang)).map(Vec::as_slice)
    }

    pub(crate) fn insert(&mut self, blob_hash: u64, lang: u8, imports: Vec<String>) {
        self.dirty_keys.insert((blob_hash, lang));
        self.blobs.insert((blob_hash, lang), imports);
    }

    pub(crate) fn save_if_dirty(&mut self, common_id: &str) {
        if self.dirty_keys.is_empty() {
            return;
        }
        with_locked_cache_rw("index", common_id, "ztidx", true, |p| {
            let mut merged = load_ztidx_map(p);
            let added: Vec<(u64, u8)> = std::mem::take(&mut self.dirty_keys).into_iter().collect();
            for &k in &added {
                if let Some(v) = self.blobs.get(&k) {
                    merged.insert(k, v.clone());
                }
            }
            if merged.len() > 65_536 {
                let mut trimmed = HashMap::with_capacity(57_344);
                for k in added {
                    if let Some(v) = merged.remove(&k)
                        && trimmed.len() < 57_344
                    {
                        trimmed.insert(k, v);
                    }
                }
                let mut rem: Vec<((u64, u8), Vec<String>)> = merged.into_iter().collect();
                rem.sort_unstable_by_key(|((bh, lg), _)| bh.rotate_left(*lg as u32));
                for (k, v) in rem.into_iter().take(57_344usize.saturating_sub(trimmed.len())) {
                    trimmed.insert(k, v);
                }
                merged = trimmed;
            }
            write_signed_blob(p, *b"ZTINDX02", merged.len() * 48 + 16, |buf| {
                buf.extend_from_slice(&(merged.len() as u32).to_le_bytes());
                for ((bhash, lang), imps) in &merged {
                    buf.extend_from_slice(&bhash.to_le_bytes());
                    buf.push(*lang);
                    buf.extend_from_slice(&(imps.len() as u16).to_le_bytes());
                    for imp in imps {
                        write_str(buf, imp);
                    }
                }
            });
            self.blobs = merged;
        });
    }
}

fn load_ztidx_map(p: &Path) -> HashMap<(u64, u8), Vec<String>> {
    with_verified_blob(p, *b"ZTINDX02", |r| {
        let count = r.u32().filter(|&c| c <= 200_000)?;
        let mut map = HashMap::with_capacity((count as usize).min(32_768));
        for _ in 0..count {
            let (bhash, lang, imp_cnt) = (r.u64()?, r.u8()?, r.u16()? as usize);
            let mut imps = Vec::with_capacity(imp_cnt);
            for _ in 0..imp_cnt {
                imps.push(r.str()?);
            }
            map.insert((bhash, lang), imps);
        }
        Some(map)
    })
    .unwrap_or_default()
}

// -------------------------------------------------------------------------
// 3. Shared Incremental Check Cache (`check/<common_id>.ztchk`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct CheckCache {
    passed_stamps: HashMap<String, u64>,
    dirty_keys: HashSet<String>,
}

impl CheckCache {
    pub(crate) fn load(common_id: &str) -> Self {
        let passed_stamps = sub_cache_path_ro("check", common_id, "ztchk")
            .map_or_else(HashMap::new, |p| load_ztchk_map(&p));
        Self { passed_stamps, dirty_keys: HashSet::new() }
    }

    pub(crate) fn is_fresh_pass(&self, key: &str, content_stamp: u64) -> bool {
        self.passed_stamps.get(key).copied() == Some(content_stamp)
    }

    pub(crate) fn get_cached_value(&self, key: &str) -> Option<u64> {
        self.passed_stamps.get(key).copied()
    }

    pub(crate) fn record_pass(&mut self, key: String, content_stamp: u64) {
        self.dirty_keys.insert(key.clone());
        self.passed_stamps.insert(key, content_stamp);
    }

    pub(crate) fn save(&mut self, common_id: &str) {
        if self.dirty_keys.is_empty() {
            return;
        }
        with_locked_cache_rw("check", common_id, "ztchk", true, |p| {
            let mut merged = load_ztchk_map(p);
            let fresh = std::mem::take(&mut self.dirty_keys);
            for k in &fresh {
                if let Some(&st) = self.passed_stamps.get(k) {
                    merged.insert(k.clone(), st);
                }
            }
            if merged.len() > 8_192 {
                // This run's entries sort first, so the cap only ever evicts older ones before them.
                let mut items: Vec<(String, u64)> = merged.into_iter().collect();
                items.sort_unstable_by_key(|(k, st)| {
                    (!fresh.contains(k), fast_hash64(k.as_bytes()) ^ *st)
                });
                items.truncate(7_168);
                merged = items.into_iter().collect();
            }
            write_signed_blob(p, *b"ZTCHCK02", merged.len() * 48 + 8, |buf| {
                buf.extend_from_slice(&(merged.len() as u32).to_le_bytes());
                for (k, st) in &merged {
                    write_str(buf, k);
                    buf.extend_from_slice(&st.to_le_bytes());
                }
            });
            self.passed_stamps = merged;
        });
    }
}

fn load_ztchk_map(p: &Path) -> HashMap<String, u64> {
    with_verified_blob(p, *b"ZTCHCK02", |r| {
        let count = r.u32().filter(|&c| c <= 65_536)?;
        let mut map = HashMap::with_capacity((count as usize).min(8_192));
        for _ in 0..count {
            map.insert(r.str()?, r.u64()?);
        }
        Some(map)
    })
    .unwrap_or_default()
}

// -------------------------------------------------------------------------
// 4. Shared Co-Failure Matrix (`cofail/<common_id>.ztcofail`)
// -------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct CoFailureMatrix {
    by_file: HashMap<String, HashMap<String, u32>>,
    pending_deltas: HashMap<(String, String), u32>,
}

impl CoFailureMatrix {
    pub(crate) fn load(common_id: &str) -> Self {
        let by_file = sub_cache_path_ro("cofail", common_id, "ztcofail")
            .map_or_else(HashMap::new, |p| load_cofail_map(&p));
        Self { by_file, pending_deltas: HashMap::new() }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_file.is_empty()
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
            for ft in failed_targets.iter().filter(|ft| ft.as_str() != "*") {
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
        let slot =
            self.by_file.entry(cf.to_string()).or_default().entry(target.to_string()).or_insert(0);
        *slot = slot.saturating_add(1);
        let d = self.pending_deltas.entry((cf.to_string(), target.to_string())).or_insert(0);
        *d = d.saturating_add(1);
    }

    /// Zero-allocation target scoring across `changed_files`!
    pub(crate) fn score_target(&self, changed_files: &[String], target: &str) -> u32 {
        if self.by_file.is_empty() {
            return 0;
        }
        let mut s = 0u32;
        for cf in changed_files {
            if let Some(targets) = self.by_file.get(cf)
                && let Some(&w) = targets.get(target)
            {
                s = s.saturating_add(w);
            }
        }
        s
    }

    pub(crate) fn save(&mut self, common_id: &str) {
        if self.pending_deltas.is_empty() {
            return;
        }
        with_locked_cache_rw("cofail", common_id, "ztcofail", true, |p| {
            let mut merged = load_cofail_map(p);
            for ((cf, ft), d) in std::mem::take(&mut self.pending_deltas) {
                let e = merged.entry(cf).or_default().entry(ft).or_insert(0);
                *e = e.saturating_add(d);
            }
            let mut flat: Vec<(String, String, u32)> = merged
                .into_iter()
                .flat_map(|(cf, ts)| ts.into_iter().map(move |(ft, w)| (cf.clone(), ft, w)))
                .collect();
            if flat.len() > 4_096 {
                flat.sort_unstable_by_key(|a| std::cmp::Reverse(a.2));
                flat.truncate(3_584);
            }
            write_signed_blob(p, *b"ZTCOFL02", flat.len() * 64 + 8, |buf| {
                buf.extend_from_slice(&(flat.len() as u32).to_le_bytes());
                for (cf, ft, w) in &flat {
                    write_str(buf, cf);
                    write_str(buf, ft);
                    buf.extend_from_slice(&w.to_le_bytes());
                }
            });
            self.by_file.clear();
            for (cf, ft, w) in flat {
                self.by_file.entry(cf).or_default().insert(ft, w);
            }
        });
    }
}

fn load_cofail_map(p: &Path) -> HashMap<String, HashMap<String, u32>> {
    with_verified_blob(p, *b"ZTCOFL02", |r| {
        let count = r.u32().filter(|&c| c <= 16_384)?;
        let mut by_file: HashMap<String, HashMap<String, u32>> = HashMap::new();
        for _ in 0..count {
            let (cf, ft, w) = (r.str()?, r.str()?, r.u32()?);
            by_file.entry(cf).or_default().insert(ft, w);
        }
        Some(by_file)
    })
    .unwrap_or_default()
}

// -------------------------------------------------------------------------
// 5. Worktree-Local Last-Failed State (`state/<worktree_id>.ztfail`)
// -------------------------------------------------------------------------

/// Failed tests of one runner. A polyglot repository keeps one entry per language, so a passing
/// `pytest` run never forgets a failing `cargo test`.
pub(crate) struct LastFailedState {
    pub runner_tag: String,
    pub targets: Vec<String>,
}

/// Runners that replace each other for one language share an entry (`cargo test` and `nextest`).
pub(crate) fn runner_ecosystem(runner_tag: &str) -> &str {
    match runner_tag {
        "pytest" | "unittest" => "python",
        "vitest" | "jest" => "js",
        t if t.starts_with("cargo") => "rust",
        t => t,
    }
}

pub(crate) fn load_last_failed(worktree_id: &str) -> Vec<LastFailedState> {
    sub_cache_path_ro("state", worktree_id, "ztfail")
        .map_or_else(Vec::new, |p| load_ztfail_entries(&p))
}

fn load_ztfail_entries(p: &Path) -> Vec<LastFailedState> {
    with_verified_blob(p, *b"ZTFAIL02", |r| {
        let mut entries = Vec::new();
        for _ in 0..r.u8()? {
            let runner_tag = r.str()?;
            let count = r.u32().filter(|&c| c <= 16_384)? as usize;
            let mut targets = Vec::with_capacity(count);
            for _ in 0..count {
                targets.push(r.str()?);
            }
            entries.push(LastFailedState { runner_tag, targets });
        }
        Some(entries)
    })
    .unwrap_or_default()
}

/// Replaces the entry of `runner_tag`'s language; empty `targets` clears it.
pub(crate) fn save_last_failed(worktree_id: &str, runner_tag: &str, targets: &[String]) {
    if targets.is_empty() {
        let Some(ro_p) = sub_cache_path_ro("state", worktree_id, "ztfail") else { return };
        if !ro_p.exists() {
            return;
        }
    }
    with_locked_cache_rw("state", worktree_id, "ztfail", true, |p| {
        let mut entries = load_ztfail_entries(p);
        entries.retain(|e| runner_ecosystem(&e.runner_tag) != runner_ecosystem(runner_tag));
        if !targets.is_empty() {
            let (runner_tag, targets) = (runner_tag.to_string(), targets.to_vec());
            entries.push(LastFailedState { runner_tag, targets });
        }
        if entries.is_empty() {
            let _ = fs::remove_file(p);
            return;
        }
        entries.drain(..entries.len().saturating_sub(usize::from(u8::MAX)));
        write_signed_blob(p, *b"ZTFAIL02", targets.len() * 32 + 32, |buf| {
            buf.push(entries.len() as u8);
            for e in &entries {
                write_str(buf, &e.runner_tag);
                buf.extend_from_slice(&(e.targets.len() as u32).to_le_bytes());
                for t in &e.targets {
                    write_str(buf, t);
                }
            }
        });
    });
}

// -------------------------------------------------------------------------
// Verified Binary Codec + Cache Inspection / GC / Clear
// -------------------------------------------------------------------------

#[inline]
fn sub_cache_path_ro(subdir: &str, id: &str, ext: &str) -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join(subdir).join(format!("{id}.{ext}")))
}

fn with_locked_cache_rw(
    subdir: &str,
    id: &str,
    ext: &str,
    bounded_wait: bool,
    f: impl FnOnce(&Path),
) {
    let Some(v1) = cache_v1_dir_ref() else { return };
    let dir = v1.join(subdir);
    if ensure_private_dir_cached(&dir).is_err() {
        return;
    }
    let p = dir.join(format!("{id}.{ext}"));
    let lp = dir.join(format!("{id}.{ext}.lock"));
    let Ok(lock) = open_private_rw(&lp, false) else { return };
    let max_wait = Duration::from_millis(if bounded_wait { 2_000 } else { 50 });
    if try_lock_bounded(&lock, max_wait) {
        f(&p);
    }
}

struct BlobReader<'a> {
    buf: &'a [u8],
    cur: usize,
}

impl<'a> BlobReader<'a> {
    #[inline]
    fn u8(&mut self) -> Option<u8> {
        let v = *self.buf.get(self.cur)?;
        self.cur += 1;
        Some(v)
    }
    #[inline]
    fn u16(&mut self) -> Option<u16> {
        let v = u16::from_le_bytes(self.buf.get(self.cur..self.cur + 2)?.try_into().ok()?);
        self.cur += 2;
        Some(v)
    }
    #[inline]
    fn u32(&mut self) -> Option<u32> {
        let v = u32::from_le_bytes(self.buf.get(self.cur..self.cur + 4)?.try_into().ok()?);
        self.cur += 4;
        Some(v)
    }
    #[inline]
    fn u64(&mut self) -> Option<u64> {
        let v = u64::from_le_bytes(self.buf.get(self.cur..self.cur + 8)?.try_into().ok()?);
        self.cur += 8;
        Some(v)
    }
    #[inline]
    fn str(&mut self) -> Option<String> {
        let len = self.u16()? as usize;
        let s = std::str::from_utf8(self.buf.get(self.cur..self.cur + len)?).ok()?.to_string();
        self.cur += len;
        Some(s)
    }
}

/// Single-buffer authenticated writer (`[8B tag | 8B magic | 1B version | body]`, zero extra copy!).
fn write_signed_blob(
    path: &Path,
    magic: [u8; 8],
    cap_hint: usize,
    encode: impl FnOnce(&mut Vec<u8>),
) {
    let mut full = Vec::with_capacity(17 + cap_hint);
    full.extend_from_slice(&[0u8; 8]);
    full.extend_from_slice(&magic);
    full.push(FORMAT_VERSION);
    encode(&mut full);
    let Some(tag) = sign_domain_body(&magic, &full[8..]) else { return };
    full[..8].copy_from_slice(&tag);
    let _ = atomic_write_private(path, "ztc", &full);
}

/// Zero-copy authenticated reader (`0` second buffer copy after `read_to_end`!).
fn with_verified_blob<R>(
    path: &Path,
    expected_magic: [u8; 8],
    decode: impl FnOnce(&mut BlobReader<'_>) -> Option<R>,
) -> Option<R> {
    use std::io::Read as _;
    let (mut f, m) = open_private_ro_meta(path)?;
    let len = m.len();
    if !(17..=64 * 1024 * 1024).contains(&len) {
        return None;
    }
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
    let mut reader = BlobReader { buf: &payload[9..], cur: 0 };
    decode(&mut reader)
}

#[inline]
fn write_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let mut len = b.len().min(u16::MAX as usize);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    buf.extend_from_slice(&(len as u16).to_le_bytes());
    buf.extend_from_slice(&b[..len]);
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

#[inline]
fn is_lock_sidecar(nb: &[u8]) -> bool {
    nb.ends_with(b".lock") || nb.ends_with(b".want") || nb.ends_with(b".gate")
}

#[cold]
pub(crate) fn inspect_cache() -> Option<CacheSummary> {
    let root = cache_v1_dir_ref()?.to_path_buf();
    let runs = runs_dir_ref()?;
    let count_dir = |d: &Path| -> (usize, u64) {
        let Ok(rd) = fs::read_dir(d) else { return (0, 0) };
        let (mut c, mut b) = (0usize, 0u64);
        for ent in rd.flatten() {
            if is_lock_sidecar(ent.file_name().as_encoded_bytes()) {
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
    let (_, sfb) = count_dir(&root.join("singleflight"));
    let (rc, rb) = {
        let (mut c, mut b) = (0usize, 0u64);
        if let Ok(rd) = fs::read_dir(runs) {
            for ent in rd.flatten() {
                let fname = ent.file_name();
                let nb = fname.as_encoded_bytes();
                if is_lock_sidecar(nb) {
                    continue;
                }
                if let Ok(m) = ent.metadata()
                    && m.is_file()
                {
                    b += m.len();
                    if nb.ends_with(b".log") {
                        c += 1;
                    }
                }
            }
        }
        (c, b)
    };
    Some(CacheSummary {
        root,
        index_files: ic,
        check_files: cc,
        cofail_files: fc,
        state_files: sc,
        run_logs: rc,
        total_bytes: ib + cb + fb + sb + sfb + rb,
    })
}

fn expected_signed_blob_magic(nb: &[u8]) -> Option<[u8; 8]> {
    if nb.ends_with(b".ztstat") {
        Some(*b"ZTSTAT02")
    } else if nb.ends_with(b".ztidx") {
        Some(*b"ZTINDX02")
    } else if nb.ends_with(b".ztchk") {
        Some(*b"ZTCHCK02")
    } else if nb.ends_with(b".ztcofail") {
        Some(*b"ZTCOFL02")
    } else if nb.ends_with(b".ztfail") {
        Some(*b"ZTFAIL02")
    } else {
        None
    }
}

#[cold]
pub(crate) fn enforce_runs_gc_bridge() -> (usize, u64) {
    const BLOB_STALE_SECS: u64 = 14 * 86_400;
    let (mut removed, mut bytes) =
        runs_dir_ref().map_or((0, 0), crate::distill::enforce_runs_ring_budget);
    if let Some(root) = cache_v1_dir_ref() {
        let now = std::time::SystemTime::now();
        for (sub, lock_ttl_secs) in [
            ("singleflight", 3_600u64),
            ("index", 86_400),
            ("check", 86_400),
            ("cofail", 86_400),
            ("state", 86_400),
        ] {
            let Ok(rd) = fs::read_dir(root.join(sub)) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                let fname = ent.file_name();
                let nb = fname.as_encoded_bytes();
                if nb.starts_with(b".") {
                    continue;
                }
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if !m.file_type().is_file() {
                    continue;
                }
                let age = now
                    .duration_since(m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH))
                    .unwrap_or_default();
                let is_flight_or_tmp =
                    nb.ends_with(b".flight") || crate::sys::contains_subslice(nb, b".tmp.");
                let is_lock_or_want = nb.ends_with(b".lock") || nb.ends_with(b".want");
                if is_flight_or_tmp && age > std::time::Duration::from_secs(300) {
                    if fs::remove_file(&p).is_ok() {
                        removed += 1;
                        bytes += m.len();
                    }
                } else if is_lock_or_want
                    && age > std::time::Duration::from_secs(lock_ttl_secs)
                    && let Ok(lf) = crate::sys::open_private_rw(&p, false)
                    && lf.try_lock().is_ok()
                    && fs::remove_file(&p).is_ok()
                {
                    removed += 1;
                    bytes += m.len();
                } else if let Some(magic) = expected_signed_blob_magic(nb) {
                    let expired = age > std::time::Duration::from_secs(BLOB_STALE_SECS);
                    let invalid = with_verified_blob(&p, magic, |_| Some(())).is_none();
                    if expired || invalid {
                        let mut lock_os = p.as_os_str().to_os_string();
                        lock_os.push(".lock");
                        let lock_p = PathBuf::from(lock_os);
                        let can_remove = if lock_p.exists() {
                            crate::sys::open_private_rw(&lock_p, false)
                                .is_ok_and(|lf| lf.try_lock().is_ok())
                        } else {
                            true
                        };
                        if can_remove && fs::remove_file(&p).is_ok() {
                            removed += 1;
                            bytes += m.len();
                            let _ = fs::remove_file(&lock_p);
                        }
                    }
                }
            }
        }
        if let Ok(rd) = fs::read_dir(root) {
            for ent in rd.flatten() {
                let p = ent.path();
                let fname = ent.file_name();
                let nb = fname.as_encoded_bytes();
                let is_orphan_root_blob = expected_signed_blob_magic(nb).is_some()
                    || nb
                        .strip_suffix(b".lock")
                        .is_some_and(|stem| expected_signed_blob_magic(stem).is_some());
                if is_orphan_root_blob
                    && let Ok(m) = fs::symlink_metadata(&p)
                    && m.file_type().is_file()
                    && fs::remove_file(&p).is_ok()
                {
                    removed += 1;
                    bytes += m.len();
                }
            }
        }
    }
    (removed, bytes)
}

#[cold]
pub(crate) fn clear_all_caches() -> (usize, u64) {
    let (mut files, mut bytes) = (0usize, 0u64);
    let mut dirs = Vec::new();
    if let Some(root) = cache_v1_dir_ref() {
        for sub in ["index", "check", "cofail", "state", "singleflight"] {
            dirs.push(root.join(sub));
        }
        if let Ok(rd) = fs::read_dir(root) {
            for ent in rd.flatten() {
                let nb = ent.file_name();
                let nb = nb.as_encoded_bytes();
                if expected_signed_blob_magic(nb).is_none() {
                    continue;
                }
                let p = ent.path();
                if fs::symlink_metadata(&p).is_ok_and(|m| {
                    let sz = m.len();
                    m.file_type().is_file() && fs::remove_file(&p).inspect(|_| bytes += sz).is_ok()
                }) {
                    files += 1;
                }
            }
        }
    }
    if let Some(runs) = runs_dir_ref() {
        dirs.push(runs.to_path_buf());
    }
    for d in dirs {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for ent in rd.flatten() {
            if is_lock_sidecar(ent.file_name().as_encoded_bytes()) {
                continue;
            }
            let p = ent.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| {
                let sz = m.len();
                m.file_type().is_file() && fs::remove_file(&p).inspect(|_| bytes += sz).is_ok()
            }) {
                files += 1;
            }
        }
    }
    (files, bytes)
}
