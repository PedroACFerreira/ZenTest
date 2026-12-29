//! Lossless-on-failure streaming parser for Go (`go test` with parallel subtest buffers, `-race`, & `go vet`).

use std::collections::{HashMap, VecDeque};

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

const HEAD_PER_TEST_LINES: usize = 512;
const TAIL_PER_TEST_LINES: usize = 512;

#[derive(Default)]
struct TestBuffer {
    head: Vec<String>,
    tail: VecDeque<String>,
    omitted: usize,
}

impl TestBuffer {
    fn with_first(line: String) -> Self {
        Self { head: vec![line], tail: VecDeque::new(), omitted: 0 }
    }

    fn push(&mut self, line: String) {
        if self.head.len() < HEAD_PER_TEST_LINES {
            self.head.push(line);
        } else {
            if self.tail.len() >= TAIL_PER_TEST_LINES {
                self.tail.pop_front();
                self.omitted += 1;
            }
            self.tail.push_back(line);
        }
    }

    fn total_lines(&self) -> usize {
        self.head.len() + self.omitted + self.tail.len()
    }

    fn flush_into(self, acc: &mut DistillAccumulator) {
        for l in self.head {
            acc.push_diag(&l);
        }
        if self.omitted > 0 {
            acc.push_diag(&format!("    ... [{} test log lines omitted]", self.omitted));
            acc.folded_lines += self.omitted;
        }
        for l in self.tail {
            acc.push_diag(&l);
        }
    }
}

pub(crate) struct GoParser {
    kind: RunnerKind,
    current_test: Option<String>,
    active_buffers: HashMap<String, TestBuffer>,
    active_order: Vec<String>,
    pkg_passed: usize,
    in_panic_or_build_err: bool,
    in_post_fail_detail: bool,
    in_race_report: bool,
}

impl GoParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            current_test: None,
            active_buffers: HashMap::new(),
            active_order: Vec::new(),
            pkg_passed: 0,
            in_panic_or_build_err: false,
            in_post_fail_detail: false,
            in_race_report: false,
        }
    }
}

