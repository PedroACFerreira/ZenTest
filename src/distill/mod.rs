//! Streaming lossless-on-failure test/build output distiller, raw spillover log store
//! (`~/.cache/ztest/runs/<run_id>.log`), warning deduplicator, and internal runner frame condenser.

pub(crate) mod go;
pub(crate) mod js;
pub(crate) mod python;
pub(crate) mod rust;

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant, SystemTime},
};

use crate::{
    cli::RunnerKind,
    guard::{
        direct_exec_tool, run_supervised_streaming,
        singleflight::{SingleflightAcquire, acquire_singleflight},
        write_stdout_patient,
    },
    simd::{find_newline, sanitize_line},
    sys::{
        atomic_replace_file, create_private_dir_all, monotonic_nanos, now_epoch_secs,
        open_private_rw, open_private_temp, runs_dir,
    },
};

pub(crate) const MAX_SINGLE_RAW_LOG_BYTES: usize = 64 * 1024 * 1024;
const MAX_RUNS_RING_BYTES: u64 = 512 * 1024 * 1024;
const RUNS_TTL_SECS: u64 = 24 * 3600;
const MAX_PARTIAL_LINE_BYTES: usize = 256 * 1024;
const MAX_DIAG_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const CRASH_TAIL_RING_LINES: usize = 64;

static RUN_SEQ: AtomicU32 = AtomicU32::new(1);

#[derive(Default)]
pub(crate) struct DistillAccumulator {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub folded_lines: usize,
    pub diag_lines: Vec<String>,
    pub diag_bytes: usize,
    pub diag_capped: bool,
    pub failed_targets: Vec<String>,
    pub warnings: WarningDeduper,
    pub stack: StackCondenser,
    pub crash_tail: VecDeque<String>,
    pub passthrough_head: Vec<String>,
    pub passthrough_tail: VecDeque<String>,
    pub passthrough_omitted: usize,
    pub saw_structured_summary: bool,
}

impl DistillAccumulator {
    pub(crate) fn push_diag(&mut self, line: &str) {
        if self.diag_bytes < MAX_DIAG_BUFFER_BYTES {
            self.diag_bytes += line.len() + 1;
            self.diag_lines.push(line.to_string());
        } else if !self.diag_capped {
            self.diag_capped = true;
            self.diag_lines.push(
                "... [diagnostic buffer cap reached; inspect full raw log via `ztest log`]".into(),
            );
        }
    }

    pub(crate) fn push_diag_with_stack_filter(&mut self, line: &str, kind: RunnerKind) {
        if is_internal_runner_frame(line, kind) {
            self.stack.push_internal(line);
        } else {
            self.flush_stack();
            self.push_diag(line);
        }
    }

    pub(crate) fn flush_stack(&mut self) {
        let mut folded = 0usize;
        for out in self.stack.drain(&mut folded) {
            self.push_diag(&out);
        }
        self.folded_lines += folded;
    }

    pub(crate) fn record_failed_target(&mut self, target: &str) {
        let trimmed = target.trim();
        if !trimmed.is_empty() && !self.failed_targets.iter().any(|t| t == trimmed) {
            self.failed_targets.push(trimmed.to_string());
        }
    }

    pub(crate) fn note_non_passing_tail(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        if self.crash_tail.len() >= CRASH_TAIL_RING_LINES {
            self.crash_tail.pop_front();
        }
        self.crash_tail.push_back(line.to_string());
    }

    pub(crate) fn push_generic_line(&mut self, line: &str) {
        if self.passthrough_head.len() < 2_048 {
            self.passthrough_head.push(line.to_string());
        } else {
            if self.passthrough_tail.len() >= 1_024 {
                self.passthrough_tail.pop_front();
                self.passthrough_omitted += 1;
            }
            self.passthrough_tail.push_back(line.to_string());
        }
    }
}

/// Deduplicates identical warning messages (`[x47] DeprecationWarning: ...`).
#[derive(Default)]
pub(crate) struct WarningDeduper {
    order: Vec<String>,
    counts: HashMap<String, usize>,
    pub total_warnings: usize,
}

