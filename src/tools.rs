//! Operational subcommands: `ztest log`, `ztest --verify`, `ztest --cache`, `ztest --doctor`,
//! `ztest --bench [DIR]`, and `ztest --completions`.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    cache::{WorkspaceIdentity, clear_all_caches, enforce_runs_gc_bridge, inspect_cache},
    cli::{LineSpec, RunnerKind, detect_runner, prepare_distilled_args},
    distill::{StreamDistillEngine, format_thousands, run_distilled_command_no_sf},
    simd::sanitize_line,
    stats::json_escape,
    sys::{cache_v1_dir_ref, runs_dir_ref, write_fixed_1dp, write_fixed_2dp},
    wrapper::{DEFAULT_WRAPPER_TOOLS, is_stock_binary_meta, resolve_real_tool},
};

#[cold]
pub(crate) fn run_log_viewer(
    selector: Option<&str>,
    grep: Option<&str>,
    lines: Option<LineSpec>,
    path_only: bool,
) -> i32 {
    let Some(dir) = runs_dir_ref() else {
        eprintln!("ztest log: cache directory unavailable");
        return 1;
    };
    let path = match resolve_run_log_path(dir, selector) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("ztest log: {msg}");
            return 1;
        }
    };
    if path_only {
        let _ = writeln!(io::stdout().lock(), "{}", path.display());
        return 0;
    }
    let Ok(file) = File::open(&path) else {
        eprintln!("ztest log: failed to read `{}`", path.display());
        return 1;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut out = io::stdout().lock();
    let mut raw_buf = Vec::with_capacity(1024);

    if let Some(LineSpec::Tail(n)) = lines {
        let mut ring: VecDeque<String> = VecDeque::with_capacity(n.min(4096));
        while reader.read_until(b'\n', &mut raw_buf).unwrap_or(0) > 0 {
            let trimmed = raw_buf
                .strip_suffix(b"\r\n")
                .or_else(|| raw_buf.strip_suffix(b"\n"))
                .unwrap_or(&raw_buf);
            let line = String::from_utf8_lossy(trimmed);
            if grep.is_none_or(|pat| line.contains(pat)) && n > 0 {
                if ring.len() == n {
                    let mut slot = ring.pop_front().unwrap();
                    slot.clear();
                    slot.push_str(&line);
                    ring.push_back(slot);
                } else {
                    ring.push_back(line.into_owned());
                }
            }
            raw_buf.clear();
        }
        for l in ring {
            if writeln!(out, "{l}").is_err() {
                break;
            }
        }
        return 0;
    }

    let mut match_idx = 0usize;
    while reader.read_until(b'\n', &mut raw_buf).unwrap_or(0) > 0 {
        let trimmed = raw_buf
            .strip_suffix(b"\r\n")
            .or_else(|| raw_buf.strip_suffix(b"\n"))
            .unwrap_or(&raw_buf);
        let line = String::from_utf8_lossy(trimmed);
        if grep.is_none_or(|pat| line.contains(pat)) {
            match_idx += 1;
            let in_range = match lines {
                Some(LineSpec::Range(s, e)) => match_idx >= s && match_idx <= e,
                _ => true,
            };
            if in_range && writeln!(out, "{line}").is_err() {
                break;
            }
            if matches!(lines, Some(LineSpec::Range(_, e)) if match_idx >= e) {
                break;
            }
        }
        raw_buf.clear();
    }
    0
}

fn is_safe_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn read_validated_ptr(ptr: &Path, label: &str) -> Result<String, String> {
    let raw = fs::read_to_string(ptr).map_err(|_| format!("unreadable `{label}` pointer"))?;
    let id = raw.trim_ascii();
    if !is_safe_run_id(id) {
        return Err(format!("refusing unsafe run id in `{label}`: `{id}`"));
    }
    Ok(id.to_string())
}

fn resolve_run_log_path(dir: &Path, selector: Option<&str>) -> Result<PathBuf, String> {
    let sel = selector.unwrap_or("latest");
    if sel == "latest" {
        let global_ptr = dir.join("latest");
        let global_id = global_ptr
            .exists()
            .then(|| read_validated_ptr(&global_ptr, "runs/latest"))
            .transpose()?;
        if let Some(ws) = WorkspaceIdentity::resolve(None) {
            let wt_ptr = dir.join(format!("latest.{}", ws.worktree_id));
            if wt_ptr.exists() {
                let id = read_validated_ptr(&wt_ptr, "worktree latest")?;
                let p = dir.join(format!("{id}.log"));
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
        if let Some(id) = global_id {
            let p = dir.join(format!("{id}.log"));
            return if p.is_file() {
                Ok(p)
            } else {
                Err(format!("raw log `{}` no longer exists", p.display()))
            };
        }
        let rd = fs::read_dir(dir).map_err(|_| format!("no raw logs in {}", dir.display()))?;
        return rd
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("log"))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .map(|e| e.path())
            .ok_or_else(|| format!("no raw logs found in {}", dir.display()));
    }
    if !is_safe_run_id(sel) {
        return Err(format!("invalid run selector `{sel}`"));
    }
    let exact = dir.join(format!("{sel}.log"));
    if exact.is_file() {
        return Ok(exact);
    }
    let rd = fs::read_dir(dir).map_err(|_| format!("no raw logs in {}", dir.display()))?;
    rd.flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| stem.starts_with(sel))
                && p.extension().and_then(|x| x.to_str()) == Some("log")
        })
        .ok_or_else(|| format!("no raw log matching `{sel}` in {}", dir.display()))
}

#[cold]
pub(crate) fn run_verify_audit(cmd_and_args: &[OsString]) -> i32 {
    if cmd_and_args.len() == 1 {
        let single = cmd_and_args[0].to_string_lossy();
        if matches!(single.as_ref(), "--all" | "all") {
            let Some(dir) = runs_dir_ref() else {
                eprintln!("ztest --verify: runs directory unavailable");
                return 1;
            };
            let mut logs: Vec<PathBuf> = fs::read_dir(dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("log") && p.is_file())
                .collect();
            logs.sort();
            let (mut ok_cnt, mut fail_cnt, mut raw_sum, mut dist_sum, mut crit_sum) =
                (0usize, 0usize, 0usize, 0usize, 0usize);
            for path in &logs {
                let Ok(raw_bytes) = fs::read(path) else {
                    eprintln!("FAIL ztest --verify {}: unreadable log", path.display());
                    fail_cnt += 1;
                    continue;
                };
                let kind = infer_runner_from_raw(&raw_bytes);
                let sim_exit = infer_exit_code_from_raw(&raw_bytes);
                match audit_log_bytes(&raw_bytes, kind, sim_exit) {
                    Ok((r, d, c)) => {
                        ok_cnt += 1;
                        raw_sum += r;
                        dist_sum += d;
                        crit_sum += c;
                    }
                    Err(msg) => {
                        eprintln!("FAIL ztest --verify {}: {msg}", path.display());
                        fail_cnt += 1;
                    }
                }
            }
            if fail_cnt == 0 {
                eprintln!(
                    "ztest verify ok: {ok_cnt}/{ok_cnt} captured logs verified ({raw_sum} B raw -> {dist_sum} B distilled; {crit_sum} critical failure lines preserved)"
                );
                return 0;
            }
            eprintln!("FAIL ztest --verify: {fail_cnt}/{} logs failed verification", logs.len());
            return 1;
        }
        let candidate = Path::new(&cmd_and_args[0]);
        if (single.ends_with(".log") && candidate.is_file())
            || (resolve_real_tool(&single).is_err()
                && runs_dir_ref()
                    .and_then(|dir| resolve_run_log_path(dir, Some(&single)).ok())
                    .is_some())
        {
            let path = if candidate.is_file() {
                candidate.to_path_buf()
            } else {
                match runs_dir_ref().and_then(|dir| resolve_run_log_path(dir, Some(&single)).ok()) {
                    Some(p) => p,
                    None => {
                        eprintln!("ztest --verify: log `{single}` not found");
                        return 1;
                    }
                }
            };
            return verify_single_log_file(&path);
        }
    }

    if let Some((cmd_os, args)) = cmd_and_args.split_first() {
        let tool_name = cmd_os.to_string_lossy();
        let resolved = match resolve_real_tool(&tool_name) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                return 127;
            }
        };
        let kind = detect_runner(&tool_name, args);
        let final_args = prepare_distilled_args(&tool_name, args, kind);
        let out = run_distilled_command_no_sf(
            &resolved.path,
            &tool_name,
            &final_args,
            None,
            &resolved.next_seen,
            kind,
        );
        if let (Some(dir), Some(rid)) = (runs_dir_ref(), out.run_id.as_deref()) {
            let log_path = dir.join(format!("{rid}.log"));
            let raw_bytes = match fs::read(&log_path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("ztest verify failed: read {}: {e}", log_path.display());
                    return if out.exit_code != 0 { out.exit_code } else { 1 };
                }
            };
            if let Err(msg) = audit_log_bytes(&raw_bytes, kind, out.exit_code) {
                eprintln!("ztest verify failed: {msg}");
                return if out.exit_code != 0 { out.exit_code } else { 1 };
            }
            eprintln!(
                "ztest verify ok: exit={} raw={}B -> distilled={}B (log={})",
                out.exit_code,
                out.raw_bytes,
                out.distilled_bytes,
                log_path.display()
            );
        } else {
            eprintln!("ztest verify ok: exit={}", out.exit_code);
        }
        return out.exit_code;
    }

    let Some(dir) = runs_dir_ref() else {
        eprintln!("ztest --verify: runs directory unavailable");
        return 1;
    };
    let path = match resolve_run_log_path(dir, None) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("ztest --verify: {e}");
            return 1;
        }
    };
    verify_single_log_file(&path)
}

