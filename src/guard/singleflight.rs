//! Swarm singleflight execution coalescer (V3 — zero-spin kernel `flock`, whole-worktree stamps checked
//! by leader and follower, Windows/macOS/Linux lock-identity verification, and a session/IDE-invariant
//! 128-bit command identity).

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use crate::{
    auth::{
        CommutativeHash128, fast_hash64_seeded, fast_hash128, sign_domain_body, verify_domain_body,
    },
    cache::WorkspaceIdentity,
    guard::{
        orphan::{received_signal, stdout_pipe_reader_closed},
        slots::RIGHT_SIZED_THREAD_ENVS,
    },
    sys::{
        atomic_write_private, cache_v1_dir_ref, ensure_private_dir_cached, monotonic_nanos,
        open_private_ro_meta, open_private_rw, same_handle_and_path,
    },
};

const MAGIC: &[u8; 8] = b"ZTFLGHT3";
const MAX_COALESCED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_FLIGHT_DIR_BYTES: u64 = 256 * 1024 * 1024;
const FRESH_REUSE_WINDOW_NS: u64 = 5_000_000;
const MAX_WAIT_SECS: u64 = 600;
const MAX_STAMP_FILES: usize = 8_192;

pub(crate) struct CoalescedResult {
    pub exit_code: i32,
    pub output: Vec<u8>,
    pub run_id: Option<String>,
    pub failed_targets: Vec<String>,
    pub leader_duration_ms: u64,
}

pub(crate) enum SingleflightAcquire {
    Leader(SingleflightLeader),
    Coalesced(CoalescedResult),
    Aborted(i32),
}

pub(crate) struct SingleflightLeader {
    lock_file: Option<File>,
    want_path: Option<PathBuf>,
    flight_path: Option<PathBuf>,
    cwd: Option<PathBuf>,
    started_mono: u64,
    pre_stamp: Option<u64>,
}

impl SingleflightLeader {
    pub(crate) fn passthrough() -> Self {
        Self {
            lock_file: None,
            want_path: None,
            flight_path: None,
            cwd: None,
            started_mono: 0,
            pre_stamp: None,
        }
    }

    pub(crate) fn finish(
        mut self,
        exit_code: i32,
        output: &[u8],
        run_id: Option<&str>,
        failed_targets: &[String],
        aborted: bool,
    ) {
        if !aborted
            && output.len() <= MAX_COALESCED_OUTPUT_BYTES
            && let (Some(fp), Some(pre)) = (self.flight_path.as_ref(), self.pre_stamp)
        {
            let followers_waiting = self
                .want_path
                .as_deref()
                .filter(|wp| fs::symlink_metadata(wp).is_ok())
                .and_then(|wp| open_private_rw(wp, false).ok())
                .is_some_and(|wf| wf.try_lock().is_err());

            // Only re-walk the worktree and write a signed `.flight` file when a concurrent
            // follower is actively waiting on `want_path`! On 99.9% of uncontested runs,
            // skipping the post-run walk + disk write cuts wrapper CPU overhead in half.
            if followers_waiting && compute_worktree_stamp(self.cwd.as_deref()) == Some(pre) {
                write_signed_flight(
                    fp,
                    self.started_mono,
                    pre,
                    exit_code,
                    output,
                    run_id,
                    failed_targets,
                );
            }
        }
        self.lock_file = None;
    }
}

fn try_lock_live_path(path: &Path) -> Option<File> {
    for _ in 0..2 {
        let f = open_private_rw(path, false).ok()?;
        if f.try_lock().is_err() {
            return None;
        }
        if same_handle_and_path(&f, path) {
            let _ = f.set_modified(SystemTime::now());
            return Some(f);
        }
    }
    None
}

fn lock_shared_live_path(path: &Path) -> Option<File> {
    for _ in 0..2 {
        let f = open_private_rw(path, false).ok()?;
        if f.lock_shared().is_err() {
            return None;
        }
        if same_handle_and_path(&f, path) {
            return Some(f);
        }
    }
    None
}

