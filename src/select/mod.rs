//! Multi-language static import graph (`ZTESTIDX`), reverse-dependency closure,
//! co-failure priority ranker, `ztest quick` (`--affected`), and `ztest failed`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    auth::fast_hash64,
    cache::{
        CachedFileFacts, CoFailureLedger, FailedSuiteRecord, GitChanges, ImportIndexCache,
        WorkspaceIdentity, git_changed_rel_files, load_last_failed, runner_kind_to_tag,
        save_last_failed, tag_to_runner_kind,
    },
    cli::RunnerKind,
    distill::run_distilled_command,
    sys::read_bounded_regular_file,
    wrapper::{parse_seen_bins_env, resolve_real_tool_binary},
};

const LANG_RUST: u8 = 1;
const LANG_PYTHON: u8 = 2;
const LANG_JS: u8 = 3;
const LANG_GO: u8 = 4;

#[derive(Default, Debug)]
pub(crate) struct DetectedStacks {
    pub has_rust: bool,
    pub has_python: bool,
    pub has_vitest: bool,
    pub has_jest: bool,
    pub has_go: bool,
    pub has_custom_ts_paths: bool,
    pub cargo_packages: Vec<CargoPkg>,
    pub go_module: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct CargoPkg {
    pub name: String,
    pub rel_dir: String, // "" for root crate, or e.g. "crates/core"
    pub local_deps: Vec<String>,
}

pub(crate) struct RepoGraph {
    pub stacks: DetectedStacks,
    pub files: HashMap<String, CachedFileFacts>,
    pub sql_files: Vec<String>,
    pub all_discovered: Vec<String>,
    pub capped_or_oversize: bool,
    /// Reverse edges: `target_rel_path -> Vec<importer_rel_path>`
    pub reverse_deps: HashMap<String, Vec<String>>,
    /// Forward resolved edges: `importer_rel_path -> Vec<target_rel_path>`
    pub forward_deps: HashMap<String, Vec<String>>,
}

pub(crate) fn build_or_load_repo_graph(ws: &WorkspaceIdentity) -> RepoGraph {
    let stacks = detect_stacks(&ws.worktree_root);
    let mut idx_cache = ImportIndexCache::load(ws);
    let mut live_files: HashMap<String, CachedFileFacts> = HashMap::new();
    let mut sql_files: Vec<String> = Vec::new();
    let mut cache_dirty = false;

    let (discovered, mut capped_or_oversize) = walk_source_files(&ws.worktree_root, 16_384);
    let known_set: HashSet<String> = discovered.iter().cloned().collect();

    for rel in &discovered {
        if rel.ends_with(".sql") {
            sql_files.push(rel.clone());
            continue;
        }
        let Some(lang) = classify_file_lang(rel) else { continue };
        let full = ws.worktree_root.join(rel);
        let Ok(bytes) = read_bounded_regular_file(&full, 2 * 1024 * 1024) else {
            capped_or_oversize = true;
            continue;
        };
        let blob_hash = fast_hash64(&bytes);

        if let Some(cached) = idx_cache.entries.get(rel)
            && cached.blob_hash == blob_hash
        {
            live_files.insert(rel.clone(), cached.clone());
            continue;
        }

        let text = String::from_utf8_lossy(&bytes);
        let is_test = detect_is_test_file(rel, lang, &text);
        let raw_imports = extract_raw_imports(lang, &text);
        let facts = CachedFileFacts { blob_hash, lang, is_test, imports: raw_imports };
        idx_cache.entries.insert(rel.clone(), facts.clone());
        live_files.insert(rel.clone(), facts);
        cache_dirty = true;
    }

    if cache_dirty {
        idx_cache.save(ws);
    }

    // Build resolved forward & reverse dependency maps across the repo
    let mut reverse_deps: HashMap<String, Vec<String>> = HashMap::new();
    let mut forward_deps: HashMap<String, Vec<String>> = HashMap::new();

    for (rel, facts) in &live_files {
        let mut resolved_targets = Vec::new();
        for raw_imp in &facts.imports {
            resolve_import_to_repo_files(
                rel,
                facts.lang,
                raw_imp,
                &known_set,
                &stacks,
                &mut resolved_targets,
            );
        }
        resolved_targets.sort();
        resolved_targets.dedup();
        for tgt in &resolved_targets {
            if tgt != rel {
                reverse_deps.entry(tgt.clone()).or_default().push(rel.clone());
            }
        }
        forward_deps.insert(rel.clone(), resolved_targets);
    }

    RepoGraph {
        stacks,
        files: live_files,
        sql_files,
        all_discovered: discovered,
        capped_or_oversize,
        reverse_deps,
        forward_deps,
    }
}

/// Computes the reverse-import transitive closure starting from `seed_files`.
pub(crate) fn reverse_closure(graph: &RepoGraph, seed_files: &[String]) -> HashSet<String> {
    let mut visited: HashSet<String> = seed_files.iter().cloned().collect();
    let mut q: VecDeque<String> = seed_files.iter().cloned().collect();
    while let Some(cur) = q.pop_front() {
        if let Some(importers) = graph.reverse_deps.get(&cur) {
            for imp in importers {
                if visited.insert(imp.clone()) {
                    q.push_back(imp.clone());
                }
            }
        }
    }
    visited
}

/// Executes `ztest` / `ztest quick` (`--affected` or `--all`).
pub(crate) fn run_smart_quick(all: bool, base_rev: Option<&str>, extra_args: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        let _ = writeln!(std::io::stderr(), "ztest: cannot resolve workspace directory");
        return 1;
    };
    let graph = build_or_load_repo_graph(&ws);
    if !graph.stacks.has_rust
        && !graph.stacks.has_python
        && !graph.stacks.has_vitest
        && !graph.stacks.has_jest
        && !graph.stacks.has_go
    {
        let _ = writeln!(
            std::io::stderr(),
            "ztest quick: no supported test stack detected in {} (expected Cargo.toml, pyproject.toml, package.json, or go.mod)",
            ws.worktree_root.display()
        );
        return 2;
    }

