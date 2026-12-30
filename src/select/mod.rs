//! Affected-test dependency selection (`ztest quick`), co-failure prioritized suite runner
//! (`ztest test`), and surgical last-failed re-runner (`ztest failed`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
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
    wrapper::resolve_real_tool,
};

struct PrimarySuite {
    lang: Lang,
    tool_name: &'static str,
    runner_tag: &'static str,
    kind: RunnerKind,
    base_args: &'static [&'static str],
}

const WILDCARD_FAILED_SENTINEL: &str = "*";

pub(crate) const CHECKER_CONFIG_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
    ".cargo/config.toml",
    "pyproject.toml",
    "ruff.toml",
    ".ruff.toml",
    "ty.toml",
    ".ty.toml",
    "setup.cfg",
    "uv.lock",
    "poetry.lock",
    "requirements.txt",
    "package.json",
    "tsconfig.json",
    ".oxlintrc.json",
    "biome.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "go.mod",
    "go.sum",
    "go.work",
    ".sqruff",
];

/// Whether `rel` is one of `names` in any folder. A name may carry a folder (`.cargo/config.toml`).
pub(crate) fn is_named_config(rel: &str, names: &[&str]) -> bool {
    names.iter().any(|n| {
        rel.strip_suffix(n).is_some_and(|parent| parent.is_empty() || parent.ends_with('/'))
    })
}

/// Whether `path` is `dir` or inside it. `""`, `"."`, and `"./"` all mean the root, so match all.
#[inline]
pub(crate) fn path_in_dir(path: &str, dir: &str) -> bool {
    let d = dir.trim_start_matches("./").trim_end_matches('/');
    d.is_empty()
        || d == "."
        || path.strip_prefix(d).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(crate) fn platform_max_argv_bytes(bin: &Path) -> usize {
    #[cfg(windows)]
    {
        if bin
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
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

pub(crate) fn collect_argv_batches<T>(
    items: &[T],
    max_bytes: usize,
    map: impl Fn(&T) -> OsString,
) -> Vec<Vec<OsString>> {
    let mut batches = Vec::new();
    let mut idx = 0usize;
    while idx < items.len() {
        let mut cur = Vec::new();
        let mut bytes = 0usize;
        while idx < items.len() {
            let arg = map(&items[idx]);
            let added = arg.as_encoded_bytes().len() + 8;
            if bytes > 0 && bytes + added > max_bytes {
                break;
            }
            cur.push(arg);
            bytes += added;
            idx += 1;
        }
        batches.push(cur);
    }
    batches
}

#[inline]
pub(crate) fn safe_rel_arg(rel: &str) -> OsString {
    if rel.starts_with('-') { OsString::from(format!("./{rel}")) } else { OsString::from(rel) }
}

fn emit_zero_tests_needed(t0: Instant, reason: &str) -> i32 {
    let elapsed_us = t0.elapsed().as_micros() as u64;
    let mut ms_str = String::with_capacity(12);
    write_fixed_1dp(&mut ms_str, (elapsed_us + 50) / 100);
    let msg = format!("ztest quick: {reason} ({ms_str}ms)\n");
    let _ = io::stdout().lock().write_all(msg.as_bytes());
    crate::stats::record_quick_selection(0);
    crate::stats::record_distilled_run(
        crate::stats::StatsBucket::QuickZeroSkip,
        4096,
        msg.len() as u64,
        true,
        elapsed_us,
    );
    0
}

pub(crate) fn run_smart_quick(explicit_cmd: &[OsString]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest quick: workspace not found");
    };
    if !explicit_cmd.is_empty() {
        return run_explicit_distilled_scoped(&ws, explicit_cmd, None, false, &[]);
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
            if load_last_failed(&ws.worktree_id).is_some_and(|lf| !lf.targets.is_empty()) {
                return run_last_failed(&[]);
            }
            return emit_zero_tests_needed(
                t0,
                "clean worktree & 0 prior failures -> 0 tests needed",
            );
        }
        GitChanges::ForceFullSuite => {
            return execute_suite(&ws, &suite, Vec::new(), None, &[], true, &[]);
        }
        GitChanges::Changed(c) => c,
    };

    let graph = build_or_load_repo_graph(&ws, None, None);
    match select_affected_tests(&ws, &suite, &graph, &changed) {
        SelectionPlan::RunNothing => {
            if load_last_failed(&ws.worktree_id).is_some_and(|lf| !lf.targets.is_empty()) {
                return run_last_failed(&[]);
            }
            emit_zero_tests_needed(
                t0,
                &format!("{} changed non-code file(s) affect 0 tests", changed.len()),
            )
        }
        SelectionPlan::FullSuite => {
            execute_suite(&ws, &suite, Vec::new(), None, &changed, true, &[])
        }
        SelectionPlan::Narrowed { extra_args, skipped_count } => {
            crate::stats::record_quick_selection(skipped_count as u64);
            let scope: Vec<String> =
                extra_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            let note = format!("{skipped_count} unaffected skipped");
            execute_suite(&ws, &suite, extra_args, Some(&note), &changed, false, &scope)
        }
    }
}

pub(crate) fn run_smart_test(explicit_cmd: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest test: workspace not found");
    };
    let changed = match ws.is_git.then(|| current_git_changes(&ws.worktree_root)) {
        Some(GitChanges::Changed(c)) => c,
        _ => Vec::new(),
    };
    if !explicit_cmd.is_empty() {
        return run_explicit_distilled_scoped(&ws, explicit_cmd, Some(&changed), false, &[]);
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

pub(crate) fn run_last_failed(explicit_cmd: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest failed: workspace not found");
    };
    let Some(lf) = load_last_failed(&ws.worktree_id).filter(|lf| !lf.targets.is_empty()) else {
        let _ = io::stdout()
            .lock()
            .write_all(b"ztest failed: no failed tests recorded in this worktree\n");
        return 0;
    };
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
    let Ok(resolved) = resolve_real_tool(suite.tool_name) else {
        eprintln!("ztest failed: `go` binary not found");
        return 127;
    };
    let max_bytes = platform_max_argv_bytes(&resolved.path);
    let mut batches: Vec<(String, Vec<String>)> = Vec::new();
    let (mut cur, mut cur_targets) = (String::new(), Vec::new());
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

fn resolve_python_tool() -> Option<&'static str> {
    ["python3", "python", "py"]
        .into_iter()
        .find(|&cand| is_python_exe(cand) && resolve_real_tool(cand).is_ok())
}

fn runner_tag_for(kind: RunnerKind, fallback: &str) -> String {
    match kind {
        RunnerKind::Pytest => "pytest",
        RunnerKind::Unittest => "unittest",
        RunnerKind::Vitest => "vitest",
        RunnerKind::Jest => "jest",
        RunnerKind::GoTest => "go-test",
        RunnerKind::CargoNextest => "cargo-nextest",
        RunnerKind::CargoTest => "cargo-test",
        _ => fallback,
    }
    .to_string()
}

fn make_suite(kind: RunnerKind) -> Option<PrimarySuite> {
    Some(match kind {
        RunnerKind::Pytest => PrimarySuite {
            lang: Lang::Python,
            tool_name: "pytest",
            runner_tag: "pytest",
            kind,
            base_args: &[],
        },
        RunnerKind::Unittest => PrimarySuite {
            lang: Lang::Python,
            tool_name: resolve_python_tool()?,
            runner_tag: "unittest",
            kind,
            base_args: &["-m", "unittest"],
        },
        RunnerKind::Vitest => PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "vitest",
            runner_tag: "vitest",
            kind,
            base_args: &["run"],
        },
        RunnerKind::Jest => PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "jest",
            runner_tag: "jest",
            kind,
            base_args: &["--watchAll=false"],
        },
        RunnerKind::GoTest => PrimarySuite {
            lang: Lang::Go,
            tool_name: "go",
            runner_tag: "go-test",
            kind,
            base_args: &["test"],
        },
        RunnerKind::CargoNextest => PrimarySuite {
            lang: Lang::Rust,
            tool_name: "cargo",
            runner_tag: "cargo-nextest",
            kind,
            base_args: &["nextest", "run"],
        },
        RunnerKind::CargoTest => PrimarySuite {
            lang: Lang::Rust,
            tool_name: "cargo",
            runner_tag: "cargo-test",
            kind,
            base_args: &["test"],
        },
        _ => return None,
    })
}

