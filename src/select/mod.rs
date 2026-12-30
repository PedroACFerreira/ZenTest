//! Affected-test dependency selection (`ztest quick`), co-failure prioritized suite runner
//! (`ztest test`), and surgical last-failed re-runner (`ztest failed`).
//!
//! Zero `BTreeSet` bloat, cross-OS Unix+Windows junction/symlink cycle guard, zero `PathBuf`
//! allocation on warm stat-cache hits, APFS/NTFS case-insensitive import fallback, sound Cargo
//! workspace crate-name mapping, and Windows `.cmd`/`.exe`-safe argv batching.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Instant,
};

use crate::{
    cache::{
        CoFailureMatrix, GitChanges, SharedImportIndex, WorkspaceIdentity, WorktreeStatCache,
        current_git_changes, load_last_failed, now_unix_secs, save_last_failed,
    },
    cli::{
        Lang, RunnerKind, detect_runner, is_python_exe, prepare_distilled_args,
        unwrap_polyglot_launcher,
    },
    distill::{DistillOutcome, run_distilled_command, run_distilled_command_with_header},
    sys::{path_unique_id, write_fixed_1dp},
    wrapper::{ResolvedTool, resolve_real_tool},
};

struct PrimarySuite {
    lang: Lang,
    tool_name: String,
    runner_tag: String,
    kind: RunnerKind,
    base_args: Vec<OsString>,
}

const WILDCARD_FAILED_SENTINEL: &str = "*";

/// OS-safe maximum command-line byte budget per batch (`cmd.exe` = 8,191 chars,
/// Win32 `CreateProcessW` = 32,767 UTF-16 code units, POSIX = 128 KiB+).
pub(crate) fn platform_max_argv_bytes(bin: &Path) -> usize {
    #[cfg(windows)]
    {
        if let Some(ext) = bin.extension().and_then(|e| e.to_str())
            && (ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
        {
            return 7_000;
        }
        28_000
    }
    #[cfg(not(windows))]
    {
        let _ = bin;
        64 * 1024
    }
}

/// Prevents path strings starting with `-` from being parsed as CLI flags by child tools.
#[inline]
pub(crate) fn safe_rel_arg(rel: &str) -> OsString {
    if rel.starts_with('-') { OsString::from(format!("./{rel}")) } else { OsString::from(rel) }
}

/// `ztest quick [CMD ARGS...]`: runs ONLY affected tests (plus co-failure boosted targets).
pub(crate) fn run_smart_quick(explicit_cmd: &[OsString]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest quick: workspace not found");
    };
    if !explicit_cmd.is_empty() {
        return run_explicit_distilled(&ws, explicit_cmd, None);
    }
    let Some(suite) = detect_primary_suite(&ws.worktree_root) else {
        eprintln!("ztest quick: no test suite detected in {}", ws.worktree_root.display());
        return 1;
    };

    if !ws.is_git {
        return execute_suite(&ws, &suite, Vec::new(), None, &[], true, &[]);
    }

    let changed = match current_git_changes(&ws.worktree_root) {
        GitChanges::Clean => {
            if let Some(lf) = load_last_failed(&ws.worktree_id)
                && !lf.targets.is_empty()
            {
                return run_last_failed(&[]);
            }
            let elapsed_us = t0.elapsed().as_micros() as u64;
            let mut ms_str = String::with_capacity(12);
            write_fixed_1dp(&mut ms_str, (elapsed_us + 50) / 100);
            let msg = format!(
                "ztest quick: clean worktree & 0 prior failures -> 0 tests needed ({ms_str}ms)\n"
            );
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(msg.as_bytes());
            crate::stats::record_quick_selection(0);
            crate::stats::record_distilled_run(4096, msg.len() as u64, true, elapsed_us);
            return 0;
        }
        GitChanges::ForceFullSuite => {
            return execute_suite(&ws, &suite, Vec::new(), None, &[], true, &[]);
        }
        GitChanges::Changed(c) => c,
    };

    let graph = build_or_load_repo_graph(&ws, None);
    let plan = select_affected_tests(&ws, &suite, &graph, &changed);

    match plan {
        SelectionPlan::RunNothing => {
            if let Some(lf) = load_last_failed(&ws.worktree_id)
                && !lf.targets.is_empty()
            {
                return run_last_failed(&[]);
            }
            let elapsed_us = t0.elapsed().as_micros() as u64;
            let mut ms_str = String::with_capacity(12);
            write_fixed_1dp(&mut ms_str, (elapsed_us + 50) / 100);
            let msg = format!(
                "ztest quick: {} changed non-code file(s) affect 0 tests ({ms_str}ms)\n",
                changed.len()
            );
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(msg.as_bytes());
            crate::stats::record_quick_selection(0);
            crate::stats::record_distilled_run(4096, msg.len() as u64, true, elapsed_us);
            0
        }
        SelectionPlan::FullSuite => {
            execute_suite(&ws, &suite, Vec::new(), None, &changed, true, &[])
        }
        SelectionPlan::Narrowed { extra_args, skipped_count } => {
            crate::stats::record_quick_selection(skipped_count as u64);
            let scope_strs: Vec<String> =
                extra_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let note = format!("{skipped_count} unaffected skipped");
            execute_suite(&ws, &suite, extra_args, Some(&note), &changed, false, &scope_strs)
        }
    }
}

/// `ztest test [CMD ARGS...]`: runs the FULL suite with fail-fast prioritization (`last_failed`
/// -> `affected` -> `co_failure` -> rest), batched safely within OS argv limits!
pub(crate) fn run_smart_test(explicit_cmd: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest test: workspace not found");
    };
    let changed = if ws.is_git {
        match current_git_changes(&ws.worktree_root) {
            GitChanges::Changed(c) => c,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    if !explicit_cmd.is_empty() {
        return run_explicit_distilled(&ws, explicit_cmd, Some(&changed));
    }
    let Some(suite) = detect_primary_suite(&ws.worktree_root) else {
        eprintln!("ztest test: no test suite detected in {}", ws.worktree_root.display());
        return 1;
    };

    if matches!(suite.kind, RunnerKind::Pytest | RunnerKind::Vitest | RunnerKind::Jest)
        && let Some(ordered_files) = prioritize_all_test_files(&ws, &suite, &changed)
    {
        let extra: Vec<OsString> = ordered_files.into_iter().map(|p| safe_rel_arg(&p)).collect();
        return execute_suite(&ws, &suite, extra, Some("fail-fast ordered"), &changed, true, &[]);
    }

    execute_suite(&ws, &suite, Vec::new(), None, &changed, true, &[])
}

/// `ztest failed [CMD ARGS...]`: re-runs ONLY targets that failed in the previous run.
pub(crate) fn run_last_failed(explicit_cmd: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest failed: workspace not found");
    };
    let Some(lf) = load_last_failed(&ws.worktree_id) else {
        let msg = b"ztest failed: no failed tests recorded in this worktree\n";
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(msg);
        return 0;
    };
    if lf.targets.is_empty() {
        let msg = b"ztest failed: no failed tests recorded in this worktree\n";
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(msg);
        return 0;
    }

    let is_wildcard = lf.targets.iter().any(|t| t == WILDCARD_FAILED_SENTINEL);

    if !explicit_cmd.is_empty() {
        let (head, tail) = explicit_cmd.split_first().unwrap();
        let head_s = head.to_string_lossy();
        let (eff_tool, eff_tail) = unwrap_polyglot_launcher(&head_s, tail);
        let kind = detect_runner(eff_tool, eff_tail);
        let mut augmented = explicit_cmd.to_vec();
        if !is_wildcard {
            append_failed_target_args(kind, &lf.targets, &mut augmented);
        }
        return run_explicit_distilled_scoped(&ws, &augmented, None, true, &lf.targets);
    }

    if let Some(suite) = suite_for_runner_tag(&ws.worktree_root, &lf.runner_tag)
        .or_else(|| detect_primary_suite(&ws.worktree_root))
    {
        if is_wildcard || lf.runner_tag != suite.runner_tag {
            return execute_suite(
                &ws,
                &suite,
                Vec::new(),
                Some("re-running after build/collection failure"),
                &[],
                true,
                &[],
            );
        }
        if suite.kind == RunnerKind::GoTest {
            return run_chunked_go_failed(&ws, &suite, &lf.targets);
        }
        let mut extra = Vec::new();
        append_failed_target_args(suite.kind, &lf.targets, &mut extra);
        let note = format!("re-running {} failed target(s)", lf.targets.len());
        return execute_suite(&ws, &suite, extra, Some(&note), &[], false, &lf.targets);
    }

    eprintln!("ztest failed: unable to resolve test runner for worktree");
    1
}

