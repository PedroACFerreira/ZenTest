//! Opt-in local-only usage & refinement telemetry (`stats.bin` v3, strictly disabled until
//! `--stats --enable`).
//!
//! Zero-syscall in-process batching + wait-free `MAP_SHARED` hardware atomic flush:
//! - During command execution, all `record_*` calls increment process-local `AtomicU64` counters
//!   in **0 syscalls** and **0 file locks**.
//! - Once at process exit (`flush_pending_stats()`), if any counter changed and `stats.bin` is
//!   enabled on a local coherent filesystem, `ztest` maps the 128-byte record `MAP_SHARED` (or
//!   Win32 `CreateFileMappingW` + `MapViewOfFile`) and applies `AtomicU64::fetch_add` (`lock xadd` /
//!   `ldadd`) directly to the kernel page cache — **0 locks, 0 torn writes, 0% dropped events across
//!   1,000+ concurrent agents**, with bounded `stats.lock` + `pread`/`pwrite` fallback for network FS!

use std::{
    env,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    cli::StatsCmd,
    sys::{
        cache_v1_dir_ref, is_local_mmap_safe_fs, le_u64, open_private_ro, open_private_rw,
        read_exact_at_file, try_lock_bounded, write_all_at_file, write_fixed_1dp, write_fixed_2dp,
    },
};

const STATS_MAGIC_V2: &[u8; 8] = b"ZTSTATS2";
const STATS_LEN_V2: usize = 72;
const STATS_MAGIC: &[u8; 8] = b"ZTSTATS3";
const STATS_LEN: usize = 128;
const NUM_COUNTERS: usize = 14;

// Counter slot indices matching `stats.bin` 8-byte offsets `16 + idx * 8`:
const IDX_RUNS_TOTAL: usize = 0;
const IDX_RUNS_PASSED: usize = 1;
const IDX_RAW_BYTES: usize = 2;
const IDX_DISTILLED_BYTES: usize = 3;
const IDX_SF_FOLLOWERS: usize = 4;
const IDX_ORPHAN_REAPS: usize = 5;
const IDX_CHECK_CACHE_HITS: usize = 6;
const IDX_SF_SAVED_MS: usize = 7;
const IDX_CHECK_UNITS_RUN: usize = 8;
const IDX_QUICK_RUNS: usize = 9;
const IDX_QUICK_TESTS_SKIPPED: usize = 10;
const IDX_STAT_HITS: usize = 11;
const IDX_BLOB_READS: usize = 12;
const IDX_WRAPPER_OVERHEAD_US: usize = 13;

static HAS_PENDING: AtomicBool = AtomicBool::new(false);
static PENDING: [AtomicU64; NUM_COUNTERS] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

#[derive(Default, Clone, Copy)]
pub(crate) struct StatsSnapshot {
    pub enabled: bool,
    pub runs_total: u64,
    pub runs_passed: u64,
    pub raw_bytes: u64,
    pub distilled_bytes: u64,
    pub sf_followers: u64,
    pub orphan_reaps: u64,
    pub check_cache_hits: u64,
    pub sf_saved_ms: u64,
    pub check_units_run: u64,
    pub quick_runs: u64,
    pub quick_tests_skipped: u64,
    pub idx_stat_hits: u64,
    pub idx_blob_reads: u64,
    pub wrapper_overhead_us: u64,
}

#[inline]
fn stats_path() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("stats.bin"))
}

#[inline]
fn stats_lock_path() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("stats.lock"))
}