fn suite_for_runner_tag(root: &Path, runner_tag: &str) -> Option<PrimarySuite> {
    match runner_tag {
        "pytest" if resolve_real_tool("pytest").is_ok() => make_suite(RunnerKind::Pytest),
        "unittest" => make_suite(RunnerKind::Unittest),
        "vitest" if resolve_real_tool("vitest").is_ok() => make_suite(RunnerKind::Vitest),
        "jest" if resolve_real_tool("jest").is_ok() => make_suite(RunnerKind::Jest),
        "go-test" if resolve_real_tool("go").is_ok() => make_suite(RunnerKind::GoTest),
        "cargo-nextest"
            if root.join("Cargo.toml").is_file() && resolve_real_tool("cargo-nextest").is_ok() =>
        {
            make_suite(RunnerKind::CargoNextest)
        }
        "cargo-test" if root.join("Cargo.toml").is_file() && resolve_real_tool("cargo").is_ok() => {
            make_suite(RunnerKind::CargoTest)
        }
        _ => None,
    }
}

fn detect_primary_suite(root: &Path) -> Option<PrimarySuite> {
    if root.join("Cargo.toml").is_file() {
        return if resolve_real_tool("cargo-nextest").is_ok() {
            make_suite(RunnerKind::CargoNextest)
        } else {
            make_suite(RunnerKind::CargoTest)
        };
    }
    if root.join("go.mod").is_file() {
        return make_suite(RunnerKind::GoTest);
    }
    if ["pyproject.toml", "pytest.ini", "setup.py"].iter().any(|f| root.join(f).is_file())
        || root.join("tests").is_dir()
    {
        if resolve_real_tool("pytest").is_ok() {
            return make_suite(RunnerKind::Pytest);
        }
        if let Some(s) = make_suite(RunnerKind::Unittest) {
            return Some(s);
        }
    }
    if root.join("package.json").is_file() {
        let pkg_txt = fs::read_to_string(root.join("package.json")).unwrap_or_default();
        if (pkg_txt.contains("vitest") || root.join("vitest.config.ts").is_file())
            && resolve_real_tool("vitest").is_ok()
        {
            return make_suite(RunnerKind::Vitest);
        }
        if resolve_real_tool("jest").is_ok() {
            return make_suite(RunnerKind::Jest);
        }
    }
    None
}