fn verify_single_log_file(path: &Path) -> i32 {
    let Ok(raw_bytes) = fs::read(path) else {
        eprintln!("ztest --verify: failed to read {}", path.display());
        return 1;
    };
    let kind = infer_runner_from_raw(&raw_bytes);
    let sim_exit = infer_exit_code_from_raw(&raw_bytes);
    match audit_log_bytes(&raw_bytes, kind, sim_exit) {
        Ok((raw_len, dist_len, crit_cnt)) => {
            if sim_exit == 0 {
                eprintln!(
                    "ztest verify ok: {} ({raw_len} B raw -> {dist_len} B distilled; exit=0 passing run verified)",
                    path.display()
                );
            } else {
                eprintln!(
                    "ztest verify ok: {} ({raw_len} B raw -> {dist_len} B distilled; {crit_cnt}/{crit_cnt} critical failure lines preserved)",
                    path.display()
                );
            }
            0
        }
        Err(msg) => {
            eprintln!("FAIL ztest --verify: {msg}");
            1
        }
    }
}

fn audit_log_bytes(
    raw_bytes: &[u8],
    kind: RunnerKind,
    exit_code: i32,
) -> Result<(usize, usize, usize), String> {
    let mut engine = StreamDistillEngine::new(kind);
    engine.feed_chunk(false, raw_bytes);
    let sim_exit = i32::from(exit_code != 0);
    let distilled = engine.finish_and_format(sim_exit, kind.label("verify"), Duration::ZERO, None);

    if sim_exit != 0 {
        let (mut scratch, mut critical_lines) = (Vec::with_capacity(1024), Vec::new());
        let mut saw_explicit_test_fail = false;
        for raw_line in raw_bytes.split(|&b| b == b'\n') {
            let s = String::from_utf8_lossy(sanitize_line(raw_line, true, &mut scratch));
            let t = s.trim_ascii();
            if is_explicit_test_failure_line(t) {
                saw_explicit_test_fail = true;
            }
            if is_critical_failure_signal(t, kind) {
                critical_lines.push(t.to_string());
            }
        }
        for sig in &critical_lines {
            if !distilled.contains(sig.as_str()) {
                return Err(format!("missing critical failure line: `{sig}`"));
            }
        }
        if saw_explicit_test_fail
            && distilled.lines().next_back().is_some_and(|footer| footer.contains(": 0 failed,"))
        {
            return Err(
                "distilled summary claimed `: 0 failed,` despite explicit test failure in raw log"
                    .to_string(),
            );
        }
        return Ok((raw_bytes.len(), distilled.len(), critical_lines.len()));
    }
    Ok((raw_bytes.len(), distilled.len(), 0))
}