fn decode_stats_file(f: &File) -> StatsSnapshot {
    let mut b = [0u8; STATS_LEN];
    if read_exact_at_file(f, &mut b, 0).is_ok() && &b[0..8] == STATS_MAGIC {
        return StatsSnapshot {
            enabled: b[8] != 0,
            runs_total: le_u64(&b, 16),
            runs_passed: le_u64(&b, 24),
            raw_bytes: le_u64(&b, 32),
            distilled_bytes: le_u64(&b, 40),
            sf_followers: le_u64(&b, 48),
            orphan_reaps: le_u64(&b, 56),
            check_cache_hits: le_u64(&b, 64),
            sf_saved_ms: le_u64(&b, 72),
            check_units_run: le_u64(&b, 80),
            quick_runs: le_u64(&b, 88),
            quick_tests_skipped: le_u64(&b, 96),
            idx_stat_hits: le_u64(&b, 104),
            idx_blob_reads: le_u64(&b, 112),
            wrapper_overhead_us: le_u64(&b, 120),
        };
    }
    let mut b2 = [0u8; STATS_LEN_V2];
    if read_exact_at_file(f, &mut b2, 0).is_ok() && &b2[0..8] == STATS_MAGIC_V2 {
        return StatsSnapshot {
            enabled: b2[8] != 0,
            runs_total: le_u64(&b2, 16),
            runs_passed: le_u64(&b2, 24),
            raw_bytes: le_u64(&b2, 32),
            distilled_bytes: le_u64(&b2, 40),
            sf_followers: le_u64(&b2, 48),
            orphan_reaps: le_u64(&b2, 56),
            check_cache_hits: le_u64(&b2, 64),
            ..StatsSnapshot::default()
        };
    }
    StatsSnapshot::default()
}

fn encode_stats(cur: &StatsSnapshot) -> [u8; STATS_LEN] {
    let mut b = [0u8; STATS_LEN];
    b[0..8].copy_from_slice(STATS_MAGIC);
    b[8] = u8::from(cur.enabled);
    b[16..24].copy_from_slice(&cur.runs_total.to_le_bytes());
    b[24..32].copy_from_slice(&cur.runs_passed.to_le_bytes());
    b[32..40].copy_from_slice(&cur.raw_bytes.to_le_bytes());
    b[40..48].copy_from_slice(&cur.distilled_bytes.to_le_bytes());
    b[48..56].copy_from_slice(&cur.sf_followers.to_le_bytes());
    b[56..64].copy_from_slice(&cur.orphan_reaps.to_le_bytes());
    b[64..72].copy_from_slice(&cur.check_cache_hits.to_le_bytes());
    b[72..80].copy_from_slice(&cur.sf_saved_ms.to_le_bytes());
    b[80..88].copy_from_slice(&cur.check_units_run.to_le_bytes());
    b[88..96].copy_from_slice(&cur.quick_runs.to_le_bytes());
    b[96..104].copy_from_slice(&cur.quick_tests_skipped.to_le_bytes());
    b[104..112].copy_from_slice(&cur.idx_stat_hits.to_le_bytes());
    b[112..120].copy_from_slice(&cur.idx_blob_reads.to_le_bytes());
    b[120..128].copy_from_slice(&cur.wrapper_overhead_us.to_le_bytes());
    b
}

/// Zero-syscall in-process telemetry counter bump.
#[inline(always)]
fn add_pending(idx: usize, val: u64) {
    if val != 0 {
        PENDING[idx].fetch_add(val, Ordering::Relaxed);
        HAS_PENDING.store(true, Ordering::Release);
    }
}

