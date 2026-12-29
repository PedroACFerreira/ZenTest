//! Lossless-on-failure streaming parser for TypeScript/JS (`vitest`, `jest`, `oxlint`, `tsc`).

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

pub(crate) struct JsParser {
    kind: RunnerKind,
    in_failure_block: bool,
}

impl JsParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self { kind, in_failure_block: false }
    }
}

impl LanguageParser for JsParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        if self.kind == RunnerKind::JsCheck {
            self.feed_js_checker(line, acc);
            return;
        }

        let trimmed = line.trim();

        // Vitest / Jest summary footers
        if parse_vitest_or_jest_summary(trimmed, acc) {
            self.in_failure_block = false;
            acc.flush_stack();
            acc.folded_lines += 1;
            return;
        }

        // Vitest startup & passing file/test lines
        if trimmed.starts_with("RUN  v")
            || trimmed.starts_with("Duration ")
            || trimmed.starts_with("Start at ")
            || (trimmed.starts_with("Test Files ") && !trimmed.contains("failed"))
            || (trimmed.starts_with("Test Suites:") && !trimmed.contains("failed"))
            || trimmed.starts_with("Snapshots:")
            || trimmed.starts_with("Time:")
            || trimmed == "Ran all test suites."
        {
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }

        // Passing suite / test lines (`✓ src/foo.test.ts (12 tests) 8ms`, `PASS src/foo.test.ts`, `√ ...`)
        if trimmed.starts_with("PASS ") || trimmed.starts_with("✓ ") || trimmed.starts_with("√ ")
        {
            self.in_failure_block = false;
            acc.saw_structured_summary = true;
            if let Some(n) = extract_paren_test_count(trimmed) {
                acc.passed += n;
            } else if !trimmed.starts_with("PASS ") {
                acc.passed += 1;
            }
            acc.folded_lines += 1;
            return;
        }

        // Jest `● Console` is console logging (not a test failure unless exit != 0!)
        if trimmed == "● Console" {
            self.in_failure_block = false;
            acc.note_non_passing_tail(line);
            return;
        }

        // Failing suite / test headers (`FAIL src/a.test.ts`, `× test name`, `✕ test name`, `● Suite › test`, `⎯⎯⎯ Failed`)
        if let Some(rest) = trimmed.strip_prefix("FAIL ") {
            acc.flush_stack();
            self.in_failure_block = true;
            acc.saw_structured_summary = true;
            if let Some(spec) = rest.split_whitespace().next() {
                acc.record_failed_target(spec);
            }
            acc.push_diag(line);
            return;
        }
        if trimmed.starts_with("⎯⎯⎯") || trimmed.starts_with("● ") {
            acc.flush_stack();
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

        if self.in_failure_block {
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
            || (t.starts_with("Finished in ") && acc.diag_lines.is_empty())
        {
            acc.saw_structured_summary = true;
            if !t.is_empty() {
                acc.folded_lines += 1;
            }
            return;
        }
        if t.starts_with("! ") || t.contains(": warning") {
            acc.warnings.add(t);
        }
        acc.push_diag(line);
    }
}

fn extract_paren_test_count(trimmed: &str) -> Option<usize> {
    let (_, after) = trimmed.split_once('(')?;
    let (inside, _) = after.split_once(')')?;
    let mut it = inside.split_whitespace();
    let n: usize = it.next()?.parse().ok()?;
    let unit = it.next()?;
    (unit == "test" || unit == "tests").then_some(n)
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
    let cleaned = rest.split('(').next().unwrap_or(rest);
    for seg in cleaned.split(['|', ',']) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        if toks.len() >= 2
            && let Ok(n) = toks[0].parse::<usize>()
        {
            match toks[1] {
                "passed" => {
                    acc.passed = n;
                    matched = true;
                }
                "failed" => {
                    acc.failed = n;
                    matched = true;
                }
                "skipped" | "todo" => {
                    acc.skipped += n;
                    matched = true;
                }
                _ => {}
            }
        }
    }
    if matched {
        acc.saw_structured_summary = true;
    }
    matched
}