    let changed_opt: Option<Vec<String>> = if all {
        None
    } else {
        match git_changed_rel_files(&ws, base_rev) {
            GitChanges::Clean => {
                let msg = if let Some(rev) = base_rev {
                    format!("PASS ztest quick: 0 files changed vs '{rev}'")
                } else {
                    "PASS ztest quick: working tree clean (0 changed files; pass `--all` or `--base HEAD~1` to force run)".to_string()
                };
                let _ = writeln!(std::io::stdout(), "{msg}");
                return 0;
            }
            GitChanges::Dirty(v) => Some(v),
            GitChanges::Unavailable => {
                if let Some(rev) = base_rev {
                    let _ = writeln!(
                        std::io::stderr(),
                        "ztest quick: git revision '{rev}' unavailable or invalid"
                    );
                    return 2;
                }
                // Non-git directory or git unavailable: run full suite conservatively!
                None
            }
        }
    };

    let ledger = CoFailureLedger::load(&ws);
    let cofail_scores = changed_opt.as_ref().map(|c| ledger.priority_scores(c)).unwrap_or_default();

    let seen_bins = parse_seen_bins_env();
    let mut overall_rc = 0i32;
    let mut failed_records = Vec::new();
    let mut ran_any = false;

    // 1. Rust stack
    if graph.stacks.has_rust {
        let plan = plan_rust_tests(&graph, changed_opt.as_deref());
        if let Some((use_all, crates)) = plan {
            ran_any = true;
            let (tool, kind, mut args) = choose_rust_runner(&ws.worktree_root, &seen_bins);
            if !use_all {
                for c in &crates {
                    args.push(OsString::from("-p"));
                    args.push(OsString::from(c));
                }
            }
            args.extend_from_slice(extra_args);
            let Some((bin, next_seen)) =
                resolve_real_tool_binary(&tool, &seen_bins, Some(&ws.worktree_root), true)
            else {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest quick: required Rust runner '{tool}' not found on PATH"
                );
                return 127;
            };
            let out = run_distilled_command(
                &bin,
                &tool,
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                kind,
            );
            if out.exit_code != 0 {
                overall_rc = out.exit_code;
                failed_records.push(FailedSuiteRecord {
                    kind_tag: runner_kind_to_tag(kind),
                    tool_name: tool,
                    targets: out.failed_targets,
                });
            }
        }
    }

    // 2. Python stack (`pytest`)
    if graph.stacks.has_python {
        let py_plan = plan_file_tests(&graph, LANG_PYTHON, changed_opt.as_deref(), &cofail_scores);
        if let Some(files_opt) = py_plan {
            let Some((bin, next_seen)) =
                resolve_real_tool_binary("pytest", &seen_bins, Some(&ws.worktree_root), true)
            else {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest quick: required Python runner 'pytest' not found on PATH"
                );
                return 127;
            };
            ran_any = true;
            let mut args: Vec<OsString> = Vec::new();
            if let Some(test_files) = files_opt {
                for tf in test_files {
                    args.push(OsString::from(tf));
                }
            }
            args.extend_from_slice(extra_args);
            let out = run_distilled_command(
                &bin,
                "pytest",
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::Pytest,
            );
            if out.exit_code != 0 {
                if overall_rc == 0 {
                    overall_rc = out.exit_code;
                }
                failed_records.push(FailedSuiteRecord {
                    kind_tag: runner_kind_to_tag(RunnerKind::Pytest),
                    tool_name: "pytest".into(),
                    targets: out.failed_targets,
                });
            }
        }
    }

    // 3. TypeScript / JS stack (`vitest` or `jest`)
    if graph.stacks.has_vitest || graph.stacks.has_jest {
        let js_plan = plan_file_tests(&graph, LANG_JS, changed_opt.as_deref(), &cofail_scores);
        if let Some(files_opt) = js_plan {
            let (tool, kind) = if graph.stacks.has_vitest {
                ("vitest", RunnerKind::Vitest)
            } else {
                ("jest", RunnerKind::Jest)
            };
            let Some((bin, next_seen)) =
                resolve_real_tool_binary(tool, &seen_bins, Some(&ws.worktree_root), true)
            else {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest quick: required JS/TS runner '{tool}' not found on PATH"
                );
                return 127;
            };
            ran_any = true;
            let mut args = Vec::new();
            if kind == RunnerKind::Vitest {
                args.push(OsString::from("run"));
            }
            if let Some(test_files) = files_opt {
                for tf in test_files {
                    args.push(OsString::from(tf));
                }
            }
            args.extend_from_slice(extra_args);
            let out =
                run_distilled_command(&bin, tool, &args, Some(&ws.worktree_root), &next_seen, kind);
            if out.exit_code != 0 {
                if overall_rc == 0 {
                    overall_rc = out.exit_code;
                }
                failed_records.push(FailedSuiteRecord {
                    kind_tag: runner_kind_to_tag(kind),
                    tool_name: tool.into(),
                    targets: out.failed_targets,
                });
            }
        }
    }

    // 4. Go stack (`go test`)
    if graph.stacks.has_go {
        let go_plan = plan_go_tests(&graph, changed_opt.as_deref());
        if let Some(pkgs) = go_plan {
            let Some((bin, next_seen)) =
                resolve_real_tool_binary("go", &seen_bins, Some(&ws.worktree_root), true)
            else {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest quick: required Go runner 'go' not found on PATH"
                );
                return 127;
            };
            ran_any = true;
            let mut args = vec![OsString::from("test")];
            for p in pkgs {
                args.push(OsString::from(p));
            }
            args.extend_from_slice(extra_args);
            let out = run_distilled_command(
                &bin,
                "go",
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::GoTest,
            );
            if out.exit_code != 0 {
                if overall_rc == 0 {
                    overall_rc = out.exit_code;
                }
                failed_records.push(FailedSuiteRecord {
                    kind_tag: runner_kind_to_tag(RunnerKind::GoTest),
                    tool_name: "go".into(),
                    targets: out.failed_targets,
                });
            }
        }
    }

    if !ran_any {
        let _ = writeln!(std::io::stdout(), "PASS ztest quick: 0 tests affected by changed files");
        return 0;
    }

    // Persist rerun-failed & co-failure history
    save_last_failed(&ws, &failed_records);
    if overall_rc != 0
        && let Some(ref changed) = changed_opt
        && !changed.is_empty()
    {
        let mut mut_ledger = ledger;
        for rec in &failed_records {
            mut_ledger.record_co_failures(changed, &rec.targets);
        }
        mut_ledger.save(&ws);
    }

    overall_rc
}