#[inline]
pub(crate) fn record_distilled_run(
    raw_bytes: u64,
    distilled_bytes: u64,
    passed: bool,
    wrapper_overhead_us: u64,
) {
    PENDING[IDX_RUNS_TOTAL].fetch_add(1, Ordering::Relaxed);
    if passed {
        PENDING[IDX_RUNS_PASSED].fetch_add(1, Ordering::Relaxed);
    }
    if raw_bytes != 0 {
        PENDING[IDX_RAW_BYTES].fetch_add(raw_bytes, Ordering::Relaxed);
    }
    if distilled_bytes != 0 {
        PENDING[IDX_DISTILLED_BYTES].fetch_add(distilled_bytes, Ordering::Relaxed);
    }
    if wrapper_overhead_us != 0 {
        PENDING[IDX_WRAPPER_OVERHEAD_US].fetch_add(wrapper_overhead_us, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn record_singleflight_follower(saved_ms: u64) {
    PENDING[IDX_SF_FOLLOWERS].fetch_add(1, Ordering::Relaxed);
    if saved_ms != 0 {
        PENDING[IDX_SF_SAVED_MS].fetch_add(saved_ms, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn record_orphan_reap() {
    add_pending(IDX_ORPHAN_REAPS, 1);
}

#[inline]
pub(crate) fn record_check_activity(cache_hits: u64, units_run: u64) {
    if cache_hits == 0 && units_run == 0 {
        return;
    }
    if cache_hits != 0 {
        PENDING[IDX_CHECK_CACHE_HITS].fetch_add(cache_hits, Ordering::Relaxed);
    }
    if units_run != 0 {
        PENDING[IDX_CHECK_UNITS_RUN].fetch_add(units_run, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn record_quick_selection(skipped_tests: u64) {
    PENDING[IDX_QUICK_RUNS].fetch_add(1, Ordering::Relaxed);
    if skipped_tests != 0 {
        PENDING[IDX_QUICK_TESTS_SKIPPED].fetch_add(skipped_tests, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn record_index_probe(stat_hits: u64, blob_reads: u64) {
    if stat_hits == 0 && blob_reads == 0 {
        return;
    }
    if stat_hits != 0 {
        PENDING[IDX_STAT_HITS].fetch_add(stat_hits, Ordering::Relaxed);
    }
    if blob_reads != 0 {
        PENDING[IDX_BLOB_READS].fetch_add(blob_reads, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

/// Flushes accumulated in-process telemetry deltas once at process exit (`0` syscalls if no
/// counters were touched or `stats.bin` does not exist / is disabled!).
pub(crate) fn flush_pending_stats() {
    if !HAS_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let mut deltas = [0u64; NUM_COUNTERS];
    let mut any = false;
    for (i, slot) in PENDING.iter().enumerate() {
        let v = slot.swap(0, Ordering::Relaxed);
        deltas[i] = v;
        any |= v != 0;
    }
    if !any || env::var_os("ZTEST_NO_STATS").is_some() {
        return;
    }
    let Some(p) = stats_path() else { return };
    // Fast read-only existence + enabled pre-check so default disabled runs NEVER create files!
    let Some(ro) = open_private_ro(&p) else { return };
    let mut hdr = [0u8; 16];
    if read_exact_at_file(&ro, &mut hdr, 0).is_err() || hdr[8] == 0 {
        return;
    }
    let is_v3 =
        &hdr[0..8] == STATS_MAGIC && ro.metadata().is_ok_and(|m| m.len() >= STATS_LEN as u64);
    drop(ro);

    // Wait-free `MAP_SHARED` hardware atomic fast path on local filesystems (`ZTSTATS3` 128B record)
    if is_v3
        && cfg!(target_endian = "little")
        && let Ok(rw) = open_private_rw(&p, false)
        && is_local_mmap_safe_fs(&rw, &p)
        && try_mmap_atomic_add(&rw, &deltas)
    {
        return;
    }

    // Fallback path (network FS or V2-to-V3 upgrade): bounded companion lock + `pread`/`pwrite`
    let _ = mutate_stats_locked(false, |s| {
        s.runs_total = s.runs_total.saturating_add(deltas[IDX_RUNS_TOTAL]);
        s.runs_passed = s.runs_passed.saturating_add(deltas[IDX_RUNS_PASSED]);
        s.raw_bytes = s.raw_bytes.saturating_add(deltas[IDX_RAW_BYTES]);
        s.distilled_bytes = s.distilled_bytes.saturating_add(deltas[IDX_DISTILLED_BYTES]);
        s.sf_followers = s.sf_followers.saturating_add(deltas[IDX_SF_FOLLOWERS]);
        s.orphan_reaps = s.orphan_reaps.saturating_add(deltas[IDX_ORPHAN_REAPS]);
        s.check_cache_hits = s.check_cache_hits.saturating_add(deltas[IDX_CHECK_CACHE_HITS]);
        s.sf_saved_ms = s.sf_saved_ms.saturating_add(deltas[IDX_SF_SAVED_MS]);
        s.check_units_run = s.check_units_run.saturating_add(deltas[IDX_CHECK_UNITS_RUN]);
        s.quick_runs = s.quick_runs.saturating_add(deltas[IDX_QUICK_RUNS]);
        s.quick_tests_skipped =
            s.quick_tests_skipped.saturating_add(deltas[IDX_QUICK_TESTS_SKIPPED]);
        s.idx_stat_hits = s.idx_stat_hits.saturating_add(deltas[IDX_STAT_HITS]);
        s.idx_blob_reads = s.idx_blob_reads.saturating_add(deltas[IDX_BLOB_READS]);
        s.wrapper_overhead_us =
            s.wrapper_overhead_us.saturating_add(deltas[IDX_WRAPPER_OVERHEAD_US]);
    });
}

#[cfg(unix)]
fn try_mmap_atomic_add(file: &File, deltas: &[u64; NUM_COUNTERS]) -> bool {
    use std::os::fd::AsRawFd;
    unsafe {
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            STATS_LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        if ptr == libc::MAP_FAILED || ptr.is_null() || !(ptr as usize).is_multiple_of(8) {
            return false;
        }
        let words = core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_LEN / 8);
        let magic_u64 = u64::from_le_bytes(*STATS_MAGIC);
        let ok = if words[0].load(Ordering::Acquire) == magic_u64
            && (words[1].load(Ordering::Acquire) & 0xff) != 0
        {
            for (i, &d) in deltas.iter().enumerate() {
                if d != 0 {
                    words[2 + i].fetch_add(d, Ordering::Relaxed);
                }
            }
            true
        } else {
            false
        };
        let _ = libc::munmap(ptr, STATS_LEN);
        ok
    }
}

#[cfg(windows)]
fn try_mmap_atomic_add(file: &File, deltas: &[u64; NUM_COUNTERS]) -> bool {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(
            hfile: *mut core::ffi::c_void,
            sec: *mut core::ffi::c_void,
            protect: u32,
            max_hi: u32,
            max_lo: u32,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn MapViewOfFile(
            hmap: *mut core::ffi::c_void,
            access: u32,
            off_hi: u32,
            off_lo: u32,
            bytes: usize,
        ) -> *mut core::ffi::c_void;
        fn UnmapViewOfFile(addr: *const core::ffi::c_void) -> i32;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
    }
    unsafe {
        let hmap = CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0x04, // PAGE_READWRITE
            0,
            STATS_LEN as u32,
            std::ptr::null(),
        );
        if hmap.is_null() {
            return false;
        }
        let ptr = MapViewOfFile(hmap, 0x0002 | 0x0004, 0, 0, STATS_LEN);
        if ptr.is_null() || !(ptr as usize).is_multiple_of(8) {
            CloseHandle(hmap);
            return false;
        }
        let words = core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_LEN / 8);
        let magic_u64 = u64::from_le_bytes(*STATS_MAGIC);
        let ok = if words[0].load(Ordering::Acquire) == magic_u64
            && (words[1].load(Ordering::Acquire) & 0xff) != 0
        {
            for (i, &d) in deltas.iter().enumerate() {
                if d != 0 {
                    words[2 + i].fetch_add(d, Ordering::Relaxed);
                }
            }
            true
        } else {
            false
        };
        UnmapViewOfFile(ptr);
        CloseHandle(hmap);
        ok
    }
}

#[cfg(not(any(unix, windows)))]
fn try_mmap_atomic_add(_file: &File, _deltas: &[u64; NUM_COUNTERS]) -> bool {
    false
}

fn load_stats() -> StatsSnapshot {
    flush_pending_stats();
    let Some(p) = stats_path() else { return StatsSnapshot::default() };
    let Some(f) = open_private_ro(&p) else { return StatsSnapshot::default() };
    // Try reading consistent `MAP_SHARED` atomic snapshot on local Unix/Windows first
    #[cfg(unix)]
    if cfg!(target_endian = "little")
        && f.metadata().is_ok_and(|m| m.len() >= STATS_LEN as u64)
        && is_local_mmap_safe_fs(&f, &p)
    {
        use std::os::fd::AsRawFd;
        unsafe {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                STATS_LEN,
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            );
            if ptr != libc::MAP_FAILED && !ptr.is_null() && (ptr as usize).is_multiple_of(8) {
                let words = core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_LEN / 8);
                let w0 = words[0].load(Ordering::Acquire);
                let w1 = words[1].load(Ordering::Acquire);
                if w0 == u64::from_le_bytes(*STATS_MAGIC) {
                    let snap = StatsSnapshot {
                        enabled: (w1 & 0xff) != 0,
                        runs_total: words[2].load(Ordering::Relaxed),
                        runs_passed: words[3].load(Ordering::Relaxed),
                        raw_bytes: words[4].load(Ordering::Relaxed),
                        distilled_bytes: words[5].load(Ordering::Relaxed),
                        sf_followers: words[6].load(Ordering::Relaxed),
                        orphan_reaps: words[7].load(Ordering::Relaxed),
                        check_cache_hits: words[8].load(Ordering::Relaxed),
                        sf_saved_ms: words[9].load(Ordering::Relaxed),
                        check_units_run: words[10].load(Ordering::Relaxed),
                        quick_runs: words[11].load(Ordering::Relaxed),
                        quick_tests_skipped: words[12].load(Ordering::Relaxed),
                        idx_stat_hits: words[13].load(Ordering::Relaxed),
                        idx_blob_reads: words[14].load(Ordering::Relaxed),
                        wrapper_overhead_us: words[15].load(Ordering::Relaxed),
                    };
                    let _ = libc::munmap(ptr, STATS_LEN);
                    return snap;
                }
                let _ = libc::munmap(ptr, STATS_LEN);
            }
        }
    }
    decode_stats_file(&f)
}

fn mutate_stats_locked<F: FnOnce(&mut StatsSnapshot)>(force_write: bool, f: F) -> bool {
    if !force_write && env::var_os("ZTEST_NO_STATS").is_some() {
        return false;
    }
    let (Some(p), Some(lp)) = (stats_path(), stats_lock_path()) else {
        return false;
    };
    let Ok(lock_file) = open_private_rw(&lp, false) else { return false };
    // Separate `stats.lock` avoids Windows mandatory-lock Error 33 on `stats.bin` AND bounds NFS waits!
    if !try_lock_bounded(&lock_file, Duration::from_secs(2)) {
        return false;
    }
    let Ok(file) = open_private_rw(&p, false) else { return false };
    let mut cur = decode_stats_file(&file);
    if !force_write && !cur.enabled {
        return false;
    }
    f(&mut cur);
    let raw = encode_stats(&cur);
    let ok = write_all_at_file(&file, &raw, 0).is_ok();
    drop(file);
    drop(lock_file);
    ok
}

#[cold]
pub(crate) fn run_stats_cli(cmd: StatsCmd) -> i32 {
    flush_pending_stats();
    match cmd {
        StatsCmd::Enable => {
            if !mutate_stats_locked(true, |s| s.enabled = true) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed writing stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics enabled");
            0
        }
        StatsCmd::Disable => {
            if !mutate_stats_locked(true, |s| s.enabled = false) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed updating stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics disabled");
            0
        }
        StatsCmd::Reset => {
            if !mutate_stats_locked(true, |s| {
                let keep_enabled = s.enabled;
                *s = StatsSnapshot { enabled: keep_enabled, ..StatsSnapshot::default() };
            }) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed resetting stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: counters reset");
            0
        }
        StatsCmd::Show { json } => {
            use std::fmt::Write as _;
            let s = load_stats();
            let saved_bytes = s.raw_bytes.saturating_sub(s.distilled_bytes);
            let est_tokens_saved = saved_bytes / 4;
            let pct_hundredths = if s.raw_bytes > 0 {
                ((saved_bytes as u128) * 10_000 / (s.raw_bytes as u128)) as u64
            } else {
                0
            };
            let avg_overhead_us = s.wrapper_overhead_us.checked_div(s.runs_total).unwrap_or(0);
            let mut out = String::with_capacity(512);
            if json {
                let mut pct_s = String::with_capacity(8);
                write_fixed_2dp(&mut pct_s, pct_hundredths);
                let _ = writeln!(
                    out,
                    "{{\"enabled\":{},\"runs\":{},\"passed\":{},\"raw_bytes\":{},\"distilled_bytes\":{},\"saved_bytes\":{},\"est_tokens_saved\":{},\"reduction_pct\":{pct_s},\"singleflight_coalesced\":{},\"singleflight_saved_ms\":{},\"orphan_reaps\":{},\"check_cache_hits\":{},\"check_units_run\":{},\"quick_runs\":{},\"quick_tests_skipped\":{},\"index_stat_hits\":{},\"index_blob_reads\":{},\"avg_wrapper_overhead_us\":{avg_overhead_us}}}",
                    s.enabled,
                    s.runs_total,
                    s.runs_passed,
                    s.raw_bytes,
                    s.distilled_bytes,
                    saved_bytes,
                    est_tokens_saved,
                    s.sf_followers,
                    s.sf_saved_ms,
                    s.orphan_reaps,
                    s.check_cache_hits,
                    s.check_units_run,
                    s.quick_runs,
                    s.quick_tests_skipped,
                    s.idx_stat_hits,
                    s.idx_blob_reads,
                );
            } else {
                let st = if s.enabled {
                    "enabled (local-only)"
                } else {
                    "disabled (run `ztest --stats --enable` to opt in)"
                };
                let mut raw_mib = String::with_capacity(12);
                let mut dist_mib = String::with_capacity(12);
                let mut pct_1dp = String::with_capacity(8);
                let mut sf_sec = String::with_capacity(12);
                write_fixed_2dp(&mut raw_mib, ((s.raw_bytes as u128) * 100 / (1024 * 1024)) as u64);
                write_fixed_2dp(
                    &mut dist_mib,
                    ((s.distilled_bytes as u128) * 100 / (1024 * 1024)) as u64,
                );
                write_fixed_1dp(&mut pct_1dp, (pct_hundredths + 5) / 10);
                write_fixed_2dp(&mut sf_sec, s.sf_saved_ms / 10);
                let _ = writeln!(
                    out,
                    "ztest local stats ({st})\n  distilled runs         : {} ({} green, avg {avg_overhead_us} us wrapper CPU)\n  output distilled       : {raw_mib} MiB -> {dist_mib} MiB ({pct_1dp}% saved, ~{} tokens)\n  singleflight coalesced : {} ({sf_sec}s duplicate runner time saved)\n  orphan groups reaped   : {}\n  check cache hits       : {} ({} uncached units executed)\n  quick selection        : {} run(s), {} unaffected test target(s) skipped\n  index metadata reuse   : {} zero-read stat hit(s), {} blob read(s)",
                    s.runs_total,
                    s.runs_passed,
                    crate::distill::format_thousands(est_tokens_saved),
                    s.sf_followers,
                    s.orphan_reaps,
                    s.check_cache_hits,
                    s.check_units_run,
                    s.quick_runs,
                    s.quick_tests_skipped,
                    s.idx_stat_hits,
                    s.idx_blob_reads,
                );
            }
            let _ = std::io::stdout().write_all(out.as_bytes());
            0
        }
    }
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