pub(crate) fn acquire_singleflight(
    bin: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
) -> SingleflightAcquire {
    let Some(sf_dir) = cache_v1_dir_ref().map(|d| d.join("singleflight")) else {
        return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
    };
    if ensure_private_dir_cached(&sf_dir).is_err() {
        return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
    }

    let eff_cwd_buf;
    let eff_cwd = match cwd {
        Some(c) => Some(c),
        None => {
            eff_cwd_buf = env::current_dir().ok();
            eff_cwd_buf.as_deref()
        }
    };

    let (k_lo, k_hi) = hash_command_identity(bin, args, eff_cwd);
    let key_hex = format!("{k_hi:016x}{k_lo:016x}");
    let lock_path = sf_dir.join(format!("cmd_{key_hex}.lock"));
    let want_path = sf_dir.join(format!("cmd_{key_hex}.want"));
    let flight_path = sf_dir.join(format!("cmd_{key_hex}.flight"));

    maybe_prune_stale_flights(&sf_dir);
    let arrival_mono = monotonic_nanos();

    if let Some(lock_file) = try_lock_live_path(&lock_path) {
        let Some(pre_stamp) = compute_worktree_stamp(eff_cwd) else {
            return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
        };
        if peek_flight_possibly_fresh(&flight_path)
            && let Some(hit) = read_fresh_flight(&flight_path, arrival_mono, pre_stamp)
        {
            crate::stats::record_singleflight_follower(hit.leader_duration_ms);
            return SingleflightAcquire::Coalesced(hit);
        }
        return SingleflightAcquire::Leader(SingleflightLeader {
            lock_file: Some(lock_file),
            want_path: Some(want_path),
            flight_path: Some(flight_path),
            cwd: eff_cwd.map(Path::to_path_buf),
            started_mono: monotonic_nanos(),
            pre_stamp: Some(pre_stamp),
        });
    }

    let wait_started = Instant::now();
    let overall_deadline = wait_started + Duration::from_secs(MAX_WAIT_SECS);
    for _round in 0..3 {
        let rem = overall_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let want_guard = lock_shared_live_path(&want_path);
        match wait_for_leader_release(&lock_path, rem) {
            WaitOutcome::Aborted(code) => return SingleflightAcquire::Aborted(code),
            WaitOutcome::TimedOut => {
                return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
            }
            WaitOutcome::Released => {}
        }
        drop(want_guard);

        // Stamped after the wait: the result counts only if it was measured on the tree as it is now.
        let Some(my_stamp) = compute_worktree_stamp(eff_cwd) else {
            return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
        };
        if let Some(hit) = read_fresh_flight(&flight_path, arrival_mono, my_stamp) {
            let saved_ms = hit.leader_duration_ms.max(wait_started.elapsed().as_millis() as u64);
            crate::stats::record_singleflight_follower(saved_ms);
            return SingleflightAcquire::Coalesced(hit);
        }

        if let Some(lock_file) = try_lock_live_path(&lock_path) {
            return SingleflightAcquire::Leader(SingleflightLeader {
                lock_file: Some(lock_file),
                want_path: Some(want_path),
                flight_path: Some(flight_path),
                cwd: eff_cwd.map(Path::to_path_buf),
                started_mono: monotonic_nanos(),
                pre_stamp: Some(my_stamp),
            });
        }
    }

    SingleflightAcquire::Leader(SingleflightLeader::passthrough())
}

enum WaitOutcome {
    Released,
    TimedOut,
    Aborted(i32),
}