fn append_failed_target_args(kind: RunnerKind, targets: &[String], out: &mut Vec<OsString>) {
    match kind {
        RunnerKind::Pytest => out.extend(targets.iter().map(|t| safe_rel_arg(t))),
        RunnerKind::Unittest => out.extend(targets.iter().map(OsString::from)),
        RunnerKind::CargoNextest => {
            let expr = targets
                .iter()
                .map(|t| format!("test(={})", t.replace(')', "\\)")))
                .collect::<Vec<_>>()
                .join(" | ");
            if !expr.is_empty() {
                out.extend([OsString::from("-E"), OsString::from(expr)]);
            }
        }
        RunnerKind::CargoTest if targets.len() == 1 => out.push(OsString::from(&targets[0])),
        RunnerKind::GoTest => {
            let joined = targets
                .iter()
                .map(|t| format!("^{}$", regex_escape(t)))
                .collect::<Vec<_>>()
                .join("|");
            out.extend(["./...".into(), "-run".into(), OsString::from(joined)]);
        }
        RunnerKind::Vitest | RunnerKind::Jest => {
            let (mut files, mut names) = (Vec::new(), Vec::new());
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
            out.extend(files.iter().map(|f| safe_rel_arg(f)));
            if !names.is_empty() {
                out.extend(["-t".into(), OsString::from(names.join("|"))]);
            }
        }
        _ => {}
    }
}

fn execute_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    extra_args: Vec<OsString>,
    header_note: Option<&str>,
    changed_files: &[String],
    full_scope: bool,
    executed_scope: &[String],
) -> i32 {
    let resolved = match resolve_real_tool(suite.tool_name) {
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
    let batches = if is_file_list {
        collect_argv_batches(&extra_args, max_bytes, Clone::clone)
    } else {
        vec![extra_args]
    };

    if batches.len() <= 1 {
        let mut raw_args: Vec<OsString> = suite.base_args.iter().map(OsString::from).collect();
        if let Some(only) = batches.into_iter().next() {
            raw_args.extend(only);
        }
        let final_args = prepare_distilled_args(suite.tool_name, &raw_args, suite.kind);
        let out = run_distilled_command_with_header(
            &resolved.path,
            suite.tool_name,
            &final_args,
            Some(&ws.worktree_root),
            &resolved.next_seen,
            suite.kind,
            header_note,
        );
        // A coalesced result updates this worktree's last-failed list too, but only its leader
        // counts the co-failure, so one failing run is never scored once per waiter.
        if !out.coalesced
            || (out.exit_code == 0 && full_scope)
            || (out.exit_code != 0 && !out.failed_targets.is_empty())
        {
            let cofail_files = if out.coalesced { &[] } else { changed_files };
            persist_run_learnings(
                ws,
                suite.runner_tag,
                &out,
                cofail_files,
                full_scope,
                executed_scope,
            );
        }
        return out.exit_code;
    }

    let (mut overall_exit, mut all_failed, mut unnamed_fail) = (0, Vec::new(), false);
    for (idx, batch) in batches.into_iter().enumerate() {
        let mut raw_args: Vec<OsString> = suite.base_args.iter().map(OsString::from).collect();
        raw_args.extend(batch);
        let final_args = prepare_distilled_args(suite.tool_name, &raw_args, suite.kind);
        let out = run_distilled_command_with_header(
            &resolved.path,
            suite.tool_name,
            &final_args,
            Some(&ws.worktree_root),
            &resolved.next_seen,
            suite.kind,
            (idx == 0).then_some(header_note).flatten(),
        );
        if out.exit_code != 0 {
            if overall_exit == 0 {
                overall_exit = out.exit_code;
            }
            if out.failed_targets.is_empty() {
                unnamed_fail = true;
            } else {
                for ft in out.failed_targets {
                    if !all_failed.contains(&ft) {
                        all_failed.push(ft);
                    }
                }
            }
        }
    }

    // A batch that failed without naming a test must still force a full `ztest failed` rerun.
    if unnamed_fail {
        all_failed.push(WILDCARD_FAILED_SENTINEL.into());
    }
    let synth = DistillOutcome {
        exit_code: overall_exit,
        failed_targets: all_failed,
        raw_bytes: 0,
        distilled_bytes: 0,
        run_id: None,
        coalesced: false,
    };
    persist_run_learnings(ws, suite.runner_tag, &synth, changed_files, full_scope, executed_scope);
    overall_exit
}

const NON_NARROWING_FLAGS: &[&str] = &[
    "test",
    "nextest",
    "run",
    "--",
    "-q",
    "--quiet",
    "--tb=short",
    "--no-header",
    "--color=never",
    "--no-color",
    "--watchAll=false",
    "./...",
];

fn has_narrowing_args(args: &[OsString]) -> bool {
    args.iter().any(|a| !NON_NARROWING_FLAGS.contains(&a.to_string_lossy().as_ref()))
}

fn run_explicit_distilled_scoped(
    ws: &WorkspaceIdentity,
    cmd_and_args: &[OsString],
    changed_opt: Option<&[String]>,
    force_full_scope: bool,
    explicit_scope: &[String],
) -> i32 {
    let Some((head, tail)) = cmd_and_args.split_first() else { return 1 };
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
    if !out.coalesced {
        let rtag = runner_tag_for(kind, eff_tool);
        let full = force_full_scope || !has_narrowing_args(eff_args);
        let derived: Vec<String>;
        let scope_ref: &[String] = if !explicit_scope.is_empty() || full {
            explicit_scope
        } else {
            derived = eff_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            &derived
        };
        persist_run_learnings(ws, &rtag, &out, changed_opt.unwrap_or(&[]), full, scope_ref);
    }
    out.exit_code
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
    let rtag = runner_tag_for(kind, eff_tool);
    let changed =
        match (ws.is_git && out.exit_code != 0).then(|| current_git_changes(&ws.worktree_root)) {
            Some(GitChanges::Changed(c)) => c,
            _ => Vec::new(),
        };
    let full = !has_narrowing_args(eff_args);
    let derived: Vec<String>;
    let scope_ref: &[String] = if full {
        &[]
    } else {
        derived = eff_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        &derived
    };
    persist_run_learnings(&ws, &rtag, out, &changed, full, scope_ref);
}

#[inline]
fn target_in_scope(target: &str, executed_scope: &[String]) -> bool {
    let t_file = target.split("::").next().unwrap_or(target);
    executed_scope.iter().any(|ex| {
        let ex_norm = ex.strip_prefix("./").unwrap_or(ex.as_str());
        ex_norm == t_file || ex_norm == target
    })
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
            let rem: Vec<String> =
                prev.targets.into_iter().filter(|t| !target_in_scope(t, executed_scope)).collect();
            save_last_failed(&ws.worktree_id, runner_tag, &rem);
        }
        return;
    }
    if !out.failed_targets.is_empty() {
        let mut combined = out.failed_targets.clone();
        if !full_scope
            && let Some(prev) = load_last_failed(&ws.worktree_id)
            && prev.runner_tag == runner_tag
        {
            for old in prev.targets {
                if old != WILDCARD_FAILED_SENTINEL
                    && !target_in_scope(&old, executed_scope)
                    && !combined.contains(&old)
                {
                    combined.push(old);
                }
            }
        }
        save_last_failed(&ws.worktree_id, runner_tag, &combined);
        if !changed_files.is_empty() {
            let mut cofail = CoFailureMatrix::load(&ws.common_id);
            cofail.record_failure_event(changed_files, &out.failed_targets);
            cofail.save(&ws.common_id);
        }
    } else {
        save_last_failed(&ws.worktree_id, runner_tag, &[WILDCARD_FAILED_SENTINEL.into()]);
    }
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

