//! Lossless-on-failure streaming parser for TypeScript/JS (`vitest`, `jest`, `bun test`, `oxlint`, `tsc`).

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

pub(crate) struct JsParser {
    kind: RunnerKind,
    in_failure_block: bool,
    in_passing_console: bool,
    in_jest_summary_replay: bool,
    cur_bun_file: Option<String>,
    emitted_bun_file: bool,
    saw_bun_skip_summary: bool,
    checker_warn_exemplars: Vec<String>,
}

impl JsParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            in_failure_block: false,
            in_passing_console: false,
            in_jest_summary_replay: false,
            cur_bun_file: None,
            emitted_bun_file: false,
            saw_bun_skip_summary: false,
            checker_warn_exemplars: Vec::new(),
        }
    }
}

impl LanguageParser for JsParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::JsCheck {
            self.feed_js_checker(line, acc);
            return;
        }

        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            if self.in_failure_block && !self.in_jest_summary_replay {
                acc.push_diag(line);
            }
            return;
        }

        if trimmed == "Summary of all failing tests" && acc.has_diag() {
            acc.flush_stack();
            self.in_failure_block = false;
            self.in_passing_console = false;
            self.in_jest_summary_replay = true;
            acc.folded_lines += 1;
            return;
        }

        let b0 = trimmed.as_bytes()[0];
        match b0 {
            b'T' => {
                if parse_vitest_or_jest_summary(trimmed, acc) {
                    self.in_failure_block = false;
                    self.in_passing_console = false;
                    self.in_jest_summary_replay = false;
                    acc.flush_stack();
                    acc.folded_lines += 1;
                    return;
                }
                if (trimmed.starts_with("Test Files ") && !trimmed.contains("failed"))
                    || (trimmed.starts_with("Test Suites:") && !trimmed.contains("failed"))
                    || (trimmed.starts_with("Time:") && !self.in_failure_block)
                {
                    self.in_passing_console = false;
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("Type Errors") {
                    self.in_passing_console = false;
                    self.in_failure_block = true;
                    acc.push_diag(line);
                    return;
                }
            }
            b'R' if trimmed.starts_with("RUN  v")
                || trimmed == "Ran all test suites."
                || (trimmed.starts_with("Ran ")
                    && (trimmed.contains(" tests across ")
                        || trimmed.contains(" test across "))) =>
            {
                self.in_failure_block = false;
                self.in_passing_console = false;
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            b'b' if trimmed.starts_with("bun test v") => {
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            b'D' if trimmed.starts_with("Duration ") && !self.in_failure_block => {
                self.in_passing_console = false;
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            b'S' => {
                if (trimmed.starts_with("Start at ") && !self.in_failure_block)
                    || (trimmed.starts_with("Snapshots:") && !trimmed.contains("failed"))
                {
                    self.in_passing_console = false;
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("Snapshots:") && trimmed.contains("failed") {
                    self.in_passing_console = false;
                    acc.saw_structured_summary = true;
                    acc.push_diag(line);
                    return;
                }
            }
            b'P' if trimmed.starts_with("PASS ") => {
                self.in_failure_block = false;
                self.in_passing_console = false;
                acc.saw_structured_summary = true;
                if let Some((p, s)) = extract_paren_test_counts(trimmed) {
                    acc.passed += p;
                    acc.skipped += s;
                }
                acc.folded_lines += 1;
                return;
            }
            b'F' => {
                if let Some(rest) = trimmed.strip_prefix("FAIL ") {
                    acc.flush_stack();
                    self.in_passing_console = false;
                    self.in_failure_block = !self.in_jest_summary_replay;
                    acc.saw_structured_summary = true;
                    if let Some(spec) = extract_js_target_path(rest) {
                        acc.record_failed_target(spec);
                    }
                    if !self.in_jest_summary_replay {
                        acc.push_diag(line);
                    } else {
                        acc.folded_lines += 1;
                    }
                    return;
                }
            }
            b'(' => {
                if trimmed.starts_with("(pass) ") {
                    self.in_failure_block = false;
                    acc.saw_structured_summary = true;
                    acc.passed += 1;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("(skip) ") || trimmed.starts_with("(todo) ") {
                    self.in_failure_block = false;
                    acc.saw_structured_summary = true;
                    acc.skipped += 1;
                    acc.folded_lines += 1;
                    return;
                }
                if let Some(rest) = trimmed.strip_prefix("(fail) ") {
                    acc.flush_stack();
                    self.in_failure_block = true;
                    acc.failed += 1;
                    acc.saw_structured_summary = true;
                    if let Some(spec) = extract_js_target_path(rest)
                        && is_js_test_file_path(spec)
                    {
                        acc.record_failed_target(spec);
                    } else if let Some(ref f) = self.cur_bun_file {
                        acc.record_failed_target(f);
                        if !self.emitted_bun_file {
                            self.emitted_bun_file = true;
                            acc.push_diag(&format!("{f}:"));
                        }
                    }
                    acc.push_diag(line);
                    return;
                }
            }
            b'0'..=b'9' if parse_bun_summary_line(trimmed, &mut self.saw_bun_skip_summary, acc) => {
                self.in_failure_block = false;
                acc.flush_stack();
                acc.folded_lines += 1;
                return;
            }
            _ => {}
        }

        if !self.in_failure_block
            && !line.starts_with(' ')
            && !line.starts_with('\t')
            && let Some(file_hdr) = trimmed.strip_suffix(':')
            && is_js_test_file_path(file_hdr)
        {
            self.cur_bun_file = Some(file_hdr.to_string());
            self.emitted_bun_file = false;
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }

        // Unicode status prefixes (`✓`, `√`, `❯`, `⎯⎯⎯`, `●`, `×`, `✕`, `✗`) — gated on `b0 >= 0x80`
        // so pure ASCII lines skip multi-byte prefix comparisons in 1 branch!
        if b0 >= 0x80 {
            if trimmed.starts_with("✓ ") || trimmed.starts_with("√ ") {
                self.in_failure_block = false;
                acc.saw_structured_summary = true;
                if let Some((p, s)) = extract_paren_test_counts(trimmed) {
                    acc.passed += p;
                    acc.skipped += s;
                } else {
                    acc.passed += 1;
                }
                acc.folded_lines += 1;
                return;
            }

            if let Some(rest) = trimmed.strip_prefix("❯ ")
                && rest.contains("failed)")
                && (!self.in_failure_block || rest.contains(" test"))
            {
                acc.flush_stack();
                self.in_failure_block = false;
                acc.saw_structured_summary = true;
                if let Some(spec) = extract_js_target_path(rest) {
                    acc.record_failed_target(spec);
                }
                acc.push_diag(line);
                return;
            }

            if trimmed == "● Console" {
                if self.in_failure_block && !self.in_jest_summary_replay {
                    acc.push_diag(line);
                } else {
                    self.in_passing_console = true;
                    acc.folded_lines += 1;
                }
                return;
            }

            if trimmed.starts_with("⎯⎯⎯") || trimmed.starts_with("● ") {
                acc.flush_stack();
                self.in_passing_console = false;
                if self.in_jest_summary_replay && trimmed.starts_with("● ") {
                    acc.folded_lines += 1;
                    return;
                }
                self.in_failure_block = true;
                acc.saw_structured_summary = true;
                acc.push_diag(line);
                return;
            }

            if trimmed.starts_with("× ") || trimmed.starts_with("✕ ") || trimmed.starts_with("✗ ")
            {
                self.in_passing_console = false;
                self.in_failure_block = true;
                acc.failed += 1;
                acc.saw_structured_summary = true;
                if let Some(ref f) = self.cur_bun_file {
                    acc.record_failed_target(f);
                    if !self.emitted_bun_file {
                        self.emitted_bun_file = true;
                        acc.push_diag(&format!("{f}:"));
                    }
                }
                acc.push_diag(line);
                return;
            }
        }

        // Vitest `typecheck` / `tsc` diagnostics & uncaught JS/Bun assertion/runtime errors
        if trimmed.contains("error TS")
            || (!self.in_jest_summary_replay
                && !self.in_passing_console
                && (trimmed.starts_with("AssertionError")
                    || trimmed.starts_with("error: ")
                    || trimmed.starts_with("Error:")
                    || trimmed.starts_with("TypeError:")
                    || trimmed.starts_with("ReferenceError:")
                    || trimmed.contains("Unhandled Rejection")
                    || trimmed.contains("Uncaught Exception")))
        {
            self.in_passing_console = false;
            self.in_failure_block = true;
            acc.push_diag(line);
            return;
        }

        if self.in_jest_summary_replay || self.in_passing_console {
            acc.folded_lines += 1;
        } else if self.in_failure_block {
            acc.push_diag_with_stack_filter(line, self.kind);
        } else {
            acc.note_non_passing_tail(line);
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        acc.flush_stack();
        if self.kind == RunnerKind::JsCheck {
            acc.saw_structured_summary = true;
            if exit_code != 0 && !acc.has_diag() {
                // `--deny-warnings` / `--max-warnings=0`: warnings ARE the failure cause!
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
}

impl JsParser {
    fn feed_js_checker(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if t.is_empty() {
            acc.saw_structured_summary = true;
            return;
        }
        if t.starts_with("Found 0 warnings and 0 errors")
            || t.starts_with("Checked ") && t.contains(" in ") && !acc.has_diag()
            || (t.starts_with("Finished in ") && !acc.has_diag())
        {
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        if let Some(rest) = t.strip_prefix("Found ")
            && rest.contains(" error")
            && let Some((_, after_and)) = rest.split_once(" and ").or(Some(("", rest)))
            && let Some(num_s) = after_and.split_whitespace().next()
            && let Ok(n) = num_s.parse::<usize>()
        {
            acc.saw_structured_summary = true;
            if n > 0 {
                acc.failed = n;
            }
            acc.folded_lines += 1;
            return;
        }
        if is_foldable_js_checker_frame_line(t) {
            acc.folded_lines += 1;
            return;
        }
        if (t.starts_with("! ") || t.contains(": warning")) && !t.contains(": error") {
            if acc.warnings.add(t) && self.checker_warn_exemplars.len() < 256 {
                self.checker_warn_exemplars.push(line.to_string());
            } else {
                acc.folded_lines += 1;
            }
            return;
        }
        if t.starts_with("× ") || t.contains(": error") || t.contains("error TS") {
            acc.failed += 1;
        }
        acc.push_diag(line);
    }
}

fn is_foldable_js_checker_frame_line(t: &str) -> bool {
    if matches!(t, "|" | "│" | "·") {
        return true;
    }
    if let Some(rest) = t.strip_prefix("╰") {
        return rest.chars().all(|c| matches!(c, '─' | '-' | ' '));
    }
    if let Some(rest) =
        t.strip_prefix('·').or_else(|| t.strip_prefix('|')).or_else(|| t.strip_prefix('│'))
    {
        return rest.chars().all(|c| matches!(c, ' ' | '\t' | '─' | '-' | '^' | '~' | '│' | '|'));
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = t[digits..].trim_start();
        if matches!(rest, "|" | "│") || rest.starts_with("| ") || rest.starts_with("│ ") {
            return true;
        }
    }
    false
}

fn is_js_duration_tok(tok: &str) -> bool {
    let num = tok.strip_suffix("ms").or_else(|| tok.strip_suffix('s')).unwrap_or("");
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Extracts a JS/TS test target path without truncating on spaces inside folder/file names,
/// stripping Vitest/Bun ` > <test title>`, trailing `14ms`, ` (...)`, and ` [...]` metadata.
fn extract_js_target_path(rest: &str) -> Option<&str> {
    let mut s = rest.trim_ascii();
    if let Some((before_gt, _)) = s.split_once(" > ") {
        s = before_gt.trim_ascii_end();
    }
    loop {
        if let Some((before, last_tok)) = s.rsplit_once(' ')
            && is_js_duration_tok(last_tok)
        {
            s = before.trim_ascii_end();
            continue;
        }
        if s.ends_with(')')
            && let Some((before, _)) = s.rsplit_once(" (")
        {
            s = before.trim_ascii_end();
            continue;
        }
        if s.ends_with(']')
            && let Some((before, _)) = s.rsplit_once(" [")
        {
            s = before.trim_ascii_end();
            continue;
        }
        break;
    }
    (!s.is_empty()).then_some(s)
}

#[inline]
fn is_js_test_file_path(s: &str) -> bool {
    [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"]
        .iter()
        .any(|ext| s.ends_with(ext))
}

fn parse_bun_summary_line(
    trimmed: &str,
    saw_skip_summary: &mut bool,
    acc: &mut DistillAccumulator,
) -> bool {
    let Some((n_tok, rest)) = trimmed.split_once(' ') else { return false };
    let Ok(n) = n_tok.parse::<usize>() else { return false };
    match rest.trim_ascii() {
        "pass" => {
            acc.passed = n;
            acc.saw_structured_summary = true;
            true
        }
        "fail" => {
            acc.failed = n;
            acc.saw_structured_summary = true;
            true
        }
        "skip" | "skipped" | "todo" => {
            if *saw_skip_summary {
                acc.skipped += n;
            } else {
                acc.skipped = n;
                *saw_skip_summary = true;
            }
            acc.saw_structured_summary = true;
            true
        }
        "expect() calls" | "expect() call" => acc.saw_structured_summary,
        _ => false,
    }
}

fn extract_paren_test_counts(trimmed: &str) -> Option<(usize, usize)> {
    let (_, after) = trimmed.split_once('(')?;
    let (inside, _) = after.split_once(')')?;
    let mut passed = None;
    let mut skipped = 0usize;
    for seg in inside.split('|') {
        let mut it = seg.split_whitespace();
        let Some(n_tok) = it.next() else { continue };
        let Ok(n) = n_tok.parse::<usize>() else { continue };
        let Some(unit) = it.next() else { continue };
        match unit {
            "test" | "tests" | "passed" => passed = Some(n),
            "skipped" | "todo" => skipped += n,
            _ => {}
        }
    }
    passed.map(|p| (p.saturating_sub(skipped), skipped))
}

fn parse_vitest_or_jest_summary(trimmed: &str, acc: &mut DistillAccumulator) -> bool {
    let rest = if let Some(r) = trimmed.strip_prefix("Tests:") {
        r
    } else if let Some(r) = trimmed.strip_prefix("Tests ") {
        r
    } else {
        return false;
    };
    let mut matched = false;
    let mut sum_skipped = 0usize;
    let cleaned = rest.split('(').next().unwrap_or(rest);
    for seg in cleaned.split(['|', ',']) {
        let mut it = seg.split_whitespace();
        if let (Some(n_tok), Some(kind_tok)) = (it.next(), it.next())
            && let Ok(n) = n_tok.parse::<usize>()
        {
            match kind_tok {
                "passed" => {
                    acc.passed = n;
                    matched = true;
                }
                "failed" => {
                    acc.failed = n;
                    matched = true;
                }
                "skipped" | "todo" => {
                    sum_skipped += n;
                    matched = true;
                }
                _ => {}
            }
        }
    }
    if matched {
        acc.saw_structured_summary = true;
        if sum_skipped > 0 {
            acc.skipped = sum_skipped;
        }
    }
    matched
}