fn run_chunked_go_failed(ws: &WorkspaceIdentity, suite: &PrimarySuite, targets: &[String]) -> i32 {
    let Ok(resolved) = resolve_real_tool(&suite.tool_name) else {
        eprintln!("ztest failed: `go` binary not found");
        return 127;
    };
    let max_bytes = platform_max_argv_bytes(&resolved.path);
    let mut batches: Vec<(String, Vec<String>)> = Vec::new();
    let mut cur = String::new();
    let mut cur_targets = Vec::new();
    for t in targets {
        let piece = format!("^{}$", regex_escape(t));
        if !cur.is_empty() && cur.len() + piece.len() + 1 > max_bytes {
            batches.push((std::mem::take(&mut cur), std::mem::take(&mut cur_targets)));
        }
        if !cur.is_empty() {
            cur.push('|');
        }
        cur.push_str(&piece);
        cur_targets.push(t.clone());
    }
    if !cur.is_empty() {
        batches.push((cur, cur_targets));
    }
    let total_batches = batches.len();
    let mut first_fail = 0i32;
    for (batch_re, batch_targets) in batches {
        let extra = vec!["./...".into(), "-run".into(), OsString::from(batch_re)];
        let rc = execute_suite(ws, suite, extra, None, &[], total_batches == 1, &batch_targets);
        if rc != 0 && first_fail == 0 {
            first_fail = rc;
        }
    }
    first_fail
}

fn suite_for_runner_tag(root: &Path, runner_tag: &str) -> Option<PrimarySuite> {
    match runner_tag {
        "pytest" if resolve_real_tool("pytest").is_ok() => Some(PrimarySuite {
            lang: Lang::Python,
            tool_name: "pytest".into(),
            runner_tag: "pytest".into(),
            kind: RunnerKind::Pytest,
            base_args: Vec::new(),
        }),
        "unittest" => resolve_python_tool().map(|py| PrimarySuite {
            lang: Lang::Python,
            tool_name: py,
            runner_tag: "unittest".into(),
            kind: RunnerKind::Unittest,
            base_args: vec!["-m".into(), "unittest".into()],
        }),
        "vitest" if resolve_real_tool("vitest").is_ok() => Some(PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "vitest".into(),
            runner_tag: "vitest".into(),
            kind: RunnerKind::Vitest,
            base_args: vec!["run".into()],
        }),
        "jest" if resolve_real_tool("jest").is_ok() => Some(PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "jest".into(),
            runner_tag: "jest".into(),
            kind: RunnerKind::Jest,
            base_args: vec!["--watchAll=false".into()],
        }),
        "go-test" if resolve_real_tool("go").is_ok() => Some(PrimarySuite {
            lang: Lang::Go,
            tool_name: "go".into(),
            runner_tag: "go-test".into(),
            kind: RunnerKind::GoTest,
            base_args: vec!["test".into()],
        }),
        "cargo-nextest"
            if root.join("Cargo.toml").is_file() && resolve_real_tool("cargo-nextest").is_ok() =>
        {
            Some(PrimarySuite {
                lang: Lang::Rust,
                tool_name: "cargo".into(),
                runner_tag: "cargo-nextest".into(),
                kind: RunnerKind::CargoNextest,
                base_args: vec!["nextest".into(), "run".into()],
            })
        }
        "cargo-test" if root.join("Cargo.toml").is_file() && resolve_real_tool("cargo").is_ok() => {
            Some(PrimarySuite {
                lang: Lang::Rust,
                tool_name: "cargo".into(),
                runner_tag: "cargo-test".into(),
                kind: RunnerKind::CargoTest,
                base_args: vec!["test".into()],
            })
        }
        _ => None,
    }
}

fn append_failed_target_args(kind: RunnerKind, targets: &[String], out: &mut Vec<OsString>) {
    match kind {
        RunnerKind::Pytest => {
            for t in targets {
                out.push(safe_rel_arg(t));
            }
        }
        RunnerKind::Unittest => {
            for t in targets {
                out.push(OsString::from(t));
            }
        }
        RunnerKind::CargoNextest => {
            let expr = targets
                .iter()
                .map(|t| format!("test(={})", t.replace(')', "\\)")))
                .collect::<Vec<_>>()
                .join(" | ");
            if !expr.is_empty() {
                out.push("-E".into());
                out.push(OsString::from(expr));
            }
        }
        RunnerKind::CargoTest => {
            if targets.len() == 1 {
                out.push(OsString::from(&targets[0]));
            }
        }
        RunnerKind::GoTest => {
            let joined = targets
                .iter()
                .map(|t| format!("^{}$", regex_escape(t)))
                .collect::<Vec<_>>()
                .join("|");
            out.push("./...".into());
            out.push("-run".into());
            out.push(OsString::from(joined));
        }
        RunnerKind::Vitest | RunnerKind::Jest => {
            let mut files = Vec::new();
            let mut names = Vec::new();
            for t in targets {
                if let Some((f, n)) = t.split_once("::") {
                    if !f.is_empty() && !files.iter().any(|x| x == f) {
                        files.push(f.to_string());
                    }
                    if !n.is_empty() {
                        names.push(regex_escape(n));
                    }
                } else if t.contains('.') || t.contains('/') {
                    if !files.iter().any(|x| x == t) {
                        files.push(t.clone());
                    }
                } else {
                    names.push(regex_escape(t));
                }
            }
            for f in files {
                out.push(safe_rel_arg(&f));
            }
            if !names.is_empty() {
                out.push("-t".into());
                out.push(OsString::from(names.join("|")));
            }
        }
        RunnerKind::CargoCheck
        | RunnerKind::PythonCheck
        | RunnerKind::JsCheck
        | RunnerKind::GoCheck
        | RunnerKind::Generic => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    extra_args: Vec<OsString>,
    header_note: Option<&str>,
    changed_files: &[String],
    full_scope: bool,
    executed_scope: &[String],
) -> i32 {
    let resolved = match resolve_real_tool(&suite.tool_name) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 127;
        }
    };
    let is_file_list =
        matches!(suite.kind, RunnerKind::Pytest | RunnerKind::Vitest | RunnerKind::Jest)
            && !extra_args.is_empty()
            && !extra_args.iter().any(|a| a == "-t");

    let max_bytes = platform_max_argv_bytes(&resolved.path);
    let total_extra_bytes: usize = extra_args.iter().map(|a| a.as_encoded_bytes().len() + 8).sum();

    if !is_file_list || total_extra_bytes <= max_bytes {
        let mut raw_args = suite.base_args.clone();
        raw_args.extend(extra_args);
        let final_args = prepare_distilled_args(&suite.tool_name, &raw_args, suite.kind);
        let out = run_distilled_command_with_header(
            &resolved.path,
            &suite.tool_name,
            &final_args,
            Some(&ws.worktree_root),
            &resolved.next_seen,
            suite.kind,
            header_note,
        );
        if !out.coalesced {
            persist_run_learnings(
                ws,
                &suite.runner_tag,
                &out,
                changed_files,
                full_scope,
                executed_scope,
            );
        } else if out.exit_code != 0
            && !out.failed_targets.is_empty()
            && load_last_failed(&ws.worktree_id).is_none_or(|lf| lf.targets.is_empty())
        {
            save_last_failed(&ws.worktree_id, &suite.runner_tag, &out.failed_targets);
        }
        return out.exit_code;
    }

    // Multi-batch execution when file list exceeds OS argv limits (`cmd.exe` 7 KiB / Win32 28 KiB / Unix 64 KiB)
    execute_batched_file_suite(
        ws,
        suite,
        &resolved,
        &extra_args,
        header_note,
        changed_files,
        max_bytes,
        full_scope,
        executed_scope,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_batched_file_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    resolved: &ResolvedTool,
    extra_args: &[OsString],
    header_note: Option<&str>,
    changed_files: &[String],
    max_bytes: usize,
    full_scope: bool,
    executed_scope: &[String],
) -> i32 {
    let mut overall_exit = 0;
    let mut all_failed_targets: Vec<String> = Vec::new();
    let mut had_unnamed_failure = false;
    let mut idx = 0usize;
    let mut first = true;

    while idx < extra_args.len() {
        let mut raw_args = suite.base_args.clone();
        let mut batch_bytes = 0usize;
        while idx < extra_args.len() {
            let added = extra_args[idx].as_encoded_bytes().len() + 8;
            if batch_bytes > 0 && batch_bytes + added > max_bytes {
                break;
            }
            raw_args.push(extra_args[idx].clone());
            batch_bytes += added;
            idx += 1;
        }
        let final_args = prepare_distilled_args(&suite.tool_name, &raw_args, suite.kind);
        let out = run_distilled_command_with_header(
            &resolved.path,
            &suite.tool_name,
            &final_args,
            Some(&ws.worktree_root),
            &resolved.next_seen,
            suite.kind,
            if first { header_note } else { None },
        );
        first = false;
        if out.exit_code != 0 {
            if overall_exit == 0 {
                overall_exit = out.exit_code;
            }
            if out.failed_targets.is_empty() {
                had_unnamed_failure = true;
            } else {
                for ft in out.failed_targets {
                    if !all_failed_targets.contains(&ft) {
                        all_failed_targets.push(ft);
                    }
                }
            }
        }
    }

    let synth = DistillOutcome {
        exit_code: overall_exit,
        failed_targets: all_failed_targets,
        raw_bytes: 0,
        distilled_bytes: 0,
        run_id: None,
        coalesced: false,
    };
    if had_unnamed_failure && synth.failed_targets.is_empty() {
        let wildcard = [WILDCARD_FAILED_SENTINEL.to_string()];
        save_last_failed(&ws.worktree_id, &suite.runner_tag, &wildcard);
    } else {
        persist_run_learnings(
            ws,
            &suite.runner_tag,
            &synth,
            changed_files,
            full_scope,
            executed_scope,
        );
    }
    overall_exit
}

