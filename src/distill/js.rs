//! Lossless-on-failure streaming parser for TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`).

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

pub(crate) struct JsParser {
    kind: RunnerKind,
    in_failure_block: bool,
    in_jest_summary_replay: bool,
}

impl JsParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self { kind, in_failure_block: false, in_jest_summary_replay: false }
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
            self.in_jest_summary_replay = true;
            acc.folded_lines += 1;
            return;
        }

        let b0 = trimmed.as_bytes()[0];
        match b0 {
            b'T' => {
                if parse_vitest_or_jest_summary(trimmed, acc) {
                    self.in_failure_block = false;
                    self.in_jest_summary_replay = false;
                    acc.flush_stack();
                    acc.folded_lines += 1;
                    return;
                }
                if (trimmed.starts_with("Test Files ") && !trimmed.contains("failed"))
                    || (trimmed.starts_with("Test Suites:") && !trimmed.contains("failed"))
                    || (trimmed.starts_with("Time:") && !self.in_failure_block)
                {
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("Type Errors") {
                    self.in_failure_block = true;
                    acc.push_diag(line);
                    return;
                }
            }
            b'R' if trimmed.starts_with("RUN  v") || trimmed == "Ran all test suites." => {
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            b'D' if trimmed.starts_with("Duration ") && !self.in_failure_block => {
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            b'S' => {
                if (trimmed.starts_with("Start at ") && !self.in_failure_block)
                    || (trimmed.starts_with("Snapshots:") && !trimmed.contains("failed"))
                {
                    acc.saw_structured_summary = true;
                    acc.folded_lines += 1;
                    return;
                }
                if trimmed.starts_with("Snapshots:") && trimmed.contains("failed") {
                    acc.saw_structured_summary = true;
                    acc.push_diag(line);
                    return;
                }
            }
            b'P' if trimmed.starts_with("PASS ") => {
                self.in_failure_block = false;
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
                    self.in_failure_block = !self.in_jest_summary_replay;
                    acc.saw_structured_summary = true;
                    if let Some(spec) = rest.split_whitespace().next() {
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
            _ => {}
        }

        // Unicode status prefixes (`✓`, `√`, `❯`, `⎯⎯⎯`, `●`, `×`, `✕`) — gated on `b0 >= 0x80`
        // so pure ASCII lines skip all 7 multi-byte prefix comparisons in 1 branch!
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
                && !self.in_failure_block
                && rest.contains("failed)")
            {
                acc.saw_structured_summary = true;
                if let Some(spec) = rest.split_ascii_whitespace().next() {
                    acc.record_failed_target(spec);
                }
                acc.push_diag(line);
                return;
            }

            if trimmed == "● Console" {
                self.in_failure_block = false;
                acc.note_non_passing_tail(line);
                return;
            }

            if trimmed.starts_with("⎯⎯⎯") || trimmed.starts_with("● ") {
                acc.flush_stack();
                if self.in_jest_summary_replay && trimmed.starts_with("● ") {
                    acc.folded_lines += 1;
                    return;
                }
                self.in_failure_block = true;
                acc.saw_structured_summary = true;
                acc.push_diag(line);
                return;
            }

            if trimmed.starts_with("× ") || trimmed.starts_with("✕ ") {
                self.in_failure_block = true;
                acc.failed += 1;
                acc.saw_structured_summary = true;
                acc.push_diag(line);
                return;
            }
        }

        // Vitest `typecheck` / `tsc` diagnostics (`error TS2322:`, `src/x.ts:10:5 - error TS...`)
        if trimmed.contains("error TS") {
            self.in_failure_block = true;
            acc.push_diag(line);
            return;
        }

        if self.in_jest_summary_replay {
            acc.folded_lines += 1;
        } else if self.in_failure_block {
            acc.push_diag_with_stack_filter(line, self.kind);
        } else {
            acc.note_non_passing_tail(line);
        }
    }

    fn finish(&mut self, _exit_code: i32, acc: &mut DistillAccumulator) {
        acc.flush_stack();
        if self.kind == RunnerKind::JsCheck {
            acc.saw_structured_summary = true;
        }
    }
}

impl JsParser {
    fn feed_js_checker(&mut self, line: &str, acc: &mut DistillAccumulator) {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("Found 0 warnings and 0 errors")
            || (t.starts_with("Finished in ") && !acc.has_diag())
        {
            acc.saw_structured_summary = true;
            if !t.is_empty() {
                acc.folded_lines += 1;
            }
            return;
        }
        if t.starts_with("! ") || t.contains(": warning") {
            if acc.warnings.add(t) {
                acc.push_diag(line);
            } else {
                acc.folded_lines += 1;
            }
            return;
        }
        acc.push_diag(line);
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