impl LanguageParser for GoParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::GoCheck {
            if !line.trim().is_empty() {
                acc.push_diag(line);
            }
            return;
        }

        let trimmed = line.trim();

        // Go `-race` detector block (`==================` ... `WARNING: DATA RACE` ... `==================`)
        if trimmed == "==================" {
            self.in_race_report = !self.in_race_report;
            acc.push_diag(line);
            return;
        }
        if self.in_race_report || trimmed.starts_with("WARNING: DATA RACE") {
            self.in_race_report = true;
            acc.push_diag(line);
            return;
        }

        // `=== RUN   TestFoo`, `=== PAUSE TestFoo`, `=== CONT  TestFoo`, `=== NAME  TestParent`
        if let Some(name) = trimmed.strip_prefix("=== RUN").map(str::trim)
            && !name.is_empty()
        {
            self.in_post_fail_detail = false;
            acc.saw_structured_summary = true;
            self.current_test = Some(name.to_string());
            if !self.active_buffers.contains_key(name) {
                self.active_order.push(name.to_string());
                self.active_buffers
                    .insert(name.to_string(), TestBuffer::with_first(line.to_string()));
            }
            return;
        }
        if let Some(name) = trimmed.strip_prefix("=== PAUSE").map(str::trim)
            && !name.is_empty()
        {
            if self.current_test.as_deref() == Some(name) {
                self.current_test = None;
            }
            acc.folded_lines += 1;
            return;
        }
        if let Some(name) = trimmed
            .strip_prefix("=== CONT")
            .or_else(|| trimmed.strip_prefix("=== NAME"))
            .map(str::trim)
            && !name.is_empty()
        {
            self.in_post_fail_detail = false;
            self.current_test = Some(name.to_string());
            self.active_buffers.entry(name.to_string()).or_insert_with(|| {
                self.active_order.push(name.to_string());
                TestBuffer::default()
            });
            acc.folded_lines += 1;
            return;
        }

        // `--- PASS: TestFoo (0.00s)` / `--- SKIP: TestFoo (0.00s)` / `--- FAIL: TestFoo (0.00s)`
        if let Some(rest) = trimmed.strip_prefix("--- PASS: ") {
            self.in_post_fail_detail = false;
            let name = rest.split_whitespace().next().unwrap_or(rest);
            let dropped = self.active_buffers.remove(name).map_or(0, |b| b.total_lines());
            if self.current_test.as_deref() == Some(name) {
                self.current_test = None;
            }
            acc.passed += 1;
            acc.folded_lines += dropped + 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("--- SKIP: ") {
            self.in_post_fail_detail = false;
            let name = rest.split_whitespace().next().unwrap_or(rest);
            let dropped = self.active_buffers.remove(name).map_or(0, |b| b.total_lines());
            if self.current_test.as_deref() == Some(name) {
                self.current_test = None;
            }
            acc.skipped += 1;
            acc.folded_lines += dropped + 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("--- FAIL: ") {
            let name = rest.split_whitespace().next().unwrap_or(rest);
            if let Some(buffered) = self.active_buffers.remove(name) {
                buffered.flush_into(acc);
            }
            if self.current_test.as_deref() == Some(name) {
                self.current_test = None;
            }
            self.in_post_fail_detail = true;
            acc.failed += 1;
            acc.saw_structured_summary = true;
            acc.record_failed_target(name);
            acc.push_diag(line);
            return;
        }

        // Package summary lines: `ok  	example.com/pkg	0.012s`, `?   	example.com/cmd	[no test files]`, `FAIL	example.com/pkg	0.014s`
        if line.starts_with("ok  \t") || line.starts_with("ok \t") {
            self.in_post_fail_detail = false;
            self.pkg_passed += 1;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if line.starts_with("?   \t") || trimmed == "PASS" {
            self.in_post_fail_detail = false;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if line.starts_with("FAIL\t") || trimmed == "FAIL" {
            self.in_post_fail_detail = false;
            self.current_test = None;
            acc.saw_structured_summary = true;
            acc.push_diag(line);
            return;
        }

        // Go panic or compiler error (`# pkg/path`, `panic: `, `fatal error: `)
        if line.starts_with("# ")
            || trimmed.starts_with("panic:")
            || trimmed.starts_with("fatal error:")
            || trimmed.starts_with("goroutine ")
        {
            self.in_panic_or_build_err = true;
            if let Some(cur) = self.current_test.take()
                && let Some(buffered) = self.active_buffers.remove(&cur)
            {
                acc.record_failed_target(&cur);
                buffered.flush_into(acc);
            }
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }

        if self.in_panic_or_build_err {
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }

        // In non-`-v` `go test`, multi-line `t.Errorf` and `testify` diffs appear right after `--- FAIL:`!
        if self.in_post_fail_detail {
            acc.push_diag(line);
            return;
        }

        // Buffer `t.Log` / `fmt.Println` output under the currently active `-v` test
        if let Some(ref cur) = self.current_test
            && let Some(buf) = self.active_buffers.get_mut(cur)
        {
            buf.push(line.to_string());
            return;
        }

        acc.note_non_passing_tail(line);
        if line.starts_with("    ") && line.contains(".go:") {
            acc.push_diag(line);
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::GoCheck {
            acc.saw_structured_summary = true;
        }
        if acc.passed == 0 && self.pkg_passed > 0 {
            acc.passed = self.pkg_passed;
        }
        if exit_code != 0 {
            for name in &self.active_order {
                if let Some(buffered) = self.active_buffers.remove(name) {
                    acc.record_failed_target(name);
                    buffered.flush_into(acc);
                }
            }
        }
        acc.flush_stack();
    }
}