/// Executes `ztest failed` across all runners that failed on the previous run in this worktree.
pub(crate) fn run_rerun_failed(extra_args: &[OsString]) -> i32 {
    let Some(ws) = WorkspaceIdentity::resolve(None) else { return 1 };
    let records = load_last_failed(&ws);
    if records.is_empty() {
        let _ = writeln!(
            std::io::stdout(),
            "PASS ztest failed: 0 previously failed tests recorded in this worktree"
        );
        return 0;
    }

    let seen_bins = parse_seen_bins_env();
    let mut overall_rc = 0i32;
    let mut still_failing = Vec::new();

    for rec in records {
        let Some(kind) = tag_to_runner_kind(rec.kind_tag) else { continue };
        let Some((bin, next_seen)) =
            resolve_real_tool_binary(&rec.tool_name, &seen_bins, Some(&ws.worktree_root), true)
        else {
            let _ = writeln!(
                std::io::stderr(),
                "ztest failed: runner '{}' not found on PATH (keeping failed target record)",
                rec.tool_name
            );
            if overall_rc == 0 {
                overall_rc = 127;
            }
            still_failing.push(rec);
            continue;
        };

        let mut args = build_rerun_args(kind, &rec.tool_name, &rec.targets);
        args.extend_from_slice(extra_args);

        let out = run_distilled_command(
            &bin,
            &rec.tool_name,
            &args,
            Some(&ws.worktree_root),
            &next_seen,
            kind,
        );
        if out.exit_code != 0 {
            if overall_rc == 0 {
                overall_rc = out.exit_code;
            }
            still_failing.push(FailedSuiteRecord {
                kind_tag: rec.kind_tag,
                tool_name: rec.tool_name,
                targets: if out.failed_targets.is_empty() {
                    rec.targets
                } else {
                    out.failed_targets
                },
            });
        }
    }

    save_last_failed(&ws, &still_failing);
    overall_rc
}

fn build_rerun_args(kind: RunnerKind, tool_name: &str, targets: &[String]) -> Vec<OsString> {
    match kind {
        RunnerKind::Pytest => targets.iter().map(OsString::from).collect(),
        RunnerKind::Unittest => {
            let mut v = Vec::new();
            let stem = Path::new(tool_name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(tool_name)
                .to_ascii_lowercase();
            if stem.starts_with("python") {
                v.push(OsString::from("-m"));
                v.push(OsString::from("unittest"));
            }
            v.extend(targets.iter().map(OsString::from));
            v
        }
        RunnerKind::CargoNextest => {
            let mut v = Vec::new();
            if tool_name == "cargo" {
                v.push(OsString::from("nextest"));
            }
            v.push(OsString::from("run"));
            let expr =
                targets.iter().map(|t| format!("test(={t})")).collect::<Vec<_>>().join(" | ");
            v.push(OsString::from("-E"));
            v.push(OsString::from(expr));
            v
        }
        RunnerKind::CargoTest => {
            let mut v = vec![OsString::from("test")];
            if targets.len() == 1 {
                v.push(OsString::from(&targets[0]));
                v.push(OsString::from("--"));
                v.push(OsString::from("--exact"));
            } else {
                v.push(OsString::from("--"));
                for t in targets {
                    v.push(OsString::from(t));
                }
            }
            v
        }
        RunnerKind::Vitest => {
            let mut v = vec![OsString::from("run")];
            for t in targets {
                v.push(OsString::from(t));
            }
            v
        }
        RunnerKind::Jest => targets.iter().map(OsString::from).collect(),
        RunnerKind::GoTest => {
            let mut v =
                vec![OsString::from("test"), OsString::from("./..."), OsString::from("-run")];
            let pat = format!(
                "^({})$",
                targets
                    .iter()
                    .map(|t| t.split('/').next().unwrap_or(t))
                    .collect::<Vec<_>>()
                    .join("|")
            );
            v.push(OsString::from(pat));
            v
        }
        _ => Vec::new(),
    }
}

fn choose_rust_runner(root: &Path, seen_bins: &[PathBuf]) -> (String, RunnerKind, Vec<OsString>) {
    if resolve_real_tool_binary("cargo-nextest", seen_bins, Some(root), true).is_some() {
        return (
            "cargo".into(),
            RunnerKind::CargoNextest,
            vec![OsString::from("nextest"), OsString::from("run")],
        );
    }
    ("cargo".into(), RunnerKind::CargoTest, vec![OsString::from("test")])
}

fn is_pure_doc_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".rst")
        || lower.ends_with(".adoc")
        || lower.starts_with("docs/")
        || lower == "license"
        || lower.starts_with("license-")
}

/// Returns `None` if 0 Rust files/configs were affected, `Some((true, []))` for full workspace,
/// or `Some((false, affected_crate_names))` for targeted workspace packages.
fn plan_rust_tests(graph: &RepoGraph, changed: Option<&[String]>) -> Option<(bool, Vec<String>)> {
    let Some(changed_files) = changed else {
        return Some((true, Vec::new()));
    };
    if graph.capped_or_oversize {
        return Some((true, Vec::new()));
    }
    let mut touched_root_cfg = false;
    let mut seed_crates = HashSet::new();
    let mut any_rust_relevant = false;

    for cf in changed_files {
        if is_pure_doc_file(cf) {
            continue;
        }
        if matches!(
            cf.as_str(),
            "Cargo.toml"
                | "Cargo.lock"
                | "rust-toolchain.toml"
                | "rust-toolchain"
                | ".cargo/config.toml"
                | ".cargo/config"
        ) {
            touched_root_cfg = true;
            any_rust_relevant = true;
        } else if cf.ends_with(".rs")
            || cf.ends_with("/Cargo.toml")
            || cf.ends_with("build.rs")
            || classify_file_lang(cf).is_none()
        {
            any_rust_relevant = true;
            if let Some(pkg) = owning_cargo_pkg(&graph.stacks.cargo_packages, cf) {
                seed_crates.insert(pkg.name.clone());
            } else {
                touched_root_cfg = true;
            }
        }
    }

    if !any_rust_relevant {
        return None;
    }
    if touched_root_cfg || graph.stacks.cargo_packages.len() <= 1 {
        return Some((true, Vec::new()));
    }

    // Reverse crate closure across Cargo workspace path dependencies
    let mut affected = seed_crates.clone();
    let mut q: VecDeque<String> = seed_crates.into_iter().collect();
    while let Some(c) = q.pop_front() {
        for pkg in &graph.stacks.cargo_packages {
            if pkg.local_deps.contains(&c) && affected.insert(pkg.name.clone()) {
                q.push_back(pkg.name.clone());
            }
        }
    }
    let mut list: Vec<String> = affected.into_iter().collect();
    list.sort();
    Some((false, list))
}

