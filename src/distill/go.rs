//! Lossless-on-failure streaming parser for Go (`go test` with slot-indexed parallel subtest
//! buffers, byte budgets, `-race`, & `go vet`).

use std::collections::{HashMap, VecDeque};

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

const HEAD_PER_TEST_LINES: usize = 512;
const TAIL_PER_TEST_LINES: usize = 512;
const MAX_BYTES_PER_TEST: usize = 256 * 1024;
const MAX_TOTAL_GO_ARENA_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct TestBuffer {
    name: String,
    active: bool,
    paused: bool,
    head: Vec<String>,
    head_bytes: usize,
    tail: VecDeque<String>,
    tail_bytes: usize,
    omitted: usize,
}

impl TestBuffer {
    #[inline]
    fn buffered_bytes(&self) -> usize {
        self.head_bytes + self.tail_bytes
    }

    fn reset(&mut self, name: &str, first_line: Option<&str>, total_arena: &mut usize) {
        *total_arena = total_arena.saturating_sub(self.buffered_bytes());
        self.name.clear();
        self.name.push_str(name);
        self.active = true;
        self.paused = false;
        self.head.clear();
        self.head_bytes = 0;
        self.tail.clear();
        self.tail_bytes = 0;
        self.omitted = 0;
        if let Some(fl) = first_line {
            self.push(fl, total_arena);
        }
    }

    fn push(&mut self, line: &str, total_arena: &mut usize) {
        if *total_arena >= MAX_TOTAL_GO_ARENA_BYTES && !self.head.is_empty() {
            self.omitted += 1;
            return;
        }
        let capped = if line.len() > 16_384 {
            let mut end = 16_384;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            &line[..end]
        } else {
            line
        };
        if self.omitted == 0
            && self.tail.is_empty()
            && self.head.len() < HEAD_PER_TEST_LINES
            && self.head_bytes + capped.len() <= MAX_BYTES_PER_TEST / 2
        {
            self.head_bytes += capped.len();
            *total_arena += capped.len();
            self.head.push(capped.to_string());
        } else {
            let tail_cap = MAX_BYTES_PER_TEST / 2;
            while self.tail.len() >= TAIL_PER_TEST_LINES
                || (self.tail_bytes + capped.len() > tail_cap && !self.tail.is_empty())
            {
                if let Some(mut recycled) = self.tail.pop_front() {
                    self.tail_bytes = self.tail_bytes.saturating_sub(recycled.len());
                    *total_arena = total_arena.saturating_sub(recycled.len());
                    self.omitted += 1;
                    if self.tail.len() < TAIL_PER_TEST_LINES
                        && self.tail_bytes + capped.len() <= tail_cap
                    {
                        recycled.clear();
                        recycled.push_str(capped);
                        self.tail_bytes += recycled.len();
                        *total_arena += recycled.len();
                        self.tail.push_back(recycled);
                        return;
                    }
                }
            }
            self.tail_bytes += capped.len();
            *total_arena += capped.len();
            self.tail.push_back(capped.to_string());
        }
    }

    fn total_lines(&self) -> usize {
        self.head.len() + self.omitted + self.tail.len()
    }

