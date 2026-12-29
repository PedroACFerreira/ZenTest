//! Lossless-on-failure streaming parser for Python (`pytest`, `unittest`, `ruff`, `ty`, `pyright`).

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PySection {
    SessionOrProgress,
    FailuresOrErrors,
    Warnings,
    ShortSummary,
}

pub(crate) struct PythonParser {
    kind: RunnerKind,
    section: PySection,
    in_captured_call: bool,
    nested_session_depth: usize,
    in_unittest_fail: bool,
    dot_passed: usize,
    dot_skipped: usize,
    fail_dot_lines: Vec<String>,
}

impl PythonParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            section: PySection::SessionOrProgress,
            in_captured_call: false,
            nested_session_depth: 0,
            in_unittest_fail: false,
            dot_passed: 0,
            dot_skipped: 0,
            fail_dot_lines: Vec::new(),
        }
    }
}

impl LanguageParser for PythonParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::PythonCheck {
            self.feed_python_checker_line(line, acc);
            return;
        }
        if self.kind == RunnerKind::Unittest {
            self.feed_unittest_line(line, acc);
            return;
        }

        let trimmed = line.trim();

        // Track `--- Captured stdout/stderr/log ... ---` and nested `pytester` sessions inside `FAILURES`/`ERRORS`
        // so inner `=== FAILURES ===`, `___ inner_test ___`, or `=== short test summary info ===` never break outer FAILURES!
        if self.section == PySection::FailuresOrErrors {
            if line.starts_with("---") && trimmed.ends_with("---") && line.contains("Captured ") {
                self.in_captured_call = true;
                acc.push_diag(line);
                return;
            }
            if self.nested_session_depth > 0 {
                if line.starts_with("===") && trimmed.ends_with("===") && trimmed.len() >= 10 {
                    let inner = trimmed.trim_matches('=').trim();
                    if inner == "test session starts" {
                        self.nested_session_depth += 1;
                    } else if is_pytest_final_banner_shape(inner) {
                        self.nested_session_depth -= 1;
                    }
                }
                acc.push_diag(line);
                return;
            }
            if self.in_captured_call
                && line.starts_with("===")
                && trimmed.ends_with("===")
                && trimmed.len() >= 10
                && trimmed.trim_matches('=').trim() == "test session starts"
            {
                self.nested_session_depth = 1;
                acc.push_diag(line);
                return;
            }
            if line.starts_with("___") && trimmed.ends_with("___") && trimmed.len() >= 10 {
                self.in_captured_call = false;
                acc.flush_stack();
                acc.push_diag(line);
                return;
            }
        }

        // Real outer pytest section banners always start at column 0 (`=== ... ===`)
        if line.starts_with("===") && trimmed.ends_with("===") && trimmed.len() >= 10 {
            let inner = trimmed.trim_matches('=').trim();
            if inner == "short test summary info" {
                acc.flush_stack();
                self.in_captured_call = false;
                self.nested_session_depth = 0;
                self.section = PySection::ShortSummary;
                acc.push_diag(line);
                return;
            }
            if inner == "FAILURES" || inner == "ERRORS" {
                acc.flush_stack();
                self.in_captured_call = false;
                self.nested_session_depth = 0;
                self.section = PySection::FailuresOrErrors;
                acc.saw_structured_summary = true;
                acc.push_diag(line);
                return;
            }
            if !(self.section == PySection::FailuresOrErrors && self.in_captured_call) {
                if inner == "warnings summary" {
                    acc.flush_stack();
                    self.section = PySection::Warnings;
                    acc.folded_lines += 1;
                    return;
                }
                if (inner == "test session starts" || inner.starts_with("slowest "))
                    && self.section != PySection::FailuresOrErrors
                {
                    acc.flush_stack();
                    self.section = PySection::SessionOrProgress;
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if parse_pytest_final_banner(inner, acc) {
                    acc.flush_stack();
                    self.section = PySection::SessionOrProgress;
                    acc.folded_lines += 1;
                    return;
                }
                if self.section == PySection::Warnings {
                    acc.flush_stack();
                    self.section = PySection::SessionOrProgress;
                    acc.note_non_passing_tail(line);
                    return;
                }
            }
        }

        match self.section {
            PySection::FailuresOrErrors => {
                acc.push_diag_with_stack_filter(line, self.kind);
            }
            PySection::Warnings => {
                if trimmed.starts_with("-- Docs: https://docs.pytest.org") {
                    // `-- Docs:` is always the closing line of pytest's warnings summary!
                    self.section = PySection::SessionOrProgress;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.is_empty() {
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.contains("Warning:") || trimmed.contains("warning:") {
                    acc.warnings.add(trimmed);
                }
                acc.folded_lines += 1;
            }
            PySection::ShortSummary => {
                if let Some(rest) = trimmed.strip_prefix("FAILED ") {
                    let node_id = rest.split(" - ").next().unwrap_or(rest).trim();
                    acc.record_failed_target(node_id);
                    acc.push_diag(line);
                } else if let Some(rest) = trimmed.strip_prefix("ERROR ") {
                    let node_id = rest.split(" - ").next().unwrap_or(rest).trim();
                    acc.record_failed_target(node_id);
                    acc.push_diag(line);
                } else if trimmed.starts_with("SKIPPED ") || trimmed.starts_with("XFAIL ") {
                    acc.folded_lines += 1;
                } else if !trimmed.is_empty() {
                    acc.push_diag(line);
                }
            }
            PySection::SessionOrProgress => {
                if is_pytest_header_line(trimmed) {
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                // Verbose per-test status: `tests/test_x.py::test_ok PASSED [ 12%]`
                if let Some((node_id, status)) = split_pytest_verbose_status(trimmed) {
                    acc.saw_structured_summary = true;
                    match status {
                        "PASSED" | "XFAIL" | "XPASS" => {
                            acc.passed += 1;
                            acc.folded_lines += 1;
                            if status == "XPASS" {
                                acc.note_non_passing_tail(line);
                            }
                        }
                        "SKIPPED" => {
                            acc.skipped += 1;
                            acc.folded_lines += 1;
                        }
                        "FAILED" | "ERROR" => {
                            acc.failed += 1;
                            acc.record_failed_target(node_id);
                            acc.push_diag(line);
                        }
                        _ => acc.note_non_passing_tail(line),
                    }
                    return;
                }
                // Compact progress line: `tests/test_foo.py ....sF.. [ 42%]` or `-q` `....s... [100%]`
                if let Some((dots_passed, dots_skipped, has_fail)) = parse_pytest_dot_line(trimmed)
                {
                    acc.saw_structured_summary = true;
                    self.dot_passed += dots_passed;
                    self.dot_skipped += dots_skipped;
                    acc.folded_lines += 1;
                    if has_fail && self.fail_dot_lines.len() < 16 {
                        self.fail_dot_lines.push(line.to_string());
                    }
                    return;
                }
                if parse_pytest_final_banner(trimmed, acc) {
                    acc.folded_lines += 1;
                    return;
                }
                acc.note_non_passing_tail(line);
            }
        }
    }

    fn finish(&mut self, _exit_code: i32, acc: &mut DistillAccumulator) {
        acc.flush_stack();
        if self.kind == RunnerKind::PythonCheck {
            acc.saw_structured_summary = true;
        }
        if acc.passed == 0 && self.dot_passed > 0 {
            acc.passed = self.dot_passed;
        }
        if acc.skipped == 0 && self.dot_skipped > 0 {
            acc.skipped = self.dot_skipped;
        }
        if acc.diag_lines.is_empty() {
            for dl in self.fail_dot_lines.drain(..) {
                acc.push_diag(&dl);
            }
        }
    }
}

impl PythonParser {
    fn feed_python_checker_line(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if t.is_empty()
            || t == "All checks passed!"
            || t.starts_with("0 errors, 0 warnings")
            || t == "Found 0 errors."
            || t == "Success: no issues found"
        {
            acc.saw_structured_summary = true;
            if !t.is_empty() {
                acc.folded_lines += 1;
            }
            return;
        }
        if (t.starts_with("warning:") || t.contains(": warning:")) && !acc.warnings.add(t) {
            acc.folded_lines += 1;
            return;
        }
        acc.push_diag(line);
    }

    fn feed_unittest_line(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if t.starts_with("======") && t.len() >= 40 {
            self.in_unittest_fail = true;
            acc.push_diag(line);
            return;
        }
        if self.in_unittest_fail {
            if let Some(rest) = t.strip_prefix("FAIL: ").or_else(|| t.strip_prefix("ERROR: ")) {
                acc.failed += 1;
                if let Some((meth, cls_part)) = rest.split_once(" (") {
                    let cls = cls_part.trim_end_matches(')');
                    let suffix = format!(".{meth}");
                    let target = if cls.ends_with(&suffix) {
                        cls.to_string()
                    } else {
                        format!("{cls}.{meth}")
                    };
                    acc.record_failed_target(&target);
                }
            }
            if t.starts_with("Ran ") && t.contains(" test") && t.contains(" in ") {
                self.in_unittest_fail = false;
                parse_unittest_ran_line(t, acc);
                acc.folded_lines += 1;
                return;
            }
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }
        if t.ends_with(" ... ok") {
            acc.passed += 1;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if t.contains(" ... skipped") {
            acc.skipped += 1;
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if !t.is_empty() && t.bytes().all(|b| matches!(b, b'.' | b's' | b'F' | b'E')) {
            self.dot_passed += t.bytes().filter(|&b| b == b'.').count();
            self.dot_skipped += t.bytes().filter(|&b| b == b's').count();
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        if t.starts_with("Ran ") && t.contains(" test") && t.contains(" in ") {
            parse_unittest_ran_line(t, acc);
            acc.folded_lines += 1;
            return;
        }
        if t == "OK" || t.starts_with("OK (skipped=") {
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        acc.note_non_passing_tail(line);
    }
}

fn parse_unittest_ran_line(t: &str, acc: &mut DistillAccumulator) {
    acc.saw_structured_summary = true;
    if let Some(n) = t
        .strip_prefix("Ran ")
        .and_then(|r| r.split_whitespace().next())
        .and_then(|x| x.parse::<usize>().ok())
        && acc.passed == 0
        && acc.failed == 0
    {
        acc.passed = n.saturating_sub(acc.skipped);
    }
}

fn is_pytest_header_line(t: &str) -> bool {
    t.starts_with("platform ")
        || t.starts_with("rootdir:")
        || t.starts_with("configfile:")
        || t.starts_with("plugins:")
        || t.starts_with("cachedir:")
        || (t.starts_with("collected ") && t.contains(" item"))
        || t == "collecting ... "
}

fn split_pytest_verbose_status(t: &str) -> Option<(&str, &str)> {
    let core = if t.ends_with("%]")
        && let Some(lb) = t.rfind('[')
    {
        t[..lb].trim_end()
    } else {
        t
    };
    let (lhs, status) = core.rsplit_once(' ')?;
    if lhs.contains("::")
        && matches!(status, "PASSED" | "FAILED" | "SKIPPED" | "ERROR" | "XFAIL" | "XPASS")
    {
        Some((lhs.trim(), status))
    } else {
        None
    }
}

fn parse_pytest_dot_line(t: &str) -> Option<(usize, usize, bool)> {
    let core = if t.ends_with("%]")
        && let Some(lb) = t.rfind('[')
    {
        t[..lb].trim_end()
    } else if !t.is_empty()
        && t.bytes().all(|b| matches!(b, b'.' | b's' | b'F' | b'E' | b'x' | b'X'))
    {
        t
    } else {
        return None;
    };
    let dots = if let Some((path_part, d)) = core.rsplit_once(' ') {
        if !(path_part.ends_with(".py") || path_part.contains('/')) {
            return None;
        }
        d
    } else {
        core
    };
    if dots.is_empty()
        || !dots.bytes().all(|b| matches!(b, b'.' | b's' | b'F' | b'E' | b'x' | b'X'))
    {
        return None;
    }
    let p = dots.bytes().filter(|&b| matches!(b, b'.' | b'x')).count();
    let s = dots.bytes().filter(|&b| b == b's').count();
    let f = dots.bytes().any(|b| matches!(b, b'F' | b'E'));
    Some((p, s, f))
}

fn is_pytest_final_banner_shape(inner: &str) -> bool {
    // Matches any closing pytest session banner (`=== 1 passed in 0.01s ===`,
    // `=== no tests ran in 0.01s ===`, `=== 2 tests collected in 0.01s ===`, `=== ... in 75.2s (0:01:15) ===`).
    let Some((lhs, dur_part)) = inner.rsplit_once(" in ") else {
        return false;
    };
    if lhs.trim().is_empty() {
        return false;
    }
    let dur_tok = dur_part.split_whitespace().next().unwrap_or("");
    dur_tok.len() >= 2
        && dur_tok.ends_with('s')
        && dur_tok[..dur_tok.len() - 1].bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn parse_pytest_final_banner(inner: &str, acc: &mut DistillAccumulator) -> bool {
    let Some((counts_part, dur_part)) = inner.rsplit_once(" in ") else {
        return false;
    };
    // Pytest prints either `in 1.42s` or `in 75.20s (0:01:15)` for runs > 60s!
    let dur_tok = dur_part.split_whitespace().next().unwrap_or("");
    if !dur_tok.ends_with('s')
        || !dur_tok[..dur_tok.len() - 1].bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return false;
    }
    let mut matched_any = false;
    for seg in counts_part.split(',') {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        if toks.len() >= 2
            && let Ok(n) = toks[0].parse::<usize>()
        {
            match toks[1] {
                "passed" | "xfailed" | "xpassed" => {
                    acc.passed = acc.passed.max(n);
                    matched_any = true;
                }
                "failed" | "error" | "errors" => {
                    acc.failed = acc.failed.max(n);
                    matched_any = true;
                }
                "skipped" | "deselected" => {
                    if toks[1] == "skipped" {
                        acc.skipped = acc.skipped.max(n);
                    }
                    matched_any = true;
                }
                "warning" | "warnings" => {
                    matched_any = true;
                }
                _ => {}
            }
        }
    }
    if matched_any {
        acc.saw_structured_summary = true;
    }
    matched_any
}