#[cfg(unix)]
fn wait_for_leader_release(lock_path: &Path, max_wait: Duration) -> WaitOutcome {
    let Ok(wait_file) = open_private_rw(lock_path, false) else {
        return WaitOutcome::TimedOut;
    };
    if wait_file.try_lock_shared().is_ok() {
        let _ = wait_file.unlock();
        return WaitOutcome::Released;
    }

    let mut pipe_fds = [-1i32; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) != 0 } {
        return poll_wait_for_leader(wait_file, max_wait);
    }
    let (rd_fd, wr_fd) = (pipe_fds[0], pipe_fds[1]);
    unsafe {
        let _ = libc::fcntl(rd_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(wr_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let fallback_file = wait_file.try_clone().ok();
    let waiter_handle =
        match std::thread::Builder::new().name("zt-sf-wait".into()).spawn(move || {
            let _ = wait_file.lock_shared();
            let _ = wait_file.unlock();
            unsafe {
                let b = [1u8; 1];
                let _ = libc::write(wr_fd, b.as_ptr().cast(), 1);
                let _ = libc::close(wr_fd);
            }
        }) {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = libc::close(rd_fd);
                    let _ = libc::close(wr_fd);
                }
                return fallback_file
                    .map_or(WaitOutcome::TimedOut, |ff| poll_wait_for_leader(ff, max_wait));
            }
        };

    let deadline = Instant::now() + max_wait;
    let stdout_kind = crate::sys::stdout_pipe_or_socket_kind();
    let watch_stdout = stdout_kind >= 2;
    let outcome = loop {
        if let Some(sig) = received_signal() {
            break WaitOutcome::Aborted(128 + (sig & 0x7f));
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break WaitOutcome::TimedOut;
        }
        let mut fds = [
            libc::pollfd { fd: rd_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: if watch_stdout { libc::STDOUT_FILENO } else { -1 },
                events: crate::guard::orphan::stdout_poll_events(stdout_kind),
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, rem.as_millis().min(250) as i32) } > 0 {
            if (fds[0].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                break WaitOutcome::Released;
            }
            if watch_stdout
                && (fds[1].revents & (libc::POLLERR | libc::POLLNVAL | libc::POLLHUP)) != 0
            {
                break WaitOutcome::Aborted(141);
            }
        }
    };
    unsafe {
        let _ = libc::close(rd_fd);
    }
    if matches!(outcome, WaitOutcome::Released) {
        let _ = waiter_handle.join();
    }
    outcome
}

#[cfg(not(unix))]
fn wait_for_leader_release(lock_path: &Path, max_wait: Duration) -> WaitOutcome {
    open_private_rw(lock_path, false)
        .map_or(WaitOutcome::TimedOut, |wf| poll_wait_for_leader(wf, max_wait))
}

