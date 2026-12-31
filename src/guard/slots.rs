//! Crash-safe cross-worktree concurrency slot pool + dynamic runner thread right-sizing.

use std::{
    env,
    fs::{File, TryLockError},
    io::ErrorKind,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use crate::{
    guard::orphan::{received_signal, stdout_pipe_reader_closed},
    sys::{
        cache_v1_dir_ref, ensure_private_dir_cached, logical_cpu_cores, open_private_ro,
        open_private_rw,
    },
};

const SLOT_HELD_ENV: &str = "ZTEST_SLOT_HELD";

/// Thread-concurrency environment variables right-sized when multiple swarm slots are active
/// (and excluded from `singleflight` command identity so right-sizing never splits keys!).
pub(crate) const RIGHT_SIZED_THREAD_ENVS: &[&[u8]] = &[
    b"CARGO_BUILD_JOBS",
    b"RUST_TEST_THREADS",
    b"RAYON_NUM_THREADS",
    b"NEXTEST_TEST_THREADS",
    b"GOMAXPROCS",
    b"PYTEST_XDIST_AUTO_NUM_WORKERS",
    b"VITEST_MAX_THREADS",
    b"UV_THREADPOOL_SIZE",
];

pub(crate) struct ConcurrencySlotLease {
    _file: Option<File>,
    active_peers: usize,
    nested_bypass: bool,
}

pub(crate) enum SlotAcquire {
    Granted(ConcurrencySlotLease),
    Aborted(i32),
}

fn configured_slot_count() -> usize {
    if let Some(raw) = env::var_os("ZTEST_MAX_CONCURRENT")
        && let Some(s) = raw.to_str()
        && let Ok(n) = s.trim().parse::<usize>()
    {
        return n.min(64);
    }
    (logical_cpu_cores() / 4).clamp(2, 8)
}

#[inline]
fn slot_file_name(idx: usize) -> [u8; 12] {
    let mut b = *b"slot_00.lock";
    b[5] = b'0' + ((idx / 10) % 10) as u8;
    b[6] = b'0' + (idx % 10) as u8;
    b
}

#[inline]
fn is_peer_slot_busy(dir: &Path, name: &str) -> bool {
    let Some(f) = open_private_ro(&dir.join(name)) else {
        return false; // Uncreated slot file = definitely idle (1 ENOENT syscall, 0 file creation!)
    };
    if f.try_lock_shared().is_ok() {
        let _ = f.unlock();
        false
    } else {
        true
    }
}

/// Runs without a slot file, for caches that cannot hold or lock one.
fn unslotted(active_peers: usize) -> SlotAcquire {
    SlotAcquire::Granted(ConcurrencySlotLease { _file: None, active_peers, nested_bypass: false })
}

fn current_slot_session_tag() -> String {
    match cache_v1_dir_ref() {
        Some(p) => format!("{:016x}", crate::auth::fast_hash64(p.as_os_str().as_encoded_bytes())),
        None => "1".to_string(),
    }
}

pub(crate) fn acquire_execution_slot() -> SlotAcquire {
    let cur_tag = current_slot_session_tag();
    let same_cache = env::var("ZTEST_OUTER_CACHE_TAG").map_or(true, |t| t == cur_tag);
    if same_cache && env::var_os(SLOT_HELD_ENV).is_some_and(|v| v == "1") {
        return SlotAcquire::Granted(ConcurrencySlotLease {
            _file: None,
            active_peers: 1,
            nested_bypass: true,
        });
    }
    let pool_k = configured_slot_count();
    let Some(v1) = cache_v1_dir_ref().filter(|_| pool_k > 0) else {
        return unslotted(1);
    };
    let dir = v1.join("slots");
    if ensure_private_dir_cached(&dir).is_err() {
        return unslotted(1);
    }
    let start_idx = (std::process::id() as usize) % pool_k;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sleep_ms = 4u64;

    loop {
        if let Some(sig) = received_signal() {
            return SlotAcquire::Aborted(128 + (sig & 0x7f));
        }
        if stdout_pipe_reader_closed() {
            return SlotAcquire::Aborted(143);
        }

        let mut acquired: Option<File> = None;
        let mut busy_others = 0usize;

        for offset in 0..pool_k {
            let raw_name = slot_file_name((start_idx + offset) % pool_k);
            let name = unsafe { core::str::from_utf8_unchecked(&raw_name) };
            if acquired.is_none() {
                let f = match open_private_rw(&dir.join(name), false) {
                    Ok(f) => f,
                    // Permanent for this cache directory: waiting for the deadline cannot help.
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::PermissionDenied
                                | ErrorKind::NotFound
                                | ErrorKind::ReadOnlyFilesystem
                        ) =>
                    {
                        return unslotted(1);
                    }
                    Err(_) => continue,
                };
                match f.try_lock() {
                    Ok(()) => acquired = Some(f),
                    Err(TryLockError::WouldBlock) => busy_others += 1,
                    // Filesystem without lock support (`ENOSYS`/`ENOTSUP`/`EINVAL`).
                    Err(TryLockError::Error(_)) => return unslotted(1),
                }
            } else if is_peer_slot_busy(&dir, name) {
                busy_others += 1;
            }
        }

        if let Some(held_file) = acquired {
            return SlotAcquire::Granted(ConcurrencySlotLease {
                _file: Some(held_file),
                active_peers: 1 + busy_others,
                nested_bypass: false,
            });
        }
        if Instant::now() >= deadline {
            return unslotted(pool_k.max(2));
        }
        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(25);
    }
}