impl WarningDeduper {
    pub(crate) fn add(&mut self, raw_warning: &str) -> bool {
        let key = normalize_warning_key(raw_warning);
        self.total_warnings += 1;
        if let Some(c) = self.counts.get_mut(&key) {
            *c += 1;
            false
        } else {
            if self.order.len() < 64 {
                self.order.push(key.clone());
                self.counts.insert(key, 1);
            }
            true
        }
    }

    pub(crate) fn unique_count(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn folded_duplicates(&self) -> usize {
        self.total_warnings.saturating_sub(self.order.len())
    }

    pub(crate) fn summary_lines(&self, max_items: usize) -> Vec<String> {
        self.order
            .iter()
            .take(max_items)
            .map(|k| {
                let c = self.counts.get(k).copied().unwrap_or(1);
                if c > 1 { format!("  [x{c}] {k}") } else { format!("  {k}") }
            })
            .collect()
    }
}

fn normalize_warning_key(s: &str) -> String {
    let trimmed = s.trim();
    if let Some(idx) = trimmed.find("Warning:") {
        let prefix_start =
            trimmed[..idx].rfind(|c: char| c.is_whitespace() || c == ':').map_or(0, |p| p + 1);
        return trimmed[prefix_start..].trim().to_string();
    }
    trimmed.to_string()
}

/// Folds contiguous runs (`>= 4` lines) of pure internal test-runner / stdlib backtrace frames
/// while ALWAYS preserving the top boundary frame, bottom boundary frame, and 100% of user/repo frames.
#[derive(Default)]
pub(crate) struct StackCondenser {
    buf: Vec<String>,
}

impl StackCondenser {
    pub(crate) fn push_internal(&mut self, line: &str) {
        if self.buf.len() < 512 {
            self.buf.push(line.to_string());
        }
    }

    pub(crate) fn drain(&mut self, folded_count: &mut usize) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let n = self.buf.len();
        if n <= 3 {
            return std::mem::take(&mut self.buf);
        }
        let first = self.buf[0].clone();
        let last = self.buf[n - 1].clone();
        self.buf.clear();
        let hidden = n - 2;
        *folded_count += hidden;
        vec![first, format!("      ... [{hidden} internal runner frames folded]"), last]
    }
}

pub(crate) fn is_internal_runner_frame(line: &str, kind: RunnerKind) -> bool {
    let t = line.trim_start();
    match kind {
        RunnerKind::CargoTest | RunnerKind::CargoNextest | RunnerKind::CargoCheck => {
            t.starts_with("at /rustc/")
                || t.contains("std::panicking::")
                || t.contains("core::panicking::")
                || t.contains("std::sys::backtrace::")
                || t.contains("test::__rust_begin_short_backtrace")
                || t.contains("test::run_test")
                || t.contains("core::ops::function::FnOnce::call_once")
                || t.contains("std::rt::lang_start")
        }
        RunnerKind::Pytest | RunnerKind::Unittest | RunnerKind::PythonCheck => {
            (t.starts_with("File \"") || t.contains("site-packages/"))
                && (t.contains("/_pytest/")
                    || t.contains("\\_pytest\\")
                    || t.contains("/pluggy/")
                    || t.contains("\\pluggy\\")
                    || t.contains("importlib._bootstrap"))
        }
        RunnerKind::Vitest | RunnerKind::Jest | RunnerKind::JsCheck => {
            (t.starts_with("at ") || t.starts_with("❯ "))
                && (t.contains("node_modules/vitest/")
                    || t.contains("node_modules/@vitest/")
                    || t.contains("node_modules/jest-circus/")
                    || t.contains("node_modules/jest-runner/")
                    || t.contains("node:internal/"))
        }
        RunnerKind::GoTest | RunnerKind::GoCheck => {
            t.starts_with("testing.tRunner(") || t.starts_with("runtime.goexit(")
        }
        RunnerKind::Generic => false,
    }
}

pub(crate) trait LanguageParser {
    fn feed_line(&mut self, is_stderr: bool, line: &str, acc: &mut DistillAccumulator);
    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator);
}

struct GenericParser;

