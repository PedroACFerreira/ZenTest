//! Affected-test dependency selection (`ztest quick`), co-failure prioritized suite runner
//! (`ztest test`), and surgical last-failed re-runner (`ztest failed`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

use crate::{
    cache::{
        CoFailureMatrix, GitChanges, LastFailedState, SharedImportIndex, WorkspaceIdentity,
        WorktreeStatCache, current_git_changes, dirty_worktree_changes, head_last_commit_changes,
        load_last_failed, now_unix_secs, runner_ecosystem, save_last_failed,
    },
    cli::{
        Lang, RunnerKind, detect_runner, is_python_exe, prepare_distilled_args,
        unwrap_polyglot_launcher,
    },
    distill::{
        DistillOutcome, StreamDistillEngine, run_distilled_command,
        run_distilled_command_with_header,
    },
    sys::{path_unique_id, runs_dir_ref, write_fixed_1dp},
    wrapper::resolve_real_tool,
};

struct PrimarySuite {
    lang: Lang,
    tool_name: &'static str,
    runner_tag: &'static str,
    kind: RunnerKind,
    base_args: &'static [&'static str],
    manifest_dir: Option<PathBuf>,
}

const WILDCARD_FAILED_SENTINEL: &str = "*";

pub(crate) const CHECKER_CONFIG_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "rust-toolchain",
    "clippy.toml",
    ".clippy.toml",
    ".cargo/config.toml",
    ".cargo/config",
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

/// JS/TS tool configs come in families (`tsconfig.base.json`, `.oxlintrc.jsonc`), not fixed names.
pub(crate) fn is_js_tool_config(rel: &str) -> bool {
    let base = base_name(rel);
    ((base.starts_with("tsconfig") || base.starts_with("jsconfig")) && base.ends_with(".json"))
        || base.starts_with(".oxlintrc")
        || base.starts_with("oxlint.config.")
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
        return run_explicit_distilled_scoped(&ws, explicit_cmd, None, &[], None).unwrap_or(0);
    }
    let root = &ws.worktree_root;
    if detect_primary_suite(root).is_none() {
        eprintln!("ztest quick: no test suite detected in {}", root.display());
        return 1;
    }
    if !ws.is_git {
        return run_every_suite(&ws, &detect_suites(root, &walk_source_files_with_meta(root)));
    }

    let mut git = dirty_worktree_changes(root);
    let last_commit_included = matches!(git, GitChanges::Clean);
    if last_commit_included {
        git = head_last_commit_changes(root);
    }
    let mut changed = match git {
        GitChanges::Changed(c) => c,
        GitChanges::ForceFullSuite => {
            return run_every_suite(&ws, &detect_suites(root, &walk_source_files_with_meta(root)));
        }
        GitChanges::Clean => {
            if !load_last_failed(&ws.worktree_id).is_empty() {
                return run_last_failed(&[]);
            }
            return emit_zero_tests_needed(
                t0,
                "clean worktree & 0 prior failures -> 0 tests needed",
            );
        }
    };

    let walked = walk_source_files_with_meta(root);
    let suites = detect_suites(root, &walked);
    let mut graph = build_or_load_repo_graph(&ws, Some(&walked), None, &changed);
    let mut plans = plan_suites(&ws, &suites, &graph, &changed);
    // A stray untested edit (scratch file, README) must not hide the commit underneath it.
    if !last_commit_included && plans.iter().all(|p| matches!(p, SelectionPlan::RunNothing)) {
        match head_last_commit_changes(root) {
            GitChanges::Clean => {}
            GitChanges::ForceFullSuite => return run_every_suite(&ws, &suites),
            GitChanges::Changed(committed) => {
                changed.extend(committed);
                changed.sort_unstable();
                changed.dedup();
                graph = build_or_load_repo_graph(&ws, Some(&walked), None, &changed);
                plans = plan_suites(&ws, &suites, &graph, &changed);
            }
        }
    }
    warn_untestable_languages(&suites, &graph, &changed);

    if plans.iter().all(|p| matches!(p, SelectionPlan::RunNothing)) {
        if !load_last_failed(&ws.worktree_id).is_empty() {
            return run_last_failed(&[]);
        }
        return emit_zero_tests_needed(
            t0,
            &format!("{} changed file(s) affect 0 tests", changed.len()),
        );
    }
    let mut first_fail = 0;
    for (suite, plan) in suites.iter().zip(plans) {
        let rc = match plan {
            SelectionPlan::RunNothing => continue,
            SelectionPlan::FullSuite => execute_full_suite(&ws, suite, None, &changed),
            SelectionPlan::Narrowed { extra_args, skipped_count } => {
                crate::stats::record_quick_selection(skipped_count as u64);
                let scope: Vec<String> =
                    extra_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
                let note = format!("{skipped_count} unaffected skipped");
                execute_suite(&ws, suite, extra_args, Some(&note), &changed, false, &scope)
            }
        };
        if first_fail == 0 {
            first_fail = rc;
        }
    }
    first_fail
}

fn run_every_suite(ws: &WorkspaceIdentity, suites: &[PrimarySuite]) -> i32 {
    suites.iter().map(|s| execute_full_suite(ws, s, None, &[])).fold(
        0,
        |a, rc| {
            if a == 0 { rc } else { a }
        },
    )
}

fn execute_full_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    note: Option<&str>,
    changed: &[String],
) -> i32 {
    let args = full_suite_args(&ws.worktree_root, suite);
    execute_suite(ws, suite, args, note, changed, true, &[])
}

/// Bare `go test` covers one folder, and bare `cargo test` in a workspace whose root is itself a
/// package covers only that package. A full run has to say so explicitly.
fn full_suite_args(root: &Path, suite: &PrimarySuite) -> Vec<OsString> {
    match suite.lang {
        Lang::Go => vec!["./...".into()],
        Lang::Rust => {
            let cargo_dir = suite.manifest_dir.as_deref().unwrap_or(root);
            let manifest = fs::read_to_string(cargo_dir.join("Cargo.toml")).unwrap_or_default();
            let has = |k: &str| manifest.lines().any(|l| l.trim_start().starts_with(k));
            if has("[workspace") && has("[package]") && !has("default-members") {
                vec!["--workspace".into()]
            } else {
                Vec::new()
            }
        }
        Lang::Python | Lang::JsTs => Vec::new(),
    }
}

/// One plan per suite. In a polyglot repository each suite only answers for its own language;
/// files no suite owns go to the primary one, and shared inputs (fixtures, data) go to all.
fn plan_suites(
    ws: &WorkspaceIdentity,
    suites: &[PrimarySuite],
    graph: &RepoGraph,
    changed: &[String],
) -> Vec<SelectionPlan> {
    let plan = |i: usize| {
        if suites.len() == 1 {
            return select_affected_tests(ws, &suites[i], graph, changed);
        }
        let mine: Vec<String> = changed
            .iter()
            .filter(|c| match owner_lang(c).filter(|_| !in_fixture_dir(c)) {
                None => true,
                Some(l) => suites.iter().position(|s| s.lang == l).unwrap_or(0) == i,
            })
            .cloned()
            .collect();
        select_affected_tests(ws, &suites[i], graph, &mine)
    };
    (0..suites.len()).map(plan).collect()
}

/// The language a source or project-config file belongs to. `None` when any suite may depend on it.
fn owner_lang(rel: &str) -> Option<Lang> {
    let base = base_name(rel);
    detect_file_lang(rel).or(match base {
        "Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml" | "rust-toolchain" => Some(Lang::Rust),
        "go.mod" | "go.sum" | "go.work" | "go.work.sum" => Some(Lang::Go),
        "pyproject.toml" | "pytest.ini" | "tox.ini" | "setup.cfg" | "uv.lock" | "poetry.lock"
        | "requirements.txt" => Some(Lang::Python),
        "package.json" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" => Some(Lang::JsTs),
        _ if is_js_tool_config(base) => Some(Lang::JsTs),
        _ => None,
    })
}

