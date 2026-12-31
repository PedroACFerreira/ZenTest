//! Streaming lossless-on-failure test/build output distiller, raw spillover log store
//! (`~/.cache/ztest/runs/<run_id>.log`), zero-hash-on-repeat warning deduplicator, and
//! internal runner frame condenser.

pub(crate) mod go;
pub(crate) mod js;
pub(crate) mod python;
pub(crate) mod rust;

use std::{
    collections::{HashSet, VecDeque},
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    hash::{BuildHasherDefault, Hasher},
    io::{BufWriter, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU16, Ordering},
    time::{Duration, Instant, SystemTime},
};

use crate::{
    auth::fast_hash64,
    cache::WorkspaceIdentity,
    cli::RunnerKind,
    guard::{
        direct_exec_tool, run_supervised_streaming,
        singleflight::{SingleflightAcquire, acquire_singleflight},
        write_stdout_patient,
    },
    simd::{
        FLAG_HAS_BS_BEL, FLAG_HAS_CR, FLAG_HAS_HI, LINE_BATCH_CAP, LineDesc, NO_CTL,
        SCAN_WINDOW_MAX, fast_has_visible_bytes, fast_validate_utf8, find_byte,
        find_effective_cr_start, find_newline, has_osc_dcs_introducer,
        has_visible_bytes_after_escapes, rfind_byte, sanitize_ansi_only, sanitize_line,
        sanitize_line_at, scan_lines_batch, strip_leading_erase_line,
    },
    sys::{
        atomic_replace_file, atomic_write_private, ensure_private_dir_cached, now_epoch_millis,
        open_private_rw, open_private_temp, os_csprng_u64, runs_dir_ref,
        stdin_is_piped_or_nonempty, write_fixed_2dp,
    },
};

pub(crate) const MAX_SINGLE_RAW_LOG_BYTES: usize = 64 * 1024 * 1024;
const MAX_RUNS_RING_BYTES: u64 = 512 * 1024 * 1024;
const RUNS_TTL_SECS: u64 = 24 * 3600;
const MAX_PARTIAL_LINE_BYTES: usize = 256 * 1024;
const MAX_DIAG_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const OVERFLOW_ANCHORS_MAX_BYTES: usize = 64 * 1024;
const CRASH_TAIL_RING_LINES: usize = 256;
const CRASH_TAIL_MAX_BYTES: usize = 256 * 1024;
const PASSTHROUGH_HEAD_MAX_LINES: usize = 2_048;
const PASSTHROUGH_HEAD_MAX_BYTES: usize = 512 * 1024;
const PASSTHROUGH_TAIL_MAX_LINES: usize = 1_024;
const PASSTHROUGH_TAIL_MAX_BYTES: usize = 256 * 1024;
const GENERIC_MID_FAILURES_MAX_BYTES: usize = 256 * 1024;

static RUN_SEQ: AtomicU16 = AtomicU16::new(1);

/// Identity hasher for already well-mixed `fast_hash64` keys (`0` redundant SipHash-1-3 rounds!).
#[derive(Default)]
pub(crate) struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        if let Ok(arr) = bytes.try_into() {
            self.0 = u64::from_ne_bytes(arr);
        }
    }
    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

pub(crate) type FastU64Set = HashSet<u64, BuildHasherDefault<IdentityU64Hasher>>;

#[derive(Default)]
pub(crate) struct DistillAccumulator {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub go_pkgs_passed: usize,
    pub folded_lines: usize,
    pub diag_buf: String,
    pub diag_line_count: usize,
    pub diag_line_hashes: FastU64Set,
    pub diag_capped: bool,
    pub last_diag_blank: bool,
    pub failed_targets: Vec<String>,
    pub failed_target_set: HashSet<String>,
    pub warnings: WarningDeduper,
    pub stack: StackCondenser,
    pub crash_tail: VecDeque<String>,
    pub crash_tail_bytes: usize,
    pub overflow_anchors: VecDeque<String>,
    pub overflow_anchors_bytes: usize,
    pub passthrough_head: Vec<String>,
    pub passthrough_head_bytes: usize,
    pub passthrough_tail: VecDeque<String>,
    pub passthrough_tail_bytes: usize,
    pub passthrough_omitted: usize,
    pub generic_mid_failures: Vec<String>,
    pub generic_mid_bytes: usize,
    pub generic_mid_ctx_rem: u8,
    pub saw_structured_summary: bool,
    pub elide_overlong: bool,
    pub fixed_note: Option<String>,
}

impl DistillAccumulator {
    pub(crate) fn push_diag(&mut self, line: &str) {
        if line.trim_ascii().is_empty() {
            if self.diag_buf.is_empty() || self.last_diag_blank {
                return;
            }
            self.last_diag_blank = true;
        } else {
            self.last_diag_blank = false;
        }
        let elided_owned = if self.elide_overlong && line.len() > 1_200 {
            elide_overlong_diag_line(line)
        } else {
            None
        };
        let line = match &elided_owned {
            Some(s) => {
                self.folded_lines += 1;
                s.as_str()
            }
            None => line,
        };
        if self.diag_buf.len() < MAX_DIAG_BUFFER_BYTES {
            if self.diag_buf.capacity() == 0 {
                self.diag_buf.reserve(4096);
            }
            // Bound single-line slice to remaining budget so a single multi-MiB line cannot overshoot `4 MiB`!
            let rem = MAX_DIAG_BUFFER_BYTES - self.diag_buf.len();
            let slice = if line.len() > rem {
                let mut end = rem;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                &line[..end]
            } else {
                line
            };
            self.diag_buf.push_str(slice);
            self.diag_buf.push('\n');
            self.diag_line_count += 1;
            if self.diag_line_hashes.len() < 16_384 {
                self.diag_line_hashes.insert(fast_hash64(slice.as_bytes()));
            }
            if slice.len() < line.len() && !self.diag_capped {
                self.diag_capped = true;
                self.diag_buf.push_str(
                    "... [diagnostic buffer cap reached; inspect full raw log via `ztest log`]\n",
                );
                self.diag_line_count += 1;
                if is_overflow_anchor(line) {
                    self.push_overflow_anchor(line);
                }
            }
        } else {
            if !self.diag_capped {
                self.diag_capped = true;
                self.diag_buf.push_str(
                    "... [diagnostic buffer cap reached; inspect full raw log via `ztest log`]\n",
                );
                self.diag_line_count += 1;
            }
            if is_overflow_anchor(line) {
                self.push_overflow_anchor(line);
            }
            self.note_non_passing_tail(line);
        }
    }

    #[cold]
    fn push_overflow_anchor(&mut self, line: &str) {
        let capped = if line.len() > 8_192 {
            let mut end = 8_192;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            &line[..end]
        } else {
            line
        };
        let incoming_primary = is_primary_overflow_anchor(capped);
        while self.overflow_anchors_bytes + capped.len() > OVERFLOW_ANCHORS_MAX_BYTES
            && !self.overflow_anchors.is_empty()
        {
            if !incoming_primary
                && self.overflow_anchors.front().is_some_and(|f| is_primary_overflow_anchor(f))
            {
                return;
            }
            if let Some(old) = self.overflow_anchors.pop_front() {
                self.overflow_anchors_bytes = self.overflow_anchors_bytes.saturating_sub(old.len());
            }
        }
        if self.overflow_anchors_bytes + capped.len() <= OVERFLOW_ANCHORS_MAX_BYTES {
            self.overflow_anchors_bytes += capped.len();
            self.overflow_anchors.push_back(capped.to_string());
        }
    }