pub(crate) fn owning_cargo_pkg<'a>(pkgs: &'a [CargoPkg], rel_path: &str) -> Option<&'a CargoPkg> {
    pkgs.iter()
        .filter(|p| {
            p.rel_dir.is_empty()
                || rel_path == p.rel_dir
                || rel_path.starts_with(&format!("{}/", p.rel_dir))
        })
        .max_by_key(|p| p.rel_dir.len())
}

/// Returns `None` if 0 tests affected, `Some(None)` for full suite, or `Some(Some(ranked_test_files))`.
fn plan_file_tests(
    graph: &RepoGraph,
    lang: u8,
    changed: Option<&[String]>,
    cofail_scores: &HashMap<String, u32>,
) -> Option<Option<Vec<String>>> {
    let Some(changed_files) = changed else {
        return Some(None);
    };
    if graph.capped_or_oversize || (lang == LANG_JS && graph.stacks.has_custom_ts_paths) {
        return Some(None);
    }

    // Config, nested package config, or non-code fixture/snapshot/data change triggers full suite conservatively!
    for cf in changed_files {
        if is_pure_doc_file(cf) {
            continue;
        }
        let fname = Path::new(cf).file_name().and_then(|s| s.to_str()).unwrap_or(cf);
        if lang == LANG_PYTHON
            && (matches!(
                fname,
                "pyproject.toml"
                    | "pytest.ini"
                    | "setup.cfg"
                    | "tox.ini"
                    | "requirements.txt"
                    | "uv.lock"
            ) || cf == "conftest.py"
                || cf == "tests/conftest.py")
        {
            return Some(None);
        }
        if lang == LANG_JS
            && (fname == "package.json"
                || fname.starts_with("tsconfig")
                || fname.starts_with("vitest.config")
                || fname.starts_with("jest.config")
                || fname.starts_with("babel.config"))
        {
            return Some(None);
        }
        // Unclassified non-source fixture/asset file (`.json`, `.yaml`, `.sql`, `.snap`, etc.)
        if classify_file_lang(cf).is_none()
            && !cf.ends_with("Cargo.toml")
            && !cf.ends_with("Cargo.lock")
            && !cf.ends_with("go.mod")
            && !cf.ends_with("go.sum")
        {
            return Some(None);
        }
    }

    let mut seeds = Vec::new();
    let mut conftest_dirs = Vec::new();
    for cf in changed_files {
        if cf.ends_with("/conftest.py")
            && lang == LANG_PYTHON
            && let Some((dir, _)) = cf.rsplit_once('/')
        {
            conftest_dirs.push(format!("{dir}/"));
        }
        if graph.files.get(cf).is_some_and(|f| f.lang == lang) {
            seeds.push(cf.clone());
        } else if classify_file_lang(cf) == Some(lang) {
            // Deleted or >2MiB file of this language -> run full suite safely!
            return Some(None);
        }
    }
    if seeds.is_empty() && conftest_dirs.is_empty() {
        return None;
    }

    let closure = reverse_closure(graph, &seeds);
    let mut selected_tests: HashSet<String> = HashSet::new();

    for path in &closure {
        if lang == LANG_PYTHON {
            if path == "conftest.py" || path == "tests/conftest.py" {
                return Some(None);
            }
            if path.ends_with("/conftest.py")
                && let Some((dir, _)) = path.rsplit_once('/')
            {
                conftest_dirs.push(format!("{dir}/"));
            }
        }
        if let Some(facts) = graph.files.get(path)
            && facts.lang == lang
            && facts.is_test
        {
            selected_tests.insert(path.clone());
        }
    }
    for prefix in &conftest_dirs {
        for (path, facts) in &graph.files {
            if facts.lang == lang && facts.is_test && path.starts_with(prefix) {
                selected_tests.insert(path.clone());
            }
        }
    }

    // Naming-convention companion match (`src/auth/token.py` -> `tests/**/test_token.py`, `token.test.ts`)
    let mut changed_stems = HashSet::new();
    for s in &seeds {
        if let Some(stem) = Path::new(s).file_stem().and_then(|x| x.to_str()) {
            let clean =
                stem.strip_prefix("test_").or_else(|| stem.strip_suffix("_test")).unwrap_or(stem);
            if !clean.is_empty() && clean != "__init__" && clean != "index" {
                changed_stems.insert(clean.to_string());
            }
        }
    }
    for (path, facts) in &graph.files {
        if facts.lang == lang
            && facts.is_test
            && let Some(fname) = Path::new(path).file_name().and_then(|x| x.to_str())
            && changed_stems.iter().any(|st| {
                fname == format!("test_{st}.py")
                    || fname == format!("{st}_test.py")
                    || fname.starts_with(&format!("{st}.test."))
                    || fname.starts_with(&format!("{st}.spec."))
            })
        {
            selected_tests.insert(path.clone());
        }
    }

    // Include any historical co-failing test files whose file still exists!
    for target in cofail_scores.keys() {
        let file_part = target.split("::").next().unwrap_or(target);
        if graph.files.get(file_part).is_some_and(|f| f.lang == lang && f.is_test) {
            selected_tests.insert(file_part.to_string());
        }
    }

    if selected_tests.is_empty() {
        return None;
    }

    // Rank: highest co-failure count FIRST, then directly edited test files, then alphabetical!
    let seed_set: HashSet<&String> = seeds.iter().collect();
    let mut ranked: Vec<String> = selected_tests.into_iter().collect();
    ranked.sort_by(|a, b| {
        let score_of = |p: &str| -> u32 {
            cofail_scores
                .iter()
                .filter(|(k, _)| k.as_str() == p || k.starts_with(&format!("{p}::")))
                .map(|(_, &v)| v)
                .fold(0u32, u32::saturating_add)
        };
        score_of(b)
            .cmp(&score_of(a))
            .then_with(|| seed_set.contains(b).cmp(&seed_set.contains(a)))
            .then_with(|| a.cmp(b))
    });
    Some(Some(ranked))
}

