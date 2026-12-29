//! Herlihy-Wing linearizable singleflight storm coalescer (`ZTESTFL2`) across concurrent
//! non-TTY coding-agent hooks and subagent bursts.
//!
//! Coordinates on a single per-command exclusive lock with a demand-signaled `.want` file:
//! - Uncontended solo runs (99.9% of invocations) write **0 `.flight` bytes** to disk and never
//!   launch a second concurrent test runner in the same worktree.
//! - When 1+ sibling agents contend on the lock, they touch `.want` and wait on `lock_shared()`.
//!   When the single leader finishes on an unchanged working-tree stamp, it writes an authenticated
//!   `ZTESTFL2` payload (preserving `exit_code`, `run_id`, `failed_targets`, and `output`) so all
//!   followers coalesce onto **1** execution with zero port/DB self-collision.

use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    auth::{cache_secret, fnv1a_128, keyed_fast_hash64, siphash24_keyed},
    sys::{
        atomic_write_private, cache_v1_dir, contains_subslice, create_private_dir_all,
        has_stdio_tty, le_i32, le_u16, le_u32, le_u64, monotonic_nanos, open_private_ro_meta,
        open_private_rw, read_bounded_regular_file, stdout_is_pipe_or_socket,
    },
};

const MAGIC: &[u8; 8] = b"ZTESTFL2";
const MAX_FLIGHT_PAYLOAD: usize = 4 * 1024 * 1024;
const MAX_STAMP_ENTRIES: usize = 16_384;
const FLIGHT_MAX_AGE_SECS: u64 = 120;

pub(crate) struct CoalescedFlight {
    pub exit_code: i32,
    pub output: Vec<u8>,
    pub run_id: Option<String>,
    pub failed_targets: Vec<String>,
}

pub(crate) enum SingleflightAcquire {
    Coalesced(CoalescedFlight),
    #[cfg_attr(not(unix), allow(dead_code))]
    Aborted(i32),
    Leader(SingleflightLeader),
}

pub(crate) struct SingleflightLeader {
    active: Option<ActiveFlightLeader>,
}

struct ActiveFlightLeader {
    sf_dir: PathBuf,
    cmd_hex: String,
    want_path: PathBuf,
    cwd: PathBuf,
    pre_stamp: Option<u64>,
    started_mono: u64,
    lock_file: File,
}

impl SingleflightLeader {
    pub(crate) fn passthrough() -> Self {
        Self { active: None }
    }

    pub(crate) fn finish(
        self,
        exit_code: i32,
        output: &[u8],
        run_id: Option<&str>,
        failed_targets: &[String],
        reaped_orphan: bool,
    ) {
        let Some(b) = self.active else { return };
        let has_waiters = b.want_path.exists();
        let _ = fs::remove_file(&b.want_path);

        if has_waiters
            && !reaped_orphan
            && output.len() <= MAX_FLIGHT_PAYLOAD
            && let Some(pre) = b.pre_stamp
            && compute_worktree_stamp(&b.cwd) == Some(pre)
            && let Some(secret) = cache_secret()
        {
            let key = format!("{}_{pre:016x}", b.cmd_hex);
            let data_path = b.sf_dir.join(format!("{key}.flight"));
            let body = encode_flight_body(output, run_id, failed_targets);
            if body.len() <= MAX_FLIGHT_PAYLOAD + 65_536 {
                let completed_mono = monotonic_nanos().max(b.started_mono);
                let mut hdr = [0u8; 32];
                hdr[0..8].copy_from_slice(MAGIC);
                hdr[8..16].copy_from_slice(&b.started_mono.to_le_bytes());
                hdr[16..24].copy_from_slice(&completed_mono.to_le_bytes());
                hdr[24..28].copy_from_slice(&exit_code.to_le_bytes());
                hdr[28..32].copy_from_slice(&(body.len() as u32).to_le_bytes());
                let tag = flight_tag(&secret, &key, &hdr, &body);
                let mut payload = Vec::with_capacity(40 + body.len());
                payload.extend_from_slice(&hdr);
                payload.extend_from_slice(&tag.to_le_bytes());
                payload.extend_from_slice(&body);
                let _ = atomic_write_private(&data_path, "flight", &payload);
                if (completed_mono & 0x0700) == 0 || body.len() >= 131_072 {
                    prune_stale_flights(&b.sf_dir);
                }
            }
        }
        drop(b.lock_file);
    }
}

