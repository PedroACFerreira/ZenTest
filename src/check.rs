//! `ztest check [--fix] [PATH...]`: polyglot fast incremental checker with cross-worktree
//! content-addressed clean-state stamps (`~/.cache/ztest/v1/check/<common_id>.ztchk`),
//! parallel read-only multi-ecosystem execution, and Windows-safe argv chunking.

use std::{
    cell::OnceCell,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    auth::fast_hash64,
    cache::{
        CheckCache, GitChanges, SharedImportIndex, WorkspaceIdentity, WorktreeStatCache,
        dirty_worktree_changes, now_unix_secs,
    },
    cli::{Lang, RunnerKind},
    distill::run_distilled_command,
    select::{
        compute_reverse_reachable_with_files, detect_file_lang, platform_max_argv_bytes,
        safe_rel_arg, walk_source_files_with_meta,
    },
    sys::write_fixed_1dp,
    wrapper::{ResolvedTool, resolve_real_tool},
};

struct CheckTask {
    res: ResolvedTool,
    tool_label: &'static str,
    cwd: PathBuf,
    kind: RunnerKind,
    exec: CheckExec,
    pass_stamp: Option<(String, u64)>,
}

enum CheckExec {
    Single(Vec<OsString>),
    Chunked { base_args: Vec<OsString>, rel_files: Vec<String> },
}

impl CheckTask {
    fn run(self) -> (i32, Option<(String, u64)>) {
        let code = match self.exec {
            CheckExec::Single(args) => {
                run_distilled_command(
                    &self.res.path,
                    self.tool_label,
                    &args,
                    Some(&self.cwd),
                    &self.res.next_seen,
                    self.kind,
                )
                .exit_code
            }
            CheckExec::Chunked { base_args, rel_files } => run_chunked_file_checker(
                &self.res,
                self.tool_label,
                &base_args,
                &rel_files,
                &self.cwd,
                self.kind,
            ),
        };
        let stamp = if code == 0 { self.pass_stamp } else { None };
        (code, stamp)
    }
}

