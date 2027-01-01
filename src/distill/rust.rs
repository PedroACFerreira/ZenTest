//! Lossless-on-failure streaming parser for Rust (`cargo test`, `cargo nextest`, `cargo check`/`clippy`/`build`).

use std::collections::HashSet;

use super::{DistillAccumulator, LanguageParser};
use crate::cli::RunnerKind;

const MAX_NEXTEST_STDOUT_BUF_LINES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Normal,
    CompilerError,
    CompilerWarning,
    LibtestFailures,
    NextestFailure,
    NextestDuplicateRecap,
    CustomBuildFailure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustcSubBlock {
    None,
    DefinedHereNote,
    ImportHelp,
}

pub(crate) struct RustParser {
    kind: RunnerKind,
    state: State,
    saw_libtest_failures_banner: bool,
    in_libtest_captured_stdout: bool,
    saw_nextest_summary: bool,
    in_nextest_stdout: bool,
    nextest_stdout_buf: Vec<String>,
    cur_nextest_target: String,
    nextest_targets_with_body: HashSet<String>,
    compiled_fail_crates: Vec<String>,
    first_compile_fail_line: Option<String>,
    cur_err_primary_file: String,
    cur_err_headline: String,
    saw_similarly_named_note: bool,
    in_folded_similar_help: bool,
    sub_block_kind: RustcSubBlock,
    sub_block_buf: Vec<String>,
    seen_rustc_subblocks: HashSet<u64>,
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
            in_libtest_captured_stdout: false,
            saw_nextest_summary: false,
            in_nextest_stdout: false,
            nextest_stdout_buf: Vec::new(),
            cur_nextest_target: String::new(),
            nextest_targets_with_body: HashSet::new(),
            compiled_fail_crates: Vec::new(),
            first_compile_fail_line: None,
            cur_err_primary_file: String::new(),
            cur_err_headline: String::new(),
            saw_similarly_named_note: false,
            in_folded_similar_help: false,
            sub_block_kind: RustcSubBlock::None,
            sub_block_buf: Vec::new(),
            seen_rustc_subblocks: HashSet::new(),
            cur_bin_passed: 0,
            cur_bin_failed: 0,
            cur_bin_skipped: 0,
        }
    }

    fn flush_rustc_subblock(&mut self, acc: &mut DistillAccumulator) {
        let sk = self.sub_block_kind;
        self.sub_block_kind = RustcSubBlock::None;
        if self.sub_block_buf.is_empty() {
            return;
        }
        if sk != RustcSubBlock::None && self.sub_block_buf.len() >= 2 {
            let mut key = String::new();
            if sk == RustcSubBlock::ImportHelp {
                key.push_str("imp:");
                key.push_str(&self.cur_err_primary_file);
            } else {
                key.push_str("def:");
            }
            for l in &self.sub_block_buf {
                key.push('\n');
                key.push_str(l.trim_ascii());
            }
            let h = crate::auth::fast_hash64(key.as_bytes());
            if self.seen_rustc_subblocks.contains(&h) {
                acc.folded_lines += self.sub_block_buf.len();
                self.sub_block_buf.clear();
                return;
            }
            if self.seen_rustc_subblocks.len() < 512 {
                self.seen_rustc_subblocks.insert(h);
            }
        }
        for l in self.sub_block_buf.drain(..) {
            push_rustc_diag_normalized(&l, self.kind, acc);
        }
    }

    fn feed_compiler_error_body(
        &mut self,
        line: &str,
        trimmed: &str,
        acc: &mut DistillAccumulator,
    ) {
        if self.in_folded_similar_help {
            if is_numbered_rustc_diff_or_gutter(trimmed) || trimmed.starts_with('|') {
                acc.folded_lines += 1;
                return;
            }
            self.in_folded_similar_help = false;
        }
        if is_redundant_rustc_caret_label(trimmed, &self.cur_err_headline) {
            acc.folded_lines += 1;
            return;
        }
        if self.sub_block_kind != RustcSubBlock::None {
            let continues = match self.sub_block_kind {
                RustcSubBlock::DefinedHereNote => {
                    trimmed.starts_with("--> ")
                        || is_numbered_rustc_gutter(trimmed)
                        || trimmed.starts_with('|')
                }
                RustcSubBlock::ImportHelp => {
                    is_numbered_rustc_plus_gutter(trimmed) || trimmed.starts_with('|')
                }
                RustcSubBlock::None => false,
            };
            if continues && self.sub_block_buf.len() < 16 {
                self.sub_block_buf.push(line.to_string());
                return;
            }
            self.flush_rustc_subblock(acc);
        }
        if self.cur_err_primary_file.is_empty()
            && let Some(loc) = trimmed.strip_prefix("--> ")
        {
            self.cur_err_primary_file.push_str(strip_line_col_suffix(loc.trim_ascii()));
        }
        if trimmed.starts_with("note: ") && trimmed.ends_with(" defined here") {
            if trimmed.starts_with("note: similarly named ") {
                self.saw_similarly_named_note = true;
            }
            self.sub_block_kind = RustcSubBlock::DefinedHereNote;
            self.sub_block_buf.push(line.to_string());
            return;
        }
        if self.saw_similarly_named_note
            && trimmed.starts_with("help: ")
            && trimmed.trim_ascii_end().ends_with(" with a similar name exists")
        {
            self.in_folded_similar_help = true;
            acc.folded_lines += 1;
            return;
        }
        if trimmed.starts_with("help: consider importing ") {
            self.sub_block_kind = RustcSubBlock::ImportHelp;
            self.sub_block_buf.push(line.to_string());
            return;
        }
        push_rustc_diag_normalized(line, self.kind, acc);
    }

    fn note_nextest_body(&mut self) {
        if !self.cur_nextest_target.is_empty() && self.nextest_targets_with_body.len() < 512 {
            self.nextest_targets_with_body.insert(self.cur_nextest_target.clone());
        }
    }

    /// Flushes buffered `stdout ───` lines inside a `NextestFailure`.
    /// Returns `true` if `has_following_stderr` was `true` AND the buffered stdout consisted
    /// solely of empty libtest harness scaffolding (`running 1 test` .. `test result: FAILED`),
    /// in which case both `stdout ───` and the immediately following `stderr ───` divider can fold.
    fn flush_nextest_stdout(
        &mut self,
        acc: &mut DistillAccumulator,
        has_following_stderr: bool,
    ) -> bool {
        if !self.in_nextest_stdout {
            return false;
        }
        self.in_nextest_stdout = false;
        if self.nextest_stdout_buf.is_empty() {
            return false;
        }
        if has_following_stderr && is_pure_libtest_stdout_scaffolding(&self.nextest_stdout_buf) {
            let n = self.nextest_stdout_buf.len();
            self.nextest_stdout_buf.clear();
            acc.folded_lines += n;
            return true;
        }
        self.note_nextest_body();
        if let Some((user_slice, folded_wrapper)) =
            strip_libtest_stdout_envelope(&self.nextest_stdout_buf)
        {
            acc.folded_lines += folded_wrapper;
            let hdr = self.nextest_stdout_buf[0].clone();
            let user_lines: Vec<String> = user_slice.to_vec();
            self.nextest_stdout_buf.clear();
            acc.push_diag_with_stack_filter(&hdr, self.kind);
            for l in &user_lines {
                acc.push_diag_with_stack_filter(l, self.kind);
            }
            return false;
        }
        for l in self.nextest_stdout_buf.drain(..) {
            acc.push_diag_with_stack_filter(&l, self.kind);
        }
        false
    }

    fn leave_nextest_failure(&mut self, acc: &mut DistillAccumulator) {
        self.flush_nextest_stdout(acc, false);
        self.cur_nextest_target.clear();
        acc.flush_stack();
    }

    fn feed_line_slow(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        let trimmed = line.trim_ascii_start();
        let Some(&b0) = trimmed.as_bytes().first() else {
            if self.state == State::NextestFailure && self.in_nextest_stdout {
                if self.nextest_stdout_buf.len() < MAX_NEXTEST_STDOUT_BUF_LINES {
                    self.nextest_stdout_buf.push(line.to_string());
                } else {
                    self.flush_nextest_stdout(acc, false);
                    acc.push_diag_with_stack_filter(line, self.kind);
                }
                return;
            }
            match self.state {
                State::CompilerError => {
                    self.flush_rustc_subblock(acc);
                    acc.push_diag_with_stack_filter(line, self.kind);
                }
                State::CustomBuildFailure | State::LibtestFailures | State::NextestFailure => {
                    acc.push_diag_with_stack_filter(line, self.kind)
                }
                State::CompilerWarning | State::NextestDuplicateRecap => acc.folded_lines += 1,
                State::Normal => {}
            }
            return;
        };

        // 1. Warnings (`b0 == b'w'`) checked FIRST so warnings never run error/progress/linker checks!
        if b0 == b'w'
            && matches!(
                self.state,
                State::Normal
                    | State::CompilerWarning
                    | State::CompilerError
                    | State::NextestDuplicateRecap
            )
        {
            if let Some(wbody) = trimmed.strip_prefix("warning:") {
                self.flush_rustc_subblock(acc);
                acc.flush_stack();
                let wtrim = wbody.trim_ascii();
                if wtrim.ends_with("warnings emitted")
                    || wtrim.ends_with("warning emitted")
                    || ((wtrim.ends_with("warning") || wtrim.ends_with("warnings"))
                        && wtrim.contains("generated "))
                    || (wtrim.starts_with('`')
                        && wtrim.contains(" generated ")
                        && wtrim.contains(" warning"))
                    || (self.saw_nextest_summary
                        && acc.has_diag()
                        && (wtrim.contains("tests were not run due to test failure")
                            || wtrim.contains("test was not run due to test failure")))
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
                self.flush_rustc_subblock(acc);
                acc.flush_stack();
                acc.warnings.add(trimmed);
                self.state = State::CompilerWarning;
                acc.folded_lines += 1;
                return;
            }
        }

        // 2. Cargo build / fetch chatter — first-byte dispatched
        if matches!(
            self.state,
            State::Normal | State::CompilerWarning | State::NextestDuplicateRecap
        ) && matches!(b0, b'C' | b'D' | b'F' | b'L' | b'U' | b'R' | b'B')
            && (is_stderr
                || line.starts_with("   ")
                || trimmed.starts_with("Doc-tests ")
                || trimmed.starts_with("Running unittests ")
                || trimmed.starts_with("Running tests/")
                || trimmed.starts_with("Running tests\\")
                || trimmed.starts_with("Running `"))
            && is_cargo_progress_line(trimmed)
        {
            if matches!(self.state, State::CompilerWarning | State::NextestDuplicateRecap) {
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
                self.in_libtest_captured_stdout = false;
            }
            acc.folded_lines += 1;
            return;
        }

        // 3. `cargo nextest` structured lines & run banners
        if matches!(
            self.state,
            State::Normal | State::CompilerWarning | State::NextestDuplicateRecap
        ) && ((b0 == b'N'
            && trimmed.starts_with("Nextest run ID ")
            && trimmed.contains(" with nextest profile:"))
            || (b0 == b'S'
                && ((trimmed.starts_with("Starting ")
                    && (trimmed.contains(" tests across ") || trimmed.contains(" test across ")))
                    || (trimmed.starts_with("SLOW [") && has_closing_bracket(trimmed))))
            || (trimmed.starts_with("────────────")
                && trimmed.trim_ascii_end().chars().all(|c| c == '─')))
        {
            acc.saw_structured_summary = true;
            acc.folded_lines += 1;
            return;
        }
        if matches!(b0, b'P' | b'F' | b'L' | b'S' | b'T' | b'A') {
            if let Some((status_kw, after_kw)) = strip_nextest_status_prefix(trimmed) {
                match status_kw {
                    NextestStatus::Pass | NextestStatus::Flaky => {
                        if matches!(
                            self.state,
                            State::NextestFailure | State::NextestDuplicateRecap
                        ) {
                            self.leave_nextest_failure(acc);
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
                        if matches!(
                            self.state,
                            State::NextestFailure | State::NextestDuplicateRecap
                        ) {
                            self.leave_nextest_failure(acc);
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
                        if matches!(
                            self.state,
                            State::NextestFailure | State::NextestDuplicateRecap
                        ) {
                            self.leave_nextest_failure(acc);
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
                        self.leave_nextest_failure(acc);
                        let target_opt = extract_nextest_target_after_bracket(after_kw);
                        if self.saw_nextest_summary
                            && let Some(ref tname) = target_opt
                            && acc.failed_target_set.contains(tname)
                        {
                            acc.folded_lines += 1;
                            if self.nextest_targets_with_body.contains(tname) {
                                self.state = State::NextestDuplicateRecap;
                            } else {
                                // `failure-output = "final"`: header already pushed, emit body now!
                                self.cur_nextest_target.clone_from(tname);
                                self.state = State::NextestFailure;
                            }
                            return;
                        }
                        self.state = State::NextestFailure;
                        if !self.saw_nextest_summary {
                            acc.failed += 1;
                        }
                        acc.saw_structured_summary = true;
                        if let Some(tname) = target_opt {
                            acc.record_failed_target(&tname);
                            self.cur_nextest_target = tname;
                        }
                        acc.push_diag(line);
                        return;
                    }
                }
            }
            if b0 == b'S'
                && let Some(rest) = trimmed.strip_prefix("Summary [")
            {
                if matches!(self.state, State::NextestFailure | State::NextestDuplicateRecap) {
                    self.leave_nextest_failure(acc);
                    self.state = State::Normal;
                }
                self.saw_nextest_summary = true;
                parse_nextest_summary(rest, acc);
                acc.folded_lines += 1;
                return;
            }
        }

        // 3b. `cargo nextest` `stdout ───` / `stderr ───` sub-sections & libtest noise folding
        if self.state == State::NextestDuplicateRecap {
            if b0 == b'e' && trimmed.trim_ascii_end() == "error: test run failed" && acc.has_diag()
            {
                self.state = State::Normal;
                acc.folded_lines += 1;
                return;
            }
            if b0 != b'e' || !trimmed.starts_with("error") {
                acc.folded_lines += 1;
                return;
            }
            self.state = State::Normal;
        }
        if self.state == State::NextestFailure {
            if trimmed.starts_with("stdout ───") || trimmed.starts_with("stdout ---") {
                self.flush_nextest_stdout(acc, false);
                self.in_nextest_stdout = true;
                self.nextest_stdout_buf.push(line.to_string());
                return;
            }
            if self.in_nextest_stdout {
                if trimmed.starts_with("stderr ───") || trimmed.starts_with("stderr ---") {
                    if self.flush_nextest_stdout(acc, true) {
                        acc.folded_lines += 1;
                    } else {
                        acc.push_diag(line);
                    }
                    return;
                }
                if self.nextest_stdout_buf.len() < MAX_NEXTEST_STDOUT_BUF_LINES {
                    self.nextest_stdout_buf.push(line.to_string());
                    return;
                }
                self.flush_nextest_stdout(acc, false);
            } else if trimmed.starts_with("stderr ───") || trimmed.starts_with("stderr ---") {
                // Bare `stderr ───` with no preceding `stdout ───`: redundant under `FAIL [...]`
                acc.folded_lines += 1;
                return;
            }
            if trimmed.starts_with("────────────")
                && trimmed.trim_ascii_end().chars().all(|c| c == '─')
            {
                self.leave_nextest_failure(acc);
                self.state = State::Normal;
                acc.folded_lines += 1;
                return;
            }
            if (is_stderr || line.starts_with("  "))
                && trimmed.starts_with("Cancelling due to test failure")
            {
                acc.folded_lines += 1;
                return;
            }
        }
        if matches!(self.state, State::NextestFailure | State::LibtestFailures)
            && b0 == b'n'
            && trimmed.trim_ascii_end()
                == "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
        {
            acc.folded_lines += 1;
            return;
        }

        // 4. `libtest` (`cargo test`) banners & footers
        if !matches!(self.state, State::NextestFailure | State::NextestDuplicateRecap) {
            if self.state == State::LibtestFailures
                && b0 == b'-'
                && line.starts_with("---- ")
                && (line.ends_with(" stdout ----") || line.ends_with(" stderr ----"))
            {
                acc.flush_stack();
                self.in_libtest_captured_stdout = true;
                acc.push_diag(line);
                return;
            }
            if !self.in_libtest_captured_stdout
                && b0 == b'r'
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
                if self.saw_libtest_failures_banner {
                    self.in_libtest_captured_stdout = false;
                }
                self.state = State::LibtestFailures;
                self.saw_libtest_failures_banner = true;
                acc.push_diag(line);
                return;
            }
            if !self.in_libtest_captured_stdout
                && line.as_bytes().first() == Some(&b't')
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
                self.in_libtest_captured_stdout = false;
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
            self.flush_rustc_subblock(acc);
            if trimmed.starts_with("error: could not compile ") {
                self.state = State::Normal;
                let crate_key = extract_failed_crate_name(trimmed).unwrap_or(trimmed);
                if self.compiled_fail_crates.iter().any(|c| c == crate_key) {
                    if acc.has_diag() {
                        acc.folded_lines += 1;
                        return;
                    }
                } else {
                    self.compiled_fail_crates.push(crate_key.to_string());
                    if self.compiled_fail_crates.len() == 1 && acc.has_diag() {
                        self.first_compile_fail_line = Some(line.to_string());
                        acc.folded_lines += 1;
                        return;
                    }
                    if let Some(first) = self.first_compile_fail_line.take() {
                        acc.folded_lines = acc.folded_lines.saturating_sub(1);
                        acc.flush_stack();
                        acc.push_diag(&first);
                    }
                }
                acc.flush_stack();
                acc.push_diag(line);
                return;
            }
            if (trimmed.starts_with("error: test failed, to rerun pass ")
                || (trimmed.starts_with("error: command `")
                    && trimmed.contains("--message-format=json-render-diagnostics"))
                || trimmed.trim_ascii_end() == "error: build failed")
                && acc.has_diag()
            {
                acc.folded_lines += 1;
                return;
            }
            if self.saw_nextest_summary
                && trimmed.trim_ascii_end() == "error: test run failed"
                && acc.has_diag()
            {
                acc.folded_lines += 1;
                return;
            }
            acc.flush_stack();
            self.flush_rustc_subblock(acc);
            self.cur_err_primary_file.clear();
            self.cur_err_headline.clear();
            self.cur_err_headline.push_str(trimmed.trim_ascii_end());
            self.saw_similarly_named_note = false;
            self.in_folded_similar_help = false;
            self.state = State::CompilerError;
            acc.push_diag(line);
            return;
        }
        if matches!(b0, b'F' | b'S')
            && matches!(self.state, State::CompilerError | State::Normal)
            && (trimmed.starts_with("For more information about this error, try ")
                || trimmed.starts_with("For more information about an error, try ")
                || trimmed.starts_with("Some errors have detailed explanations: "))
            && acc.has_diag()
        {
            self.flush_rustc_subblock(acc);
            acc.folded_lines += 1;
            return;
        }
        if b0 == b'e'
            && !self.in_libtest_captured_stdout
            && matches!(self.state, State::LibtestFailures | State::NextestFailure)
            && (trimmed.starts_with("error: test failed, to rerun pass ")
                || (self.saw_nextest_summary
                    && trimmed.trim_ascii_end() == "error: test run failed"))
            && acc.has_diag()
        {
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
            } else if self.state == State::NextestFailure {
                self.note_nextest_body();
            }
            acc.push_diag(line);
            return;
        }

        match self.state {
            State::CompilerError => {
                if is_foldable_rustc_error_gutter(trimmed) {
                    acc.folded_lines += 1;
                } else {
                    self.feed_compiler_error_body(line, trimmed, acc);
                }
            }
            State::CustomBuildFailure | State::LibtestFailures => {
                acc.push_diag_with_stack_filter(line, self.kind);
            }
            State::NextestFailure => {
                self.note_nextest_body();
                acc.push_diag_with_stack_filter(line, self.kind);
            }
            State::NextestDuplicateRecap => {
                acc.folded_lines += 1;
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
            if let Some(loc) = t.strip_prefix("--> ") {
                acc.warnings.attach_location_to_last(loc);
                acc.folded_lines += 1;
                return;
            }
            if is_unambiguous_rustc_gutter_nonempty(t) {
                acc.folded_lines += 1;
                return;
            }
        }

        // After the `failures:` banner, `test ...` lines are captured output of failing tests, not results.
        let bytes = line.as_bytes();
        if !matches!(self.state, State::NextestFailure | State::NextestDuplicateRecap)
            && !self.saw_libtest_failures_banner
            && !self.in_libtest_captured_stdout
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
        self.flush_rustc_subblock(acc);
        self.leave_nextest_failure(acc);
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
        if !matches!(self.state, State::NextestFailure | State::NextestDuplicateRecap)
            && !self.saw_libtest_failures_banner
            && !self.in_libtest_captured_stdout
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

pub(crate) fn extract_nextest_target_after_bracket(after_open_bracket: &str) -> Option<String> {
    let mut rest = after_open_bracket.split_once(']')?.1.trim();
    if rest.is_empty() {
        return None;
    }
    if let Some(after_paren) = rest.strip_prefix('(')
        && let Some((inside, tail)) = after_paren.split_once(')')
        && inside.contains('/')
        && inside.trim().bytes().all(|b| b.is_ascii_digit() || b == b'/')
    {
        rest = tail.trim();
    }
    if let Some((_, test_part)) = rest.split_once(char::is_whitespace) {
        let tp = test_part.trim();
        if !tp.is_empty() {
            return Some(tp.to_string());
        }
    }
    (!rest.is_empty()).then(|| rest.to_string())
}

#[inline]
fn extract_failed_crate_name(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix("error: could not compile `")?;
    let (name, _) = rest.split_once('`')?;
    (!name.is_empty()).then_some(name)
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
                || (trimmed.starts_with("Finished ") && trimmed.contains(" target(s) in "))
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
fn is_numbered_rustc_plus_gutter(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0
        && bytes.get(i) == Some(&b' ')
        && bytes.get(i + 1) == Some(&b'+')
        && matches!(bytes.get(i + 2), None | Some(b' '))
}

#[inline]
fn strip_line_col_suffix(loc: &str) -> &str {
    if let Some((before_col, col)) = loc.rsplit_once(':')
        && !col.is_empty()
        && col.bytes().all(|b| b.is_ascii_digit())
        && let Some((file, line)) = before_col.rsplit_once(':')
        && !line.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
    {
        return file;
    }
    loc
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

#[inline(always)]
fn is_numbered_rustc_diff_or_gutter(t: &str) -> bool {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0
        && bytes.get(i) == Some(&b' ')
        && matches!(bytes.get(i + 1), Some(b'|' | b'+' | b'-'))
        && matches!(bytes.get(i + 2), None | Some(b' '))
}

#[inline]
fn is_redundant_rustc_caret_label(trimmed: &str, headline: &str) -> bool {
    let Some(after_pipe) = trimmed.trim_ascii_end().strip_prefix('|') else {
        return false;
    };
    let inner = after_pipe.trim_ascii_start();
    let carets = inner.bytes().take_while(|&b| b == b'^').count();
    if carets == 0 {
        return false;
    }
    let label = inner[carets..].trim_ascii();
    label == "not found in this scope" && headline.ends_with(" in this scope")
}

#[inline]
fn push_rustc_diag_normalized(line: &str, kind: RunnerKind, acc: &mut DistillAccumulator) {
    let t = line.trim_ascii_start();
    if let Some(loc) = t.strip_prefix("--> ") {
        let loc_clean = loc.trim_ascii_end();
        if line.starts_with("  --> ") && !line[6..].starts_with(' ') {
            acc.push_diag_with_stack_filter(line, kind);
        } else {
            acc.push_diag_with_stack_filter(&format!("  --> {loc_clean}"), kind);
        }
    } else {
        acc.push_diag_with_stack_filter(line, kind);
    }
}

/// Folds zero-information gutter lines inside `rustc` error blocks:
/// bare `|` spacers and unlabeled `+`/`~`/`^`/`-` underline rows (e.g. `| ^^^^^^^^^`),
/// while preserving all labeled carets/dashes, source lines, `note:`, and `help:` lines.
#[inline]
fn is_foldable_rustc_error_gutter(trimmed: &str) -> bool {
    let t = trimmed.trim_ascii_end();
    if t == "|" {
        return true;
    }
    if let Some(after_pipe) = t.strip_prefix('|') {
        let inner = after_pipe.trim_ascii();
        return !inner.is_empty()
            && inner.bytes().all(|b| matches!(b, b' ' | b'\t' | b'+' | b'~' | b'^' | b'-' | b'_'));
    }
    false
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

/// Returns `true` iff a `cargo nextest` `stdout ───` buffer contains zero user output and
/// consists solely of empty Rust `libtest` 1-test boilerplate (`running 1 test`, `test X ... FAILED`,
/// `failures:`, `X`, `test result: FAILED. ...`).
fn is_pure_libtest_stdout_scaffolding(buf: &[String]) -> bool {
    let Some(first) = buf.first() else {
        return false;
    };
    let ft = first.trim_ascii();
    if !(ft.starts_with("stdout ───") || ft.starts_with("stdout ---")) {
        return false;
    }
    let mut saw_marker = false;
    let mut in_failures_list = false;
    let mut failed_test_name: Option<&str> = None;
    for line in &buf[1..] {
        let t = line.trim_ascii();
        if t.is_empty() {
            continue;
        }
        if let Some(tname) = t.strip_prefix("test ").and_then(|s| s.strip_suffix(" ... FAILED")) {
            failed_test_name = Some(tname);
            saw_marker = true;
            in_failures_list = false;
        } else if t == "running 1 test"
            || t == "running 0 tests"
            || (t.starts_with("test result: FAILED.")
                && t.contains(" passed;")
                && t.contains(" failed;"))
        {
            saw_marker = true;
            in_failures_list = false;
        } else if t == "failures:" {
            in_failures_list = true;
        } else if in_failures_list
            && !t.starts_with("----")
            && (!t.contains(' ') || failed_test_name == Some(t))
        {
            // Single test identifier listed under the second `failures:` heading
        } else {
            return false;
        }
    }
    saw_marker
}

/// Strips Rust `libtest`'s outer 1-test wrapper envelope (`running 1 test` at top and
/// `test <name> ... FAILED` / `failures:` / `<name>` / `test result: FAILED. ...` at bottom)
/// around real user `stdout` inside a `cargo nextest` failure block, preserving 100% of user lines.
fn strip_libtest_stdout_envelope(buf: &[String]) -> Option<(&[String], usize)> {
    let first = buf.first()?.trim_ascii();
    if !(first.starts_with("stdout ───") || first.starts_with("stdout ---")) || buf.len() < 4
    {
        return None;
    }
    let body = &buf[1..];
    let mut top = 0usize;
    while top < body.len() && body[top].trim_ascii().is_empty() {
        top += 1;
    }
    let mut stripped_top = false;
    if top < body.len() && matches!(body[top].trim_ascii(), "running 1 test" | "running 0 tests") {
        top += 1;
        stripped_top = true;
    }

    // Match the 4-part bottom libtest envelope from the end:
    // `test <name> ... FAILED`, `failures:`, (`failures:`), `<name>`, `test result: FAILED. ...`
    let mut bot = body.len();
    let step_back_nonempty = |mut idx: usize| -> Option<(usize, &str)> {
        while idx > top {
            idx -= 1;
            let t = body[idx].trim_ascii();
            if !t.is_empty() {
                return Some((idx, t));
            }
        }
        None
    };
    let mut stripped_bot = false;
    if let Some((i_res, t_res)) = step_back_nonempty(bot)
        && t_res.starts_with("test result: FAILED.")
        && t_res.contains(" passed;")
        && t_res.contains(" failed;")
        && let Some((i_name, t_name)) = step_back_nonempty(i_res)
        && !t_name.starts_with("----")
        && let Some((mut i_f1, "failures:")) = step_back_nonempty(i_name)
    {
        if let Some((i_f0, "failures:")) = step_back_nonempty(i_f1) {
            i_f1 = i_f0;
        }
        if let Some((i_tline, t_tline)) = step_back_nonempty(i_f1)
            && t_tline.strip_prefix("test ").and_then(|s| s.strip_suffix(" ... FAILED"))
                == Some(t_name)
        {
            bot = i_tline;
            while bot > top && body[bot - 1].trim_ascii().is_empty() {
                bot -= 1;
            }
            stripped_bot = true;
        }
    }

    if (!stripped_top && !stripped_bot) || top >= bot {
        return None;
    }
    let inner = &body[top..bot];
    if inner.iter().all(|l| l.trim_ascii().is_empty()) {
        return None;
    }
    let folded = body.len() - inner.len();
    (folded > 0).then_some((inner, folded))
}
