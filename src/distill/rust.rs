//! Lossless-on-failure streaming parser for Rust (`cargo test`, `cargo nextest`, `cargo check`/`clippy`/`build`).

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    CompilerError,
    CompilerWarning,
    LibtestFailures,
    NextestFailure,
    CustomBuildFailure,
}

pub(crate) struct RustParser {
    kind: RunnerKind,
    state: State,
    saw_libtest_failures_banner: bool,
    saw_nextest_summary: bool,
    cur_bin_passed: usize,
    cur_bin_failed: usize,
    cur_bin_skipped: usize,
}

impl RustParser {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            state: State::Normal,
            saw_libtest_failures_banner: false,
            saw_nextest_summary: false,
            cur_bin_passed: 0,
            cur_bin_failed: 0,
            cur_bin_skipped: 0,
        }
    }
}

impl LanguageParser for RustParser {
    fn feed_line(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        let trimmed = line.trim_start();

        // Cargo build / fetch chatter — ONLY filter outside active test/build failure blocks!
        if matches!(self.state, State::Normal | State::CompilerError | State::CompilerWarning)
            && is_cargo_progress_line(trimmed)
        {
            if matches!(self.state, State::CompilerError | State::CompilerWarning) {
                acc.flush_stack();
                self.state = State::Normal;
            }
            acc.folded_lines += 1;
            return;
        }

        // `cargo nextest` structured lines
        if let Some(rest) = trimmed.strip_prefix("PASS [")
            && rest.contains(']')
        {
            if self.state == State::NextestFailure {
                acc.flush_stack();
                self.state = State::Normal;
            }
            if !self.saw_nextest_summary {
                acc.passed += 1;
            }
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("LEAK [")
            && rest.contains(']')
        {
            if self.state == State::NextestFailure {
                acc.flush_stack();
                self.state = State::Normal;
            }
            if !self.saw_nextest_summary {
                acc.passed += 1;
            }
            acc.note_non_passing_tail(line);
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("SKIP [")
            && rest.contains(']')
        {
            if self.state == State::NextestFailure {
                acc.flush_stack();
                self.state = State::Normal;
            }
            if !self.saw_nextest_summary {
                acc.skipped += 1;
            }
            acc.folded_lines += 1;
            acc.saw_structured_summary = true;
            return;
        }
        if is_nextest_fail_header(trimmed) {
            acc.flush_stack();
            self.state = State::NextestFailure;
            if !self.saw_nextest_summary {
                acc.failed += 1;
            }
            acc.saw_structured_summary = true;
            if let Some(tname) = extract_nextest_target(trimmed) {
                acc.record_failed_target(&tname);
            }
            acc.push_diag(line);
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("Summary [") {
            if self.state == State::NextestFailure {
                acc.flush_stack();
                self.state = State::Normal;
            }
            self.saw_nextest_summary = true;
            parse_nextest_summary(rest, acc);
            acc.folded_lines += 1;
            return;
        }

        // `libtest` (`cargo test`) lines — not inside `NextestFailure` (where nextest indents inner libtest output!)
        if self.state != State::NextestFailure {
            if (trimmed.starts_with("running ") && trimmed.ends_with(" tests"))
                || trimmed.starts_with("running 1 test")
            {
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }
            if let Some(rest) = line.strip_prefix("test ") {
                if rest.ends_with(" ... ok") {
                    self.cur_bin_passed += 1;
                    acc.passed += 1;
                    acc.folded_lines += 1;
                    acc.saw_structured_summary = true;
                    return;
                }
                if rest.ends_with(" ... ignored") || rest.contains(" ... ignored, ") {
                    self.cur_bin_skipped += 1;
                    acc.skipped += 1;
                    acc.folded_lines += 1;
                    acc.saw_structured_summary = true;
                    return;
                }
                if let Some(name) = rest.strip_suffix(" ... FAILED") {
                    self.cur_bin_failed += 1;
                    acc.failed += 1;
                    acc.saw_structured_summary = true;
                    acc.record_failed_target(name);
                    acc.push_diag(line);
                    return;
                }
            }

            // Quiet `cargo test -q` dot progress line (`........` or `...i...`)
            if self.state == State::Normal
                && !trimmed.is_empty()
                && trimmed.len() >= 2
                && trimmed.bytes().all(|b| matches!(b, b'.' | b'i'))
            {
                acc.folded_lines += 1;
                return;
            }

            if line == "failures:" {
                acc.flush_stack();
                self.state = State::LibtestFailures;
                self.saw_libtest_failures_banner = true;
                acc.push_diag(line);
                return;
            }

            if let Some(rest) = line.strip_prefix("test result: ")
                && (rest.starts_with("ok.") || rest.starts_with("FAILED."))
                && rest.contains(" passed;")
                && rest.contains(" failed;")
                && rest.contains(" ignored")
            {
                // A binary that explicitly printed `failures:` always ends with `FAILED.`, so a
                // `test result: ok.` after `failures:` is captured inner test output!
                if self.saw_libtest_failures_banner && rest.starts_with("ok.") {
                    acc.push_diag(line);
                    return;
                }
                acc.flush_stack();
                self.state = State::Normal;
                self.saw_libtest_failures_banner = false;
                let (bp, bf, bs) = parse_libtest_counts(rest);
                acc.saw_structured_summary = true;
                if bp > self.cur_bin_passed {
                    acc.passed += bp - self.cur_bin_passed;
                }
                if bf > self.cur_bin_failed {
                    acc.failed += bf - self.cur_bin_failed;
                }
                if bs > self.cur_bin_skipped {
                    acc.skipped += bs - self.cur_bin_skipped;
                }
                self.cur_bin_passed = 0;
                self.cur_bin_failed = 0;
                self.cur_bin_skipped = 0;
                if rest.starts_with("ok.") {
                    acc.folded_lines += 1;
                } else {
                    acc.push_diag(line);
                }
                return;
            }
        }

        // `build.rs` custom build command failure
        if trimmed.starts_with("error: failed to run custom build command for ") {
            acc.flush_stack();
            self.state = State::CustomBuildFailure;
            acc.push_diag(line);
            return;
        }

        // Preserve Cargo `Caused by:` process crash / signal lines (`SIGABRT`, `SIGSEGV`, `SIGILL`)
        if is_stderr
            && (trimmed.starts_with("Caused by:")
                || trimmed.starts_with("process didn't exit successfully:"))
        {
            acc.push_diag(line);
            return;
        }

        // `rustc` / `clippy` / `cargo` error headers — ONLY transition outside active test/build
        // failure blocks so captured `error:` lines inside a test or `build.rs` never hijack state!
        if matches!(self.state, State::Normal | State::CompilerWarning | State::CompilerError)
            && (trimmed.starts_with("error[")
                || trimmed.starts_with("error:")
                || trimmed.starts_with("error ")
                || is_short_rustc_error(trimmed))
        {
            if trimmed.starts_with("error: could not compile ") && !acc.diag_lines.is_empty() {
                acc.folded_lines += 1;
                self.state = State::Normal;
                return;
            }
            if trimmed.starts_with("error: test failed, to rerun pass ")
                && !acc.diag_lines.is_empty()
            {
                acc.note_non_passing_tail(line);
                acc.folded_lines += 1;
                return;
            }
            acc.flush_stack();
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }
        if matches!(self.state, State::LibtestFailures | State::NextestFailure)
            && trimmed.starts_with("error: test failed, to rerun pass ")
            && !acc.diag_lines.is_empty()
        {
            acc.note_non_passing_tail(line);
            acc.folded_lines += 1;
            return;
        }

        // `rustc` / `clippy` warning headers — ONLY outside test/build failure blocks so captured
        // `warning:` prints inside a failing test or `build.rs` NEVER hijack the failure block!
        if matches!(self.state, State::Normal | State::CompilerWarning | State::CompilerError) {
            if let Some(wbody) = trimmed.strip_prefix("warning:") {
                acc.flush_stack();
                let wtrim = wbody.trim();
                if wtrim.ends_with("warnings emitted")
                    || wtrim.ends_with("warning emitted")
                    || (wtrim.contains("generated ") && wtrim.contains(" warning"))
                {
                    self.state = State::Normal;
                    acc.folded_lines += 1;
                    return;
                }
                acc.warnings.add(wtrim);
                self.state = State::CompilerWarning;
                acc.folded_lines += 1;
                return;
            }
            if trimmed.starts_with("warning[") {
                acc.flush_stack();
                acc.warnings.add(trimmed);
                self.state = State::CompilerWarning;
                acc.folded_lines += 1;
                return;
            }
        }

        // Linker & stack-overflow errors (`ld:`, `lld:`, `undefined reference to`, `has overflowed its stack`)
        if trimmed.starts_with("ld:")
            || trimmed.starts_with("lld:")
            || trimmed.starts_with("rust-lld:")
            || trimmed.contains("undefined reference to ")
            || trimmed.contains(" undefined symbol:")
            || trimmed.starts_with("collect2: error:")
            || trimmed.contains("has overflowed its stack")
            || trimmed.starts_with("fatal runtime error:")
        {
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }

        // Direct panic on Rust <=1.88 (`thread 'x' panicked at `) AND Rust 1.89+ (`thread 'x' (123) panicked at `)
        if (trimmed.starts_with("thread '") || trimmed.contains("thread '"))
            && trimmed.contains(" panicked at ")
        {
            if self.state == State::Normal || self.state == State::CompilerWarning {
                self.state = State::LibtestFailures;
            }
            acc.push_diag(line);
            return;
        }

        match self.state {
            State::CompilerError
            | State::CustomBuildFailure
            | State::LibtestFailures
            | State::NextestFailure => {
                acc.push_diag_with_stack_filter(line, self.kind);
            }
            State::CompilerWarning => {
                if is_rustc_snippet_continuation(line) {
                    acc.folded_lines += 1;
                } else {
                    self.state = State::Normal;
                    if !trimmed.is_empty() {
                        acc.note_non_passing_tail(line);
                    }
                }
            }
            State::Normal => {
                acc.note_non_passing_tail(line);
            }
        }
    }

    fn finish(&mut self, _exit_code: i32, acc: &mut DistillAccumulator) {
        acc.flush_stack();
        if matches!(self.kind, RunnerKind::CargoCheck) {
            acc.saw_structured_summary = true;
        }
    }
}

fn is_short_rustc_error(trimmed: &str) -> bool {
    trimmed.contains(".rs:") && (trimmed.contains(": error[") || trimmed.contains(": error:"))
}

fn is_cargo_progress_line(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "Compiling ",
        "Checking ",
        "Downloading ",
        "Downloaded ",
        "Fresh ",
        "Locking ",
        "Updating ",
        "Unpacking ",
        "Finished `",
        "Finished dev ",
        "Finished test ",
        "Finished release ",
        "Running unittests ",
        "Running tests/",
        "Running `",
        "Doc-tests ",
        "Blocking waiting for file lock",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn is_rustc_snippet_continuation(line: &str) -> bool {
    let t = line.trim_start();
    line.is_empty()
        || line.starts_with(' ')
        || t.starts_with("-->")
        || t.starts_with('|')
        || t.starts_with('=')
        || t.starts_with("note:")
        || t.starts_with("help:")
}

fn is_nextest_fail_header(trimmed: &str) -> bool {
    let s = if let Some(rest) = trimmed.strip_prefix("TRY ") {
        rest.split_once(' ').map_or(trimmed, |(_, after_num)| after_num.trim_start())
    } else {
        trimmed
    };
    s.starts_with("FAIL [")
        || s.starts_with("TIMEOUT [")
        || s.starts_with("ABORT [")
        || (s.starts_with("SIG") && s.contains(" ["))
}

fn extract_nextest_target(trimmed: &str) -> Option<String> {
    let after_bracket = trimmed.split_once(']')?.1.trim();
    after_bracket.split_whitespace().last().map(str::to_string)
}

fn parse_libtest_counts(rest: &str) -> (usize, usize, usize) {
    let (mut p, mut f, mut s) = (0usize, 0usize, 0usize);
    for part in rest.split(';') {
        let toks: Vec<&str> = part.split_whitespace().collect();
        for w in toks.windows(2) {
            if let Ok(n) = w[0].parse::<usize>() {
                match w[1] {
                    "passed" => p += n,
                    "failed" => f += n,
                    "ignored" => s += n,
                    _ => {}
                }
            }
        }
    }
    (p, f, s)
}

fn parse_nextest_summary(rest: &str, acc: &mut DistillAccumulator) {
    acc.saw_structured_summary = true;
    let Some(rhs) = rest.split_once(']').map(|(_, r)| r) else { return };
    for seg in rhs.split([',', ':']) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        for w in toks.windows(2) {
            if let Ok(n) = w[0].parse::<usize>() {
                match w[1] {
                    "passed" => acc.passed = acc.passed.max(n),
                    "failed" => acc.failed = acc.failed.max(n),
                    "skipped" => acc.skipped = acc.skipped.max(n),
                    _ => {}
                }
            }
        }
    }
}