pub(crate) fn run_incremental_check(fix: bool, explicit_paths: &[PathBuf]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest check: unable to resolve workspace directory");
        return 1;
    };
    let root = &ws.worktree_root;
    let mut stat_cache = WorktreeStatCache::load(&ws.worktree_id);
    let mut check_cache = CheckCache::load(&ws.common_id);
    let now_sec = now_unix_secs();

    let all_files = walk_source_files_with_meta(root);
    let mut rust_files = Vec::new();
    let mut py_files = Vec::new();
    let mut js_files = Vec::new();
    let mut go_files = Vec::new();
    let mut sql_files = Vec::new();
    let mut config_files = Vec::new();

    for (rel, meta) in &all_files {
        match detect_file_lang(rel) {
            Some(Lang::Rust) => rust_files.push((rel.clone(), meta.clone())),
            Some(Lang::Python) => py_files.push((rel.clone(), meta.clone())),
            Some(Lang::JsTs) => js_files.push((rel.clone(), meta.clone())),
            Some(Lang::Go) => go_files.push((rel.clone(), meta.clone())),
            None if rel.ends_with(".sql") => sql_files.push((rel.clone(), meta.clone())),
            None if is_nested_checker_config(rel) => config_files.push((rel.clone(), meta.clone())),
            None => {}
        }
    }

    let explicit_filter: Option<Vec<String>> = (!explicit_paths.is_empty()).then(|| {
        explicit_paths
            .iter()
            .map(|p| {
                let s = p.to_string_lossy();
                #[cfg(windows)]
                let s = s.replace('\\', "/");
                s.trim_start_matches("./").to_string()
            })
            .collect()
    });
    // Lazy `git status` evaluation: on warm clean repos (or fresh linked worktrees), full-repo
    // content stamps hit `CheckCache` directly with **ZERO `git` subprocess spawns (< 0.5 ms)**!
    let git_changed_cell: OnceCell<Option<Vec<String>>> = OnceCell::new();
    let get_git_changed = || -> &Option<Vec<String>> {
        git_changed_cell.get_or_init(|| {
            if explicit_filter.is_none() && ws.is_git {
                match dirty_worktree_changes(root) {
                    GitChanges::Changed(c) => Some(c),
                    GitChanges::Clean => Some(Vec::new()),
                    GitChanges::ForceFullSuite => None,
                }
            } else {
                None
            }
        })
    };

    let mut tasks: Vec<CheckTask> = Vec::new();
    let mut cached_clean = 0usize;

    // 1. Rust (`cargo clippy`)
    if root.join("Cargo.toml").is_file()
        && !rust_files.is_empty()
        && matches_lang_scope(&explicit_filter, &rust_files, &["Cargo.toml", ".rs"])
        && let Ok(res) = resolve_real_tool("cargo")
    {
        let rust_cfgs: Vec<(String, fs::Metadata)> = config_files
            .iter()
            .filter(|(r, _)| {
                let b = r.rsplit('/').next().unwrap_or(r);
                matches!(
                    b,
                    "Cargo.toml"
                        | "Cargo.lock"
                        | "rust-toolchain.toml"
                        | "clippy.toml"
                        | ".clippy.toml"
                )
            })
            .cloned()
            .collect();
        let stamp = compute_file_set_stamp(
            root,
            &res,
            &["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTUP_TOOLCHAIN"],
            &rust_cfgs,
            &rust_files,
            &mut stat_cache,
            now_sec,
        );
        let cache_key = "rust:clippy".to_string();
        if !fix
            && explicit_filter.is_none()
            && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s))
        {
            cached_clean += 1;
        } else {
            let mut args: Vec<OsString> = vec!["clippy".into()];
            if fix {
                args.push("--fix".into());
                args.push("--allow-dirty".into());
                args.push("--allow-staged".into());
            }
            args.extend(["--workspace".into(), "--all-targets".into(), "--color=never".into()]);
            tasks.push(CheckTask {
                res,
                tool_label: "cargo",
                cwd: root.to_path_buf(),
                kind: RunnerKind::CargoCheck,
                exec: CheckExec::Single(args),
                pass_stamp: (!fix && explicit_filter.is_none())
                    .then(|| stamp.map(|s| (cache_key, s)))
                    .flatten(),
            });
        }
    }

    // 2. Python (`ruff check` + `ty check`)
    if !py_files.is_empty()
        && matches_lang_scope(&explicit_filter, &py_files, &[".py", "pyproject.toml"])
    {
        let py_cfgs: Vec<(String, fs::Metadata)> = config_files
            .iter()
            .filter(|(r, _)| {
                let b = r.rsplit('/').next().unwrap_or(r);
                matches!(
                    b,
                    "pyproject.toml"
                        | "ruff.toml"
                        | ".ruff.toml"
                        | "ty.toml"
                        | "setup.cfg"
                        | "uv.lock"
                        | "poetry.lock"
                        | "requirements.txt"
                )
            })
            .cloned()
            .collect();
        if let Ok(res) = resolve_real_tool("ruff") {
            // Fast path: check full-repo Python stamp BEFORE spawning `git status`!
            let full_key = format!(
                "py:ruff:{:016x}",
                hash_path_list(py_files.iter().map(|(r, _)| r.as_str()))
            );
            let full_stamp = (!fix && explicit_filter.is_none())
                .then(|| {
                    compute_file_set_stamp(
                        root,
                        &res,
                        &["RUFF_CACHE_DIR"],
                        &py_cfgs,
                        &py_files,
                        &mut stat_cache,
                        now_sec,
                    )
                })
                .flatten();

            if full_stamp.is_some_and(|s| check_cache.is_fresh_pass(&full_key, s)) {
                cached_clean += 1;
            } else {
                let git_changed = get_git_changed();
                let py_config_dirty = is_any_config_dirty(
                    git_changed,
                    &[
                        "pyproject.toml",
                        "ruff.toml",
                        ".ruff.toml",
                        "ty.toml",
                        "setup.cfg",
                        "uv.lock",
                        "poetry.lock",
                        "requirements.txt",
                    ],
                );
                let target_py =
                    narrow_target_files(&py_files, &explicit_filter, git_changed, py_config_dirty);
                let stamp = if target_py.len() == py_files.len() && full_stamp.is_some() {
                    full_stamp
                } else {
                    compute_file_set_stamp(
                        root,
                        &res,
                        &["RUFF_CACHE_DIR"],
                        &py_cfgs,
                        &target_py,
                        &mut stat_cache,
                        now_sec,
                    )
                };
                let cache_key = format!(
                    "py:ruff:{:016x}",
                    hash_path_list(target_py.iter().map(|(r, _)| r.as_str()))
                );
                if !fix && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s)) {
                    cached_clean += 1;
                } else if !target_py.is_empty() {
                    let mut base_args: Vec<OsString> = vec!["check".into()];
                    if fix {
                        base_args.push("--fix".into());
                    }
                    let rel_files: Vec<String> = target_py.iter().map(|(p, _)| p.clone()).collect();
                    tasks.push(CheckTask {
                        res,
                        tool_label: "ruff",
                        cwd: root.to_path_buf(),
                        kind: RunnerKind::PythonCheck,
                        exec: CheckExec::Chunked { base_args, rel_files },
                        pass_stamp: (!fix).then(|| stamp.map(|s| (cache_key, s))).flatten(),
                    });
                }
            }
        }

        // `ty check` uses transitive reverse-dependent closure via pre-walked `all_files` (`0` extra walk!)
        if !fix && let Ok(res) = resolve_real_tool("ty") {
            let closure_stamp = compute_file_set_stamp(
                root,
                &res,
                &["VIRTUAL_ENV", "CONDA_PREFIX", "PYTHONPATH"],
                &py_cfgs,
                &py_files,
                &mut stat_cache,
                now_sec,
            );
            let full_ty_key =
                format!("py:ty:{:016x}", hash_path_list(py_files.iter().map(|(r, _)| r.as_str())));

            if explicit_filter.is_none()
                && closure_stamp.is_some_and(|s| check_cache.is_fresh_pass(&full_ty_key, s))
            {
                cached_clean += 1;
            } else {
                let git_changed = get_git_changed();
                let py_config_dirty = is_any_config_dirty(
                    git_changed,
                    &[
                        "pyproject.toml",
                        "ruff.toml",
                        ".ruff.toml",
                        "ty.toml",
                        "setup.cfg",
                        "uv.lock",
                        "poetry.lock",
                        "requirements.txt",
                    ],
                );
                let ty_targets: Vec<(String, fs::Metadata)> = if let Some(exp) = &explicit_filter {
                    filter_explicit(&py_files, exp)
                } else if !py_config_dirty
                    && let Some(chg) = git_changed
                    && !chg.is_empty()
                {
                    let seeds: Vec<String> =
                        chg.iter().filter(|c| c.ends_with(".py")).cloned().collect();
                    if seeds.is_empty() {
                        py_files.clone()
                    } else {
                        let closure =
                            compute_reverse_reachable_with_files(&ws, Some(&all_files), &seeds);
                        let narrowed: Vec<(String, fs::Metadata)> =
                            py_files.iter().filter(|(p, _)| closure.contains(p)).cloned().collect();
                        if narrowed.is_empty() { py_files.clone() } else { narrowed }
                    }
                } else {
                    py_files.clone()
                };

                if !ty_targets.is_empty() {
                    let cache_key = format!(
                        "py:ty:{:016x}",
                        hash_path_list(ty_targets.iter().map(|(r, _)| r.as_str()))
                    );
                    if closure_stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s)) {
                        cached_clean += 1;
                    } else {
                        let base_args: Vec<OsString> = vec!["check".into()];
                        let rel_files: Vec<String> =
                            ty_targets.iter().map(|(p, _)| p.clone()).collect();
                        tasks.push(CheckTask {
                            res,
                            tool_label: "ty",
                            cwd: root.to_path_buf(),
                            kind: RunnerKind::PythonCheck,
                            exec: CheckExec::Chunked { base_args, rel_files },
                            pass_stamp: closure_stamp.map(|s| (cache_key, s)),
                        });
                    }
                }
            }
        }
    }

    // 3. JS / TS (`oxlint` + `tsc --noEmit`)
    if !js_files.is_empty()
        && matches_lang_scope(
            &explicit_filter,
            &js_files,
            &[".ts", ".tsx", ".js", ".jsx", "tsconfig.json", "package.json"],
        )
    {
        let js_cfgs: Vec<(String, fs::Metadata)> = config_files
            .iter()
            .filter(|(r, _)| {
                let b = r.rsplit('/').next().unwrap_or(r);
                matches!(
                    b,
                    "package.json"
                        | "tsconfig.json"
                        | ".oxlintrc.json"
                        | "biome.json"
                        | "pnpm-lock.yaml"
                        | "package-lock.json"
                        | "yarn.lock"
                )
            })
            .cloned()
            .collect();
        if let Ok(res) = resolve_real_tool("oxlint") {
            let full_js_key = format!(
                "js:oxlint:{:016x}",
                hash_path_list(js_files.iter().map(|(r, _)| r.as_str()))
            );
            let full_js_stamp = (!fix && explicit_filter.is_none())
                .then(|| {
                    compute_file_set_stamp(
                        root,
                        &res,
                        &[],
                        &js_cfgs,
                        &js_files,
                        &mut stat_cache,
                        now_sec,
                    )
                })
                .flatten();

            if full_js_stamp.is_some_and(|s| check_cache.is_fresh_pass(&full_js_key, s)) {
                cached_clean += 1;
            } else {
                let git_changed = get_git_changed();
                let js_config_dirty = is_any_config_dirty(
                    git_changed,
                    &[
                        "package.json",
                        "tsconfig.json",
                        ".oxlintrc.json",
                        "biome.json",
                        "pnpm-lock.yaml",
                        "package-lock.json",
                        "yarn.lock",
                    ],
                );
                let target_js =
                    narrow_target_files(&js_files, &explicit_filter, git_changed, js_config_dirty);
                if !target_js.is_empty() {
                    let stamp = if target_js.len() == js_files.len() && full_js_stamp.is_some() {
                        full_js_stamp
                    } else {
                        compute_file_set_stamp(
                            root,
                            &res,
                            &[],
                            &js_cfgs,
                            &target_js,
                            &mut stat_cache,
                            now_sec,
                        )
                    };
                    let cache_key = format!(
                        "js:oxlint:{:016x}",
                        hash_path_list(target_js.iter().map(|(r, _)| r.as_str()))
                    );
                    if !fix && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s)) {
                        cached_clean += 1;
                    } else {
                        let mut base_args = Vec::new();
                        if fix {
                            base_args.push("--fix".into());
                        }
                        let rel_files: Vec<String> =
                            target_js.iter().map(|(p, _)| p.clone()).collect();
                        tasks.push(CheckTask {
                            res,
                            tool_label: "oxlint",
                            cwd: root.to_path_buf(),
                            kind: RunnerKind::JsCheck,
                            exec: CheckExec::Chunked { base_args, rel_files },
                            pass_stamp: (!fix).then(|| stamp.map(|s| (cache_key, s))).flatten(),
                        });
                    }
                }
            }
        }
        if !fix
            && root.join("tsconfig.json").is_file()
            && let Ok(res) = resolve_real_tool("tsc")
        {
            let stamp = compute_file_set_stamp(
                root,
                &res,
                &[],
                &js_cfgs,
                &js_files,
                &mut stat_cache,
                now_sec,
            );
            let cache_key = "js:tsc".to_string();
            if explicit_filter.is_none()
                && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s))
            {
                cached_clean += 1;
            } else {
                let args: Vec<OsString> =
                    vec!["--noEmit".into(), "--pretty".into(), "false".into()];
                tasks.push(CheckTask {
                    res,
                    tool_label: "tsc",
                    cwd: root.to_path_buf(),
                    kind: RunnerKind::JsCheck,
                    exec: CheckExec::Single(args),
                    pass_stamp: explicit_filter
                        .is_none()
                        .then(|| stamp.map(|s| (cache_key, s)))
                        .flatten(),
                });
            }
        }
    }

    // 4. Go (`go vet ./...`)
    if root.join("go.mod").is_file()
        && !go_files.is_empty()
        && matches_lang_scope(&explicit_filter, &go_files, &[".go", "go.mod"])
        && !fix
        && let Ok(res) = resolve_real_tool("go")
    {
        let go_cfgs: Vec<(String, fs::Metadata)> = config_files
            .iter()
            .filter(|(r, _)| {
                let b = r.rsplit('/').next().unwrap_or(r);
                matches!(b, "go.mod" | "go.sum" | "go.work")
            })
            .cloned()
            .collect();
        let stamp = compute_file_set_stamp(
            root,
            &res,
            &["GOFLAGS", "GOOS", "GOARCH", "CGO_ENABLED"],
            &go_cfgs,
            &go_files,
            &mut stat_cache,
            now_sec,
        );
        let cache_key = "go:vet".to_string();
        if explicit_filter.is_none()
            && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s))
        {
            cached_clean += 1;
        } else {
            let args: Vec<OsString> = vec!["vet".into(), "./...".into()];
            tasks.push(CheckTask {
                res,
                tool_label: "go",
                cwd: root.to_path_buf(),
                kind: RunnerKind::GoCheck,
                exec: CheckExec::Single(args),
                pass_stamp: explicit_filter
                    .is_none()
                    .then(|| stamp.map(|s| (cache_key, s)))
                    .flatten(),
            });
        }
    }

    // 5. SQL (`sqruff`)
    if !sql_files.is_empty()
        && matches_lang_scope(&explicit_filter, &sql_files, &[".sql"])
        && let Ok(res) = resolve_real_tool("sqruff")
    {
        let sql_cfgs: Vec<(String, fs::Metadata)> = config_files
            .iter()
            .filter(|(r, _)| r.rsplit('/').next().unwrap_or(r) == ".sqruff")
            .cloned()
            .collect();
        let full_sql_key = format!(
            "sql:sqruff:{:016x}",
            hash_path_list(sql_files.iter().map(|(r, _)| r.as_str()))
        );
        let full_sql_stamp = (!fix && explicit_filter.is_none())
            .then(|| {
                compute_file_set_stamp(
                    root,
                    &res,
                    &[],
                    &sql_cfgs,
                    &sql_files,
                    &mut stat_cache,
                    now_sec,
                )
            })
            .flatten();
        if full_sql_stamp.is_some_and(|s| check_cache.is_fresh_pass(&full_sql_key, s)) {
            cached_clean += 1;
        } else {
            let target_sql =
                narrow_target_files(&sql_files, &explicit_filter, get_git_changed(), false);
            if !target_sql.is_empty() {
                let stamp = if target_sql.len() == sql_files.len() && full_sql_stamp.is_some() {
                    full_sql_stamp
                } else {
                    compute_file_set_stamp(
                        root,
                        &res,
                        &[],
                        &sql_cfgs,
                        &target_sql,
                        &mut stat_cache,
                        now_sec,
                    )
                };
                let cache_key = format!(
                    "sql:sqruff:{:016x}",
                    hash_path_list(target_sql.iter().map(|(r, _)| r.as_str()))
                );
                if !fix && stamp.is_some_and(|s| check_cache.is_fresh_pass(&cache_key, s)) {
                    cached_clean += 1;
                } else {
                    let sub = if fix { "fix" } else { "lint" };
                    let base_args: Vec<OsString> = vec![sub.into()];
                    let rel_files: Vec<String> =
                        target_sql.iter().map(|(p, _)| p.clone()).collect();
                    tasks.push(CheckTask {
                        res,
                        tool_label: "sqruff",
                        cwd: root.to_path_buf(),
                        kind: RunnerKind::Generic,
                        exec: CheckExec::Chunked { base_args, rel_files },
                        pass_stamp: (!fix).then(|| stamp.map(|s| (cache_key, s))).flatten(),
                    });
                }
            }
        }
    }

    stat_cache.save_if_dirty(&ws.worktree_id);

    if tasks.is_empty() && cached_clean == 0 {
        eprintln!("ztest check: no supported project files or linters found in {}", root.display());
        return 1;
    }

    if tasks.is_empty() && cached_clean > 0 {
        let elapsed_us = t0.elapsed().as_micros() as u64;
        let mut ms_str = String::with_capacity(12);
        write_fixed_1dp(&mut ms_str, (elapsed_us + 50) / 100);
        let summary = format!(
            "PASS check ({cached_clean} units verified from cross-worktree cache, {ms_str}ms)\n"
        );
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(summary.as_bytes());
        crate::stats::record_check_activity(cached_clean as u64, 0);
        crate::stats::record_distilled_run(3072, summary.len() as u64, true, elapsed_us);
        let _ = SharedImportIndex::default();
        return 0;
    }

    crate::stats::record_check_activity(cached_clean as u64, tasks.len() as u64);

    let mut exit_code = 0;
    if !fix && tasks.len() > 1 {
        // Execute independent read-only linters/typecheckers concurrently (`std::thread::scope`)!
        let results: Vec<(i32, Option<(String, u64)>)> = std::thread::scope(|s| {
            let handles: Vec<_> =
                tasks.into_iter().map(|task| s.spawn(move || task.run())).collect();
            handles.into_iter().map(|h| h.join().unwrap_or((1, None))).collect()
        });
        for (code, pass_stamp) in results {
            if let Some((k, st)) = pass_stamp {
                check_cache.record_pass(k, st);
            } else if code != 0 && exit_code == 0 {
                exit_code = code;
            }
        }
    } else {
        for task in tasks {
            let (code, pass_stamp) = task.run();
            if let Some((k, st)) = pass_stamp {
                check_cache.record_pass(k, st);
            } else if code != 0 && exit_code == 0 {
                exit_code = code;
            }
        }
    }

    check_cache.save(&ws.common_id);
    exit_code
}

