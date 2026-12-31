//! Opt-in local-only usage & refinement telemetry (`stats.bin` v4, 4 KiB single-page layout).
//! Uses zero-syscall in-process batching + wait-free `MAP_SHARED` atomics across global counters,
//! invocation mode (explicit `ztest` vs automatic shim), runner buckets, and 64B-aligned project slots.

use std::{
    env,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    cli::{RunnerKind, StatsCmd},
    sys::{
        cache_v1_dir_ref, is_local_mmap_safe_fs, le_u64, open_private_ro_meta, open_private_rw,
        read_exact_at_file, try_lock_bounded, write_all_at_file, write_fixed_1dp, write_fixed_2dp,
    },
};

const STATS_MAGIC: &[u8; 8] = b"ZTSTATS4";
const LEGACY_V3_MAGIC: &[u8; 8] = b"ZTSTATS3";
const LEGACY_V3_LEN: usize = 128;

const STATS_WORDS: usize = 512;
const STATS_LEN: usize = STATS_WORDS * 8; // 4096 B (1 OS page)

const NUM_COUNTERS: usize = 14;
const NUM_BUCKETS: usize = 14;
const PROJ_SLOTS: usize = 58;
const PROJ_PROBES: usize = 8;

const WORD_COUNTERS_BASE: usize = 2; // 2..16 (14 words)
const WORD_EXPLICIT_RUNS: usize = 16;
const WORD_SHIM_RUNS: usize = 17;
const WORD_OVERFLOW_RUNS: usize = 18;
const WORD_OVERFLOW_SAVED: usize = 19;
const WORD_BUCKETS_BASE: usize = 20; // 20..48 (14 * 2 words)
const WORD_PROJECTS_BASE: usize = 48; // 48..512 (58 * 8 words, 64B cache-line aligned)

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum StatsBucket {
    CargoTest = 0,
    CargoNextest = 1,
    CargoCheck = 2,
    Pytest = 3,
    Unittest = 4,
    PythonCheck = 5,
    Vitest = 6,
    Jest = 7,
    JsCheck = 8,
    GoTest = 9,
    GoCheck = 10,
    Generic = 11,
    QuickZeroSkip = 12,
    CheckWarmHit = 13,
}

impl StatsBucket {
    #[inline]
    pub(crate) fn from_runner(k: RunnerKind) -> Self {
        match k {
            RunnerKind::CargoTest => Self::CargoTest,
            RunnerKind::CargoNextest => Self::CargoNextest,
            RunnerKind::CargoCheck => Self::CargoCheck,
            RunnerKind::Pytest => Self::Pytest,
            RunnerKind::Unittest => Self::Unittest,
            RunnerKind::PythonCheck => Self::PythonCheck,
            RunnerKind::Vitest => Self::Vitest,
            RunnerKind::Jest => Self::Jest,
            RunnerKind::JsCheck => Self::JsCheck,
            RunnerKind::GoTest => Self::GoTest,
            RunnerKind::GoCheck => Self::GoCheck,
            RunnerKind::Generic => Self::Generic,
        }
    }

    const ALL_LABELS: [&'static str; NUM_BUCKETS] = [
        "cargo test",
        "cargo nextest",
        "cargo check/clippy",
        "pytest",
        "unittest",
        "python check",
        "vitest",
        "jest",
        "js/ts check",
        "go test",
        "go check",
        "other runner",
        "ztest quick (0-test skip)",
        "ztest check (warm hit)",
    ];
}

static INVOKED_VIA_SHIM: AtomicBool = AtomicBool::new(false);
static HAS_PENDING: AtomicBool = AtomicBool::new(false);
static PENDING: [AtomicU64; NUM_COUNTERS] = [const { AtomicU64::new(0) }; NUM_COUNTERS];
static PENDING_INVOCATIONS: AtomicU64 = AtomicU64::new(0);
static PENDING_BUCKET_RUNS: [AtomicU64; NUM_BUCKETS] = [const { AtomicU64::new(0) }; NUM_BUCKETS];
static PENDING_BUCKET_SAVED: [AtomicU64; NUM_BUCKETS] = [const { AtomicU64::new(0) }; NUM_BUCKETS];