    fn flush_and_deactivate(
        &mut self,
        omit_run_header: bool,
        acc: &mut DistillAccumulator,
        total_arena: &mut usize,
    ) {
        *total_arena = total_arena.saturating_sub(self.buffered_bytes());
        self.active = false;
        self.paused = false;
        let has_go_test_loc = self
            .head
            .iter()
            .chain(self.tail.iter())
            .any(|l| (l.starts_with("    ") || l.starts_with('\t')) && l.contains(".go:"));
        let info_count = if has_go_test_loc {
            self.head
                .iter()
                .chain(self.tail.iter())
                .filter(|l| is_klog_info_line(l.trim_ascii()))
                .count()
        } else {
            0
        };
        let fold_klog_info = info_count > 2;
        let mut seen_info = 0usize;
        let mut folded_info = 0usize;

        let mut all_lines = Vec::with_capacity(self.head.len() + self.tail.len() + 1);
        for (i, l) in self.head.drain(..).enumerate() {
            if i == 0 && omit_run_header && l.starts_with("=== RUN ") {
                acc.folded_lines += 1;
                continue;
            }
            all_lines.push((false, l));
        }
        let omitted_marker_idx = if self.omitted > 0 {
            let n = self.omitted;
            self.omitted = 0;
            acc.folded_lines += n;
            all_lines.push((true, format!("    ... [{n} test log lines omitted]")));
            Some(all_lines.len() - 1)
        } else {
            None
        };
        for l in self.tail.drain(..) {
            all_lines.push((false, l));
        }

        for idx in 0..all_lines.len() {
            if Some(idx) == omitted_marker_idx {
                acc.push_diag(&all_lines[idx].1);
                continue;
            }
            let l = &all_lines[idx].1;
            let t = l.trim_ascii();
            if fold_klog_info && is_klog_info_line(t) {
                seen_info += 1;
                if seen_info > 1 {
                    folded_info += 1;
                    continue;
                }
            }
            if is_testify_redundant_test_line(l, t, &self.name) {
                acc.folded_lines += 1;
                continue;
            }
            if idx + 1 < all_lines.len()
                && !all_lines[idx + 1].0
                && is_empty_go_loc_duplicated_by_error_trace(
                    l,
                    t,
                    all_lines[idx + 1].1.trim_ascii(),
                )
            {
                acc.folded_lines += 1;
                continue;
            }
            acc.push_diag(l);
        }
        if folded_info > 0 {
            acc.push_diag(&format!("    ... [{folded_info} info log lines folded]"));
            acc.folded_lines += folded_info;
        }
        self.head_bytes = 0;
        self.tail_bytes = 0;
    }

    fn discard_and_deactivate(&mut self, total_arena: &mut usize) -> usize {
        *total_arena = total_arena.saturating_sub(self.buffered_bytes());
        self.active = false;
        self.paused = false;
        let tot = self.total_lines();
        self.head.clear();
        self.tail.clear();
        self.head_bytes = 0;
        self.tail_bytes = 0;
        self.omitted = 0;
        tot
    }
}

/// Slot-indexed Go parser: amortized O(1) lazy stack pruning + global 8 MiB subtest arena cap!
pub(crate) struct GoParser {
    kind: RunnerKind,
    slots: Vec<TestBuffer>,
    free_slots: Vec<usize>,
    by_name: HashMap<String, usize>,
    active_stack: Vec<usize>,
    total_arena_bytes: usize,
    in_panic_or_build_err: bool,
    in_post_fail_detail: bool,
    last_failed_name: String,
    pending_post_fail_loc: Option<String>,
    in_race_report: bool,
}

impl GoParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            slots: Vec::new(),
            free_slots: Vec::new(),
            by_name: HashMap::new(),
            active_stack: Vec::new(),
            total_arena_bytes: 0,
            in_panic_or_build_err: false,
            in_post_fail_detail: false,
            last_failed_name: String::new(),
            pending_post_fail_loc: None,
            in_race_report: false,
        }
    }

    #[inline]
    fn current_slot(&mut self) -> Option<usize> {
        while let Some(&top) = self.active_stack.last() {
            let s = &self.slots[top];
            if s.active && !s.paused {
                return Some(top);
            }
            self.active_stack.pop();
        }
        None
    }

    fn activate_test(&mut self, name: &str, first_line: Option<&str>) {
        let idx = if let Some(&existing) = self.by_name.get(name) {
            self.slots[existing].paused = false;
            existing
        } else {
            let slot_idx = if let Some(free) = self.free_slots.pop() {
                self.slots[free].reset(name, first_line, &mut self.total_arena_bytes);
                free
            } else {
                let n = self.slots.len();
                let mut tb = TestBuffer::default();
                tb.reset(name, first_line, &mut self.total_arena_bytes);
                self.slots.push(tb);
                n
            };
            self.by_name.insert(name.to_string(), slot_idx);
            slot_idx
        };
        if self.active_stack.last().copied() != Some(idx) {
            if self.active_stack.len() > 4096 {
                self.active_stack
                    .retain(|&s| s != idx && self.slots[s].active && !self.slots[s].paused);
            }
            self.active_stack.push(idx);
        }
    }

    fn flush_all_active_as_failed(&mut self, acc: &mut DistillAccumulator) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].active {
                let name = self.slots[idx].name.clone();
                self.by_name.remove(&name);
                acc.record_failed_target(&name);
                self.slots[idx].flush_and_deactivate(false, acc, &mut self.total_arena_bytes);
                self.free_slots.push(idx);
            }
        }
        self.active_stack.clear();
    }

    fn discard_all_active(&mut self, acc: &mut DistillAccumulator) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].active {
                let name = self.slots[idx].name.clone();
                self.by_name.remove(&name);
                acc.folded_lines +=
                    self.slots[idx].discard_and_deactivate(&mut self.total_arena_bytes);
                self.free_slots.push(idx);
            }
        }
        self.active_stack.clear();
    }
}