pub(crate) fn compute_reverse_reachable_with_files(
    ws: &WorkspaceIdentity,
    prewalked: Option<&[(String, fs::Metadata)]>,
    stat_cache: Option<&mut WorktreeStatCache>,
    seeds: &[String],
) -> HashSet<String> {
    let graph = build_or_load_repo_graph(ws, prewalked, stat_cache);
    bfs_reverse_reachability(&graph, seeds)
}

fn build_or_load_repo_graph(
    ws: &WorkspaceIdentity,
    prewalked: Option<&[(String, fs::Metadata)]>,
    caller_stat_cache: Option<&mut WorktreeStatCache>,
) -> RepoGraph {
    let root = &ws.worktree_root;
    let mut owned_stat_cache;
    let (stat_cache, save_stat_locally) = match caller_stat_cache {
        Some(sc) => (sc, false),
        None => {
            owned_stat_cache = WorktreeStatCache::load(&ws.worktree_id);
            (&mut owned_stat_cache, true)
        }
    };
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

    let mut file_entries: Vec<(&str, Lang, u64)> = Vec::with_capacity(walked.len());
    let mut all_files_set: HashSet<String> = HashSet::with_capacity(walked.len());
    let mut py_src_roots: HashSet<String> =
        [String::new(), "src".to_string()].into_iter().collect();

    for (rel, meta) in walked {
        let Some(lang) = detect_file_lang(rel) else { continue };
        let Some((bhash, maybe_bytes)) = stat_cache.resolve_blob_rel(rel, root, meta, now_sec)
        else {
            continue;
        };
        if index.get(bhash, lang.as_u8()).is_none() {
            let bytes = match maybe_bytes {
                Some(b) => b,
                None => match fs::read(root.join(rel)) {
                    Ok(b) => b,
                    Err(_) => continue,
                },
            };
            index.insert(bhash, lang.as_u8(), extract_imports_for_lang(lang, &bytes));
        }

        if lang == Lang::Python
            && rel.ends_with("/__init__.py")
            && let Some((parent, _)) = rel.rsplit_once('/')
            && let Some((grand, _)) = parent.rsplit_once('/')
            && (grand == "src" || grand.ends_with("/src"))
        {
            py_src_roots.insert(grand.to_string());
        }

        all_files_set.insert(rel.clone());
        file_entries.push((rel.as_str(), lang, bhash));
    }

    if save_stat_locally {
        stat_cache.save_if_dirty(&ws.worktree_id);
    }

    let py_roots_vec: Vec<String> = py_src_roots.into_iter().collect();
    let mut go_dir_files: HashMap<String, Vec<String>> = HashMap::new();
    for &(rel, lang, _) in &file_entries {
        if lang == Lang::Go {
            go_dir_files.entry(parent_dir_str(rel).to_string()).or_default().push(rel.to_string());
        }
    }

    let (cargo_packages, cargo_excludes) = if root.join("Cargo.toml").is_file() {
        discover_cargo_packages_from_walked(root, walked)
    } else {
        (Vec::new(), Vec::new())
    };

    let resolver = ImportResolver {
        all_files: &all_files_set,
        lower_map: OnceLock::new(),
        py_src_roots: &py_roots_vec,
        go_dir_files: &go_dir_files,
        cargo_packages: &cargo_packages,
    };

    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::with_capacity(file_entries.len());
    let mut files = Vec::with_capacity(file_entries.len());

    for &(importer, lang, bhash) in &file_entries {
        files.push(importer.to_string());
        if lang == Lang::Python {
            let mut pdir = parent_dir_str(importer);
            while !pdir.is_empty() {
                let init_cand = format!("{pdir}/__init__.py");
                if init_cand != importer && all_files_set.contains(&init_cand) {
                    reverse_deps.entry(init_cand).or_default().push(importer.to_string());
                }
                pdir = parent_dir_str(pdir);
            }
        }
        if let Some(specs) = index.get(bhash, lang.as_u8()) {
            for spec in specs {
                for target in resolver.resolve(lang, importer, spec) {
                    reverse_deps.entry(target).or_default().push(importer.to_string());
                }
            }
        }
    }

    index.save_if_dirty(&ws.common_id);
    RepoGraph { files, reverse_deps, cargo_packages, cargo_excludes }
}