    #[inline]
    pub(crate) fn has_diag(&self) -> bool {
        self.diag_line_count > 0
    }

    pub(crate) fn push_diag_with_stack_filter(&mut self, line: &str, kind: RunnerKind) {
        if is_internal_runner_frame(line, kind) {
            self.stack.push_internal(line);
        } else {
            self.flush_stack();
            self.push_diag(line);
        }
    }
}

#[cold]
fn elide_overlong_diag_line(line: &str) -> Option<String> {
    let t = line.trim_ascii();
    if t.len() <= 8_192 && crate::tools::is_critical_failure_line_for_elision(t) {
        return None;
    }
    let mut head_end = 384.min(line.len());
    while head_end > 0 && !line.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = line.len().saturating_sub(256);
    while tail_start < line.len() && !line.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start <= head_end + 64 {
        return None;
    }
    let elided = tail_start - head_end;
    let mut out = String::with_capacity(head_end + (line.len() - tail_start) + 40);
    out.push_str(&line[..head_end]);
    let _ = write!(out, " ... [{elided} B elided] ... ");
    out.push_str(&line[tail_start..]);
    Some(out)
}

impl DistillAccumulator {
    #[inline(always)]
    pub(crate) fn flush_stack(&mut self) {
        if !self.stack.is_empty() {
            self.flush_stack_slow();
        }
    }

    #[cold]
    fn flush_stack_slow(&mut self) {
        let mut stack = std::mem::take(&mut self.stack);
        let mut folded = 0usize;
        stack.drain_into(&mut folded, |frame| {
            if self.diag_buf.len() < MAX_DIAG_BUFFER_BYTES {
                self.diag_buf.push_str(frame);
                self.diag_buf.push('\n');
                self.diag_line_count += 1;
                if self.diag_line_hashes.len() < 16_384 {
                    self.diag_line_hashes.insert(fast_hash64(frame.as_bytes()));
                }
            } else {
                self.note_non_passing_tail(frame);
            }
        });
        self.stack = stack;
        self.folded_lines += folded;
    }

    pub(crate) fn record_failed_target(&mut self, target: &str) {
        let trimmed = target.trim_ascii();
        if !trimmed.is_empty()
            && self.failed_targets.len() < 4_096
            && self.failed_target_set.insert(trimmed.to_string())
        {
            self.failed_targets.push(trimmed.to_string());
        }
    }

    pub(crate) fn remove_failed_target(&mut self, target: &str) {
        let trimmed = target.trim_ascii();
        if self.failed_target_set.remove(trimmed) {
            self.failed_targets.retain(|t| t != trimmed);
        }
    }

    /// Zero-allocation steady-state ring buffer: recycles evicted `String` allocations.
    pub(crate) fn note_non_passing_tail(&mut self, line: &str) {
        if line.trim_ascii().is_empty() {
            return;
        }
        let capped_line = if line.len() > 8_192 {
            let mut end = 8_192;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            &line[..end]
        } else {
            line
        };

        while self.crash_tail.len() >= CRASH_TAIL_RING_LINES
            || (self.crash_tail_bytes + capped_line.len() > CRASH_TAIL_MAX_BYTES
                && !self.crash_tail.is_empty())
        {
            if let Some(mut recycled) = self.crash_tail.pop_front() {
                self.crash_tail_bytes = self.crash_tail_bytes.saturating_sub(recycled.len());
                if self.crash_tail.len() < CRASH_TAIL_RING_LINES
                    && self.crash_tail_bytes + capped_line.len() <= CRASH_TAIL_MAX_BYTES
                {
                    recycled.clear();
                    if recycled.capacity() > 8_192 {
                        recycled.shrink_to(4_096);
                    }
                    recycled.push_str(capped_line);
                    self.crash_tail_bytes += recycled.len();
                    self.crash_tail.push_back(recycled);
                    return;
                }
            }
        }
        self.crash_tail_bytes += capped_line.len();
        self.crash_tail.push_back(capped_line.to_string());
    }

    pub(crate) fn push_generic_line(&mut self, line: &str) {
        if self.passthrough_omitted == 0
            && self.passthrough_tail.is_empty()
            && self.passthrough_head.len() < PASSTHROUGH_HEAD_MAX_LINES
            && self.passthrough_head_bytes + line.len() <= PASSTHROUGH_HEAD_MAX_BYTES
        {
            self.passthrough_head_bytes += line.len();
            self.passthrough_head.push(line.to_string());
            return;
        }
        if line.len() > PASSTHROUGH_TAIL_MAX_BYTES {
            let mut end = PASSTHROUGH_TAIL_MAX_BYTES;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            let slice = &line[..end];
            while let Some(old) = self.passthrough_tail.pop_front() {
                self.passthrough_tail_bytes = self.passthrough_tail_bytes.saturating_sub(old.len());
                self.passthrough_omitted += 1;
                self.note_evicted_generic_mid(&old);
            }
            self.passthrough_tail_bytes += slice.len();
            self.passthrough_tail.push_back(slice.to_string());
            return;
        }
        while self.passthrough_tail.len() >= PASSTHROUGH_TAIL_MAX_LINES
            || (self.passthrough_tail_bytes + line.len() > PASSTHROUGH_TAIL_MAX_BYTES
                && !self.passthrough_tail.is_empty())
        {
            if let Some(mut recycled) = self.passthrough_tail.pop_front() {
                self.passthrough_tail_bytes =
                    self.passthrough_tail_bytes.saturating_sub(recycled.len());
                self.passthrough_omitted += 1;
                self.note_evicted_generic_mid(&recycled);
                if self.passthrough_tail.len() < PASSTHROUGH_TAIL_MAX_LINES
                    && self.passthrough_tail_bytes + line.len() <= PASSTHROUGH_TAIL_MAX_BYTES
                {
                    recycled.clear();
                    if recycled.capacity() > 8_192 {
                        recycled.shrink_to(4_096);
                    }
                    recycled.push_str(line);
                    self.passthrough_tail_bytes += recycled.len();
                    self.passthrough_tail.push_back(recycled);
                    return;
                }
            }
        }
        self.passthrough_tail_bytes += line.len();
        self.passthrough_tail.push_back(line.to_string());
    }

    fn note_evicted_generic_mid(&mut self, line: &str) {
        let trimmed = line.trim_ascii();
        if is_generic_failure_marker(trimmed) {
            self.generic_mid_ctx_rem = 6;
        } else if self.generic_mid_ctx_rem > 0 {
            self.generic_mid_ctx_rem -= 1;
        } else {
            return;
        }
        if self.generic_mid_bytes + line.len() <= GENERIC_MID_FAILURES_MAX_BYTES {
            self.generic_mid_bytes += line.len();
            self.generic_mid_failures.push(line.to_string());
        }
    }
}

#[inline]
fn is_overflow_anchor(line: &str) -> bool {
    let t = line.trim_ascii_start();
    t.starts_with("E   ")
        || t.starts_with("--- FAIL:")
        || t.starts_with("FAILED ")
        || t.starts_with("ERROR ")
        || t.starts_with("error[")
        || t.starts_with("error:")
        || t.starts_with("panic:")
        || t.starts_with("fatal error:")
        || t.contains("AssertionError")
        || t.contains("panicked at ")
}