fn poll_wait_for_leader(wait_file: File, max_wait: Duration) -> WaitOutcome {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if let Some(sig) = received_signal() {
            return WaitOutcome::Aborted(128 + (sig & 0x7f));
        }
        if stdout_pipe_reader_closed() {
            return WaitOutcome::Aborted(141);
        }
        if wait_file.try_lock_shared().is_ok() {
            let _ = wait_file.unlock();
            return WaitOutcome::Released;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    WaitOutcome::TimedOut
}

fn hash_command_identity(bin: &Path, args: &[OsString], cwd: Option<&Path>) -> (u64, u64) {
    let canon_cwd_buf;
    let canon_cwd = match cwd {
        Some(c) => {
            #[cfg(target_os = "linux")]
            {
                canon_cwd_buf = if c.is_absolute()
                    && fs::symlink_metadata(c).is_ok_and(|m| !m.file_type().is_symlink())
                {
                    None
                } else {
                    fs::canonicalize(c).ok()
                };
            }
            #[cfg(not(target_os = "linux"))]
            {
                canon_cwd_buf = fs::canonicalize(c).map(crate::sys::strip_windows_verbatim).ok();
            }
            canon_cwd_buf.as_deref().unwrap_or(c)
        }
        None => Path::new(""),
    };

    let mut base = Vec::with_capacity(512);
    base.extend_from_slice(&crate::cache::path_hash64(bin).to_le_bytes());
    base.extend_from_slice(&crate::cache::path_hash64(canon_cwd).to_le_bytes());
    for a in args {
        let ab = a.as_encoded_bytes();
        base.extend_from_slice(&(ab.len() as u32).to_le_bytes());
        base.extend_from_slice(ab);
    }

    let slot_injected = env::var("ZTEST_SLOT_INJECTED").unwrap_or_default();
    let mut env_acc = CommutativeHash128::default();
    #[cfg(windows)]
    let mut win_upper_buf = Vec::with_capacity(64);
    for (k, v) in env::vars_os() {
        let raw_kb = k.as_encoded_bytes();
        #[cfg(windows)]
        let kb: &[u8] = {
            win_upper_buf.clear();
            win_upper_buf.extend(raw_kb.iter().map(u8::to_ascii_uppercase));
            &win_upper_buf
        };
        #[cfg(not(windows))]
        let kb: &[u8] = raw_kb;

        if !is_ephemeral_agent_or_tty_env(kb, &slot_injected) {
            env_acc.insert_kv(kb, v.as_encoded_bytes());
        }
    }
    let env_h = env_acc.finish(0x5346_454e_5633_0001);
    base.extend_from_slice(&env_h.to_le_bytes());
    let h128 = fast_hash128(&base);
    (h128 as u64, (h128 >> 64) as u64)
}

const EPHEMERAL_EXACT: &[&[u8]] = &[
    b"_",
    b"PWD",
    b"OLDPWD",
    b"SHLVL",
    b"TERM",
    b"COLORTERM",
    b"TERM_PROGRAM",
    b"TERM_PROGRAM_VERSION",
    b"TERM_SESSION_ID",
    b"TERMINFO",
    b"TMUX",
    b"TMUX_PANE",
    b"STY",
    b"WINDOW",
    b"WINDOWID",
    b"DISPLAY",
    b"WAYLAND_DISPLAY",
    b"GPG_TTY",
    b"LS_COLORS",
    b"INVOCATION_ID",
    b"JOURNAL_STREAM",
    b"SYSTEMD_EXEC_PID",
    b"RANDOM",
    b"SRANDOM",
    b"SECONDS",
    b"EPOCHSECONDS",
    b"EPOCHREALTIME",
    b"HISTFILE",
    b"HISTSIZE",
    b"SHELL_SESSION_ID",
    b"WT_SESSION",
    b"WT_PROFILE_ID",
    b"SESSIONNAME",
    b"CLIENTNAME",
    b"SECURITYSESSIONID",
    b"__CFBUNDLEIDENTIFIER",
    b"__CFBundleIdentifier",
    b"TMPDIR",
    b"TEMP",
    b"TMP",
    b"TEMPDIR",
    b"CLAUDECODE",
    b"NUM_JOBS",
    b"CMAKE_BUILD_PARALLEL_LEVEL",
    b"MAKEFLAGS",
    b"MFLAGS",
    b"CARGO_MAKEFLAGS",
    b"MAKELEVEL",
    b"MAKE_TERMOUT",
    b"MAKE_TERMERR",
    b"COLUMNS",
    b"LINES",
];

const EPHEMERAL_PREFIXES: &[&[u8]] = &[
    b"ZTEST_",
    b"CANVAS_",
    b"CURSOR_",
    b"__CURSOR_",
    b"CLAUDE_",
    b"CODEX_",
    b"GROK_",
    b"GROKBOX_",
    b"MOLTEN_GLASS_",
    b"AGENT_",
    b"RAPTOR_",
    b"GEMINI_",
    b"ANTIGRAVITY_",
    b"AIDER_",
    b"WINDSURF_",
    b"ZED_",
    b"OPENCODE_",
    b"VSCODE_",
    b"SSH_",
    b"XDG_SESSION_",
    b"XDG_VTNR",
    b"XDG_SEAT",
    b"XPC_",
    b"WEZTERM_",
    b"KITTY_",
    b"ALACRITTY_",
    b"ITERM_",
    b"KONSOLE_",
    b"GNOME_TERMINAL_",
    b"DBUS_SESSION_",
];

/// Settings that change what a test run does: serial or parallel tests, and sandbox limits.
const RESULT_AFFECTING_EXACT: &[&[u8]] =
    &[b"RUST_TEST_THREADS", b"NEXTEST_TEST_THREADS", b"PYTEST_XDIST_AUTO_NUM_WORKERS"];
const RESULT_AFFECTING_PREFIXES: &[&[u8]] = &[b"SANDBOX", b"CODEX_SANDBOX", b"CURSOR_SANDBOX"];

#[inline]
fn is_slot_injected_var(slot_injected: &str, kb: &[u8]) -> bool {
    !slot_injected.is_empty()
        && std::str::from_utf8(kb)
            .is_ok_and(|ks| slot_injected.split(',').any(|item| item.eq_ignore_ascii_case(ks)))
}

#[inline]
fn is_ephemeral_agent_or_tty_env(kb: &[u8], slot_injected: &str) -> bool {
    if RESULT_AFFECTING_PREFIXES.iter().any(|p| kb.starts_with(p)) {
        return false;
    }
    if RESULT_AFFECTING_EXACT.contains(&kb) {
        return is_slot_injected_var(slot_injected, kb);
    }
    RIGHT_SIZED_THREAD_ENVS.contains(&kb)
        || EPHEMERAL_EXACT.contains(&kb)
        || EPHEMERAL_PREFIXES.iter().any(|p| kb.starts_with(p))
}

#[inline]
fn peek_flight_possibly_fresh(path: &Path) -> bool {
    fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|mt| {
        SystemTime::now().duration_since(mt).unwrap_or_default() < Duration::from_secs(15)
    })
}