/// Says so when changed code has tests here but no runner for them is installed or configured.
fn warn_untestable_languages(suites: &[PrimarySuite], graph: &RepoGraph, changed: &[String]) {
    for lang in SUITE_PRIORITY {
        if !suites.iter().any(|s| s.lang == lang)
            && changed.iter().any(|c| detect_file_lang(c) == Some(lang))
            && graph.files.iter().any(|f| is_test_file(lang, f))
        {
            eprintln!(
                "ztest quick: warning: {lang:?} files changed and have tests, but no {lang:?} test runner was found at the repository root, so those tests were not run"
            );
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
        return run_explicit_distilled_scoped(&ws, explicit_cmd, Some(&changed), &[], None)
            .unwrap_or(0);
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
    execute_full_suite(&ws, &suite, None, &changed)
}

pub(crate) fn run_last_failed(explicit_cmd: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        return fallback_explicit_or_err(explicit_cmd, "ztest failed: workspace not found");
    };
    let recorded = load_last_failed(&ws.worktree_id);
    if recorded.is_empty() {
        let _ = io::stdout()
            .lock()
            .write_all(b"ztest failed: no failed tests recorded in this worktree\n");
        return 0;
    }
    if !explicit_cmd.is_empty() {
        return rerun_failed_with_command(&ws, explicit_cmd, &recorded);
    }
    let mut first_fail = 0;
    for lf in &recorded {
        let rc = rerun_failed_entry(&ws, lf);
        if first_fail == 0 {
            first_fail = rc;
        }
    }
    first_fail
}

const STALE_TARGET_NOTE: &str =
    "ztest failed: a recorded test did not run (renamed or deleted?) -> running everything instead";

fn rerun_failed_with_command(
    ws: &WorkspaceIdentity,
    explicit_cmd: &[OsString],
    recorded: &[LastFailedState],
) -> i32 {
    let (head, tail) = explicit_cmd.split_first().unwrap();
    let head_s = head.to_string_lossy();
    let (eff_tool, eff_tail) = unwrap_polyglot_launcher(&head_s, tail);
    let kind = detect_runner(eff_tool, eff_tail);
    let tag = runner_tag_for(kind, eff_tool);
    // Another runner's test names mean nothing to this command, so it then runs exactly as typed.
    let usable = recorded.iter().find(|lf| {
        targets_interchangeable(&lf.runner_tag, &tag)
            && !lf.targets.iter().any(|t| t == WILDCARD_FAILED_SENTINEL)
            && !has_missing_test_file(ws, kind, &lf.targets)
    });
    if let Some(lf) = usable {
        let mut augmented = explicit_cmd.to_vec();
        append_failed_target_args(kind, &lf.targets, &mut augmented);
        let must_run = (augmented.len() > explicit_cmd.len()).then_some(lf.targets.as_slice());
        if let Some(rc) = run_explicit_distilled_scoped(ws, &augmented, None, &lf.targets, must_run)
        {
            return rc;
        }
        eprintln!("{STALE_TARGET_NOTE}");
    }
    run_explicit_distilled_scoped(ws, explicit_cmd, None, &[], None).unwrap_or(0)
}

fn rerun_failed_entry(ws: &WorkspaceIdentity, lf: &LastFailedState) -> i32 {
    let root = &ws.worktree_root;
    let same_language = || {
        SUITE_PRIORITY
            .into_iter()
            .filter_map(|l| suite_for_lang(root, l))
            .find(|s| runner_ecosystem(s.runner_tag) == runner_ecosystem(&lf.runner_tag))
    };
    let Some(suite) = suite_for_runner_tag(root, &lf.runner_tag)
        .or_else(same_language)
        .or_else(|| detect_primary_suite(root))
    else {
        eprintln!("ztest failed: unable to resolve test runner for worktree");
        return 1;
    };
    if lf.targets.iter().any(|t| t == WILDCARD_FAILED_SENTINEL) || lf.runner_tag != suite.runner_tag
    {
        let note = Some("re-running after build/collection failure");
        let rc = execute_full_suite(ws, &suite, note, &[]);
        if rc == 0 {
            // A stand-in runner of another language clears only its own entry, so drop this one too.
            save_last_failed(&ws.worktree_id, &lf.runner_tag, &[]);
        }
        return rc;
    }
    let narrowed = if has_missing_test_file(ws, suite.kind, &lf.targets) {
        None
    } else if suite.kind == RunnerKind::GoTest {
        run_chunked_go_failed(ws, &suite, &lf.targets)
    } else {
        let mut extra = Vec::new();
        append_failed_target_args(suite.kind, &lf.targets, &mut extra);
        let must_run = (!extra.is_empty()).then_some(lf.targets.as_slice());
        let note = format!("re-running {} failed target(s)", lf.targets.len());
        try_execute_suite(ws, &suite, extra, Some(&note), &[], false, &lf.targets, must_run)
    };
    narrowed.unwrap_or_else(|| {
        eprintln!("{STALE_TARGET_NOTE}");
        execute_full_suite(ws, &suite, None, &[])
    })
}

/// Whether test names recorded under one runner tag can be handed to the other runner.
fn targets_interchangeable(a: &str, b: &str) -> bool {
    a == b
        || (matches!(runner_ecosystem(a), "rust" | "js")
            && runner_ecosystem(a) == runner_ecosystem(b))
}

/// Vitest and Jest ignore a file filter that matches nothing as long as another one matches.
fn has_missing_test_file(ws: &WorkspaceIdentity, kind: RunnerKind, targets: &[String]) -> bool {
    matches!(kind, RunnerKind::Vitest | RunnerKind::Jest)
        && targets.iter().map(|t| t.split("::").next().unwrap_or(t)).any(|f| {
            detect_file_lang(f).is_some()
                && !ws.worktree_root.join(f).exists()
                && !Path::new(f).exists()
        })
}

/// Which tests a passing run really executed, read back from its raw log.
#[derive(Default)]
struct RanTests {
    count: usize,
    names: HashSet<String>,
}

impl RanTests {
    fn absorb(&mut self, kind: RunnerKind, run_id: Option<&str>) {
        let log = run_id.zip(runs_dir_ref()).map(|(id, dir)| dir.join(format!("{id}.log")));
        let Some(raw) = log.and_then(|p| fs::read(p).ok()) else { return };
        let mut engine = StreamDistillEngine::new(kind);
        engine.feed_chunk(false, &raw);
        engine.finish_and_format(0, "", Duration::ZERO, None);
        self.count += engine.acc.passed;
        // Elsewhere "skipped" means filtered out; for these two the test was reached and opted out.
        if matches!(kind, RunnerKind::Pytest | RunnerKind::Unittest) {
            self.count += engine.acc.skipped;
        }
        let mut scratch = Vec::new();
        for line in raw.split(|&b| b == b'\n') {
            let clean = crate::simd::sanitize_line(line, true, &mut scratch);
            let Ok(text) = std::str::from_utf8(clean) else { continue };
            if let Some(name) = passed_test_name(kind, text.trim()) {
                self.names.insert(name);
            }
        }
    }

    /// Runners that name each test must have named every target; the others must have run something.
    fn covers(&self, kind: RunnerKind, targets: &[String]) -> bool {
        if self.names.is_empty() {
            self.count > 0
        } else {
            targets.iter().all(|t| self.names.contains(rust_or_go_test_name(kind, t)))
        }
    }
}

fn passed_test_name(kind: RunnerKind, line: &str) -> Option<String> {
    match kind {
        RunnerKind::GoTest => line
            .strip_prefix("--- PASS: ")
            .or_else(|| line.strip_prefix("--- SKIP: "))
            .map(|r| r.rsplit_once(" (").map_or(r, |(name, _)| name).to_string()),
        RunnerKind::CargoTest => line
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... ok"))
            .map(|n| rust_or_go_test_name(kind, n).to_string()),
        RunnerKind::CargoNextest => {
            let (status, rest) = line.split_once('[')?;
            (status.contains("PASS") || status.contains("FLAKY") || status.contains("LEAK"))
                .then(|| crate::distill::rust::extract_nextest_target_after_bracket(rest))?
        }
        _ => None,
    }
}

/// The bare name a runner filters by: `cargo test` prints a ` - should panic` suffix, and legacy
/// nextest entries may start with `(3/9) my-crate ` or `3/9) my-crate `. Already-stripped
/// custom-harness test names containing spaces (`queries/join.slt :: inner join`) stay intact.
fn rust_or_go_test_name(kind: RunnerKind, recorded: &str) -> &str {
    match kind {
        RunnerKind::CargoTest => recorded.strip_suffix(" - should panic").unwrap_or(recorded),
        RunnerKind::CargoNextest => {
            let s = recorded.trim();
            if let Some((inside, tail)) = s.strip_prefix('(').unwrap_or(s).split_once(')')
                && inside.contains('/')
                && inside.trim().bytes().all(|b| b.is_ascii_digit() || b == b'/')
            {
                let after = tail.trim();
                return after.split_once(char::is_whitespace).map_or(after, |(_, tp)| tp.trim());
            }
            s
        }
        _ => recorded,
    }
}

fn prune_go_parent_targets(targets: &[String]) -> Vec<String> {
    targets
        .iter()
        .filter(|t| {
            !targets.iter().any(|other| {
                other.len() > t.len()
                    && other.starts_with(t.as_str())
                    && other.as_bytes().get(t.len()) == Some(&b'/')
            })
        })
        .cloned()
        .collect()
}

fn format_go_run_pattern(t: &str) -> String {
    match t.split_once('/') {
        None => format!("^{}$", regex_escape(t)),
        Some((top, sub)) if !sub.contains('/') => {
            format!("^{}$/^{}$", regex_escape(top), regex_escape(sub))
        }
        Some((top, sub)) => {
            let top_esc = regex_escape(top);
            let literal_slash = format!("^{top_esc}$/^(?:{})$", regex_escape(sub));
            let nested_segs = sub
                .split('/')
                .map(|seg| format!("^{}$", regex_escape(seg)))
                .collect::<Vec<_>>()
                .join("/");
            format!("{literal_slash}|^{top_esc}$/{nested_segs}")
        }
    }
}

/// `None` when a recorded test no longer exists, exactly like `try_execute_suite`.
fn run_chunked_go_failed(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    targets: &[String],
) -> Option<i32> {
    let Ok(resolved) = resolve_real_tool(suite.tool_name) else {
        eprintln!("ztest failed: `go` binary not found");
        return Some(127);
    };
    let leaf_targets = prune_go_parent_targets(targets);
    let eff_targets = if leaf_targets.is_empty() { targets } else { &leaf_targets };
    let batches = collect_argv_batches(eff_targets, platform_max_argv_bytes(&resolved.path), |t| {
        OsString::from(format_go_run_pattern(t))
    });
    let (mut first_fail, mut start) = (0i32, 0usize);
    for batch in batches {
        let names = &eff_targets[start..start + batch.len()];
        start += batch.len();
        let mut extra = Vec::new();
        append_failed_target_args(suite.kind, names, &mut extra);
        let rc = try_execute_suite(ws, suite, extra, None, &[], false, names, Some(names))?;
        if rc != 0 && first_fail == 0 {
            first_fail = rc;
        }
    }
    Some(first_fail)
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
    make_suite_in(kind, None)
}

fn make_suite_in(kind: RunnerKind, manifest_dir: Option<PathBuf>) -> Option<PrimarySuite> {
    Some(match kind {
        RunnerKind::Pytest => PrimarySuite {
            lang: Lang::Python,
            tool_name: "pytest",
            runner_tag: "pytest",
            kind,
            base_args: &[],
            manifest_dir,
        },
        RunnerKind::Unittest => PrimarySuite {
            lang: Lang::Python,
            tool_name: resolve_python_tool()?,
            runner_tag: "unittest",
            kind,
            base_args: &["-m", "unittest"],
            manifest_dir,
        },
        RunnerKind::Vitest => PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "vitest",
            runner_tag: "vitest",
            kind,
            base_args: &["run"],
            manifest_dir,
        },
        RunnerKind::Jest => PrimarySuite {
            lang: Lang::JsTs,
            tool_name: "jest",
            runner_tag: "jest",
            kind,
            base_args: &["--watchAll=false"],
            manifest_dir,
        },
        RunnerKind::GoTest => PrimarySuite {
            lang: Lang::Go,
            tool_name: "go",
            runner_tag: "go-test",
            kind,
            base_args: &["test"],
            manifest_dir,
        },
        RunnerKind::CargoNextest => PrimarySuite {
            lang: Lang::Rust,
            tool_name: "cargo",
            runner_tag: "cargo-nextest",
            kind,
            base_args: &["nextest", "run"],
            manifest_dir,
        },
        RunnerKind::CargoTest => PrimarySuite {
            lang: Lang::Rust,
            tool_name: "cargo",
            runner_tag: "cargo-test",
            kind,
            base_args: &["test"],
            manifest_dir,
        },
        _ => return None,
    })
}

fn resolve_manifest_dir(root: &Path, filename: &str) -> Option<Option<PathBuf>> {
    if root.join(filename).is_file() {
        return Some(None);
    }
    let mut found: Option<PathBuf> = None;
    for ent in fs::read_dir(root).ok()?.flatten() {
        let name = ent.file_name();
        let Some(ns) = name.to_str() else { continue };
        if ns.starts_with('.')
            || matches!(
                ns,
                "target" | "node_modules" | "vendor" | "dist" | "build" | "venv" | "__pycache__"
            )
        {
            continue;
        }
        let p = ent.path();
        if p.join(filename).is_file() {
            if found.is_some() {
                return None;
            }
            found = Some(p);
        }
    }
    found.map(Some)
}

fn suite_for_runner_tag(root: &Path, runner_tag: &str) -> Option<PrimarySuite> {
    match runner_tag {
        "pytest" if resolve_real_tool("pytest").is_ok() => make_suite(RunnerKind::Pytest),
        "unittest" => make_suite(RunnerKind::Unittest),
        "vitest" if resolve_real_tool("vitest").is_ok() => make_suite(RunnerKind::Vitest),
        "jest" if resolve_real_tool("jest").is_ok() => make_suite(RunnerKind::Jest),
        "go-test" if resolve_real_tool("go").is_ok() => {
            let mdir = resolve_manifest_dir(root, "go.mod").flatten();
            make_suite_in(RunnerKind::GoTest, mdir)
        }
        "cargo-nextest" if resolve_real_tool("cargo-nextest").is_ok() => {
            let mdir = resolve_manifest_dir(root, "Cargo.toml")?;
            make_suite_in(RunnerKind::CargoNextest, mdir)
        }
        "cargo-test" if resolve_real_tool("cargo").is_ok() => {
            let mdir = resolve_manifest_dir(root, "Cargo.toml")?;
            make_suite_in(RunnerKind::CargoTest, mdir)
        }
        _ => None,
    }
}

const SUITE_PRIORITY: [Lang; 4] = [Lang::Rust, Lang::Go, Lang::Python, Lang::JsTs];

fn detect_primary_suite(root: &Path) -> Option<PrimarySuite> {
    SUITE_PRIORITY.into_iter().find_map(|l| suite_for_lang(root, l))
}