fn encode_flight_body(output: &[u8], run_id: Option<&str>, failed_targets: &[String]) -> Vec<u8> {
    let rid = run_id.unwrap_or("").as_bytes();
    let rid_len = rid.len().min(128);
    let ft_count = failed_targets.len().min(4096);
    let mut out = Vec::with_capacity(16 + output.len());
    out.push(rid_len as u8);
    out.extend_from_slice(&rid[..rid_len]);
    out.extend_from_slice(&(ft_count as u16).to_le_bytes());
    for t in failed_targets.iter().take(ft_count) {
        let tb = t.as_bytes();
        let tl = tb.len().min(u16::MAX as usize);
        out.extend_from_slice(&(tl as u16).to_le_bytes());
        out.extend_from_slice(&tb[..tl]);
    }
    out.extend_from_slice(&(output.len() as u32).to_le_bytes());
    out.extend_from_slice(output);
    out
}

fn decode_flight_body(body: &[u8]) -> Option<(Vec<u8>, Option<String>, Vec<String>)> {
    if body.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    let rid_len = body[pos] as usize;
    pos += 1;
    (pos + rid_len + 2 <= body.len()).then_some(())?;
    let rid = if rid_len == 0 {
        None
    } else {
        Some(std::str::from_utf8(&body[pos..pos + rid_len]).ok()?.to_string())
    };
    pos += rid_len;
    let ft_count = le_u16(body, pos) as usize;
    pos += 2;
    let mut targets = Vec::with_capacity(ft_count.min(256));
    for _ in 0..ft_count {
        (pos + 2 <= body.len()).then_some(())?;
        let tl = le_u16(body, pos) as usize;
        pos += 2;
        (pos + tl <= body.len()).then_some(())?;
        targets.push(std::str::from_utf8(&body[pos..pos + tl]).ok()?.to_string());
        pos += tl;
    }
    (pos + 4 <= body.len()).then_some(())?;
    let out_len = le_u32(body, pos) as usize;
    pos += 4;
    (pos + out_len == body.len()).then_some(())?;
    Some((body[pos..pos + out_len].to_vec(), rid, targets))
}