#[inline]
fn is_primary_overflow_anchor(line: &str) -> bool {
    let t = line.trim_ascii_start();
    t.starts_with("--- FAIL:")
        || t.starts_with("FAILED ")
        || t.starts_with("ERROR ")
        || t.starts_with("error[")
        || t.starts_with("panic:")
        || t.starts_with("fatal error:")
        || t.contains("AssertionError")
        || t.contains("panicked at ")
}

#[inline]
fn is_generic_failure_marker(trimmed: &str) -> bool {
    if trimmed.is_empty()
        || trimmed.starts_with("(pass) ")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("√ ")
        || trimmed.starts_with("PASS ")
    {
        return false;
    }
    trimmed.contains("FAIL")
        || trimmed.contains("(fail)")
        || trimmed.contains("ERROR")
        || trimmed.contains("error:")
        || trimmed.contains("Error:")
        || trimmed.contains("error[")
        || trimmed.contains("AssertionError")
        || trimmed.contains("Expected:")
        || trimmed.contains("panicked at")
        || trimmed.contains("Traceback (most recent call last)")
        || trimmed.starts_with("not ok ")
        || trimmed.starts_with("✗ ")
        || trimmed.starts_with("× ")
        || trimmed.starts_with("✕ ")
}

/// Deduplicates identical warning messages (`[x47] DeprecationWarning: ...`) with an O(1) pre-hash
/// hot-slot check (`8` instructions instead of `normalize + hash` on repeated back-to-back warnings!).
#[derive(Default)]
pub(crate) struct WarningDeduper {
    items: Vec<(u64, String, Option<String>, usize)>,
    last_idx: usize,
    overflow_hashes: FastU64Set,
    overflow_extra_unique: usize,
    pub total_warnings: usize,
}

impl WarningDeduper {
    pub(crate) fn add(&mut self, raw_warning: &str) -> bool {
        self.total_warnings += 1;
        let trimmed = raw_warning.trim_ascii();
        // Zero-scan hot-slot check BEFORE `split_warning_location_and_key` when `raw_warning` already matches!
        if let Some((_, ek, _, count)) = self.items.get_mut(self.last_idx)
            && ek == trimmed
        {
            *count += 1;
            return false;
        }
        let (loc, key) = split_warning_location_and_key(trimmed);
        if key.len() != trimmed.len()
            && let Some((_, ek, _, count)) = self.items.get_mut(self.last_idx)
            && ek == key
        {
            *count += 1;
            return false;
        }
        let h = fast_hash64(key.as_bytes());
        for (idx, (eh, ek, _, count)) in self.items.iter_mut().enumerate() {
            if *eh == h && ek == key {
                *count += 1;
                self.last_idx = idx;
                return false;
            }
        }
        if self.items.len() < 64 {
            self.last_idx = self.items.len();
            self.items.push((h, key.to_string(), loc.map(str::to_string), 1));
            true
        } else if self.overflow_hashes.contains(&h) {
            false
        } else if self.overflow_hashes.len() < 65_536 {
            self.overflow_hashes.insert(h)
        } else {
            self.overflow_extra_unique += 1;
            true
        }
    }

    pub(crate) fn unique_count(&self) -> usize {
        self.items.len() + self.overflow_hashes.len() + self.overflow_extra_unique
    }

    pub(crate) fn folded_duplicates(&self) -> usize {
        self.total_warnings.saturating_sub(self.unique_count())
    }

    #[inline]
    pub(crate) fn attach_location_to_last(&mut self, loc: &str) {
        if let Some((_, _, slot_loc @ None, _)) = self.items.get_mut(self.last_idx) {
            let clean = loc.trim_ascii();
            if !clean.is_empty() {
                *slot_loc = Some(clean.to_string());
            }
        }
    }

    pub(crate) fn summary_lines(&self, max_items: usize) -> Vec<String> {
        let mut order: Vec<usize> = (0..self.items.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.items[i].3));
        order
            .into_iter()
            .take(max_items)
            .map(|i| {
                let (_, ref k, ref loc, c) = self.items[i];
                let shown = if k.len() > 143 {
                    let mut end = 140;
                    while end > 0 && !k.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}...", &k[..end])
                } else {
                    k.clone()
                };
                match (c > 1, loc.as_deref()) {
                    (true, Some(l)) => format!("  [x{c}] {shown} (e.g. {l})"),
                    (true, None) => format!("  [x{c}] {shown}"),
                    (false, Some(l)) => format!("  {l}: {shown}"),
                    (false, None) => format!("  {shown}"),
                }
            })
            .collect()
    }
}

#[inline]
fn split_warning_location_and_key(trimmed: &str) -> (Option<&str>, &str) {
    if find_byte(trimmed.as_bytes(), b'W').is_some()
        && let Some(idx) = trimmed.find("Warning:")
    {
        let prefix_start = trimmed[..idx]
            .rfind(|c: char| c.is_ascii_whitespace() || c == ':')
            .map_or(0, |p| p + 1);
        let loc = trimmed[..prefix_start].trim_ascii().trim_end_matches(':').trim_ascii();
        return ((!loc.is_empty()).then_some(loc), trimmed[prefix_start..].trim_ascii());
    }
    // Split `<path>:<line>[:<col>]: ` before `warning ` / `warning:` / `warning[` (`oxlint`, `eslint`,
    // `rustc`, `clang`, `mypy`) and strip per-call-site ` help: ...` suffixes so repeated lint
    // rules across files deduplicate into one bucket while retaining the first `file:line:col`!
    if find_byte(trimmed.as_bytes(), b'w').is_some()
        && let Some(idx) = trimmed.find(": warning")
        && idx > 0
        && matches!(trimmed.as_bytes().get(idx + 9), Some(b' ' | b':' | b'['))
    {
        let loc = trimmed[..idx].trim_ascii();
        let mut key = trimmed[idx + 2..].trim_ascii();
        if let Some(help_idx) = key.find(" help: ")
            && help_idx >= 20
        {
            key = key[..help_idx].trim_ascii_end();
        }
        return ((!loc.is_empty()).then_some(loc), key);
    }
    (None, trimmed)
}

#[derive(Default)]
pub(crate) struct StackCondenser {
    f0: String,
    f1: String,
    f2: String,
    last: String,
    count: usize,
}

impl StackCondenser {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn push_internal(&mut self, line: &str) {
        match self.count {
            0 => {
                self.f0.clear();
                self.f0.push_str(line);
            }
            1 => {
                self.f1.clear();
                self.f1.push_str(line);
            }
            2 => {
                self.f2.clear();
                self.f2.push_str(line);
            }
            _ => {
                self.last.clear();
                self.last.push_str(line);
            }
        }
        self.count += 1;
    }

    pub(crate) fn drain_into<F: FnMut(&str)>(&mut self, folded_count: &mut usize, mut emit: F) {
        let n = self.count;
        self.count = 0;
        match n {
            0 => {}
            1 => emit(&self.f0),
            2 => {
                emit(&self.f0);
                emit(&self.f1);
            }
            3 => {
                emit(&self.f0);
                emit(&self.f1);
                emit(&self.f2);
            }
            _ => {
                let hidden = n - 2;
                *folded_count += n - 3;
                emit(&self.f0);
                let marker = format!("      ... [{hidden} internal runner frames folded]");
                emit(&marker);
                emit(&self.last);
            }
        }
    }
}