impl LanguageParser for GenericParser {
    fn feed_line(&mut self, _is_stderr: bool, line: &str, acc: &mut DistillAccumulator) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        acc.note_non_passing_tail(line);
        acc.push_generic_line(line);
        if trimmed.contains("Warning:") || trimmed.starts_with("warning:") {
            acc.warnings.add(trimmed);
        }
    }

    fn finish(&mut self, exit_code: i32, acc: &mut DistillAccumulator) {
        if exit_code != 0 && acc.diag_lines.is_empty() {
            for l in std::mem::take(&mut acc.passthrough_head) {
                acc.push_diag(&l);
            }
            if acc.passthrough_omitted > 0 {
                acc.push_diag(&format!(
                    "... [{} intermediate lines omitted; see raw log]",
                    acc.passthrough_omitted
                ));
                acc.folded_lines += acc.passthrough_omitted;
            }
            for l in std::mem::take(&mut acc.passthrough_tail) {
                acc.push_diag(&l);
            }
        }
    }
}

struct SpilloverLog {
    run_id: String,
    final_path: PathBuf,
    tmp_path: PathBuf,
    writer: Option<BufWriter<File>>,
    written: usize,
}

impl SpilloverLog {
    fn open() -> Option<Self> {
        let dir = runs_dir()?;
        create_private_dir_all(&dir).ok()?;
        let run_id = next_run_id();
        let final_path = dir.join(format!("{run_id}.log"));
        let (file, tmp_path) = open_private_temp(&final_path, "raw").ok()?;
        Some(Self {
            run_id,
            final_path,
            tmp_path,
            writer: Some(BufWriter::with_capacity(64 * 1024, file)),
            written: 0,
        })
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if self.written >= MAX_SINGLE_RAW_LOG_BYTES {
            return;
        }
        let allow = (MAX_SINGLE_RAW_LOG_BYTES - self.written).min(bytes.len());
        if let Some(ref mut w) = self.writer
            && w.write_all(&bytes[..allow]).is_ok()
        {
            self.written += allow;
        }
    }

    fn finalize(mut self) -> Option<(String, PathBuf)> {
        if let Some(mut w) = self.writer.take() {
            let _ = w.flush();
        }
        if atomic_replace_file(&self.tmp_path, &self.final_path).is_ok() {
            if let Some(dir) = self.final_path.parent() {
                let _ = atomic_replace_latest_ptr(dir, &self.run_id);
                if (self.written >= 262_144) || (monotonic_nanos() & 0x0700) == 0 {
                    enforce_runs_ring_budget(dir);
                }
            }
            Some((self.run_id, self.final_path))
        } else {
            let _ = fs::remove_file(&self.tmp_path);
            None
        }
    }

    fn abort(mut self) {
        self.writer = None;
        let _ = fs::remove_file(&self.tmp_path);
    }
}

fn atomic_replace_latest_ptr(dir: &Path, run_id: &str) -> std::io::Result<()> {
    crate::sys::atomic_write_private(&dir.join("latest"), "ptr", run_id.as_bytes())
}

fn next_run_id() -> String {
    let epoch = now_epoch_secs();
    let pid = std::process::id() & 0xffff;
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed) & 0xff;
    let mixed = ((epoch & 0xffff_ffff) << 24) | ((pid as u64) << 8) | (seq as u64);
    format!("{mixed:012x}")
}

pub(crate) fn enforce_runs_ring_budget(dir: &Path) -> (usize, u64) {
    let Ok(lock) = open_private_rw(&dir.join(".runs.lock"), false) else { return (0, 0) };
    if lock.try_lock().is_err() {
        return (0, 0);
    }
    let now = SystemTime::now();
    let ttl_cutoff =
        now.checked_sub(Duration::from_secs(RUNS_TTL_SECS)).unwrap_or(SystemTime::UNIX_EPOCH);
    let Ok(rd) = fs::read_dir(dir) else { return (0, 0) };
    let (mut kept, mut total_bytes, mut removed, mut reclaimed) = (Vec::new(), 0u64, 0usize, 0u64);
    for ent in rd.flatten() {
        let p = ent.path();
        let fname = ent.file_name();
        let nb = fname.as_encoded_bytes();
        let is_log = nb.ends_with(b".log");
        let is_tmp = crate::sys::contains_subslice(nb, b".tmp.");
        if !is_log && !is_tmp {
            continue;
        }
        let Ok(meta) = ent.metadata() else { continue };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if mtime < ttl_cutoff
            || (is_tmp && now.duration_since(mtime).unwrap_or_default() > Duration::from_secs(300))
        {
            if fs::remove_file(&p).is_ok() {
                removed += 1;
                reclaimed += meta.len();
            }
        } else if is_log {
            total_bytes += meta.len();
            kept.push((mtime, meta.len(), p));
        }
    }
    if total_bytes > MAX_RUNS_RING_BYTES {
        kept.sort_unstable_by_key(|(mt, _, _)| *mt);
        for (_, len, p) in kept {
            if total_bytes <= MAX_RUNS_RING_BYTES {
                break;
            }
            if fs::remove_file(&p).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                removed += 1;
                reclaimed += len;
            }
        }
    }
    (removed, reclaimed)
}