pub(crate) fn acquire_singleflight(
    bin: &Path,
    args: &[OsString],
    cwd_override: Option<&Path>,
) -> SingleflightAcquire {
    if !is_singleflight_eligible() {
        return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
    }
    let Some(sf_dir) = cache_v1_dir().map(|d| d.join("singleflight")) else {
        return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
    };
    let cwd = match cwd_override.map(Path::to_path_buf).or_else(|| env::current_dir().ok()) {
        Some(c) => c,
        None => return SingleflightAcquire::Leader(SingleflightLeader::passthrough()),
    };

    let cmd_hash = hash_command_identity(bin, args, &cwd);
    let cmd_hex = format!("{cmd_hash:032x}");
    let lock_path = sf_dir.join(format!("cmd_{}.lock", &cmd_hex[..16]));
    let want_path = sf_dir.join(format!("cmd_{}.want", &cmd_hex[..16]));

    let Ok(lock_file) = open_private_rw(&lock_path, false).or_else(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            create_private_dir_all(&sf_dir)?;
            open_private_rw(&lock_path, false)
        } else {
            Err(e)
        }
    }) else {
        return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
    };

    let arrival_mono = monotonic_nanos();
    let deadline = Instant::now() + Duration::from_secs(120);

    loop {
        #[cfg(unix)]
        {
            let sig = super::FORWARDED_SIGNAL.load(std::sync::atomic::Ordering::Relaxed);
            if sig != 0 {
                return SingleflightAcquire::Aborted(128 + sig);
            }
            if super::orphan::stdout_pipe_reader_closed() {
                return SingleflightAcquire::Aborted(143);
            }
        }

        if lock_file.try_lock().is_ok() {
            // Recompute working-tree stamp AFTER acquiring lock so promoted waiters never carry a stale stamp!
            let pre_stamp = compute_worktree_stamp(&cwd);
            if let Some(st) = pre_stamp {
                let key = format!("{cmd_hex}_{st:016x}");
                let data_path = sf_dir.join(format!("{key}.flight"));
                if let Some(hit) = read_overlapping_flight(&data_path, &key, arrival_mono) {
                    drop(lock_file);
                    crate::stats::record_singleflight_follower();
                    return SingleflightAcquire::Coalesced(hit);
                }
            }
            let _ = fs::remove_file(&want_path);
            let started_mono = monotonic_nanos();
            return SingleflightAcquire::Leader(SingleflightLeader {
                active: Some(ActiveFlightLeader {
                    sf_dir,
                    cmd_hex,
                    want_path,
                    cwd,
                    pre_stamp,
                    started_mono,
                    lock_file,
                }),
            });
        }

        // Signal the active leader that at least one sibling follower is waiting for `.flight`!
        let _ = open_private_rw(&want_path, false);

        let mut backoff_us = 250u64;
        while lock_file.try_lock_shared().is_err() {
            #[cfg(unix)]
            {
                let sig = super::FORWARDED_SIGNAL.load(std::sync::atomic::Ordering::Relaxed);
                if sig != 0 {
                    return SingleflightAcquire::Aborted(128 + sig);
                }
                if super::orphan::stdout_pipe_reader_closed() {
                    return SingleflightAcquire::Aborted(143);
                }
            }
            if Instant::now() >= deadline {
                return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
            }
            std::thread::sleep(Duration::from_micros(backoff_us));
            backoff_us = (backoff_us * 2).min(8_000);
        }
        let _ = lock_file.unlock();

        if let Some(st) = compute_worktree_stamp(&cwd) {
            let key = format!("{cmd_hex}_{st:016x}");
            let data_path = sf_dir.join(format!("{key}.flight"));
            if let Some(hit) = read_overlapping_flight(&data_path, &key, arrival_mono) {
                crate::stats::record_singleflight_follower();
                return SingleflightAcquire::Coalesced(hit);
            }
        }
        if Instant::now() >= deadline {
            return SingleflightAcquire::Leader(SingleflightLeader::passthrough());
        }
    }
}

fn is_singleflight_eligible() -> bool {
    env::var_os("ZTEST_NO_GUARD").is_none()
        && env::var_os("ZTEST_NO_SINGLEFLIGHT").is_none()
        && !has_stdio_tty()
        && stdout_is_pipe_or_socket()
}

fn read_overlapping_flight(
    data_path: &Path,
    key: &str,
    arrival_mono: u64,
) -> Option<CoalescedFlight> {
    let (mut file, meta) = open_private_ro_meta(data_path)?;
    // Enforce wall-clock mtime TTL so prior-boot `.flight` files off Linux can never collide on `CLOCK_MONOTONIC`!
    let age = SystemTime::now().duration_since(meta.modified().ok()?).ok()?;
    if age > Duration::from_secs(FLIGHT_MAX_AGE_SECS) {
        return None;
    }

    let mut hdr40 = [0u8; 40];
    file.read_exact(&mut hdr40).ok()?;
    (&hdr40[0..8] == MAGIC).then_some(())?;
    let hdr: [u8; 32] = hdr40[0..32].try_into().ok()?;
    let started_mono = le_u64(&hdr, 8);
    let completed_mono = le_u64(&hdr, 16);
    let now = monotonic_nanos();
    if completed_mono < started_mono || completed_mono < arrival_mono || completed_mono > now {
        return None;
    }
    let exit_code = le_i32(&hdr, 24);
    let body_len = le_u32(&hdr, 28) as usize;
    (body_len <= MAX_FLIGHT_PAYLOAD + 65_536).then_some(())?;
    let mut body = Vec::with_capacity(body_len);
    file.take((body_len + 1) as u64).read_to_end(&mut body).ok()?;
    (body.len() == body_len).then_some(())?;
    let secret = cache_secret()?;
    (flight_tag(&secret, key, &hdr, &body) == le_u64(&hdr40, 32)).then_some(())?;
    let (output, run_id, failed_targets) = decode_flight_body(&body)?;
    Some(CoalescedFlight { exit_code, output, run_id, failed_targets })
}

