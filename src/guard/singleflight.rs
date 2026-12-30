//! Swarm singleflight execution coalescer (V3 — zero-spin kernel `flock`, zero-follower-walk,
//! Windows/macOS/Linux lock-identity verification, and session/IDE/thread-budget-invariant 128-bit identity).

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
    guard::{
        orphan::{received_signal, stdout_pipe_reader_closed},
        slots::RIGHT_SIZED_THREAD_ENVS,
    },
    sys::{
        atomic_write_private, cache_v1_dir_ref, ensure_private_dir_cached, monotonic_nanos,
        open_private_rw, same_handle_and_path,
    },
};

const MAGIC: &[u8; 8] = b"ZTFLGHT3";
const MAX_COALESCED_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_FLIGHT_DIR_BYTES: u64 = 256 * 1024 * 1024;
const FRESH_REUSE_WINDOW_NS: u64 = 5_000_000;
const MAX_WAIT_SECS: u64 = 600;
const MAX_STAMP_FILES: usize = 131_072;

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
                .and_then(|wp| open_private_rw(wp, false).ok())
                .is_some_and(|wf| wf.try_lock().is_err());

            let run_ns = monotonic_nanos().saturating_sub(self.started_mono);
            if (followers_waiting || run_ns <= 2_000_000_000)
                && compute_worktree_stamp(self.cwd.as_deref()) == Some(pre)
            {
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
    let Some(sf_dir) = singleflight_dir() else {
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
        let pre_stamp = compute_worktree_stamp(eff_cwd);
        if pre_stamp.is_none() {
            drop(lock_file);
            return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
        }
        if let Some(hit) = read_fresh_flight(&flight_path, arrival_mono, pre_stamp, true) {
            crate::stats::record_singleflight_follower(hit.leader_duration_ms);
            return SingleflightAcquire::Coalesced(hit);
        }
        return SingleflightAcquire::Leader(SingleflightLeader {
            lock_file: Some(lock_file),
            want_path: Some(want_path),
            flight_path: Some(flight_path),
            cwd: eff_cwd.map(Path::to_path_buf),
            started_mono: monotonic_nanos(),
            pre_stamp,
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

        if let Some(hit) = read_fresh_flight(&flight_path, arrival_mono, None, false) {
            let saved_ms = hit.leader_duration_ms.max(wait_started.elapsed().as_millis() as u64);
            crate::stats::record_singleflight_follower(saved_ms);
            return SingleflightAcquire::Coalesced(hit);
        }

        if let Some(lock_file) = try_lock_live_path(&lock_path) {
            let pre_stamp = compute_worktree_stamp(eff_cwd);
            if pre_stamp.is_none() {
                drop(lock_file);
                return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
            }
            return SingleflightAcquire::Leader(SingleflightLeader {
                lock_file: Some(lock_file),
                want_path: Some(want_path),
                flight_path: Some(flight_path),
                cwd: eff_cwd.map(Path::to_path_buf),
                started_mono: monotonic_nanos(),
                pre_stamp,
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
    let pipe_ok = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) == 0 };
    if !pipe_ok {
        return fallback_wait_for_leader(wait_file, max_wait);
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
                return match fallback_file {
                    Some(ff) => fallback_wait_for_leader(ff, max_wait),
                    None => WaitOutcome::TimedOut,
                };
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
        let poll_ms = rem.as_millis().min(250) as i32;
        let mut fds = [
            libc::pollfd { fd: rd_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: if watch_stdout { libc::STDOUT_FILENO } else { -1 },
                events: crate::guard::orphan::stdout_poll_events(stdout_kind),
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_ms) };
        if rc > 0 {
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

#[cfg(unix)]
fn fallback_wait_for_leader(wait_file: File, max_wait: Duration) -> WaitOutcome {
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

#[cfg(not(unix))]
fn wait_for_leader_release(lock_path: &Path, max_wait: Duration) -> WaitOutcome {
    let Ok(wait_file) = open_private_rw(lock_path, false) else {
        return WaitOutcome::TimedOut;
    };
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

#[inline]
fn singleflight_dir() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("singleflight"))
}

fn hash_command_identity(bin: &Path, args: &[OsString], cwd: Option<&Path>) -> (u64, u64) {
    let canon_cwd_buf;
    let canon_cwd = match cwd {
        Some(c) => {
            // On Linux `env::current_dir()` is already canonical when not a symlink!
            #[cfg(target_os = "linux")]
            {
                canon_cwd_buf = if fs::symlink_metadata(c)
                    .is_ok_and(|m| !m.file_type().is_symlink())
                    && c.is_absolute()
                {
                    None
                } else {
                    fs::canonicalize(c).ok()
                };
            }
            #[cfg(not(target_os = "linux"))]
            {
                canon_cwd_buf = fs::canonicalize(c).ok();
            }
            canon_cwd_buf.as_deref().unwrap_or(c)
        }
        None => Path::new(""),
    };

    let mut base = Vec::with_capacity(512);
    base.extend_from_slice(bin.as_os_str().as_encoded_bytes());
    base.push(0);
    base.extend_from_slice(canon_cwd.as_os_str().as_encoded_bytes());
    base.push(0);
    for a in args {
        let ab = a.as_encoded_bytes();
        base.extend_from_slice(&(ab.len() as u32).to_le_bytes());
        base.extend_from_slice(ab);
    }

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

        if is_ephemeral_agent_or_tty_env(kb) {
            continue;
        }
        env_acc.insert_kv(kb, v.as_encoded_bytes());
    }
    let env_h = env_acc.finish(0x5346_454e_5633_0001);
    base.extend_from_slice(&env_h.to_le_bytes());
    let h128 = fast_hash128(&base);
    (h128 as u64, (h128 >> 64) as u64)
}

#[inline]
fn is_ephemeral_agent_or_tty_env(kb: &[u8]) -> bool {
    if RIGHT_SIZED_THREAD_ENVS.contains(&kb) {
        return true;
    }
    matches!(
        kb,
        b"_" | b"PWD"
            | b"OLDPWD"
            | b"SHLVL"
            | b"TERM"
            | b"COLORTERM"
            | b"TERM_PROGRAM"
            | b"TERM_PROGRAM_VERSION"
            | b"TERM_SESSION_ID"
            | b"TERMINFO"
            | b"TMUX"
            | b"TMUX_PANE"
            | b"STY"
            | b"WINDOW"
            | b"WINDOWID"
            | b"DISPLAY"
            | b"WAYLAND_DISPLAY"
            | b"GPG_TTY"
            | b"LS_COLORS"
            | b"INVOCATION_ID"
            | b"JOURNAL_STREAM"
            | b"SYSTEMD_EXEC_PID"
            | b"RANDOM"
            | b"SRANDOM"
            | b"SECONDS"
            | b"EPOCHSECONDS"
            | b"EPOCHREALTIME"
            | b"HISTFILE"
            | b"HISTSIZE"
            | b"SHELL_SESSION_ID"
            | b"WT_SESSION"
            | b"WT_PROFILE_ID"
            | b"SESSIONNAME"
            | b"CLIENTNAME"
            | b"SECURITYSESSIONID"
            | b"__CFBUNDLEIDENTIFIER"
            | b"__CFBundleIdentifier"
    ) || kb.starts_with(b"ZTEST_")
        || kb.starts_with(b"CANVAS_")
        || kb.starts_with(b"CURSOR_")
        || kb.starts_with(b"CLAUDE_")
        || kb.starts_with(b"CODEX_")
        || kb.starts_with(b"GROK_")
        || kb.starts_with(b"OPENCODE_")
        || kb.starts_with(b"VSCODE_")
        || kb.starts_with(b"SSH_")
        || kb.starts_with(b"XDG_SESSION_")
        || kb.starts_with(b"XDG_VTNR")
        || kb.starts_with(b"XDG_SEAT")
        || kb.starts_with(b"XPC_")
        || kb.starts_with(b"WEZTERM_")
        || kb.starts_with(b"KITTY_")
        || kb.starts_with(b"ALACRITTY_")
        || kb.starts_with(b"ITERM_")
        || kb.starts_with(b"KONSOLE_")
        || kb.starts_with(b"GNOME_TERMINAL_")
        || kb.starts_with(b"DBUS_SESSION_")
}

/// Fast allocation-light `(rel_path, size, mtime_ns, ctime_ns, symlink_flag)` commutative stamp!
/// Uses `DirEntry::file_type()` (`d_type`) first so subdirectories don't require extra `lstat`
/// syscalls, tolerates transient `ENOENT` swap-file deletions, and supports up to `131,072` files.
fn compute_worktree_stamp(cwd: Option<&Path>) -> Option<u64> {
    let root = match cwd {
        Some(p) => p.to_path_buf(),
        None => env::current_dir().ok()?,
    };
    let mut stack = vec![(root, 0u64)];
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
            if matches!(
                nb,
                b".git"
                    | b"target"
                    | b"node_modules"
                    | b".venv"
                    | b"venv"
                    | b"__pycache__"
                    | b".pytest_cache"
                    | b".mypy_cache"
                    | b".ruff_cache"
                    | b".next"
                    | b".turbo"
                    | b"dist"
                    | b"coverage"
            ) {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                let dh = fast_hash64_seeded(nb, parent_hash ^ 0x4449_525f_5341_4c54);
                stack.push((ent.path(), dh));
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
                    let mtime_ns = lmeta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0u64, |d| d.as_nanos() as u64);
                    let ctime_ns = lmeta
                        .created()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0u64, |d| d.as_nanos() as u64);
                    (mtime_ns, ctime_ns)
                };
                acc.insert_fs_entry(parent_hash, nb, kind_tag, lmeta.len(), t_a, t_b);
            }
        }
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
    let mut payload = Vec::with_capacity(64 + output.len());
    payload.extend_from_slice(MAGIC);
    payload.extend_from_slice(&started_mono.to_le_bytes());
    payload.extend_from_slice(&completed_mono.to_le_bytes());
    payload.extend_from_slice(&worktree_stamp.to_le_bytes());
    payload.extend_from_slice(&exit_code.to_le_bytes());
    payload.extend_from_slice(&(run_id_bytes.len() as u16).to_le_bytes());
    payload.extend_from_slice(run_id_bytes);
    payload.extend_from_slice(&(failed_targets.len() as u32).to_le_bytes());
    for t in failed_targets {
        let tb = t.as_bytes();
        let len = tb.len().min(u16::MAX as usize);
        payload.extend_from_slice(&(len as u16).to_le_bytes());
        payload.extend_from_slice(&tb[..len]);
    }
    payload.extend_from_slice(&(output.len() as u32).to_le_bytes());
    payload.extend_from_slice(output);

    let Some(tag) = sign_domain_body(MAGIC, &payload) else {
        return;
    };
    let mut full = Vec::with_capacity(8 + payload.len());
    full.extend_from_slice(&tag);
    full.extend_from_slice(&payload);
    let _ = atomic_write_private(path, "flt", &full);
}

fn read_fresh_flight(
    path: &Path,
    arrival_mono: u64,
    caller_stamp: Option<u64>,
    require_stamp_match: bool,
) -> Option<CoalescedResult> {
    let mut f = File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if meta.len() > (MAX_COALESCED_OUTPUT_BYTES as u64 + 256 * 1024) || meta.len() < 46 {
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
    let within_burst_window =
        require_stamp_match && now.saturating_sub(completed) <= FRESH_REUSE_WINDOW_NS;
    if !arrived_during_leader && !within_burst_window {
        return None;
    }
    if require_stamp_match && caller_stamp != Some(leader_stamp) {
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
        let ts = std::str::from_utf8(payload.get(cur..cur + tlen)?).ok()?;
        failed_targets.push(ts.to_string());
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

/// Time-gated GC (`<= 1` sweep per 60s across the entire swarm, enforcing a `256 MiB` aggregate
/// `.flight` cap and NEVER unlinking `.lock`/`.want` files held by live processes!).
fn maybe_prune_stale_flights(dir: &Path) {
    let gc_gate = dir.join(".gc.gate");
    if let Ok(m) = fs::metadata(&gc_gate)
        && let Ok(mt) = m.modified()
        && SystemTime::now().duration_since(mt).unwrap_or(Duration::ZERO) < Duration::from_secs(60)
    {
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
    let mut kept_flights: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_flight_bytes = 0u64;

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
            && age > Duration::from_secs(86_400)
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