fn plan_go_tests(graph: &RepoGraph, changed: Option<&[String]>) -> Option<Vec<String>> {
    let Some(changed_files) = changed else {
        return Some(vec!["./...".into()]);
    };
    if graph.capped_or_oversize
        || changed_files.iter().any(|c| {
            matches!(c.as_str(), "go.mod" | "go.sum" | "go.work" | "go.work.sum")
                || c.contains("testdata/")
                || (!is_pure_doc_file(c) && classify_file_lang(c).is_none())
        })
    {
        return Some(vec!["./...".into()]);
    }
    let seeds: Vec<String> = changed_files.iter().filter(|c| c.ends_with(".go")).cloned().collect();
    if seeds.is_empty() {
        return None;
    }
    if seeds.iter().any(|s| !graph.files.contains_key(s)) {
        // Deleted or >2MiB `.go` file: run `./...` so broken callers across packages are caught!
        return Some(vec!["./...".into()]);
    }

    // In Go, all `.go` files in the same directory share one package, so expand seeds to package peers!
    let mut pkg_dirs: HashSet<String> = seeds.iter().map(|s| parent_dir_rel(s)).collect();
    let mut expanded_seeds = seeds;
    for (p, f) in &graph.files {
        if f.lang == LANG_GO && pkg_dirs.contains(&parent_dir_rel(p)) {
            expanded_seeds.push(p.clone());
        }
    }
    let closure = reverse_closure(graph, &expanded_seeds);
    for p in &closure {
        if graph.files.get(p).is_some_and(|f| f.lang == LANG_GO) {
            pkg_dirs.insert(parent_dir_rel(p));
        }
    }
    // Keep packages that actually contain at least one `*_test.go` file
    let mut out = Vec::new();
    for dir in pkg_dirs {
        let has_test = graph
            .files
            .iter()
            .any(|(p, f)| f.lang == LANG_GO && f.is_test && parent_dir_rel(p) == dir);
        if has_test {
            out.push(if dir.is_empty() { ".".into() } else { format!("./{dir}") });
        }
    }
    if out.is_empty() {
        None
    } else {
        out.sort();
        Some(out)
    }
}

pub(crate) fn parent_dir_rel(rel: &str) -> String {
    rel.rsplit_once('/').map_or_else(String::new, |(d, _)| d.to_string())
}

fn dir_contains_ext(dir: &Path, ext: &str) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for ent in rd.flatten().take(128) {
        let p = ent.path();
        if p.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.ends_with(ext)) {
            return true;
        }
        if ent.file_type().is_ok_and(|ft| ft.is_dir()) && dir_contains_ext(&p, ext) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Stack Discovery & Fast Static Import Extraction
// ---------------------------------------------------------------------------

fn detect_stacks(root: &Path) -> DetectedStacks {
    let mut s = DetectedStacks::default();
    if root.join("Cargo.toml").is_file() {
        s.has_rust = true;
        s.cargo_packages = discover_cargo_packages(root);
    }
    if ["pyproject.toml", "pytest.ini", "setup.cfg", "tox.ini"]
        .iter()
        .any(|f| root.join(f).is_file())
        || dir_contains_ext(&root.join("tests"), ".py")
    {
        s.has_python = true;
    }
    if let Ok(pkg_b) = read_bounded_regular_file(&root.join("package.json"), 512 * 1024) {
        let txt = String::from_utf8_lossy(&pkg_b);
        if txt.contains("\"vitest\"")
            || root.join("vitest.config.ts").is_file()
            || root.join("vitest.config.js").is_file()
            || root.join("vitest.config.mts").is_file()
        {
            s.has_vitest = true;
        } else if txt.contains("\"jest\"")
            || root.join("jest.config.js").is_file()
            || root.join("jest.config.ts").is_file()
            || root.join("jest.config.mjs").is_file()
        {
            s.has_jest = true;
        }
    }
    for ts_name in ["tsconfig.json", "tsconfig.base.json"] {
        if let Ok(ts_b) = read_bounded_regular_file(&root.join(ts_name), 256 * 1024) {
            let txt = String::from_utf8_lossy(&ts_b);
            if txt.contains("\"paths\"") {
                s.has_custom_ts_paths = true;
            }
        }
    }
    if let Ok(gomod) = read_bounded_regular_file(&root.join("go.mod"), 128 * 1024) {
        s.has_go = true;
        let txt = String::from_utf8_lossy(&gomod);
        s.go_module = txt
            .lines()
            .find_map(|l| l.trim().strip_prefix("module ").map(|m| m.trim().to_string()));
    }
    s
}

fn discover_cargo_packages(root: &Path) -> Vec<CargoPkg> {
    let root_ws_paths = read_bounded_regular_file(&root.join("Cargo.toml"), 256 * 1024)
        .map(|b| parse_workspace_dep_paths(root, &String::from_utf8_lossy(&b)))
        .unwrap_or_default();

    let mut pkgs = Vec::new();
    let mut q = VecDeque::from([(root.to_path_buf(), String::new(), 0usize)]);
    while let Some((dir, rel, depth)) = q.pop_front() {
        if depth > 4 {
            continue;
        }
        let toml_path = dir.join("Cargo.toml");
        if let Ok(raw) = read_bounded_regular_file(&toml_path, 256 * 1024) {
            let txt = String::from_utf8_lossy(&raw);
            if let Some(pkg_name) = parse_cargo_pkg_name(&txt) {
                let local_deps = parse_cargo_path_dep_names(&dir, &txt, &root_ws_paths);
                pkgs.push(CargoPkg { name: pkg_name, rel_dir: rel.clone(), local_deps });
            }
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let nb = ent.file_name();
            let b = nb.as_encoded_bytes();
            if matches!(b, b".git" | b"target" | b"node_modules" | b".venv" | b"vendor") {
                continue;
            }
            if ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                let name = nb.to_string_lossy();
                let child_rel =
                    if rel.is_empty() { name.into_owned() } else { format!("{rel}/{name}") };
                q.push_back((ent.path(), child_rel, depth + 1));
            }
        }
    }
    pkgs
}

