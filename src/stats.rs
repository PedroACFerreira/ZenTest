//! Opt-in local-only usage & refinement telemetry (`stats.bin` v3, strictly disabled until
//! `--stats --enable`). Uses zero-syscall in-process batching + wait-free `MAP_SHARED` atomics.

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
        cache_v1_dir_ref, is_local_mmap_safe_fs, le_u64, open_private_ro_meta, open_private_rw,
        read_exact_at_file, try_lock_bounded, write_all_at_file, write_fixed_1dp, write_fixed_2dp,
    },
};

const STATS_MAGIC: &[u8; 8] = b"ZTSTATS3";
const STATS_LEN: usize = 128;
const NUM_COUNTERS: usize = 14;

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
static PENDING: [AtomicU64; NUM_COUNTERS] = [const { AtomicU64::new(0) }; NUM_COUNTERS];

#[derive(Default, Clone, Copy)]
struct StatsSnapshot {
    enabled: bool,
    c: [u64; NUM_COUNTERS],
}

#[inline]
fn stats_path() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("stats.bin"))
}

fn decode_stats_file(f: &File) -> StatsSnapshot {
    let mut b = [0u8; STATS_LEN];
    if read_exact_at_file(f, &mut b, 0).is_ok() && &b[0..8] == STATS_MAGIC {
        let mut c = [0u64; NUM_COUNTERS];
        for (i, slot) in c.iter_mut().enumerate() {
            *slot = le_u64(&b, 16 + i * 8);
        }
        return StatsSnapshot { enabled: b[8] != 0, c };
    }
    StatsSnapshot::default()
}

fn encode_stats(cur: &StatsSnapshot) -> [u8; STATS_LEN] {
    let mut b = [0u8; STATS_LEN];
    b[0..8].copy_from_slice(STATS_MAGIC);
    b[8] = u8::from(cur.enabled);
    for (i, &val) in cur.c.iter().enumerate() {
        b[16 + i * 8..24 + i * 8].copy_from_slice(&val.to_le_bytes());
    }
    b
}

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
    if cache_hits != 0 || units_run != 0 {
        if cache_hits != 0 {
            PENDING[IDX_CHECK_CACHE_HITS].fetch_add(cache_hits, Ordering::Relaxed);
        }
        if units_run != 0 {
            PENDING[IDX_CHECK_UNITS_RUN].fetch_add(units_run, Ordering::Relaxed);
        }
        HAS_PENDING.store(true, Ordering::Release);
    }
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
    if stat_hits != 0 || blob_reads != 0 {
        if stat_hits != 0 {
            PENDING[IDX_STAT_HITS].fetch_add(stat_hits, Ordering::Relaxed);
        }
        if blob_reads != 0 {
            PENDING[IDX_BLOB_READS].fetch_add(blob_reads, Ordering::Relaxed);
        }
        HAS_PENDING.store(true, Ordering::Release);
    }
}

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
    let Some((ro, meta)) = open_private_ro_meta(&p) else { return };
    let mut hdr = [0u8; 16];
    if meta.len() < STATS_LEN as u64 || read_exact_at_file(&ro, &mut hdr, 0).is_err() || hdr[8] == 0
    {
        return;
    }
    let is_v3 = &hdr[0..8] == STATS_MAGIC;
    drop(ro);

    if is_v3
        && cfg!(target_endian = "little")
        && let Ok(rw) = open_private_rw(&p, false)
        && is_local_mmap_safe_fs(&rw, &p)
        && with_shared_stats_words(&rw, true, |words| {
            let ok = words[0].load(Ordering::Acquire) == u64::from_le_bytes(*STATS_MAGIC)
                && (words[1].load(Ordering::Acquire) & 0xff) != 0;
            if ok {
                for (i, &d) in deltas.iter().enumerate() {
                    if d != 0 {
                        words[2 + i].fetch_add(d, Ordering::Relaxed);
                    }
                }
            }
            ok
        }) == Some(true)
    {
        return;
    }

    let _ = mutate_stats_locked(false, |s| {
        for (slot, &d) in s.c.iter_mut().zip(&deltas) {
            *slot = slot.saturating_add(d);
        }
    });
}