/// Strips Go's trailing ` (0.01s)` duration from `--- PASS: TestFoo/sub with space (0.01s)`
/// so subtest names containing spaces stay 100% intact (`DeepSeek F3`).
fn extract_go_result_test_name(rest: &str) -> &str {
    if let Some((name, dur)) = rest.rsplit_once(" (")
        && dur.ends_with(')')
    {
        return name.trim();
    }
    rest.split_whitespace().next().unwrap_or(rest)
}

impl LanguageParser for GoParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::GoCheck {
            if !line.trim_ascii().is_empty() {
                acc.push_diag(line);
            }
            return;
        }

        let trimmed = line.trim_ascii();
        if let Some(prev) = self.pending_post_fail_loc.take() {
            if is_empty_go_loc_duplicated_by_error_trace(&prev, prev.trim_ascii(), trimmed) {
                acc.folded_lines += 1;
            } else {
                acc.push_diag(&prev);
            }
        }

        // Go `-race` report (`==================`, `WARNING: DATA RACE`, ..., `==================`).
        // Only the WARNING line opens a report, so a lone separator never swallows counts or targets.
        if line == "==================" {
            self.in_race_report = false;
            acc.push_diag(line);
            return;
        }
        self.in_race_report |= trimmed.starts_with("WARNING: DATA RACE");
        if self.in_race_report {
            if !ends_unclosed_race_report(line, trimmed) {
                acc.push_diag(line);
                return;
            }
            self.in_race_report = false;
        }

        // `=== RUN   TestFoo`, `=== PAUSE TestFoo`, `=== CONT  TestFoo`, `=== NAME  TestParent`
        if let Some(after_eq) = line.strip_prefix("=== ") {
            if let Some(name) = after_eq.strip_prefix("RUN").map(str::trim)
                && !name.is_empty()
            {
                self.in_post_fail_detail = false;
                self.in_panic_or_build_err = false;
                acc.saw_structured_summary = true;
                self.activate_test(name, Some(line));
                return;
            }
            if let Some(name) = after_eq.strip_prefix("PAUSE").map(str::trim)
                && !name.is_empty()
            {
                if let Some(&idx) = self.by_name.get(name) {
                    self.slots[idx].paused = true;
                }
                acc.folded_lines += 1;
                return;
            }
            if let Some(name) = after_eq
                .strip_prefix("CONT")
                .or_else(|| after_eq.strip_prefix("NAME"))
                .map(str::trim)
                && !name.is_empty()
            {
                self.in_post_fail_detail = false;
                self.activate_test(name, None);
                acc.folded_lines += 1;
                return;
            }
        }

        // `--- PASS: TestFoo (0.00s)` / `--- SKIP: TestFoo (0.00s)` / `--- FAIL: TestFoo (0.00s)`
        if let Some(rest) = trimmed.strip_prefix("--- PASS: ") {
            self.in_post_fail_detail = false;
            let name = extract_go_result_test_name(rest);
            acc.remove_failed_target(name);
            let dropped = if let Some(idx) = self.by_name.remove(name) {
                let d = self.slots[idx].discard_and_deactivate(&mut self.total_arena_bytes);
                self.free_slots.push(idx);
                d
            } else {
                0
            };
            acc.passed += 1;
            acc.folded_lines += dropped + 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("--- SKIP: ") {
            self.in_post_fail_detail = false;
            let name = extract_go_result_test_name(rest);
            let dropped = if let Some(idx) = self.by_name.remove(name) {
                let d = self.slots[idx].discard_and_deactivate(&mut self.total_arena_bytes);
                self.free_slots.push(idx);
                d
            } else {
                0
            };
            acc.skipped += 1;
            acc.folded_lines += dropped + 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("--- FAIL: ") {
            let name = extract_go_result_test_name(rest);
            if let Some(idx) = self.by_name.remove(name) {
                self.slots[idx].flush_and_deactivate(true, acc, &mut self.total_arena_bytes);
                self.free_slots.push(idx);
            }
            self.in_post_fail_detail = true;
            self.last_failed_name.clear();
            self.last_failed_name.push_str(name);
            acc.failed += 1;
            acc.saw_structured_summary = true;
            acc.record_failed_target(name);
            acc.push_diag(line);
            return;
        }

        // Package summary lines (strictly unindented so `t.Log("PASS")` never collides!):
        // `ok  	example.com/pkg	0.012s`, `?   	example.com/cmd	[no test files]`, `FAIL	example.com/pkg	0.014s`
        // Never discard active slots on `ok` or `?`: under `go test ./... -v` with `-p > 1`,
        // another package's tests are still buffered in flight; passing `-v` tests discard on `--- PASS:`.
        if line.starts_with("ok  \t") || line.starts_with("ok \t") {
            self.in_post_fail_detail = false;
            self.in_panic_or_build_err = false;
            acc.go_pkgs_passed += 1;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if line.starts_with("?   \t") {
            self.in_post_fail_detail = false;
            self.in_panic_or_build_err = false;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        // Bare `PASS` is the suite verdict only when no test is running or paused; otherwise a test printed it.
        if line == "PASS" && self.by_name.is_empty() {
            self.in_post_fail_detail = false;
            self.in_panic_or_build_err = false;
            self.discard_all_active(acc);
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if line.starts_with("FAIL\t") || line == "FAIL" {
            self.in_post_fail_detail = false;
            self.in_panic_or_build_err = false;
            self.flush_all_active_as_failed(acc);
            acc.saw_structured_summary = true;
            if line.starts_with("FAIL\t")
                && !((line.ends_with("[build failed]") || line.ends_with("[setup failed]"))
                    && acc.has_diag())
            {
                acc.push_diag(line);
            } else {
                acc.folded_lines += 1;
            }
            return;
        }

        // Go panic or compiler error (`# pkg/path` or `# pkg/path [pkg/path.test]` at column 0, `panic:`, `fatal error:`)
        let is_pkg_build_hdr = is_go_build_header(line) && self.current_slot().is_none();
        if is_pkg_build_hdr
            || trimmed.starts_with("panic:")
            || trimmed.starts_with("fatal error:")
            || is_goroutine_dump_header(trimmed)
        {
            self.in_panic_or_build_err = true;
            if let Some(idx) = self.current_slot() {
                self.active_stack.pop();
                let name = self.slots[idx].name.clone();
                self.by_name.remove(&name);
                acc.record_failed_target(&name);
                self.slots[idx].flush_and_deactivate(false, acc, &mut self.total_arena_bytes);
                self.free_slots.push(idx);
            }
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }

        if self.in_panic_or_build_err {
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }

        // In non-`-v` `go test`, multi-line `t.Errorf` and `testify` diffs appear right after `--- FAIL:`
        // and are always indented (` ` or `\t`); an unindented line starts subsequent test/package output.
        if self.in_post_fail_detail {
            if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
                if is_testify_redundant_test_line(line, trimmed, &self.last_failed_name) {
                    acc.folded_lines += 1;
                    return;
                }
                if line.starts_with("    ") && trimmed.ends_with(':') && trimmed.contains(".go:") {
                    self.pending_post_fail_loc = Some(line.to_string());
                    return;
                }
                acc.push_diag(line);
                return;
            }
            self.in_post_fail_detail = false;
        }

        // Buffer `t.Log` / `fmt.Println` output under the currently active `-v` test in O(1) via slot index!
        if let Some(idx) = self.current_slot() {
            let arena = &mut self.total_arena_bytes;
            self.slots[idx].push(line, arena);
            return;
        }

        if line.starts_with("    ") && line.contains(".go:") {
            acc.note_non_passing_tail(line);
            acc.push_diag(line);
            return;
        }
        if (trimmed.starts_with("coverage: ") && trimmed.ends_with(" of statements"))
            || trimmed.starts_with("go: downloading ")
        {
            acc.folded_lines += 1;
            return;
        }
        if is_glog_or_klog_line(trimmed) && acc.has_diag() {
            acc.folded_lines += 1;
            return;
        }
        acc.note_non_passing_tail(line);
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        if let Some(prev) = self.pending_post_fail_loc.take() {
            acc.push_diag(&prev);
        }
        if self.kind == RunnerKind::GoCheck {
            acc.saw_structured_summary = true;
        }
        if exit_code == 0 {
            self.discard_all_active(acc);
        } else {
            self.flush_all_active_as_failed(acc);
        }
        if acc.failed > 0 && acc.has_diag() && !acc.crash_tail.is_empty() {
            let mut removed_klog = 0usize;
            acc.crash_tail.retain(|l| {
                if is_glog_or_klog_line(l.trim_ascii()) {
                    removed_klog += 1;
                    false
                } else {
                    true
                }
            });
            if removed_klog > 0 {
                acc.folded_lines += removed_klog;
                acc.crash_tail_bytes = acc.crash_tail.iter().map(String::len).sum();
            }
        }
        acc.flush_stack();
    }
}

/// Matches `glog` / Kubernetes `klog` prefixes (`[IWEF]MMDD HH:MM:SS.uuuuuu ...`).
#[inline]
fn is_glog_or_klog_line(trimmed: &str) -> bool {
    let b = trimmed.as_bytes();
    b.len() >= 15
        && matches!(b[0], b'I' | b'W' | b'E' | b'F')
        && b[1..5].iter().all(u8::is_ascii_digit)
        && b[5] == b' '
        && b[6..8].iter().all(u8::is_ascii_digit)
        && b[8] == b':'
        && b[9..11].iter().all(u8::is_ascii_digit)
        && b[11] == b':'
        && b[12..14].iter().all(u8::is_ascii_digit)
        && b[14] == b'.'
}

#[inline]
fn is_klog_info_line(trimmed: &str) -> bool {
    trimmed.starts_with('I') && is_glog_or_klog_line(trimmed)
}

/// Folds `stretchr/testify`'s `\tTest:       \t<TestName>` line when `<TestName>` literally matches
/// the failing Go test name already emitted on `--- FAIL: <TestName>`.
#[inline]
fn is_testify_redundant_test_line(line: &str, trimmed: &str, expected_test_name: &str) -> bool {
    !expected_test_name.is_empty()
        && (line.starts_with(' ') || line.starts_with('\t'))
        && trimmed.strip_prefix("Test:").is_some_and(|rest| rest.trim_ascii() == expected_test_name)
}

/// Folds Go's empty `    <basename>.go:<line>:` header stub when the very next line is a `testify`
/// `Error Trace:` line ending in the exact same `<basename>.go:<line>` with its full path.
#[inline]
fn is_empty_go_loc_duplicated_by_error_trace(
    line: &str,
    trimmed: &str,
    next_trimmed: &str,
) -> bool {
    if !(line.starts_with("    ") || line.starts_with('\t')) {
        return false;
    }
    let Some(loc_no_colon) = trimmed.strip_suffix(':') else {
        return false;
    };
    if loc_no_colon.contains([' ', '\t']) || !loc_no_colon.contains(".go:") {
        return false;
    }
    let Some(trace_rhs) = next_trimmed.strip_prefix("Error Trace:") else {
        return false;
    };
    let trace_path = trace_rhs.trim_ascii();
    let Some(prefix) = trace_path.strip_suffix(loc_no_colon) else {
        return false;
    };
    prefix.is_empty() || prefix.ends_with(['/', '\\'])
}

/// Result lines that end a `-race` report whose closing separator never arrived.
#[inline]
fn ends_unclosed_race_report(line: &str, trimmed: &str) -> bool {
    trimmed.starts_with("--- FAIL:")
        || line == "FAIL"
        || line.starts_with("FAIL\t")
        || line.starts_with("ok  \t")
        || line.starts_with("exit status ")
}

#[inline]
fn is_go_build_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("# ").map(str::trim) else { return false };
    if rest.is_empty() {
        return false;
    }
    match rest.split_once(' ') {
        None => true,
        Some((_, suffix)) => suffix.starts_with('[') && suffix.ends_with(']'),
    }
}

#[inline]
fn is_goroutine_dump_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("goroutine ") else { return false };
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0 && rest[i..].starts_with(" [")
}