fn parse_cargo_pkg_name(toml_txt: &str) -> Option<String> {
    let mut in_pkg = false;
    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
            continue;
        }
        if in_pkg
            && let Some(rhs) = t.strip_prefix("name")
            && let Some(eq) = rhs.trim_start().strip_prefix('=')
        {
            let val = eq.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn resolve_dep_real_pkg_name(base_dir: &Path, dep_rel: &str, fallback_key: &str) -> String {
    let dep_toml = base_dir.join(dep_rel).join("Cargo.toml");
    if let Ok(raw) = read_bounded_regular_file(&dep_toml, 128 * 1024)
        && let Some(real_name) = parse_cargo_pkg_name(&String::from_utf8_lossy(&raw))
    {
        return real_name;
    }
    fallback_key.trim_matches('"').to_string()
}

fn parse_workspace_dep_paths(root: &Path, toml_txt: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut in_ws_deps = false;
    let mut cur_subtable_dep: Option<String> = None;

    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.is_empty() {
            continue;
        }
        if let Some(hdr) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let h = hdr.trim();
            in_ws_deps = h == "workspace.dependencies";
            cur_subtable_dep = h.strip_prefix("workspace.dependencies.").map(str::to_string);
            continue;
        }
        if let Some(ref dep_key) = cur_subtable_dep {
            if let Some(rhs) = t.strip_prefix("path")
                && let Some(eq) = rhs.trim_start().strip_prefix('=')
                && let Some(dep_rel) = extract_quoted_literal(eq)
            {
                map.insert(dep_key.clone(), resolve_dep_real_pkg_name(root, &dep_rel, dep_key));
            }
        } else if in_ws_deps && let Some((lhs, rhs)) = t.split_once('=') {
            let lhs_trim = lhs.trim();
            if let Some(dep_key) = lhs_trim.strip_suffix(".path")
                && let Some(dep_rel) = extract_quoted_literal(rhs)
            {
                let key = dep_key.trim().trim_matches('"');
                map.insert(key.to_string(), resolve_dep_real_pkg_name(root, &dep_rel, key));
            } else if rhs.contains("path")
                && let Some(p_idx) = rhs.find("path")
                && let Some(dep_rel) = extract_quoted_literal(&rhs[p_idx..])
            {
                let key = lhs_trim.trim_matches('"');
                map.insert(key.to_string(), resolve_dep_real_pkg_name(root, &dep_rel, key));
            }
        }
    }
    map
}

fn is_dep_section_header(hdr: &str) -> Option<Option<String>> {
    if hdr.starts_with("workspace.") {
        return None;
    }
    // Handles `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`,
    // `[target.'cfg(...)'.dependencies]`, AND `[dependencies.foo]` subtables!
    for base in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if hdr == base || hdr.ends_with(&format!(".{base}")) {
            return Some(None);
        }
        if let Some((_, sub)) = hdr.rsplit_once(&format!("{base}."))
            && !sub.contains('.')
        {
            return Some(Some(sub.trim_matches('"').to_string()));
        }
    }
    None
}

fn parse_cargo_path_dep_names(
    pkg_dir: &Path,
    toml_txt: &str,
    ws_deps: &HashMap<String, String>,
) -> Vec<String> {
    let mut deps = Vec::new();
    let mut in_dep_table = false;
    let mut subtable_dep: Option<String> = None;

    for line in toml_txt.lines() {
        let t = line.split('#').next().unwrap_or("").trim();
        if t.is_empty() {
            continue;
        }
        if let Some(hdr) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            match is_dep_section_header(hdr.trim()) {
                Some(None) => {
                    in_dep_table = true;
                    subtable_dep = None;
                }
                Some(Some(dep_key)) => {
                    in_dep_table = false;
                    subtable_dep = Some(dep_key);
                }
                None => {
                    in_dep_table = false;
                    subtable_dep = None;
                }
            }
            continue;
        }

        if let Some(ref dep_key) = subtable_dep {
            if let Some(rhs) = t.strip_prefix("path")
                && let Some(eq) = rhs.trim_start().strip_prefix('=')
                && let Some(dep_rel) = extract_quoted_literal(eq)
            {
                deps.push(resolve_dep_real_pkg_name(pkg_dir, &dep_rel, dep_key));
            } else if t.starts_with("workspace")
                && t.contains("true")
                && let Some(real) = ws_deps.get(dep_key)
            {
                deps.push(real.clone());
            }
            continue;
        }

        if in_dep_table && let Some((lhs, rhs)) = t.split_once('=') {
            let lhs_trim = lhs.trim();
            if let Some(dep_key) = lhs_trim.strip_suffix(".path")
                && let Some(dep_rel) = extract_quoted_literal(rhs)
            {
                let key = dep_key.trim().trim_matches('"');
                deps.push(resolve_dep_real_pkg_name(pkg_dir, &dep_rel, key));
            } else if let Some(dep_key) = lhs_trim.strip_suffix(".workspace")
                && rhs.contains("true")
                && let Some(real) = ws_deps.get(dep_key.trim().trim_matches('"'))
            {
                deps.push(real.clone());
            } else if rhs.contains("path")
                && let Some(p_idx) = rhs.find("path")
                && let Some(dep_rel) = extract_quoted_literal(&rhs[p_idx..])
            {
                let key = lhs_trim.trim_matches('"');
                deps.push(resolve_dep_real_pkg_name(pkg_dir, &dep_rel, key));
            } else if rhs.contains("workspace")
                && rhs.contains("true")
                && let Some(real) = ws_deps.get(lhs_trim.trim_matches('"'))
            {
                deps.push(real.clone());
            }
        }
    }
    deps.sort();
    deps.dedup();
    deps
}

pub(crate) fn walk_source_files(root: &Path, cap: usize) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut hit_cap = false;
    let mut q = VecDeque::from([(root.to_path_buf(), String::new())]);
    while let Some((dir, prefix)) = q.pop_front() {
        if out.len() >= cap {
            hit_cap = true;
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let fname = ent.file_name();
            let nb = fname.as_encoded_bytes();
            if matches!(
                nb,
                b".git"
                    | b"target"
                    | b"node_modules"
                    | b".venv"
                    | b"venv"
                    | b"__pycache__"
                    | b".pytest_cache"
                    | b".ruff_cache"
                    | b".mypy_cache"
                    | b"dist"
                    | b".next"
                    | b"coverage"
            ) {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            let name = fname.to_string_lossy();
            let rel =
                if prefix.is_empty() { name.into_owned() } else { format!("{prefix}/{name}") };
            if ft.is_dir() {
                q.push_back((ent.path(), rel));
            } else if ft.is_file() {
                out.push(rel);
                if out.len() >= cap {
                    hit_cap = true;
                    break;
                }
            }
        }
    }
    (out, hit_cap)
}

pub(crate) fn classify_file_lang(rel: &str) -> Option<u8> {
    if rel.ends_with(".rs") {
        Some(LANG_RUST)
    } else if rel.ends_with(".py") || rel.ends_with(".pyi") {
        Some(LANG_PYTHON)
    } else if [".ts", ".tsx", ".js", ".jsx", ".mjs", ".mts", ".cjs", ".cts"]
        .iter()
        .any(|e| rel.ends_with(e))
    {
        Some(LANG_JS)
    } else if rel.ends_with(".go") {
        Some(LANG_GO)
    } else {
        None
    }
}

