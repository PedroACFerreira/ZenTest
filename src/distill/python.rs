//! Lossless-on-failure streaming parser for Python (`pytest`, `pytest-xdist`, `unittest`, `ruff`, `ty`, `pyright`).

use super::{DistillAccumulator, FastU64Set, LanguageParser};
use crate::cli::RunnerKind;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PySection {
    SessionOrProgress,
    FailuresOrErrors,
    Warnings,
    ShortSummary,
}

const MAX_BUFFERED_PY_BLOCK_BYTES: usize = 256 * 1024;
const MAX_ROOT_CAUSE_SIGS: usize = 64;

pub(crate) struct PythonParser {
    kind: RunnerKind,
    section: PySection,
    in_captured_call: bool,
    nested_session_depth: usize,
    /// `FAILED`/`ERROR` ids and final banner seen while nested. If that banner turns out to end the
    /// run, the nested session had died without its own banner and these are the outer results.
    nested_targets: Vec<String>,
    nested_end_banner: Option<String>,
    in_unittest_fail: bool,
    in_fatal: bool,
    dot_passed: usize,
    dot_skipped: usize,
    dot_failed: usize,
    fail_dot_lines: Vec<String>,
    pending_warning_prefix: Option<String>,
    cur_block_header: Option<String>,
    cur_block_name: String,
    cur_block_lines: Vec<String>,
    cur_block_bytes: usize,
    cur_block_has_captured: bool,
    cur_block_nested: bool,
    cur_block_overflowed: bool,
    /// `(hash, loc_line, joined_e_lines, first_test_name, dup_count, overflow_unflushed)`
    seen_root_causes: Vec<(u64, String, String, String, usize, usize)>,
    checker_warn_exemplars: Vec<String>,
    in_checker_code_frame: bool,
    in_checker_warning_block: bool,
    in_folded_defined_here_frame: bool,
    cur_warn_is_duplicate: bool,
    checker_error_count: usize,
    cur_checker_primary_loc: String,
    last_checker_info_label: String,
    pending_defined_here: Option<String>,
    seen_defined_here_spans: Vec<u64>,
    cur_checker_headline: String,
    cur_checker_rule_code: String,
    cur_checker_is_autofix: bool,
    cur_frame_emitted_subline: bool,
    last_emitted_ruff_headline: String,
    last_emitted_ruff_code: String,
    seen_exact_ruff_headlines: FastU64Set,
    /// `(rule_code, first_headline_hash, is_single_variant)`
    seen_ruff_code_state: Vec<(String, u64, bool)>,
    seen_checker_rule_helps: Vec<u64>,
}

const MAX_INLINE_DUP_ONE_LINERS: usize = 9;

