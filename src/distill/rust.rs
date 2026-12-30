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

    fn feed_line_slow(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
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

        // 1. Warnings (`b0 == b'w'`) checked FIRST so warnings never run error/progress/linker checks!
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

        // 2. Cargo build / fetch chatter — first-byte dispatched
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

        // 3. `cargo nextest` structured lines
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

        // 4. `libtest` (`cargo test`) banners & footers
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
                acc.passed += bp.saturating_sub(self.cur_bin_passed);
                acc.failed += bf.saturating_sub(self.cur_bin_failed);
                acc.skipped += bs.saturating_sub(self.cur_bin_skipped);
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

        if b0 == b'e' && trimmed.starts_with("error: failed to run custom build command for ") {
            acc.flush_stack();
            self.state = State::CustomBuildFailure;
            acc.push_diag(line);
            return;
        }
        if is_stderr
            && matches!(b0, b'C' | b'p')
            && (trimmed.starts_with("Caused by:")
                || trimmed.starts_with("process didn't exit successfully:"))
        {
            acc.push_diag(line);
            return;
        }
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
        if is_linker_or_fatal_line(trimmed) {
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }
        if b0 == b't' && trimmed.starts_with("thread '") && trimmed.contains(" panicked at ") {
            if matches!(self.state, State::Normal | State::CompilerWarning) {
                self.state = State::LibtestFailures;
            }
            acc.push_diag(line);
            return;
        }

        match self.state {
            State::CompilerError
            | State::CustomBuildFailure
            | State::LibtestFailures
            | State::NextestFailure => acc.push_diag_with_stack_filter(line, self.kind),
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
            State::Normal => acc.note_non_passing_tail(line),
        }
    }
}