fn run_explicit_distilled(
    ws: &WorkspaceIdentity,
    cmd_and_args: &[OsString],
    changed_opt: Option<&[String]>,
) -> i32 {
    run_explicit_distilled_scoped(ws, cmd_and_args, changed_opt, false, &[])
}

fn run_explicit_distilled_scoped(
    ws: &WorkspaceIdentity,
    cmd_and_args: &[OsString],
    changed_opt: Option<&[String]>,
    force_full_scope: bool,
    explicit_scope: &[String],
) -> i32 {
    let Some((head, tail)) = cmd_and_args.split_first() else {
        return 1;
    };
    let tool_name = head.to_string_lossy();
    let resolved = match resolve_real_tool(&tool_name) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 127;
        }
    };
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(&tool_name, tail);
    let kind = detect_runner(eff_tool, eff_args);
    let final_args = prepare_distilled_args(&tool_name, tail, kind);
    let out = run_distilled_command(
        &resolved.path,
        &tool_name,
        &final_args,
        None,
        &resolved.next_seen,
        kind,
    );
    let runner_tag = match kind {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Unittest => "unittest",
        RunnerKind::Vitest => "vitest",
        RunnerKind::Jest => "jest",
        RunnerKind::GoTest => "go-test",
        RunnerKind::CargoNextest => "cargo-nextest",
        RunnerKind::CargoTest => "cargo-test",
        _ => eff_tool,
    };
    if !out.coalesced {
        let full = force_full_scope || !has_narrowing_args(eff_args);
        let derived_scope: Vec<String>;
        let scope_ref: &[String] = if !explicit_scope.is_empty() || full {
            explicit_scope
        } else {
            derived_scope = eff_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            &derived_scope
        };
        persist_run_learnings(ws, runner_tag, &out, changed_opt.unwrap_or(&[]), full, scope_ref);
    }
    out.exit_code
}

fn has_narrowing_args(args: &[OsString]) -> bool {
    args.iter().any(|a| {
        let s = a.to_string_lossy();
        !matches!(
            s.as_ref(),
            "test"
                | "nextest"
                | "run"
                | "--"
                | "-q"
                | "--quiet"
                | "--tb=short"
                | "--no-header"
                | "--color=never"
                | "--no-color"
                | "--watchAll=false"
                | "./..."
        )
    })
}

fn fallback_explicit_or_err(explicit_cmd: &[OsString], err_msg: &str) -> i32 {
    if let Some((head, tail)) = explicit_cmd.split_first() {
        let tool_name = head.to_string_lossy();
        if let Ok(resolved) = resolve_real_tool(&tool_name) {
            let kind = detect_runner(&tool_name, tail);
            let final_args = prepare_distilled_args(&tool_name, tail, kind);
            return run_distilled_command(
                &resolved.path,
                &tool_name,
                &final_args,
                None,
                &resolved.next_seen,
                kind,
            )
            .exit_code;
        }
    }
    eprintln!("{err_msg}");
    1
}