#[derive(Clone, Default)]
struct ProjectSlot {
    key_hash: u64,
    runs: u64,
    shim_runs: u64,
    saved_bytes: u64,
    name: String,
}

#[derive(Clone)]
struct StatsSnapshot {
    enabled: bool,
    c: [u64; NUM_COUNTERS],
    explicit_runs: u64,
    shim_runs: u64,
    overflow_runs: u64,
    overflow_saved: u64,
    buckets: [(u64, u64); NUM_BUCKETS],
    projects: Vec<ProjectSlot>,
}

impl Default for StatsSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            c: [0; NUM_COUNTERS],
            explicit_runs: 0,
            shim_runs: 0,
            overflow_runs: 0,
            overflow_saved: 0,
            buckets: [(0, 0); NUM_BUCKETS],
            projects: Vec::new(),
        }
    }
}

#[inline]
pub(crate) fn set_invoked_via_shim() {
    INVOKED_VIA_SHIM.store(true, Ordering::Relaxed);
}

#[inline]
fn stats_path() -> Option<PathBuf> {
    Some(cache_v1_dir_ref()?.join("stats.bin"))
}

pub(crate) fn stats_disabled_by_env_values(
    telemetry: Option<&str>,
    no_stats: Option<&str>,
) -> bool {
    let is_falsey =
        |s: &str| matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off");
    if let Some(ns) = no_stats.map(str::trim).filter(|s| !s.is_empty())
        && !is_falsey(ns)
    {
        return true;
    }
    telemetry.is_some_and(is_falsey)
}

#[inline]
fn stats_disabled_by_env() -> bool {
    let tel = env::var("ZTEST_TELEMETRY").ok();
    let ns = env::var("ZTEST_NO_STATS").ok();
    stats_disabled_by_env_values(tel.as_deref(), ns.as_deref())
}

fn pack_name_words(name: &str) -> [u64; 4] {
    let mut raw = [0u8; 32];
    let mut n = name.len().min(31);
    while n > 0 && !name.is_char_boundary(n) {
        n -= 1;
    }
    raw[0] = n as u8;
    raw[1..1 + n].copy_from_slice(&name.as_bytes()[..n]);
    core::array::from_fn(|i| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap()))
}