fn detect_is_test_file(rel: &str, lang: u8, text: &str) -> bool {
    let fname = Path::new(rel).file_name().and_then(|n| n.to_str()).unwrap_or(rel);
    match lang {
        LANG_PYTHON => {
            (fname.starts_with("test_") && fname.ends_with(".py")) || fname.ends_with("_test.py")
        }
        LANG_JS => {
            fname.contains(".test.") || fname.contains(".spec.") || rel.contains("__tests__/")
        }
        LANG_GO => fname.ends_with("_test.go"),
        LANG_RUST => {
            rel.starts_with("tests/")
                || rel.contains("/tests/")
                || text.contains("#[test]")
                || text.contains("#[tokio::test")
        }
        _ => false,
    }
}

fn extract_raw_imports(lang: u8, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    match lang {
        LANG_PYTHON => {
            let mut pending_from_mod: Option<String> = None;
            for line in text.lines() {
                let no_comment = line.split('#').next().unwrap_or("");
                let t = no_comment.trim();
                if t.is_empty() {
                    continue;
                }
                if let Some(ref mod_part) = pending_from_mod {
                    for item in t.split(',') {
                        let cleaned =
                            item.trim_matches(|c: char| c.is_whitespace() || c == '(' || c == ')');
                        let sym = cleaned.split_whitespace().next().unwrap_or("");
                        if !sym.is_empty() && sym != "*" {
                            out.push(join_py_from_sym(mod_part, sym));
                        }
                    }
                    if t.contains(')') {
                        pending_from_mod = None;
                    }
                    continue;
                }
                if let Some(rest) = t.strip_prefix("from ") {
                    let mod_part = rest.split_whitespace().next().unwrap_or("");
                    if !mod_part.is_empty() {
                        out.push(mod_part.to_string());
                        let split_imp = rest
                            .split_once(" import ")
                            .map(|(_, r)| (r, false))
                            .or_else(|| rest.split_once(" import(").map(|(_, r)| (r, true)));
                        if let Some((rhs, implicit_open)) = split_imp {
                            for item in rhs.split(',') {
                                let cleaned = item.trim_matches(|c: char| {
                                    c.is_whitespace() || c == '(' || c == ')'
                                });
                                let sym = cleaned.split_whitespace().next().unwrap_or("");
                                if !sym.is_empty() && sym != "*" {
                                    out.push(join_py_from_sym(mod_part, sym));
                                }
                            }
                            if (implicit_open || rhs.contains('(')) && !rhs.contains(')') {
                                pending_from_mod = Some(mod_part.to_string());
                            }
                        }
                    }
                } else if let Some(rest) = t.strip_prefix("import ") {
                    for part in rest.split(',') {
                        let m = part.split_whitespace().next().unwrap_or("");
                        if !m.is_empty() {
                            out.push(m.to_string());
                        }
                    }
                }
            }
        }
        LANG_JS => {
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("//") {
                    continue;
                }
                if let Some((_, rhs)) = t.split_once(" from ") {
                    if let Some(spec) = extract_quoted_literal(rhs) {
                        out.push(spec);
                    }
                } else if t.starts_with("import ")
                    && let Some(spec) = extract_quoted_literal(t)
                {
                    out.push(spec);
                }
                if let Some(idx) = t.find("require(").or_else(|| t.find("import("))
                    && let Some(spec) = extract_quoted_literal(&t[idx..])
                {
                    out.push(spec);
                }
            }
        }
        LANG_RUST => {
            let mut pending_path_attr: Option<String> = None;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("#[path")
                    && let Some(p) = extract_quoted_literal(t)
                {
                    pending_path_attr = Some(p);
                    continue;
                }
                // Match `mod x;`, `pub mod x;`, `pub(crate) mod x;`, `pub(super) mod x;`, `pub(in ...) mod x;`
                let mod_rhs = t.strip_prefix("mod ").or_else(|| {
                    t.strip_prefix("pub").and_then(|r| {
                        let r = r.trim_start();
                        if let Some(after_paren) = r.strip_prefix('(') {
                            after_paren
                                .split_once(')')
                                .and_then(|(_, rest)| rest.trim_start().strip_prefix("mod "))
                        } else {
                            r.strip_prefix("mod ")
                        }
                    })
                });
                if let Some(rest) = mod_rhs
                    && let Some(m) = rest.strip_suffix(';')
                {
                    let ident = m.trim().trim_start_matches("r#");
                    if let Some(explicit_p) = pending_path_attr.take() {
                        out.push(format!("path:{explicit_p}"));
                    } else if ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        out.push(format!("mod:{ident}"));
                    }
                    continue;
                }
                pending_path_attr = None;

                let use_rhs = t.strip_prefix("use ").or_else(|| {
                    t.strip_prefix("pub").and_then(|r| {
                        let r = r.trim_start();
                        if let Some(after_paren) = r.strip_prefix('(') {
                            after_paren
                                .split_once(')')
                                .and_then(|(_, rest)| rest.trim_start().strip_prefix("use "))
                        } else {
                            r.strip_prefix("use ")
                        }
                    })
                });
                if let Some(u) = use_rhs {
                    for prefix_kind in
                        [("crate::", "crate:"), ("super::", "super:"), ("self::", "self:")]
                    {
                        if let Some(rest) = u.strip_prefix(prefix_kind.0) {
                            if let Some(brace) = rest.strip_prefix('{') {
                                for item in brace.trim_end_matches([';', '}']).split(',') {
                                    let seg = item.trim().split([':', ' ']).next().unwrap_or("");
                                    if !seg.is_empty() && seg != "self" {
                                        out.push(format!("{}{seg}", prefix_kind.1));
                                    }
                                }
                            } else {
                                let seg = rest.split([':', ';', '{', ' ']).next().unwrap_or("");
                                if !seg.is_empty() {
                                    out.push(format!("{}{seg}", prefix_kind.1));
                                }
                            }
                        }
                    }
                }
            }
        }
        LANG_GO => {
            let mut in_block = false;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("import (") || t == "import(" {
                    in_block = true;
                    continue;
                }
                if in_block {
                    if t.starts_with(')') {
                        in_block = false;
                        continue;
                    }
                    if let Some(spec) = extract_quoted_literal(t) {
                        out.push(spec);
                    }
                } else if let Some(rest) = t.strip_prefix("import ")
                    && let Some(spec) = extract_quoted_literal(rest)
                {
                    out.push(spec);
                }
            }
        }
        _ => {}
    }
    out.sort();
    out.dedup();
    out
}