/// Tool state that is never source, wherever it appears.
const STAMP_SKIP_ALWAYS: &[&[u8]] = &[
    b"node_modules",
    b"__pycache__",
    b"vendor",
    b"_runtime",
    b"htmlcov",
    b"test-results",
    b"playwright-report",
];

/// Usually build output, but also plausible source folder names (`src/target`, `src/build`).
const STAMP_SKIP_DIRS: &[&[u8]] = &[b"target", b"dist", b"build", b"coverage", b"venv", b"out"];

#[inline]
fn looks_like_tagged_artifact_dir(name: &[u8]) -> bool {
    name.starts_with(b"target")
        || name.starts_with(b"build")
        || name.starts_with(b"cmake-build")
        || name.starts_with(b"venv")
        || name.ends_with(b"venv")
}

fn is_skipped_dir(parent_dir: &Path, ent: &fs::DirEntry, name: &[u8], at_root: bool) -> bool {
    // Skip all dot-directories (`.git`, `.venv*`, `.ruff_cache`, `.pytest_cache`, `.mypy_cache`,
    // `.tox`, `.nox`, `.next`, `.turbo`, `.cache`, etc.) in 1 byte check, keeping only `.cargo`
    // and `.config` which hold compiler/test configuration!
    if name.starts_with(b".") && name != b".cargo" && name != b".config" {
        return true;
    }
    if STAMP_SKIP_ALWAYS.contains(&name) {
        return true;
    }
    if STAMP_SKIP_DIRS.contains(&name) || looks_like_tagged_artifact_dir(name) {
        if at_root && STAMP_SKIP_DIRS.contains(&name) && name != b"out" {
            return true;
        }
        let p = ent.path();
        return p.join("CACHEDIR.TAG").exists()
            || p.join("pyvenv.cfg").exists()
            || (name == b"target"
                && (p.join(".rustc_info.json").exists()
                    || parent_dir.join("Cargo.toml").is_file()));
    }
    false
}