impl ConcurrencySlotLease {
    pub(crate) fn apply_to_command(&self, cmd: &mut Command) {
        cmd.env(SLOT_HELD_ENV, "1");
        cmd.env("ZTEST_OUTER_CACHE_TAG", current_slot_session_tag());
        if self.nested_bypass {
            return;
        }
        let cores = logical_cpu_cores();
        let explicit_cap = env::var("ZTEST_MAX_THREADS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n >= 1);

        let budget = if let Some(cap) = explicit_cap {
            if self.active_peers <= 1 { cap } else { (cap / self.active_peers).max(1) }
        } else if self.active_peers <= 1 {
            // Leave small CI VMs (<8 cores) unthrottled on single runs; on >=8-core workstations,
            // cap default uncontested thread fanout to half of logical cores (up to 16, matching
            // physical cores on 16c/32t desktops) so a single test/build run never pegs all SMT
            // threads at 100%.
            if cores < 8 {
                return;
            }
            (cores / 2).clamp(1, 16)
        } else if cores >= 8 {
            // Reserve 25% of logical threads for desktop/IDE headroom during multi-agent swarms!
            let fleet_budget = (cores * 3 / 4).max(2);
            (fleet_budget / self.active_peers).clamp(1, 16)
        } else {
            (cores / self.active_peers).max(1)
        };

        let budget_str = budget.to_string();
        let mut injected_exact: Vec<&'static str> = Vec::new();
        for &raw_key in RIGHT_SIZED_THREAD_ENVS {
            let key = unsafe { core::str::from_utf8_unchecked(raw_key) };
            if env::var_os(key).is_none() {
                cmd.env(key, &budget_str);
                if matches!(
                    key,
                    "RUST_TEST_THREADS" | "NEXTEST_TEST_THREADS" | "PYTEST_XDIST_AUTO_NUM_WORKERS"
                ) {
                    injected_exact.push(key);
                }
            }
        }
        if !injected_exact.is_empty() {
            let mut combined = env::var("ZTEST_SLOT_INJECTED").unwrap_or_default();
            for var in injected_exact {
                if !combined.split(',').any(|x| x.eq_ignore_ascii_case(var)) {
                    if !combined.is_empty() {
                        combined.push(',');
                    }
                    combined.push_str(var);
                }
            }
            cmd.env("ZTEST_SLOT_INJECTED", combined);
        }
    }
}