fn join_py_from_sym(mod_part: &str, sym: &str) -> String {
    if mod_part.bytes().all(|b| b == b'.') {
        format!("{mod_part}{sym}")
    } else {
        format!("{mod_part}.{sym}")
    }
}

fn extract_quoted_literal(s: &str) -> Option<String> {
    let code_part = s.split("//").next().unwrap_or(s);
    let mut best: Option<(usize, String)> = None;
    for q in ['\'', '"', '`'] {
        if let Some(i1) = code_part.find(q)
            && let Some(i2) = code_part[i1 + 1..].find(q)
        {
            let inner = &code_part[i1 + 1..i1 + 1 + i2];
            if !inner.is_empty() && best.as_ref().is_none_or(|(b_idx, _)| i1 < *b_idx) {
                best = Some((i1, inner.to_string()));
            }
        }
    }
    best.map(|(_, val)| val)
}

fn resolve_import_to_repo_files(
    importer_rel: &str,
    lang: u8,
    raw_imp: &str,
    known_files: &HashSet<String>,
    stacks: &DetectedStacks,
    out: &mut Vec<String>,
) {
    let dir = parent_dir_rel(importer_rel);
    match lang {
        LANG_PYTHON => {
            if raw_imp.starts_with('.') {
                let dots = raw_imp.bytes().take_while(|&b| b == b'.').count();
                let tail = raw_imp[dots..].replace('.', "/");
                let mut base_parts: Vec<&str> =
                    if dir.is_empty() { Vec::new() } else { dir.split('/').collect() };
                for _ in 1..dots {
                    base_parts.pop();
                }
                let prefix = base_parts.join("/");
                let joined = match (prefix.is_empty(), tail.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => tail,
                    (false, true) => prefix,
                    (false, false) => format!("{prefix}/{tail}"),
                };
                for cand in [
                    format!("{joined}.py"),
                    format!("{joined}.pyi"),
                    format!("{joined}/__init__.py"),
                    format!("{joined}/__init__.pyi"),
                ] {
                    if known_files.contains(&cand) {
                        out.push(cand);
                    }
                }
            } else {
                let rel_mod = raw_imp.replace('.', "/");
                for root_prefix in ["", "src/", "python/", "app/"] {
                    for cand in [
                        format!("{root_prefix}{rel_mod}.py"),
                        format!("{root_prefix}{rel_mod}.pyi"),
                        format!("{root_prefix}{rel_mod}/__init__.py"),
                        format!("{root_prefix}{rel_mod}/__init__.pyi"),
                    ] {
                        if known_files.contains(&cand) {
                            out.push(cand);
                        }
                    }
                }
            }
        }
        LANG_JS => {
            let base = if raw_imp.starts_with('.') {
                normalize_rel_join(&dir, raw_imp)
            } else if let Some(alias) =
                raw_imp.strip_prefix("@/").or_else(|| raw_imp.strip_prefix("~/"))
            {
                format!("src/{alias}")
            } else {
                return;
            };
            let stem = base
                .strip_suffix(".js")
                .or_else(|| base.strip_suffix(".mjs"))
                .or_else(|| base.strip_suffix(".cjs"))
                .unwrap_or(&base);
            for cand in [
                base.clone(),
                format!("{stem}.ts"),
                format!("{stem}.tsx"),
                format!("{stem}.mts"),
                format!("{stem}.js"),
                format!("{stem}.jsx"),
                format!("{stem}/index.ts"),
                format!("{stem}/index.tsx"),
                format!("{stem}/index.js"),
            ] {
                if known_files.contains(&cand) {
                    out.push(cand);
                }
            }
        }
        LANG_RUST => {
            let crate_prefix =
                owning_cargo_pkg(&stacks.cargo_packages, importer_rel)
                    .map(|p| {
                        if p.rel_dir.is_empty() { String::new() } else { format!("{}/", p.rel_dir) }
                    })
                    .unwrap_or_default();
            if let Some(explicit) = raw_imp.strip_prefix("path:") {
                let joined = normalize_rel_join(&dir, explicit);
                if known_files.contains(&joined) {
                    out.push(joined);
                }
            } else if let Some(m) =
                raw_imp.strip_prefix("mod:").or_else(|| raw_imp.strip_prefix("self:"))
            {
                let mod_stem =
                    Path::new(importer_rel).file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let sub_base = if matches!(mod_stem, "lib" | "main" | "mod") {
                    dir.clone()
                } else if dir.is_empty() {
                    mod_stem.to_string()
                } else {
                    format!("{dir}/{mod_stem}")
                };
                for cand in [
                    format!("{sub_base}/{m}.rs"),
                    format!("{sub_base}/{m}/mod.rs"),
                    format!("{dir}/{m}.rs"),
                    format!("{dir}/{m}/mod.rs"),
                    format!("{crate_prefix}src/{m}.rs"),
                    format!("{crate_prefix}src/{m}/mod.rs"),
                ] {
                    let clean = cand.trim_start_matches('/').to_string();
                    if known_files.contains(&clean) {
                        out.push(clean);
                    }
                }
            } else if let Some(seg) = raw_imp.strip_prefix("super:") {
                let parent_d = parent_dir_rel(&dir);
                for cand in [
                    format!("{parent_d}/{seg}.rs"),
                    format!("{parent_d}/{seg}/mod.rs"),
                    format!("{dir}/{seg}.rs"),
                    format!("{dir}/mod.rs"),
                ] {
                    let clean = cand.trim_start_matches('/').to_string();
                    if known_files.contains(&clean) {
                        out.push(clean);
                    }
                }
            } else if let Some(seg) = raw_imp.strip_prefix("crate:") {
                for cand in [
                    format!("{crate_prefix}src/{seg}.rs"),
                    format!("{crate_prefix}src/{seg}/mod.rs"),
                ] {
                    if known_files.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }
        LANG_GO => {
            if let Some(ref gomod) = stacks.go_module
                && let Some(sub) = raw_imp.strip_prefix(gomod.as_str())
            {
                let pkg_dir = sub.trim_start_matches('/');
                for f in known_files {
                    if f.ends_with(".go") && parent_dir_rel(f) == pkg_dir {
                        out.push(f.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

fn normalize_rel_join(base_dir: &str, rel_spec: &str) -> String {
    let mut parts: Vec<&str> =
        if base_dir.is_empty() { Vec::new() } else { base_dir.split('/').collect() };
    for tok in rel_spec.split('/') {
        match tok {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}