pub(crate) struct DistillOutcome {
    pub exit_code: i32,
    pub failed_targets: Vec<String>,
    pub raw_bytes: u64,
    pub distilled_bytes: u64,
    pub run_id: Option<String>,
}

/// Executes `(bin, args)` with singleflight coalescing, headless orphan reaping, byte-exact raw
/// spillover logging, and streaming lossless-on-failure distillation.
pub(crate) fn run_distilled_command(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &[PathBuf],
    kind: RunnerKind,
) -> DistillOutcome {
    run_distilled_command_inner(bin, tool_label, args, cwd, seen_bins, kind, true)
}

pub(crate) fn run_distilled_command_no_sf(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &[PathBuf],
    kind: RunnerKind,
) -> DistillOutcome {
    run_distilled_command_inner(bin, tool_label, args, cwd, seen_bins, kind, false)
}

fn stdin_has_live_stream() -> bool {
    #[cfg(unix)]
    unsafe {
        if libc::isatty(libc::STDIN_FILENO) != 0 {
            return false;
        }
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(libc::STDIN_FILENO, &mut st) != 0 {
            return false;
        }
        let ft = st.st_mode & libc::S_IFMT;
        ft == libc::S_IFIFO || ft == libc::S_IFSOCK || (ft == libc::S_IFREG && st.st_size > 0)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn run_distilled_command_inner(
    bin: &Path,
    tool_label: &str,
    args: &[OsString],
    cwd: Option<&Path>,
    seen_bins: &[PathBuf],
    kind: RunnerKind,
    enable_sf: bool,
) -> DistillOutcome {
    let sf = if enable_sf && kind.is_singleflight_safe() && !stdin_has_live_stream() {
        acquire_singleflight(bin, args, cwd)
    } else {
        SingleflightAcquire::Leader(crate::guard::singleflight::SingleflightLeader::passthrough())
    };

    let sf_leader = match sf {
        SingleflightAcquire::Aborted(code) => {
            return DistillOutcome {
                exit_code: code,
                failed_targets: Vec::new(),
                raw_bytes: 0,
                distilled_bytes: 0,
                run_id: None,
            };
        }
        SingleflightAcquire::Coalesced(hit) => {
            let _ = write_stdout_patient(&hit.output);
            let len = hit.output.len() as u64;
            return DistillOutcome {
                exit_code: hit.exit_code,
                failed_targets: hit.failed_targets,
                raw_bytes: len,
                distilled_bytes: len,
                run_id: hit.run_id,
            };
        }
        SingleflightAcquire::Leader(l) => l,
    };

    let t0 = Instant::now();
    let mut spill = SpilloverLog::open();
    let mut engine = StreamDistillEngine::new(kind);
    let mut raw_bytes = 0u64;

    let sup = match run_supervised_streaming(bin, args, cwd, seen_bins, |is_stderr, chunk| {
        raw_bytes += chunk.len() as u64;
        if let Some(ref mut sp) = spill {
            sp.write_raw(chunk);
        }
        engine.feed_chunk(is_stderr, chunk);
    }) {
        Ok(r) => r,
        Err(_) => {
            if let Some(sp) = spill {
                sp.abort();
            }
            drop(sf_leader);
            direct_exec_tool(bin, args, seen_bins);
        }
    };

    if sup.reaped_orphan {
        if let Some(sp) = spill {
            sp.abort();
        }
        sf_leader.finish(sup.exit_code, &[], None, &[], true);
        return DistillOutcome {
            exit_code: sup.exit_code,
            failed_targets: Vec::new(),
            raw_bytes,
            distilled_bytes: 0,
            run_id: None,
        };
    }

    let elapsed = t0.elapsed();
    let finalized_log = spill.and_then(SpilloverLog::finalize);
    let run_id = finalized_log.as_ref().map(|(id, _)| id.clone());
    let rendered =
        engine.finish_and_format(sup.exit_code, kind.label(tool_label), elapsed, run_id.as_deref());

    let failed_targets = if sup.exit_code == 0 {
        Vec::new()
    } else {
        std::mem::take(&mut engine.acc.failed_targets)
    };

    let out_bytes = rendered.as_bytes();
    sf_leader.finish(sup.exit_code, out_bytes, run_id.as_deref(), &failed_targets, false);
    let _ = write_stdout_patient(out_bytes);

    let distilled_bytes = out_bytes.len() as u64;
    crate::stats::record_distilled_run(raw_bytes, distilled_bytes, sup.exit_code == 0);

    DistillOutcome { exit_code: sup.exit_code, failed_targets, raw_bytes, distilled_bytes, run_id }
}

/// In-memory streaming engine (also directly benchmarkable & unit-testable on synthetic 100 MiB streams!).
pub(crate) struct StreamDistillEngine {
    kind: RunnerKind,
    parser: Box<dyn LanguageParser>,
    pub(crate) acc: DistillAccumulator,
    partial_out: Vec<u8>,
    partial_err: Vec<u8>,
    line_scratch: Vec<u8>,
}

impl StreamDistillEngine {
    pub(crate) fn new(kind: RunnerKind) -> Self {
        let parser: Box<dyn LanguageParser> = match kind {
            RunnerKind::CargoTest | RunnerKind::CargoNextest | RunnerKind::CargoCheck => {
                Box::new(rust::RustParser::new(kind))
            }
            RunnerKind::Pytest | RunnerKind::Unittest | RunnerKind::PythonCheck => {
                Box::new(python::PythonParser::new(kind))
            }
            RunnerKind::Vitest | RunnerKind::Jest | RunnerKind::JsCheck => {
                Box::new(js::JsParser::new(kind))
            }
            RunnerKind::GoTest | RunnerKind::GoCheck => Box::new(go::GoParser::new(kind)),
            RunnerKind::Generic => Box::new(GenericParser),
        };
        Self {
            kind,
            parser,
            acc: DistillAccumulator::default(),
            partial_out: Vec::with_capacity(4096),
            partial_err: Vec::with_capacity(4096),
            line_scratch: Vec::with_capacity(4096),
        }
    }

    pub(crate) fn feed_chunk(&mut self, is_stderr: bool, mut chunk: &[u8]) {
        let partial = if is_stderr { &mut self.partial_err } else { &mut self.partial_out };
        if !partial.is_empty() {
            if let Some(nl) = find_newline(chunk) {
                append_bounded_partial(partial, &chunk[..nl]);
                chunk = &chunk[nl + 1..];
                let completed = std::mem::take(partial);
                self.dispatch_raw_line(is_stderr, &completed);
            } else {
                append_bounded_partial(partial, chunk);
                return;
            }
        }

        while let Some(nl) = find_newline(chunk) {
            let raw_line = &chunk[..nl];
            chunk = &chunk[nl + 1..];
            let clean = sanitize_line(raw_line, true, &mut self.line_scratch);
            let s = String::from_utf8_lossy(clean);
            self.parser.feed_line(is_stderr, &s, &mut self.acc);
        }

        if !chunk.is_empty() {
            let partial = if is_stderr { &mut self.partial_err } else { &mut self.partial_out };
            append_bounded_partial(partial, chunk);
        }
    }

    fn dispatch_raw_line(&mut self, is_stderr: bool, raw_line: &[u8]) {
        let clean = sanitize_line(raw_line, true, &mut self.line_scratch);
        let s = String::from_utf8_lossy(clean);
        self.parser.feed_line(is_stderr, &s, &mut self.acc);
    }

    pub(crate) fn finish_and_format(
        &mut self,
        exit_code: i32,
        label: &str,
        elapsed: Duration,
        run_id: Option<&str>,
    ) -> String {
        if !self.partial_out.is_empty() {
            let rem = std::mem::take(&mut self.partial_out);
            self.dispatch_raw_line(false, &rem);
        }
        if !self.partial_err.is_empty() {
            let rem = std::mem::take(&mut self.partial_err);
            self.dispatch_raw_line(true, &rem);
        }
        self.acc.flush_stack();
        self.parser.finish(exit_code, &mut self.acc);
        self.acc.flush_stack();

        let secs = elapsed.as_secs_f64();
        let mut out = String::with_capacity(self.acc.diag_bytes + 256);

        // VERDICT INVARIANT: `exit_code == 0` ALWAYS reports `PASS` (never false-FAIL on XPASS, LEAK,
        // `go build -v`, or warning-only linter runs!).
        if exit_code == 0 {
            if matches!(self.kind, RunnerKind::Generic) && !self.acc.saw_structured_summary {
                for l in &self.acc.passthrough_head {
                    out.push_str(l);
                    out.push('\n');
                }
                if self.acc.passthrough_omitted > 0 {
                    let _ = writeln!(
                        out,
                        "... [{} lines omitted; inspect full log via `ztest log {}`]",
                        self.acc.passthrough_omitted,
                        run_id.unwrap_or("latest")
                    );
                }
                for l in &self.acc.passthrough_tail {
                    out.push_str(l);
                    out.push('\n');
                }
                return out;
            }

            // Surface unique compiler/linter warnings on `cargo check` / `clippy` / linters so locations are never hidden!
            if matches!(
                self.kind,
                RunnerKind::CargoCheck
                    | RunnerKind::PythonCheck
                    | RunnerKind::JsCheck
                    | RunnerKind::GoCheck
            ) && self.acc.warnings.total_warnings > 0
            {
                for wl in self.acc.warnings.summary_lines(5) {
                    let _ = writeln!(out, "{wl}");
                }
            }

            let warn_note = if self.acc.warnings.total_warnings > 0 {
                let u = self.acc.warnings.unique_count();
                let tot = self.acc.warnings.total_warnings;
                if tot > u {
                    format!(" [deduped {tot} warnings -> {u}]")
                } else {
                    format!(" [{tot} warning{}]", if tot == 1 { "" } else { "s" })
                }
            } else {
                String::new()
            };

            if self.acc.passed > 0 || self.acc.skipped > 0 {
                if self.acc.skipped > 0 {
                    let _ = writeln!(
                        out,
                        "PASS {label}: {} passed, {} skipped in {secs:.2}s{warn_note}",
                        self.acc.passed, self.acc.skipped
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "PASS {label}: {} passed in {secs:.2}s{warn_note}",
                        self.acc.passed
                    );
                }
            } else {
                let _ = writeln!(out, "PASS {label}: all checks passed in {secs:.2}s{warn_note}");
            }
            return out;
        }

        // FAILURE PATH (`exit_code != 0`) — Zero Lost Signal Invariant!
        for l in &self.acc.diag_lines {
            out.push_str(l);
            out.push('\n');
        }

        // Always append unseen lines from `crash_tail` (stack overflows, `Caused by: SIGABRT`,
        // `--message-format=short` errors, `TestMain` logs, inline `print()` before crash) so
        // partial earlier diagnostics can NEVER hide the final fatal cause!
        for l in &self.acc.crash_tail {
            if !self.acc.diag_lines.iter().any(|d| d == l) {
                out.push_str(l);
                out.push('\n');
            }
        }

        if self.acc.warnings.total_warnings > 0 && self.acc.diag_lines.len() < 80 {
            for wl in self.acc.warnings.summary_lines(3) {
                let _ = writeln!(out, "{wl}");
            }
        }

        let _ = write!(out, "FAIL {label} (exit {exit_code}) in {secs:.2}s");
        if self.acc.passed > 0 || self.acc.failed > 0 || self.acc.skipped > 0 {
            let _ = write!(
                out,
                ": {} failed, {} passed",
                self.acc.failed.max(usize::from(!self.acc.failed_targets.is_empty())),
                self.acc.passed
            );
            if self.acc.skipped > 0 {
                let _ = write!(out, ", {} skipped", self.acc.skipped);
            }
        }
        out.push('\n');

        let total_folded = self.acc.folded_lines + self.acc.warnings.folded_duplicates();
        if let Some(id) = run_id {
            if total_folded > 0 {
                let _ = writeln!(
                    out,
                    "[ztest: {} passing lines folded | raw: ztest log {id}]",
                    format_thousands(total_folded)
                );
            } else {
                let _ = writeln!(out, "[ztest: raw: ztest log {id}]");
            }
        }
        out
    }
}

/// Appends to a partial line up to `256 KiB`; if a long `\r` spinner bar exceeds the cap, discards
/// stale frames before the last `\r` that has visible bytes after it; otherwise keeps head + tail!
fn append_bounded_partial(partial: &mut Vec<u8>, incoming: &[u8]) {
    if partial.len() + incoming.len() <= MAX_PARTIAL_LINE_BYTES {
        partial.extend_from_slice(incoming);
        return;
    }
    // Search backwards for a `\r` in `incoming` that has genuine visible text after it.
    let mut search_end = incoming.len();
    while let Some(cr_pos) = incoming[..search_end].iter().rposition(|&b| b == b'\r') {
        let after = &incoming[cr_pos + 1..];
        if crate::simd::has_visible_bytes_after_escapes(after) {
            partial.clear();
            let keep = after.len().min(MAX_PARTIAL_LINE_BYTES);
            partial.extend_from_slice(&after[after.len() - keep..]);
            return;
        }
        search_end = cr_pos;
    }
    // No rewriting `\r`: preserve 128 KiB head + truncation marker + rolling UTF-8-aligned tail!
    const HEAD_KEEP: usize = 128 * 1024;
    const MARKER: &[u8] = b" ... [long line truncated; see raw log] ... ";
    const TAIL_BUDGET: usize = MAX_PARTIAL_LINE_BYTES - HEAD_KEEP - MARKER.len();

    let already_truncated = partial.len() >= HEAD_KEEP + MARKER.len()
        && &partial[HEAD_KEEP..HEAD_KEEP + MARKER.len()] == MARKER;

    let prior_tail: Vec<u8> = if already_truncated {
        partial[HEAD_KEEP + MARKER.len()..].to_vec()
    } else if partial.len() > HEAD_KEEP {
        partial[HEAD_KEEP..].to_vec()
    } else {
        Vec::new()
    };

    let incoming_for_tail = if partial.len() < HEAD_KEEP {
        let used_for_head = (HEAD_KEEP - partial.len()).min(incoming.len());
        partial.extend_from_slice(&incoming[..used_for_head]);
        &incoming[used_for_head..]
    } else {
        partial.truncate(HEAD_KEEP);
        incoming
    };

    let mut combined_tail = Vec::with_capacity(
        prior_tail.len().min(TAIL_BUDGET) + incoming_for_tail.len().min(TAIL_BUDGET),
    );
    if incoming_for_tail.len() >= TAIL_BUDGET {
        let mut start = incoming_for_tail.len() - TAIL_BUDGET;
        while start < incoming_for_tail.len()
            && (incoming_for_tail[start] & 0b1100_0000) == 0b1000_0000
        {
            start += 1;
        }
        combined_tail.extend_from_slice(&incoming_for_tail[start..]);
    } else {
        let keep_old = (TAIL_BUDGET - incoming_for_tail.len()).min(prior_tail.len());
        let mut old_start = prior_tail.len() - keep_old;
        while old_start < prior_tail.len() && (prior_tail[old_start] & 0b1100_0000) == 0b1000_0000 {
            old_start += 1;
        }
        combined_tail.extend_from_slice(&prior_tail[old_start..]);
        combined_tail.extend_from_slice(incoming_for_tail);
    }

    partial.extend_from_slice(MARKER);
    partial.extend_from_slice(&combined_tail);
}

pub(crate) fn format_thousands(mut n: usize) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let mut groups = Vec::new();
    while n >= 1_000 {
        groups.push(format!("{:03}", n % 1_000));
        n /= 1_000;
    }
    groups.push(n.to_string());
    groups.reverse();
    groups.join(",")
}