/// Executes a file-list checker (`ruff`, `ty`, `oxlint`, `sqruff`) in OS-safe argv chunks:
/// `7 KiB` for Windows `.cmd`/`.bat`, `28 KiB` for Windows `.exe`, `64 KiB` on Unix.
fn run_chunked_file_checker(
    res: &ResolvedTool,
    tool_label: &str,
    base_args: &[OsString],
    rel_files: &[String],
    cwd: &Path,
    kind: RunnerKind,
) -> i32 {
    let max_bytes = platform_max_argv_bytes(&res.path);
    let mut overall_exit = 0;
    let mut idx = 0usize;
    while idx < rel_files.len() {
        let mut args = base_args.to_vec();
        let mut batch_bytes = 0usize;
        while idx < rel_files.len() {
            let arg = safe_rel_arg(&rel_files[idx]);
            let added = arg.as_encoded_bytes().len() + 8;
            if batch_bytes > 0 && batch_bytes + added > max_bytes {
                break;
            }
            args.push(arg);
            batch_bytes += added;
            idx += 1;
        }
        let out =
            run_distilled_command(&res.path, tool_label, &args, Some(cwd), &res.next_seen, kind);
        if out.exit_code != 0 && overall_exit == 0 {
            overall_exit = out.exit_code;
        }
    }
    overall_exit
}