pub(crate) fn persist_wrapper_run_learnings(
    tool_name: &str,
    args: &[OsString],
    kind: RunnerKind,
    out: &DistillOutcome,
) {
    if out.coalesced
        || matches!(
            kind,
            RunnerKind::CargoCheck
                | RunnerKind::PythonCheck
                | RunnerKind::JsCheck
                | RunnerKind::GoCheck
                | RunnerKind::Generic
        )
    {
        return;
    }
    let Some(ws) = WorkspaceIdentity::resolve(None) else { return };
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(tool_name, args);
    let runner_tag = match kind {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Unittest => "unittest",
        RunnerKind::Vitest => "vitest",
        RunnerKind::Jest => "jest",
        RunnerKind::GoTest => "go-test",
        RunnerKind::CargoNextest => "cargo-nextest",
        RunnerKind::CargoTest => "cargo-test",
        _ => eff_tool,
    };
    let changed = if ws.is_git && out.exit_code != 0 {
        match current_git_changes(&ws.worktree_root) {
            GitChanges::Changed(c) => c,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let full = !has_narrowing_args(eff_args);
    let derived_scope: Vec<String>;
    let scope_ref: &[String] = if full {
        &[]
    } else {
        derived_scope = eff_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        &derived_scope
    };
    persist_run_learnings(&ws, runner_tag, out, &changed, full, scope_ref);
}

fn persist_run_learnings(
    ws: &WorkspaceIdentity,
    runner_tag: &str,
    out: &DistillOutcome,
    changed_files: &[String],
    full_scope: bool,
    executed_scope: &[String],
) {
    if out.exit_code == 0 {
        if full_scope {
            save_last_failed(&ws.worktree_id, runner_tag, &[]);
        } else if let Some(prev) = load_last_failed(&ws.worktree_id)
            && prev.runner_tag == runner_tag
        {
            // Narrowed pass: clear ONLY failed targets covered by `executed_scope`, preserving
            // un-rerun failures in untouched test files!
            let remaining: Vec<String> = prev
                .targets
                .into_iter()
                .filter(|t| {
                    let t_file = t.split("::").next().unwrap_or(t.as_str());
                    !executed_scope.iter().any(|ex| {
                        let ex_norm = ex.strip_prefix("./").unwrap_or(ex.as_str());
                        ex_norm == t_file || ex_norm == t
                    })
                })
                .collect();
            save_last_failed(&ws.worktree_id, runner_tag, &remaining);
        }
        return;
    }
    if !out.failed_targets.is_empty() {
        let merged_targets = if full_scope {
            out.failed_targets.clone()
        } else if let Some(prev) = load_last_failed(&ws.worktree_id)
            && prev.runner_tag == runner_tag
        {
            let mut combined = out.failed_targets.clone();
            for old in prev.targets {
                let t_file = old.split("::").next().unwrap_or(old.as_str());
                let was_in_scope = executed_scope.iter().any(|ex| {
                    let ex_norm = ex.strip_prefix("./").unwrap_or(ex.as_str());
                    ex_norm == t_file || ex_norm == old
                });
                if old != WILDCARD_FAILED_SENTINEL && !was_in_scope && !combined.contains(&old) {
                    combined.push(old);
                }
            }
            combined
        } else {
            out.failed_targets.clone()
        };
        save_last_failed(&ws.worktree_id, runner_tag, &merged_targets);
        if !changed_files.is_empty() {
            let mut cofail = CoFailureMatrix::load(&ws.common_id);
            cofail.record_failure_event(changed_files, &out.failed_targets);
            cofail.save(&ws.common_id);
        }
    } else {
        let wildcard = [WILDCARD_FAILED_SENTINEL.to_string()];
        save_last_failed(&ws.worktree_id, runner_tag, &wildcard);
    }
}

fn resolve_python_tool() -> Option<String> {
    for cand in ["python3", "python", "py"] {
        if is_python_exe(cand) && resolve_real_tool(cand).is_ok() {
            return Some(cand.to_string());
        }
    }
    None
}

fn detect_primary_suite(root: &Path) -> Option<PrimarySuite> {
    if root.join("Cargo.toml").is_file() {
        if resolve_real_tool("cargo-nextest").is_ok() {
            return Some(PrimarySuite {
                lang: Lang::Rust,
                tool_name: "cargo".into(),
                runner_tag: "cargo-nextest".into(),
                kind: RunnerKind::CargoNextest,
                base_args: vec!["nextest".into(), "run".into()],
            });
        }
        return Some(PrimarySuite {
            lang: Lang::Rust,
            tool_name: "cargo".into(),
            runner_tag: "cargo-test".into(),
            kind: RunnerKind::CargoTest,
            base_args: vec!["test".into()],
        });
    }
    if root.join("go.mod").is_file() {
        return Some(PrimarySuite {
            lang: Lang::Go,
            tool_name: "go".into(),
            runner_tag: "go-test".into(),
            kind: RunnerKind::GoTest,
            base_args: vec!["test".into()],
        });
    }
    if root.join("pyproject.toml").is_file()
        || root.join("pytest.ini").is_file()
        || root.join("setup.py").is_file()
        || root.join("tests").is_dir()
    {
        if resolve_real_tool("pytest").is_ok() {
            return Some(PrimarySuite {
                lang: Lang::Python,
                tool_name: "pytest".into(),
                runner_tag: "pytest".into(),
                kind: RunnerKind::Pytest,
                base_args: Vec::new(),
            });
        }
        if let Some(py) = resolve_python_tool() {
            return Some(PrimarySuite {
                lang: Lang::Python,
                tool_name: py,
                runner_tag: "unittest".into(),
                kind: RunnerKind::Unittest,
                base_args: vec!["-m".into(), "unittest".into()],
            });
        }
    }
    if root.join("package.json").is_file() {
        let pkg_txt = fs::read_to_string(root.join("package.json")).unwrap_or_default();
        if (pkg_txt.contains("vitest") || root.join("vitest.config.ts").is_file())
            && resolve_real_tool("vitest").is_ok()
        {
            return Some(PrimarySuite {
                lang: Lang::JsTs,
                tool_name: "vitest".into(),
                runner_tag: "vitest".into(),
                kind: RunnerKind::Vitest,
                base_args: vec!["run".into()],
            });
        }
        if resolve_real_tool("jest").is_ok() {
            return Some(PrimarySuite {
                lang: Lang::JsTs,
                tool_name: "jest".into(),
                runner_tag: "jest".into(),
                kind: RunnerKind::Jest,
                base_args: vec!["--watchAll=false".into()],
            });
        }
    }
    None
}

// -------------------------------------------------------------------------
// Reverse-Dependency Graph + Sound Conservative Fallbacks
// -------------------------------------------------------------------------

struct RepoGraph {
    files: Vec<String>,
    reverse_deps: HashMap<String, Vec<String>>,
    cargo_packages: Vec<(String, String)>,
    cargo_excludes: Vec<String>,
}

enum SelectionPlan {
    RunNothing,
    FullSuite,
    Narrowed { extra_args: Vec<OsString>, skipped_count: usize },
}

fn build_or_load_repo_graph(
    ws: &WorkspaceIdentity,
    prewalked: Option<&[(String, fs::Metadata)]>,
) -> RepoGraph {
    let root = &ws.worktree_root;
    let mut stat_cache = WorktreeStatCache::load(&ws.worktree_id);
    let mut index = SharedImportIndex::load(&ws.common_id);
    let now_sec = now_unix_secs();

    let owned_walk;
    let walked: &[(String, fs::Metadata)] = match prewalked {
        Some(w) => w,
        None => {
            owned_walk = walk_source_files_with_meta(root);
            &owned_walk
        }
    };

    let mut file_entries: Vec<(String, Lang, Vec<String>)> = Vec::with_capacity(walked.len());
    let mut all_files_set: HashSet<String> = HashSet::with_capacity(walked.len());
    let mut py_src_roots: HashSet<String> = HashSet::new();
    py_src_roots.insert(String::new());
    py_src_roots.insert("src".to_string());

    for (rel, meta) in walked {
        let Some(lang) = detect_file_lang(rel) else { continue };
        let Some((bhash, maybe_bytes)) = stat_cache.resolve_blob_rel(rel, root, meta, now_sec)
        else {
            continue;
        };
        let imports = if let Some(cached) = index.get(bhash, lang.as_u8()) {
            cached.to_vec()
        } else {
            let bytes = match maybe_bytes {
                Some(b) => b,
                None => match fs::read(root.join(rel)) {
                    Ok(b) => b,
                    Err(_) => continue,
                },
            };
            let parsed = extract_imports_for_lang(lang, &bytes);
            index.insert(bhash, lang.as_u8(), parsed.clone());
            parsed
        };

        if lang == Lang::Python
            && rel.ends_with("/__init__.py")
            && let Some((parent, _)) = rel.rsplit_once('/')
            && let Some((grand, _)) = parent.rsplit_once('/')
            && (grand == "src" || grand.ends_with("/src"))
        {
            py_src_roots.insert(grand.to_string());
        }

        all_files_set.insert(rel.clone());
        file_entries.push((rel.clone(), lang, imports));
    }

    stat_cache.save_if_dirty(&ws.worktree_id);
    index.save_if_dirty(&ws.common_id);

    let py_roots_vec: Vec<String> = py_src_roots.into_iter().collect();

    let mut go_dir_files: HashMap<String, Vec<String>> = HashMap::new();
    for (rel, lang, _) in &file_entries {
        if *lang == Lang::Go {
            go_dir_files.entry(parent_dir_str(rel).to_string()).or_default().push(rel.to_string());
        }
    }

    let (cargo_packages, cargo_excludes) = if root.join("Cargo.toml").is_file() {
        discover_cargo_packages(root)
    } else {
        (Vec::new(), Vec::new())
    };

    // Lazy case-insensitive fallback map for macOS APFS / Windows NTFS mixed-case imports!
    let lower_file_map: OnceLock<HashMap<String, String>> = OnceLock::new();

    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::with_capacity(file_entries.len());
    let mut files = Vec::with_capacity(file_entries.len());

    for (importer, lang, raw_specs) in &file_entries {
        files.push(importer.clone());

        if *lang == Lang::Python {
            let mut pdir = parent_dir_str(importer);
            while !pdir.is_empty() {
                let init_cand = format!("{pdir}/__init__.py");
                if init_cand != *importer && all_files_set.contains(&init_cand) {
                    reverse_deps.entry(init_cand).or_default().push(importer.clone());
                }
                pdir = parent_dir_str(pdir);
            }
        }

        for spec in raw_specs {
            for target in resolve_import_spec(
                *lang,
                importer,
                spec,
                &all_files_set,
                &lower_file_map,
                &py_roots_vec,
                &go_dir_files,
                &cargo_packages,
            ) {
                reverse_deps.entry(target).or_default().push(importer.clone());
            }
        }
    }

    RepoGraph { files, reverse_deps, cargo_packages, cargo_excludes }
}

fn select_affected_tests(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    graph: &RepoGraph,
    changed: &[String],
) -> SelectionPlan {
    let root = &ws.worktree_root;
    for c in changed {
        if is_global_config_or_fixture(c) {
            return SelectionPlan::FullSuite;
        }
    }

    let mut conftest_prefixes: Vec<String> = Vec::new();
    let mut code_changed = Vec::new();
    for c in changed {
        if c.ends_with("/conftest.py") {
            let p = parent_dir_str(c);
            conftest_prefixes.push(format!("{p}/"));
            code_changed.push(c.clone());
        } else if detect_file_lang(c).is_some() || c.ends_with("Cargo.toml") {
            code_changed.push(c.clone());
        } else if !is_pure_doc_or_asset(c) {
            return SelectionPlan::FullSuite;
        }
    }
    if code_changed.is_empty() {
        return SelectionPlan::RunNothing;
    }

    match suite.lang {
        Lang::Rust => select_rust_crates(root, graph, &code_changed),
        Lang::Go => select_go_packages(root, graph, &code_changed),
        Lang::Python | Lang::JsTs => {
            let all_tests: Vec<String> =
                graph.files.iter().filter(|f| is_test_file(suite.lang, f)).cloned().collect();
            if all_tests.is_empty() {
                return SelectionPlan::FullSuite;
            }
            let reachable = bfs_reverse_reachability(graph, &code_changed);
            if reachable.contains("conftest.py") {
                return SelectionPlan::FullSuite;
            }
            for r in &reachable {
                if r.ends_with("/conftest.py") {
                    let p = parent_dir_str(r);
                    let pref = format!("{p}/");
                    if !conftest_prefixes.contains(&pref) {
                        conftest_prefixes.push(pref);
                    }
                }
            }
            let mut cofail_boost = Vec::new();
            let cofail = CoFailureMatrix::load(&ws.common_id);
            let mut affected: Vec<String> = all_tests
                .iter()
                .filter(|t| {
                    let hit = reachable.contains(*t)
                        || conftest_prefixes.iter().any(|pref| t.starts_with(pref));
                    if !hit && cofail.score_target(&code_changed, t) >= 2 {
                        cofail_boost.push((*t).clone());
                    }
                    hit
                })
                .cloned()
                .collect();
            affected.extend(cofail_boost);

            if affected.is_empty() {
                for c in &code_changed {
                    if detect_file_lang(c) == Some(suite.lang) && !root.join(c).exists() {
                        return SelectionPlan::FullSuite;
                    }
                }
                return SelectionPlan::RunNothing;
            }

            affected.sort_by(|a, b| {
                cofail
                    .score_target(&code_changed, b)
                    .cmp(&cofail.score_target(&code_changed, a))
                    .then_with(|| a.cmp(b))
            });
            affected.dedup();

            let skipped = all_tests.len().saturating_sub(affected.len());
            let extra_args = affected.into_iter().map(|p| safe_rel_arg(&p)).collect();
            SelectionPlan::Narrowed { extra_args, skipped_count: skipped }
        }
    }
}

fn prioritize_all_test_files(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    changed: &[String],
) -> Option<Vec<String>> {
    let graph = build_or_load_repo_graph(ws, None);
    let mut all_tests: Vec<String> =
        graph.files.iter().filter(|f| is_test_file(suite.lang, f)).cloned().collect();
    if all_tests.len() <= 1 {
        return None;
    }
    let last_failed_files: HashSet<String> = load_last_failed(&ws.worktree_id)
        .map(|lf| {
            lf.targets
                .into_iter()
                .filter(|t| t != WILDCARD_FAILED_SENTINEL)
                .map(|t| t.split("::").next().unwrap_or(&t).to_string())
                .collect()
        })
        .unwrap_or_default();
    let reachable =
        if changed.is_empty() { HashSet::new() } else { bfs_reverse_reachability(&graph, changed) };
    let cofail = CoFailureMatrix::load(&ws.common_id);

    if last_failed_files.is_empty() && reachable.is_empty() && cofail.edges.is_empty() {
        return None;
    }

    all_tests.sort_by(|a, b| {
        let fa = u8::from(last_failed_files.contains(a));
        let fb = u8::from(last_failed_files.contains(b));
        let ra = u8::from(reachable.contains(a));
        let rb = u8::from(reachable.contains(b));
        let ca = cofail.score_target(changed, a);
        let cb = cofail.score_target(changed, b);
        fb.cmp(&fa).then_with(|| rb.cmp(&ra)).then_with(|| cb.cmp(&ca)).then_with(|| a.cmp(b))
    });
    Some(all_tests)
}

fn bfs_reverse_reachability(graph: &RepoGraph, seeds: &[String]) -> HashSet<String> {
    let mut visited = HashSet::with_capacity(seeds.len() * 4);
    let mut queue = VecDeque::new();
    for s in seeds {
        if visited.insert(s.clone()) {
            queue.push_back(s.clone());
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(dependents) = graph.reverse_deps.get(&cur) {
            for dep in dependents {
                if visited.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
    }
    visited
}

fn select_rust_crates(root: &Path, graph: &RepoGraph, changed: &[String]) -> SelectionPlan {
    if changed.iter().any(|c| c == "Cargo.toml" || c == "Cargo.lock") {
        return SelectionPlan::FullSuite;
    }
    if graph.cargo_packages.len() <= 1 {
        let has_custom_test_targets =
            fs::read_to_string(root.join("Cargo.toml")).is_ok_and(|t| t.contains("[[test]]"));
        if !has_custom_test_targets && !changed.is_empty() {
            let reachable = bfs_reverse_reachability(graph, changed);
            let mut stems = Vec::new();
            let mut all_top_integ = true;
            for c in reachable.iter().chain(changed.iter()) {
                if let Some(rest) = c.strip_prefix("tests/")
                    && !rest.contains('/')
                    && let Some(stem) = rest.strip_suffix(".rs")
                    && !stem.is_empty()
                    && stem != "mod"
                    && root.join(c).is_file()
                {
                    stems.push(stem.to_string());
                } else {
                    all_top_integ = false;
                    break;
                }
            }
            stems.sort_unstable();
            stems.dedup();
            if all_top_integ && !stems.is_empty() {
                let total_integ = graph
                    .files
                    .iter()
                    .filter(|f| {
                        f.strip_prefix("tests/").is_some_and(|r| {
                            !r.contains('/')
                                && r.ends_with(".rs")
                                && r != "mod.rs"
                                && root.join(f).is_file()
                        })
                    })
                    .count();
                let skipped = (total_integ + 1).saturating_sub(stems.len());
                if skipped > 0 {
                    let mut extra_args = Vec::with_capacity(stems.len() * 2);
                    for s in stems {
                        extra_args.push("--test".into());
                        extra_args.push(OsString::from(s));
                    }
                    return SelectionPlan::Narrowed { extra_args, skipped_count: skipped };
                }
            }
        }
        return SelectionPlan::FullSuite;
    }
    let reachable = bfs_reverse_reachability(graph, changed);
    let mut affected_pkgs = Vec::new();
    for path in reachable.iter().chain(changed.iter()) {
        if graph.cargo_excludes.iter().any(|ex| path == ex || path.starts_with(&format!("{ex}/"))) {
            continue;
        }
        if let Some(pkg) = lookup_cargo_package(&graph.cargo_packages, path) {
            affected_pkgs.push(pkg.to_string());
        } else {
            return SelectionPlan::FullSuite;
        }
    }
    affected_pkgs.sort_unstable();
    affected_pkgs.dedup();
    if affected_pkgs.is_empty() || affected_pkgs.len() >= graph.cargo_packages.len() {
        let _ = root;
        return SelectionPlan::FullSuite;
    }
    let skipped = graph.cargo_packages.len().saturating_sub(affected_pkgs.len());
    let mut extra_args = Vec::with_capacity(affected_pkgs.len() * 2);
    for pkg in affected_pkgs {
        extra_args.push("-p".into());
        extra_args.push(OsString::from(pkg));
    }
    SelectionPlan::Narrowed { extra_args, skipped_count: skipped }
}

fn discover_cargo_packages(root: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let mut pkgs: Vec<(String, String)> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    if let Ok(root_toml) = fs::read_to_string(root.join("Cargo.toml")) {
        excludes = parse_cargo_workspace_excludes(&root_toml);
    }

    let mut stack = vec![root.to_path_buf()];
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Some(id) = path_unique_id(root) {
        visited_dirs.insert(id);
    }

    while let Some(dir) = stack.pop() {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file()
            && let Ok(rel_dir_p) = dir.strip_prefix(root)
        {
            let rel_s = rel_dir_p.to_string_lossy();
            #[cfg(windows)]
            let rel_dir = rel_s.replace('\\', "/");
            #[cfg(not(windows))]
            let rel_dir = rel_s.into_owned();
            let is_excluded =
                excludes.iter().any(|ex| rel_dir == *ex || rel_dir.starts_with(&format!("{ex}/")));
            if !is_excluded
                && let Ok(txt) = fs::read_to_string(&manifest)
                && let Some(name) = parse_cargo_pkg_name(&txt)
            {
                pkgs.push((rel_dir, name));
            }
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            if nb.starts_with(b".")
                || matches!(nb, b"target" | b"node_modules" | b"vendor" | b"dist")
            {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                stack.push(ent.path());
            } else if ft.is_symlink() {
                let p = ent.path();
                if fs::metadata(&p).is_ok_and(|m| m.is_dir())
                    && path_unique_id(&p).is_none_or(|id| visited_dirs.insert(id))
                {
                    stack.push(p);
                }
            }
        }
    }
    pkgs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    (pkgs, excludes)
}

fn lookup_cargo_package<'a>(pkgs: &'a [(String, String)], rel_path: &str) -> Option<&'a str> {
    for (dir, name) in pkgs {
        if dir.is_empty() || rel_path == dir || rel_path.starts_with(&format!("{dir}/")) {
            return Some(name.as_str());
        }
    }
    None
}

fn parse_cargo_pkg_name(toml_txt: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in toml_txt.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
            continue;
        }
        if in_pkg
            && let Some(rhs) = t.strip_prefix("name")
            && let Some((_, val)) = rhs.split_once('=')
        {
            let v = val.split('#').next().unwrap_or(val).trim().trim_matches(['"', '\'']);
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn parse_cargo_workspace_excludes(toml_txt: &str) -> Vec<String> {
    let mut in_ws = false;
    let mut buf = String::new();
    let mut collecting = false;
    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or(line).trim();
        if t.starts_with('[') {
            in_ws = t == "[workspace]";
            collecting = false;
            continue;
        }
        if !in_ws {
            continue;
        }
        if !collecting {
            if let Some(rhs) = t.strip_prefix("exclude")
                && let Some((_, val)) = rhs.split_once('=')
            {
                buf.push_str(val);
                if val.contains(']') {
                    break;
                }
                collecting = true;
            }
        } else {
            buf.push(' ');
            buf.push_str(t);
            if t.contains(']') {
                break;
            }
        }
    }
    let mut out = Vec::new();
    if let Some((_, inside)) = buf.split_once('[')
        && let Some((items, _)) = inside.split_once(']')
    {
        for part in items.split(',') {
            let clean = part.trim().trim_matches(['"', '\'']).trim_matches('/');
            if !clean.is_empty() && !clean.contains('*') {
                out.push(clean.to_string());
            }
        }
    }
    out
}

fn select_go_packages(root: &Path, graph: &RepoGraph, changed: &[String]) -> SelectionPlan {
    if changed.iter().any(|c| c == "go.mod" || c == "go.sum") {
        return SelectionPlan::FullSuite;
    }
    let mut all_go_dirs: HashSet<String> = HashSet::new();
    for f in &graph.files {
        if f.ends_with(".go") {
            all_go_dirs.insert(parent_dir_str(f).to_string());
        }
    }
    if all_go_dirs.len() <= 1 {
        return SelectionPlan::FullSuite;
    }
    let reachable = bfs_reverse_reachability(graph, changed);
    let mut affected_dirs = Vec::new();
    for f in reachable.iter().chain(changed.iter()) {
        if f.ends_with(".go") {
            affected_dirs.push(parent_dir_str(f).to_string());
        } else {
            return SelectionPlan::FullSuite;
        }
    }
    affected_dirs.sort_unstable();
    affected_dirs.dedup();
    let _ = root;
    if affected_dirs.is_empty() || affected_dirs.len() >= all_go_dirs.len() {
        return SelectionPlan::FullSuite;
    }
    let skipped = all_go_dirs.len() - affected_dirs.len();
    let extra_args = affected_dirs
        .into_iter()
        .map(|d| if d.is_empty() { OsString::from(".") } else { OsString::from(format!("./{d}")) })
        .collect();
    SelectionPlan::Narrowed { extra_args, skipped_count: skipped }
}

// -------------------------------------------------------------------------
// Lightweight Polyglot Import Scanner + Specifier Resolution
// -------------------------------------------------------------------------

pub(crate) fn detect_file_lang(rel_path: &str) -> Option<Lang> {
    let ext = rel_path.rsplit_once('.')?.1;
    match ext {
        "rs" => Some(Lang::Rust),
        "py" => Some(Lang::Python),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Some(Lang::JsTs),
        "go" => Some(Lang::Go),
        _ => None,
    }
}

fn is_test_file(lang: Lang, rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    match lang {
        Lang::Python => {
            (base.starts_with("test_") && base.ends_with(".py")) || base.ends_with("_test.py")
        }
        Lang::JsTs => {
            base.contains(".test.")
                || base.contains(".spec.")
                || rel.contains("/__tests__/")
                || rel.starts_with("__tests__/")
        }
        Lang::Go => base.ends_with("_test.go"),
        Lang::Rust => rel.starts_with("tests/") || rel.contains("/tests/"),
    }
}

fn is_global_config_or_fixture(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    rel == "conftest.py"
        || matches!(
            base,
            "pytest.ini"
                | "pyproject.toml"
                | "tox.ini"
                | "setup.cfg"
                | "package.json"
                | "tsconfig.json"
                | "vitest.config.ts"
                | "vitest.config.js"
                | "vitest.config.mts"
                | "jest.config.js"
                | "jest.config.ts"
                | "jest.config.mjs"
                | "build.rs"
                | "rust-toolchain.toml"
                | ".env"
        )
        || base.starts_with("vitest.setup.")
        || base.starts_with("jest.setup.")
        || base.starts_with("setupTests.")
        || rel.contains("/fixtures/")
        || rel.starts_with("fixtures/")
        || rel.contains("/testdata/")
        || rel.starts_with("testdata/")
}

fn is_pure_doc_or_asset(rel: &str) -> bool {
    if rel.starts_with("tests/")
        || rel.contains("/tests/")
        || rel.starts_with("test/")
        || rel.contains("/test/")
        || rel.starts_with("fixtures/")
        || rel.contains("/fixtures/")
        || rel.starts_with("testdata/")
        || rel.contains("/testdata/")
        || rel.contains("/snapshots/")
        || rel.contains("/golden/")
    {
        return false;
    }
    let base = rel.rsplit('/').next().unwrap_or(rel);
    if matches!(base, "LICENSE" | "README" | "CHANGELOG" | ".gitignore") {
        return true;
    }
    let Some((_, ext)) = base.rsplit_once('.') else { return false };
    ext.eq_ignore_ascii_case("md")
        || ext.eq_ignore_ascii_case("mdx")
        || ext.eq_ignore_ascii_case("rst")
        || ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("gif")
        || ext.eq_ignore_ascii_case("svg")
        || ext.eq_ignore_ascii_case("webp")
        || ext.eq_ignore_ascii_case("ico")
        || ext.eq_ignore_ascii_case("pdf")
}

fn extract_imports_for_lang(lang: Lang, bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    match lang {
        Lang::Python => extract_python_imports(&text, &mut out),
        Lang::JsTs => extract_jsts_imports(&text, &mut out),
        Lang::Rust => extract_rust_imports(&text, &mut out),
        Lang::Go => extract_go_imports(&text, &mut out),
    }
    out.sort_unstable();
    out.dedup();
    out
}

pub(crate) fn compute_reverse_reachable_with_files(
    ws: &WorkspaceIdentity,
    prewalked: Option<&[(String, fs::Metadata)]>,
    seeds: &[String],
) -> HashSet<String> {
    let graph = build_or_load_repo_graph(ws, prewalked);
    bfs_reverse_reachability(&graph, seeds)
}

fn extract_python_imports(text: &str, out: &mut Vec<String>) {
    let mut joined = String::new();
    let mut paren_depth = 0usize;
    for raw_line in text.lines() {
        let no_comment = raw_line.split('#').next().unwrap_or(raw_line).trim_end();
        if let Some(prefix) = no_comment.strip_suffix('\\') {
            joined.push_str(prefix);
            joined.push(' ');
            for b in prefix.bytes() {
                match b {
                    b'(' => paren_depth += 1,
                    b')' => paren_depth = paren_depth.saturating_sub(1),
                    _ => {}
                }
            }
            continue;
        }
        for b in no_comment.bytes() {
            match b {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                _ => {}
            }
        }
        joined.push_str(no_comment);
        if paren_depth > 0 {
            joined.push(' ');
            continue;
        }
        for stmt in joined.split(';') {
            parse_single_python_import_stmt(stmt.trim(), out);
        }
        joined.clear();
    }
    if !joined.is_empty() {
        for stmt in joined.split(';') {
            parse_single_python_import_stmt(stmt.trim(), out);
        }
    }
}

fn parse_single_python_import_stmt(t: &str, out: &mut Vec<String>) {
    if let Some(rest) = t.strip_prefix("from ") {
        let split_imp =
            rest.split_once(" import ").or_else(|| rest.split_once(" import(")).or_else(|| {
                // Support `from .import foo` / `from ..import bar` without whitespace after dots!
                let dots = rest.bytes().take_while(|&b| b == b'.').count();
                if dots > 0 {
                    rest[dots..]
                        .strip_prefix("import ")
                        .or_else(|| rest[dots..].strip_prefix("import("))
                        .map(|imp| (&rest[..dots], imp))
                } else {
                    None
                }
            });
        if let Some((mod_part, imp_part)) = split_imp {
            let m = mod_part.trim();
            if !m.is_empty() {
                if !m.chars().all(|c| c == '.') {
                    out.push(m.to_string());
                } else {
                    // `from . import a` also depends on package `__init__.py` (`"."` / `".."`)
                    out.push(m.to_string());
                }
                let clean_imp = imp_part.trim().trim_matches(['(', ')']);
                for item in clean_imp.split(',') {
                    let sym = item.split_whitespace().next().unwrap_or("").trim();
                    if !sym.is_empty() && sym != "*" {
                        if m.ends_with('.') {
                            out.push(format!("{m}{sym}"));
                        } else {
                            out.push(format!("{m}.{sym}"));
                        }
                    }
                }
            }
        }
    } else if let Some(rest) = t.strip_prefix("import ") {
        for part in rest.split(',') {
            let m = part.split_whitespace().next().unwrap_or("").trim();
            if !m.is_empty() {
                out.push(m.to_string());
            }
        }
    }
}

fn extract_jsts_imports(text: &str, out: &mut Vec<String>) {
    let mut pending_stmt = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        for marker in ["require(", "import("] {
            let mut rem = t;
            while let Some(idx) = rem.find(marker) {
                let after = &rem[idx + marker.len()..];
                if let Some(s) = extract_quoted_literal(after) {
                    out.push(s);
                }
                rem = after;
            }
        }

        if !pending_stmt.is_empty() {
            pending_stmt.push(' ');
            pending_stmt.push_str(t);
            if let Some((_, rhs)) = pending_stmt.split_once(" from ")
                && let Some(s) = extract_quoted_literal(rhs)
            {
                out.push(s);
                pending_stmt.clear();
            } else if pending_stmt.len() > 2048 || t.ends_with(';') {
                pending_stmt.clear();
            }
            continue;
        }

        if t.starts_with("import ") || t.starts_with("export ") {
            if let Some((_, rhs)) = t.split_once(" from ") {
                if let Some(s) = extract_quoted_literal(rhs) {
                    out.push(s);
                }
            } else if let Some(after_imp) = t.strip_prefix("import ") {
                if let Some(s) = extract_quoted_literal(after_imp) {
                    out.push(s);
                } else if !t.ends_with(';') {
                    pending_stmt.push_str(t);
                }
            } else if !t.ends_with(';') {
                pending_stmt.push_str(t);
            }
        }
    }
}

fn extract_rust_imports(text: &str, out: &mut Vec<String>) {
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t
            .strip_prefix("mod ")
            .or_else(|| t.strip_prefix("pub mod "))
            .or_else(|| t.strip_prefix("pub(crate) mod "))
            && let Some(name) = rest.strip_suffix(';').map(str::trim)
            && !name.contains(' ')
        {
            out.push(format!("mod:{name}"));
        } else if let Some(rest) = t
            .strip_prefix("use ")
            .or_else(|| t.strip_prefix("pub use "))
            .or_else(|| t.strip_prefix("pub(crate) use "))
        {
            let clean = rest.trim_end_matches(';').trim();
            let root_seg = clean.split("::").next().unwrap_or("");
            if !root_seg.is_empty() && !matches!(root_seg, "std" | "core" | "alloc") {
                out.push(format!("use:{clean}"));
            }
        }
    }
}

fn extract_go_imports(text: &str, out: &mut Vec<String>) {
    let mut in_block = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("import (") {
            in_block = true;
            continue;
        }
        if in_block {
            if t == ")" {
                in_block = false;
                continue;
            }
            if let Some(s) = extract_quoted_literal(t) {
                out.push(s);
            }
        } else if let Some(rest) = t.strip_prefix("import ")
            && let Some(s) = extract_quoted_literal(rest)
        {
            out.push(s);
        }
    }
}