#[inline]
pub(crate) fn is_internal_runner_frame(line: &str, kind: RunnerKind) -> bool {
    let t = line.trim_ascii_start();
    match kind {
        RunnerKind::CargoTest | RunnerKind::CargoNextest | RunnerKind::CargoCheck => {
            if t.starts_with("at /rustc/") || t.starts_with("at \\rustc\\") {
                return true;
            }
            if !t.contains("::") {
                return false;
            }
            t.contains("std::panicking::")
                || t.contains("core::panicking::")
                || t.contains("std::sys::backtrace::")
                || t.contains("test::__rust_begin_short_backtrace")
                || t.contains("test::run_test")
                || t.contains("core::ops::function::FnOnce::call_once")
                || t.contains("std::rt::lang_start")
        }
        RunnerKind::Pytest | RunnerKind::Unittest | RunnerKind::PythonCheck => {
            (t.starts_with("File \"")
                || t.contains("site-packages/")
                || t.contains("site-packages\\"))
                && (t.contains("/_pytest/")
                    || t.contains("\\_pytest\\")
                    || t.contains("/pluggy/")
                    || t.contains("\\pluggy\\")
                    || t.contains("importlib._bootstrap"))
        }
        RunnerKind::Vitest | RunnerKind::Jest | RunnerKind::JsCheck => {
            (t.starts_with("at ") || t.starts_with("❯ "))
                && (t.contains("node_modules/vitest/")
                    || t.contains("node_modules\\vitest\\")
                    || t.contains("node_modules/@vitest/")
                    || t.contains("node_modules\\@vitest\\")
                    || t.contains("node_modules/jest-circus/")
                    || t.contains("node_modules\\jest-circus\\")
                    || t.contains("node_modules/jest-runner/")
                    || t.contains("node_modules\\jest-runner\\")
                    || t.contains("node:internal/"))
        }
        RunnerKind::GoTest | RunnerKind::GoCheck => {
            t.starts_with("testing.tRunner(") || t.starts_with("runtime.goexit(")
        }
        RunnerKind::Generic => false,
    }
}

pub(crate) trait LanguageParser {
    fn feed_line(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator);
    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator);
    /// Optional zero-copy fast fold for ANSI-colored lines proven free of `\r | 0x08 | 0x07`.
    #[inline(always)]
    fn try_fold_raw_ansi(
        &mut self,
        _is_stderr: bool,
        _raw_line: &[u8],
        _first_esc: usize,
        _acc: &mut DistillAccumulator,
    ) -> bool {
        false
    }
}

enum ParserImpl {
    Rust(rust::RustParser),
    Python(Box<python::PythonParser>),
    Js(js::JsParser),
    Go(go::GoParser),
    Generic(GenericParser),
}

impl ParserImpl {
    #[inline]
    fn feed_line(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        match self {
            Self::Rust(p) => p.feed_line(is_stderr, line, acc),
            Self::Python(p) => p.feed_line(is_stderr, line, acc),
            Self::Js(p) => p.feed_line(is_stderr, line, acc),
            Self::Go(p) => p.feed_line(is_stderr, line, acc),
            Self::Generic(p) => p.feed_line(is_stderr, line, acc),
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        match self {
            Self::Rust(p) => p.finish(exit_code, acc),
            Self::Python(p) => p.finish(exit_code, acc),
            Self::Js(p) => p.finish(exit_code, acc),
            Self::Go(p) => p.finish(exit_code, acc),
            Self::Generic(p) => p.finish(exit_code, acc),
        }
    }
}

struct GenericParser;

impl LanguageParser for GenericParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return;
        }
        acc.note_non_passing_tail(line);
        acc.push_generic_line(line);
        if trimmed.contains("Warning:") || trimmed.starts_with("warning:") {
            acc.warnings.add(trimmed);
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        if exit_code != 0 && !acc.has_diag() {
            for l in std::mem::take(&mut acc.passthrough_head) {
                acc.push_diag(&l);
            }
            if acc.passthrough_omitted > 0 {
                let mid = std::mem::take(&mut acc.generic_mid_failures);
                let omitted_rest = acc.passthrough_omitted.saturating_sub(mid.len());
                if !mid.is_empty() {
                    acc.push_diag(&format!(
                        "... [{} intermediate lines omitted; {} failure/context lines preserved]",
                        omitted_rest,
                        mid.len()
                    ));
                    for ml in mid {
                        acc.push_diag(&ml);
                    }
                }
                if omitted_rest > 0 {
                    acc.push_diag(&format!(
                        "... [{} intermediate lines omitted; see raw log]",
                        omitted_rest
                    ));
                    acc.folded_lines += omitted_rest;
                }
            }
            for l in std::mem::take(&mut acc.passthrough_tail) {
                acc.push_diag(&l);
            }
        }
    }
}

struct SpilloverLog {
    run_id: String,
    final_path: PathBuf,
    tmp_path: PathBuf,
    writer: Option<BufWriter<File>>,
    written: usize,
    capped_marker_written: bool,
}

impl SpilloverLog {
    fn open() -> Option<Self> {
        let dir = runs_dir_ref()?;
        ensure_private_dir_cached(dir).ok()?;
        for _ in 0..8 {
            let run_id = next_run_id();
            let final_path = dir.join(format!("{run_id}.log"));
            if final_path.exists() {
                continue;
            }
            let (file, tmp_path) = open_private_temp(&final_path, "raw").ok()?;
            let _ = file.try_lock();
            return Some(Self {
                run_id,
                final_path,
                tmp_path,
                writer: Some(BufWriter::with_capacity(64 * 1024, file)),
                written: 0,
                capped_marker_written: false,
            });
        }
        None
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if self.written >= MAX_SINGLE_RAW_LOG_BYTES {
            return;
        }
        let allow = (MAX_SINGLE_RAW_LOG_BYTES - self.written).min(bytes.len());
        if let Some(ref mut w) = self.writer {
            let ok = if allow >= 32 * 1024 && w.buffer().is_empty() {
                w.get_mut().write_all(&bytes[..allow]).is_ok()
            } else {
                w.write_all(&bytes[..allow]).is_ok()
            };
            if ok {
                self.written += allow;
            }
            if allow < bytes.len() && !self.capped_marker_written {
                self.capped_marker_written = true;
                let _ = w.write_all(b"\n... [ztest raw spillover log capped at 64 MiB] ...\n");
            }
        }
    }

    fn finalize(mut self, cwd: Option<&Path>) -> Option<(String, PathBuf)> {
        let locked_file = self.writer.take().and_then(|mut w| {
            let _ = w.flush();
            w.into_inner().ok()
        });
        let dir = self.final_path.parent().map(Path::to_path_buf);

        // Publish without ever overwriting another agent's colliding `run_id` (`EEXIST` -> mint fresh ID)!
        let mut published = false;
        for attempt in 0..4u8 {
            if attempt > 0
                && let Some(ref d) = dir
            {
                self.run_id = next_run_id();
                self.final_path = d.join(format!("{}.log", self.run_id));
            }
            match fs::hard_link(&self.tmp_path, &self.final_path) {
                Ok(()) => {
                    let _ = fs::remove_file(&self.tmp_path);
                    published = true;
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    published = atomic_replace_file(&self.tmp_path, &self.final_path).is_ok();
                    break;
                }
            }
        }
        drop(locked_file);
        if published {
            if let Some(ref d) = dir {
                // Run ring GC BEFORE updating `latest` pointers so `latest` never points to a pruned file!
                maybe_enforce_runs_ring_budget(
                    d,
                    self.written >= 4 * 1024 * 1024,
                    &self.final_path,
                );
                update_latest_ptrs(d, &self.run_id, cwd);
            }
            Some((self.run_id, self.final_path))
        } else {
            let _ = fs::remove_file(&self.tmp_path);
            None
        }
    }

