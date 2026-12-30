//! Smart Affected-Test Selection (`ztest quick`), Failed-First Re-Runner (`ztest failed`), and
//! Co-Failure-Prioritized Suite Runner (`ztest test`), backed by the zero-read metadata-gated
//! cross-worktree import index (`state/<worktree_id>.ztstat` + `index/<common_id>.ztidx`).

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    cache::{
        CoFailureMatrix, GitChanges, SharedImportIndex, WorkspaceIdentity, WorktreeStatCache,
        current_git_changes, load_last_failed, now_unix_secs, save_last_failed,
    },
    cli::RunnerKind,
    distill::{DistillOutcome, run_distilled_command},
    wrapper::resolve_real_tool,
};

const WILDCARD_FAILED_SENTINEL: &str = "*";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lang {
    Rust,
    Python,
    JsTs,
    Go,
}

impl Lang {
    #[inline]
    pub(crate) fn as_u8(self) -> u8 {
        match self {
            Self::Rust => 1,
            Self::Python => 2,
            Self::JsTs => 3,
            Self::Go => 4,
        }
    }
}

#[derive(Clone, Debug)]
struct PrimarySuite {
    lang: Lang,
    tool_name: String,
    runner_tag: String,
    kind: RunnerKind,
    base_args: Vec<OsString>,
}

pub(crate) fn run_smart_quick(passthrough_args: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest quick: unable to resolve working directory");
        return 1;
    };
    let Some(suite) = detect_primary_suite(&ws.worktree_root) else {
        eprintln!("ztest quick: no supported test suite (Cargo/pytest/vitest/jest/go) detected");
        return 1;
    };

    if !ws.is_git {
        return execute_full_suite(&ws, &suite, passthrough_args, &[]);
    }

    // ULTRA-FAST SHORT-CIRCUIT: check `git status` BEFORE walking files or loading `.ztidx`!
    match current_git_changes(&ws.worktree_root) {
        GitChanges::Clean => {
            crate::stats::record_quick_selection(1);
            println!("PASS ztest quick: working tree clean (0 changed files; 0 tests needed)");
            0
        }
        GitChanges::ForceFullSuite => {
            crate::stats::record_quick_selection(0);
            execute_full_suite(&ws, &suite, passthrough_args, &[])
        }
        GitChanges::Changed(changed) => {
            let graph = build_or_load_repo_graph(&ws);
            match select_affected_tests(&ws.worktree_root, &suite, &graph, &changed) {
                SelectionPlan::RunNothing => {
                    let total_tests = graph
                        .files
                        .iter()
                        .filter(|f| is_test_file(suite.lang, f))
                        .count()
                        .max(1);
                    crate::stats::record_quick_selection(total_tests as u64);
                    println!(
                        "PASS ztest quick: {} non-code file{} changed (0 affected tests)",
                        changed.len(),
                        if changed.len() == 1 { "" } else { "s" }
                    );
                    0
                }
                SelectionPlan::FullSuite => {
                    crate::stats::record_quick_selection(0);
                    execute_full_suite(&ws, &suite, passthrough_args, &changed)
                }
                SelectionPlan::Narrowed { extra_args, skipped_count } => {
                    crate::stats::record_quick_selection(skipped_count as u64);
                    execute_narrowed_suite(
                        &ws,
                        &suite,
                        &extra_args,
                        passthrough_args,
                        &changed,
                        skipped_count,
                    )
                }
            }
        }
    }
}