fn infer_runner_from_raw(raw: &[u8]) -> RunnerKind {
    let head = String::from_utf8_lossy(&raw[..raw.len().min(16_384)]);
    let tail_str = if raw.len() > 16_384 {
        String::from_utf8_lossy(&raw[raw.len() - 16_384..])
    } else {
        std::borrow::Cow::Borrowed("")
    };
    let has = |pat: &str| head.contains(pat) || tail_str.contains(pat);

    if has("test session starts")
        || has("=== FAILURES ===")
        || has("=== ERRORS ===")
        || has("short test summary info")
        || has("=== warnings summary ===")
        || has("docs.pytest.org")
        || head.lines().chain(tail_str.lines()).any(|l| is_pytest_quiet_progress_line(l.trim()))
    {
        RunnerKind::Pytest
    } else if has("=== RUN ") || has("--- FAIL:") || has("ok  \t") || has("FAIL\t") {
        RunnerKind::GoTest
    } else if has("RUN  v")
        || has("Test Suites:")
        || has("Test Files ")
        || has("bun test v")
        || has("\n(pass) ")
        || has("\n(fail) ")
        || head.starts_with("(pass) ")
        || head.starts_with("(fail) ")
    {
        RunnerKind::Vitest
    } else if has("PASS [")
        || has("FAIL [")
        || has("Summary [")
        || has("--message-format=json-render-diagnostics")
    {
        RunnerKind::CargoNextest
    } else if head.lines().chain(tail_str.lines()).any(|l| {
        let lt = l.trim();
        (lt.starts_with("running ")
            && (lt.ends_with(" test") || lt.ends_with(" tests"))
            && lt["running ".len()..]
                .split_whitespace()
                .next()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
            || (lt.starts_with("Compiling ") && lt.contains(" v"))
            || lt.starts_with("test result: ")
            || lt.starts_with("error[E")
            || lt.starts_with("error: could not compile ")
    }) {
        RunnerKind::CargoTest
    } else if head.lines().chain(tail_str.lines()).any(|l| {
        let lt = l.trim();
        lt.starts_with("Checking ") && lt.contains(" v")
    }) && (has("Finished ") || has("warning:"))
    {
        RunnerKind::CargoCheck
    } else if [
        ": warning eslint(",
        ": warning typescript(",
        ": warning unicorn(",
        ": warning oxc(",
        ": error eslint(",
        ": error typescript(",
        ": error unicorn(",
        ": error oxc(",
        "Found 0 warnings and 0 errors",
    ]
    .iter()
    .any(|k| has(k))
        || (has("╭─[") && (has(".ts:") || has(".tsx:") || has(".js:") || has(".jsx:")))
    {
        RunnerKind::JsCheck
    } else if has("All checks passed!")
        || has("fixable with `--fix`")
        || (has("Found ") && (has(" remaining).") || has(" error") || has(" diagnostic")))
        || (has("--> ") && (has(".py:") || has(".pyi:")))
        || has("Success: no issues found")
        || (has(".py:")
            && !has("Traceback")
            && head.lines().any(|l| is_ruff_or_flake8_headline(l.trim())))
    {
        RunnerKind::PythonCheck
    } else {
        RunnerKind::Generic
    }
}

fn infer_exit_code_from_raw(raw: &[u8]) -> i32 {
    let mut scratch = Vec::with_capacity(1024);
    let mut tail_lines: VecDeque<String> = VecDeque::with_capacity(32);
    let mut saw_any_nonempty = false;
    let mut all_lines_are_checker_warnings = true;
    for raw_line in raw.split(|&b| b == b'\n') {
        let s = String::from_utf8_lossy(sanitize_line(raw_line, true, &mut scratch));
        let t = s.trim_ascii();
        if t.is_empty() {
            continue;
        }
        saw_any_nonempty = true;
        if !(t.contains(": warning ") || t.contains(": warning:")) || t.contains(": error") {
            all_lines_are_checker_warnings = false;
        }
        if is_critical_failure_signal(t, RunnerKind::Generic)
            || is_explicit_test_failure_line(t)
            || t.starts_with("test result: FAILED.")
            || t.starts_with("FAIL\t")
            || t == "FAIL"
            || t.starts_with("FAIL ")
            || t.starts_with("error: ")
            || t.starts_with("Traceback (most recent call last)")
        {
            return 1;
        }
        if tail_lines.len() == 32 {
            tail_lines.pop_front();
        }
        tail_lines.push_back(t.to_string());
    }
    if saw_any_nonempty && all_lines_are_checker_warnings {
        return 0;
    }
    let saw_passing_banner = tail_lines.iter().any(|t| {
        t.starts_with("test result: ok.")
            || (t.starts_with("Summary [")
                && t.contains(" passed")
                && (t.contains(" 0 failed") || !t.contains(" failed")))
            || (t.contains(" passed")
                && t.contains(" in ")
                && !t.contains(" failed")
                && !t.contains(" error"))
            || t == "PASS"
            || t.starts_with("ok  \t")
            || t.starts_with("ok \t")
            || ((t.starts_with("Tests ") || t.starts_with("Tests:"))
                && t.contains("passed")
                && !t.contains("failed"))
            || t == "0 fail"
            || t == "OK"
            || t.starts_with("OK (skipped=")
            || t == "All checks passed!"
            || t == "Success: no issues found"
            || (t.starts_with("Found ")
                && (t.ends_with(", 0 remaining).") || t.ends_with(", 0 remaining)")))
            || t == "Found 0 errors."
            || t == "Found 0 diagnostics"
            || t == "Found 0 warnings and 0 errors"
            || t.starts_with("Finished ")
            || is_pytest_quiet_pass_done_line(t)
    });
    if saw_passing_banner { 0 } else { 1 }
}

fn is_pytest_quiet_progress_line(t: &str) -> bool {
    let Some(lb) = t.rfind('[') else { return false };
    let pct = &t[lb..];
    if !pct.ends_with("%]") || pct.len() < 4 {
        return false;
    }
    let inner = pct[1..pct.len() - 2].trim();
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let before = t[..lb].trim_end();
    let dots = before
        .rsplit_once(' ')
        .filter(|(lhs, _)| lhs.ends_with(".py") || lhs.contains('/'))
        .map_or(before, |(_, d)| d);
    !dots.is_empty() && dots.bytes().all(|b| matches!(b, b'.' | b's' | b'x' | b'X' | b'F' | b'E'))
}

fn is_pytest_quiet_pass_done_line(t: &str) -> bool {
    t.ends_with("[100%]")
        && is_pytest_quiet_progress_line(t)
        && !t[..t.len() - 6].contains(['F', 'E'])
}

fn is_explicit_test_failure_line(t: &str) -> bool {
    t.starts_with("--- FAIL: ")
        || (t.starts_with("FAILED ") && !t.starts_with("FAILED ("))
        || t.starts_with("FAIL [")
        || (t.starts_with("test ") && t.ends_with(" ... FAILED"))
        || (t.starts_with("● ") && t != "● Console")
        || t.starts_with("(fail) ")
}

/// Matches `<path>:<line>[:<col>]: error...` or `<path>:<line>[:<col>] - error: ...` (`pyright`),
/// rejecting timestamped log prefixes like Kubernetes `klog` (`E1231 03:14:23.921917 ... error: ...`).
fn is_file_line_error_diagnostic(t: &str) -> bool {
    let bytes = t.as_bytes();
    // Handle Windows drive letter (`C:\path\file.ts:12:4: error...`)
    let search_from = if bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        3
    } else {
        0
    };
    let Some(rel_colon) = t[search_from..].find(':') else {
        return false;
    };
    let colon = search_from + rel_colon;
    let file_part = &t[..colon];
    if file_part.is_empty()
        || file_part.contains(' ')
        || file_part.contains('\t')
        || !(file_part.contains('.') || file_part.contains('/') || file_part.contains('\\'))
    {
        return false;
    }
    let after_file = &t[colon + 1..];
    let line_digits = after_file.bytes().take_while(u8::is_ascii_digit).count();
    if line_digits == 0 {
        return false;
    }
    let mut rest = &after_file[line_digits..];
    if let Some(after_col_colon) = rest.strip_prefix(':') {
        let col_digits = after_col_colon.bytes().take_while(u8::is_ascii_digit).count();
        if col_digits > 0 {
            rest = &after_col_colon[col_digits..];
        }
    }
    rest.starts_with(": error ")
        || rest.starts_with(": error:")
        || rest.starts_with(": error[")
        || rest.starts_with(" - error: ")
}

fn is_folded_cargo_wrapper_error(t: &str) -> bool {
    t.starts_with("error: could not compile ")
        || t.starts_with("error: test failed, to rerun pass ")
        || t == "error: test run failed"
        || t.starts_with("error: command `")
        || t.starts_with("error: build failed")
}

fn is_ruff_or_flake8_headline(t: &str) -> bool {
    // 1. Full Ruff (`>= 0.8`) rule headline: `<CODE> [*] <Msg>` or `<CODE> <Msg>` (`^[A-Z]{1,6}[0-9]{3,4} `)
    let check_code = |s: &str| -> bool {
        let up = s.bytes().take_while(u8::is_ascii_uppercase).count();
        if !(1..=6).contains(&up) {
            return false;
        }
        let dig = s[up..].bytes().take_while(u8::is_ascii_digit).count();
        if !(3..=4).contains(&dig) {
            return false;
        }
        let Some(after) = s[up + dig..].strip_prefix(' ') else {
            return false;
        };
        let (msg, is_autofix) = match after.strip_prefix("[*] ") {
            Some(rest) => (rest, true),
            None => (after, false),
        };
        is_ruff_rule_message_start(msg, is_autofix)
    };
    if check_code(t) || t.starts_with("invalid-syntax:") {
        return true;
    }
    // 2. Concise Ruff / Flake8 line: `<path>.py:<line>:<col>: <CODE> <Msg>`
    if (t.contains(".py:") || t.contains(".pyi:"))
        && let Some((_, rhs)) = t.split_once(": ")
        && check_code(rhs.trim_start())
    {
        return true;
    }
    false
}

fn is_python_exception_headline(t: &str) -> bool {
    const PY_EXCS: &[&str] = &[
        "AssertionError:",
        "TypeError:",
        "ValueError:",
        "KeyError:",
        "AttributeError:",
        "ImportError:",
        "ModuleNotFoundError:",
        "RuntimeError:",
        "NameError:",
        "SyntaxError:",
        "IndentationError:",
        "ZeroDivisionError:",
        "FileNotFoundError:",
        "OSError:",
        "IndexError:",
    ];
    PY_EXCS.iter().any(|p| t.starts_with(p))
}