    fn abort(mut self) {
        self.writer = None;
        let _ = fs::remove_file(&self.tmp_path);
    }
}

pub(crate) fn pin_latest_run_id(cwd: Option<&Path>, run_id: &str) {
    if let Some(dir) = runs_dir_ref() {
        update_latest_ptrs(dir, run_id, cwd);
    }
}

fn update_latest_ptrs(dir: &Path, run_id: &str, cwd: Option<&Path>) {
    if let Some(ws) = WorkspaceIdentity::resolve(cwd) {
        let wt_ptr = dir.join(format!("latest.{}", ws.worktree_id));
        let _ = atomic_write_private(&wt_ptr, "ptr", run_id.as_bytes());
    }
    let _ = atomic_write_private(&dir.join("latest"), "ptr", run_id.as_bytes());
}

/// Generates a 112-bit (`28-hex-char`) collision-free run ID (`48-bit epoch_ms + 16-bit seq + 48-bit CSPRNG`).
fn next_run_id() -> String {
    let epoch_ms = now_epoch_millis() & 0xffff_ffff_ffff;
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
    let rand48 = os_csprng_u64() & 0xffff_ffff_ffff;
    let hi = (epoch_ms << 16) | seq;
    format!("{hi:016x}{rand48:012x}")
}

fn maybe_enforce_runs_ring_budget(dir: &Path, large_write: bool, protect_path: &Path) {
    let lock_path = dir.join(".runs.lock");
    if !large_write
        && let Ok(m) = fs::metadata(&lock_path)
        && let Ok(mt) = m.modified()
        && SystemTime::now().duration_since(mt).unwrap_or(Duration::ZERO) < Duration::from_secs(60)
    {
        return;
    }
    let _ = enforce_runs_ring_budget_inner(dir, false, Some(protect_path));
}

pub(crate) fn enforce_runs_ring_budget(dir: &Path) -> (usize, u64) {
    enforce_runs_ring_budget_inner(dir, true, None)
}