fn extract_quoted_literal(s: &str) -> Option<String> {
    let trimmed = s.trim_start();
    let quote = trimmed.chars().next().filter(|&c| c == '\'' || c == '"' || c == '`')?;
    let rest = &trimmed[quote.len_utf8()..];
    let end = rest.find(quote)?;
    let val = &rest[..end];
    (!val.is_empty()).then(|| val.to_string())
}

#[inline]
fn lookup_file_exact_or_ci(
    cand: &str,
    all_files: &HashSet<String>,
    lower_map: &OnceLock<HashMap<String, String>>,
) -> Option<String> {
    if all_files.contains(cand) {
        return Some(cand.to_string());
    }
    #[cfg(any(target_os = "macos", target_os = "ios", windows))]
    {
        let map = lower_map.get_or_init(|| {
            let mut m = HashMap::with_capacity(all_files.len());
            for f in all_files {
                m.insert(f.to_ascii_lowercase(), f.clone());
            }
            m
        });
        map.get(&cand.to_ascii_lowercase()).cloned()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
    {
        let _ = lower_map;
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_import_spec(
    lang: Lang,
    importer: &str,
    spec: &str,
    all_files: &HashSet<String>,
    lower_map: &OnceLock<HashMap<String, String>>,
    py_src_roots: &[String],
    go_dir_files: &HashMap<String, Vec<String>>,
    cargo_packages: &[(String, String)],
) -> Vec<String> {
    let mut hits = Vec::new();
    let imp_dir = parent_dir_str(importer);
    match lang {
        Lang::Python => {
            if spec.starts_with('.') {
                let dots = spec.bytes().take_while(|&b| b == b'.').count();
                let rem = spec[dots..].replace('.', "/");
                let mut base = PathBuf::from(imp_dir);
                for _ in 1..dots {
                    base.pop();
                }
                let prefix_s = base.to_string_lossy();
                #[cfg(windows)]
                let prefix = prefix_s.replace('\\', "/");
                #[cfg(not(windows))]
                let prefix = prefix_s.into_owned();
                let stem = if prefix.is_empty() {
                    rem
                } else if rem.is_empty() {
                    prefix
                } else {
                    format!("{prefix}/{rem}")
                };
                push_py_candidates(&stem, all_files, lower_map, &mut hits);
            } else {
                let slash = spec.replace('.', "/");
                for root_pref in py_src_roots {
                    let stem = if root_pref.is_empty() {
                        slash.clone()
                    } else {
                        format!("{root_pref}/{slash}")
                    };
                    push_py_candidates(&stem, all_files, lower_map, &mut hits);
                }
            }
        }
        Lang::JsTs => {
            if spec.starts_with('.') {
                let joined = normalize_rel_join(imp_dir, spec);
                push_js_candidates(&joined, all_files, lower_map, &mut hits);
            } else if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
                push_js_candidates(&format!("src/{rest}"), all_files, lower_map, &mut hits);
                push_js_candidates(rest, all_files, lower_map, &mut hits);
            }
        }
        Lang::Rust => {
            if let Some(m) = spec.strip_prefix("mod:") {
                let base_dir = if importer.ends_with("/mod.rs")
                    || importer.ends_with("/lib.rs")
                    || importer.ends_with("/main.rs")
                    || importer == "lib.rs"
                    || importer == "main.rs"
                {
                    imp_dir.to_string()
                } else {
                    importer.strip_suffix(".rs").unwrap_or(imp_dir).to_string()
                };
                let c1 = if base_dir.is_empty() {
                    format!("{m}.rs")
                } else {
                    format!("{base_dir}/{m}.rs")
                };
                let c2 = if base_dir.is_empty() {
                    format!("{m}/mod.rs")
                } else {
                    format!("{base_dir}/{m}/mod.rs")
                };
                for cand in [c1, c2] {
                    if let Some(hit) = lookup_file_exact_or_ci(&cand, all_files, lower_map) {
                        hits.push(hit);
                    }
                }
            } else if let Some(u) = spec.strip_prefix("use:crate::") {
                let crate_dir = cargo_packages
                    .iter()
                    .find(|(dir, _)| {
                        dir.is_empty()
                            || importer == dir
                            || importer.starts_with(&format!("{dir}/"))
                    })
                    .map_or("", |(dir, _)| dir.as_str());
                let src_prefix = if crate_dir.is_empty() {
                    "src".to_string()
                } else {
                    format!("{crate_dir}/src")
                };
                let seg = u.split("::").next().unwrap_or("").trim_matches(['{', '}', ' ']);
                for cand in [
                    format!("{src_prefix}/{seg}.rs"),
                    format!("{src_prefix}/{seg}/mod.rs"),
                    format!("{src_prefix}/lib.rs"),
                ] {
                    if let Some(hit) = lookup_file_exact_or_ci(&cand, all_files, lower_map) {
                        hits.push(hit);
                    }
                }
            } else if let Some(u) = spec.strip_prefix("use:super::") {
                let parent = parent_dir_str(imp_dir);
                let seg = u.split("::").next().unwrap_or("").trim_matches(['{', '}', ' ']);
                let mut cands = Vec::with_capacity(4);
                if !imp_dir.is_empty() {
                    cands.push(format!("{imp_dir}.rs"));
                    cands.push(format!("{imp_dir}/mod.rs"));
                }
                if parent.is_empty() {
                    cands.push(format!("{seg}.rs"));
                } else {
                    cands.push(format!("{parent}/{seg}.rs"));
                    cands.push(format!("{parent}/{seg}/mod.rs"));
                }
                for cand in cands {
                    if let Some(hit) = lookup_file_exact_or_ci(&cand, all_files, lower_map) {
                        hits.push(hit);
                    }
                }
            } else if let Some(u) = spec.strip_prefix("use:") {
                // Sound Cargo workspace lookup: ONLY link `use <crate>::...` if `<crate>` is an
                // actual Cargo package in this workspace (`serde` / `tokio` NEVER pollute `src/lib.rs`!).
                let raw_seg = u.split("::").next().unwrap_or("");
                if !raw_seg.is_empty() && raw_seg != "self" {
                    let norm_dash = raw_seg.replace('_', "-");
                    for (pkg_dir, pkg_name) in cargo_packages {
                        if pkg_name == raw_seg || pkg_name.replace('_', "-") == norm_dash {
                            let lib_cand = if pkg_dir.is_empty() {
                                "src/lib.rs".to_string()
                            } else {
                                format!("{pkg_dir}/src/lib.rs")
                            };
                            if let Some(hit) =
                                lookup_file_exact_or_ci(&lib_cand, all_files, lower_map)
                            {
                                hits.push(hit);
                            }
                        }
                    }
                }
            }
        }
        Lang::Go => {
            let mut sub = spec;
            loop {
                if let Some(dir_files) = go_dir_files.get(sub) {
                    hits.extend(dir_files.iter().cloned());
                    break;
                }
                let Some((_, rhs)) = sub.split_once('/') else { break };
                sub = rhs;
            }
        }
    }
    hits
}

fn push_py_candidates(
    stem: &str,
    all: &HashSet<String>,
    lower_map: &OnceLock<HashMap<String, String>>,
    hits: &mut Vec<String>,
) {
    if stem.is_empty() {
        if let Some(hit) = lookup_file_exact_or_ci("__init__.py", all, lower_map) {
            hits.push(hit);
        }
        return;
    }
    let mut cur = stem;
    loop {
        let c_py = format!("{cur}.py");
        let c_init = format!("{cur}/__init__.py");
        let mut matched = false;
        if let Some(hit) = lookup_file_exact_or_ci(&c_py, all, lower_map) {
            hits.push(hit);
            matched = true;
        }
        if let Some(hit) = lookup_file_exact_or_ci(&c_init, all, lower_map) {
            hits.push(hit);
            matched = true;
        }
        if matched {
            break;
        }
        let Some((parent, _)) = cur.rsplit_once('/') else { break };
        cur = parent;
    }
}

fn push_js_candidates(
    stem: &str,
    all: &HashSet<String>,
    lower_map: &OnceLock<HashMap<String, String>>,
    hits: &mut Vec<String>,
) {
    if let Some(hit) = lookup_file_exact_or_ci(stem, all, lower_map) {
        hits.push(hit);
    }
    if let Some(base_no_js) = stem.strip_suffix(".js").or_else(|| stem.strip_suffix(".mjs")) {
        for ext in ["ts", "tsx", "mts"] {
            let c = format!("{base_no_js}.{ext}");
            if let Some(hit) = lookup_file_exact_or_ci(&c, all, lower_map) {
                hits.push(hit);
            }
        }
    }
    for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
        let c1 = format!("{stem}.{ext}");
        let c2 = format!("{stem}/index.{ext}");
        if let Some(hit) = lookup_file_exact_or_ci(&c1, all, lower_map) {
            hits.push(hit);
        }
        if let Some(hit) = lookup_file_exact_or_ci(&c2, all, lower_map) {
            hits.push(hit);
        }
    }
}

/// Cross-OS cycle-safe source tree walker returning `(rel_path, fs::Metadata)` in a single pass!
/// Uses `d_type` (`ent.file_type()`) first so normal subdirectories incur **0 `stat` syscalls**,
/// and guards symlink / Windows NTFS junction cycles via `path_unique_id` on BOTH Unix and Windows!
pub(crate) fn walk_source_files_with_meta(root: &Path) -> Vec<(String, fs::Metadata)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Some(root_id) = path_unique_id(root) {
        visited_dirs.insert(root_id);
    }

    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let name = ent.file_name();
            let nb = name.as_encoded_bytes();
            if (nb.starts_with(b".")
                && !matches!(nb, b".clippy.toml" | b".ruff.toml" | b".oxlintrc.json" | b".sqruff"))
                || matches!(
                    nb,
                    b"target"
                        | b"node_modules"
                        | b"venv"
                        | b"__pycache__"
                        | b"dist"
                        | b"build"
                        | b"coverage"
                        | b"vendor"
                )
            {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            let p = ent.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if let Ok(meta) = ent.metadata()
                    && let Ok(rel) = p.strip_prefix(root)
                    && let Some(s) = rel.to_str()
                {
                    #[cfg(windows)]
                    let rel_s = s.replace('\\', "/");
                    #[cfg(not(windows))]
                    let rel_s = s.to_string();
                    out.push((rel_s, meta));
                }
            } else if ft.is_symlink() {
                let Ok(meta) = fs::metadata(&p) else { continue };
                if meta.is_dir() {
                    if path_unique_id(&p).is_none_or(|id| visited_dirs.insert(id)) {
                        stack.push(p);
                    }
                } else if meta.is_file()
                    && let Ok(rel) = p.strip_prefix(root)
                    && let Some(s) = rel.to_str()
                {
                    #[cfg(windows)]
                    let rel_s = s.replace('\\', "/");
                    #[cfg(not(windows))]
                    let rel_s = s.to_string();
                    out.push((rel_s, meta));
                }
            }
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

fn parent_dir_str(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

fn normalize_rel_join(base_dir: &str, rel_spec: &str) -> String {
    let mut parts: Vec<&str> =
        if base_dir.is_empty() { Vec::new() } else { base_dir.split('/').collect() };
    for seg in rel_spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(
            ch,
            '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