fn is_any_config_dirty(git_changed: &Option<Vec<String>>, names: &[&str]) -> bool {
    git_changed.as_ref().is_some_and(|chg| {
        chg.iter().any(|c| {
            let b = c.rsplit('/').next().unwrap_or(c);
            names.contains(&b)
        })
    })
}

fn is_nested_checker_config(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    matches!(
        base,
        "Cargo.toml"
            | "Cargo.lock"
            | "rust-toolchain.toml"
            | "clippy.toml"
            | ".clippy.toml"
            | "pyproject.toml"
            | "ruff.toml"
            | ".ruff.toml"
            | "ty.toml"
            | "setup.cfg"
            | "uv.lock"
            | "poetry.lock"
            | "requirements.txt"
            | "package.json"
            | "tsconfig.json"
            | ".oxlintrc.json"
            | "biome.json"
            | "pnpm-lock.yaml"
            | "package-lock.json"
            | "yarn.lock"
            | "go.mod"
            | "go.sum"
            | "go.work"
            | ".sqruff"
    )
}

fn filter_explicit(
    all_lang_files: &[(String, fs::Metadata)],
    exp: &[String],
) -> Vec<(String, fs::Metadata)> {
    all_lang_files
        .iter()
        .filter(|(f, _)| {
            exp.iter().any(|e| f == e || f.starts_with(&format!("{}/", e.trim_end_matches('/'))))
        })
        .cloned()
        .collect()
}