fn enforce_runs_ring_budget_inner(
    dir: &Path,
    manual_gc: bool,
    protect_path: Option<&Path>,
) -> (usize, u64) {
    let lock_path = dir.join(".runs.lock");
    let Ok(mut lock) = open_private_rw(&lock_path, false) else { return (0, 0) };
    if lock.try_lock().is_err() {
        return (0, 0);
    }
    if !manual_gc {
        let _ = lock.write_all(b"g");
        let _ = lock.set_len(1);
    }
    let now = SystemTime::now();
    let ttl_cutoff =
        now.checked_sub(Duration::from_secs(RUNS_TTL_SECS)).unwrap_or(SystemTime::UNIX_EPOCH);
    let Ok(rd) = fs::read_dir(dir) else { return (0, 0) };
    let (mut kept, mut total_bytes, mut removed, mut reclaimed) = (Vec::new(), 0u64, 0usize, 0u64);
    for ent in rd.flatten() {
        let p = ent.path();
        if protect_path == Some(p.as_path()) {
            continue;
        }
        let fname = ent.file_name();
        let nb = fname.as_encoded_bytes();
        let is_log = nb.ends_with(b".log");
        let is_tmp = crate::sys::contains_subslice(nb, b".tmp.");
        let is_worktree_ptr = nb.starts_with(b"latest.");
        if !is_log && !is_tmp && !is_worktree_ptr {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if is_worktree_ptr {
            if mtime < ttl_cutoff && fs::remove_file(&p).is_ok() {
                removed += 1;
                reclaimed += meta.len();
            }
            continue;
        }
        if is_tmp {
            if now.duration_since(mtime).unwrap_or_default() > Duration::from_secs(300)
                && let Ok(tf) = open_private_rw(&p, false)
                && tf.try_lock().is_ok()
                && fs::remove_file(&p).is_ok()
            {
                removed += 1;
                reclaimed += meta.len();
            }
            continue;
        }
        if mtime < ttl_cutoff {
            if fs::remove_file(&p).is_ok() {
                removed += 1;
                reclaimed += meta.len();
            }
        } else if is_log {
            total_bytes += meta.len();
            kept.push((mtime, meta.len(), p));
        }
    }
    if total_bytes > MAX_RUNS_RING_BYTES {
        kept.sort_unstable_by_key(|(mt, _, _)| *mt);
        for (_, len, p) in kept {
            if total_bytes <= MAX_RUNS_RING_BYTES {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                removed += 1;
                reclaimed += len;
            }
        }
    }
    (removed, reclaimed)
}

pub(crate) struct DistillOutcome {
    pub exit_code: i32,
    pub failed_targets: Vec<String>,
    pub raw_bytes: u64,
    pub distilled_bytes: u64,
    pub run_id: Option<String>,
    pub coalesced: bool,
}

pub(crate) fn run_distilled_command(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &std::ffi::OsStr,
    kind: RunnerKind,
) -> DistillOutcome {
    run_distilled_command_inner(bin, tool_label, args, cwd, seen_bins, kind, None, true)
}

pub(crate) fn run_distilled_command_with_header(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &std::ffi::OsStr,
    kind: RunnerKind,
    header_note: Option<&str>,
) -> DistillOutcome {
    run_distilled_command_inner(bin, tool_label, args, cwd, seen_bins, kind, header_note, true)
}

pub(crate) fn run_distilled_command_no_sf(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &std::ffi::OsStr,
    kind: RunnerKind,
) -> DistillOutcome {
    run_distilled_command_inner(bin, tool_label, args, cwd, seen_bins, kind, None, false)
}

#[allow(clippy::too_many_arguments)]
fn run_distilled_command_inner(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &std::ffi::OsStr,
    kind: RunnerKind,
    header_note: Option<&str>,
    enable_sf: bool,
) -> DistillOutcome {
    crate::guard::install_signal_forwarders();

    let sf_enabled = enable_sf
        && kind.should_singleflight(tool_label, args)
        && !stdin_is_piped_or_nonempty()
        && !std::env::var_os("ZTEST_NO_SINGLEFLIGHT").is_some_and(|v| v == "1" || v == "true");
    let sf = if sf_enabled {
        acquire_singleflight(bin, args, cwd)
    } else {
        SingleflightAcquire::Leader(crate::guard::singleflight::SingleflightLeader::passthrough())
    };

    let sf_leader = match sf {
        SingleflightAcquire::Aborted(code) => {
            return DistillOutcome {
                exit_code: code,
                failed_targets: Vec::new(),
                raw_bytes: 0,
                distilled_bytes: 0,
                run_id: None,
                coalesced: false,
            };
        }
        SingleflightAcquire::Coalesced(hit) => {
            let _ = write_stdout_patient(&hit.output);
            let len = hit.output.len() as u64;
            return DistillOutcome {
                exit_code: hit.exit_code,
                failed_targets: hit.failed_targets,
                raw_bytes: len,
                distilled_bytes: len,
                run_id: hit.run_id,
                coalesced: true,
            };
        }
        SingleflightAcquire::Leader(l) => l,
    };

    let t0 = Instant::now();
    let mut spill: Option<SpilloverLog> = None;
    let mut spill_disabled = false;
    let mut engine = StreamDistillEngine::new(kind);
    let mut raw_bytes = 0u64;
    let mut distill_ns = 0u64;

    let sup = match run_supervised_streaming(bin, args, cwd, seen_bins, |is_stderr, chunk| {
        if chunk.is_empty() {
            return;
        }
        let c0 = Instant::now();
        raw_bytes += chunk.len() as u64;
        if spill.is_none() && !spill_disabled {
            spill = SpilloverLog::open();
            if spill.is_none() {
                spill_disabled = true;
            }
        }
        if let Some(ref mut sp) = spill {
            sp.write_raw(chunk);
        }
        engine.feed_chunk(is_stderr, chunk);
        distill_ns = distill_ns.saturating_add(c0.elapsed().as_nanos() as u64);
    }) {
        Ok(r) => r,
        Err(_) => {
            if let Some(sp) = spill {
                sp.abort();
            }
            drop(sf_leader);
            direct_exec_tool(bin, args, seen_bins);
        }
    };

    if sup.aborted_downstream {
        if let Some(sp) = spill {
            sp.abort();
        }
        sf_leader.finish(sup.exit_code, &[], None, &[], true);
        return DistillOutcome {
            exit_code: sup.exit_code,
            failed_targets: Vec::new(),
            raw_bytes,
            distilled_bytes: 0,
            run_id: None,
            coalesced: false,
        };
    }

    let elapsed = t0.elapsed();
    let f0 = Instant::now();
    let finalized_log = spill.and_then(|s| s.finalize(cwd));
    let run_id = finalized_log.as_ref().map(|(id, _)| id.clone());
    let base_lbl = kind.label_for_invocation(tool_label, args);
    let owned_lbl;
    let full_lbl: &str = match header_note {
        Some(n) if !n.is_empty() => {
            owned_lbl = format!("{base_lbl} ({n})");
            &owned_lbl
        }
        _ => base_lbl,
    };
    let mut rendered =
        engine.finish_and_format(sup.exit_code, full_lbl, elapsed, run_id.as_deref());
    if sup.timed_out {
        rendered.push_str("[ztest] command timed out after idle hang (exit 124)\n");
    }
    distill_ns = distill_ns.saturating_add(f0.elapsed().as_nanos() as u64);

    let failed_targets = if sup.exit_code == 0 {
        Vec::new()
    } else {
        std::mem::take(&mut engine.acc.failed_targets)
    };

    let out_bytes = rendered.as_bytes();
    sf_leader.finish(sup.exit_code, out_bytes, run_id.as_deref(), &failed_targets, false);
    let _ = write_stdout_patient(out_bytes);

    let distilled_bytes = out_bytes.len() as u64;
    crate::stats::record_distilled_run(
        crate::stats::StatsBucket::from_runner(kind),
        raw_bytes,
        distilled_bytes,
        sup.exit_code == 0,
        distill_ns / 1_000,
    );

    DistillOutcome {
        exit_code: sup.exit_code,
        failed_targets,
        raw_bytes,
        distilled_bytes,
        run_id,
        coalesced: false,
    }
}

/// In-memory streaming engine (zero upfront heap allocations on clean ASCII streams!).
pub(crate) struct StreamDistillEngine {
    kind: RunnerKind,
    parser: ParserImpl,
    pub(crate) acc: DistillAccumulator,
    partial_out: Vec<u8>,
    partial_err: Vec<u8>,
    line_scratch: Vec<u8>,
}

impl StreamDistillEngine {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        let parser = match kind {
            RunnerKind::CargoTest | RunnerKind::CargoNextest | RunnerKind::CargoCheck => {
                ParserImpl::Rust(rust::RustParser::new(kind))
            }
            RunnerKind::Pytest | RunnerKind::Unittest | RunnerKind::PythonCheck => {
                ParserImpl::Python(Box::new(python::PythonParser::new(kind)))
            }
            RunnerKind::Vitest | RunnerKind::Jest | RunnerKind::JsCheck => {
                ParserImpl::Js(js::JsParser::new(kind))
            }
            RunnerKind::GoTest | RunnerKind::GoCheck => ParserImpl::Go(go::GoParser::new(kind)),
            RunnerKind::Generic => ParserImpl::Generic(GenericParser),
        };
        Self {
            kind,
            parser,
            acc: DistillAccumulator {
                elide_overlong: kind != RunnerKind::Generic,
                ..DistillAccumulator::default()
            },
            partial_out: Vec::new(),
            partial_err: Vec::new(),
            line_scratch: Vec::new(),
        }
    }

    pub(crate) fn feed_chunk(&mut self, is_stderr: bool, chunk: &[u8]) {
        let Self { parser, acc, partial_out, partial_err, line_scratch, .. } = self;
        let partial = if is_stderr { partial_err } else { partial_out };
        match parser {
            ParserImpl::Rust(p) => {
                feed_chunk_typed(p, acc, partial, line_scratch, is_stderr, chunk)
            }
            ParserImpl::Python(p) => {
                feed_chunk_typed(p.as_mut(), acc, partial, line_scratch, is_stderr, chunk)
            }
            ParserImpl::Js(p) => feed_chunk_typed(p, acc, partial, line_scratch, is_stderr, chunk),
            ParserImpl::Go(p) => feed_chunk_typed(p, acc, partial, line_scratch, is_stderr, chunk),
            ParserImpl::Generic(p) => {
                feed_chunk_typed(p, acc, partial, line_scratch, is_stderr, chunk)
            }
        }
    }

    pub(crate) fn finish_and_format(
        &mut self,
        exit_code: i32,
        label: &str,
        elapsed: Duration,
        run_id: Option<&str>,
    ) -> String {
        if !self.partial_out.is_empty() {
            dispatch_raw_line_inner(
                &mut self.parser,
                &mut self.acc,
                &mut self.line_scratch,
                false,
                self.partial_out.as_slice(),
            );
            self.partial_out.clear();
        }
        if !self.partial_err.is_empty() {
            dispatch_raw_line_inner(
                &mut self.parser,
                &mut self.acc,
                &mut self.line_scratch,
                true,
                self.partial_err.as_slice(),
            );
            self.partial_err.clear();
        }
        self.acc.flush_stack();
        self.parser.finish(exit_code, &mut self.acc);
        self.acc.flush_stack();

        let hundredths_sec = ((elapsed.as_nanos() + 5_000_000) / 10_000_000) as u64;
        let mut secs_str = String::with_capacity(8);
        write_fixed_2dp(&mut secs_str, hundredths_sec);

        if exit_code == 0 {
            let mut out = String::with_capacity(256);
            if matches!(self.kind, RunnerKind::Generic) && !self.acc.saw_structured_summary {
                for l in &self.acc.passthrough_head {
                    out.push_str(l);
                    out.push('\n');
                }
                if self.acc.passthrough_omitted > 0 {
                    let _ = writeln!(
                        out,
                        "... [{} lines omitted; inspect full log via `ztest log {}`]",
                        self.acc.passthrough_omitted,
                        run_id.unwrap_or("latest")
                    );
                }
                for l in &self.acc.passthrough_tail {
                    out.push_str(l);
                    out.push('\n');
                }
                return out;
            }

            if matches!(
                self.kind,
                RunnerKind::CargoCheck
                    | RunnerKind::PythonCheck
                    | RunnerKind::JsCheck
                    | RunnerKind::GoCheck
            ) && self.acc.warnings.total_warnings > 0
            {
                let unique = self.acc.warnings.unique_count();
                for wl in self.acc.warnings.summary_lines(5) {
                    let _ = writeln!(out, "{wl}");
                }
                if unique > 5 {
                    if let Some(id) = run_id {
                        let _ = writeln!(
                            out,
                            "  ... [+{} more unique warnings; raw: ztest log {id}]",
                            unique - 5
                        );
                    } else {
                        let _ = writeln!(out, "  ... [+{} more unique warnings]", unique - 5);
                    }
                }
            }

            let warn_note = if self.acc.warnings.total_warnings > 0 {
                let u = self.acc.warnings.unique_count();
                let tot = self.acc.warnings.total_warnings;
                if tot > u {
                    format!(" [deduped {tot} warnings -> {u}]")
                } else {
                    format!(" [{tot} warning{}]", if tot == 1 { "" } else { "s" })
                }
            } else {
                String::new()
            };

            if self.acc.passed > 0 || self.acc.skipped > 0 {
                if self.acc.skipped > 0 {
                    let _ = writeln!(
                        out,
                        "PASS {label}: {} passed, {} skipped in {secs_str}s{warn_note}",
                        self.acc.passed, self.acc.skipped
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "PASS {label}: {} passed in {secs_str}s{warn_note}",
                        self.acc.passed
                    );
                }
            } else if self.acc.go_pkgs_passed > 0 {
                let p = self.acc.go_pkgs_passed;
                let _ = writeln!(
                    out,
                    "PASS {label}: {p} package{} passed in {secs_str}s{warn_note}",
                    if p == 1 { "" } else { "s" }
                );
            } else if let Some(ref fixed) = self.acc.fixed_note {
                let _ = writeln!(out, "PASS {label} ({fixed}) in {secs_str}s{warn_note}");
            } else {
                let _ = writeln!(out, "PASS {label} ({secs_str}s){warn_note}");
            }
            return out;
        }

        let mut out = std::mem::take(&mut self.acc.diag_buf);
        out.reserve(512);

        for l in &self.acc.overflow_anchors {
            let lh = fast_hash64(l.as_bytes());
            if self.acc.diag_line_hashes.insert(lh) {
                out.push_str(l);
                out.push('\n');
            }
        }

        for l in &self.acc.crash_tail {
            let lh = fast_hash64(l.as_bytes());
            if !self.acc.diag_line_hashes.contains(&lh) {
                out.push_str(l);
                out.push('\n');
            }
        }

        if self.acc.warnings.total_warnings > 0
            && self.acc.diag_line_count < 80
            && !matches!(
                self.kind,
                RunnerKind::PythonCheck | RunnerKind::JsCheck | RunnerKind::GoCheck
            )
        {
            for wl in self.acc.warnings.summary_lines(3) {
                let _ = writeln!(out, "{wl}");
            }
        }

        let _ = write!(out, "FAIL {label} (exit {exit_code}) in {secs_str}s");
        if self.acc.passed > 0 || self.acc.failed > 0 || self.acc.skipped > 0 {
            let _ = write!(
                out,
                ": {} failed, {} passed",
                self.acc.failed.max(usize::from(!self.acc.failed_targets.is_empty())),
                self.acc.passed
            );
            if self.acc.skipped > 0 {
                let _ = write!(out, ", {} skipped", self.acc.skipped);
            }
        }
        if matches!(self.kind, RunnerKind::PythonCheck | RunnerKind::JsCheck)
            && self.acc.warnings.total_warnings > 0
        {
            let _ = write!(out, " [{} warnings folded]", self.acc.warnings.total_warnings);
        }
        out.push('\n');

        let total_folded = (self.acc.folded_lines + self.acc.warnings.folded_duplicates()) as u64;
        if let Some(id) = run_id {
            if total_folded > 2 || (total_folded > 0 && self.acc.warnings.folded_duplicates() > 0) {
                let folded_kind = if self.acc.passed > 0 { "passing lines" } else { "lines" };
                let _ = writeln!(
                    out,
                    "[ztest: {} {folded_kind} folded | raw: ztest log {id}]",
                    format_thousands(total_folded)
                );
            } else if self.acc.diag_capped || self.acc.passthrough_omitted > 0 {
                let _ = writeln!(out, "[ztest: raw: ztest log {id}]");
            }
        }
        out
    }
}