fn is_critical_failure_signal(t: &str, kind: RunnerKind) -> bool {
    !t.is_empty()
        && t.len() <= 8_192
        && ((t.starts_with("error[") && t.contains("]:"))
            || (t.starts_with("error: ") && !is_folded_cargo_wrapper_error(t))
            || (t.starts_with("thread '") && t.contains(" panicked at "))
            || (t.starts_with("---- ") && t.ends_with(" stdout ----"))
            || (t.starts_with("E   ") && t.len() > 5)
            || (t.starts_with("FAILED ") && !t.starts_with("FAILED ("))
            || t.starts_with("ERROR tests/")
            || t.starts_with("ERROR collecting ")
            || (t.starts_with("ERROR ") && (t.contains("::") || t.contains(".py")))
            || t.starts_with("--- FAIL: ")
            || t.starts_with("panic: ")
            || t.starts_with("fatal error: ")
            || t.starts_with("WARNING: DATA RACE")
            || (t.starts_with("● ") && t != "● Console")
            || is_python_exception_headline(t)
            || (matches!(kind, RunnerKind::PythonCheck | RunnerKind::Generic)
                && is_ruff_or_flake8_headline(t))
            || t.starts_with("× ")
            || t.starts_with("✖ ")
            || t.contains("error TS")
            || is_file_line_error_diagnostic(t)
            || t.starts_with("(fail) "))
}

pub(crate) fn is_ruff_rule_message_start(msg: &str, is_autofix: bool) -> bool {
    if is_autofix {
        return msg.as_bytes().first().is_some_and(u8::is_ascii_graphic);
    }
    msg.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_uppercase() || matches!(b, b'`' | b'\'' | b'"'))
        || msg.starts_with("f-string ")
        || msg.starts_with("t-string ")
        || msg.starts_with("try-except")
        || msg.starts_with("printf-style ")
        || msg.starts_with("1 blank line ")
}

#[inline]
pub(crate) fn is_critical_failure_line_for_elision(t: &str) -> bool {
    is_critical_failure_signal(t, RunnerKind::Generic)
}

#[cold]
pub(crate) fn run_cache_command(gc: bool, clear: bool, json: bool) -> i32 {
    let mut stdout = io::stdout().lock();
    if clear {
        let (files, bytes) = clear_all_caches();
        if json {
            let _ = writeln!(stdout, "{{\"cleared_files\":{files},\"reclaimed_bytes\":{bytes}}}");
        } else {
            let _ = writeln!(
                stdout,
                "cleared {files} cache/log files ({} B reclaimed)",
                format_thousands(bytes)
            );
        }
        return 0;
    }
    if gc {
        let (removed, bytes) = enforce_runs_gc_bridge();
        if json {
            let _ =
                writeln!(stdout, "{{\"gc_removed_files\":{removed},\"reclaimed_bytes\":{bytes}}}");
        } else {
            let _ = writeln!(
                stdout,
                "gc swept {removed} expired log/temp files ({} B reclaimed)",
                format_thousands(bytes)
            );
        }
        return 0;
    }
    let Some(s) = inspect_cache() else {
        eprintln!("ztest --cache: cache directory unavailable");
        return 1;
    };
    if json {
        let _ = writeln!(
            stdout,
            "{{\"root\":\"{}\",\"index_files\":{},\"check_files\":{},\"cofail_files\":{},\"state_files\":{},\"run_logs\":{},\"total_bytes\":{}}}",
            json_escape(&s.root.to_string_lossy()),
            s.index_files,
            s.check_files,
            s.cofail_files,
            s.state_files,
            s.run_logs,
            s.total_bytes
        );
    } else {
        let mut mib = String::with_capacity(12);
        write_fixed_2dp(&mut mib, ((s.total_bytes as u128) * 100 / (1024 * 1024)) as u64);
        let _ = writeln!(
            stdout,
            "ZenTest Cache ({}):\n  Shared cross-worktree: {} import idx, {} check stamps, {} co-failure matrices\n  Per-worktree & logs:   {} worktree state files, {} raw spillover logs\n  Total disk usage:      {mib} MiB",
            s.root.display(),
            s.index_files,
            s.check_files,
            s.cofail_files,
            s.state_files,
            s.run_logs
        );
    }
    0
}