impl PythonParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            section: PySection::SessionOrProgress,
            in_captured_call: false,
            nested_session_depth: 0,
            nested_targets: Vec::new(),
            nested_end_banner: None,
            in_unittest_fail: false,
            in_fatal: false,
            dot_passed: 0,
            dot_skipped: 0,
            dot_failed: 0,
            fail_dot_lines: Vec::new(),
            pending_warning_prefix: None,
            cur_block_header: None,
            cur_block_name: String::new(),
            cur_block_lines: Vec::new(),
            cur_block_bytes: 0,
            cur_block_has_captured: false,
            cur_block_nested: false,
            cur_block_overflowed: false,
            seen_root_causes: Vec::new(),
            checker_warn_exemplars: Vec::new(),
            in_checker_code_frame: false,
            in_checker_warning_block: false,
            in_folded_defined_here_frame: false,
            cur_warn_is_duplicate: false,
            checker_error_count: 0,
            cur_checker_primary_loc: String::new(),
            last_checker_info_label: String::new(),
            pending_defined_here: None,
            seen_defined_here_spans: Vec::new(),
            cur_checker_headline: String::new(),
            cur_checker_rule_code: String::new(),
            cur_checker_is_autofix: false,
            cur_frame_emitted_subline: false,
            last_emitted_ruff_headline: String::new(),
            last_emitted_ruff_code: String::new(),
            seen_exact_ruff_headlines: FastU64Set::default(),
            seen_ruff_code_state: Vec::new(),
            seen_checker_rule_helps: Vec::new(),
        }
    }

    fn flush_root_cause_overflows(&mut self, acc: &mut DistillAccumulator) {
        for (_, loc_line, _, first_name, _, overflow) in &mut self.seen_root_causes {
            if *overflow > 0 {
                acc.push_diag(&format!(
                    "... [+{overflow} more tests failed with same root cause as {first_name} -> {loc_line}]"
                ));
                *overflow = 0;
            }
        }
    }

    fn push_cur_block_or_diag(&mut self, line: &str, acc: &mut DistillAccumulator) {
        if self.cur_block_header.is_some() && !self.cur_block_overflowed {
            if self.cur_block_bytes + line.len() <= MAX_BUFFERED_PY_BLOCK_BYTES {
                self.cur_block_bytes += line.len() + 1;
                self.cur_block_lines.push(line.to_string());
                return;
            }
            self.cur_block_overflowed = true;
            if let Some(ref hdr) = self.cur_block_header {
                acc.push_diag(hdr);
            }
            for l in self.cur_block_lines.drain(..) {
                acc.push_diag_with_stack_filter(&l, self.kind);
            }
            self.cur_block_bytes = 0;
        }
        acc.push_diag_with_stack_filter(line, self.kind);
    }

    fn flush_pending_warning(&mut self, acc: &mut DistillAccumulator) {
        if let Some(prefix) = self.pending_warning_prefix.take() {
            acc.warnings.add(&prefix);
        }
    }

    fn flush_failure_block(&mut self, acc: &mut DistillAccumulator) {
        let Some(hdr) = self.cur_block_header.take() else {
            acc.flush_stack();
            return;
        };
        if self.cur_block_overflowed {
            self.cur_block_lines.clear();
            self.cur_block_bytes = 0;
            self.cur_block_overflowed = false;
            acc.flush_stack();
            return;
        }
        let can_dedup = !self.cur_block_has_captured
            && !self.cur_block_nested
            && self.cur_block_lines.len() >= 6;
        if can_dedup
            && let Some((loc_line, e_joined)) = extract_py_root_cause_sig(&self.cur_block_lines)
        {
            let mut sig_bytes = Vec::with_capacity(loc_line.len() + 1 + e_joined.len());
            sig_bytes.extend_from_slice(loc_line.as_bytes());
            sig_bytes.push(0xff);
            sig_bytes.extend_from_slice(e_joined.as_bytes());
            let h = crate::auth::fast_hash64(&sig_bytes);
            if let Some((_, _, _, first_name, dup_count, overflow)) = self
                .seen_root_causes
                .iter_mut()
                .find(|(eh, eloc, ee, _, _, _)| *eh == h && eloc == &loc_line && ee == &e_joined)
            {
                let folded = self.cur_block_lines.len();
                self.cur_block_lines.clear();
                self.cur_block_bytes = 0;
                acc.folded_lines += folded;
                *dup_count += 1;
                if *dup_count <= MAX_INLINE_DUP_ONE_LINERS {
                    acc.push_diag(&format!(
                        "___ {} ___ [same failure as {first_name} -> {loc_line}]",
                        self.cur_block_name
                    ));
                } else {
                    *overflow += 1;
                    acc.folded_lines += 1;
                }
                return;
            }
            if self.seen_root_causes.len() < MAX_ROOT_CAUSE_SIGS {
                self.seen_root_causes.push((
                    h,
                    loc_line,
                    e_joined,
                    self.cur_block_name.clone(),
                    0,
                    0,
                ));
            }
        }

        acc.push_diag(&hdr);
        let skip_setup_trim = self.cur_block_has_captured || self.cur_block_nested;
        emit_trimmed_pytest_block_lines(&self.cur_block_lines, skip_setup_trim, self.kind, acc);
        self.cur_block_lines.clear();
        self.cur_block_bytes = 0;
        acc.flush_stack();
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

        let trimmed = line.trim_ascii();

        // Track `--- Captured stdout/stderr/log ... ---` and nested `pytester` sessions inside `FAILURES`/`ERRORS`
        if self.section == PySection::FailuresOrErrors {
            // Output after the banner proves it closed a real nested session, not the outer run.
            if !trimmed.is_empty() && self.nested_end_banner.take().is_some() {
                self.nested_targets.clear();
            }
            if line.starts_with("---") && trimmed.ends_with("---") && line.contains("Captured ") {
                self.in_captured_call = true;
                self.cur_block_has_captured = true;
                self.push_cur_block_or_diag(line, acc);
                return;
            }
            if self.nested_session_depth > 0 {
                self.cur_block_nested = true;
                if line.starts_with("===") && trimmed.ends_with("===") && trimmed.len() >= 10 {
                    let inner = trimmed.trim_matches('=').trim();
                    if inner == "test session starts" {
                        self.nested_session_depth += 1;
                    } else if matches!(inner, "FAILURES" | "short test summary info") {
                        self.nested_targets.clear();
                    } else if is_pytest_final_banner_shape(inner) {
                        self.nested_session_depth -= 1;
                        self.nested_end_banner = Some(inner.to_string());
                    }
                } else if let Some(rest) =
                    trimmed.strip_prefix("FAILED ").or_else(|| trimmed.strip_prefix("ERROR "))
                {
                    self.nested_targets
                        .push(strip_pytest_reason_outside_brackets(rest).to_string());
                }
                self.push_cur_block_or_diag(line, acc);
                return;
            }
            if self.in_captured_call
                && line.starts_with("===")
                && trimmed.ends_with("===")
                && trimmed.len() >= 10
                && trimmed.trim_matches('=').trim() == "test session starts"
            {
                self.nested_session_depth = 1;
                self.cur_block_nested = true;
                self.push_cur_block_or_diag(line, acc);
                return;
            }
            if let Some(bname) = parse_pytest_block_header(line, trimmed) {
                self.flush_failure_block(acc);
                self.in_captured_call = false;
                if let Some(ct) = bname.strip_prefix("ERROR collecting ") {
                    acc.record_failed_target(ct.trim());
                }
                self.cur_block_name.clear();
                self.cur_block_name.push_str(bname);
                self.cur_block_header = Some(line.to_string());
                self.cur_block_lines.clear();
                self.cur_block_bytes = 0;
                self.cur_block_has_captured = false;
                self.cur_block_nested = false;
                self.cur_block_overflowed = false;
                return;
            }
        }

        // Real outer pytest section banners always start at column 0 (`=== ... ===`)
        if line.starts_with("===") && trimmed.ends_with("===") && trimmed.len() >= 10 {
            let inner = trimmed.trim_matches('=').trim();
            if inner == "short test summary info" {
                self.flush_pending_warning(acc);
                self.flush_failure_block(acc);
                self.flush_root_cause_overflows(acc);
                self.in_captured_call = false;
                self.nested_session_depth = 0;
                self.section = PySection::ShortSummary;
                acc.push_diag(line);
                return;
            }
            if inner == "FAILURES" || inner == "ERRORS" {
                self.flush_pending_warning(acc);
                self.flush_failure_block(acc);
                self.flush_root_cause_overflows(acc);
                self.in_captured_call = false;
                self.nested_session_depth = 0;
                self.section = PySection::FailuresOrErrors;
                acc.saw_structured_summary = true;
                acc.push_diag(line);
                return;
            }
            if !(self.section == PySection::FailuresOrErrors && self.in_captured_call) {
                if self.section == PySection::Warnings {
                    self.flush_pending_warning(acc);
                }
                if inner == "warnings summary" {
                    self.flush_failure_block(acc);
                    self.flush_root_cause_overflows(acc);
                    self.section = PySection::Warnings;
                    acc.folded_lines += 1;
                    return;
                }
                if (inner == "test session starts" || inner.starts_with("slowest "))
                    && self.section != PySection::FailuresOrErrors
                {
                    self.flush_failure_block(acc);
                    self.flush_root_cause_overflows(acc);
                    self.section = PySection::SessionOrProgress;
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if parse_pytest_final_banner(inner, acc) {
                    self.flush_failure_block(acc);
                    self.flush_root_cause_overflows(acc);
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
                if !self.in_captured_call
                    && (trimmed
                        == "Hint: make sure your test modules/packages have valid Python names."
                        || (self.cur_block_name.starts_with("ERROR collecting ")
                            && trimmed.starts_with("ImportError while importing test module '")
                            && trimmed.ends_with("'.")))
                {
                    acc.folded_lines += 1;
                    return;
                }
                self.push_cur_block_or_diag(line, acc);
            }
            PySection::Warnings => {
                if trimmed.starts_with("-- Docs: https://docs.pytest.org") {
                    self.flush_pending_warning(acc);
                    self.section = PySection::SessionOrProgress;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.is_empty() {
                    self.flush_pending_warning(acc);
                    acc.folded_lines += 1;
                    return;
                }
                if let Some(prefix) = self.pending_warning_prefix.take() {
                    if (line.starts_with(' ') || line.starts_with('\t'))
                        && !(trimmed.contains("Warning:") || trimmed.contains("warning:"))
                    {
                        acc.warnings.add(&format!("{prefix} {trimmed}"));
                        acc.folded_lines += 1;
                        return;
                    }
                    acc.warnings.add(&prefix);
                }
                if trimmed.ends_with("Warning:") || trimmed.ends_with("warning:") {
                    self.pending_warning_prefix = Some(trimmed.to_string());
                } else if trimmed.contains("Warning:") || trimmed.contains("warning:") {
                    acc.warnings.add(trimmed);
                }
                acc.folded_lines += 1;
            }
            PySection::ShortSummary => {
                if let Some(rest) = trimmed.strip_prefix("FAILED ") {
                    let node_id = strip_pytest_reason_outside_brackets(rest);
                    acc.record_failed_target(node_id);
                    acc.push_diag(line);
                } else if let Some(rest) = trimmed.strip_prefix("ERROR ") {
                    let node_id = strip_pytest_reason_outside_brackets(rest);
                    acc.record_failed_target(node_id);
                    acc.push_diag(line);
                } else if trimmed.starts_with("SKIPPED ")
                    || trimmed.starts_with("XFAIL ")
                    || (trimmed.starts_with("!!!")
                        && trimmed.ends_with("!!!")
                        && trimmed.contains("Interrupted:")
                        && acc.has_diag())
                    || (trimmed.contains(" in ") && parse_pytest_final_banner(trimmed, acc))
                {
                    acc.folded_lines += 1;
                } else if !trimmed.is_empty() {
                    acc.push_diag(line);
                }
            }
            PySection::SessionOrProgress => {
                if trimmed.starts_with("Fatal Python error:")
                    || trimmed.starts_with("Windows fatal exception:")
                {
                    self.in_fatal = true;
                    acc.push_diag(line);
                    return;
                }
                if self.in_fatal {
                    if line.starts_with("===") || trimmed.starts_with("[gw") {
                        self.in_fatal = false;
                    } else {
                        acc.push_diag_with_stack_filter(line, self.kind);
                        return;
                    }
                }
                if is_pytest_header_line(trimmed) {
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                // Collection failure (`ERROR collecting tests/foo.py`)
                if let Some(col_target) = trimmed.strip_prefix("ERROR collecting ") {
                    acc.saw_structured_summary = true;
                    acc.failed += 1;
                    acc.record_failed_target(col_target.trim());
                    acc.push_diag(line);
                    return;
                }
                // Verbose per-test status (standard AND `pytest-xdist` `[gw0] [ 12%] PASSED tests/...`)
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
                if let Some((dots_passed, dots_skipped, dots_failed)) =
                    parse_pytest_dot_line(trimmed)
                {
                    acc.saw_structured_summary = true;
                    self.dot_passed += dots_passed;
                    self.dot_skipped += dots_skipped;
                    self.dot_failed += dots_failed;
                    acc.folded_lines += 1;
                    if dots_failed > 0 && self.fail_dot_lines.len() < 16 {
                        self.fail_dot_lines.push(line.to_string());
                    }
                    return;
                }
                if trimmed.contains(" in ") && parse_pytest_final_banner(trimmed, acc) {
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("FAIL Required test coverage")
                    || trimmed.starts_with("COVERAGE FAIL")
                    || trimmed.contains("AddressSanitizer:")
                    || trimmed.contains("ThreadSanitizer:")
                    || trimmed.contains("UndefinedBehaviorSanitizer:")
                    || trimmed.contains("Segmentation fault")
                    || trimmed.starts_with("fatal runtime error:")
                {
                    acc.push_diag(line);
                    return;
                }
                acc.note_non_passing_tail(line);
            }
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        self.flush_pending_defined_here(acc);
        self.flush_pending_warning(acc);
        self.flush_failure_block(acc);
        self.flush_root_cause_overflows(acc);
        if self.kind == RunnerKind::PythonCheck {
            acc.saw_structured_summary = true;
        }
        if let Some(banner) = self.nested_end_banner.take() {
            parse_pytest_final_banner(&banner, acc);
            for target in self.nested_targets.drain(..) {
                acc.record_failed_target(&target);
            }
        }
        if acc.passed == 0 && self.dot_passed > 0 {
            acc.passed = self.dot_passed;
        }
        if acc.skipped == 0 && self.dot_skipped > 0 {
            acc.skipped = self.dot_skipped;
        }
        if acc.failed == 0 && self.dot_failed > 0 {
            acc.failed = self.dot_failed;
        }
        if exit_code != 0 && !acc.has_diag() {
            for dl in self.fail_dot_lines.drain(..) {
                acc.push_diag(&dl);
            }
            if !self.checker_warn_exemplars.is_empty() {
                for wl in self.checker_warn_exemplars.drain(..) {
                    acc.push_diag(&wl);
                }
                acc.warnings = Default::default();
            }
        } else {
            acc.folded_lines += self.checker_warn_exemplars.len();
            self.checker_warn_exemplars.clear();
        }
    }
}

impl PythonParser {
    fn flush_pending_defined_here(&mut self, acc: &mut DistillAccumulator) {
        if let Some(hdr) = self.pending_defined_here.take() {
            acc.push_diag(&hdr);
        }
    }

    fn feed_python_checker_line(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if self.pending_defined_here.is_some() && !(t.starts_with("--> ") || t.starts_with("::: "))
        {
            self.flush_pending_defined_here(acc);
        }
        if t.is_empty() {
            acc.saw_structured_summary = true;
            return;
        }
        if t == "All checks passed!"
            || t.starts_with("0 errors, 0 warnings")
            || t == "Found 0 errors."
            || t == "Found 0 diagnostics"
            || t == "Success: no issues found"
            || t.starts_with("No issues found")
        {
            self.in_checker_code_frame = false;
            self.in_checker_warning_block = false;
            self.in_folded_defined_here_frame = false;
            self.cur_warn_is_duplicate = false;
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        if t.starts_with("Found ")
            && (t.ends_with(", 0 remaining).") || t.ends_with(", 0 remaining)"))
        {
            self.in_checker_code_frame = false;
            self.in_checker_warning_block = false;
            self.in_folded_defined_here_frame = false;
            self.cur_warn_is_duplicate = false;
            acc.saw_structured_summary = true;
            if let Some(open) = t.find('(')
                && let Some(comma) = t[open + 1..].find(',')
            {
                let fixed_part = t[open + 1..open + 1 + comma].trim();
                if !fixed_part.is_empty() {
                    acc.fixed_note = Some(fixed_part.to_string());
                }
            }
            acc.folded_lines += 1;
            return;
        }
        // Fold redundant `Found N errors.` / `Found N diagnostics` / `[*] N fixable with ...` footers
        // while capturing the exact count for the summary banner!
        if let Some(rest) = t.strip_prefix("Found ")
            && let Some(num_s) = rest.split_whitespace().next()
            && let Ok(n) = num_s.parse::<usize>()
            && (rest.contains(" error") || rest.contains(" diagnostic"))
        {
            self.in_checker_code_frame = false;
            self.in_checker_warning_block = false;
            self.in_folded_defined_here_frame = false;
            self.cur_warn_is_duplicate = false;
            acc.saw_structured_summary = true;
            if self.checker_error_count > 0 {
                acc.failed = self.checker_error_count;
            } else if n > 0 && acc.failed == 0 {
                acc.failed = n;
            }
            acc.folded_lines += 1;
            return;
        }
        if (t.starts_with("[*] ") && t.contains(" fixable with "))
            || (t.starts_with("No fixes available (") && t.contains("--unsafe-fixes"))
            || (t.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && t.contains("unsafe fix")
                && t.contains("--unsafe-fixes"))
        {
            self.in_checker_code_frame = false;
            self.in_checker_warning_block = false;
            self.in_folded_defined_here_frame = false;
            self.cur_warn_is_duplicate = false;
            acc.folded_lines += 1;
            return;
        }
        if t.starts_with("info: rule `")
            || t.starts_with("info: `")
            || (t.starts_with("info: Python ") && t.contains(" was assumed when resolving modules"))
        {
            acc.folded_lines += 1;
            return;
        }
        if (t.starts_with("warning:")
            || t.starts_with("warning[")
            || t.contains(": warning:")
            || t.contains(": warning["))
            && !t.contains(": error")
        {
            self.in_checker_code_frame = false;
            self.in_folded_defined_here_frame = false;
            self.in_checker_warning_block = t.starts_with("warning:") || t.starts_with("warning[");
            self.cur_checker_primary_loc.clear();
            self.last_checker_info_label.clear();
            self.cur_checker_headline.clear();
            self.cur_checker_rule_code.clear();
            self.cur_checker_is_autofix = false;
            self.last_emitted_ruff_headline.clear();
            let is_new = acc.warnings.add(t);
            self.cur_warn_is_duplicate = !is_new;
            if is_new && self.checker_warn_exemplars.len() < 256 {
                self.checker_warn_exemplars.push(line.to_string());
            } else {
                acc.folded_lines += 1;
            }
            return;
        }
        // Location pointers (`--> file.py:line:col` / `::: file.py:line:col`) enter a code-frame block
        // while preserving the exact source location 100%!
        if t.starts_with("--> ") || t.starts_with("::: ") {
            self.in_checker_code_frame = true;
            self.in_folded_defined_here_frame = false;
            if self.in_checker_warning_block {
                if let Some(loc) = t.strip_prefix("--> ") {
                    acc.warnings.attach_location_to_last(loc);
                }
                if self.checker_warn_exemplars.len() < 256 {
                    self.checker_warn_exemplars.push(line.to_string());
                } else {
                    acc.folded_lines += 1;
                }
                return;
            }
            let loc = t
                .strip_prefix("--> ")
                .or_else(|| t.strip_prefix("::: "))
                .unwrap_or("")
                .trim_ascii();
            if let Some(def_hdr) = self.pending_defined_here.take() {
                let is_virtual_stdlib = (loc.starts_with("stdlib/") || loc.starts_with("stdlib\\"))
                    && !(self.cur_checker_primary_loc.starts_with("stdlib/")
                        || self.cur_checker_primary_loc.starts_with("stdlib\\"));
                let mut key = Vec::with_capacity(def_hdr.trim_ascii().len() + 1 + loc.len());
                key.extend_from_slice(def_hdr.trim_ascii().as_bytes());
                key.push(0xff);
                key.extend_from_slice(loc.as_bytes());
                let h = crate::auth::fast_hash64(&key);
                if is_virtual_stdlib || self.seen_defined_here_spans.contains(&h) {
                    acc.folded_lines += 2;
                    self.in_folded_defined_here_frame = true;
                    return;
                }
                if self.seen_defined_here_spans.len() < 128 {
                    self.seen_defined_here_spans.push(h);
                }
                self.cur_frame_emitted_subline = true;
                acc.push_diag(&def_hdr);
                push_normalized_checker_loc(line, t, loc, acc);
                return;
            }
            if self.cur_checker_primary_loc.is_empty() {
                self.cur_checker_primary_loc.push_str(loc);
            }
            push_normalized_checker_loc(line, t, loc, acc);
            return;
        }
        if !self.in_checker_warning_block
            && let Some(lbl) = t.strip_prefix("info: ")
            && t.ends_with(" defined here")
        {
            self.in_folded_defined_here_frame = false;
            self.last_checker_info_label.clear();
            self.last_checker_info_label.push_str(lbl.trim_ascii());
            self.pending_defined_here = Some(line.to_string());
            return;
        }
        if self.in_checker_code_frame {
            if self.in_folded_defined_here_frame {
                if is_foldable_checker_frame_line(line, t, &self.last_checker_info_label)
                    || t.starts_with('|')
                {
                    acc.folded_lines += 1;
                    return;
                }
                self.in_folded_defined_here_frame = false;
            }
            if is_foldable_checker_frame_line(line, t, &self.last_checker_info_label)
                || is_redundant_ruff_help(
                    &self.cur_checker_headline,
                    self.cur_checker_is_autofix,
                    t,
                )
            {
                acc.folded_lines += 1;
                return;
            }
            if let Some(lbl) = t.strip_prefix("info: ").or_else(|| t.strip_prefix("note: ")) {
                self.last_checker_info_label.clear();
                self.last_checker_info_label.push_str(lbl.trim_ascii());
            }
            if self.in_checker_warning_block {
                if t.starts_with('|')
                    || t.starts_with("help:")
                    || t.starts_with("note:")
                    || t.starts_with("info:")
                {
                    if !self.cur_warn_is_duplicate && self.checker_warn_exemplars.len() < 256 {
                        self.checker_warn_exemplars.push(line.to_string());
                    } else {
                        acc.folded_lines += 1;
                    }
                    return;
                }
                self.in_checker_code_frame = false;
                self.in_checker_warning_block = false;
                self.cur_warn_is_duplicate = false;
            } else {
                if t.starts_with("help: ") && !self.cur_checker_rule_code.is_empty() {
                    let mut key =
                        Vec::with_capacity(self.cur_checker_rule_code.len() + 1 + t.len());
                    key.extend_from_slice(self.cur_checker_rule_code.as_bytes());
                    key.push(0xff);
                    key.extend_from_slice(t.as_bytes());
                    let h = crate::auth::fast_hash64(&key);
                    if self.seen_checker_rule_helps.contains(&h) {
                        acc.folded_lines += 1;
                        return;
                    }
                    if self.seen_checker_rule_helps.len() < 128 {
                        self.seen_checker_rule_helps.push(h);
                    }
                }
                if !t.starts_with('|')
                    && !t.starts_with("help:")
                    && !t.starts_with("note:")
                    && !t.starts_with("info:")
                {
                    self.in_checker_code_frame = false;
                    self.cur_checker_primary_loc.clear();
                    self.last_checker_info_label.clear();
                    self.cur_checker_headline.clear();
                    self.cur_checker_rule_code.clear();
                    self.cur_checker_is_autofix = false;
                } else {
                    self.cur_frame_emitted_subline = true;
                }
            }
        }
        if !self.in_checker_code_frame {
            self.in_checker_warning_block = false;
            self.in_folded_defined_here_frame = false;
            self.cur_warn_is_duplicate = false;
            self.cur_checker_primary_loc.clear();
            self.last_checker_info_label.clear();
            self.cur_checker_headline.clear();
            self.cur_checker_rule_code.clear();
            self.cur_checker_is_autofix = false;
            if let Some((code, is_autofix)) = split_ruff_rule_headline(t) {
                self.checker_error_count += 1;
                self.cur_checker_headline.push_str(t);
                self.cur_checker_rule_code.push_str(code);
                self.cur_checker_is_autofix = is_autofix;
                if self.last_emitted_ruff_headline == t {
                    acc.folded_lines += 1;
                    return;
                }
                let th = crate::auth::fast_hash64(t.as_bytes());
                if code == "E501" && self.seen_exact_ruff_headlines.contains(&th) {
                    if self.last_emitted_ruff_code == "E501" {
                        self.last_emitted_ruff_headline.clear();
                        self.last_emitted_ruff_headline.push_str(t);
                        acc.folded_lines += 1;
                        return;
                    }
                    self.cur_frame_emitted_subline = false;
                    self.last_emitted_ruff_headline.clear();
                    self.last_emitted_ruff_headline.push_str(t);
                    self.last_emitted_ruff_code.clear();
                    self.last_emitted_ruff_code.push_str("E501");
                    acc.push_diag("E501:");
                    return;
                }
                if code != "E501" {
                    if let Some((_, first_h, is_single)) =
                        self.seen_ruff_code_state.iter_mut().find(|(c, _, _)| c == code)
                    {
                        if *first_h != th {
                            *is_single = false;
                        } else if *is_single {
                            self.cur_frame_emitted_subline = false;
                            self.last_emitted_ruff_headline.clear();
                            self.last_emitted_ruff_headline.push_str(t);
                            self.last_emitted_ruff_code.clear();
                            self.last_emitted_ruff_code.push_str(code);
                            let short = if is_autofix {
                                format!("{code} [*]:")
                            } else {
                                format!("{code}:")
                            };
                            acc.push_diag(&short);
                            return;
                        }
                    } else if self.seen_ruff_code_state.len() < 256 {
                        self.seen_ruff_code_state.push((code.to_string(), th, true));
                    }
                }
                if self.seen_exact_ruff_headlines.len() < 4096 {
                    self.seen_exact_ruff_headlines.insert(th);
                }
                self.cur_frame_emitted_subline = false;
                self.last_emitted_ruff_headline.clear();
                self.last_emitted_ruff_headline.push_str(t);
                self.last_emitted_ruff_code.clear();
                self.last_emitted_ruff_code.push_str(code);
            } else if t.starts_with("error[") && t.contains("]: ") {
                self.checker_error_count += 1;
                self.last_emitted_ruff_code.clear();
                if !self.cur_frame_emitted_subline && self.last_emitted_ruff_headline == t {
                    acc.folded_lines += 1;
                    return;
                }
                self.cur_frame_emitted_subline = false;
                self.last_emitted_ruff_headline.clear();
                self.last_emitted_ruff_headline.push_str(t);
            } else {
                self.cur_frame_emitted_subline = false;
                self.last_emitted_ruff_headline.clear();
                self.last_emitted_ruff_code.clear();
                if t.starts_with("error[")
                    || t.starts_with("error:")
                    || t.contains(": error:")
                    || t.contains(": error[")
                {
                    self.checker_error_count += 1;
                }
            }
        }
        acc.push_diag(line);
    }

    fn feed_unittest_line(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if line.starts_with("====") && t.len() >= 10 && t.bytes().all(|b| b == b'=') {
            self.in_unittest_fail = true;
            acc.push_diag(line);
            return;
        }
        if self.in_unittest_fail {
            if let Some(rest) = t.strip_prefix("FAIL: ").or_else(|| t.strip_prefix("ERROR: ")) {
                acc.failed += 1;
                if let Some((meth, cls_part)) = rest.split_once(" (") {
                    // Strip closing `)` AND any trailing ` [i=1]` unittest `subTest` parameters!
                    let cls = cls_part.split(')').next().unwrap_or(cls_part).trim();
                    let meth_clean = meth.split_whitespace().next().unwrap_or(meth);
                    let suffix = format!(".{meth_clean}");
                    let target = if cls.ends_with(&suffix) {
                        cls.to_string()
                    } else {
                        format!("{cls}.{meth_clean}")
                    };
                    acc.record_failed_target(&target);
                }
            }
            if t.starts_with("Ran ") && t.contains(" test") && t.contains(" in ") {
                self.in_unittest_fail = false;
                parse_unittest_ran_line(
                    t,
                    self.dot_passed > 0 || self.dot_failed > 0 || self.dot_skipped > 0,
                    acc,
                );
                acc.folded_lines += 1;
                return;
            }
            acc.push_diag_with_stack_filter(line, self.kind);
            return;
        }
        if t.len() >= 10 && t.bytes().all(|b| b == b'-') {
            acc.folded_lines += 1;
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
        if !t.is_empty()
            && matches!(t.as_bytes()[0], b'.' | b's' | b'F' | b'E' | b'x' | b'u')
            && t.bytes().all(|b| matches!(b, b'.' | b's' | b'F' | b'E' | b'x' | b'u'))
        {
            let mut has_fail = false;
            for b in t.bytes() {
                match b {
                    b'.' | b'x' => self.dot_passed += 1,
                    b's' => self.dot_skipped += 1,
                    b'F' | b'E' | b'u' => {
                        self.dot_failed += 1;
                        has_fail = true;
                    }
                    _ => {}
                }
            }
            if has_fail && self.fail_dot_lines.len() < 16 {
                self.fail_dot_lines.push(line.to_string());
            }
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        if t.starts_with("Ran ") && t.contains(" test") && t.contains(" in ") {
            parse_unittest_ran_line(
                t,
                self.dot_passed > 0 || self.dot_failed > 0 || self.dot_skipped > 0,
                acc,
            );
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

fn is_pytest_underscore_divider(t: &str) -> bool {
    t.len() >= 20 && t.contains("_ _") && t.bytes().all(|b| b == b'_' || b == b' ')
}

fn parse_pytest_block_header<'a>(line: &str, trimmed: &'a str) -> Option<&'a str> {
    if !line.starts_with('_') || !trimmed.ends_with('_') || trimmed.len() < 10 {
        return None;
    }
    if is_pytest_underscore_divider(trimmed) {
        return None;
    }
    let lead = trimmed.bytes().take_while(|&b| b == b'_').count();
    let trail = trimmed.bytes().rev().take_while(|&b| b == b'_').count();
    if lead == 0 || trail == 0 || lead + trail >= trimmed.len() {
        return None;
    }
    if (lead < 3 || trail < 3) && (trimmed.len() < 70 || lead.abs_diff(trail) > 1) {
        return None;
    }
    let inner = &trimmed[lead..trimmed.len() - trail];
    if !inner.starts_with(' ') || !inner.ends_with(' ') {
        return None;
    }
    let bname = inner.trim();
    (!bname.is_empty()).then_some(bname)
}

#[inline]
fn is_pure_caret_underline(t: &str) -> bool {
    t.len() >= 8 && t.bytes().all(|b| b == b'^')
}

#[inline]
fn is_full_stmt_caret_underline(prev_line: &str, caret_len: usize) -> bool {
    let pt = prev_line.trim_ascii();
    if pt.is_empty() || pt.starts_with('E') || pt.starts_with('>') {
        return false;
    }
    let code_part = pt.split("  #").next().unwrap_or(pt).trim_ascii_end();
    !code_part.is_empty() && caret_len >= code_part.len()
}

#[inline]
fn push_normalized_checker_loc(line: &str, t: &str, loc: &str, acc: &mut DistillAccumulator) {
    if t.starts_with("--> ") {
        if line.starts_with("  --> ") && !line[6..].starts_with(' ') {
            acc.push_diag(line);
        } else {
            acc.push_diag(&format!("  --> {loc}"));
        }
    } else {
        acc.push_diag(line);
    }
}

fn split_ruff_rule_headline(t: &str) -> Option<(&str, bool)> {
    let up = t.bytes().take_while(u8::is_ascii_uppercase).count();
    if !(1..=6).contains(&up) {
        return None;
    }
    let dig = t[up..].bytes().take_while(u8::is_ascii_digit).count();
    if !(3..=4).contains(&dig) {
        return None;
    }
    let after = t[up + dig..].strip_prefix(' ')?;
    let (msg, is_autofix) = match after.strip_prefix("[*] ") {
        Some(rest) => (rest, true),
        None => (after, false),
    };
    crate::tools::is_ruff_rule_message_start(msg, is_autofix)
        .then_some((&t[..up + dig], is_autofix))
}

/// Folds Ruff `help:` lines that merely restate a target or replacement already present verbatim
/// in the preceding rule headline (e.g. `F401 [*] \`pkg.sym\` imported but unused` + `help: Remove unused import: \`pkg.sym\``,
/// `UP045 [*] Use \`X | None\` for type annotations` + `help: Convert to \`X | None\``,
/// `UP006 [*] Use \`dict\` instead of \`Dict\`` + `help: Replace with \`dict\``), while keeping `help:` lines
/// that introduce any new symbol or rewrite advice.
fn is_redundant_ruff_help(headline: &str, is_autofix: bool, t: &str) -> bool {
    if headline.is_empty() {
        return false;
    }
    if is_autofix {
        if (t == "help: Remove extraneous `f` prefix" && headline.contains("f-string"))
            || (t == "help: Split imports" && headline.contains("Multiple imports"))
        {
            return true;
        }
        if let Some(rest) = t.strip_prefix("help: Remove ") {
            if all_backtick_spans_in_headline(rest, headline) {
                return true;
            }
            if rest.len() >= 4 && headline.contains(rest) {
                return true;
            }
        }
    }
    if let Some(rest) = t
        .strip_prefix("help: Convert to ")
        .or_else(|| t.strip_prefix("help: Replace with "))
        .or_else(|| t.strip_prefix("help: Import from "))
    {
        return rest.len() >= 4 && headline.contains(rest);
    }
    false
}

fn all_backtick_spans_in_headline(rest: &str, headline: &str) -> bool {
    let low = rest.to_ascii_lowercase();
    if low.contains("instead") || low.contains("with ") || low.contains("replace") {
        return false;
    }
    let mut rem = rest;
    let mut found_any = false;
    while let Some(open) = rem.find('`') {
        let after_open = &rem[open + 1..];
        let Some(close) = after_open.find('`') else {
            return false;
        };
        let quoted = &rem[open..open + 1 + close + 1];
        if quoted.len() < 3 || !headline.contains(quoted) {
            return false;
        }
        found_any = true;
        rem = &after_open[close + 1..];
    }
    found_any
}

/// Folds long pytest function-body setup spans (`>= 7` source lines) immediately preceding a
/// `>   ...` failure pointer line while keeping the full `def ...:` signature, the 3 lines immediately
/// above `>   ...`, and 100% of `>   ...`, `E   ...`, carets, and `<file>.py:<line>:` lines.
fn emit_trimmed_pytest_block_lines(
    lines: &[String],
    skip_setup_trim: bool,
    kind: RunnerKind,
    acc: &mut DistillAccumulator,
) {
    if skip_setup_trim {
        for l in lines {
            acc.push_diag_with_stack_filter(l, kind);
        }
        return;
    }
    let is_py_source_ctx = |l: &str| -> bool {
        let t = l.trim_ascii();
        if t.is_empty() {
            return true;
        }
        l.starts_with("    ")
            && !t.starts_with("File \"")
            && !t.starts_with("Traceback ")
            && !t.starts_with("During handling ")
            && !t.starts_with("The above exception ")
            && !t.starts_with("_ _ ")
            && !t.starts_with("--- ")
            && !t.starts_with("=== ")
            && !is_pure_caret_underline(t)
    };

    let mut idx = 0usize;
    while idx < lines.len() {
        let cur_trim = lines[idx].trim_ascii();
        if is_pytest_underscore_divider(cur_trim) || cur_trim == "Traceback:" {
            acc.folded_lines += 1;
            idx += 1;
            continue;
        }
        // Fold Python stdlib `importlib/__init__.py:<N>: in import_module` entry frame in `--tb=short`
        if (cur_trim.contains("/importlib/__init__.py:")
            || cur_trim.contains("\\importlib\\__init__.py:"))
            && cur_trim.ends_with(": in import_module")
        {
            acc.folded_lines += 1;
            idx += 1;
            if idx < lines.len() && lines[idx].trim_ascii().contains("_bootstrap._gcd_import(") {
                acc.folded_lines += 1;
                idx += 1;
                if idx < lines.len() && is_pure_caret_underline(lines[idx].trim_ascii()) {
                    acc.folded_lines += 1;
                    idx += 1;
                }
            }
            continue;
        }
        // Fold PEP-657 caret rows ONLY when they underline the entire statement on the previous line
        // (preserving sub-expression `^^^` pointers that disambiguate which sub-expression failed).
        if idx > 0
            && lines[idx].starts_with("    ")
            && is_pure_caret_underline(cur_trim)
            && is_full_stmt_caret_underline(&lines[idx - 1], cur_trim.len())
        {
            acc.folded_lines += 1;
            idx += 1;
            continue;
        }
        if is_py_source_ctx(&lines[idx]) {
            let start = idx;
            let mut non_empty = 0usize;
            let mut first_non_empty = None;
            while idx < lines.len() && is_py_source_ctx(&lines[idx]) {
                if !lines[idx].trim_ascii().is_empty() {
                    if first_non_empty.is_none() {
                        first_non_empty = Some(idx);
                    }
                    non_empty += 1;
                }
                idx += 1;
            }
            let hit_fail_ptr = idx < lines.len()
                && (lines[idx].starts_with(">   ") || lines[idx].trim_ascii() == ">");
            if hit_fail_ptr
                && non_empty >= 7
                && let Some(fne) = first_non_empty
                && idx >= 3
            {
                let tail_start = idx - 3;
                let mut sig_end = fne;
                while sig_end < tail_start.saturating_sub(1)
                    && lines[sig_end].trim_ascii().starts_with('@')
                {
                    sig_end += 1;
                }
                let fne_trim = lines[sig_end].trim_ascii();
                if (fne_trim.starts_with("def ") || fne_trim.starts_with("async def "))
                    && !fne_trim.ends_with(':')
                {
                    let max_sig = (sig_end + 7).min(tail_start.saturating_sub(1));
                    for (cand, line) in lines.iter().enumerate().take(max_sig + 1).skip(sig_end + 1)
                    {
                        sig_end = cand;
                        if line.trim_ascii().ends_with(':') {
                            break;
                        }
                    }
                }
                if tail_start >= sig_end + 4 {
                    let folded = tail_start - (sig_end + 1);
                    for l in &lines[start..=sig_end] {
                        acc.push_diag_with_stack_filter(l, kind);
                    }
                    acc.push_diag(&format!("    ... [{folded} setup lines folded]"));
                    acc.folded_lines += folded;
                    for l in &lines[tail_start..idx] {
                        acc.push_diag_with_stack_filter(l, kind);
                    }
                    continue;
                }
            }
            for l in &lines[start..idx] {
                acc.push_diag_with_stack_filter(l, kind);
            }
            continue;
        }
        acc.push_diag_with_stack_filter(&lines[idx], kind);
        idx += 1;
    }
}

/// Extracts `(terminal_py_loc_line, normalized_e_lines)` for lossless root-cause deduplication.
/// Only returns `Some` when the block ends with a clear `<path>.py:<line>: <Error>` anchor AND
/// has at least one `E   ...` exception line, ensuring distinct assertion values never collide.
fn extract_py_root_cause_sig(lines: &[String]) -> Option<(String, String)> {
    let mut e_joined = String::new();
    let mut last_loc: Option<&str> = None;
    for l in lines {
        let t = l.trim_ascii();
        if t.is_empty() {
            continue;
        }
        if t == "E" || t.starts_with("E ") {
            let norm = t.strip_prefix('E').unwrap_or("").trim_ascii();
            if !e_joined.is_empty() {
                e_joined.push('\n');
            }
            e_joined.push_str(norm);
            continue;
        }
        if !l.starts_with(' ')
            && !l.starts_with('\t')
            && !l.starts_with('>')
            && !l.starts_with('_')
            && t.contains(".py:")
            && t.contains(": ")
        {
            last_loc = Some(t);
        }
    }
    let loc = last_loc?;
    if e_joined.is_empty() {
        return None;
    }
    Some((loc.to_string(), e_joined))
}

/// Strips ` - <AssertionError...>` from `FAILED <nodeid> - <reason>` ONLY outside `[...]` brackets,
/// so parametrized IDs like `tests/test_a.py::test_x[a - b] - AssertionError` stay 100% intact!
fn strip_pytest_reason_outside_brackets(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b' ' if depth == 0 && bytes.get(i..i + 3) == Some(b" - ") => {
                return rest[..i].trim();
            }
            _ => {}
        }
        i += 1;
    }
    rest.trim()
}

fn parse_unittest_ran_line(t: &str, saw_dots: bool, acc: &mut DistillAccumulator) {
    acc.saw_structured_summary = true;
    if !saw_dots
        && let Some(n) = t
            .strip_prefix("Ran ")
            .and_then(|r| r.split_whitespace().next())
            .and_then(|x| x.parse::<usize>().ok())
        && acc.passed == 0
        && acc.failed == 0
    {
        acc.passed = n.saturating_sub(acc.skipped);
    }
}

fn is_foldable_checker_frame_line(line: &str, t: &str, last_info_label: &str) -> bool {
    if t == "|"
        || t == "..."
        || (t.len() >= 16 && t.bytes().all(|b| b == b'-'))
        || t == "note: This is an unsafe fix and may change runtime behavior"
        || t.starts_with("note: This suggestion may be incorrect or produce invalid syntax.")
    {
        return true;
    }
    if let Some(after_pipe) = t.strip_prefix('|') {
        let label =
            after_pipe.trim_start_matches([' ', '\t', '^', '-', '~', '|', '_']).trim_ascii();
        return label.is_empty()
            || (!last_info_label.is_empty() && label == last_info_label)
            || matches!(
                label,
                "Parameter declared here"
                    | "Function defined here"
                    | "Method defined here"
                    | "Class defined here"
                    | "Variable defined here"
                    | "Overload defined here"
            );
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = t[digits..].trim_start();
        if matches!(rest, "|" | "+" | "-")
            || rest.starts_with("| ")
            || rest.starts_with("+ ")
            || rest.starts_with("- ")
        {
            return true;
        }
    }
    line.starts_with(' ') && (matches!(t, "-" | "+") || t.starts_with("- ") || t.starts_with("+ "))
}

fn is_pytest_header_line(t: &str) -> bool {
    match t.as_bytes().first().copied().unwrap_or(0) {
        b'a' => t.starts_with("asyncio: mode="),
        b'b' => t.starts_with("benchmark:"),
        b'p' => t.starts_with("platform ") || t.starts_with("plugins:"),
        b'r' => t.starts_with("rootdir:"),
        b'c' => {
            t.starts_with("configfile:")
                || t.starts_with("cachedir:")
                || t.starts_with("collecting ...")
                || (t.starts_with("collected ") && t.contains(" item"))
        }
        b'g' => t.starts_with("gw0 ") && t.contains(" ok"),
        b'h' => t.starts_with("hypothesis profile "),
        _ => false,
    }
}

/// Parses both standard pytest verbose lines (`tests/a.py::t1 PASSED [ 50%]`) AND
/// `pytest-xdist` verbose lines (`[gw0] [ 50%] PASSED tests/a.py::t1` / `[gw1] FAILED tests/a.py::t2`).
fn split_pytest_verbose_status(mut t: &str) -> Option<(&str, &str)> {
    // Strip leading `[gw0]`, `[gw12]`, etc.
    if let Some(after_gw) = t.strip_prefix("[gw")
        && let Some((_, rest)) = after_gw.split_once(']')
    {
        t = rest.trim_start();
    }
    // Strip leading `[ 12%]` (xdist progress style)
    if let Some(after_lb) = t.strip_prefix('[')
        && let Some((pct, rest)) = after_lb.split_once("%]")
        && pct.trim().bytes().all(|b| b.is_ascii_digit())
    {
        t = rest.trim_start();
    }
    // Strip trailing `[ 12%]` (standard pytest style)
    let core = if t.ends_with("%]")
        && let Some(lb) = t.rfind('[')
    {
        t[..lb].trim_end()
    } else {
        t
    };

    // Form 1 (xdist): `PASSED tests/a.py::test_1` or `FAILED tests/a.py::test_1 - reason`
    if let Some((status, rhs)) = core.split_once(' ')
        && matches!(status, "PASSED" | "FAILED" | "SKIPPED" | "ERROR" | "XFAIL" | "XPASS")
    {
        let node = strip_pytest_reason_outside_brackets(rhs.trim());
        if node.contains("::") || node.ends_with(".py") {
            return Some((node, status));
        }
    }

    // Form 2 (standard): `tests/a.py::test_1 PASSED`
    let (lhs, status) = core.rsplit_once(' ')?;
    if lhs.contains("::")
        && matches!(status, "PASSED" | "FAILED" | "SKIPPED" | "ERROR" | "XFAIL" | "XPASS")
    {
        Some((lhs.trim(), status))
    } else {
        None
    }
}

/// Single-pass pytest dot-progress parser (`Opus A10` + `DeepSeek D8`).
fn parse_pytest_dot_line(t: &str) -> Option<(usize, usize, usize)> {
    let core = if t.ends_with("%]")
        && let Some(lb) = t.rfind('[')
    {
        t[..lb].trim_end()
    } else {
        t
    };
    let dots = if let Some((path_part, d)) = core.rsplit_once(' ') {
        if !(path_part.ends_with(".py") || path_part.contains('/')) {
            return None;
        }
        d
    } else {
        core
    };
    if dots.is_empty() {
        return None;
    }
    let (mut p, mut s, mut f) = (0usize, 0usize, 0usize);
    for b in dots.bytes() {
        match b {
            b'.' | b'x' => p += 1,
            b'X' => {}
            b's' => s += 1,
            b'F' | b'E' => f += 1,
            _ => return None,
        }
    }
    Some((p, s, f))
}

fn is_pytest_final_banner_shape(inner: &str) -> bool {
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
    let dur_tok = dur_part.split_whitespace().next().unwrap_or("");
    if dur_tok.len() < 2
        || !dur_tok.ends_with('s')
        || !dur_tok[..dur_tok.len() - 1].bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return false;
    }
    let mut matched_any = false;
    let mut banner_passed = 0usize;
    let mut banner_failed = 0usize;
    let mut banner_skipped = 0usize;
    for seg in counts_part.split(',') {
        let mut it = seg.split_whitespace();
        if let (Some(n_tok), Some(kind_tok)) = (it.next(), it.next())
            && let Ok(n) = n_tok.parse::<usize>()
        {
            match kind_tok {
                "passed" | "xfailed" | "xpassed" => {
                    banner_passed += n;
                    matched_any = true;
                }
                "failed" | "error" | "errors" => {
                    banner_failed += n;
                    matched_any = true;
                }
                "skipped" => {
                    banner_skipped += n;
                    matched_any = true;
                }
                "deselected" | "warning" | "warnings" | "subtests" => {
                    matched_any = true;
                }
                _ => {}
            }
        }
    }
    if matched_any {
        acc.saw_structured_summary = true;
        if banner_passed > 0 {
            acc.passed = acc.passed.max(banner_passed);
        }
        if banner_failed > 0 {
            acc.failed = acc.failed.max(banner_failed);
        }
        if banner_skipped > 0 {
            acc.skipped = acc.skipped.max(banner_skipped);
        }
    }
    matched_any
}