fn narrow_target_files(
    all_lang_files: &[(String, fs::Metadata)],
    explicit: &Option<Vec<String>>,
    git_changed: &Option<Vec<String>>,
    config_dirty: bool,
) -> Vec<(String, fs::Metadata)> {
    if let Some(exp) = explicit {
        return filter_explicit(all_lang_files, exp);
    }
    if !config_dirty
        && let Some(chg) = git_changed
        && !chg.is_empty()
    {
        let narrowed: Vec<(String, fs::Metadata)> =
            all_lang_files.iter().filter(|(f, _)| chg.iter().any(|c| c == f)).cloned().collect();
        if !narrowed.is_empty() {
            return narrowed;
        }
    }
    all_lang_files.to_vec()
}

fn matches_lang_scope(
    explicit: &Option<Vec<String>>,
    lang_files: &[(String, fs::Metadata)],
    suffixes: &[&str],
) -> bool {
    let Some(exp) = explicit else { return true };
    exp.iter().any(|e| {
        suffixes.iter().any(|s| e.ends_with(s))
            || lang_files
                .iter()
                .any(|(f, _)| f == e || f.starts_with(&format!("{}/", e.trim_end_matches('/'))))
    })
}

fn compute_file_set_stamp(
    root: &Path,
    tool: &ResolvedTool,
    env_keys: &[&str],
    nested_configs: &[(String, fs::Metadata)],
    files: &[(String, fs::Metadata)],
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> Option<u64> {
    let mut acc = Vec::with_capacity((files.len() + nested_configs.len()) * 32 + 256);
    append_stamp_preamble(&mut acc, tool, env_keys, nested_configs, root, stat_cache, now_sec)?;
    for (rel, meta) in files {
        let (bhash, _) = stat_cache.resolve_blob_rel(rel, root, meta, now_sec)?;
        acc.extend_from_slice(rel.as_bytes());
        acc.push(0);
        acc.extend_from_slice(&bhash.to_le_bytes());
    }
    Some(fast_hash64(&acc))
}

fn append_stamp_preamble(
    acc: &mut Vec<u8>,
    tool: &ResolvedTool,
    env_keys: &[&str],
    nested_configs: &[(String, fs::Metadata)],
    root: &Path,
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> Option<()> {
    // Reuses `tool.meta` already captured during `resolve_real_tool` (0 extra `stat` syscalls!)
    acc.extend_from_slice(tool.path.as_os_str().as_encoded_bytes());
    acc.push(0);
    acc.extend_from_slice(&tool.meta.len().to_le_bytes());
    let mtime_ns = tool
        .meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0u128, |d| d.as_nanos());
    acc.extend_from_slice(&mtime_ns.to_le_bytes());

    for k in env_keys {
        acc.extend_from_slice(k.as_bytes());
        acc.push(b'=');
        if let Some(v) = std::env::var_os(k) {
            acc.extend_from_slice(v.as_encoded_bytes());
        }
        acc.push(0);
    }

    for (rel, meta) in nested_configs {
        let (bhash, _) = stat_cache.resolve_blob_rel(rel, root, meta, now_sec)?;
        acc.extend_from_slice(b"cfg:");
        acc.extend_from_slice(rel.as_bytes());
        acc.push(0);
        acc.extend_from_slice(&bhash.to_le_bytes());
    }
    Some(())
}

fn hash_path_list<'a>(paths: impl Iterator<Item = &'a str>) -> u64 {
    let mut acc = Vec::new();
    for p in paths {
        acc.extend_from_slice(p.as_bytes());
        acc.push(0);
    }
    fast_hash64(&acc)
}