impl LanguageParser for RustParser {
    #[inline]
    fn feed_line(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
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

        // After the `failures:` banner, `test ...` lines are captured output of failing tests, not results.
        let bytes = line.as_bytes();
        if self.state != State::NextestFailure
            && !self.saw_libtest_failures_banner
            && bytes.len() >= 12
            && eq_5(bytes, 0, b"test ")
        {
            if eq_7_at(bytes, bytes.len() - 7, b" ... ok") {
                self.cur_bin_passed += 1;
                acc.passed += 1;
                acc.folded_lines += 1;
                acc.saw_structured_summary = true;
                return;
            }
            let rest = &line[5..];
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

        self.feed_line_slow(is_stderr, line, acc);
    }

    fn finish(&mut self, _exit_code: i32, acc: &mut DistillAccumulator) {
        acc.flush_stack();
        if matches!(self.kind, RunnerKind::CargoCheck) {
            acc.saw_structured_summary = true;
        }
    }

    #[inline(always)]
    fn try_fold_raw_ansi(
        &mut self,
        _is_stderr: bool,
        raw_line: &[u8],
        first_esc: usize,
        acc: &mut DistillAccumulator,
    ) -> bool {
        if self.state != State::NextestFailure
            && !self.saw_libtest_failures_banner
            && first_esc >= 10
            && eq_5(raw_line, 0, b"test ")
            && eq_5(raw_line, first_esc - 5, b" ... ")
        {
            let tail = &raw_line[first_esc..];
            let is_ok = match tail.len() {
                11 => eq_8(tail, 0, b"\x1b[32mok\x1b") && eq_4(tail, 7, b"\x1b[0m"),
                10 => eq_8(tail, 0, b"\x1b[32mok\x1b") && tail[8] == b'[' && tail[9] == b'm',
                13 => {
                    (eq_8(tail, 0, b"\x1b[1;32mo") || eq_8(tail, 0, b"\x1b[32;1mo"))
                        && eq_5(tail, 8, b"k\x1b[0m")
                }
                _ => false,
            };
            if is_ok {
                self.cur_bin_passed += 1;
                acc.passed += 1;
                acc.folded_lines += 1;
                acc.saw_structured_summary = true;
                return true;
            }
            if matches!(
                tail,
                b"\x1b[33mignored\x1b[0m" | b"\x1b[33mignored\x1b[m" | b"\x1b[1;33mignored\x1b[0m"
            ) {
                self.cur_bin_skipped += 1;
                acc.skipped += 1;
                acc.folded_lines += 1;
                acc.saw_structured_summary = true;
                return true;
            }
        }

        if first_esc == 0
            && matches!(self.state, State::Normal | State::CompilerWarning)
            && raw_line.len() >= 24
        {
            let rest = if eq_7_at(raw_line, 0, b"\x1b[1;32m") || eq_7_at(raw_line, 0, b"\x1b[1;36m")
            {
                &raw_line[7..]
            } else if eq_5(raw_line, 0, b"\x1b[32m") {
                &raw_line[5..]
            } else {
                return false;
            };
            let fast_compiling = rest.len() >= 17
                && eq_4(rest, 0, b"   C")
                && eq_8(rest, 3, b"Compilin")
                && eq_6(rest, 11, b"g\x1b[0m ");
            if fast_compiling
                || (rest.starts_with(b"   ") && is_raw_cargo_foldable_kw(rest.trim_ascii_start()))
            {
                if self.state == State::CompilerWarning {
                    acc.flush_stack();
                    self.state = State::Normal;
                }
                acc.folded_lines += 1;
                return true;
            }
        }
        false
    }
}

// Fixed-width compares: the checked range pins the length, so these compile to 1-2 word loads.
#[inline(always)]
fn eq_4(s: &[u8], off: usize, pat: &[u8; 4]) -> bool {
    s.get(off..off + 4).is_some_and(|w| w == pat)
}

#[inline(always)]
fn eq_5(s: &[u8], off: usize, pat: &[u8; 5]) -> bool {
    s.get(off..off + 5).is_some_and(|w| w == pat)
}

#[inline(always)]
fn eq_6(s: &[u8], off: usize, pat: &[u8; 6]) -> bool {
    s.get(off..off + 6).is_some_and(|w| w == pat)
}

#[inline(always)]
fn eq_7_at(s: &[u8], off: usize, pat: &[u8; 7]) -> bool {
    s.get(off..off + 7).is_some_and(|w| w == pat)
}

#[inline(always)]
fn eq_8(s: &[u8], off: usize, pat: &[u8; 8]) -> bool {
    s.get(off..off + 8).is_some_and(|w| w == pat)
}

#[inline(always)]
fn is_raw_cargo_foldable_kw(t: &[u8]) -> bool {
    let kw_rest = match t.first().copied().unwrap_or(0) {
        b'C' => t.strip_prefix(b"Compiling").or_else(|| t.strip_prefix(b"Checking")),
        b'F' => t.strip_prefix(b"Fresh").or_else(|| t.strip_prefix(b"Finished")),
        b'D' => t.strip_prefix(b"Downloading").or_else(|| t.strip_prefix(b"Downloaded")),
        b'L' => t.strip_prefix(b"Locking"),
        b'U' => t.strip_prefix(b"Updating").or_else(|| t.strip_prefix(b"Unpacking")),
        b'B' => t.strip_prefix(b"Blocking"),
        _ => None,
    };
    let Some(after) = kw_rest else { return false };
    after.starts_with(b"\x1b[0m ") || after.starts_with(b"\x1b[m ") || after.starts_with(b" ")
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
        rest.split_once(' ')?.1.trim_start()
    } else if let Some(rest) = s.strip_prefix("FLAKY ") {
        return rest
            .split_once(' ')?
            .1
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
    if let Some((_, test_part)) = after_bracket.split_once(char::is_whitespace) {
        let tp = test_part.trim();
        if !tp.is_empty() {
            return Some(tp.to_string());
        }
    }
    Some(after_bracket.to_string())
}

#[inline]
fn is_short_rustc_error(trimmed: &str) -> bool {
    if trimmed.len() < 14 {
        return false;
    }
    let Some(cpos) = crate::simd::find_byte(trimmed.as_bytes(), b':') else {
        return false;
    };
    trimmed.as_bytes().get(cpos + 1).is_some_and(u8::is_ascii_digit)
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
    let Some((_, rhs)) = rest.split_once(']') else { return };
    for seg in rhs.split([',', ':']) {
        let mut prev_num: Option<usize> = None;
        for tok in seg.split_whitespace() {
            if let Some(n) = prev_num.take() {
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