pub(crate) fn run_smart_test(passthrough_args: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest test: unable to resolve working directory");
        return 1;
    };
    let Some(suite) = detect_primary_suite(&ws.worktree_root) else {
        eprintln!("ztest test: no supported test suite detected");
        return 1;
    };

    let changed = if ws.is_git {
        match current_git_changes(&ws.worktree_root) {
            GitChanges::Changed(c) => c,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    // File-ordered runners (`pytest`, `vitest`, `jest`) run previously-failed + highest co-failure +
    // directly-affected test files FIRST while still running 100% of the suite!
    if passthrough_args.is_empty()
        && matches!(suite.lang, Lang::Python | Lang::JsTs)
        && let Some(ordered_files) = prioritize_all_test_files(&ws, &suite, &changed)
    {
        let mut args = suite.base_args.clone();
        for f in ordered_files {
            args.push(safe_rel_arg(&f));
        }
        return run_and_record(&ws, &suite, &args, &changed);
    }

    execute_full_suite(&ws, &suite, passthrough_args, &changed)
}

pub(crate) fn run_last_failed(passthrough_args: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest failed: unable to resolve working directory");
        return 1;
    };
    let Some(last) = load_last_failed(&ws.worktree_id) else {
        println!("PASS ztest failed: no failed tests recorded for this worktree");
        return 0;
    };
    if last.targets.is_empty() {
        println!("PASS ztest failed: no failed tests recorded for this worktree");
        return 0;
    }
    let Some(suite) = detect_primary_suite(&ws.worktree_root) else {
        eprintln!("ztest failed: no supported test suite detected");
        return 1;
    };

    // If the previous run failed at compile/collection time (`"*"` sentinel) or runner changed,
    // re-run the full suite so `ztest failed` NEVER falsely reports PASS!
    if last.runner_tag != suite.runner_tag
        || last.targets.iter().any(|t| t == WILDCARD_FAILED_SENTINEL)
    {
        return execute_full_suite(&ws, &suite, passthrough_args, &[]);
    }

    let mut args = suite.base_args.clone();
    match suite.kind {
        RunnerKind::Pytest => {
            for t in &last.targets {
                args.push(safe_rel_arg(t));
            }
        }
        RunnerKind::Unittest => {
            for t in &last.targets {
                args.push(OsString::from(t));
            }
        }
        RunnerKind::Vitest | RunnerKind::Jest => {
            for t in &last.targets {
                args.push(safe_rel_arg(t));
            }
        }
        RunnerKind::GoTest => {
            // Chunk `-run` regex into <= 64 KiB batches so thousands of failed table-driven
            // subtests NEVER hit Linux `MAX_ARG_STRLEN` (`E2BIG` at 128 KiB)!
            let mut batches: Vec<(String, Vec<String>)> = Vec::new();
            let mut cur = String::new();
            let mut cur_targets = Vec::new();
            for t in &last.targets {
                let piece = format!("^{}$", regex_escape(t));
                if !cur.is_empty() && cur.len() + piece.len() + 1 > 64 * 1024 {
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
                let mut b_args = suite.base_args.clone();
                b_args.push("./...".into());
                b_args.push("-run".into());
                b_args.push(OsString::from(batch_re));
                b_args.extend_from_slice(passthrough_args);
                let rc = run_and_record_scoped(
                    &ws,
                    &suite,
                    &b_args,
                    &[],
                    total_batches == 1,
                    &batch_targets,
                );
                if rc != 0 && first_fail == 0 {
                    first_fail = rc;
                }
            }
            return first_fail;
        }
        RunnerKind::CargoNextest => {
            for t in &last.targets {
                args.push("-E".into());
                args.push(OsString::from(format!("test(={t})")));
            }
        }
        RunnerKind::CargoTest => {
            // `cargo test` accepts at most 1 positional filter (`cargo test a b` fails clap!).
            if last.targets.len() == 1 {
                args.push(OsString::from(&last.targets[0]));
            } else if last.targets.len() <= 8 {
                let mut first_fail = 0i32;
                for t in &last.targets {
                    let mut t_args = suite.base_args.clone();
                    t_args.push(OsString::from(t));
                    t_args.extend_from_slice(passthrough_args);
                    let scope = std::slice::from_ref(t);
                    let rc = run_and_record_scoped(&ws, &suite, &t_args, &[], false, scope);
                    if rc != 0 && first_fail == 0 {
                        first_fail = rc;
                    }
                }
                return first_fail;
            } else {
                return execute_full_suite(&ws, &suite, passthrough_args, &[]);
            }
        }
        _ => {}
    }
    args.extend_from_slice(passthrough_args);
    run_and_record_scoped(&ws, &suite, &args, &[], true, &[])
}

#[inline]
fn safe_rel_arg(rel: &str) -> OsString {
    if rel.starts_with('-') {
        OsString::from(format!("./{rel}"))
    } else {
        OsString::from(rel)
    }
}

fn execute_full_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    passthrough_args: &[OsString],
    changed: &[String],
) -> i32 {
    let mut args = suite.base_args.clone();
    if suite.kind == RunnerKind::GoTest && passthrough_args.is_empty() {
        args.push("./...".into());
    }
    args.extend_from_slice(passthrough_args);
    run_and_record_scoped(ws, suite, &args, changed, true, &[])
}

