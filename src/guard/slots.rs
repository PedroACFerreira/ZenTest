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
        && let Ok(n) = s.parse::<usize>()
    {
        return n.min(64);
    }
    (logical_cpu_cores() / 2).clamp(2, 16)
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

pub(crate) fn acquire_execution_slot() -> SlotAcquire {
    if env::var_os(SLOT_HELD_ENV).is_some_and(|v| v == "1") {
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
        if self.nested_bypass || self.active_peers <= 1 {
            return;
        }
        let budget_str = (logical_cpu_cores() / self.active_peers).max(1).to_string();
        for &raw_key in RIGHT_SIZED_THREAD_ENVS {
            let key = unsafe { core::str::from_utf8_unchecked(raw_key) };
            if env::var_os(key).is_none() {
                cmd.env(key, &budget_str);
            }
        }
    }
}