fn select_affected_tests(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    graph: &RepoGraph,
    changed: &[String],
) -> SelectionPlan {
    let root = &ws.worktree_root;
    if changed.iter().any(|c| is_global_config_or_fixture(c)) {
        return SelectionPlan::FullSuite;
    }

    let (mut conftest_dirs, mut code_changed) = (Vec::new(), Vec::new());
    for c in changed {
        if c.ends_with("/conftest.py") {
            conftest_dirs.push(parent_dir_str(c).to_string());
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
        Lang::Go => select_go_packages(graph, &code_changed),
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
                    let p = parent_dir_str(r).to_string();
                    if !conftest_dirs.contains(&p) {
                        conftest_dirs.push(p);
                    }
                }
            }
            let cofail = CoFailureMatrix::load(&ws.common_id);
            let mut cofail_boost = Vec::new();
            let mut affected: Vec<String> = all_tests
                .iter()
                .filter(|t| {
                    let hit =
                        reachable.contains(*t) || conftest_dirs.iter().any(|d| path_in_dir(t, d));
                    if !hit && cofail.score_target(&code_changed, t) >= 2 {
                        cofail_boost.push((*t).clone());
                    }
                    hit
                })
                .cloned()
                .collect();
            affected.extend(cofail_boost);

            if affected.is_empty() {
                if code_changed
                    .iter()
                    .any(|c| detect_file_lang(c) == Some(suite.lang) && !root.join(c).exists())
                {
                    return SelectionPlan::FullSuite;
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
    let graph = build_or_load_repo_graph(ws, None, None);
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
    if last_failed_files.is_empty() && reachable.is_empty() && cofail.is_empty() {
        return None;
    }

    all_tests.sort_by(|a, b| {
        u8::from(last_failed_files.contains(b))
            .cmp(&u8::from(last_failed_files.contains(a)))
            .then_with(|| u8::from(reachable.contains(b)).cmp(&u8::from(reachable.contains(a))))
            .then_with(|| cofail.score_target(changed, b).cmp(&cofail.score_target(changed, a)))
            .then_with(|| a.cmp(b))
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
        if !changed.is_empty()
            && !fs::read_to_string(root.join("Cargo.toml")).is_ok_and(|t| t.contains("[[test]]"))
        {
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
                        extra_args.extend(["--test".into(), OsString::from(s)]);
                    }
                    return SelectionPlan::Narrowed { extra_args, skipped_count: skipped };
                }
            }
        }
        return SelectionPlan::FullSuite;
    }

    // Nothing imports a manifest, so a changed one is traced through its crate's root files.
    let mut seeds = changed.to_vec();
    for pkg_dir in changed.iter().filter_map(|c| c.strip_suffix("/Cargo.toml")) {
        let roots = [format!("{pkg_dir}/src/lib.rs"), format!("{pkg_dir}/src/main.rs")];
        seeds.extend(roots.into_iter().filter(|r| graph.files.contains(r)));
    }
    let reachable = bfs_reverse_reachability(graph, &seeds);
    let mut affected_pkgs = Vec::new();
    for path in reachable.iter().chain(changed.iter()) {
        if graph.cargo_excludes.iter().any(|ex| path_in_dir(path, ex)) {
            continue;
        }
        let Some((_, pkg)) = lookup_cargo_pkg_entry(&graph.cargo_packages, path) else {
            return SelectionPlan::FullSuite;
        };
        affected_pkgs.push(pkg.to_string());
    }
    affected_pkgs.sort_unstable();
    affected_pkgs.dedup();
    if affected_pkgs.is_empty() || affected_pkgs.len() >= graph.cargo_packages.len() {
        return SelectionPlan::FullSuite;
    }
    let skipped = graph.cargo_packages.len().saturating_sub(affected_pkgs.len());
    let mut extra_args = Vec::with_capacity(affected_pkgs.len() * 2);
    for pkg in affected_pkgs {
        extra_args.extend(["-p".into(), OsString::from(pkg)]);
    }
    SelectionPlan::Narrowed { extra_args, skipped_count: skipped }
}

/// Discovers Cargo workspace members directly from pre-walked `Cargo.toml` entries (`0` extra walk!).
fn discover_cargo_packages_from_walked(
    root: &Path,
    walked: &[(String, fs::Metadata)],
) -> (Vec<(String, String)>, Vec<String>) {
    let excludes = fs::read_to_string(root.join("Cargo.toml"))
        .map_or_else(|_| Vec::new(), |t| parse_cargo_workspace_excludes(&t));
    let mut pkgs = Vec::new();
    for (rel, _) in walked {
        let Some(rel_dir) =
            (rel == "Cargo.toml").then_some("").or_else(|| rel.strip_suffix("/Cargo.toml"))
        else {
            continue;
        };
        if excludes.iter().any(|ex| path_in_dir(rel_dir, ex)) {
            continue;
        }
        if let Ok(txt) = fs::read_to_string(root.join(rel))
            && let Some(name) = parse_cargo_pkg_name(&txt)
        {
            pkgs.push((rel_dir.to_string(), name));
        }
    }
    pkgs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    (pkgs, excludes)
}