#[cold]
pub(crate) fn run_doctor(json: bool) -> i32 {
    let probes = [
        "cargo",
        "cargo-nextest",
        "uv",
        "uvx",
        "pytest",
        "ruff",
        "ty",
        "vitest",
        "jest",
        "oxlint",
        "tsc",
        "go",
        "sqruff",
        "git",
    ];
    let mut found = Vec::new();
    for tool in probes {
        if let Ok(res) = resolve_real_tool(tool) {
            let stock = is_stock_binary_meta(&res.path, &res.meta);
            found.push((tool, res.path, stock));
        }
    }
    let ws = WorkspaceIdentity::resolve(None);
    let cache_dir = cache_v1_dir_ref();
    let cache_ok = cache_dir.is_some();
    let auto_upd = crate::update::autoupdate_enabled();
    let simd_backend = active_simd_label();
    let mut stdout = io::stdout().lock();

    if json {
        let tools_json: Vec<String> = found
            .iter()
            .map(|(n, p, stock)| {
                format!(
                    "{{\"tool\":\"{n}\",\"path\":\"{}\",\"stock_binary\":{stock}}}",
                    json_escape(&p.to_string_lossy())
                )
            })
            .collect();
        let _ = writeln!(
            stdout,
            "{{\"version\":\"{}\",\"os\":\"{}\",\"arch\":\"{}\",\"simd\":\"{simd_backend}\",\"autoupdate\":{auto_upd},\"cache_ok\":{cache_ok},\"is_git\":{},\"worktree_id\":\"{}\",\"common_id\":\"{}\",\"tools\":[{}]}}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            ws.as_ref().is_some_and(|w| w.is_git),
            ws.as_ref().map_or("", |w| w.worktree_id.as_str()),
            ws.as_ref().map_or("", |w| w.common_id.as_str()),
            tools_json.join(",")
        );
    } else {
        let _ = writeln!(
            stdout,
            "ztest {} doctor ({}/{}, {simd_backend}):",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        if let Some(w) = ws {
            let _ = writeln!(
                stdout,
                "  Workspace:   {} (git={}, wt={}, shared={})",
                w.worktree_root.display(),
                w.is_git,
                &w.worktree_id[..8],
                &w.common_id[..8]
            );
        }
        let _ = writeln!(
            stdout,
            "  Cache root:  {}",
            cache_dir.map_or_else(String::new, |p| p.display().to_string())
        );
        let _ = writeln!(stdout, "  Auto-update: {}", if auto_upd { "on" } else { "off" });
        let _ = writeln!(
            stdout,
            "  Real tools resolved outside ztest ({}/{}):",
            found.len(),
            probes.len()
        );
        for (name, path, stock) in found {
            let _ = writeln!(
                stdout,
                "    {:<15} -> {} ({})",
                name,
                path.display(),
                if stock { "native binary" } else { "script/shim" }
            );
        }
        let _ = writeln!(stdout, "  Default opt-in wrappers: {}", DEFAULT_WRAPPER_TOOLS.join(", "));
    }
    0
}

#[cold]
pub(crate) fn run_benchmark(json: bool, size_mib: usize, repo_dir: Option<&Path>) -> i32 {
    let target_bytes = size_mib * 1024 * 1024;
    let sample_block = b"\x1b[1;32m   Compiling\x1b[0m core-engine v0.4.2 (/workspace/crates/core)\r\x1b[K\x1b[1;32m   Compiling\x1b[0m api-server v0.4.2 (/workspace/crates/api)\n\
warning: unused import `std::fmt::Debug`\n  --> crates/api/src/lib.rs:14:5\n   |\n14 | use std::fmt::Debug;\n   |\n\
test auth::session::verifies_hmac_token ... \x1b[32mok\x1b[0m\n\
test cache::worktree::shares_common_index ... \x1b[32mok\x1b[0m\n\
test guard::orphan::reaps_broken_stdout_pipe ... \x1b[32mok\x1b[0m\n\
test select::graph::bfs_reverse_reachability ... \x1b[32mok\x1b[0m\n";

    let mut chunk = Vec::with_capacity(64 * 1024 + sample_block.len());
    while chunk.len() < 64 * 1024 {
        chunk.extend_from_slice(sample_block);
    }

    let mut engine = StreamDistillEngine::new(RunnerKind::CargoTest);
    let mut fed = 0usize;
    let t0 = Instant::now();
    while fed < target_bytes {
        let step = (target_bytes - fed).min(chunk.len());
        engine.feed_chunk(false, &chunk[..step]);
        fed += step;
    }
    let elapsed = t0.elapsed();
    let out = engine.finish_and_format(0, "cargo test", elapsed, None);

    let ns = elapsed.as_nanos().max(1);
    let gib_milli =
        ((fed as u128).saturating_mul(1_000_000_000_000u128) / (1_073_741_824u128 * ns)) as u64;
    let gib_centi = (gib_milli + 5) / 10;
    let ms_centi = ((ns + 5_000) / 10_000) as u64;
    let ms_deci = (ms_centi + 5) / 10;
    let self_rss_kib = current_rss_kib();

    let (mut ms_2dp, mut ms_1dp, mut gib_2dp, mut gib_3dp, mut rss_2dp) = (
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
    );
    write_fixed_2dp(&mut ms_2dp, ms_centi);
    write_fixed_1dp(&mut ms_1dp, ms_deci);
    write_fixed_2dp(&mut gib_2dp, gib_centi);
    let _ = write!(gib_3dp, "{}.{:03}", gib_milli / 1000, gib_milli % 1000);
    write_fixed_2dp(&mut rss_2dp, self_rss_kib * 100 / 1024);

    let repo_walk_us = repo_dir.map(|d| {
        let rt0 = Instant::now();
        let files = crate::select::walk_source_files_with_meta(d);
        (files.len(), rt0.elapsed().as_micros() as u64)
    });

    let mut stdout = io::stdout().lock();
    if json {
        let extra = repo_walk_us.map_or_else(String::new, |(fc, wu)| {
            format!(",\"repo_files\":{fc},\"repo_walk_us\":{wu}")
        });
        let _ = writeln!(
            stdout,
            "{{\"input_bytes\":{fed},\"output_bytes\":{},\"elapsed_ms\":{ms_2dp},\"throughput_gib_s\":{gib_3dp},\"passed_tests\":{},\"rss_kib\":{self_rss_kib},\"os\":\"{}\",\"arch\":\"{}\",\"simd\":\"{}\"{extra}}}",
            out.len(),
            engine.acc.passed,
            std::env::consts::OS,
            std::env::consts::ARCH,
            active_simd_label()
        );
    } else {
        let _ = writeln!(
            stdout,
            "ztest --bench ({size_mib} MiB noisy ANSI build+test stream, {}):\n  Throughput:  {gib_2dp} GiB/s ({ms_1dp} ms for {} B -> {} B)\n  Self RSS:    {rss_2dp} MiB | Tests parsed: {}",
            active_simd_label(),
            format_thousands(fed as u64),
            out.len(),
            format_thousands(engine.acc.passed as u64)
        );
        if let Some((fc, walk_us)) = repo_walk_us {
            let mut walk_ms = String::with_capacity(12);
            write_fixed_2dp(&mut walk_ms, (walk_us + 5) / 10);
            let _ = writeln!(stdout, "  Repo walk:   {fc} source files scanned in {walk_ms} ms");
        }
        let _ = write!(stdout, "  Distilled:   {out}");
    }
    0
}

fn active_simd_label() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
        {
            "x86_64-avx512bw"
        } else if std::arch::is_x86_feature_detected!("avx2") {
            "x86_64-avx2"
        } else {
            "x86_64-sse2"
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64-neon"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "portable-swar64"
    }
}

pub(crate) fn current_rss_kib() -> u64 {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("VmRSS:"))
                    .and_then(|r| r.split_ascii_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .unwrap_or(0)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) == 0 && ru.ru_maxrss > 0 {
            if cfg!(any(target_os = "macos", target_os = "ios")) {
                (ru.ru_maxrss as u64) / 1024
            } else {
                ru.ru_maxrss as u64
            }
        } else {
            0
        }
    }
    #[cfg(windows)]
    unsafe {
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                proc: *mut core::ffi::c_void,
                pmc: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut pmc: ProcessMemoryCounters = std::mem::zeroed();
        pmc.cb = core::mem::size_of::<ProcessMemoryCounters>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            (pmc.working_set_size as u64) / 1024
        } else {
            0
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        windows
    )))]
    {
        0
    }
}

const COMP_SUBS: &[&str] = &[
    "quick",
    "test",
    "failed",
    "check",
    "run",
    "update",
    "auto-update",
    "log",
    "--verify",
    "--stats",
    "--cache",
    "--audit-agents",
    "--agents",
    "install-wrappers",
    "uninstall-wrappers",
    "--doctor",
    "--bench",
    "--completions",
];