fn unpack_name_words(w: [u64; 4]) -> String {
    let mut raw = [0u8; 32];
    for (i, &v) in w.iter().enumerate() {
        raw[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    let len = (raw[0] as usize).min(31);
    if len == 0 {
        return String::from("unknown");
    }
    String::from_utf8_lossy(&raw[1..1 + len]).into_owned()
}

fn decode_words(words: &[u64; STATS_WORDS]) -> StatsSnapshot {
    let mut s = StatsSnapshot {
        enabled: (words[1] & 0xff) != 0,
        c: core::array::from_fn(|i| words[WORD_COUNTERS_BASE + i]),
        explicit_runs: words[WORD_EXPLICIT_RUNS],
        shim_runs: words[WORD_SHIM_RUNS],
        overflow_runs: words[WORD_OVERFLOW_RUNS],
        overflow_saved: words[WORD_OVERFLOW_SAVED],
        buckets: core::array::from_fn(|b| {
            (words[WORD_BUCKETS_BASE + b * 2], words[WORD_BUCKETS_BASE + b * 2 + 1])
        }),
        projects: Vec::new(),
    };
    for idx in 0..PROJ_SLOTS {
        let base = WORD_PROJECTS_BASE + idx * 8;
        let kh = words[base];
        let runs = words[base + 1];
        if kh >= 2 && runs > 0 {
            s.projects.push(ProjectSlot {
                key_hash: kh,
                runs,
                shim_runs: words[base + 2],
                saved_bytes: words[base + 3],
                name: unpack_name_words([
                    words[base + 4],
                    words[base + 5],
                    words[base + 6],
                    words[base + 7],
                ]),
            });
        }
    }
    s
}

fn decode_stats_file(f: &File) -> StatsSnapshot {
    let mut b = [0u8; STATS_LEN];
    if read_exact_at_file(f, &mut b, 0).is_ok() && &b[0..8] == STATS_MAGIC {
        let words: [u64; STATS_WORDS] = core::array::from_fn(|i| le_u64(&b, i * 8));
        return decode_words(&words);
    }
    let mut v3 = [0u8; LEGACY_V3_LEN];
    if read_exact_at_file(f, &mut v3, 0).is_ok() && &v3[0..8] == LEGACY_V3_MAGIC {
        let mut s = StatsSnapshot { enabled: v3[8] != 0, ..StatsSnapshot::default() };
        for (i, slot) in s.c.iter_mut().enumerate() {
            *slot = le_u64(&v3, 16 + i * 8);
        }
        return s;
    }
    StatsSnapshot::default()
}

fn encode_stats(cur: &StatsSnapshot) -> [u8; STATS_LEN] {
    let mut words = [0u64; STATS_WORDS];
    words[0] = u64::from_le_bytes(*STATS_MAGIC);
    words[1] = u64::from(cur.enabled);
    for (i, &val) in cur.c.iter().enumerate() {
        words[WORD_COUNTERS_BASE + i] = val;
    }
    words[WORD_EXPLICIT_RUNS] = cur.explicit_runs;
    words[WORD_SHIM_RUNS] = cur.shim_runs;
    words[WORD_OVERFLOW_RUNS] = cur.overflow_runs;
    words[WORD_OVERFLOW_SAVED] = cur.overflow_saved;
    for (b, &(runs, saved)) in cur.buckets.iter().enumerate() {
        words[WORD_BUCKETS_BASE + b * 2] = runs;
        words[WORD_BUCKETS_BASE + b * 2 + 1] = saved;
    }
    for p in &cur.projects {
        if p.key_hash < 2 || p.runs == 0 {
            continue;
        }
        let start = (p.key_hash as usize) % PROJ_SLOTS;
        let free = (0..PROJ_PROBES)
            .map(|step| WORD_PROJECTS_BASE + (start + step) % PROJ_SLOTS * 8)
            .find(|&base| words[base] == 0 || words[base] == p.key_hash);
        let Some(base) = free else {
            words[WORD_OVERFLOW_RUNS] = words[WORD_OVERFLOW_RUNS].saturating_add(p.runs);
            words[WORD_OVERFLOW_SAVED] = words[WORD_OVERFLOW_SAVED].saturating_add(p.saved_bytes);
            continue;
        };
        words[base] = p.key_hash;
        words[base + 1] = words[base + 1].saturating_add(p.runs);
        words[base + 2] = words[base + 2].saturating_add(p.shim_runs);
        words[base + 3] = words[base + 3].saturating_add(p.saved_bytes);
        words[base + 4..base + 8].copy_from_slice(&pack_name_words(&p.name));
    }
    let mut out = [0u8; STATS_LEN];
    for (i, &w) in words.iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
    }
    out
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
    bucket: StatsBucket,
    raw_bytes: u64,
    distilled_bytes: u64,
    passed: bool,
    wrapper_overhead_us: u64,
) {
    PENDING[IDX_RUNS_TOTAL].fetch_add(1, Ordering::Relaxed);
    PENDING_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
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
    let b = bucket as usize;
    PENDING_BUCKET_RUNS[b].fetch_add(1, Ordering::Relaxed);
    let saved = raw_bytes.saturating_sub(distilled_bytes);
    if saved != 0 {
        PENDING_BUCKET_SAVED[b].fetch_add(saved, Ordering::Relaxed);
    }
    HAS_PENDING.store(true, Ordering::Release);
}

#[inline]
pub(crate) fn record_singleflight_follower(saved_ms: u64) {
    PENDING[IDX_SF_FOLLOWERS].fetch_add(1, Ordering::Relaxed);
    PENDING_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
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

fn record_project_atomic(
    words: &[AtomicU64],
    key_hash: u64,
    name: &str,
    invocations: u64,
    shim_invocations: u64,
    saved_bytes: u64,
) {
    let start = (key_hash as usize) % PROJ_SLOTS;
    for step in 0..PROJ_PROBES {
        let slot = (start + step) % PROJ_SLOTS;
        let base = WORD_PROJECTS_BASE + slot * 8;
        let cur = words[base].load(Ordering::Acquire);
        if cur == key_hash {
            words[base + 1].fetch_add(invocations, Ordering::Relaxed);
            if shim_invocations != 0 {
                words[base + 2].fetch_add(shim_invocations, Ordering::Relaxed);
            }
            if saved_bytes != 0 {
                words[base + 3].fetch_add(saved_bytes, Ordering::Relaxed);
            }
            return;
        }
        if cur == 0 {
            match words[base].compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    let nw = pack_name_words(name);
                    for (j, &v) in nw.iter().enumerate() {
                        words[base + 4 + j].store(v, Ordering::Relaxed);
                    }
                    words[base + 1].fetch_add(invocations, Ordering::Relaxed);
                    if shim_invocations != 0 {
                        words[base + 2].fetch_add(shim_invocations, Ordering::Relaxed);
                    }
                    if saved_bytes != 0 {
                        words[base + 3].fetch_add(saved_bytes, Ordering::Relaxed);
                    }
                    words[base].store(key_hash, Ordering::Release);
                    return;
                }
                Err(mut actual) => {
                    for _ in 0..64 {
                        if actual != 1 {
                            break;
                        }
                        core::hint::spin_loop();
                        actual = words[base].load(Ordering::Acquire);
                    }
                    if actual == key_hash {
                        words[base + 1].fetch_add(invocations, Ordering::Relaxed);
                        if shim_invocations != 0 {
                            words[base + 2].fetch_add(shim_invocations, Ordering::Relaxed);
                        }
                        if saved_bytes != 0 {
                            words[base + 3].fetch_add(saved_bytes, Ordering::Relaxed);
                        }
                        return;
                    }
                }
            }
        }
    }
    words[WORD_OVERFLOW_RUNS].fetch_add(invocations, Ordering::Relaxed);
    if saved_bytes != 0 {
        words[WORD_OVERFLOW_SAVED].fetch_add(saved_bytes, Ordering::Relaxed);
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
    let invocations = PENDING_INVOCATIONS.swap(0, Ordering::Relaxed);
    any |= invocations != 0;
    let mut bucket_runs = [0u64; NUM_BUCKETS];
    let mut bucket_saved = [0u64; NUM_BUCKETS];
    for b in 0..NUM_BUCKETS {
        bucket_runs[b] = PENDING_BUCKET_RUNS[b].swap(0, Ordering::Relaxed);
        bucket_saved[b] = PENDING_BUCKET_SAVED[b].swap(0, Ordering::Relaxed);
        any |= bucket_runs[b] != 0 || bucket_saved[b] != 0;
    }
    if !any || stats_disabled_by_env() {
        return;
    }
    let Some(p) = stats_path() else { return };
    let Some((ro, meta)) = open_private_ro_meta(&p) else { return };
    let mut hdr = [0u8; 16];
    if meta.len() < LEGACY_V3_LEN as u64
        || read_exact_at_file(&ro, &mut hdr, 0).is_err()
        || hdr[8] == 0
    {
        return;
    }
    let is_v4 = meta.len() >= STATS_LEN as u64 && &hdr[0..8] == STATS_MAGIC;
    drop(ro);

    let via_shim = INVOKED_VIA_SHIM.load(Ordering::Relaxed);
    let (exp_add, shim_add) = if via_shim { (0, invocations) } else { (invocations, 0) };
    let proj_saved = deltas[IDX_RAW_BYTES].saturating_sub(deltas[IDX_DISTILLED_BYTES]);
    let proj = if invocations != 0 { crate::cache::resolve_project_identity() } else { None };

    if is_v4
        && cfg!(target_endian = "little")
        && let Ok(rw) = open_private_rw(&p, false)
        && is_local_mmap_safe_fs(&rw, &p)
        && with_shared_stats_words(&rw, true, |words| {
            let ok = words[0].load(Ordering::Acquire) == u64::from_le_bytes(*STATS_MAGIC)
                && (words[1].load(Ordering::Acquire) & 0xff) != 0;
            if ok {
                for (i, &d) in deltas.iter().enumerate() {
                    if d != 0 {
                        words[WORD_COUNTERS_BASE + i].fetch_add(d, Ordering::Relaxed);
                    }
                }
                if exp_add != 0 {
                    words[WORD_EXPLICIT_RUNS].fetch_add(exp_add, Ordering::Relaxed);
                }
                if shim_add != 0 {
                    words[WORD_SHIM_RUNS].fetch_add(shim_add, Ordering::Relaxed);
                }
                for b in 0..NUM_BUCKETS {
                    if bucket_runs[b] != 0 {
                        words[WORD_BUCKETS_BASE + b * 2]
                            .fetch_add(bucket_runs[b], Ordering::Relaxed);
                    }
                    if bucket_saved[b] != 0 {
                        words[WORD_BUCKETS_BASE + b * 2 + 1]
                            .fetch_add(bucket_saved[b], Ordering::Relaxed);
                    }
                }
                if let Some((kh, ref pname)) = proj {
                    record_project_atomic(words, kh, pname, invocations, shim_add, proj_saved);
                }
            }
            ok
        }) == Some(true)
    {
        return;
    }

    let _ = rewrite_stats_locked(|s| {
        if !s.enabled {
            return;
        }
        for (slot, &d) in s.c.iter_mut().zip(&deltas) {
            *slot = slot.saturating_add(d);
        }
        s.explicit_runs = s.explicit_runs.saturating_add(exp_add);
        s.shim_runs = s.shim_runs.saturating_add(shim_add);
        for b in 0..NUM_BUCKETS {
            s.buckets[b].0 = s.buckets[b].0.saturating_add(bucket_runs[b]);
            s.buckets[b].1 = s.buckets[b].1.saturating_add(bucket_saved[b]);
        }
        if let Some((kh, ref pname)) = proj {
            if let Some(existing) = s.projects.iter_mut().find(|x| x.key_hash == kh) {
                existing.runs = existing.runs.saturating_add(invocations);
                existing.shim_runs = existing.shim_runs.saturating_add(shim_add);
                existing.saved_bytes = existing.saved_bytes.saturating_add(proj_saved);
            } else if s.projects.len() < PROJ_SLOTS {
                s.projects.push(ProjectSlot {
                    key_hash: kh,
                    runs: invocations,
                    shim_runs: shim_add,
                    saved_bytes: proj_saved,
                    name: pname.clone(),
                });
            } else {
                s.overflow_runs = s.overflow_runs.saturating_add(invocations);
                s.overflow_saved = s.overflow_saved.saturating_add(proj_saved);
            }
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
        let res = f(core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_WORDS));
        // No unified buffer cache: without this, `pread` and other processes could see old counters.
        #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
        if writable {
            let _ = libc::msync(ptr, STATS_LEN, libc::MS_SYNC);
        }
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
            .then(|| f(core::slice::from_raw_parts(ptr.cast::<AtomicU64>(), STATS_WORDS)));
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
            (read(0) == u64::from_le_bytes(*STATS_MAGIC)).then(|| {
                let raw_words: [u64; STATS_WORDS] = core::array::from_fn(read);
                decode_words(&raw_words)
            })
        })
    {
        return snap;
    }
    decode_stats_file(&f)
}

/// Opens `stats.bin` under the exclusive lock that every whole-file rewrite holds.
fn open_stats_locked() -> Option<(File, PathBuf, File)> {
    let v1 = cache_v1_dir_ref()?;
    let lock = open_private_rw(&v1.join("stats.lock"), false).ok()?;
    if !try_lock_bounded(&lock, Duration::from_secs(2)) {
        return None;
    }
    let path = v1.join("stats.bin");
    Some((open_private_rw(&path, false).ok()?, path, lock))
}

fn rewrite_stats(file: &File, f: impl FnOnce(&mut StatsSnapshot)) -> bool {
    let mut cur = decode_stats_file(file);
    f(&mut cur);
    write_all_at_file(file, &encode_stats(&cur), 0).is_ok()
}

fn rewrite_stats_locked(f: impl FnOnce(&mut StatsSnapshot)) -> bool {
    open_stats_locked().is_some_and(|(file, _, _lock)| rewrite_stats(&file, f))
}

/// Applies a settings change through the shared atomics when the file can be mapped, because runs
/// record there without the lock and a whole-file rewrite would undo theirs.
fn change_stats(
    on_words: impl FnOnce(&[AtomicU64]),
    on_snapshot: impl FnOnce(&mut StatsSnapshot),
) -> bool {
    let Some((file, path, _lock)) = open_stats_locked() else { return false };
    let mut magic = [0u8; 8];
    let mapped = cfg!(target_endian = "little")
        && file.metadata().is_ok_and(|m| m.len() >= STATS_LEN as u64)
        && read_exact_at_file(&file, &mut magic, 0).is_ok()
        && &magic == STATS_MAGIC
        && is_local_mmap_safe_fs(&file, &path)
        && with_shared_stats_words(&file, true, on_words).is_some();
    mapped || rewrite_stats(&file, on_snapshot)
}

#[cold]
pub(crate) fn run_stats_cli(cmd: StatsCmd) -> i32 {
    flush_pending_stats();
    match cmd {
        StatsCmd::Enable => {
            if !change_stats(|w| w[1].store(1, Ordering::Release), |s| s.enabled = true) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed writing stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics enabled");
            0
        }
        StatsCmd::Disable => {
            if !change_stats(|w| w[1].store(0, Ordering::Release), |s| s.enabled = false) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed updating stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics disabled");
            0
        }
        StatsCmd::Reset => {
            if !change_stats(
                |words| {
                    words[WORD_COUNTERS_BASE..].iter().for_each(|w| w.store(0, Ordering::Release))
                },
                |s| *s = StatsSnapshot { enabled: s.enabled, ..StatsSnapshot::default() },
            ) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed resetting stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: counters reset");
            0
        }
        StatsCmd::Show { json } => {
            use std::fmt::Write as _;
            let mut s = load_stats();
            s.projects.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.name.cmp(&b.name)));
            let mut active_buckets: Vec<(&'static str, u64, u64)> = s
                .buckets
                .iter()
                .enumerate()
                .filter(|(_, (runs, _))| *runs > 0)
                .map(|(i, &(runs, saved))| (StatsBucket::ALL_LABELS[i], runs, saved))
                .collect();
            active_buckets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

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
            let sum_proj_shim: u64 = s.projects.iter().map(|p| p.shim_runs).sum();
            let overflow_shim = s.shim_runs.saturating_sub(sum_proj_shim).min(s.overflow_runs);
            let overflow_exp = s.overflow_runs.saturating_sub(overflow_shim);
            let env_off = stats_disabled_by_env();
            let eff_enabled = s.enabled && !env_off;
            let mut out = String::with_capacity(1024);
            if json {
                let mut pct_s = String::with_capacity(8);
                write_fixed_2dp(&mut pct_s, pct_hundredths);
                let mut by_runner_json = String::from("[");
                for (idx, (lbl, runs, saved)) in active_buckets.iter().enumerate() {
                    if idx > 0 {
                        by_runner_json.push(',');
                    }
                    let _ = write!(
                        by_runner_json,
                        "{{\"runner\":\"{}\",\"runs\":{runs},\"saved_bytes\":{saved},\"est_tokens_saved\":{}}}",
                        json_escape(lbl),
                        saved / 4
                    );
                }
                by_runner_json.push(']');

                let mut by_proj_json = String::from("[");
                for (idx, p) in s.projects.iter().enumerate() {
                    if idx > 0 {
                        by_proj_json.push(',');
                    }
                    let exp = p.runs.saturating_sub(p.shim_runs);
                    let _ = write!(
                        by_proj_json,
                        "{{\"project\":\"{}\",\"runs\":{},\"explicit_runs\":{exp},\"shim_runs\":{},\"saved_bytes\":{},\"est_tokens_saved\":{}}}",
                        json_escape(&p.name),
                        p.runs,
                        p.shim_runs,
                        p.saved_bytes,
                        p.saved_bytes / 4
                    );
                }
                if s.overflow_runs > 0 {
                    if !s.projects.is_empty() {
                        by_proj_json.push(',');
                    }
                    let _ = write!(
                        by_proj_json,
                        "{{\"project\":\"other\",\"runs\":{},\"explicit_runs\":{overflow_exp},\"shim_runs\":{overflow_shim},\"saved_bytes\":{},\"est_tokens_saved\":{}}}",
                        s.overflow_runs,
                        s.overflow_saved,
                        s.overflow_saved / 4
                    );
                }
                by_proj_json.push(']');

                let _ = writeln!(
                    out,
                    "{{\"enabled\":{},\"runs\":{},\"passed\":{},\"explicit_runs\":{},\"shim_runs\":{},\"raw_bytes\":{},\"distilled_bytes\":{},\"saved_bytes\":{},\"est_tokens_saved\":{},\"reduction_pct\":{pct_s},\"singleflight_coalesced\":{},\"singleflight_saved_ms\":{},\"orphan_reaps\":{},\"check_cache_hits\":{},\"check_units_run\":{},\"quick_runs\":{},\"quick_tests_skipped\":{},\"index_stat_hits\":{},\"index_blob_reads\":{},\"avg_wrapper_overhead_us\":{avg_overhead_us},\"by_runner\":{by_runner_json},\"by_project\":{by_proj_json}}}",
                    eff_enabled,
                    c[IDX_RUNS_TOTAL],
                    c[IDX_RUNS_PASSED],
                    s.explicit_runs,
                    s.shim_runs,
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
                let st = if env_off {
                    "disabled via env override"
                } else if s.enabled {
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
                    "ztest local stats ({st})\n  distilled runs         : {} ({} green, avg {avg_overhead_us} us wrapper CPU)\n  invocation mode        : {} explicit ztest, {} automatic stand-in\n  output distilled       : {raw_mib} MiB -> {dist_mib} MiB ({pct_1dp}% saved, ~{} tokens)\n  singleflight coalesced : {} ({sf_sec}s duplicate runner time saved)\n  orphan groups reaped   : {}\n  check cache hits       : {} ({} uncached units executed)\n  quick selection        : {} run(s), {} unaffected test target(s) skipped\n  index metadata reuse   : {} zero-read stat hit(s), {} blob read(s)",
                    c[IDX_RUNS_TOTAL],
                    c[IDX_RUNS_PASSED],
                    s.explicit_runs,
                    s.shim_runs,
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
                if !active_buckets.is_empty() {
                    out.push_str("  by runner              : ");
                    for (idx, (lbl, runs, saved)) in active_buckets.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(", ");
                        }
                        let _ = write!(
                            out,
                            "{lbl} {runs} (~{} tok)",
                            crate::distill::format_thousands(saved / 4)
                        );
                    }
                    out.push('\n');
                }
                if !s.projects.is_empty() || s.overflow_runs > 0 {
                    out.push_str("  by project             : ");
                    for (idx, p) in s.projects.iter().enumerate() {
                        if idx > 0 {
                            out.push_str(", ");
                        }
                        let exp = p.runs.saturating_sub(p.shim_runs);
                        let _ = write!(
                            out,
                            "{} {} ({} auto / {exp} explicit, ~{} tok)",
                            p.name,
                            p.runs,
                            p.shim_runs,
                            crate::distill::format_thousands(p.saved_bytes / 4)
                        );
                    }
                    if s.overflow_runs > 0 {
                        if !s.projects.is_empty() {
                            out.push_str(", ");
                        }
                        let _ = write!(
                            out,
                            "other {} ({overflow_shim} auto / {overflow_exp} explicit, ~{} tok)",
                            s.overflow_runs,
                            crate::distill::format_thousands(s.overflow_saved / 4)
                        );
                    }
                    out.push('\n');
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_name_words_never_splits_multibyte_utf8_at_31_byte_boundary() {
        for pad in 0..=4 {
            let mut s = "x".repeat(28 + pad);
            s.push('🔥');
            s.push_str("tail");
            let unpacked = unpack_name_words(pack_name_words(&s));
            assert!(!unpacked.contains('\u{fffd}'), "corrupted UTF-8 for pad={pad}: {unpacked:?}");
            assert!(s.starts_with(&unpacked), "unexpected prefix {unpacked:?} for {s:?}");
            assert!(unpacked.len() <= 31);
        }
    }
}