/// Hashes file metadata across the whole worktree, not just `cwd`: a test in one workspace crate
/// depends on its siblings.
fn compute_worktree_stamp(cwd: Option<&Path>) -> Option<u64> {
    let root = match WorkspaceIdentity::resolve(cwd) {
        Some(ws) => ws.worktree_root,
        None => cwd.map(Path::to_path_buf).or_else(|| env::current_dir().ok())?,
    };
    let mut stack = vec![(root, 0u64)];
    let mut at_root = true;
    let mut acc = CommutativeHash128::default();
    let mut file_count = 0usize;

    while let Some((dir, parent_hash)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for ent in rd {
            let Ok(ent) = ent else { continue };
            let name = ent.file_name();
            let nb = name.as_encoded_bytes();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                if is_skipped_dir(&dir, &ent, nb, at_root) {
                    continue;
                }
                stack.push((
                    ent.path(),
                    fast_hash64_seeded(nb, parent_hash ^ 0x4449_525f_5341_4c54),
                ));
            } else if ft.is_file() || ft.is_symlink() {
                let lmeta = match ent.metadata() {
                    Ok(m) => m,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(_) => return None,
                };
                file_count += 1;
                if file_count > MAX_STAMP_FILES {
                    return None;
                }
                let kind_tag = if ft.is_symlink() { 2u64 } else { 1u64 };
                #[cfg(unix)]
                let (t_a, t_b) = {
                    use std::os::unix::fs::MetadataExt;
                    let m_ns = (lmeta.mtime() as u64)
                        .wrapping_mul(1_000_000_000)
                        .wrapping_add(lmeta.mtime_nsec() as u64);
                    let c_ns = (lmeta.ctime() as u64)
                        .wrapping_mul(1_000_000_000)
                        .wrapping_add(lmeta.ctime_nsec() as u64);
                    (m_ns, c_ns ^ lmeta.ino())
                };
                #[cfg(not(unix))]
                let (t_a, t_b) = {
                    let ns = |r: io::Result<SystemTime>| {
                        r.ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map_or(0u64, |d| d.as_nanos() as u64)
                    };
                    use std::io;
                    (ns(lmeta.modified()), ns(lmeta.created()))
                };
                acc.insert_fs_entry(parent_hash, nb, kind_tag, lmeta.len(), t_a, t_b);
            }
        }
        at_root = false;
    }
    let h128 = acc.finish(0x5754_5354_414d_5033 ^ (file_count as u64));
    let (lo, hi) = (h128 as u64, (h128 >> 64) as u64);
    Some(fast_hash64_seeded(&hi.to_le_bytes(), lo))
}

fn write_signed_flight(
    path: &Path,
    started_mono: u64,
    worktree_stamp: u64,
    exit_code: i32,
    output: &[u8],
    run_id: Option<&str>,
    failed_targets: &[String],
) {
    let completed_mono = monotonic_nanos();
    let run_id_bytes = run_id.unwrap_or("").as_bytes();
    let mut full = Vec::with_capacity(72 + output.len());
    full.extend_from_slice(&[0u8; 8]);
    full.extend_from_slice(MAGIC);
    full.extend_from_slice(&started_mono.to_le_bytes());
    full.extend_from_slice(&completed_mono.to_le_bytes());
    full.extend_from_slice(&worktree_stamp.to_le_bytes());
    full.extend_from_slice(&exit_code.to_le_bytes());
    full.extend_from_slice(&(run_id_bytes.len() as u16).to_le_bytes());
    full.extend_from_slice(run_id_bytes);
    full.extend_from_slice(&(failed_targets.len() as u32).to_le_bytes());
    for t in failed_targets {
        let tb = t.as_bytes();
        let len = tb.len().min(u16::MAX as usize);
        full.extend_from_slice(&(len as u16).to_le_bytes());
        full.extend_from_slice(&tb[..len]);
    }
    full.extend_from_slice(&(output.len() as u32).to_le_bytes());
    full.extend_from_slice(output);

    let Some(tag) = sign_domain_body(MAGIC, &full[8..]) else { return };
    full[..8].copy_from_slice(&tag);
    let _ = atomic_write_private(path, "flt", &full);
}

