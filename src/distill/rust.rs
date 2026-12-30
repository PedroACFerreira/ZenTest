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
        // ULTRA-FAST PATH #0: Inside `State::CompilerWarning`, fold rustc snippet gutter lines
        // (`  --> ...`, `   |`, `14 | ...`, `   = note: ...`, empty lines) FIRST in ~3 instructions!
        if self.state == State::CompilerWarning {
            if line.is_empty() {
                acc.folded_lines += 1;
                return;
            }
            let t = line.trim_ascii_start();
            if is_unambiguous_rustc_gutter_nonempty(t) {
                acc.folded_lines += 1;
                return;
            }
        }

        // ULTRA-FAST PATH #1: `libtest` (`cargo test`) per-test lines (`test foo ... ok`)
        // account for >80% of all lines in `cargo test` streams!
        if self.state != State::NextestFailure
            && line.as_bytes().first() == Some(&b't')
            && let Some(rest) = line.strip_prefix("test ")
        {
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

        let trimmed = line.trim_ascii_start();
        let Some(&b0) = trimmed.as_bytes().first() else {
            match self.state {
                State::CompilerError
                | State::CustomBuildFailure
                | State::LibtestFailures
                | State::NextestFailure => acc.push_diag_with_stack_filter(line, self.kind),
                State::CompilerWarning => acc.folded_lines += 1,
                State::Normal => {}
            }
            return;
        };

        // ULTRA-FAST PATH #2: Cargo build / fetch chatter — first-byte dispatched!
        if matches!(self.state, State::Normal | State::CompilerWarning)
            && matches!(b0, b'C' | b'D' | b'F' | b'L' | b'U' | b'R' | b'B')
            && (is_stderr
                || line.starts_with("   ")
                || trimmed.starts_with("Doc-tests ")
                || trimmed.starts_with("Running unittests ")
                || trimmed.starts_with("Running tests/")
                || trimmed.starts_with("Running tests\\")
                || trimmed.starts_with("Running `"))
            && is_cargo_progress_line(trimmed)
        {
            if self.state == State::CompilerWarning {
                acc.flush_stack();
                self.state = State::Normal;
            }
            if matches!(b0, b'R' | b'D')
                && (trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests "))
            {
                self.cur_bin_passed = 0;
                self.cur_bin_failed = 0;
                self.cur_bin_skipped = 0;
                self.saw_libtest_failures_banner = false;
            }
            acc.folded_lines += 1;
            return;
        }

        // `cargo nextest` structured lines (gated on `P|F|L|S|T|A`)
        if matches!(b0, b'P' | b'F' | b'L' | b'S' | b'T' | b'A') {
            if let Some((status_kw, after_kw)) = strip_nextest_status_prefix(trimmed) {
                match status_kw {
                    NextestStatus::Pass | NextestStatus::Flaky => {
                        if self.state == State::NextestFailure {
                            acc.flush_stack();
                            self.state = State::Normal;
                        }
                        if status_kw == NextestStatus::Flaky || trimmed.starts_with("TRY ") {
                            if let Some(tname) = extract_nextest_target_after_bracket(after_kw) {
                                acc.remove_failed_target(&tname);
                            }
                            if !self.saw_nextest_summary && acc.failed > 0 {
                                acc.failed -= 1;
                            }
                        }
                        if !self.saw_nextest_summary {
                            acc.passed += 1;
                        }
                        acc.folded_lines += 1;
                        acc.saw_structured_summary = true;
                        return;
                    }
                    NextestStatus::Leak => {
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
                    NextestStatus::Skip => {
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
                    NextestStatus::Fail => {
                        acc.flush_stack();
                        self.state = State::NextestFailure;
                        if !self.saw_nextest_summary {
                            acc.failed += 1;
                        }
                        acc.saw_structured_summary = true;
                        if let Some(tname) = extract_nextest_target_after_bracket(after_kw) {
                            acc.record_failed_target(&tname);
                        }
                        acc.push_diag(line);
                        return;
                    }
                }
            }

            if b0 == b'S'
                && let Some(rest) = trimmed.strip_prefix("Summary [")
            {
                if self.state == State::NextestFailure {
                    acc.flush_stack();
                    self.state = State::Normal;
                }
                self.saw_nextest_summary = true;
                parse_nextest_summary(rest, acc);
                acc.folded_lines += 1;
                return;
            }
        }

        // Remaining `libtest` (`cargo test`) banners & footers
        if self.state != State::NextestFailure {
            if b0 == b'r'
                && ((trimmed.starts_with("running ") && trimmed.ends_with(" tests"))
                    || trimmed.starts_with("running 1 test"))
            {
                acc.saw_structured_summary = true;
                acc.folded_lines += 1;
                return;
            }

            if self.state == State::Normal
                && matches!(b0, b'.' | b'i')
                && trimmed.len() >= 2
                && trimmed.bytes().all(|b| matches!(b, b'.' | b'i'))
            {
                acc.folded_lines += 1;
                return;
            }

            if b0 == b'f' && line == "failures:" {
                acc.flush_stack();
                self.state = State::LibtestFailures;
                self.saw_libtest_failures_banner = true;
                acc.push_diag(line);
                return;
            }

            if line.as_bytes().first() == Some(&b't')
                && let Some(rest) = line.strip_prefix("test result: ")
                && (rest.starts_with("ok.") || rest.starts_with("FAILED."))
                && rest.contains(" passed;")
                && rest.contains(" failed;")
                && rest.contains(" ignored")
            {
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
        if b0 == b'e' && trimmed.starts_with("error: failed to run custom build command for ") {
            acc.flush_stack();
            self.state = State::CustomBuildFailure;
            acc.push_diag(line);
            return;
        }

        // Preserve Cargo `Caused by:` process crash / signal lines (`SIGABRT`, `SIGSEGV`, `SIGILL`)
        if is_stderr
            && matches!(b0, b'C' | b'p')
            && (trimmed.starts_with("Caused by:")
                || trimmed.starts_with("process didn't exit successfully:"))
        {
            acc.push_diag(line);
            return;
        }

        // `rustc` / `clippy` / `cargo` error headers
        if matches!(self.state, State::Normal | State::CompilerWarning | State::CompilerError)
            && ((b0 == b'e' && (trimmed.starts_with("error[") || trimmed.starts_with("error:")))
                || is_short_rustc_error(trimmed))
        {
            if trimmed.starts_with("error: could not compile ") && acc.has_diag() {
                acc.folded_lines += 1;
                self.state = State::Normal;
                return;
            }
            if trimmed.starts_with("error: test failed, to rerun pass ") && acc.has_diag() {
                acc.note_non_passing_tail(line);
                acc.folded_lines += 1;
                return;
            }
            acc.flush_stack();
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }
        if b0 == b'e'
            && matches!(self.state, State::LibtestFailures | State::NextestFailure)
            && trimmed.starts_with("error: test failed, to rerun pass ")
            && acc.has_diag()
        {
            acc.note_non_passing_tail(line);
            acc.folded_lines += 1;
            return;
        }

        // `rustc` / `clippy` warning headers — gated on `b0 == b'w'`!
        if b0 == b'w'
            && matches!(self.state, State::Normal | State::CompilerWarning | State::CompilerError)
        {
            if let Some(wbody) = trimmed.strip_prefix("warning:") {
                acc.flush_stack();
                let wtrim = wbody.trim_ascii();
                if wtrim.ends_with("warnings emitted")
                    || wtrim.ends_with("warning emitted")
                    || ((wtrim.ends_with("warning") || wtrim.ends_with("warnings"))
                        && wtrim.contains("generated "))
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

        // Linker & stack-overflow errors
        if is_linker_or_fatal_line(trimmed) {
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }

        // Direct panic on Rust <=1.88 & Rust 1.89+
        if b0 == b't' && trimmed.starts_with("thread '") && trimmed.contains(" panicked at ") {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum NextestStatus {
    Pass,
    Flaky,
    Leak,
    Skip,
    Fail,
}

#[inline(always)]
fn has_closing_bracket(r: &str) -> bool {
    crate::simd::find_byte(r.as_bytes(), b']').is_some()
}

#[inline]
fn strip_nextest_status_prefix(trimmed: &str) -> Option<(NextestStatus, &str)> {
    let s = match trimmed.as_bytes().first()? {
        b'P' | b'F' | b'L' | b'S' | b'T' | b'A' => trimmed,
        _ => return None,
    };
    let core = if let Some(rest) = s.strip_prefix("TRY ") {
        let (_, after_num) = rest.split_once(' ')?;
        after_num.trim_start()
    } else if let Some(rest) = s.strip_prefix("FLAKY ") {
        let (_, after_ratio) = rest.split_once(' ')?;
        return after_ratio
            .trim_start()
            .strip_prefix('[')
            .filter(|r| has_closing_bracket(r))
            .map(|r| (NextestStatus::Flaky, r));
    } else {
        s
    };

    if let Some(r) = core.strip_prefix("PASS [") {
        return has_closing_bracket(r).then_some((NextestStatus::Pass, r));
    }
    if let Some(r) = core.strip_prefix("LEAK [") {
        return has_closing_bracket(r).then_some((NextestStatus::Leak, r));
    }
    if let Some(r) = core.strip_prefix("SKIP [") {
        return has_closing_bracket(r).then_some((NextestStatus::Skip, r));
    }
    if let Some(r) = core
        .strip_prefix("FAIL [")
        .or_else(|| core.strip_prefix("TIMEOUT ["))
        .or_else(|| core.strip_prefix("ABORT ["))
    {
        return has_closing_bracket(r).then_some((NextestStatus::Fail, r));
    }
    if core.starts_with("SIG")
        && let Some((_, r)) = core.split_once(" [")
        && has_closing_bracket(r)
    {
        return Some((NextestStatus::Fail, r));
    }
    None
}

fn extract_nextest_target_after_bracket(after_open_bracket: &str) -> Option<String> {
    let after_bracket = after_open_bracket.split_once(']')?.1.trim();
    if after_bracket.is_empty() {
        return None;
    }
    // Nextest prints `<binary_id> <test_name>` after `[   0.012s]`; when `<binary_id>` and `<test_name>`
    // are separated by spaces, the `::`-qualified test name or trailing identifier is after the first token
    // if 2+ tokens exist, or the whole string if 1 token (`app::flaky_abort`).
    if let Some((bin_tok, test_part)) = after_bracket.split_once(char::is_whitespace) {
        let tp = test_part.trim();
        if !tp.is_empty() {
            // Preserve `<bin_tok>$<tp>` or `<tp>` cleanly: if `tp` has no spaces, `tp` is exact!
            let _ = bin_tok;
            return Some(tp.to_string());
        }
    }
    Some(after_bracket.to_string())
}

#[inline]
fn is_short_rustc_error(trimmed: &str) -> bool {
    trimmed.len() >= 14
        && crate::simd::find_byte(trimmed.as_bytes(), b':').is_some()
        && trimmed.contains(".rs:")
        && (trimmed.contains(": error[") || trimmed.contains(": error:"))
}

#[inline]
fn is_linker_or_fatal_line(trimmed: &str) -> bool {
    match trimmed.as_bytes().first().copied().unwrap_or(0) {
        b'l' if trimmed.starts_with("ld:") || trimmed.starts_with("lld:") => true,
        b'r' if trimmed.starts_with("rust-lld:") => true,
        b'c' if trimmed.starts_with("collect2: error:") => true,
        b'f' if trimmed.starts_with("fatal runtime error:") => true,
        _ => {
            trimmed.len() >= 20
                && (trimmed.contains("undefined reference to ")
                    || trimmed.contains(" undefined symbol:")
                    || trimmed.contains("has overflowed its stack"))
        }
    }
}

/// First-byte dispatched Cargo progress detector (1 branch instead of 17 sequential `starts_with`!).
#[inline(always)]
fn is_cargo_progress_line(trimmed: &str) -> bool {
    match trimmed.as_bytes().first().copied().unwrap_or(0) {
        b'C' => trimmed.starts_with("Compiling ") || trimmed.starts_with("Checking "),
        b'D' => {
            trimmed.starts_with("Downloading ")
                || trimmed.starts_with("Downloaded ")
                || trimmed.starts_with("Doc-tests ")
        }
        b'F' => {
            trimmed.starts_with("Fresh ")
                || trimmed.starts_with("Finished `")
                || trimmed.starts_with("Finished dev ")
                || trimmed.starts_with("Finished test ")
                || trimmed.starts_with("Finished release ")
        }
        b'L' => trimmed.starts_with("Locking "),
        b'U' => trimmed.starts_with("Updating ") || trimmed.starts_with("Unpacking "),
        b'R' => {
            trimmed.starts_with("Running unittests ")
                || trimmed.starts_with("Running tests/")
                || trimmed.starts_with("Running tests\\")
                || trimmed.starts_with("Running `")
        }
        b'B' => trimmed.starts_with("Blocking waiting for file lock"),
        _ => false,
    }
}

#[inline(always)]
fn is_numbered_rustc_gutter(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0
        && bytes.get(i) == Some(&b' ')
        && bytes.get(i + 1) == Some(&b'|')
        && matches!(bytes.get(i + 2), None | Some(b' '))
}

#[inline(always)]
fn is_unambiguous_rustc_gutter_nonempty(t: &str) -> bool {
    match t.as_bytes().first().copied().unwrap_or(0) {
        b'|' | b'=' => true,
        b'-' => t.starts_with("-->"),
        b'n' => t.starts_with("note:"),
        b'h' => t.starts_with("help:"),
        b'0'..=b'9' => is_numbered_rustc_gutter(t),
        _ => false,
    }
}

#[inline]
fn is_rustc_snippet_continuation(line: &str) -> bool {
    line.is_empty()
        || line.starts_with(' ')
        || is_unambiguous_rustc_gutter_nonempty(line.trim_ascii_start())
}

fn parse_libtest_counts(rest: &str) -> (usize, usize, usize) {
    let (mut p, mut f, mut s) = (0usize, 0usize, 0usize);
    for part in rest.split(';') {
        let mut prev_num: Option<usize> = None;
        for tok in part.split_whitespace() {
            if let Some(n) = prev_num.take() {
                match tok {
                    "passed" => p += n,
                    "failed" => f += n,
                    "ignored" => s += n,
                    _ => {}
                }
            } else {
                prev_num = tok.parse::<usize>().ok();
            }
        }
    }
    (p, f, s)
}

fn parse_nextest_summary(rest: &str, acc: &mut DistillAccumulator) {
    acc.saw_structured_summary = true;
    let Some(rhs) = rest.split_once(']').map(|(_, r)| r) else { return };
    for seg in rhs.split([',', ':']) {
        let mut prev_num: Option<usize> = None;
        for tok in seg.split_whitespace() {
            if let Some(n) = prev_num.take() {
                // `Summary [...]` is nextest's authoritative final tally (after retries!).
                match tok {
                    "passed" => acc.passed = n,
                    "failed" => acc.failed = n,
                    "skipped" => acc.skipped = n,
                    _ => {}
                }
            } else {
                prev_num = tok.parse::<usize>().ok();
            }
        }
    }
}