fn flight_tag(secret: &[u8; 32], key: &str, hdr: &[u8; 32], body: &[u8]) -> u64 {
    let mut msg = [0u8; 48];
    msg[0..32].copy_from_slice(hdr);
    msg[32..40].copy_from_slice(&keyed_fast_hash64(secret, key.as_bytes()).to_le_bytes());
    msg[40..48].copy_from_slice(&keyed_fast_hash64(secret, body).to_le_bytes());
    siphash24_keyed(secret, &msg)
}

fn boot_nonce() -> u64 {
    static BOOT: OnceLock<u64> = OnceLock::new();
    *BOOT.get_or_init(|| {
        #[cfg(target_os = "linux")]
        if let Ok(b) = fs::read("/proc/sys/kernel/random/boot_id") {
            return fnv1a_128(&b) as u64;
        }
        0
    })
}

/// Hashes `(bin, cwd, args, ALL non-plumbing environment variables)` so two callers with
/// different test/compiler/app environment variables NEVER coalesce onto the wrong result!
fn hash_command_identity(bin: &Path, args: &[OsString], cwd: &Path) -> u128 {
    let mut buf = Vec::with_capacity(1024);
    let push = |b: &mut Vec<u8>, s: &[u8]| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s);
    };
    push(&mut buf, bin.as_os_str().as_encoded_bytes());
    push(&mut buf, cwd.as_os_str().as_encoded_bytes());

    let mut envs: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
        .filter_map(|(k, v)| {
            let kb = k.as_encoded_bytes();
            let is_internal = matches!(
                kb,
                b"ZTEST_SEEN_BINS"
                    | b"ZTEST_BYPASS"
                    | b"ZTEST_RAW"
                    | b"ZTEST_REPORT_ROUTE_FILE"
                    | b"ZTEST_NO_STATS"
                    | b"SHLVL"
                    | b"_"
                    | b"OLDPWD"
            );
            (!is_internal).then(|| (kb.to_vec(), v.as_encoded_bytes().to_vec()))
        })
        .collect();
    envs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    buf.extend_from_slice(&(envs.len() as u32).to_le_bytes());
    for (k, v) in envs {
        push(&mut buf, &k);
        push(&mut buf, &v);
    }
    buf.extend_from_slice(&(args.len() as u32).to_le_bytes());
    for a in args {
        push(&mut buf, a.as_encoded_bytes());
    }
    fnv1a_128(&buf)
}

