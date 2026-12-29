//! Opt-in local-only usage metrics (`stats.bin`, strictly disabled until `--stats --enable`).

use std::{
    env, fs,
    io::{Read, Write},
    path::PathBuf,
};

use crate::{
    cli::StatsCmd,
    sys::{
        atomic_write_private, cache_v1_dir, create_private_dir_all, le_u64, open_private_ro,
        open_private_rw,
    },
};

const STATS_MAGIC: &[u8; 8] = b"ZTSTATS2";
const STATS_LEN: usize = 72;

#[derive(Default, Clone, Copy)]
struct StatsSnapshot {
    enabled: bool,
    runs_total: u64,
    runs_passed: u64,
    raw_bytes: u64,
    distilled_bytes: u64,
    sf_followers: u64,
    orphan_reaps: u64,
    check_cache_hits: u64,
}

fn stats_path() -> Option<PathBuf> {
    Some(cache_v1_dir()?.join("stats.bin"))
}

fn load_stats() -> StatsSnapshot {
    let Some(p) = stats_path() else { return StatsSnapshot::default() };
    let Some(mut f) = open_private_ro(&p) else { return StatsSnapshot::default() };
    let mut b = [0u8; STATS_LEN];
    if f.read_exact(&mut b).is_err() || &b[0..8] != STATS_MAGIC {
        return StatsSnapshot::default();
    }
    StatsSnapshot {
        enabled: b[8] != 0,
        runs_total: le_u64(&b, 16),
        runs_passed: le_u64(&b, 24),
        raw_bytes: le_u64(&b, 32),
        distilled_bytes: le_u64(&b, 40),
        sf_followers: le_u64(&b, 48),
        orphan_reaps: le_u64(&b, 56),
        check_cache_hits: le_u64(&b, 64),
    }
}

fn mutate_stats<F: FnOnce(&mut StatsSnapshot)>(force_write: bool, f: F) {
    if env::var_os("ZTEST_NO_STATS").is_some() && !force_write {
        return;
    }
    let Some(p) = stats_path() else { return };
    if !force_write && !p.is_file() {
        return;
    }
    let Some(dir) = p.parent() else { return };
    let _ = create_private_dir_all(dir);
    let Ok(lock) = open_private_rw(&dir.join("stats.lock"), false) else { return };
    if lock.try_lock().is_err() {
        return;
    }
    let mut cur = load_stats();
    if !force_write && !cur.enabled {
        return;
    }
    f(&mut cur);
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
    let _ = atomic_write_private(&p, "st", &b);
}

pub(crate) fn record_distilled_run(raw_bytes: u64, distilled_bytes: u64, passed: bool) {
    mutate_stats(false, |s| {
        s.runs_total = s.runs_total.saturating_add(1);
        if passed {
            s.runs_passed = s.runs_passed.saturating_add(1);
        }
        s.raw_bytes = s.raw_bytes.saturating_add(raw_bytes);
        s.distilled_bytes = s.distilled_bytes.saturating_add(distilled_bytes);
    });
}

pub(crate) fn record_singleflight_follower() {
    mutate_stats(false, |s| {
        s.sf_followers = s.sf_followers.saturating_add(1);
    });
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn record_orphan_reap() {
    mutate_stats(false, |s| {
        s.orphan_reaps = s.orphan_reaps.saturating_add(1);
    });
}

pub(crate) fn record_check_cache_hits(n: u64) {
    mutate_stats(false, |s| {
        s.check_cache_hits = s.check_cache_hits.saturating_add(n);
    });
}

pub(crate) fn run_stats_cli(cmd: StatsCmd) -> i32 {
    match cmd {
        StatsCmd::Enable => {
            mutate_stats(true, |s| s.enabled = true);
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics enabled");
            0
        }
        StatsCmd::Disable => {
            mutate_stats(true, |s| s.enabled = false);
            let _ = writeln!(std::io::stdout(), "ztest stats: local metrics disabled");
            0
        }
        StatsCmd::Reset => {
            if let Some(p) = stats_path() {
                let was_enabled = load_stats().enabled;
                let _ = fs::remove_file(&p);
                if was_enabled {
                    mutate_stats(true, |s| s.enabled = true);
                }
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
            if json {
                let _ = writeln!(
                    std::io::stdout(),
                    "{{\"enabled\":{},\"runs\":{},\"passed\":{},\"raw_bytes\":{},\"distilled_bytes\":{},\"saved_bytes\":{},\"est_tokens_saved\":{},\"reduction_pct\":{pct:.2},\"singleflight_coalesced\":{},\"orphan_reaps\":{},\"check_cache_hits\":{}}}",
                    s.enabled,
                    s.runs_total,
                    s.runs_passed,
                    s.raw_bytes,
                    s.distilled_bytes,
                    saved_bytes,
                    est_tokens_saved,
                    s.sf_followers,
                    s.orphan_reaps,
                    s.check_cache_hits
                );
            } else {
                let st = if s.enabled {
                    "enabled (local-only)"
                } else {
                    "disabled (run `ztest --stats --enable` to opt in)"
                };
                let _ = writeln!(
                    std::io::stdout(),
                    "ztest local stats ({st})\n  distilled runs         : {} ({} green)\n  output distilled       : {:.2} MiB -> {:.2} MiB ({pct:.1}% saved, ~{} tokens)\n  singleflight coalesced : {}\n  orphan groups reaped   : {}\n  check cache hits       : {}",
                    s.runs_total,
                    s.runs_passed,
                    s.raw_bytes as f64 / (1024.0 * 1024.0),
                    s.distilled_bytes as f64 / (1024.0 * 1024.0),
                    crate::distill::format_thousands(est_tokens_saved as usize),
                    s.sf_followers,
                    s.orphan_reaps,
                    s.check_cache_hits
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