fn with_shared_stats_words<R>(
    file: &File,
    writable: bool,
    f: impl FnOnce(&[AtomicU64]) -> R,
) -> Option<R> {
    #[cfg(unix)]
    unsafe {
        use std::os::fd::AsRawFd;
        let prot = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            STATS_LEN,
            prot,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        if ptr == libc::MAP_FAILED || ptr.is_null() || !(ptr as usize).is_multiple_of(8) {
            return None;
        }
        let res = f(core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_LEN / 8));
        let _ = libc::munmap(ptr, STATS_LEN);
        Some(res)
    }
    #[cfg(windows)]
    unsafe {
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
        let (prot, access) = if writable { (0x04, 0x0002 | 0x0004) } else { (0x02, 0x0004) };
        let hmap = CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            prot,
            0,
            STATS_LEN as u32,
            std::ptr::null(),
        );
        if hmap.is_null() {
            return None;
        }
        let ptr = MapViewOfFile(hmap, access, 0, 0, STATS_LEN);
        let res = (!ptr.is_null() && (ptr as usize).is_multiple_of(8))
            .then(|| f(core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_LEN / 8)));
        if !ptr.is_null() {
            UnmapViewOfFile(ptr);
        }
        CloseHandle(hmap);
        res
    }
}

fn load_stats() -> StatsSnapshot {
    let Some(p) = stats_path() else { return StatsSnapshot::default() };
    let Some((f, m)) = open_private_ro_meta(&p) else { return StatsSnapshot::default() };
    if cfg!(target_endian = "little")
        && m.len() >= STATS_LEN as u64
        && is_local_mmap_safe_fs(&f, &p)
        && let Some(Some(snap)) = with_shared_stats_words(&f, false, |words| {
            // Plain volatile reads: a 64-bit atomic load on `i686` may be a `cmpxchg8b`, which writes
            // and would fault on this `PROT_READ` view.
            let read = |i: usize| unsafe { core::ptr::read_volatile(words[i].as_ptr()) };
            (read(0) == u64::from_le_bytes(*STATS_MAGIC)).then(|| StatsSnapshot {
                enabled: (read(1) & 0xff) != 0,
                c: core::array::from_fn(|i| read(2 + i)),
            })
        })
    {
        return snap;
    }
    decode_stats_file(&f)
}