fn lookup_cargo_pkg_entry<'a>(
    pkgs: &'a [(String, String)],
    rel_path: &str,
) -> Option<(&'a str, &'a str)> {
    pkgs.iter()
        .find(|(dir, _)| path_in_dir(rel_path, dir))
        .map(|(dir, name)| (dir.as_str(), name.as_str()))
}

fn parse_cargo_pkg_name(toml_txt: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in toml_txt.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
        } else if in_pkg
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
    let (mut in_ws, mut collecting, mut buf) = (false, false, String::new());
    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or(line).trim();
        if t.starts_with('[') {
            in_ws = t == "[workspace]";
            collecting = false;
        } else if in_ws {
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
    }
    let Some((_, inside)) = buf.split_once('[') else { return Vec::new() };
    let Some((items, _)) = inside.split_once(']') else { return Vec::new() };
    items
        .split(',')
        .map(|p| p.trim().trim_matches(['"', '\'']).trim_matches('/'))
        .filter(|s| !s.is_empty() && !s.contains('*'))
        .map(str::to_string)
        .collect()
}

fn select_go_packages(graph: &RepoGraph, changed: &[String]) -> SelectionPlan {
    if changed.iter().any(|c| c == "go.mod" || c == "go.sum") {
        return SelectionPlan::FullSuite;
    }
    let all_go_dirs: HashSet<&str> =
        graph.files.iter().filter(|f| f.ends_with(".go")).map(|f| parent_dir_str(f)).collect();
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

fn has_ext(rel_path: &str, exts: &[&str]) -> bool {
    rel_path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| exts.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

pub(crate) fn is_sql_file(rel_path: &str) -> bool {
    has_ext(rel_path, &["sql"])
}

pub(crate) fn detect_file_lang(rel_path: &str) -> Option<Lang> {
    const BY_EXT: [(Lang, &[&str]); 4] = [
        (Lang::Rust, &["rs"]),
        (Lang::Python, &["py"]),
        (Lang::JsTs, &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"]),
        (Lang::Go, &["go"]),
    ];
    BY_EXT.into_iter().find(|(_, exts)| has_ext(rel_path, exts)).map(|(lang, _)| lang)
}

fn is_test_file(lang: Lang, rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    match lang {
        Lang::Python => {
            (base.starts_with("test_") && base.ends_with(".py")) || base.ends_with("_test.py")
        }
        Lang::JsTs => {
            let named = base.contains(".test.") || base.contains(".spec.");
            let in_dunder_tests = parent_dir_str(rel).split('/').any(|seg| seg == "__tests__")
                && !["helper", "setup", "fixture", "mock", "util"]
                    .iter()
                    .any(|k| base.to_ascii_lowercase().contains(k));
            (named && detect_file_lang(base) == Some(Lang::JsTs))
                || (in_dunder_tests && has_ext(base, &["ts", "tsx", "js", "jsx", "mjs", "cjs"]))
        }
        Lang::Go => base.ends_with("_test.go"),
        Lang::Rust => rel.starts_with("tests/") || rel.contains("/tests/"),
    }
}

const GLOBAL_CFG_NAMES: &[&str] = &[
    "pytest.ini",
    "pyproject.toml",
    "tox.ini",
    "setup.cfg",
    "package.json",
    "tsconfig.json",
    "vitest.config.ts",
    "vitest.config.js",
    "vitest.config.mts",
    "jest.config.js",
    "jest.config.ts",
    "jest.config.mjs",
    "build.rs",
    "rust-toolchain.toml",
    ".env",
];

fn is_global_config_or_fixture(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    rel == "conftest.py"
        || GLOBAL_CFG_NAMES.contains(&base)
        || ["vitest.setup.", "jest.setup.", "setupTests."].iter().any(|p| base.starts_with(p))
        || parent_dir_str(rel).split('/').any(|seg| matches!(seg, "fixtures" | "testdata"))
}

const DOC_ASSET_EXTS: &[&str] =
    &["md", "mdx", "rst", "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "pdf"];

fn is_pure_doc_or_asset(rel: &str) -> bool {
    if parent_dir_str(rel).split('/').any(|seg| {
        matches!(seg, "tests" | "test" | "fixtures" | "testdata" | "snapshots" | "golden")
    }) {
        return false;
    }
    let base = rel.rsplit('/').next().unwrap_or(rel);
    if matches!(base, "LICENSE" | "README" | "CHANGELOG" | ".gitignore") {
        return true;
    }
    has_ext(base, DOC_ASSET_EXTS)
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

fn extract_python_imports(text: &str, out: &mut Vec<String>) {
    let (mut joined, mut paren_depth) = (String::new(), 0usize);
    for raw_line in text.lines() {
        let no_comment = raw_line.split('#').next().unwrap_or(raw_line).trim_end();
        let (piece, cont) = match no_comment.strip_suffix('\\') {
            Some(p) => (p, true),
            None => (no_comment, false),
        };
        for b in piece.bytes() {
            match b {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                _ => {}
            }
        }
        joined.push_str(piece);
        if cont || paren_depth > 0 {
            joined.push(' ');
            continue;
        }
        for stmt in joined.split(';') {
            parse_single_python_import_stmt(stmt.trim(), out);
        }
        joined.clear();
    }
    for stmt in joined.split(';').filter(|s| !s.trim().is_empty()) {
        parse_single_python_import_stmt(stmt.trim(), out);
    }
}

fn parse_single_python_import_stmt(t: &str, out: &mut Vec<String>) {
    if let Some(rest) = t.strip_prefix("from ") {
        let split_imp =
            rest.split_once(" import ").or_else(|| rest.split_once(" import(")).or_else(|| {
                let dots = rest.bytes().take_while(|&b| b == b'.').count();
                (dots > 0).then(|| {
                    rest[dots..]
                        .strip_prefix("import ")
                        .or_else(|| rest[dots..].strip_prefix("import("))
                        .map(|imp| (&rest[..dots], imp))
                })?
            });
        if let Some((mod_part, imp_part)) = split_imp {
            let m = mod_part.trim();
            if !m.is_empty() {
                out.push(m.to_string());
                for item in imp_part.trim().trim_matches(['(', ')']).split(',') {
                    let sym = item.split_whitespace().next().unwrap_or("").trim();
                    if !sym.is_empty() && sym != "*" {
                        out.push(if m.ends_with('.') {
                            format!("{m}{sym}")
                        } else {
                            format!("{m}.{sym}")
                        });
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
            } else if let Some(after_imp) = t.strip_prefix("import ")
                && let Some(s) = extract_quoted_literal(after_imp)
            {
                out.push(s);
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
        } else if in_block {
            if t == ")" {
                in_block = false;
            } else if let Some(s) = extract_quoted_literal(t) {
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
    let quote = trimmed.chars().next().filter(|&c| matches!(c, '\'' | '"' | '`'))?;
    let rest = &trimmed[quote.len_utf8()..];
    let val = &rest[..rest.find(quote)?];
    (!val.is_empty()).then(|| val.to_string())
}

#[inline]
fn crate_ident_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .all(|(x, y)| x == y || (matches!(x, b'_' | b'-') && matches!(y, b'_' | b'-')))
}

struct ImportResolver<'a> {
    all_files: &'a HashSet<String>,
    lower_map: OnceLock<HashMap<String, String>>,
    py_src_roots: &'a [String],
    go_dir_files: &'a HashMap<String, Vec<String>>,
    cargo_packages: &'a [(String, String)],
}

impl ImportResolver<'_> {
    #[inline]
    fn push_cand(&self, cand: &str, hits: &mut Vec<String>) -> bool {
        if self.all_files.contains(cand) {
            hits.push(cand.to_string());
            return true;
        }
        #[cfg(any(target_os = "macos", target_os = "ios", windows))]
        {
            let map = self.lower_map.get_or_init(|| {
                self.all_files.iter().map(|f| (f.to_ascii_lowercase(), f.clone())).collect()
            });
            if let Some(hit) = map.get(&cand.to_ascii_lowercase()) {
                hits.push(hit.clone());
                return true;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
        let _ = &self.lower_map;
        false
    }

    fn resolve(&self, lang: Lang, importer: &str, spec: &str) -> Vec<String> {
        let mut hits = Vec::new();
        let imp_dir = parent_dir_str(importer);
        match lang {
            Lang::Python => {
                if spec.starts_with('.') {
                    let dots = spec.bytes().take_while(|&b| b == b'.').count();
                    let rem = spec[dots..].replace('.', "/");
                    let mut prefix = imp_dir;
                    for _ in 1..dots {
                        prefix = parent_dir_str(prefix);
                    }
                    let stem = match (prefix.is_empty(), rem.is_empty()) {
                        (true, _) => rem,
                        (false, true) => prefix.to_string(),
                        (false, false) => format!("{prefix}/{rem}"),
                    };
                    self.push_py_candidates(&stem, &mut hits);
                } else {
                    let slash = spec.replace('.', "/");
                    for root_pref in self.py_src_roots {
                        let stem = if root_pref.is_empty() {
                            slash.clone()
                        } else {
                            format!("{root_pref}/{slash}")
                        };
                        self.push_py_candidates(&stem, &mut hits);
                    }
                }
            }
            Lang::JsTs => {
                if spec.starts_with('.') {
                    self.push_js_candidates(&normalize_rel_join(imp_dir, spec), &mut hits);
                } else if let Some(rest) =
                    spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/"))
                {
                    self.push_js_candidates(&format!("src/{rest}"), &mut hits);
                    self.push_js_candidates(rest, &mut hits);
                }
            }
            Lang::Rust => {
                if let Some(m) = spec.strip_prefix("mod:") {
                    let base_dir = if matches!(importer, "lib.rs" | "main.rs")
                        || ["/mod.rs", "/lib.rs", "/main.rs"].iter().any(|s| importer.ends_with(s))
                    {
                        imp_dir
                    } else {
                        importer.strip_suffix(".rs").unwrap_or(imp_dir)
                    };
                    let pref =
                        if base_dir.is_empty() { String::new() } else { format!("{base_dir}/") };
                    self.push_cand(&format!("{pref}{m}.rs"), &mut hits);
                    self.push_cand(&format!("{pref}{m}/mod.rs"), &mut hits);
                } else if let Some(u) = spec.strip_prefix("use:crate::") {
                    let crate_dir = lookup_cargo_pkg_entry(self.cargo_packages, importer)
                        .map_or("", |(d, _)| d);
                    let src_prefix = if crate_dir.is_empty() {
                        "src".to_string()
                    } else {
                        format!("{crate_dir}/src")
                    };
                    let seg = u.split("::").next().unwrap_or("").trim_matches(['{', '}', ' ']);
                    for c in [
                        format!("{src_prefix}/{seg}.rs"),
                        format!("{src_prefix}/{seg}/mod.rs"),
                        format!("{src_prefix}/lib.rs"),
                    ] {
                        self.push_cand(&c, &mut hits);
                    }
                } else if let Some(u) = spec.strip_prefix("use:super::") {
                    let parent = parent_dir_str(imp_dir);
                    let seg = u.split("::").next().unwrap_or("").trim_matches(['{', '}', ' ']);
                    if !imp_dir.is_empty() {
                        self.push_cand(&format!("{imp_dir}.rs"), &mut hits);
                        self.push_cand(&format!("{imp_dir}/mod.rs"), &mut hits);
                    }
                    if parent.is_empty() {
                        self.push_cand(&format!("{seg}.rs"), &mut hits);
                    } else {
                        self.push_cand(&format!("{parent}/{seg}.rs"), &mut hits);
                        self.push_cand(&format!("{parent}/{seg}/mod.rs"), &mut hits);
                    }
                } else if let Some(u) = spec.strip_prefix("use:") {
                    let raw_seg = u.split("::").next().unwrap_or("");
                    if !raw_seg.is_empty() && raw_seg != "self" {
                        for (pkg_dir, pkg_name) in self.cargo_packages {
                            if crate_ident_eq(pkg_name, raw_seg) {
                                let lib_cand = if pkg_dir.is_empty() {
                                    "src/lib.rs".to_string()
                                } else {
                                    format!("{pkg_dir}/src/lib.rs")
                                };
                                self.push_cand(&lib_cand, &mut hits);
                            }
                        }
                    }
                }
            }
            Lang::Go => {
                let mut sub = spec;
                loop {
                    if let Some(dir_files) = self.go_dir_files.get(sub) {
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

    fn push_py_candidates(&self, stem: &str, hits: &mut Vec<String>) {
        if stem.is_empty() {
            self.push_cand("__init__.py", hits);
            return;
        }
        let mut cur = stem;
        loop {
            let m1 = self.push_cand(&format!("{cur}.py"), hits);
            let m2 = self.push_cand(&format!("{cur}/__init__.py"), hits);
            if m1 || m2 {
                break;
            }
            let Some((parent, _)) = cur.rsplit_once('/') else { break };
            cur = parent;
        }
    }

    fn push_js_candidates(&self, stem: &str, hits: &mut Vec<String>) {
        self.push_cand(stem, hits);
        if let Some(base) = stem.strip_suffix(".js").or_else(|| stem.strip_suffix(".mjs")) {
            for ext in ["ts", "tsx", "mts"] {
                self.push_cand(&format!("{base}.{ext}"), hits);
            }
        }
        for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
            self.push_cand(&format!("{stem}.{ext}"), hits);
            self.push_cand(&format!("{stem}/index.{ext}"), hits);
        }
    }
}

const SKIP_DIRS: &[&[u8]] = &[
    b"target",
    b"node_modules",
    b"venv",
    b"__pycache__",
    b"dist",
    b"build",
    b"coverage",
    b"vendor",
];

const WALKED_DOTFILES: &[&[u8]] =
    &[b".clippy.toml", b".ruff.toml", b".ty.toml", b".oxlintrc.json", b".sqruff"];

/// `Target/` is `target/` on the case-insensitive filesystems Windows and macOS use by default.
fn is_skipped_dir_name(name: &[u8]) -> bool {
    if cfg!(any(windows, target_os = "macos", target_os = "ios")) {
        SKIP_DIRS.iter().any(|d| name.eq_ignore_ascii_case(d))
    } else {
        SKIP_DIRS.contains(&name)
    }
}

/// Zero-extra-`stat` source & config tree walker: filters filenames BEFORE `ent.metadata()` (`fstatat`)
/// so images, docs, fixtures, and build artifacts incur **0 `stat` syscalls & 0 heap allocations**!
pub(crate) fn walk_source_files_with_meta(root: &Path) -> Vec<(String, fs::Metadata)> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Some(root_id) = path_unique_id(root) {
        visited_dirs.insert(root_id);
    }

    while let Some((dir, rel_prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        // `.cargo/` can hold a whole registry; only its config file matters here.
        let in_cargo_home = rel_prefix == ".cargo";
        let join_rel = |name: &str| {
            if rel_prefix.is_empty() { name.to_string() } else { format!("{rel_prefix}/{name}") }
        };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            let is_root_cargo_dir = nb == b".cargo" && rel_prefix.is_empty();
            if (nb.starts_with(b".") && !is_root_cargo_dir && !WALKED_DOTFILES.contains(&nb))
                || is_skipped_dir_name(nb)
                || (in_cargo_home && nb != b"config.toml")
            {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            // A non-UTF-8 folder name is walked under a lossy label, so its files still count.
            if ft.is_dir() {
                stack.push((ent.path(), join_rel(&fname.to_string_lossy())));
                continue;
            }
            let is_wanted = |name: &&str| {
                in_cargo_home
                    || detect_file_lang(name).is_some()
                    || is_sql_file(name)
                    || CHECKER_CONFIG_NAMES.contains(name)
            };
            let wanted_rel = fname.to_str().filter(is_wanted).map(join_rel);
            if ft.is_file() {
                if let Some(rel) = wanted_rel
                    && let Ok(meta) = ent.metadata()
                {
                    out.push((rel, meta));
                }
            } else if ft.is_symlink() {
                let p = ent.path();
                let Ok(meta) = fs::metadata(&p) else { continue };
                if meta.is_dir() {
                    if path_unique_id(&p).is_none_or(|id| visited_dirs.insert(id)) {
                        stack.push((p, join_rel(&fname.to_string_lossy())));
                    }
                } else if meta.is_file()
                    && let Some(rel) = wanted_rel
                {
                    out.push((rel, meta));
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