#[cold]
pub(crate) fn print_completions(shell: &str) -> i32 {
    let mut stdout = io::stdout().lock();
    let joined = COMP_SUBS.join(" ");
    match shell {
        "bash" => {
            let _ = writeln!(stdout, "complete -W '{joined} --help --version' ztest");
            0
        }
        "zsh" => {
            let _ = writeln!(
                stdout,
                "#compdef ztest\n_ztest() {{ compadd {joined} --help --version }}\ncompdef _ztest ztest"
            );
            0
        }
        "fish" => {
            for sub in COMP_SUBS {
                let _ = writeln!(stdout, "complete -c ztest -f -a '{sub}'");
            }
            let _ = writeln!(stdout, "complete -c ztest -f -s h -l help");
            let _ = writeln!(stdout, "complete -c ztest -f -s V -l version");
            0
        }
        "powershell" | "pwsh" => {
            let quoted: Vec<String> = COMP_SUBS
                .iter()
                .chain(["--help", "--version"].iter())
                .map(|s| format!("'{s}'"))
                .collect();
            let _ = writeln!(
                stdout,
                "Register-ArgumentCompleter -Native -CommandName ztest,ztest.exe -ScriptBlock {{\n  param($wordToComplete)\n  @({}) | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }}\n}}",
                quoted.join(", ")
            );
            0
        }
        other => {
            eprintln!(
                "ztest: unsupported shell `{other}` (expected bash, zsh, fish, or powershell)"
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{has_machine_or_interactive_flag, should_passthrough};

    fn os_vec(xs: &[&str]) -> Vec<OsString> {
        xs.iter().map(OsString::from).collect()
    }

    #[test]
    fn round1_distill_cli_and_verify_oracle_regressions() {
        // S1-2: Parallel Go `ok` / `?` mid-flight never wipes active package B buffer.
        let go_raw = b"=== RUN   TestInB\n\
            \x20   b_test.go:10: B_CRITICAL_DIAG_BEFORE_A_FINISHES\n\
            ok  \texample.com/a\t0.010s\n\
            ?   \texample.com/empty\t[no test files]\n\
            \x20   b_test.go:12: B_CRITICAL_DIAG_AFTER_A_FINISHES\n\
            --- FAIL: TestInB (0.02s)\n\
            FAIL\n\
            FAIL\texample.com/b\t0.030s\n";
        let mut go_eng = StreamDistillEngine::new(RunnerKind::GoTest);
        go_eng.feed_chunk(false, go_raw);
        let go_out = go_eng.finish_and_format(1, "go test", Duration::ZERO, None);
        assert!(go_out.contains("B_CRITICAL_DIAG_BEFORE_A_FINISHES"), "{go_out}");
        assert!(go_out.contains("B_CRITICAL_DIAG_AFTER_A_FINISHES"), "{go_out}");
        assert!(audit_log_bytes(go_raw, RunnerKind::GoTest, 1).is_ok());

        // S1-3 + S1-7: Captured `test result: FAILED.` inside libtest stdout & multi-crate `--keep-going`.
        let rust_cap = b"test outer_ok ... ok\n\
            test a::bad ... FAILED\n\n\
            failures:\n\n\
            ---- a::bad stdout ----\n\
            running 1 test\n\
            test inner::deep ... ok\n\
            test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\
            test inner::after_banner ... ok\n\
            INNER_DIAG_ANCHOR\n\n\
            failures:\n    a::bad\n\n\
            test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let mut rs_eng = StreamDistillEngine::new(RunnerKind::CargoTest);
        rs_eng.feed_chunk(false, rust_cap);
        let rs_out = rs_eng.finish_and_format(101, "cargo test", Duration::ZERO, None);
        assert!(rs_out.contains("test inner::after_banner ... ok"), "{rs_out}");
        assert!(rs_out.contains("INNER_DIAG_ANCHOR"), "{rs_out}");
        assert_eq!((rs_eng.acc.passed, rs_eng.acc.failed), (1, 1));
        assert!(audit_log_bytes(rust_cap, RunnerKind::CargoTest, 101).is_ok());

        let multi_crate = b"error[E0425]: missing in a\n --> a/src/lib.rs:1:1\n\
            error: could not compile `crate_alpha` (lib) due to 1 previous error\n\
            error[E0308]: mismatch in b\n --> b/src/lib.rs:2:1\n\
            error: could not compile `crate_beta` (lib) due to 1 previous error\n";
        let mut mc_eng = StreamDistillEngine::new(RunnerKind::CargoCheck);
        mc_eng.feed_chunk(true, multi_crate);
        let mc_out = mc_eng.finish_and_format(101, "cargo clippy", Duration::ZERO, None);
        assert!(mc_out.contains("could not compile `crate_alpha`"), "{mc_out}");
        assert!(mc_out.contains("could not compile `crate_beta`"), "{mc_out}");
        assert_eq!(
            RunnerKind::CargoCheck.label_for_invocation("cargo", &os_vec(&["clippy"])),
            "cargo clippy"
        );
        assert_eq!(
            RunnerKind::CargoCheck.label_for_invocation("cargo", &os_vec(&["build"])),
            "cargo build"
        );

        // S1-6 + AutoExpert multi-line DeprecationWarning:
        let py_dots = b"tests/test_a.py .........F..\ntests/test_b.py ...s......\n";
        let mut py_eng = StreamDistillEngine::new(RunnerKind::Pytest);
        py_eng.feed_chunk(false, py_dots);
        let py_out = py_eng.finish_and_format(1, "pytest", Duration::ZERO, None);
        assert!(py_out.contains(": 1 failed, 20 passed, 1 skipped"), "{py_out}");

        let ut_raw = b"F..s.\n====================\nFAIL: test_bad (pkg.t.TestX)\n\
            --------------------\nAssertionError: boom\nRan 5 tests in 0.01s\nFAILED (failures=1)\n";
        let mut ut_eng = StreamDistillEngine::new(RunnerKind::Unittest);
        ut_eng.feed_chunk(true, ut_raw);
        let ut_out = ut_eng.finish_and_format(1, "unittest", Duration::ZERO, None);
        assert!(ut_out.contains(": 1 failed, 3 passed, 1 skipped"), "{ut_out}");

        let mut ut_killed = StreamDistillEngine::new(RunnerKind::Unittest);
        ut_killed.feed_chunk(true, b"F.sE.\n");
        let ut_k_out = ut_killed.finish_and_format(1, "unittest", Duration::ZERO, None);
        assert!(ut_k_out.contains(": 2 failed, 2 passed, 1 skipped"), "{ut_k_out}");

        let py_warn = b"=== test session starts ===\ntests/test_s.py .. [100%]\n\
            === warnings summary ===\ntests/test_s.py::test_lifespan\n  \
            /app/server.py:353: DeprecationWarning:\n          \
            on_event is deprecated, use lifespan dependencies instead.\n\n\
            -- Docs: https://docs.pytest.org/en/stable/how-to/capture-warnings.html\n\
            === 2 passed, 1 warning in 0.12s ===\n";
        assert_eq!(infer_runner_from_raw(py_warn), RunnerKind::Pytest);
        assert_eq!(infer_exit_code_from_raw(py_warn), 0);
        let mut pw_eng = StreamDistillEngine::new(RunnerKind::PythonCheck);
        let mut pw_pt = StreamDistillEngine::new(RunnerKind::Pytest);
        pw_pt.feed_chunk(false, py_warn);
        let _ = pw_pt.finish_and_format(0, "pytest", Duration::ZERO, None);
        let w_sum = pw_pt.acc.warnings.summary_lines(5).join("\n");
        assert!(
            w_sum.contains(
                "DeprecationWarning: on_event is deprecated, use lifespan dependencies instead."
            ),
            "{w_sum}"
        );
        let _ = &mut pw_eng;

        // F6 + `bun test`: spaces in Jest/Vitest paths & structured `bun test` distillation.
        let js_spaces = b"FAIL src/my tests/foo.test.ts (120 ms)\n  \xe2\x97\x8f suite > broken\n    AssertionError: nope\n\
            \x20\xe2\x9d\xaf src/ui tests/Card.test.tsx (2 tests | 1 failed) 14ms\n";
        let mut js_eng = StreamDistillEngine::new(RunnerKind::Jest);
        js_eng.feed_chunk(false, js_spaces);
        let _ = js_eng.finish_and_format(1, "jest", Duration::ZERO, None);
        assert_eq!(
            js_eng.acc.failed_targets,
            vec!["src/my tests/foo.test.ts", "src/ui tests/Card.test.tsx"]
        );

        let bun_raw = b"bun test v1.2.0\nsrc/my tests/api.test.ts:\n(pass) health [0.1ms]\n\
            (fail) rejects 401 [0.2ms]\nerror: expect(received).toBe(expected)\nExpected: 401\n\
            \x201 pass\n 1 fail\nRan 2 tests across 1 files. [1.00ms]\n";
        assert_eq!(detect_runner("bun", &os_vec(&["test"])), RunnerKind::Vitest);
        assert!(!should_passthrough("bun", &os_vec(&["test"]), false, false));
        assert!(should_passthrough("bun", &os_vec(&["install"]), false, false));
        let mut bun_eng = StreamDistillEngine::new(RunnerKind::Vitest);
        bun_eng.feed_chunk(false, bun_raw);
        let bun_out = bun_eng.finish_and_format(1, "bun test", Duration::ZERO, None);
        assert!(
            bun_out.contains("Expected: 401") && bun_out.contains(": 1 failed, 1 passed"),
            "{bun_out}"
        );
        assert_eq!(bun_eng.acc.failed_targets, vec!["src/my tests/api.test.ts"]);

        // S1-4 (`Generic` mid-stream failure at line 2401 of 4805):
        let mut gen_stream = String::with_capacity(200_000);
        for i in 0..2400 {
            let _ = writeln!(gen_stream, "ok {i} - passing case");
        }
        gen_stream.push_str("(fail) src/mid.test.ts > case 2400\nExpected: 401\nReceived: 200\n  at src/mid.test.ts:12:20\n");
        for i in 2401..4801 {
            let _ = writeln!(gen_stream, "ok {i} - passing case");
        }
        let mut gen_eng = StreamDistillEngine::new(RunnerKind::Generic);
        gen_eng.feed_chunk(false, gen_stream.as_bytes());
        let gen_out = gen_eng.finish_and_format(1, "custom-runner", Duration::ZERO, None);
        assert!(
            gen_out.contains("Expected: 401") && gen_out.contains("src/mid.test.ts:12:20"),
            "{gen_out}"
        );

        // S1-5 (4 MiB diag cap + 5 MB `E   noise` + assertion + 220 teardown lines):
        let mut huge = String::with_capacity(5_300_000);
        huge.push_str("=== FAILURES ===\n___ test_huge ___\n");
        let noise_line = format!("E   noise {}\n", "x".repeat(200));
        for _ in 0..24_000 {
            huge.push_str(&noise_line);
        }
        huge.push_str("E   AssertionError: REAL_ASSERT_ANCHOR_POST_4MIB\n");
        for i in 0..220 {
            let _ = writeln!(huge, "teardown cleanup step {i}");
        }
        let mut huge_eng = StreamDistillEngine::new(RunnerKind::Pytest);
        huge_eng.feed_chunk(false, huge.as_bytes());
        let huge_out = huge_eng.finish_and_format(1, "pytest", Duration::ZERO, None);
        assert!(huge_out.contains("REAL_ASSERT_ANCHOR_POST_4MIB"), "assertion lost past 4MiB cap!");

        // S2-1 & S2-2 CLI flags + S1-1 oracle checks:
        for nx_args in [
            &["nextest", "--profile", "ci", "run"][..],
            &["nextest", "--no-fail-fast", "run"],
            &["+nightly", "--locked", "--color", "always", "nextest", "-p", "mylib", "run"],
        ] {
            assert!(!should_passthrough("cargo", &os_vec(nx_args), false, false), "{nx_args:?}");
        }
        assert!(!should_passthrough(
            "cargo-nextest",
            &os_vec(&["--profile", "ci", "run"]),
            false,
            false
        ));
        assert!(!has_machine_or_interactive_flag("jest", &os_vec(&["-w", "4"])));
        assert!(has_machine_or_interactive_flag("vitest", &os_vec(&["-w"])));
        assert_eq!(
            crate::cli::detect_runner("env", &os_vec(&["CGO_ENABLED=0", "go", "test", "./..."])),
            RunnerKind::GoTest
        );
        assert_eq!(
            crate::cli::detect_runner("env", &os_vec(&["FOO=1", "uv", "run", "pytest", "-q"])),
            RunnerKind::Pytest
        );
        assert_eq!(
            crate::cli::detect_runner("uvx", &os_vec(&["--from", "ruff", "ruff", "check", "."])),
            RunnerKind::PythonCheck
        );
        assert_eq!(
            crate::cli::detect_runner("uv", &os_vec(&["tool", "run", "ty", "check"])),
            RunnerKind::PythonCheck
        );
        assert!(is_critical_failure_signal(
            "FAILED tests/test_syntax.py - SyntaxError",
            RunnerKind::Pytest
        ));
        assert!(is_critical_failure_signal(
            "ERROR tests/test_setup.py::test_db - RuntimeError",
            RunnerKind::Pytest
        ));
        assert!(is_critical_failure_signal("WARNING: DATA RACE", RunnerKind::GoTest));
        assert!(is_critical_failure_signal("● auth › rejects expired token", RunnerKind::Vitest));
        assert!(!is_critical_failure_signal("● Console", RunnerKind::Vitest));
        assert!(is_critical_failure_signal(
            "src/server/checklist-store.ts:638:73: error typescript(no-base-to-string): bad",
            RunnerKind::JsCheck
        ));
        assert!(is_critical_failure_signal(
            r"C:\repo\src\app.ts:12:4: error eslint(no-undef): bad",
            RunnerKind::JsCheck
        ));
        assert!(is_critical_failure_signal(
            "error: lifetime may not live long enough",
            RunnerKind::CargoTest
        ));
        assert!(is_critical_failure_signal("F821 Undefined name `foo`", RunnerKind::PythonCheck));
        assert!(is_critical_failure_signal(
            "I001 [*] Import block is un-sorted or un-formatted",
            RunnerKind::PythonCheck
        ));
        assert!(is_critical_failure_signal(
            "pkg/mod.py:42:9: F821 Undefined name `foo`",
            RunnerKind::PythonCheck
        ));
        assert!(is_critical_failure_signal(
            "error[unresolved-reference]: Name `foo` used when not defined",
            RunnerKind::PythonCheck
        ));
        assert!(is_critical_failure_signal("TypeError: expected str, got int", RunnerKind::Pytest));
        assert!(is_critical_failure_signal(
            "src/app.py:12:4 - error: Cannot assign str to int",
            RunnerKind::PythonCheck
        ));
        assert!(!is_critical_failure_signal(
            "E1231 03:14:23.921917 3889890 controllerserver.go:349] failed to get source volume, error: error parsing volume id",
            RunnerKind::GoTest
        ));
        assert!(!is_critical_failure_signal(
            "E1231 03:14:23.921917 3889890 controllerserver.go:349] failed to get source volume, error: error parsing volume id",
            RunnerKind::Generic
        ));
        assert!(!is_critical_failure_signal(
            "error: could not compile `zenpeek` (test \"x\") due to 1 previous error",
            RunnerKind::CargoTest
        ));
        assert!(!is_critical_failure_signal(
            "--> tests/round1_formats_and_speed.rs:68:9",
            RunnerKind::CargoTest
        ));

        // Round 5: `ruff`/`ty`/`biome` code-frame gutter folding + labeled `ty` annotation preservation
        let ruff_full = "\
I001 [*] Import block is un-sorted or un-formatted
 --> src/app.py:1:1
  |
1 | import sys, os
  | ^^^^^^^^^^^^^^
2 | x: int = \"bad\"
  |
help: Organize imports
  |
  - import sys, os
1 + import os
2 + import sys
  |
error[invalid-assignment]: Object of type `Literal[\"bad\"]` is not assignable to `int`
 --> src/app.py:2:10
  |
2 | x: int = \"bad\"
  |    ---   ^^^^^ Incompatible value of type `Literal[\"bad\"]`
  |    |
  |    Declared type
Found 2 errors.
[*] 1 fixable with `--fix`.
";
        let mut py_chk = StreamDistillEngine::new(RunnerKind::PythonCheck);
        py_chk.feed_chunk(false, ruff_full.as_bytes());
        let py_chk_out = py_chk.finish_and_format(1, "ruff", Duration::ZERO, None);
        assert!(
            py_chk_out.contains("I001 [*] Import block")
                && py_chk_out.contains("--> src/app.py:1:1")
                && py_chk_out.contains("help: Organize imports")
                && py_chk_out.contains("error[invalid-assignment]:")
                && py_chk_out.contains("Incompatible value of type")
                && py_chk_out.contains("Declared type")
                && !py_chk_out.contains("1 | import sys, os")
                && !py_chk_out.contains("1 + import os")
                && !py_chk_out.contains("fixable with `--fix`"),
            "unexpected ruff/ty distillation:\n{py_chk_out}"
        );

        // Round 5: CLI option-value skipping & query/diff passthrough flags
        assert!(!should_passthrough(
            "ruff",
            &os_vec(&["--config", "ruff.toml", "check", "src"]),
            false,
            false
        ));
        assert!(should_passthrough(
            "ruff",
            &os_vec(&["--config", "check", "format", "src"]),
            false,
            false
        ));
        assert!(!has_machine_or_interactive_flag(
            "vitest",
            &os_vec(&["-c", "vitest.config.ts", "run"])
        ));
        assert_eq!(
            crate::cli::detect_runner("bun", &os_vec(&["x", "--bun", "vitest", "run"])),
            RunnerKind::Vitest
        );
        for (tool, qargs) in [
            ("ruff", &["check", "--diff"][..]),
            ("ruff", &["check", "--show-files"]),
            ("ruff", &["check", "--statistics"]),
            ("ruff", &["rule", "F401"]),
            ("oxlint", &["--print-config"]),
            ("tsc", &["--showConfig"]),
            ("tsc", &["--listFilesOnly"]),
        ] {
            assert!(
                has_machine_or_interactive_flag(tool, &os_vec(qargs)),
                "expected query/diff passthrough for {tool} {qargs:?}"
            );
        }

        // Round 5: Nextest `( 1/38)` vs `(100/283)` target extraction + parameterized spaces
        assert_eq!(
            crate::distill::rust::extract_nextest_target_after_bracket(
                "   0.015s] ( 1/38) zentest::cache_corruption chained_shims"
            )
            .as_deref(),
            Some("chained_shims")
        );
        assert_eq!(
            crate::distill::rust::extract_nextest_target_after_bracket(
                "   2.875s] (124/283) zenfind-cli::shim round1::case(\"a b\")"
            )
            .as_deref(),
            Some("round1::case(\"a b\")")
        );

        // Round 5: Jest passing `● Console` folded while failing `● Console` preserved
        let jest_mixed_console = "\
PASS src/noisy_ok.test.ts
  ● Console
    console.log
      PASSING_NOISE_MUST_NOT_LEAK_123
FAIL src/broken.test.ts
  ● Console
    console.log
      FAILING_DIAG_CONSOLE_KEEP_999
  ● broken suite › fails
    expect(received).toBe(expected)
Tests:       1 failed, 1 passed, 2 total
";
        let mut jest_eng = StreamDistillEngine::new(RunnerKind::Jest);
        jest_eng.feed_chunk(false, jest_mixed_console.as_bytes());
        let jest_out = jest_eng.finish_and_format(1, "jest", Duration::ZERO, None);
        assert!(
            !jest_out.contains("PASSING_NOISE_MUST_NOT_LEAK_123")
                && jest_out.contains("FAILING_DIAG_CONSOLE_KEEP_999")
                && jest_out.contains("broken suite › fails"),
            "unexpected jest console distillation:\n{jest_out}"
        );
        assert!(crate::stats::stats_disabled_by_env_values(Some("0"), None));
        assert!(crate::stats::stats_disabled_by_env_values(Some("false"), None));
        assert!(!crate::stats::stats_disabled_by_env_values(Some("1"), None));
        assert!(crate::stats::stats_disabled_by_env_values(None, Some("1")));
        assert!(!crate::stats::stats_disabled_by_env_values(None, Some("0")));

        // Project hub `<HubName>/dev` + `<HubName>/main` + `<HubName>/worktrees/feat-a`
        // must all attribute to `HubName` and share cross-worktree `common_id` on every OS!
        let hub_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("hub-test-{}", std::process::id()))
            .join("CanvasHub");
        let dev_dir = hub_root.join("dev");
        let main_dir = hub_root.join("main");
        let git_dir = dev_dir.join(".git");
        let main_git_dir = main_dir.join(".git");
        let wt_git_dir = git_dir.join("worktrees").join("feat-a");
        let wt_dir = hub_root.join("worktrees").join("feat-a");
        let _ = fs::create_dir_all(&wt_git_dir);
        let _ = fs::create_dir_all(&main_git_dir);
        let _ = fs::create_dir_all(&wt_dir);
        let _ = fs::write(git_dir.join("HEAD"), "ref: refs/heads/dev\n");
        let _ = fs::write(main_git_dir.join("HEAD"), "ref: refs/heads/main\n");
        let _ = fs::write(wt_git_dir.join("HEAD"), "ref: refs/heads/feat-a\n");
        let _ = fs::write(
            git_dir.join("config"),
            "[remote \"windows-source\"]\n\turl = /mnt/backup/CanvasOld\n",
        );
        let _ = fs::write(dev_dir.join("package.json"), "{\"name\":\"grokdocker\"}\n");
        let _ = fs::write(wt_git_dir.join("commondir"), "../..\n");
        let _ = fs::write(wt_dir.join(".git"), format!("gitdir: {}\n", wt_git_dir.display()));

        let id_dev = crate::cache::resolve_project_identity_from(&dev_dir);
        let id_main = crate::cache::resolve_project_identity_from(&main_dir);
        let id_wt = crate::cache::resolve_project_identity_from(&wt_dir);
        let ws_dev = crate::cache::WorkspaceIdentity::resolve(Some(&dev_dir)).unwrap();
        let ws_wt = crate::cache::WorkspaceIdentity::resolve(Some(&wt_dir)).unwrap();
        let _ = fs::remove_dir_all(hub_root.parent().unwrap());
        assert_eq!(id_dev.as_ref().map(|(_, n)| n.as_str()), Some("CanvasHub"));
        assert_eq!(id_dev, id_wt);
        assert_eq!(id_dev, id_main);
        assert_eq!(ws_dev.common_id, ws_wt.common_id);

        // Round 7: full-path & launcher-unwrapped checker labels, warning file:line preservation,
        // overflow warning hint, concise JS error counting, and bare Go `FAIL` folding.
        let uv_ruff = os_vec(&["run", "ruff", "check"]);
        assert_eq!(RunnerKind::PythonCheck.label_for_invocation("uv", &uv_ruff), "ruff");
        let npx_ox = os_vec(&["oxlint"]);
        assert_eq!(RunnerKind::JsCheck.label_for_invocation("npx", &npx_ox), "oxlint");
        let empty_args: Vec<OsString> = Vec::new();
        assert_eq!(
            RunnerKind::PythonCheck.label_for_invocation("/opt/venv/bin/ruff", &empty_args),
            "ruff"
        );

        let mut ox_warn = StreamDistillEngine::new(RunnerKind::JsCheck);
        for i in 1..=7 {
            ox_warn.feed_chunk(
                false,
                format!("src/f{i}.mjs:{i}:5: warning eslint(no-unused-vars): Variable 'v{i}'\n")
                    .as_bytes(),
            );
        }
        let ox_warn_out = ox_warn.finish_and_format(0, "oxlint", Duration::ZERO, Some("abc123"));
        assert!(
            ox_warn_out.contains("src/f1.mjs:1:5: warning eslint(no-unused-vars): Variable 'v1'")
                && ox_warn_out.contains("[+2 more unique warnings; raw: ztest log abc123]"),
            "unexpected warning summary:\n{ox_warn_out}"
        );

        let mut ox_err = StreamDistillEngine::new(RunnerKind::JsCheck);
        ox_err.feed_chunk(
            false,
            b"bad.ts:2:7: warning eslint(no-unused-vars): unused\nbad.ts:1:1: error eslint(no-debugger): no debugger\n",
        );
        let ox_err_out = ox_err.finish_and_format(1, "oxlint", Duration::ZERO, None);
        assert!(
            ox_err_out.contains(": 1 failed, 0 passed [1 warnings folded]"),
            "unexpected concise oxlint fail summary:\n{ox_err_out}"
        );

        let mut go_eng = StreamDistillEngine::new(RunnerKind::GoTest);
        go_eng.feed_chunk(
            false,
            b"--- FAIL: TestGroup (0.00s)\n    sub_test.go:4: boom\nFAIL\nFAIL\texample.com/pkg\t0.001s\nFAIL\n",
        );
        let go_out = go_eng.finish_and_format(1, "go test", Duration::ZERO, None);
        assert!(
            go_out.contains("FAIL\texample.com/pkg\t0.001s")
                && !go_out.lines().any(|l| l == "FAIL"),
            "unexpected Go distillation:\n{go_out}"
        );
    }
}