fn execute_narrowed_suite(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    extra_args: &[OsString],
    passthrough_args: &[OsString],
    changed: &[String],
    skipped_count: usize,
) -> i32 {
    let mut args = suite.base_args.clone();
    args.extend_from_slice(extra_args);
    args.extend_from_slice(passthrough_args);
    let executed_scope: Vec<String> =
        extra_args.iter().filter_map(|a| a.to_str().map(str::to_string)).collect();
    let code = run_and_record_scoped(
        ws,
        suite,
        &args,
        changed,
        skipped_count == 0,
        &executed_scope,
    );
    if code == 0 && skipped_count > 0 {
        println!("[ztest quick: {skipped_count} unaffected test file(s)/crate(s) skipped]");
    }
    code
}

fn run_and_record(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    args: &[OsString],
    changed_files: &[String],
) -> i32 {
    run_and_record_scoped(ws, suite, args, changed_files, true, &[])
}

fn run_and_record_scoped(
    ws: &WorkspaceIdentity,
    suite: &PrimarySuite,
    args: &[OsString],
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
    let out: DistillOutcome = run_distilled_command(
        &resolved.path,
        &suite.tool_name,
        args,
        Some(&ws.worktree_root),
        &resolved.next_seen,
        suite.kind,
    );
    if !out.coalesced {
        persist_run_outcomes(ws, &suite.runner_tag, &out, changed_files, full_scope, executed_scope);
    }
    out.exit_code
}