fn read_fresh_flight(path: &Path, arrival_mono: u64, caller_stamp: u64) -> Option<CoalescedResult> {
    let (mut f, meta) = open_private_ro_meta(path)?;
    if !(46..=(MAX_COALESCED_OUTPUT_BYTES as u64 + 256 * 1024)).contains(&meta.len()) {
        return None;
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    f.read_to_end(&mut raw).ok()?;
    if raw.len() < 46 {
        return None;
    }
    let (tag_slice, payload) = raw.split_at(8);
    let tag: [u8; 8] = tag_slice.try_into().ok()?;
    if &payload[..8] != MAGIC || !verify_domain_body(MAGIC, payload, &tag) {
        return None;
    }

    let started = u64::from_le_bytes(payload[8..16].try_into().ok()?);
    let completed = u64::from_le_bytes(payload[16..24].try_into().ok()?);
    let leader_stamp = u64::from_le_bytes(payload[24..32].try_into().ok()?);
    let exit_code = i32::from_le_bytes(payload[32..36].try_into().ok()?);
    let now = monotonic_nanos();

    if completed < started || now < completed {
        return None;
    }
    let arrived_during_leader =
        arrival_mono <= completed && now.saturating_sub(completed) <= 10_000_000_000;
    let within_burst_window = now.saturating_sub(completed) <= FRESH_REUSE_WINDOW_NS;
    if (!arrived_during_leader && !within_burst_window) || caller_stamp != leader_stamp {
        return None;
    }

    let mut cur = 36usize;
    let rid_len = u16::from_le_bytes(payload.get(cur..cur + 2)?.try_into().ok()?) as usize;
    cur += 2;
    let rid_str = std::str::from_utf8(payload.get(cur..cur + rid_len)?).ok()?;
    let run_id = (!rid_str.is_empty()).then(|| rid_str.to_string());
    cur += rid_len;

    let ft_count = u32::from_le_bytes(payload.get(cur..cur + 4)?.try_into().ok()?) as usize;
    cur += 4;
    if ft_count > 16_384 {
        return None;
    }
    let mut failed_targets = Vec::with_capacity(ft_count.min(256));
    for _ in 0..ft_count {
        let tlen = u16::from_le_bytes(payload.get(cur..cur + 2)?.try_into().ok()?) as usize;
        cur += 2;
        failed_targets.push(std::str::from_utf8(payload.get(cur..cur + tlen)?).ok()?.to_string());
        cur += tlen;
    }

    let out_len = u32::from_le_bytes(payload.get(cur..cur + 4)?.try_into().ok()?) as usize;
    cur += 4;
    if out_len > MAX_COALESCED_OUTPUT_BYTES || cur + out_len != payload.len() {
        return None;
    }
    Some(CoalescedResult {
        exit_code,
        output: payload[cur..cur + out_len].to_vec(),
        run_id,
        failed_targets,
        leader_duration_ms: completed.saturating_sub(started) / 1_000_000,
    })
}

fn maybe_prune_stale_flights(dir: &Path) {
    let gc_gate = dir.join(".gc.gate");
    if fs::metadata(&gc_gate).and_then(|m| m.modified()).is_ok_and(|mt| {
        SystemTime::now().duration_since(mt).unwrap_or_default() < Duration::from_secs(60)
    }) {
        return;
    }
    let Ok(mut gate) = open_private_rw(&gc_gate, false) else { return };
    if gate.try_lock().is_err() {
        return;
    }
    let _ = std::io::Write::write_all(&mut gate, b"g");
    let _ = gate.set_len(1);

    let Ok(rd) = fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    let (mut kept_flights, mut total_flight_bytes) = (Vec::new(), 0u64);

    for ent in rd.flatten() {
        let p = ent.path();
        let fname = ent.file_name();
        let nb = fname.as_encoded_bytes();
        if nb.starts_with(b".") {
            continue;
        }
        let Ok(m) = ent.metadata() else { continue };
        if !m.is_file() {
            continue;
        }
        let mt = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let age = now.duration_since(mt).unwrap_or_default();
        if nb.ends_with(b".flight") || crate::sys::contains_subslice(nb, b".tmp.") {
            if age > Duration::from_secs(300) {
                let _ = fs::remove_file(&p);
            } else if nb.ends_with(b".flight") {
                total_flight_bytes = total_flight_bytes.saturating_add(m.len());
                kept_flights.push((mt, m.len(), p));
            }
        } else if (nb.ends_with(b".lock") || nb.ends_with(b".want"))
            && age > Duration::from_secs(3_600)
            && let Ok(lf) = open_private_rw(&p, false)
            && lf.try_lock().is_ok()
            && same_handle_and_path(&lf, &p)
        {
            let _ = fs::remove_file(&p);
        }
    }

    if total_flight_bytes > MAX_FLIGHT_DIR_BYTES {
        kept_flights.sort_unstable_by_key(|(mt, _, _)| *mt);
        for (_, sz, p) in kept_flights {
            if total_flight_bytes <= MAX_FLIGHT_DIR_BYTES {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total_flight_bytes = total_flight_bytes.saturating_sub(sz);
            }
        }
    }
}