fn feed_chunk_typed<P: LanguageParser>(
    parser: &mut P,
    acc: &mut DistillAccumulator,
    partial: &mut Vec<u8>,
    line_scratch: &mut Vec<u8>,
    is_stderr: bool,
    mut chunk: &[u8],
) {
    let mut batch = [LineDesc::default(); LINE_BATCH_CAP];
    while !chunk.is_empty() {
        // Checked per window: a line longer than one window leaves its head in `partial` mid-chunk.
        if !partial.is_empty() {
            let Some(nl) = find_newline(chunk) else {
                append_bounded_partial(partial, chunk);
                return;
            };
            append_bounded_partial(partial, &chunk[..nl]);
            chunk = &chunk[nl + 1..];
            let clean = sanitize_line(partial.as_slice(), true, line_scratch);
            feed_utf8_bytes(parser, acc, is_stderr, clean, true);
            partial.clear();
            continue;
        }
        let win_len = chunk.len().min(SCAN_WINDOW_MAX);
        let window = &chunk[..win_len];
        let (cnt, consumed) = scan_lines_batch(window, &mut batch);
        if cnt == 0 {
            append_bounded_partial(partial, window);
            chunk = &chunk[win_len..];
            continue;
        }
        for desc in &batch[..cnt] {
            let raw_line = &window[desc.start as usize..desc.end as usize];
            dispatch_batch_line(
                parser,
                acc,
                line_scratch,
                is_stderr,
                raw_line,
                desc.first_ctl,
                desc.flags,
            );
        }
        chunk = &chunk[consumed..];
        if cnt < LINE_BATCH_CAP && consumed < win_len && chunk.len() == win_len - consumed {
            append_bounded_partial(partial, chunk);
            break;
        }
    }
}

#[inline(always)]
fn feed_utf8_bytes<P: LanguageParser>(
    parser: &mut P,
    acc: &mut DistillAccumulator,
    is_stderr: bool,
    bytes: &[u8],
    check_ascii: bool,
) {
    if !check_ascii {
        parser.feed_line(is_stderr, unsafe { core::str::from_utf8_unchecked(bytes) }, acc);
        return;
    }
    match fast_validate_utf8(bytes) {
        Some(s) => parser.feed_line(is_stderr, s, acc),
        None => {
            let lossy = String::from_utf8_lossy(bytes);
            parser.feed_line(is_stderr, &lossy, acc);
        }
    }
}