pub(crate) fn persist_run_outcomes_from_wrapper(
    cwd: Option<&Path>,
    runner_tag: &str,
    out: &DistillOutcome,
) {
    if out.coalesced {
        return;
    }
    let Some(ws) = WorkspaceIdentity::resolve(cwd) else { return };
    let changed = if ws.is_git && out.exit_code != 0 {
        match current_git_changes(&ws.worktree_root) {
            GitChanges::Changed(c) => c,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    persist_run_outcomes(&ws, runner_tag, out, &changed, true, &[]);
}

fn persist_run_outcomes(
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
    } else if !out.failed_targets.is_empty() {
        let merged_targets = if full_scope {
            out.failed_targets.clone()
        } else if let Some(prev) = load_last_failed(&ws.worktree_id)
            && prev.runner_tag == runner_tag
        {
            let mut combined = out.failed_targets.clone();
            for t in prev.targets {
                let t_file = t.split("::").next().unwrap_or(t.as_str());
                let was_in_scope = executed_scope.iter().any(|ex| {
                    let ex_norm = ex.strip_prefix("./").unwrap_or(ex.as_str());
                    ex_norm == t_file || ex_norm == t
                });
                if !was_in_scope && !combined.contains(&t) {
                    combined.push(t);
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
        // Build error / collection error / crash before individual test summary: record wildcard
        // sentinel `"*"` so `ztest failed` re-runs the full suite instead of falsely passing!
        let wildcard = [WILDCARD_FAILED_SENTINEL.to_string()];
        save_last_failed(&ws.worktree_id, runner_tag, &wildcard);
    }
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
        if resolve_real_tool("python3").is_ok() {
            return Some(PrimarySuite {
                lang: Lang::Python,
                tool_name: "python3".into(),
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
// Reverse-Dependency Graph + SoundConservative Fallbacks
// -------------------------------------------------------------------------

struct RepoGraph {
    files: Vec<String>,
    reverse_deps: HashMap<String, Vec<String>>,
    /// Cargo package ownership sorted longest-dir-first: `(manifest_rel_dir, pkg_name)`
    cargo_packages: Vec<(String, String)>,
    cargo_excludes: Vec<String>,
}

enum SelectionPlan {
    RunNothing,
    FullSuite,
    Narrowed { extra_args: Vec<OsString>, skipped_count: usize },
}

fn build_or_load_repo_graph(ws: &WorkspaceIdentity) -> RepoGraph {
    let root = &ws.worktree_root;
    let mut stat_cache = WorktreeStatCache::load(&ws.worktree_id);
    let mut index = SharedImportIndex::load(&ws.common_id);
    let now_sec = now_unix_secs();

    let walked = walk_source_files_with_meta(root);
    let mut file_entries: Vec<(String, Lang, Vec<String>)> = Vec::with_capacity(walked.len());
    let mut all_files_set: HashSet<String> = HashSet::with_capacity(walked.len());
    let mut py_src_roots: HashSet<String> = HashSet::new();
    py_src_roots.insert(String::new());
    py_src_roots.insert("src".to_string());

    for (rel, meta) in walked {
        let Some(lang) = detect_file_lang(&rel) else { continue };
        let abs_path = root.join(&rel);
        let Some((bhash, maybe_bytes)) = stat_cache.resolve_blob(&rel, &abs_path, &meta, now_sec)
        else {
            continue;
        };
        let imports = if let Some(cached) = index.get(bhash, lang.as_u8()) {
            cached.to_vec()
        } else {
            let bytes = match maybe_bytes {
                Some(b) => b,
                None => match fs::read(&abs_path) {
                    Ok(b) => b,
                    Err(_) => continue,
                },
            };
            let parsed = extract_imports_for_lang(lang, &bytes);
            index.insert(bhash, lang.as_u8(), parsed.clone());
            parsed
        };

        // Auto-discover nested Python `src/` package roots (`services/api/src/pkg/__init__.py` -> `services/api/src`)
        if lang == Lang::Python
            && rel.ends_with("/__init__.py")
            && let Some((parent, _)) = rel.rsplit_once('/')
            && let Some((grand, _)) = parent.rsplit_once('/')
            && (grand == "src" || grand.ends_with("/src"))
        {
            py_src_roots.insert(grand.to_string());
        }

        all_files_set.insert(rel.clone());
        file_entries.push((rel, lang, imports));
    }

    stat_cache.save_if_dirty(&ws.worktree_id);
    index.save_if_dirty(&ws.common_id);

    let py_roots_vec: Vec<String> = py_src_roots.into_iter().collect();

    // O(1) Go directory -> Go source files index (eliminates O(N^2) inner scan!)
    let mut go_dir_files: HashMap<String, Vec<String>> = HashMap::new();
    for (rel, lang, _) in &file_entries {
        if *lang == Lang::Go {
            go_dir_files.entry(parent_dir_str(rel).to_string()).or_default().push(rel.clone());
        }
    }

    let (cargo_packages, cargo_excludes) = discover_cargo_packages(root);

    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::with_capacity(file_entries.len());
    let mut files = Vec::with_capacity(file_entries.len());

    for (importer, lang, raw_specs) in &file_entries {
        files.push(importer.clone());

        // Python implicit package parent dependency: importing/running `a/b/c.py` executes `a/__init__.py` & `a/b/__init__.py`!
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
                &py_roots_vec,
                &go_dir_files,
            ) {
                reverse_deps.entry(target).or_default().push(importer.clone());
            }
        }
    }

    RepoGraph { files, reverse_deps, cargo_packages, cargo_excludes }
}

fn select_affected_tests(
    root: &Path,
    suite: &PrimarySuite,
    graph: &RepoGraph,
    changed: &[String],
) -> SelectionPlan {
    for c in changed {
        if is_global_config_or_fixture(c) {
            return SelectionPlan::FullSuite;
        }
    }

    // Scoped `conftest.py` invalidation (`tests/api/conftest.py` invalidates all tests under `tests/api/`,
    // BOTH when directly edited AND when transitively reached via `bfs_reverse_reachability`!)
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
            let all_tests: Vec<String> = graph
                .files
                .iter()
                .filter(|f| is_test_file(suite.lang, f))
                .cloned()
                .collect();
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
            let mut cofail_boost = BTreeSet::new();
            let cofail = CoFailureMatrix::load(
                &WorkspaceIdentity::resolve(Some(root))
                    .map(|w| w.common_id)
                    .unwrap_or_default(),
            );
            let mut affected: Vec<String> = all_tests
                .iter()
                .filter(|t| {
                    let hit = reachable.contains(*t)
                        || conftest_prefixes.iter().any(|pref| t.starts_with(pref));
                    if !hit && cofail.score_target(&code_changed, t) >= 2 {
                        cofail_boost.insert((*t).clone());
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
    let graph = build_or_load_repo_graph(ws);
    let mut all_tests: Vec<String> = graph
        .files
        .iter()
        .filter(|f| is_test_file(suite.lang, f))
        .cloned()
        .collect();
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
    let reachable = if changed.is_empty() {
        HashSet::new()
    } else {
        bfs_reverse_reachability(&graph, changed)
    };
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
        fb.cmp(&fa)
            .then_with(|| rb.cmp(&ra))
            .then_with(|| cb.cmp(&ca))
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
        // Single-crate fast path: if ONLY top-level integration test targets (`tests/<stem>.rs`,
        // not `tests/common/...` shared helpers or `src/...` library code) were modified, run
        // ONLY `--test <stem>` (supported identically by both `cargo test` and `cargo nextest run`),
        // skipping all unaffected integration test binaries and `--lib`/`--bins`!
        let has_custom_test_targets = fs::read_to_string(root.join("Cargo.toml"))
            .is_ok_and(|t| t.contains("[[test]]"));
        if !has_custom_test_targets && !changed.is_empty() {
            let reachable = bfs_reverse_reachability(graph, changed);
            let mut stems = BTreeSet::new();
            let mut all_top_integ = true;
            for c in reachable.iter().chain(changed.iter()) {
                if let Some(rest) = c.strip_prefix("tests/")
                    && !rest.contains('/')
                    && let Some(stem) = rest.strip_suffix(".rs")
                    && !stem.is_empty()
                    && stem != "mod"
                    && root.join(c).is_file()
                {
                    stems.insert(stem.to_string());
                } else {
                    all_top_integ = false;
                    break;
                }
            }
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
                // +1 accounts for unit tests (`src/`) also skipped when only `tests/<stem>.rs` changed!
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
    let mut affected_pkgs = BTreeSet::new();
    for path in reachable.iter().chain(changed.iter()) {
        // Skip paths explicitly excluded by `[workspace] exclude`!
        if graph
            .cargo_excludes
            .iter()
            .any(|ex| path == ex || path.starts_with(&format!("{ex}/")))
        {
            continue;
        }
        if let Some(pkg) = lookup_cargo_package(&graph.cargo_packages, path) {
            affected_pkgs.insert(pkg.to_string());
        } else {
            return SelectionPlan::FullSuite;
        }
    }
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

/// Discovers Cargo workspace/member packages in a single pass, sorted longest-directory-first!
fn discover_cargo_packages(root: &Path) -> (Vec<(String, String)>, Vec<String>) {
    let mut pkgs: Vec<(String, String)> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    if let Ok(root_toml) = fs::read_to_string(root.join("Cargo.toml")) {
        excludes = parse_cargo_workspace_excludes(&root_toml);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file()
            && let Ok(rel_dir_p) = dir.strip_prefix(root)
        {
            let rel_dir = rel_dir_p.to_string_lossy().replace('\\', "/");
            let is_excluded = excludes
                .iter()
                .any(|ex| rel_dir == *ex || rel_dir.starts_with(&format!("{ex}/")));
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
            if ent.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(ent.path());
            }
        }
    }
    // Sort longest directory prefix first so nested crates match before root crate!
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
    let mut all_go_dirs = BTreeSet::new();
    for f in &graph.files {
        if f.ends_with(".go") {
            all_go_dirs.insert(parent_dir_str(f).to_string());
        }
    }
    if all_go_dirs.len() <= 1 {
        return SelectionPlan::FullSuite;
    }
    let reachable = bfs_reverse_reachability(graph, changed);
    let mut affected_dirs = BTreeSet::new();
    for f in reachable.iter().chain(changed.iter()) {
        if f.ends_with(".go") {
            affected_dirs.insert(parent_dir_str(f).to_string());
        } else {
            return SelectionPlan::FullSuite;
        }
    }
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
    // Never treat anything inside test/fixture/snapshot/golden directories as inert docs!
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
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "mdx" | "rst" | "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "ico" | "pdf"
    )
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
    out.sort();
    out.dedup();
    out
}

pub(crate) fn compute_reverse_reachable(
    ws: &WorkspaceIdentity,
    seeds: &[String],
) -> HashSet<String> {
    let graph = build_or_load_repo_graph(ws);
    bfs_reverse_reachability(&graph, seeds)
}

fn extract_python_imports(text: &str, out: &mut Vec<String>) {
    // Join both `\` line continuations AND multi-line `(` ... `)` parenthesized imports!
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
        let split_imp = rest
            .split_once(" import ")
            .or_else(|| rest.split_once(" import("));
        if let Some((mod_part, imp_part)) = split_imp {
            let m = mod_part.trim();
            if !m.is_empty() {
                if !m.chars().all(|c| c == '.') {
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

/// Multi-line aware JS/TS `import ... from '...'`, `export ... from '...'`, `import('...')`, and `require('...')` scanner!
fn extract_jsts_imports(text: &str, out: &mut Vec<String>) {
    let mut pending_stmt = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        // Inline `require('...')` and dynamic `import('...')` on any line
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
        if let Some(rest) = t.strip_prefix("mod ").or_else(|| t.strip_prefix("pub mod "))
            && let Some(name) = rest.strip_suffix(';').map(str::trim)
            && !name.contains(' ')
        {
            out.push(format!("mod:{name}"));
        } else if let Some(rest) = t.strip_prefix("use ").or_else(|| t.strip_prefix("pub use ")) {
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

fn resolve_import_spec(
    lang: Lang,
    importer: &str,
    spec: &str,
    all_files: &HashSet<String>,
    py_src_roots: &[String],
    go_dir_files: &HashMap<String, Vec<String>>,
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
                let prefix = base.to_string_lossy().replace('\\', "/");
                let stem = if prefix.is_empty() {
                    rem
                } else if rem.is_empty() {
                    prefix
                } else {
                    format!("{prefix}/{rem}")
                };
                push_py_candidates(&stem, all_files, &mut hits);
            } else {
                let slash = spec.replace('.', "/");
                for root_pref in py_src_roots {
                    let stem = if root_pref.is_empty() {
                        slash.clone()
                    } else {
                        format!("{root_pref}/{slash}")
                    };
                    push_py_candidates(&stem, all_files, &mut hits);
                }
            }
        }
        Lang::JsTs => {
            if spec.starts_with('.') {
                let joined = normalize_rel_join(imp_dir, spec);
                push_js_candidates(&joined, all_files, &mut hits);
            } else if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
                push_js_candidates(&format!("src/{rest}"), all_files, &mut hits);
                push_js_candidates(rest, all_files, &mut hits);
            }
        }
        Lang::Rust => {
            if let Some(m) = spec.strip_prefix("mod:") {
                let c1 = if imp_dir.is_empty() { format!("{m}.rs") } else { format!("{imp_dir}/{m}.rs") };
                let c2 = if imp_dir.is_empty() {
                    format!("{m}/mod.rs")
                } else {
                    format!("{imp_dir}/{m}/mod.rs")
                };
                if all_files.contains(&c1) {
                    hits.push(c1);
                }
                if all_files.contains(&c2) {
                    hits.push(c2);
                }
            } else if let Some(u) = spec.strip_prefix("use:crate::") {
                let seg = u.split("::").next().unwrap_or("");
                for cand in [format!("src/{seg}.rs"), format!("src/{seg}/mod.rs")] {
                    if all_files.contains(&cand) {
                        hits.push(cand);
                    }
                }
            } else if let Some(u) = spec.strip_prefix("use:") {
                let crate_seg = u.split("::").next().unwrap_or("").replace('_', "-");
                for cand in ["src/lib.rs".to_string(), format!("crates/{crate_seg}/src/lib.rs")] {
                    if all_files.contains(&cand) {
                        hits.push(cand);
                    }
                }
            }
        }
        Lang::Go => {
            // O(1) lookup via `go_dir_files` suffix probing!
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

fn push_py_candidates(stem: &str, all: &HashSet<String>, hits: &mut Vec<String>) {
    let mut cur = stem;
    loop {
        let c_py = format!("{cur}.py");
        let c_init = format!("{cur}/__init__.py");
        let mut matched = false;
        if all.contains(&c_py) {
            hits.push(c_py);
            matched = true;
        }
        if all.contains(&c_init) {
            hits.push(c_init);
            matched = true;
        }
        if matched {
            break;
        }
        let Some((parent, _)) = cur.rsplit_once('/') else { break };
        cur = parent;
    }
}

fn push_js_candidates(stem: &str, all: &HashSet<String>, hits: &mut Vec<String>) {
    if all.contains(stem) {
        hits.push(stem.to_string());
    }
    if let Some(base_no_js) = stem.strip_suffix(".js").or_else(|| stem.strip_suffix(".mjs")) {
        for ext in ["ts", "tsx", "mts"] {
            let c = format!("{base_no_js}.{ext}");
            if all.contains(&c) {
                hits.push(c);
            }
        }
    }
    for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
        let c1 = format!("{stem}.{ext}");
        let c2 = format!("{stem}/index.{ext}");
        if all.contains(&c1) {
            hits.push(c1);
        }
        if all.contains(&c2) {
            hits.push(c2);
        }
    }
}

/// Cycle-safe source tree walker returning `(rel_path, fs::Metadata)` in a single pass!
pub(crate) fn walk_source_files_with_meta(root: &Path) -> Vec<(String, fs::Metadata)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    #[cfg(unix)]
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();

    while let Some(dir) = stack.pop() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(dm) = fs::metadata(&dir)
                && !visited_dirs.insert((dm.dev(), dm.ino()))
            {
                continue;
            }
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let name = ent.file_name();
            let nb = name.as_encoded_bytes();
            if nb.starts_with(b".")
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
            let p = ent.path();
            let Ok(meta) = fs::metadata(&p) else { continue };
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file()
                && let Ok(rel) = p.strip_prefix(root)
                && let Some(s) = rel.to_str()
            {
                out.push((s.replace('\\', "/"), meta));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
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
        if matches!(ch, '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