fn suite_for_lang(root: &Path, lang: Lang) -> Option<PrimarySuite> {
    let has = |f: &str| root.join(f).is_file();
    let installed = |t: &str| resolve_real_tool(t).is_ok();
    match lang {
        Lang::Rust => {
            let mdir = resolve_manifest_dir(root, "Cargo.toml")?;
            make_suite_in(
                if installed("cargo-nextest") {
                    RunnerKind::CargoNextest
                } else {
                    RunnerKind::CargoTest
                },
                mdir,
            )
        }
        Lang::Go => {
            let mdir = resolve_manifest_dir(root, "go.mod")?;
            make_suite_in(RunnerKind::GoTest, mdir)
        }
        Lang::Python
            if ["pyproject.toml", "pytest.ini", "setup.py"].into_iter().any(has)
                || root.join("tests").is_dir() =>
        {
            make_suite(if installed("pytest") { RunnerKind::Pytest } else { RunnerKind::Unittest })
        }
        Lang::JsTs if has("package.json") => {
            let pkg_txt = fs::read_to_string(root.join("package.json")).unwrap_or_default();
            if (pkg_txt.contains("vitest") || has("vitest.config.ts")) && installed("vitest") {
                make_suite(RunnerKind::Vitest)
            } else if installed("jest") {
                make_suite(RunnerKind::Jest)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Every suite this repository really has, primary first. A marker alone (a `tests/` folder in a
/// Rust repository, a `package.json` that only holds tooling) does not make a second suite.
fn detect_suites(root: &Path, walked: &[(String, fs::Metadata)]) -> Vec<PrimarySuite> {
    let mut found: Vec<PrimarySuite> =
        SUITE_PRIORITY.into_iter().filter_map(|l| suite_for_lang(root, l)).collect();
    if found.len() <= 1 {
        return found;
    }
    let has_tests = |lang| walked.iter().any(|(f, _)| is_test_file(lang, f));
    let uses_js_runner = || {
        walked.iter().any(|(f, _)| match base_name(f) {
            "package.json" => fs::read_to_string(root.join(f))
                .is_ok_and(|t| t.contains("vitest") || t.contains("jest")),
            b => b.starts_with("vitest.config.") || b.starts_with("jest.config."),
        })
    };
    let is_real = |s: &PrimarySuite| match s.lang {
        Lang::Rust | Lang::Go => true,
        Lang::Python => root.join("pytest.ini").is_file() || has_tests(Lang::Python),
        Lang::JsTs => has_tests(Lang::JsTs) && uses_js_runner(),
    };
    if found.iter().any(is_real) {
        found.retain(is_real);
    } else {
        found.truncate(1);
    }
    found
}

fn append_failed_target_args(kind: RunnerKind, targets: &[String], out: &mut Vec<OsString>) {
    match kind {
        RunnerKind::Pytest | RunnerKind::Unittest => {
            out.extend(targets.iter().map(|t| safe_rel_arg(t)));
        }
        RunnerKind::CargoNextest => {
            let expr = targets
                .iter()
                .map(|t| {
                    // Filtersets have no quoting: `test(='x')` looks for a test named `'x'`.
                    let name = rust_or_go_test_name(kind, t);
                    let esc = name.replace('\\', "\\\\").replace(')', "\\)").replace(',', "\\,");
                    format!("test(={esc})")
                })
                .collect::<Vec<_>>()
                .join(" | ");
            if !expr.is_empty() {
                out.extend([OsString::from("-E"), OsString::from(expr)]);
            }
        }
        RunnerKind::CargoTest if targets.len() == 1 => {
            out.push(safe_rel_arg(rust_or_go_test_name(kind, &targets[0])));
        }
        RunnerKind::GoTest => {
            let leaf = prune_go_parent_targets(targets);
            let eff = if leaf.is_empty() { targets } else { &leaf };
            let joined = eff.iter().map(|t| format_go_run_pattern(t)).collect::<Vec<_>>().join("|");
            // `-v` names each test that ran; without it a pattern matching nothing looks like a pass.
            // Preserve any explicit package target the caller passed (`ztest failed go test ./pkg/blob`).
            if !has_explicit_go_package_arg(out) {
                out.push("./...".into());
            }
            if !out.iter().any(|a| a == "-v" || a == "-test.v") {
                out.push("-v".into());
            }
            out.extend(["-run".into(), OsString::from(joined)]);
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

fn has_explicit_go_package_arg(args: &[OsString]) -> bool {
    const GO_VALUE_FLAGS: &[&str] = &[
        "-run",
        "-bench",
        "-fuzz",
        "-skip",
        "-count",
        "-cpu",
        "-parallel",
        "-p",
        "-timeout",
        "-tags",
        "-ldflags",
        "-gcflags",
        "-asmflags",
        "-mod",
        "-modfile",
        "-o",
        "-covermode",
        "-coverpkg",
        "-coverprofile",
        "-cpuprofile",
        "-memprofile",
        "-blockprofile",
        "-mutexprofile",
        "-trace",
        "-outputdir",
        "-exec",
        "-vet",
    ];
    let mut saw_test = false;
    let mut skip_next = false;
    for a in args {
        let s = a.to_string_lossy();
        if skip_next {
            skip_next = false;
            continue;
        }
        if !saw_test {
            if s == "test" {
                saw_test = true;
            }
            continue;
        }
        if s == "--" {
            break;
        }
        if s.starts_with('-') {
            if !s.contains('=') && GO_VALUE_FLAGS.contains(&s.as_ref()) {
                skip_next = true;
            }
            continue;
        }
        return true;
    }
    false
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
    try_execute_suite(
        ws,
        suite,
        extra_args,
        header_note,
        changed_files,
        full_scope,
        executed_scope,
        None,
    )
    .unwrap_or(0)
}

/// pytest and nextest both exit 4 when a requested test cannot be found.
fn is_missing_test_exit(kind: RunnerKind, code: i32) -> bool {
    code == 4 && matches!(kind, RunnerKind::Pytest | RunnerKind::CargoNextest)
}

/// Runs a suite and records what it learned. Returns `None`, recording nothing, when `must_run`
/// names tests and the run cannot show that they were executed.
#[allow(clippy::too_many_arguments)]
fn try_execute_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    extra_args: Vec<OsString>,
    header_note: Option<&str>,
    changed_files: &[String],
    full_scope: bool,
    executed_scope: &[String],
    must_run: Option<&[String]>,
) -> Option<i32> {
    let resolved = match resolve_real_tool(suite.tool_name) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return Some(127);
        }
    };
    let mut ran = RanTests::default();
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

    let suite_cwd = suite.manifest_dir.as_deref().unwrap_or(&ws.worktree_root);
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
            Some(suite_cwd),
            &resolved.next_seen,
            suite.kind,
            header_note,
        );
        if let Some(targets) = must_run {
            if out.exit_code == 0 {
                ran.absorb(suite.kind, out.run_id.as_deref());
            }
            if is_missing_test_exit(suite.kind, out.exit_code)
                || (out.exit_code == 0 && !ran.covers(suite.kind, targets))
            {
                return None;
            }
        }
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
        return Some(out.exit_code);
    }

    let (mut overall_exit, mut all_failed, mut unnamed_fail, mut fail_run_id) =
        (0, Vec::new(), false, None);
    for (idx, batch) in batches.into_iter().enumerate() {
        let mut raw_args: Vec<OsString> = suite.base_args.iter().map(OsString::from).collect();
        raw_args.extend(batch);
        let final_args = prepare_distilled_args(suite.tool_name, &raw_args, suite.kind);
        let out = run_distilled_command_with_header(
            &resolved.path,
            suite.tool_name,
            &final_args,
            Some(suite_cwd),
            &resolved.next_seen,
            suite.kind,
            (idx == 0).then_some(header_note).flatten(),
        );
        if must_run.is_some() {
            if is_missing_test_exit(suite.kind, out.exit_code) {
                return None;
            }
            ran.absorb(suite.kind, out.run_id.as_deref());
        }
        if out.exit_code != 0 {
            if overall_exit == 0 {
                overall_exit = out.exit_code;
            }
            if fail_run_id.is_none() {
                fail_run_id = out.run_id;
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
    if let Some(ref fid) = fail_run_id {
        crate::distill::pin_latest_run_id(Some(&ws.worktree_root), fid);
    }

    if overall_exit == 0 && must_run.is_some_and(|t| !ran.covers(suite.kind, t)) {
        return None;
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
    Some(overall_exit)
}

fn is_at_worktree_root(ws: &WorkspaceIdentity) -> bool {
    std::env::current_dir()
        .ok()
        .and_then(|c| fs::canonicalize(c).ok())
        .map(crate::sys::strip_windows_verbatim)
        .is_some_and(|c| c == ws.worktree_root)
}

fn is_full_suite_invocation(
    kind: RunnerKind,
    args: &[OsString],
    worktree_root: &Path,
    at_worktree_root: bool,
) -> bool {
    let dd_pos = args.iter().position(|a| a.to_str() == Some("--"));
    let pre_dd = &args[..dd_pos.unwrap_or(args.len())];
    let post_dd = dd_pos.map_or(&[][..], |p| &args[p + 1..]);

    let has_cargo_ws = matches!(kind, RunnerKind::CargoTest | RunnerKind::CargoNextest)
        && pre_dd.iter().any(|a| matches!(a.to_str(), Some("--workspace" | "--all")));
    if !at_worktree_root && !has_cargo_ws {
        return false;
    }

    match kind {
        RunnerKind::CargoTest | RunnerKind::CargoNextest => {
            if kind == RunnerKind::CargoTest && !has_cargo_ws {
                // `cargo nextest run` defaults to the whole workspace, whereas `cargo test` in a
                // hybrid `[workspace]` + `[package]` root (with no `default-members`) only tests
                // the root package unless `--workspace` / `--all` is passed.
                let manifest =
                    fs::read_to_string(worktree_root.join("Cargo.toml")).unwrap_or_default();
                let has = |k: &str| manifest.lines().any(|l| l.trim_start().starts_with(k));
                if has("[workspace") && has("[package]") && !has("default-members") {
                    return false;
                }
            }
            let mut j = 0usize;
            while j < post_dd.len() {
                let Some(s) = post_dd[j].to_str() else { return false };
                if matches!(s, "--color" | "--format" | "--test-threads" | "--shuffle-seed" | "-Z")
                {
                    j += 2;
                } else if matches!(
                    s,
                    "--nocapture"
                        | "--no-capture"
                        | "--show-output"
                        | "-q"
                        | "--quiet"
                        | "--report-time"
                        | "--ensure-time"
                        | "--shuffle"
                ) || ["--color=", "--format=", "--test-threads=", "--shuffle-seed=", "-Z"]
                    .iter()
                    .any(|p| s.starts_with(p))
                {
                    j += 1;
                } else {
                    return false;
                }
            }
            let mut i = 0usize;
            while i < pre_dd.len() {
                let Some(s) = pre_dd[i].to_str() else { return false };
                if s.starts_with('+') || matches!(s, "test" | "t" | "nextest" | "run" | "r") {
                    i += 1;
                } else if matches!(
                    s,
                    "-j" | "--jobs"
                        | "--build-jobs"
                        | "--test-threads"
                        | "-P"
                        | "--profile"
                        | "--cargo-profile"
                        | "--target"
                        | "--target-dir"
                        | "--color"
                        | "--message-format"
                        | "--config"
                        | "--config-file"
                        | "--tool-config-file"
                        | "-Z"
                        | "--status-level"
                        | "--final-status-level"
                        | "--failure-output"
                        | "--success-output"
                        | "--retries"
                        | "--flaky-result"
                        | "--max-fail"
                ) {
                    i += 2;
                } else if matches!(
                    s,
                    "-r" | "--release"
                        | "--workspace"
                        | "--all"
                        | "--all-targets"
                        | "--all-features"
                        | "--locked"
                        | "--frozen"
                        | "--offline"
                        | "--no-fail-fast"
                        | "--fail-fast"
                        | "-q"
                        | "--quiet"
                        | "--cargo-quiet"
                        | "-v"
                        | "-vv"
                        | "--verbose"
                        | "--cargo-verbose"
                        | "--no-capture"
                        | "--nocapture"
                        | "--hide-progress-bar"
                        | "--timings"
                ) || [
                    "--jobs=",
                    "--build-jobs=",
                    "--test-threads=",
                    "--profile=",
                    "--cargo-profile=",
                    "--target=",
                    "--target-dir=",
                    "--color=",
                    "--message-format=",
                    "--config=",
                    "--config-file=",
                    "--tool-config-file=",
                    "--status-level=",
                    "--final-status-level=",
                    "--failure-output=",
                    "--success-output=",
                    "--retries=",
                    "--flaky-result=",
                    "--max-fail=",
                    "--timings=",
                ]
                .iter()
                .any(|p| s.starts_with(p))
                {
                    i += 1;
                } else {
                    return false;
                }
            }
            true
        }
        RunnerKind::Pytest => {
            if !post_dd.is_empty() {
                return false;
            }
            let mut i = 0usize;
            while i < pre_dd.len() {
                let Some(s) = pre_dd[i].to_str() else { return false };
                if matches!(
                    s,
                    "-n" | "--numprocesses"
                        | "--dist"
                        | "--tb"
                        | "--capture"
                        | "--color"
                        | "--maxfail"
                        | "--durations"
                        | "--durations-min"
                        | "-W"
                        | "--pythonwarnings"
                        | "-o"
                        | "--override-ini"
                        | "--basetemp"
                        | "--import-mode"
                        | "--junitxml"
                        | "--junit-xml"
                        | "--log-cli-level"
                        | "--log-level"
                        | "-p"
                ) {
                    i += 2;
                } else if matches!(
                    s,
                    "-q" | "-qq"
                        | "--quiet"
                        | "-v"
                        | "-vv"
                        | "-vvv"
                        | "--verbose"
                        | "-s"
                        | "-x"
                        | "--exitfirst"
                        | "--ff"
                        | "--failed-first"
                        | "--no-header"
                        | "--no-summary"
                        | "--no-cov"
                        | "--full-trace"
                        | "--strict-markers"
                        | "--strict-config"
                        | "--disable-warnings"
                        | "--disable-pytest-warnings"
                ) || (s.starts_with("-r") && !s.starts_with("--"))
                    || (s.starts_with("-n") && !s.starts_with("--") && s.len() > 2)
                    || [
                        "--tb=",
                        "--capture=",
                        "--color=",
                        "--maxfail=",
                        "--durations=",
                        "--numprocesses=",
                        "--dist=",
                        "--cov",
                        "--basetemp=",
                        "--import-mode=",
                        "--junitxml=",
                        "--junit-xml=",
                        "-W",
                        "--log-",
                    ]
                    .iter()
                    .any(|p| s.starts_with(p))
                {
                    i += 1;
                } else {
                    return false;
                }
            }
            true
        }
        RunnerKind::Unittest => {
            post_dd.is_empty()
                && pre_dd.iter().all(|a| {
                    a.to_str().is_some_and(|s| {
                        matches!(
                            s,
                            "-m" | "unittest"
                                | "discover"
                                | "-v"
                                | "--verbose"
                                | "-q"
                                | "--quiet"
                                | "-f"
                                | "--failfast"
                                | "-c"
                                | "--catch"
                                | "-b"
                                | "--buffer"
                        )
                    })
                })
        }
        RunnerKind::Vitest | RunnerKind::Jest => {
            if !post_dd.is_empty() {
                return false;
            }
            let mut i = 0usize;
            while i < pre_dd.len() {
                let Some(s) = pre_dd[i].to_str() else { return false };
                if matches!(
                    s,
                    "--reporter"
                        | "--reporters"
                        | "--maxWorkers"
                        | "-w"
                        | "--pool"
                        | "--bail"
                        | "--testTimeout"
                        | "--hookTimeout"
                ) {
                    i += 2;
                } else if matches!(
                    s,
                    "run"
                        | "--watchAll=false"
                        | "--no-watch"
                        | "--watch=false"
                        | "--ci"
                        | "--color"
                        | "--no-color"
                        | "--runInBand"
                        | "-i"
                        | "--silent"
                        | "--verbose"
                        | "--passWithNoTests"
                        | "--detectOpenHandles"
                        | "--forceExit"
                        | "--noStackTrace"
                        | "--coverage"
                ) || [
                    "--color=",
                    "--reporter=",
                    "--reporters=",
                    "--maxWorkers=",
                    "--pool=",
                    "--bail=",
                    "--coverage.",
                    "--coverage=",
                ]
                .iter()
                .any(|p| s.starts_with(p))
                {
                    i += 1;
                } else {
                    return false;
                }
            }
            true
        }
        RunnerKind::GoTest => {
            if !post_dd.is_empty() || !pre_dd.iter().any(|a| a.to_str() == Some("./...")) {
                return false;
            }
            let mut i = 0usize;
            while i < pre_dd.len() {
                let Some(s) = pre_dd[i].to_str() else { return false };
                if matches!(
                    s,
                    "-count"
                        | "--count"
                        | "-parallel"
                        | "--parallel"
                        | "-p"
                        | "-timeout"
                        | "--timeout"
                        | "-coverprofile"
                        | "--coverprofile"
                        | "-covermode"
                        | "--covermode"
                        | "-vet"
                        | "--vet"
                        | "-shuffle"
                        | "--shuffle"
                ) {
                    i += 2;
                } else if matches!(
                    s,
                    "test" | "./..." | "-v" | "-race" | "-failfast" | "-cover" | "-fullpath"
                ) || [
                    "-count=",
                    "--count=",
                    "-parallel=",
                    "--parallel=",
                    "-p=",
                    "-timeout=",
                    "--timeout=",
                    "-coverprofile=",
                    "--coverprofile=",
                    "-covermode=",
                    "--covermode=",
                    "-vet=",
                    "--vet=",
                    "-shuffle=",
                    "--shuffle=",
                ]
                .iter()
                .any(|p| s.starts_with(p))
                {
                    i += 1;
                } else {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Runs a typed command as is. `None` has the same meaning as in `try_execute_suite`.
fn run_explicit_distilled_scoped(
    ws: &WorkspaceIdentity,
    cmd_and_args: &[OsString],
    changed_opt: Option<&[String]>,
    explicit_scope: &[String],
    must_run: Option<&[String]>,
) -> Option<i32> {
    let Some((head, tail)) = cmd_and_args.split_first() else { return Some(1) };
    let tool_name = head.to_string_lossy();
    let resolved = match resolve_real_tool(&tool_name) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return Some(127);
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
    if let Some(targets) = must_run {
        let mut ran = RanTests::default();
        if out.exit_code == 0 {
            ran.absorb(kind, out.run_id.as_deref());
        }
        if is_missing_test_exit(kind, out.exit_code)
            || (out.exit_code == 0 && !ran.covers(kind, targets))
        {
            return None;
        }
    }
    let full = explicit_scope.is_empty()
        && is_full_suite_invocation(kind, eff_args, &ws.worktree_root, is_at_worktree_root(ws));
    if !out.coalesced
        || (out.exit_code == 0 && full)
        || (out.exit_code != 0 && !out.failed_targets.is_empty())
    {
        let rtag = runner_tag_for(kind, eff_tool);
        let derived: Vec<String>;
        let scope_ref: &[String] = if !explicit_scope.is_empty() || full {
            explicit_scope
        } else {
            derived = eff_args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            &derived
        };
        let cofail_files = if out.coalesced { &[] } else { changed_opt.unwrap_or(&[]) };
        persist_run_learnings(ws, &rtag, &out, cofail_files, full, scope_ref);
    }
    Some(out.exit_code)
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
    if matches!(
        kind,
        RunnerKind::CargoCheck
            | RunnerKind::PythonCheck
            | RunnerKind::JsCheck
            | RunnerKind::GoCheck
            | RunnerKind::Generic
    ) {
        return;
    }
    let Some(ws) = WorkspaceIdentity::resolve(None) else { return };
    let launcher_scoped = launcher_narrows_scope(tool_name, args);
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(tool_name, args);
    let full = is_full_suite_invocation(
        kind,
        eff_args,
        &ws.worktree_root,
        !launcher_scoped && is_at_worktree_root(&ws),
    );
    if out.coalesced
        && !(out.exit_code == 0 && full)
        && !(out.exit_code != 0 && !out.failed_targets.is_empty())
    {
        return;
    }
    let rtag = runner_tag_for(kind, eff_tool);
    let changed = match (!out.coalesced && ws.is_git && out.exit_code != 0)
        .then(|| current_git_changes(&ws.worktree_root))
    {
        Some(GitChanges::Changed(c)) => c,
        _ => Vec::new(),
    };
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
fn launcher_narrows_scope(tool_name: &str, args: &[OsString]) -> bool {
    let base = crate::cli::tool_basename(tool_name);
    if !matches!(
        base.to_ascii_lowercase().as_str(),
        "uv" | "uvx" | "pnpm" | "yarn" | "npm" | "bun" | "env"
    ) {
        return false;
    }
    const SCOPING_FLAGS: &[&str] = &[
        "--directory",
        "--project",
        "--package",
        "-C",
        "--dir",
        "--cwd",
        "--filter",
        "-F",
        "--workspace",
        "-w",
        "--chdir",
    ];
    const OTHER_VAL_FLAGS: &[&str] = &[
        "--cache-dir",
        "--config-file",
        "-c",
        "--color",
        "--python",
        "-p",
        "--with",
        "--with-editable",
        "--with-requirements",
        "--from",
        "--index",
        "--index-url",
        "-i",
        "--env-file",
        "-u",
        "--unset",
        "--argv0",
        "-a",
    ];
    let mut skip_next = false;
    for a in args {
        let Some(s) = a.to_str() else {
            skip_next = false;
            continue;
        };
        if skip_next {
            skip_next = false;
            continue;
        }
        if s == "--" {
            break;
        }
        let flag = s.split('=').next().unwrap_or(s);
        if SCOPING_FLAGS.contains(&flag) {
            return true;
        }
        if !s.contains('=') && OTHER_VAL_FLAGS.contains(&s) {
            skip_next = true;
            continue;
        }
        // Stop once we reach the inner tool name itself so inner runner flags (e.g. `vitest -w`) don't trigger!
        if !s.starts_with('-')
            && !s.contains('=')
            && !matches!(s, "run" | "exec" | "dlx" | "x" | "tool")
        {
            break;
        }
    }
    false
}

#[inline]
fn target_in_scope(target: &str, executed_scope: &[String]) -> bool {
    let t_file = target.split("::").next().unwrap_or(target);
    executed_scope.iter().any(|ex| {
        let ex_norm = ex.strip_prefix("./").unwrap_or(ex.as_str());
        ex_norm == t_file || ex_norm == target
    })
}

/// The failures still recorded for `runner_tag` itself (not another runner of its language).
fn load_failed_targets(ws: &WorkspaceIdentity, runner_tag: &str) -> Vec<String> {
    load_last_failed(&ws.worktree_id)
        .into_iter()
        .find(|lf| lf.runner_tag == runner_tag)
        .map_or_else(Vec::new, |lf| lf.targets)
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
        } else {
            let prev = load_failed_targets(ws, runner_tag);
            if !prev.is_empty() {
                let rem: Vec<String> =
                    prev.into_iter().filter(|t| !target_in_scope(t, executed_scope)).collect();
                save_last_failed(&ws.worktree_id, runner_tag, &rem);
            }
        }
        return;
    }
    if !out.failed_targets.is_empty() {
        let mut combined = out.failed_targets.clone();
        if !full_scope {
            for old in load_failed_targets(ws, runner_tag) {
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
    /// Every walked source file, sorted.
    files: Vec<String>,
    reverse_deps: HashMap<String, Vec<String>>,
    cargo: CargoLayout,
    go_modules: Vec<(String, String)>,
    js_package_dirs: Vec<String>,
    /// Documents named by a test or compiled into a crate; `*` stands for any of them.
    doc_mentions: HashSet<String>,
    /// Imports exist that this scanner cannot follow, so "nothing imports it" proves nothing.
    python_opaque: bool,
    js_opaque: bool,
}

impl RepoGraph {
    fn has_file(&self, rel: &str) -> bool {
        self.files.binary_search_by(|f| f.as_str().cmp(rel)).is_ok()
    }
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
    let graph = build_or_load_repo_graph(ws, prewalked, stat_cache, seeds);
    bfs_reverse_reachability(&graph, seeds)
}

/// `changed` files that are gone from disk still resolve, so whatever imported them is found.
fn build_or_load_repo_graph(
    ws: &WorkspaceIdentity,
    prewalked: Option<&[(String, fs::Metadata)]>,
    caller_stat_cache: Option<&mut WorktreeStatCache>,
    changed: &[String],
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
    let mut all_files_set: HashSet<String> =
        changed.iter().filter(|c| detect_file_lang(c).is_some()).cloned().collect();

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

        all_files_set.insert(rel.clone());
        file_entries.push((rel.as_str(), lang, bhash));
    }

    if save_stat_locally {
        stat_cache.save_if_dirty(&ws.worktree_id);
    }

    let mut go_dir_files: HashMap<String, Vec<String>> = HashMap::new();
    for rel in all_files_set.iter().filter(|f| f.ends_with(".go")) {
        go_dir_files.entry(parent_dir_str(rel).to_string()).or_default().push(rel.clone());
    }
    let has_lang = |l| file_entries.iter().any(|&(_, lang, _)| lang == l);
    let cargo = if root.join("Cargo.toml").is_file() {
        discover_cargo_layout(root, walked)
    } else {
        CargoLayout::default()
    };
    let js =
        if has_lang(Lang::JsTs) { JsLayout::discover(root, walked) } else { JsLayout::default() };
    let go_modules =
        if has_lang(Lang::Go) { discover_go_modules(root, walked) } else { Vec::new() };
    let resolver = ImportResolver {
        all_files: &all_files_set,
        lower_map: OnceLock::new(),
        py_tops: index_python_roots(root, walked, &all_files_set),
        go_dir_files: &go_dir_files,
        go_modules: &go_modules,
        cargo_packages: &cargo.packages,
        js: &js,
    };

    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::with_capacity(file_entries.len());
    let mut files = Vec::with_capacity(file_entries.len());
    let mut doc_mentions = HashSet::new();
    let (mut python_opaque, mut js_opaque) = (false, js.unreadable_config);

    for &(importer, lang, bhash) in &file_entries {
        files.push(importer.to_string());
        if lang == Lang::Python {
            let mut pdir = parent_dir_str(importer);
            while !pdir.is_empty() {
                for init_cand in [format!("{pdir}/__init__.py"), format!("{pdir}/__init__.pyi")] {
                    if init_cand != importer && all_files_set.contains(&init_cand) {
                        reverse_deps.entry(init_cand).or_default().push(importer.to_string());
                    }
                }
                pdir = parent_dir_str(pdir);
            }
        }
        if lang == Lang::JsTs
            && js.packages.len() > 1
            && let Some(pkg) = js.named_package_of(importer)
        {
            // Importing a workspace package by name can reach any of its files.
            reverse_deps.entry(importer.to_string()).or_default().push(js_package_node(&pkg.dir));
        }
        let is_test = is_test_file(lang, importer) || in_test_dir(importer);
        for spec in index.get(bhash, lang.as_u8()).unwrap_or_default() {
            if let Some(doc) = spec.strip_prefix(DOC_MENTION) {
                if is_test || (lang == Lang::Rust && !matches!(doc, "*" | "docs/")) {
                    doc_mentions.insert(doc.to_string());
                }
                continue;
            }
            let targets = if spec == DYNAMIC_IMPORT {
                Vec::new()
            } else {
                resolver.resolve(lang, importer, spec)
            };
            if targets.is_empty() {
                python_opaque |= lang == Lang::Python && spec == DYNAMIC_IMPORT;
                js_opaque |= lang == Lang::JsTs && js.looks_internal(spec);
            }
            for target in targets {
                reverse_deps.entry(target).or_default().push(importer.to_string());
            }
        }
    }

    index.save_if_dirty(&ws.common_id);
    let js_package_dirs = js.packages.into_iter().map(|p| p.dir).collect();
    RepoGraph {
        files,
        reverse_deps,
        cargo,
        go_modules,
        js_package_dirs,
        doc_mentions,
        python_opaque,
        js_opaque,
    }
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
        } else if !is_untested_doc(graph, c) {
            return SelectionPlan::FullSuite;
        }
    }
    // A source file the walk skipped (inside `dist/`, a dot folder...) has no known dependents.
    let is_unscanned =
        |c: &String| detect_file_lang(c).is_some() && !graph.has_file(c) && root.join(c).exists();
    if code_changed.iter().any(is_unscanned) {
        return SelectionPlan::FullSuite;
    }
    if code_changed.is_empty() {
        return SelectionPlan::RunNothing;
    }

    match suite.lang {
        Lang::Rust => select_rust_crates(root, suite.manifest_dir.as_deref(), graph, &code_changed),
        Lang::Go if suite.manifest_dir.is_some() => SelectionPlan::FullSuite,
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

            let opaque = match suite.lang {
                Lang::Python => graph.python_opaque,
                _ => graph.js_opaque || graph.js_package_dirs.len() > 1,
            };
            if opaque {
                let tested = files_reaching(graph, &all_tests);
                let untraced = code_changed.iter().filter(|c| {
                    detect_file_lang(c) == Some(suite.lang) && !tested.contains(c.as_str())
                });
                for c in untraced {
                    // `ends_with("conftest.py")` files were already mapped to their folder's tests.
                    if base_name(c) == "conftest.py" {
                        continue;
                    }
                    let pkg = graph.js_package_dirs.iter().find(|d| path_in_dir(c, d));
                    let before = affected.len();
                    if let Some(dir) = pkg.filter(|d| !d.is_empty()) {
                        affected.extend(all_tests.iter().filter(|t| path_in_dir(t, dir)).cloned());
                    }
                    if affected.len() == before {
                        return SelectionPlan::FullSuite;
                    }
                }
            }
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
    let graph = build_or_load_repo_graph(ws, None, None, changed);
    let mut all_tests: Vec<String> =
        graph.files.iter().filter(|f| is_test_file(suite.lang, f)).cloned().collect();
    if all_tests.len() <= 1 {
        return None;
    }
    let last_failed_files: HashSet<String> = load_last_failed(&ws.worktree_id)
        .into_iter()
        .filter(|lf| lf.runner_tag == suite.runner_tag)
        .flat_map(|lf| lf.targets)
        .filter(|t| t != WILDCARD_FAILED_SENTINEL)
        .map(|t| t.split("::").next().unwrap_or(&t).to_string())
        .collect();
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
    visited.retain(|v| !v.starts_with(JS_PACKAGE_NODE));
    visited
}

/// Everything `tests` depend on, directly or not (the tests themselves included).
fn files_reaching<'a>(graph: &'a RepoGraph, tests: &'a [String]) -> HashSet<&'a str> {
    let mut imports: HashMap<&str, Vec<&str>> = HashMap::new();
    for (target, importers) in &graph.reverse_deps {
        for imp in importers {
            imports.entry(imp).or_default().push(target);
        }
    }
    let mut seen: HashSet<&str> = tests.iter().map(String::as_str).collect();
    let mut stack: Vec<&str> = seen.iter().copied().collect();
    while let Some(cur) = stack.pop() {
        for &next in imports.get(cur).into_iter().flatten() {
            if seen.insert(next) {
                stack.push(next);
            }
        }
    }
    seen
}

fn select_rust_crates(
    root: &Path,
    manifest_dir: Option<&Path>,
    graph: &RepoGraph,
    changed: &[String],
) -> SelectionPlan {
    let ws_cargo_dir = manifest_dir.unwrap_or(root);
    let rel_prefix =
        manifest_dir.and_then(|d| d.strip_prefix(root).ok()).and_then(|p| p.to_str()).unwrap_or("");
    if changed.iter().any(|c| {
        c == "Cargo.toml"
            || c == "Cargo.lock"
            || (!rel_prefix.is_empty()
                && (c == &format!("{rel_prefix}/Cargo.toml")
                    || c == &format!("{rel_prefix}/Cargo.lock")))
            || graph.cargo.opaque_dirs.iter().any(|d| path_in_dir(c, d))
    }) {
        return SelectionPlan::FullSuite;
    }
    let packages = &graph.cargo.packages;
    if packages.len() <= 1 {
        if !changed.is_empty()
            && !fs::read_to_string(ws_cargo_dir.join("Cargo.toml"))
                .is_ok_and(|t| t.contains("[[test]]"))
        {
            let tests_prefix = if rel_prefix.is_empty() {
                "tests/".to_string()
            } else {
                format!("{rel_prefix}/tests/")
            };
            let reachable = bfs_reverse_reachability(graph, changed);
            let mut stems = Vec::new();
            let mut all_top_integ = true;
            for c in reachable.iter().chain(changed.iter()) {
                if let Some(rest) = c.strip_prefix(&tests_prefix)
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
                        f.strip_prefix(&tests_prefix).is_some_and(|r| {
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

    let reachable = bfs_reverse_reachability(graph, changed);
    let mut affected_pkgs: Vec<&str> = Vec::new();
    for path in reachable.iter().chain(changed.iter()) {
        if graph.cargo.excludes.iter().any(|ex| path_in_dir(path, ex)) {
            continue;
        }
        let Some((_, pkg)) = lookup_cargo_pkg_entry(packages, path) else {
            return SelectionPlan::FullSuite;
        };
        if !affected_pkgs.contains(&pkg) {
            affected_pkgs.push(pkg);
        }
    }
    // Macros, re-exports and fully qualified paths need no `use`, so manifests decide who depends.
    let mut next = 0;
    while next < affected_pkgs.len() {
        for dep in graph.cargo.dependents.get(affected_pkgs[next]).into_iter().flatten() {
            if !affected_pkgs.contains(&dep.as_str()) {
                affected_pkgs.push(dep);
            }
        }
        next += 1;
    }
    affected_pkgs.sort_unstable();
    if affected_pkgs.is_empty() || affected_pkgs.len() >= packages.len() {
        return SelectionPlan::FullSuite;
    }
    let skipped = packages.len() - affected_pkgs.len();
    let extra_args =
        affected_pkgs.into_iter().flat_map(|p| ["-p".into(), OsString::from(p)]).collect();
    SelectionPlan::Narrowed { extra_args, skipped_count: skipped }
}

#[derive(Default)]
struct CargoLayout {
    /// `(folder, package name)`, deepest folder first.
    packages: Vec<(String, String)>,
    excludes: Vec<String>,
    /// Folders whose crates may or may not belong to the workspace; a change there runs everything.
    opaque_dirs: Vec<String>,
    /// Package name -> packages whose manifest depends on it.
    dependents: HashMap<String, Vec<String>>,
}

/// Discovers Cargo workspace members directly from pre-walked `Cargo.toml` entries (`0` extra walk!).
fn discover_cargo_layout(root: &Path, walked: &[(String, fs::Metadata)]) -> CargoLayout {
    let nested_dir = resolve_manifest_dir(root, "Cargo.toml").flatten();
    let nested_rel = nested_dir
        .as_deref()
        .and_then(|d| d.strip_prefix(root).ok())
        .and_then(|p| p.to_str())
        .unwrap_or("");
    let ws_cargo = nested_dir.as_deref().unwrap_or(root).join("Cargo.toml");
    let root_txt = fs::read_to_string(ws_cargo).unwrap_or_default();
    let list = |key| -> Vec<String> {
        toml_string_list(&root_txt, "[workspace]", key)
            .iter()
            .map(|p| p.trim_start_matches("./").trim_matches('/').to_string())
            .filter(|p| !p.is_empty())
            .map(|p| if nested_rel.is_empty() { p } else { format!("{nested_rel}/{p}") })
            .collect()
    };
    let members = list("members");
    let (glob_excludes, excludes): (Vec<_>, Vec<_>) =
        list("exclude").into_iter().partition(|e| e.contains('*'));
    let mut layout = CargoLayout { excludes, ..CargoLayout::default() };
    let mut manifests = Vec::new();
    for (rel, _) in walked {
        let Some(dir) =
            (rel == "Cargo.toml").then_some("").or_else(|| rel.strip_suffix("/Cargo.toml"))
        else {
            continue;
        };
        if layout.excludes.iter().any(|ex| path_in_dir(dir, ex)) {
            continue;
        }
        let looks_like_test_data = dir.split('/').any(|seg| {
            is_fixture_segment(seg) || matches!(seg, "tests" | "test" | "examples" | "benches")
        });
        if glob_excludes.iter().any(|g| glob_covers(g, dir))
            || (looks_like_test_data && !members.iter().any(|m| glob_match(m, dir)))
        {
            layout.opaque_dirs.push(dir.to_string());
            continue;
        }
        if let Ok(txt) = fs::read_to_string(root.join(rel))
            && let Some(name) = parse_cargo_pkg_name(&txt)
        {
            manifests.push((name.clone(), manifest_dependency_words(&txt, false)));
            layout.packages.push((dir.to_string(), name));
        }
    }
    // `[workspace.dependencies] short = { package = "long" }` lets members write just `short`.
    let renames: Vec<HashSet<String>> = root_txt
        .lines()
        .filter(|l| l.contains("package"))
        .map(|l| manifest_dependency_words(&format!("[dependencies]\n{l}"), true))
        .collect();
    for (_, name) in &layout.packages {
        let id = name.replace('-', "_");
        let aliases: Vec<&HashSet<String>> = renames.iter().filter(|r| r.contains(&id)).collect();
        let users: Vec<String> = manifests
            .iter()
            .filter(|(user, words)| {
                user != name
                    && (words.contains(&id) || aliases.iter().any(|a| !a.is_disjoint(words)))
            })
            .map(|(user, _)| user.clone())
            .collect();
        layout.dependents.insert(name.clone(), users);
    }
    layout.packages.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    layout
}

/// Every word in a manifest's dependency tables (keys, `package = "..."` renames, paths), with `-`
/// as `_`. A superset of the real dependencies: an extra word can only select an extra crate.
fn manifest_dependency_words(toml_txt: &str, names_only: bool) -> HashSet<String> {
    let mut words = HashSet::new();
    let mut in_deps = false;
    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or(line).trim();
        if t.starts_with('[') && t.ends_with(']') && !t.contains('=') {
            in_deps = t.contains("dependencies") && !t.starts_with("[workspace");
        }
        if in_deps {
            words.extend(
                t.split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_')))
                    .filter(|w| !w.is_empty())
                    .map(|w| w.replace('-', "_")),
            );
        }
    }
    if names_only {
        for generic in
            ["dependencies", "package", "path", "version", "features", "workspace", "true", "false"]
        {
            words.remove(generic);
        }
        words.retain(|w| !w.starts_with(|c: char| c.is_ascii_digit()));
    }
    words
}

/// `*` matches within one path segment, `**` across segments.
fn glob_match(pat: &str, path: &str) -> bool {
    let Some((head, rest)) = pat.split_once('*') else { return pat == path };
    let Some(tail) = path.strip_prefix(head) else { return false };
    let (rest, crosses) = rest.strip_prefix('*').map_or((rest, false), |r| (r, true));
    tail.char_indices()
        .map(|(i, c)| (i, c == '/'))
        .chain([(tail.len(), true)])
        .scan(false, |stop, (i, is_sep)| {
            let done = std::mem::replace(stop, *stop || (is_sep && !crosses));
            (!done).then_some(i)
        })
        .any(|i| glob_match(rest, &tail[i..]))
}

/// Whether `dir` or one of its parent folders matches `pat`.
fn glob_covers(pat: &str, dir: &str) -> bool {
    dir.match_indices('/').map(|(i, _)| i).chain([dir.len()]).any(|i| glob_match(pat, &dir[..i]))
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

/// The strings of `key = ["a", "b"]` (or `key = "a"`) inside one TOML table, over any line breaks.
fn toml_string_list(toml_txt: &str, table: &str, key: &str) -> Vec<String> {
    let (mut in_table, mut collecting, mut out) = (false, false, Vec::new());
    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or(line).trim();
        let values = if collecting {
            t
        } else if t.starts_with('[') {
            in_table = t == table;
            continue;
        } else if in_table
            && let Some(rhs) = t.strip_prefix(key).and_then(|r| r.trim_start().strip_prefix('='))
        {
            collecting = rhs.contains('[');
            rhs
        } else {
            continue;
        };
        out.extend(values.split(['"', '\'']).skip(1).step_by(2).map(str::to_string));
        if values.contains(']') {
            collecting = false;
        }
    }
    out
}

fn select_go_packages(root: &Path, graph: &RepoGraph, changed: &[String]) -> SelectionPlan {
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
        if !f.ends_with(".go") {
            return SelectionPlan::FullSuite;
        }
        let dir = parent_dir_str(f);
        // A folder that lost its last Go file is no longer a package.
        if all_go_dirs.contains(dir) {
            affected_dirs.push(dir.to_string());
        }
    }
    if !root.join("go.work").is_file() {
        // `go test` in the root module refuses packages of a nested one.
        let is_nested = |d: &str| {
            graph.go_modules.iter().any(|(_, m)| {
                !m.is_empty() && path_in_dir(d, m) && root.join(m).join("go.mod").is_file()
            })
        };
        let before = affected_dirs.len();
        affected_dirs.retain(|d| !is_nested(d));
        if affected_dirs.len() < before {
            eprintln!(
                "ztest quick: warning: changes reach a nested Go module; run its tests from its own folder"
            );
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
        (Lang::Python, &["py", "pyi"]),
        (Lang::JsTs, &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"]),
        (Lang::Go, &["go"]),
    ];
    BY_EXT.into_iter().find(|(_, exts)| has_ext(rel_path, exts)).map(|(lang, _)| lang)
}

fn base_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn is_test_file(lang: Lang, rel: &str) -> bool {
    let base = base_name(rel);
    let mut dirs = parent_dir_str(rel).split('/');
    match lang {
        Lang::Python => {
            base.ends_with(".py")
                && (base.starts_with("test_")
                    || base.ends_with("_test.py")
                    || base == "tests.py"
                    || (base.starts_with("check_") && dirs.any(|d| matches!(d, "test" | "tests"))))
        }
        Lang::JsTs => {
            if detect_file_lang(base) != Some(Lang::JsTs) || base.contains(".d.") {
                return false;
            }
            let named = [".test.", ".tests.", ".spec.", ".cy."].iter().any(|k| base.contains(k));
            let in_dunder_tests = if parent_dir_str(rel).ends_with("__tests__") {
                !base.starts_with("setup.")
            } else {
                dirs.any(|seg| seg == "__tests__")
                    && !["helper", "setup", "fixture", "mock", "util"]
                        .iter()
                        .any(|k| base.to_ascii_lowercase().contains(k))
            };
            named || in_dunder_tests
        }
        Lang::Go => base.ends_with("_test.go"),
        Lang::Rust => dirs.any(|d| d == "tests"),
    }
}

const GLOBAL_CFG_NAMES: &[&str] = &[
    "pytest.ini",
    "pyproject.toml",
    "tox.ini",
    "setup.cfg",
    "setup.py",
    "sitecustomize.py",
    "usercustomize.py",
    "package.json",
    "build.rs",
    "rust-toolchain.toml",
    "rust-toolchain",
];

const GLOBAL_SETUP_PREFIXES: &[&str] = &[
    ".env",
    "vitest.setup.",
    "jest.setup.",
    "setupTests.",
    "setupFiles",
    "globalSetup.",
    "globalTeardown.",
];

/// Files every test may depend on without importing them. A nested `conftest.py` is not one of
/// them: it only reaches its own folder.
fn is_global_config_or_fixture(rel: &str) -> bool {
    let base = base_name(rel);
    let stem = base.rsplit_once('.').map_or(base, |(stem, _)| stem);
    let is_code_config = detect_file_lang(base) == Some(Lang::JsTs)
        && (stem.ends_with(".config") || stem.ends_with(".conf"));
    let is_rc_file = base.starts_with('.')
        && (stem.ends_with("rc") || base.ends_with("rc"))
        && (base == stem || has_ext(base, &["js", "cjs", "mjs", "ts", "json", "yaml", "yml"]));
    rel == "conftest.py"
        || GLOBAL_CFG_NAMES.contains(&base)
        || GLOBAL_SETUP_PREFIXES.iter().any(|p| base.starts_with(p))
        || is_code_config
        || is_rc_file
        || is_js_tool_config(base)
        || in_fixture_dir(rel)
}

fn is_fixture_segment(seg: &str) -> bool {
    matches!(
        seg,
        "fixture"
            | "fixtures"
            | "__fixtures__"
            | "__mocks__"
            | "testdata"
            | "snapshots"
            | "__snapshots__"
            | "golden"
    )
}

fn in_fixture_dir(rel: &str) -> bool {
    parent_dir_str(rel).split('/').any(is_fixture_segment)
}

fn in_test_dir(rel: &str) -> bool {
    base_name(rel) == "conftest.py"
        || parent_dir_str(rel)
            .split('/')
            .any(|s| matches!(s, "test" | "tests" | "__tests__") || is_fixture_segment(s))
}

/// Prose no test reads. Images, data files and Markdown inside source folders are often loaded by
/// the code under test, so they are not in this group.
fn is_untested_doc(graph: &RepoGraph, rel: &str) -> bool {
    if in_test_dir(rel) {
        return false;
    }
    let base = base_name(rel);
    let in_docs = rel.starts_with("docs/") || rel.starts_with("doc/");
    let is_doc = base == ".gitignore"
        || is_project_doc_name(base)
        || (has_ext(base, &["md", "rst"]) && (in_docs || !rel.contains('/')));
    is_doc
        && !graph.doc_mentions.contains(base)
        && !graph.doc_mentions.contains("*")
        && !(in_docs && graph.doc_mentions.contains("docs/"))
}

fn is_project_doc_name(base: &str) -> bool {
    let (stem, ext) = base.split_once('.').unwrap_or((base, "md"));
    matches!(ext, "md" | "rst" | "txt")
        && matches!(
            stem,
            "README"
                | "CHANGELOG"
                | "CHANGES"
                | "LICENSE"
                | "LICENCE"
                | "COPYING"
                | "NOTICE"
                | "AUTHORS"
                | "CONTRIBUTING"
                | "SECURITY"
                | "CODE_OF_CONDUCT"
        )
}

/// Marks an import whose target is computed at run time.
const DYNAMIC_IMPORT: &str = "dyn:";
/// Prefixes the base name of a document that appears in a string literal.
const DOC_MENTION: &str = "doc:";

fn extract_imports_for_lang(lang: Lang, bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    match lang {
        Lang::Python => extract_python_imports(&text, &mut out),
        Lang::JsTs => extract_jsts_imports(&text, &mut out),
        Lang::Rust => extract_rust_imports(&text, &mut out),
        Lang::Go => extract_go_imports(&text, &mut out),
    }
    extract_doc_mentions(&text, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

fn extract_doc_mentions(text: &str, out: &mut Vec<String>) {
    for line in text.lines() {
        let is_embed = line.starts_with("//go:embed");
        let is_quote = |c: char| matches!(c, '"' | '\'' | '`') || (is_embed && c == ' ');
        if !line.contains(is_quote) {
            continue;
        }
        for lit in line.split(is_quote).skip(1) {
            let base = base_name(lit);
            if has_ext(base, &["md", "rst"]) && base.contains(['*', '{', '$', '%'])
                || matches!(base, ".md" | ".rst")
            {
                out.push(format!("{DOC_MENTION}*"));
            } else if has_ext(base, &["md", "rst"]) || is_project_doc_name(base) {
                out.push(format!("{DOC_MENTION}{base}"));
            } else if lit == "docs" || lit.starts_with("docs/") {
                out.push(format!("{DOC_MENTION}docs/"));
            }
        }
    }
}

fn extract_python_imports(text: &str, out: &mut Vec<String>) {
    let mut lines = text.lines().map(|l| l.split('#').next().unwrap_or(l).trim());
    while let Some(line) = lines.next() {
        // `try: import x` and `a = 1; import x` put the statement after other code.
        for part in line.split(';') {
            let part = part.trim();
            let stmt = part.rsplit_once(": ").map_or(part, |(_, tail)| tail.trim());
            let is_import = stmt.starts_with("import ")
                || (stmt.starts_with("from") && find_import_keyword(stmt).is_some())
                || (stmt.starts_with("from") && stmt.ends_with('\\'));
            if !is_import {
                continue;
            }
            let mut full = stmt.to_string();
            while full.ends_with('\\') || (full.contains('(') && !full.contains(')')) {
                if full.ends_with('\\') {
                    full.pop();
                }
                let Some(more) = lines.next() else { break };
                full.push(' ');
                full.push_str(more);
            }
            parse_python_import_stmt(&full, out);
        }
    }
    for marker in ["import_module(", "__import__("] {
        for (i, _) in text.match_indices(marker) {
            out.push(match extract_quoted_literal(&text[i + marker.len()..]) {
                Some(m) if !m.starts_with('.') => m,
                _ => DYNAMIC_IMPORT.to_string(),
            });
        }
    }
    // `mock.patch("pkg.mod.name")` imports `pkg.mod` by itself.
    for (i, m) in text.match_indices("patch(") {
        out.extend(extract_quoted_literal(&text[i + m.len()..]).filter(|p| p.contains('.')));
    }
    for (i, m) in text.match_indices("pytest_plugins") {
        let Some(rhs) = text[i + m.len()..].trim_start().strip_prefix('=') else { continue };
        let rhs = rhs.trim_start();
        let end = if rhs.starts_with(['[', '(']) { rhs.find([']', ')']) } else { rhs.find('\n') };
        let names = rhs[..end.unwrap_or(rhs.len())].split(['"', '\'']).skip(1).step_by(2);
        let before = out.len();
        out.extend(names.filter(|n| !n.is_empty()).map(str::to_string));
        if out.len() == before {
            out.push(DYNAMIC_IMPORT.to_string());
        }
    }
}

/// Where the `import` keyword of a `from x import y` statement starts.
fn find_import_keyword(stmt: &str) -> Option<usize> {
    stmt.match_indices("import").map(|(i, _)| i).find(|&i| {
        stmt[..i].ends_with([' ', '\t', '.'])
            && stmt[i + 6..].chars().next().is_none_or(|c| c.is_whitespace() || "(*\\".contains(c))
    })
}

fn parse_python_import_stmt(stmt: &str, out: &mut Vec<String>) {
    if let Some(names) = stmt.strip_prefix("import ") {
        let first_word = |part: &str| part.split_whitespace().next().map(str::to_string);
        out.extend(names.split(',').filter_map(first_word));
        return;
    }
    let Some(at) = find_import_keyword(stmt) else { return };
    let module = stmt["from".len()..at].trim();
    if module.is_empty() || module.contains(char::is_whitespace) {
        return;
    }
    out.push(module.to_string());
    for item in stmt[at + 6..].split(['(', ')', ',']) {
        let sym = item.split_whitespace().next().unwrap_or("");
        if !sym.is_empty() && sym != "*" {
            let dot = if module.ends_with('.') { "" } else { "." };
            out.push(format!("{module}{dot}{sym}"));
        }
    }
}

/// What can stand right before a module path in JS/TS. `ock(` covers `mock(`, `doMock(`, `unmock(`.
const JS_IMPORT_MARKERS: &[&str] =
    &["from", "import", "require", "ock(", "Actual(", "resolve(", "URL(", "Worker(", "path="];

/// Works on the whole text, so line breaks, comments and minified code need no special handling. A
/// match inside a comment or a string only adds an edge.
fn extract_jsts_imports(text: &str, out: &mut Vec<String>) {
    for marker in JS_IMPORT_MARKERS {
        for (i, _) in text.match_indices(marker) {
            let after = skip_js_space(&text[i + marker.len()..]);
            let call = matches!(*marker, "import" | "require")
                .then(|| after.strip_prefix('(').map(skip_js_space))
                .flatten();
            match extract_quoted_literal(call.unwrap_or(after)) {
                Some(s) if !s.contains("${") => out.push(s),
                _ if call.is_some_and(|c| !c.starts_with(')')) => {
                    out.push(DYNAMIC_IMPORT.to_string());
                }
                _ => {}
            }
        }
    }
    if text.contains("import.meta.glob") || text.contains("require.context(") {
        out.push(DYNAMIC_IMPORT.to_string());
    }
}

/// Skips whitespace and comments (`import(/* webpackChunkName: "x" */ "./x")`).
fn skip_js_space(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let end = if s.starts_with("/*") {
            s.find("*/").map(|i| i + 2)
        } else if s.starts_with("//") {
            s.find('\n')
        } else {
            None
        };
        let Some(end) = end else { return s };
        s = &s[end..];
    }
}

fn extract_rust_imports(text: &str, out: &mut Vec<String>) {
    // Comments may sit inside a multi-line `use`.
    let code: Vec<&str> = text.lines().map(|l| l.split("//").next().unwrap_or(l)).collect();
    let code = code.join("\n");
    let after_word = |word: &'static str| {
        code.match_indices(word).filter_map(|(i, w)| {
            let glued = code[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_');
            let rest = &code[i + w.len()..];
            (!glued && rest.starts_with(|c: char| c.is_whitespace() || c == ':')).then_some(rest)
        })
    };
    for rest in after_word("use") {
        let Some(tree) = rest.find(';').map(|end| &rest[..end]) else { continue };
        if tree.chars().all(|c| c.is_alphanumeric() || c.is_whitespace() || "_:{},*#".contains(c)) {
            let words: Vec<&str> = tree.split_whitespace().collect();
            expand_use_tree("", &words.join(" "), 0, out);
        }
    }
    for rest in after_word("mod") {
        if let Some((name, _)) = rest.split_once(';')
            && !name.trim().is_empty()
            && name.trim().chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '#'))
        {
            out.push(format!("mod:{}", name.trim().trim_start_matches("r#")));
        }
    }
    for rest in after_word("extern crate") {
        let name = rest.trim_start().split(|c: char| !(c.is_alphanumeric() || c == '_')).next();
        out.extend(name.filter(|n| !n.is_empty()).map(|n| format!("use:{n}")));
    }
    // `#[path = "x.rs"]`, also inside `cfg_attr`.
    for (i, m) in text.match_indices("path") {
        if let Some(rhs) = text[i + m.len()..].trim_start().strip_prefix('=') {
            out.extend(
                extract_quoted_literal(rhs)
                    .filter(|p| p.ends_with(".rs"))
                    .map(|p| format!("file:{p}")),
            );
        }
    }
    for marker in ["include!(", "include_str!(", "include_bytes!("] {
        for (i, _) in text.match_indices(marker) {
            let lit = extract_quoted_literal(&text[i + marker.len()..]);
            out.extend(lit.map(|p| format!("file:{p}")));
        }
    }
}

/// Splits `a::{b, c::{self, D as E}}` into `a::b`, `a::c`, `a::c::D`.
fn expand_use_tree(prefix: &str, tree: &str, depth: usize, out: &mut Vec<String>) {
    let tree = tree.trim();
    let Some((head, rest)) = tree.split_once('{') else {
        let leaf = tree.split(" as ").next().unwrap_or(tree);
        let path = format!("{prefix}{leaf}").replace([' ', '#'], "");
        let path = path.trim_start_matches("::");
        let path = path.strip_suffix("::self").unwrap_or(path);
        let root = path.split("::").next().unwrap_or("");
        if !leaf.is_empty() && !matches!(root, "" | "std" | "core" | "alloc") {
            out.push(format!("use:{path}"));
        }
        return;
    };
    if depth > 16 {
        return;
    }
    let inner = rest.rsplit_once('}').map_or(rest, |(inner, _)| inner);
    let prefix = format!("{prefix}{}", head.trim());
    let (mut level, mut start) = (0usize, 0usize);
    for (i, c) in inner.char_indices() {
        match c {
            '{' => level += 1,
            '}' => level = level.saturating_sub(1),
            ',' if level == 0 => {
                expand_use_tree(&prefix, &inner[start..i], depth + 1, out);
                start = i + 1;
            }
            _ => {}
        }
    }
    expand_use_tree(&prefix, &inner[start..], depth + 1, out);
}

fn extract_go_imports(text: &str, out: &mut Vec<String>) {
    let mut in_block = false;
    for line in text.lines() {
        let t = line.trim();
        let specs = if in_block {
            in_block = !t.starts_with(')');
            t
        } else if let Some(rest) = t.strip_prefix("import") {
            in_block = rest.trim_start().starts_with('(') && !rest.contains(')');
            rest
        } else {
            continue;
        };
        // The path may follow a name: `f "x/y"`, `_ "x/y"`.
        let code = if specs.starts_with("//") { "" } else { specs };
        out.extend(code.split(['"', '`']).skip(1).step_by(2).map(str::to_string));
    }
}

fn extract_quoted_literal(s: &str) -> Option<String> {
    let trimmed = s.trim_start();
    let quote = trimmed.chars().next().filter(|&c| matches!(c, '\'' | '"' | '`'))?;
    let rest = &trimmed[quote.len_utf8()..];
    let val = &rest[..rest.find([quote, '\n'])?];
    (!val.is_empty() && rest[val.len()..].starts_with(quote)).then(|| val.to_string())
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
    /// First segment of a Python module -> the source roots that contain it.
    py_tops: HashMap<String, Vec<String>>,
    go_dir_files: &'a HashMap<String, Vec<String>>,
    go_modules: &'a [(String, String)],
    cargo_packages: &'a [(String, String)],
    js: &'a JsLayout,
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
                    self.push_py_module(prefix, &rem, &mut hits);
                } else {
                    let slash = spec.replace('.', "/");
                    let top = slash.split('/').next().unwrap_or("");
                    for root in self.py_tops.get(top).into_iter().flatten() {
                        self.push_py_module(root, &slash, &mut hits);
                    }
                    // A script finds the modules in its own folder.
                    self.push_py_module(imp_dir, &slash, &mut hits);
                }
            }
            Lang::JsTs => {
                // Bundlers accept `./icon.svg?raw`.
                let spec = spec.split('?').next().unwrap_or(spec);
                if spec.starts_with('.') {
                    self.push_js_candidates(&normalize_rel_join(imp_dir, spec), &mut hits);
                    return hits;
                }
                for cand in self.js.alias_targets(spec) {
                    self.push_js_candidates(&cand, &mut hits);
                }
                if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
                    let pkg = self.js.packages.iter().find(|p| path_in_dir(importer, &p.dir));
                    for dir in ["", pkg.map_or("", |p| p.dir.as_str())] {
                        self.push_js_candidates(&join_rel(dir, &format!("src/{rest}")), &mut hits);
                        self.push_js_candidates(&join_rel(dir, rest), &mut hits);
                    }
                }
                if let Some(pkg) = self.js.package_named(js_package_name(spec)) {
                    hits.push(js_package_node(&pkg.dir));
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
                    // A file in `tests/` is its own crate root, so its modules are its siblings.
                    for dir in [base_dir, imp_dir] {
                        self.push_cand(&join_rel(dir, &format!("{m}.rs")), &mut hits);
                        self.push_cand(&join_rel(dir, &format!("{m}/mod.rs")), &mut hits);
                    }
                } else if let Some(f) = spec.strip_prefix("file:") {
                    self.push_cand(&normalize_rel_join(imp_dir, f), &mut hits);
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
                if !self.go_modules.is_empty() {
                    hits.extend(self.go_package_files(spec).into_iter().flatten().cloned());
                    return hits;
                }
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

    /// `go_modules` is sorted longest path first, so a nested module wins over its parent.
    fn go_package_files(&self, spec: &str) -> Option<&Vec<String>> {
        let lookup = |spec: &str, drop_versions: bool| {
            self.go_modules.iter().find_map(|(module, dir)| {
                let module =
                    if drop_versions { without_go_versions(module) } else { module.clone() };
                let rest = spec.strip_prefix(module.as_str())?;
                (rest.is_empty() || rest.starts_with('/'))
                    .then(|| self.go_dir_files.get(&join_rel(dir, rest.trim_start_matches('/'))))?
            })
        };
        lookup(spec, false).or_else(|| lookup(&without_go_versions(spec), true))
    }

    /// Pushes `module` (slash-separated) under `root`, or the nearest parent module that exists:
    /// the last part may be a name inside it.
    fn push_py_module(&self, root: &str, module: &str, hits: &mut Vec<String>) {
        let mut cur = module;
        loop {
            let stem = join_rel(root, cur);
            let mut found = false;
            if !stem.is_empty() {
                found |= self.push_cand(&format!("{stem}.py"), hits);
                found |= self.push_cand(&format!("{stem}.pyi"), hits);
            }
            found |= self.push_cand(&join_rel(&stem, "__init__.py"), hits);
            found |= self.push_cand(&join_rel(&stem, "__init__.pyi"), hits);
            let Some((parent, _)) = cur.rsplit_once('/').filter(|_| !found) else { break };
            cur = parent;
        }
    }

    fn push_js_candidates(&self, stem: &str, hits: &mut Vec<String>) {
        const EXTS: [&str; 9] = ["ts", "tsx", "d.ts", "js", "jsx", "mjs", "cjs", "mts", "cts"];
        self.push_cand(stem, hits);
        // TypeScript sources import each other by their compiled name.
        if let Some((base, "js" | "jsx" | "mjs" | "cjs")) = stem.rsplit_once('.') {
            for ext in ["ts", "tsx", "mts", "cts", "d.ts"] {
                self.push_cand(&format!("{base}.{ext}"), hits);
            }
        }
        for ext in EXTS {
            self.push_cand(&format!("{stem}.{ext}"), hits);
            self.push_cand(&join_rel(stem, &format!("index.{ext}")), hits);
        }
    }
}

/// Maps the first segment of every importable module to the source roots it can be found under.
fn index_python_roots(
    root: &Path,
    walked: &[(String, fs::Metadata)],
    all_files: &HashSet<String>,
) -> HashMap<String, Vec<String>> {
    let py_files = || all_files.iter().filter(|f| detect_file_lang(f) == Some(Lang::Python));
    let mut dirs: HashSet<&str> = HashSet::new();
    for f in py_files() {
        let mut d = parent_dir_str(f);
        while !d.is_empty() && dirs.insert(d) {
            d = parent_dir_str(d);
        }
    }
    let is_package = |d: &str| all_files.contains(&join_rel(d, "__init__.py"));
    let mut roots: HashSet<String> = [String::new()].into_iter().collect();
    for &d in &dirs {
        if !d.contains('/') || base_name(d) == "src" {
            roots.insert(d.to_string());
        }
        if is_package(d) && !is_package(parent_dir_str(d)) {
            roots.insert(parent_dir_str(d).to_string());
        }
    }
    // `pythonpath`, `package-dir`, `where`, `packages`...: any folder a project config names.
    let nested = walked.iter().map(|(f, _)| f.as_str()).filter(|f| f.contains('/'));
    let configs = nested
        .filter(|f| matches!(base_name(f), "pyproject.toml" | "setup.cfg"))
        .chain(["pyproject.toml", "setup.cfg", "setup.py", "pytest.ini", "tox.ini"]);
    for cfg in configs {
        let Ok(txt) = fs::read_to_string(root.join(cfg)) else { continue };
        let cfg_dir = parent_dir_str(cfg);
        roots.insert(cfg_dir.to_string());
        for word in txt.split(|c: char| !(c.is_alphanumeric() || "_-./".contains(c))) {
            let dir = normalize_rel_join(cfg_dir, word);
            if dirs.contains(dir.as_str()) {
                roots.insert(dir);
            }
        }
    }

    let mut tops: HashMap<String, Vec<String>> = HashMap::new();
    for f in py_files() {
        let (mut dir, mut child) = (parent_dir_str(f), base_name(f));
        loop {
            if roots.contains(dir) {
                let top = child.split('.').next().unwrap_or(child);
                let known = tops.entry(top.to_string()).or_default();
                if !known.iter().any(|r| r == dir) {
                    known.push(dir.to_string());
                }
            }
            if dir.is_empty() {
                break;
            }
            (dir, child) = (parent_dir_str(dir), base_name(dir));
        }
    }
    tops
}

/// `(module path, folder)` for every `go.mod` and every local `replace`, longest path first.
fn discover_go_modules(root: &Path, walked: &[(String, fs::Metadata)]) -> Vec<(String, String)> {
    let mut modules = Vec::new();
    for (rel, _) in walked.iter().filter(|(f, _)| matches!(base_name(f), "go.mod" | "go.work")) {
        let Ok(txt) = fs::read_to_string(root.join(rel)) else { continue };
        let dir = parent_dir_str(rel);
        for line in txt.lines() {
            let t = line.split("//").next().unwrap_or(line).trim();
            if let Some(name) = t.strip_prefix("module ") {
                modules.push((name.trim().trim_matches(['"', '`']).to_string(), dir.to_string()));
            } else if let Some((from, to)) = t.split_once("=>") {
                let from = from.trim().strip_prefix("replace ").unwrap_or(from).trim();
                let from = from.split_whitespace().next().unwrap_or("").trim_matches('"');
                let to = to.trim().trim_matches('"');
                if to.starts_with('.') && !from.is_empty() {
                    modules.push((from.to_string(), normalize_rel_join(dir, to)));
                }
            }
        }
    }
    modules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.cmp(b)));
    modules.dedup();
    modules
}

/// `example.com/m/v2/pkg` -> `example.com/m/pkg`.
fn without_go_versions(path: &str) -> String {
    let is_version = |s: &&str| {
        s.strip_prefix('v').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    path.split('/').filter(|s| !is_version(s)).collect::<Vec<_>>().join("/")
}

/// Starts the graph node that stands for "some file of this workspace package".
const JS_PACKAGE_NODE: char = '\0';

fn js_package_node(dir: &str) -> String {
    format!("{JS_PACKAGE_NODE}{dir}")
}

/// `@scope/pkg/sub` -> `@scope/pkg`, `pkg/sub` -> `pkg`.
fn js_package_name(spec: &str) -> &str {
    let name_parts = if spec.starts_with('@') { 2 } else { 1 };
    spec.match_indices('/').nth(name_parts - 1).map_or(spec, |(i, _)| &spec[..i])
}

struct JsPackage {
    dir: String,
    name: Option<String>,
}

/// How bare JS/TS imports map onto this repository, merged over all its `package.json` and
/// `tsconfig*.json` files (an alias from another project can only add an edge).
#[derive(Default)]
struct JsLayout {
    /// Deepest folder first.
    packages: Vec<JsPackage>,
    /// `("@app/*", "src/app/*")`, targets relative to the repository root.
    aliases: Vec<(String, String)>,
    base_dirs: Vec<String>,
    declared_deps: HashSet<String>,
    unreadable_config: bool,
}

impl JsLayout {
    fn discover(root: &Path, walked: &[(String, fs::Metadata)]) -> Self {
        let mut out = Self::default();
        let mut inherited_paths = Vec::new();
        for (rel, _) in walked {
            let base = base_name(rel);
            let is_package = base == "package.json";
            if !is_package && !(is_js_tool_config(base) && base.contains("sconfig")) {
                continue;
            }
            let dir = parent_dir_str(rel);
            let Some(json) = fs::read_to_string(root.join(rel)).ok().and_then(|t| Json::parse(&t))
            else {
                out.unreadable_config = true;
                continue;
            };
            if is_package {
                let name = json.get("name").and_then(Json::as_str).map(str::to_string);
                out.packages.push(JsPackage { dir: dir.to_string(), name });
                for table in
                    ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"]
                {
                    let deps = json.get(table).map_or(&[][..], Json::entries);
                    out.declared_deps.extend(deps.iter().map(|(k, _)| k.clone()));
                }
                for (alias, target) in json.get("imports").map_or(&[][..], Json::entries) {
                    let mut targets = Vec::new();
                    target.collect_strings(&mut targets);
                    let joined = targets.iter().map(|t| normalize_rel_join(dir, t));
                    out.aliases.extend(joined.map(|t| (alias.clone(), t)));
                }
                continue;
            }
            let Some(opts) = json.get("compilerOptions") else { continue };
            let base_url = opts.get("baseUrl").and_then(Json::as_str);
            let base_dir = normalize_rel_join(dir, base_url.unwrap_or("."));
            if base_url.is_some() {
                out.base_dirs.push(base_dir.clone());
            }
            for (alias, target) in opts.get("paths").map_or(&[][..], Json::entries) {
                let mut targets = Vec::new();
                target.collect_strings(&mut targets);
                for t in targets {
                    out.aliases.push((alias.clone(), normalize_rel_join(&base_dir, &t)));
                    if base_url.is_none() {
                        inherited_paths.push((alias.clone(), t));
                    }
                }
            }
        }
        // `paths` may be written in one config and `baseUrl` in the one that extends it.
        for (alias, t) in inherited_paths {
            for b in &out.base_dirs {
                out.aliases.push((alias.clone(), normalize_rel_join(b, &t)));
            }
        }
        out.packages.sort_by(|a, b| b.dir.len().cmp(&a.dir.len()).then_with(|| a.dir.cmp(&b.dir)));
        out
    }

    fn named_package_of(&self, rel: &str) -> Option<&JsPackage> {
        self.packages.iter().find(|p| p.name.is_some() && path_in_dir(rel, &p.dir))
    }

    fn package_named(&self, name: &str) -> Option<&JsPackage> {
        self.packages.iter().find(|p| p.name.as_deref() == Some(name))
    }

    fn alias_targets(&self, spec: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .aliases
            .iter()
            .filter_map(|(alias, target)| {
                let Some((head, tail)) = alias.split_once('*') else {
                    return (alias == spec).then(|| target.clone());
                };
                let star = spec.strip_prefix(head)?.strip_suffix(tail)?;
                Some(target.replacen('*', star, 1))
            })
            .collect();
        out.extend(self.base_dirs.iter().map(|b| normalize_rel_join(b, spec)));
        out
    }

    /// Whether an import that resolved to nothing probably meant a file of this repository.
    fn looks_internal(&self, spec: &str) -> bool {
        spec == DYNAMIC_IMPORT
            || spec.starts_with(['#', '~', '$'])
            || spec.starts_with("@/")
            || (spec.starts_with('@') && !self.declared_deps.contains(js_package_name(spec)))
            || (spec.starts_with('.') && has_ext(spec, &["vue", "svelte", "astro"]))
    }
}

/// Just enough JSON-with-comments to read `package.json` and `tsconfig.json`.
enum Json {
    Str(String),
    List(Vec<Json>),
    Map(Vec<(String, Json)>),
    Other,
}

impl Json {
    fn parse(text: &str) -> Option<Self> {
        let mut rest = text.trim_start_matches('\u{feff}');
        Self::value(&mut rest, 0)
    }

    fn get(&self, key: &str) -> Option<&Self> {
        self.entries().iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn entries(&self) -> &[(String, Self)] {
        if let Self::Map(m) = self { m } else { &[] }
    }

    fn as_str(&self) -> Option<&str> {
        if let Self::Str(s) = self { Some(s) } else { None }
    }

    fn collect_strings(&self, out: &mut Vec<String>) {
        match self {
            Self::Str(s) => out.push(s.clone()),
            Self::List(l) => l.iter().for_each(|v| v.collect_strings(out)),
            Self::Map(m) => m.iter().for_each(|(_, v)| v.collect_strings(out)),
            Self::Other => {}
        }
    }

    fn eat(rest: &mut &str, c: char) -> bool {
        *rest = skip_js_space(rest);
        let hit = rest.strip_prefix(c);
        *rest = hit.unwrap_or(rest);
        hit.is_some()
    }

    fn value(rest: &mut &str, depth: usize) -> Option<Self> {
        if depth > 64 {
            return None;
        }
        if Self::eat(rest, '{') {
            let mut map = Vec::new();
            while !Self::eat(rest, '}') {
                let key = Self::string(rest)?;
                if !Self::eat(rest, ':') {
                    return None;
                }
                map.push((key, Self::value(rest, depth + 1)?));
                if !Self::eat(rest, ',') && !rest.starts_with('}') {
                    return None;
                }
            }
            return Some(Self::Map(map));
        }
        if Self::eat(rest, '[') {
            let mut list = Vec::new();
            while !Self::eat(rest, ']') {
                list.push(Self::value(rest, depth + 1)?);
                if !Self::eat(rest, ',') && !rest.starts_with(']') {
                    return None;
                }
            }
            return Some(Self::List(list));
        }
        if rest.starts_with('"') {
            return Self::string(rest).map(Self::Str);
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .unwrap_or(rest.len());
        *rest = &rest[end..];
        (end > 0).then_some(Self::Other)
    }

    fn string(rest: &mut &str) -> Option<String> {
        if !Self::eat(rest, '"') {
            return None;
        }
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    *rest = &rest[i + 1..];
                    return Some(out);
                }
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).map(|(_, h)| h).collect();
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                    }
                    other => out.push(other),
                },
                _ => out.push(c),
            }
        }
        None
    }
}

const SKIP_DIRS: &[&[u8]] = &[
    b"node_modules",
    b"venv",
    b"__pycache__",
    b"vendor",
    b"_runtime",
    b"htmlcov",
    b"test-results",
    b"playwright-report",
];

/// Build output by convention, but also ordinary source folder names (`src/build/`).
const OUTPUT_DIRS: &[&[u8]] = &[b"target", b"dist", b"build", b"coverage", b"out"];

const WALKED_DOTFILES: &[&[u8]] = &[b".clippy.toml", b".ruff.toml", b".ty.toml", b".sqruff"];

/// `Target/` is `target/` on the case-insensitive filesystems Windows and macOS use by default.
fn is_dir_named(name: &[u8], names: &[&[u8]]) -> bool {
    if cfg!(any(windows, target_os = "macos", target_os = "ios")) {
        names.iter().any(|d| name.eq_ignore_ascii_case(d))
    } else {
        names.contains(&name)
    }
}

#[inline]
fn looks_like_tagged_build_or_venv_dir(name: &[u8]) -> bool {
    name.starts_with(b"target")
        || name.starts_with(b"build")
        || name.starts_with(b"cmake-build")
        || name.starts_with(b"venv")
        || name.ends_with(b"venv")
}

/// Whether an `OUTPUT_DIRS` folder really holds output: it sits at the root or next to a package
/// manifest, or its tool tagged it.
fn is_output_dir(parent: &Path, name: &OsStr, nb: &[u8], at_root: bool) -> bool {
    (at_root && is_dir_named(nb, OUTPUT_DIRS) && nb != b"out")
        || parent.join(name).join("CACHEDIR.TAG").is_file()
        || parent.join(name).join("pyvenv.cfg").is_file()
        || (is_dir_named(nb, OUTPUT_DIRS)
            && nb != b"out"
            && ["Cargo.toml", "package.json", "pyproject.toml", "setup.py"]
                .iter()
                .any(|m| parent.join(m).is_file()))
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
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            let is_root_cargo_dir = nb == b".cargo" && rel_prefix.is_empty();
            let is_walked_dotfile =
                || WALKED_DOTFILES.contains(&nb) || fname.to_str().is_some_and(is_js_tool_config);
            if (nb.starts_with(b".") && !is_root_cargo_dir && !is_walked_dotfile())
                || is_dir_named(nb, SKIP_DIRS)
                || ((is_dir_named(nb, OUTPUT_DIRS) || looks_like_tagged_build_or_venv_dir(nb))
                    && is_output_dir(&dir, &fname, nb, rel_prefix.is_empty()))
                || (in_cargo_home && nb != b"config.toml" && nb != b"config")
            {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            // A non-UTF-8 folder name is walked under a lossy label, so its files still count.
            if ft.is_dir() {
                stack.push((ent.path(), join_rel(&rel_prefix, &fname.to_string_lossy())));
                continue;
            }
            let is_wanted = |name: &&str| {
                in_cargo_home
                    || detect_file_lang(name).is_some()
                    || is_sql_file(name)
                    || CHECKER_CONFIG_NAMES.contains(name)
                    || is_js_tool_config(name)
            };
            let wanted_rel = fname.to_str().filter(is_wanted).map(|n| join_rel(&rel_prefix, n));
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
                        stack.push((p, join_rel(&rel_prefix, &fname.to_string_lossy())));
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

fn join_rel(dir: &str, name: &str) -> String {
    match (dir.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (false, true) => dir.to_string(),
        (false, false) => format!("{dir}/{name}"),
    }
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