#[inline(always)]
fn dispatch_batch_line<P: LanguageParser>(
    parser: &mut P,
    acc: &mut DistillAccumulator,
    line_scratch: &mut Vec<u8>,
    is_stderr: bool,
    raw_no_lf: &[u8],
    first_ctl: u16,
    flags: u16,
) {
    let has_hi = (flags & FLAG_HAS_HI) != 0;
    if first_ctl == NO_CTL {
        feed_utf8_bytes(parser, acc, is_stderr, raw_no_lf, has_hi);
        return;
    }

    let raw_line = raw_no_lf.strip_suffix(b"\r").unwrap_or(raw_no_lf);
    let fc = first_ctl as usize;
    if fc >= raw_line.len() {
        feed_utf8_bytes(parser, acc, is_stderr, raw_line, has_hi);
        return;
    }

    let has_cr = (flags & FLAG_HAS_CR) != 0;
    let has_bs_bel = (flags & FLAG_HAS_BS_BEL) != 0;

    // Zero-sanitize fast path for ANSI-colored lines (including CRLF & `\r\x1b[K` progress lines!)
    if !has_bs_bel {
        if !has_cr {
            if parser.try_fold_raw_ansi(is_stderr, raw_line, fc, acc) {
                return;
            }
            let clean = sanitize_ansi_only(raw_line, fc, line_scratch);
            feed_utf8_bytes(parser, acc, is_stderr, clean, has_hi);
            return;
        }
        if let Some(rpos) = rfind_byte(raw_line, b'\r') {
            let tail = strip_leading_erase_line(&raw_line[rpos + 1..]);
            if fast_has_visible_bytes(tail) && !has_osc_dcs_introducer(&raw_line[..rpos]) {
                match find_byte(tail, 0x1b) {
                    None => {
                        feed_utf8_bytes(parser, acc, is_stderr, tail, has_hi);
                        return;
                    }
                    Some(esc) => {
                        if parser.try_fold_raw_ansi(is_stderr, tail, esc, acc) {
                            return;
                        }
                        let clean = sanitize_ansi_only(tail, esc, line_scratch);
                        feed_utf8_bytes(parser, acc, is_stderr, clean, has_hi);
                        return;
                    }
                }
            }
        } else {
            // Only `\r` was the trailing CRLF byte we already stripped!
            if parser.try_fold_raw_ansi(is_stderr, raw_line, fc, acc) {
                return;
            }
            let clean = sanitize_ansi_only(raw_line, fc, line_scratch);
            feed_utf8_bytes(parser, acc, is_stderr, clean, has_hi);
            return;
        }
    }

    let clean = sanitize_line_at(raw_line, fc, has_cr, has_bs_bel, true, line_scratch);
    feed_utf8_bytes(parser, acc, is_stderr, clean, has_hi);
}

#[inline]
fn dispatch_raw_line_inner(
    parser: &mut ParserImpl,
    acc: &mut DistillAccumulator,
    line_scratch: &mut Vec<u8>,
    is_stderr: bool,
    raw_line: &[u8],
) {
    let clean = sanitize_line(raw_line, true, line_scratch);
    match fast_validate_utf8(clean) {
        Some(s) => parser.feed_line(is_stderr, s, acc),
        None => {
            let lossy = String::from_utf8_lossy(clean);
            parser.feed_line(is_stderr, &lossy, acc);
        }
    }
}

fn append_bounded_partial(partial: &mut Vec<u8>, incoming: &[u8]) {
    if incoming.is_empty() {
        return;
    }
    if partial.capacity() == 0 {
        partial.reserve(incoming.len().clamp(512, 4096));
    }
    if partial.len() >= 16 * 1024
        && partial.ends_with(b"\r")
        && has_visible_bytes_after_escapes(incoming)
    {
        partial.clear();
    }

    if partial.len() + incoming.len() <= MAX_PARTIAL_LINE_BYTES {
        partial.extend_from_slice(incoming);
        return;
    }

    if let Some(eff_start) = find_effective_cr_start(incoming, 0) {
        let after = &incoming[eff_start..];
        partial.clear();
        let keep = after.len().min(MAX_PARTIAL_LINE_BYTES);
        let mut start = after.len() - keep;
        while start < after.len() && (after[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        partial.extend_from_slice(&after[start..]);
        return;
    }
    if incoming == b"\r" {
        partial.truncate(partial.len().min(MAX_PARTIAL_LINE_BYTES - 1));
        partial.push(b'\r');
        return;
    }

    const HEAD_MAX: usize = 128 * 1024;
    const MARKER: &[u8] = b" ... [long line truncated; see raw log] ... ";

    let existing_marker_pos = if partial.len() >= HEAD_MAX - 4 + MARKER.len() {
        let probe_start = HEAD_MAX.saturating_sub(4);
        let probe_end = (HEAD_MAX + MARKER.len()).min(partial.len());
        (probe_start..=probe_end.saturating_sub(MARKER.len()))
            .find(|&i| &partial[i..i + MARKER.len()] == MARKER)
    } else {
        None
    };

    let (head_end, old_tail_start) = if let Some(mpos) = existing_marker_pos {
        (mpos, mpos + MARKER.len())
    } else if partial.len() < HEAD_MAX {
        let fill = (HEAD_MAX - partial.len()).min(incoming.len());
        partial.extend_from_slice(&incoming[..fill]);
        let he = utf8_safe_prefix_len(partial, partial.len());
        let rem_incoming = &incoming[fill..];
        partial.truncate(he);
        let tail_budget = MAX_PARTIAL_LINE_BYTES - he - MARKER.len();
        partial.extend_from_slice(MARKER);
        let keep = rem_incoming.len().min(tail_budget);
        let mut st = rem_incoming.len() - keep;
        while st < rem_incoming.len() && (rem_incoming[st] & 0b1100_0000) == 0b1000_0000 {
            st += 1;
        }
        partial.extend_from_slice(&rem_incoming[st..]);
        return;
    } else {
        let he = utf8_safe_prefix_len(partial, HEAD_MAX);
        (he, he)
    };

    let tail_budget = MAX_PARTIAL_LINE_BYTES - head_end - MARKER.len();
    if incoming.len() >= tail_budget {
        partial.truncate(head_end);
        partial.extend_from_slice(MARKER);
        let mut st = incoming.len() - tail_budget;
        while st < incoming.len() && (incoming[st] & 0b1100_0000) == 0b1000_0000 {
            st += 1;
        }
        partial.extend_from_slice(&incoming[st..]);
    } else {
        let old_len = partial.len();
        let old_tail_len = old_len.saturating_sub(old_tail_start);
        let keep_old = (tail_budget - incoming.len()).min(old_tail_len);
        let mut keep_src = old_len - keep_old;
        while keep_src < old_len && (partial[keep_src] & 0b1100_0000) == 0b1000_0000 {
            keep_src += 1;
        }
        let actual_old = old_len - keep_src;
        if existing_marker_pos.is_some() {
            partial.copy_within(keep_src..old_len, old_tail_start);
            partial.truncate(old_tail_start + actual_old);
            partial.extend_from_slice(incoming);
        } else {
            let saved_tail = partial[keep_src..].to_vec();
            partial.truncate(head_end);
            partial.extend_from_slice(MARKER);
            partial.extend_from_slice(&saved_tail);
            partial.extend_from_slice(incoming);
        }
    }
}

fn utf8_safe_prefix_len(buf: &[u8], limit: usize) -> usize {
    let n = limit.min(buf.len());
    if n == 0 || buf[n - 1] < 0x80 {
        return n;
    }
    let mut i = n - 1;
    while i > n.saturating_sub(4) && (buf[i] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
    }
    let lead = buf[i];
    let width = if (lead & 0b1110_0000) == 0b1100_0000 {
        2
    } else if (lead & 0b1111_0000) == 0b1110_0000 {
        3
    } else if (lead & 0b1111_1000) == 0b1111_0000 {
        4
    } else {
        return n;
    };
    if i + width <= n { n } else { i }
}

/// Single-allocation stack-formatted comma-separated integer (`u64`-wide so 32-bit `i686` never truncates!).
pub(crate) fn format_thousands(mut n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = [0u8; 32];
    let mut pos = buf.len();
    let mut digits = 0u32;
    while n > 0 {
        if digits > 0 && digits.is_multiple_of(3) {
            pos -= 1;
            buf[pos] = b',';
        }
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        digits += 1;
    }
    unsafe { core::str::from_utf8_unchecked(&buf[pos..]) }.to_string()
}