/// Computes a bounded working-tree + Git index stamp (including symlinks and `src/build` dirs)
/// so any staged, unstaged, or untracked edit immediately invalidates singleflight sharing.
pub(crate) fn compute_worktree_stamp(start_dir: &Path) -> Option<u64> {
    let root = find_workspace_root(start_dir);
    let mut acc = Vec::with_capacity(4096);
    acc.extend_from_slice(&boot_nonce().to_le_bytes());
    acc.extend_from_slice(root.as_os_str().as_encoded_bytes());

    let dot_git = root.join(".git");
    if let Ok(m) = fs::metadata(&dot_git) {
        let git_dir = if m.is_dir() {
            Some(dot_git)
        } else if m.is_file() {
            read_bounded_regular_file(&dot_git, 4096).ok().and_then(|raw| {
                let s =
                    std::str::from_utf8(raw.strip_prefix(b"gitdir: ")?.trim_ascii_end()).ok()?;
                let p = Path::new(s);
                Some(if p.is_absolute() { p.to_path_buf() } else { root.join(p) })
            })
        } else {
            None
        };
        if let Some(gd) = git_dir {
            if let Ok(head) = read_bounded_regular_file(&gd.join("HEAD"), 512) {
                acc.extend_from_slice(&head);
            }
            if let Ok(mut idx) = File::open(gd.join("index"))
                && let Ok(im) = idx.metadata()
                && im.len() >= 20
                && idx.seek(SeekFrom::End(-20)).is_ok()
            {
                let mut sha = [0u8; 20];
                if idx.read_exact(&mut sha).is_ok() {
                    acc.extend_from_slice(&sha);
                }
            }
        }
    }

    let mut q = VecDeque::from([(root.clone(), 0usize)]);
    let mut seen_entries = 0usize;
    let mut file_recs: Vec<(Vec<u8>, u64, u64, u64)> = Vec::new();
    while let Some((dir, depth)) = q.pop_front() {
        let Ok(rd) = fs::read_dir(&dir) else { return None };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            let skip = matches!(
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
            ) || (depth == 0 && matches!(nb, b"dist" | b"out"));
            if skip {
                continue;
            }
            seen_entries += 1;
            if seen_entries > MAX_STAMP_ENTRIES {
                return None;
            }
            let Ok(meta) = ent.metadata() else { continue };
            let ft = meta.file_type();
            if ft.is_dir() {
                q.push_back((ent.path(), depth + 1));
            } else if ft.is_file() {
                let p = ent.path();
                let (mt_ns, ct_ns) = meta_timestamps_ns(&meta);
                file_recs.push((
                    p.as_os_str().as_encoded_bytes().to_vec(),
                    meta.len(),
                    mt_ns,
                    ct_ns,
                ));
            } else if ft.is_symlink() {
                let p = ent.path();
                let tgt_hash = fs::read_link(&p)
                    .ok()
                    .map_or(0, |t| fnv1a_128(t.as_os_str().as_encoded_bytes()) as u64);
                let (mt_ns, ct_ns) = meta_timestamps_ns(&meta);
                file_recs.push((p.as_os_str().as_encoded_bytes().to_vec(), tgt_hash, mt_ns, ct_ns));
            }
        }
    }
    file_recs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (p, len, mt, ct) in file_recs {
        acc.extend_from_slice(&p);
        acc.push(0);
        acc.extend_from_slice(&len.to_le_bytes());
        acc.extend_from_slice(&mt.to_le_bytes());
        acc.extend_from_slice(&ct.to_le_bytes());
    }
    Some(fnv1a_128(&acc) as u64)
}

fn meta_timestamps_ns(m: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mt = (m.mtime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.mtime_nsec() as u64);
        let ct = (m.ctime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.ctime_nsec() as u64);
        (mt, ct ^ m.ino())
    }
    #[cfg(not(unix))]
    {
        let mt = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64);
        (mt, mt)
    }
}

pub(crate) fn find_workspace_root(start: &Path) -> PathBuf {
    let mut cur = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let orig = cur.clone();
    loop {
        if cur.join(".git").exists() {
            return cur;
        }
        if !cur.pop() {
            break;
        }
    }
    let mut cur = orig.clone();
    loop {
        if ["Cargo.toml", "pyproject.toml", "package.json", "go.mod"]
            .iter()
            .any(|m| cur.join(m).is_file())
        {
            return cur;
        }
        if !cur.pop() {
            break;
        }
    }
    orig
}

fn prune_stale_flights(dir: &Path) {
    let Ok(prune_lock) = open_private_rw(&dir.join(".prune.lock"), false) else { return };
    if prune_lock.try_lock().is_err() {
        return;
    }
    let cutoff =
        SystemTime::now().checked_sub(Duration::from_secs(30)).unwrap_or(SystemTime::UNIX_EPOCH);
    let Ok(rd) = fs::read_dir(dir) else { return };
    for ent in rd.flatten() {
        let nb = ent.file_name();
        let b = nb.as_encoded_bytes();
        if (b.ends_with(b".flight") || b.ends_with(b".want") || contains_subslice(b, b".tmp."))
            && ent.metadata().ok().and_then(|m| m.modified().ok()).is_some_and(|mt| mt < cutoff)
        {
            let _ = fs::remove_file(ent.path());
        }
    }
}
