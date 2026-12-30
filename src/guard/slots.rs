//! Crash-safe cross-worktree concurrency slot pool + dynamic runner thread right-sizing.
//!
//! When 64..1,000 agents run across *different* git worktrees simultaneously, singleflight alone
//! cannot coalesce them because each worktree has distinct files. Without cross-worktree admission
//! control, 64 concurrent `cargo test` invocations spawn `64 * 32 = 2,048` compiler/test threads
//! and trigger workstation OOM!
//!
//! Safety invariants:
//! 1. Uses `K` `O_CLOEXEC` advisory lockfiles `~/.cache/ztest/v1/slots/slot_00.lock .. slot_{K-1}.lock`
//!    (`K = ZTEST_MAX_CONCURRENT` or `clamp(cores / 2, 2, 16)`): the kernel automatically releases
//!    any slot on process exit or `SIGKILL`, and child processes NEVER inherit the slot descriptor!
//! 2. Skips acquisition whenever `ZTEST_SLOT_HELD=1` is already set in the environment and exports
//!    `ZTEST_SLOT_HELD=1` to children — making nested `ztest` invocations (`cargo test` -> `ztest`)
//!    100% immune to self-deadlock!
//! 3. Acquired ONLY immediately around child process spawn (NEVER held by singleflight followers!).
//! 4. Bounded wait (`30s` max, interruptible by signal or closed caller stdout pipe) with graceful
//!    fallback to `1` thread per runner if saturated — never failing or hanging a build!

use std::{
    env,
    fs::File,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use crate::{
    guard::orphan::{received_signal, stdout_pipe_reader_closed},
    sys::{cache_v1_dir_ref, ensure_private_dir_cached, logical_cpu_cores, open_private_rw},
};

pub(crate) const SLOT_HELD_ENV: &str = "ZTEST_SLOT_HELD";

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

fn slots_dir() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("slots"))
}

pub(crate) fn acquire_execution_slot() -> SlotAcquire {
    // Nested `ztest` inside an already-slotted parent MUST bypass immediately to prevent deadlock!
    if env::var_os(SLOT_HELD_ENV).is_some_and(|v| v == "1") {
        return SlotAcquire::Granted(ConcurrencySlotLease {
            _file: None,
            active_peers: 1,
            nested_bypass: true,
        });
    }
    let pool_k = configured_slot_count();
    if pool_k == 0 {
        return SlotAcquire::Granted(ConcurrencySlotLease {
            _file: None,
            active_peers: 1,
            nested_bypass: false,
        });
    }
    let Some(dir) = slots_dir() else {
        return SlotAcquire::Granted(ConcurrencySlotLease {
            _file: None,
            active_peers: 1,
            nested_bypass: false,
        });
    };
    if ensure_private_dir_cached(&dir).is_err() {
        return SlotAcquire::Granted(ConcurrencySlotLease {
            _file: None,
            active_peers: 1,
            nested_bypass: false,
        });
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

        let mut acquired: Option<(usize, File)> = None;
        let mut busy_others = 0usize;

        for offset in 0..pool_k {
            let idx = (start_idx + offset) % pool_k;
            let p = dir.join(format!("slot_{idx:02}.lock"));
            let Ok(f) = open_private_rw(&p, false) else { continue };
            if acquired.is_none() {
                if f.try_lock().is_ok() {
                    acquired = Some((idx, f));
                } else {
                    busy_others += 1;
                }
            } else if f.try_lock().is_ok() {
                let _ = f.unlock();
            } else {
                busy_others += 1;
            }
        }

        if let Some((_idx, held_file)) = acquired {
            return SlotAcquire::Granted(ConcurrencySlotLease {
                _file: Some(held_file),
                active_peers: 1 + busy_others,
                nested_bypass: false,
            });
        }

        if Instant::now() >= deadline {
            // Degrade gracefully to minimum thread budget (`1`) rather than failing a user command!
            return SlotAcquire::Granted(ConcurrencySlotLease {
                _file: None,
                active_peers: pool_k.max(2),
                nested_bypass: false,
            });
        }

        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(25);
    }
}

impl ConcurrencySlotLease {
    /// Propagates `ZTEST_SLOT_HELD=1` and right-sizes compiler/test worker counts when `>= 2`
    /// swarm peers are executing concurrently across worktrees (never overriding explicit user env!).
    pub(crate) fn apply_to_command(&self, cmd: &mut Command) {
        cmd.env(SLOT_HELD_ENV, "1");
        if self.nested_bypass || self.active_peers <= 1 {
            return;
        }
        let budget = (logical_cpu_cores() / self.active_peers).max(1);
        let budget_str = budget.to_string();
        for &raw_key in RIGHT_SIZED_THREAD_ENVS {
            let key = unsafe { core::str::from_utf8_unchecked(raw_key) };
            if env::var_os(key).is_none() {
                cmd.env(key, &budget_str);
            }
        }
    }
}