fn mutate_stats_locked<F: FnOnce(&mut StatsSnapshot)>(force_write: bool, f: F) -> bool {
    if !force_write && env::var_os("ZTEST_NO_STATS").is_some() {
        return false;
    }
    let Some(v1) = cache_v1_dir_ref() else { return false };
    let (p, lp) = (v1.join("stats.bin"), v1.join("stats.lock"));
    let Ok(lock_file) = open_private_rw(&lp, false) else { return false };
    if !try_lock_bounded(&lock_file, Duration::from_secs(2)) {
        return false;
    }
    let Ok(file) = open_private_rw(&p, false) else { return false };
    let mut cur = decode_stats_file(&file);
    if !force_write && !cur.enabled {
        return false;
    }
    f(&mut cur);
    let ok = write_all_at_file(&file, &encode_stats(&cur), 0).is_ok();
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
            if !mutate_stats_locked(true, |s| s.c = [0; NUM_COUNTERS]) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed resetting stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: counters reset");
            0
        }
        StatsCmd::Show { json } => {
            use std::fmt::Write as _;
            let s = load_stats();
            let c = &s.c;
            let saved_bytes = c[IDX_RAW_BYTES].saturating_sub(c[IDX_DISTILLED_BYTES]);
            let est_tokens_saved = saved_bytes / 4;
            let pct_hundredths = if c[IDX_RAW_BYTES] > 0 {
                ((saved_bytes as u128) * 10_000 / (c[IDX_RAW_BYTES] as u128)) as u64
            } else {
                0
            };
            let avg_overhead_us =
                c[IDX_WRAPPER_OVERHEAD_US].checked_div(c[IDX_RUNS_TOTAL]).unwrap_or(0);
            let mut out = String::with_capacity(512);
            if json {
                let mut pct_s = String::with_capacity(8);
                write_fixed_2dp(&mut pct_s, pct_hundredths);
                let _ = writeln!(
                    out,
                    "{{\"enabled\":{},\"runs\":{},\"passed\":{},\"raw_bytes\":{},\"distilled_bytes\":{},\"saved_bytes\":{},\"est_tokens_saved\":{},\"reduction_pct\":{pct_s},\"singleflight_coalesced\":{},\"singleflight_saved_ms\":{},\"orphan_reaps\":{},\"check_cache_hits\":{},\"check_units_run\":{},\"quick_runs\":{},\"quick_tests_skipped\":{},\"index_stat_hits\":{},\"index_blob_reads\":{},\"avg_wrapper_overhead_us\":{avg_overhead_us}}}",
                    s.enabled,
                    c[IDX_RUNS_TOTAL],
                    c[IDX_RUNS_PASSED],
                    c[IDX_RAW_BYTES],
                    c[IDX_DISTILLED_BYTES],
                    saved_bytes,
                    est_tokens_saved,
                    c[IDX_SF_FOLLOWERS],
                    c[IDX_SF_SAVED_MS],
                    c[IDX_ORPHAN_REAPS],
                    c[IDX_CHECK_CACHE_HITS],
                    c[IDX_CHECK_UNITS_RUN],
                    c[IDX_QUICK_RUNS],
                    c[IDX_QUICK_TESTS_SKIPPED],
                    c[IDX_STAT_HITS],
                    c[IDX_BLOB_READS],
                );
            } else {
                let st = if s.enabled {
                    "enabled (local-only)"
                } else {
                    "disabled (run `ztest --stats --enable` to opt in)"
                };
                let (mut raw_mib, mut dist_mib, mut pct_1dp, mut sf_sec) = (
                    String::with_capacity(12),
                    String::with_capacity(12),
                    String::with_capacity(8),
                    String::with_capacity(12),
                );
                write_fixed_2dp(
                    &mut raw_mib,
                    ((c[IDX_RAW_BYTES] as u128) * 100 / (1024 * 1024)) as u64,
                );
                write_fixed_2dp(
                    &mut dist_mib,
                    ((c[IDX_DISTILLED_BYTES] as u128) * 100 / (1024 * 1024)) as u64,
                );
                write_fixed_1dp(&mut pct_1dp, (pct_hundredths + 5) / 10);
                write_fixed_2dp(&mut sf_sec, c[IDX_SF_SAVED_MS] / 10);
                let _ = writeln!(
                    out,
                    "ztest local stats ({st})\n  distilled runs         : {} ({} green, avg {avg_overhead_us} us wrapper CPU)\n  output distilled       : {raw_mib} MiB -> {dist_mib} MiB ({pct_1dp}% saved, ~{} tokens)\n  singleflight coalesced : {} ({sf_sec}s duplicate runner time saved)\n  orphan groups reaped   : {}\n  check cache hits       : {} ({} uncached units executed)\n  quick selection        : {} run(s), {} unaffected test target(s) skipped\n  index metadata reuse   : {} zero-read stat hit(s), {} blob read(s)",
                    c[IDX_RUNS_TOTAL],
                    c[IDX_RUNS_PASSED],
                    crate::distill::format_thousands(est_tokens_saved),
                    c[IDX_SF_FOLLOWERS],
                    c[IDX_ORPHAN_REAPS],
                    c[IDX_CHECK_CACHE_HITS],
                    c[IDX_CHECK_UNITS_RUN],
                    c[IDX_QUICK_RUNS],
                    c[IDX_QUICK_TESTS_SKIPPED],
                    c[IDX_STAT_HITS],
                    c[IDX_BLOB_READS],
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
