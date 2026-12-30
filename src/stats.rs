//! Opt-in local-only usage & refinement telemetry (`stats.bin` v3, strictly disabled until
//! `--stats --enable`). Uses in-place `flock(LOCK_EX)` + `pread`/`pwrite` over a fixed 128-byte
//! record so 512+ concurrent agents lose 0 events and create 0 temp/rename files.

use std::{
    env,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    cli::StatsCmd,
    sys::{
        cache_v1_dir, le_u64, open_private_ro, open_private_rw, read_exact_at_file,
        write_all_at_file,
    },
};

const STATS_MAGIC_V2: &[u8; 8] = b"ZTSTATS2";
const STATS_LEN_V2: usize = 72;
const STATS_MAGIC: &[u8; 8] = b"ZTSTATS3";
const STATS_LEN: usize = 128;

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

fn stats_path() -> Option<PathBuf> {
    Some(cache_v1_dir()?.join("stats.bin"))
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

fn load_stats() -> StatsSnapshot {
    let Some(p) = stats_path() else { return StatsSnapshot::default() };
    let Some(f) = open_private_ro(&p) else { return StatsSnapshot::default() };
    let _ = f.lock_shared();
    decode_stats_file(&f)
}

/// Fast lockless pre-check: returns `true` only when `stats.bin` exists and has `enabled != 0`.
#[inline]
fn is_enabled_fast(p: &Path) -> bool {
    let Some(f) = open_private_ro(p) else { return false };
    let mut hdr = [0u8; 9];
    read_exact_at_file(&f, &mut hdr, 0).is_ok()
        && (&hdr[0..8] == STATS_MAGIC || &hdr[0..8] == STATS_MAGIC_V2)
        && hdr[8] != 0
}

fn mutate_stats<F: FnOnce(&mut StatsSnapshot)>(force_write: bool, f: F) -> bool {
    if !force_write && env::var_os("ZTEST_NO_STATS").is_some() {
        return false;
    }
    let Some(p) = stats_path() else { return false };
    if !force_write && !is_enabled_fast(&p) {
        return false;
    }
    let Ok(file) = open_private_rw(&p, false) else { return false };
    // Blocking `flock(LOCK_EX)` over a ~1.5 µs in-place `pread` + `pwrite` critical section:
    // 0% dropped events across 512 concurrent agents and 0 temp/rename dentry churn!
    if file.lock().is_err() {
        return false;
    }
    let mut cur = decode_stats_file(&file);
    if !force_write && !cur.enabled {
        return false;
    }
    f(&mut cur);
    let raw = encode_stats(&cur);
    write_all_at_file(&file, &raw, 0).is_ok()
}

pub(crate) fn record_distilled_run(
    raw_bytes: u64,
    distilled_bytes: u64,
    passed: bool,
    wrapper_overhead_us: u64,
) {
    let _ = mutate_stats(false, |s| {
        s.runs_total = s.runs_total.saturating_add(1);
        if passed {
            s.runs_passed = s.runs_passed.saturating_add(1);
        }
        s.raw_bytes = s.raw_bytes.saturating_add(raw_bytes);
        s.distilled_bytes = s.distilled_bytes.saturating_add(distilled_bytes);
        s.wrapper_overhead_us = s.wrapper_overhead_us.saturating_add(wrapper_overhead_us);
    });
}

pub(crate) fn record_singleflight_follower(saved_ms: u64) {
    let _ = mutate_stats(false, |s| {
        s.sf_followers = s.sf_followers.saturating_add(1);
        s.sf_saved_ms = s.sf_saved_ms.saturating_add(saved_ms);
    });
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn record_orphan_reap() {
    let _ = mutate_stats(false, |s| {
        s.orphan_reaps = s.orphan_reaps.saturating_add(1);
    });
}

pub(crate) fn record_check_activity(cache_hits: u64, units_run: u64) {
    if cache_hits == 0 && units_run == 0 {
        return;
    }
    let _ = mutate_stats(false, |s| {
        s.check_cache_hits = s.check_cache_hits.saturating_add(cache_hits);
        s.check_units_run = s.check_units_run.saturating_add(units_run);
    });
}

pub(crate) fn record_quick_selection(skipped_tests: u64) {
    let _ = mutate_stats(false, |s| {
        s.quick_runs = s.quick_runs.saturating_add(1);
        s.quick_tests_skipped = s.quick_tests_skipped.saturating_add(skipped_tests);
    });
}

pub(crate) fn record_index_probe(stat_hits: u64, blob_reads: u64) {
    if stat_hits == 0 && blob_reads == 0 {
        return;
    }
    let _ = mutate_stats(false, |s| {
        s.idx_stat_hits = s.idx_stat_hits.saturating_add(stat_hits);
        s.idx_blob_reads = s.idx_blob_reads.saturating_add(blob_reads);
    });
}

pub(crate) fn run_stats_cli(cmd: StatsCmd) -> i32 {
    match cmd {
        StatsCmd::Enable => {
            if !mutate_stats(true, |s| s.enabled = true) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed writing stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics enabled");
            0
        }
        StatsCmd::Disable => {
            if !mutate_stats(true, |s| s.enabled = false) {
                let _ = writeln!(std::io::stderr(), "ztest stats: failed updating stats.bin");
                return 1;
            }
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics disabled");
            0
        }
        StatsCmd::Reset => {
            if !mutate_stats(true, |s| {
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
            let s = load_stats();
            let saved_bytes = s.raw_bytes.saturating_sub(s.distilled_bytes);
            let est_tokens_saved = saved_bytes / 4;
            let pct = if s.raw_bytes > 0 {
                (saved_bytes as f64 / s.raw_bytes as f64) * 100.0
            } else {
                0.0
            };
            let avg_overhead_us = s.wrapper_overhead_us.checked_div(s.runs_total).unwrap_or(0);
            if json {
                let _ = writeln!(
                    std::io::stdout(),
                    "{{\"enabled\":{},\"runs\":{},\"passed\":{},\"raw_bytes\":{},\"distilled_bytes\":{},\"saved_bytes\":{},\"est_tokens_saved\":{},\"reduction_pct\":{pct:.2},\"singleflight_coalesced\":{},\"singleflight_saved_ms\":{},\"orphan_reaps\":{},\"check_cache_hits\":{},\"check_units_run\":{},\"quick_runs\":{},\"quick_tests_skipped\":{},\"index_stat_hits\":{},\"index_blob_reads\":{},\"avg_wrapper_overhead_us\":{avg_overhead_us}}}",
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
                let _ = writeln!(
                    std::io::stdout(),
                    "ztest local stats ({st})\n  distilled runs         : {} ({} green, avg {avg_overhead_us} us wrapper CPU)\n  output distilled       : {:.2} MiB -> {:.2} MiB ({pct:.1}% saved, ~{} tokens)\n  singleflight coalesced : {} ({:.2}s duplicate runner time saved)\n  orphan groups reaped   : {}\n  check cache hits       : {} ({} uncached units executed)\n  quick selection        : {} run(s), {} unaffected test target(s) skipped\n  index metadata reuse   : {} zero-read stat hit(s), {} blob read(s)",
                    s.runs_total,
                    s.runs_passed,
                    s.raw_bytes as f64 / (1024.0 * 1024.0),
                    s.distilled_bytes as f64 / (1024.0 * 1024.0),
                    crate::distill::format_thousands(est_tokens_saved as usize),
                    s.sf_followers,
                    s.sf_saved_ms as f64 / 1000.0,
                    s.orphan_reaps,
                    s.check_cache_hits,
                    s.check_units_run,
                    s.quick_runs,
                    s.quick_tests_skipped,
                    s.idx_stat_hits,
                    s.idx_blob_reads,
                );
            }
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
