//! `ztest check [--fix] [PATH...]`: polyglot fast incremental checker with cross-worktree
//! content-addressed clean-state stamps (`~/.cache/ztest/v1/check/<common_id>.ztchk`),
//! parallel read-only multi-ecosystem execution, and Windows-safe argv chunking.

use std::{
    cell::OnceCell,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Instant, UNIX_EPOCH},
};

use crate::{
    auth::{fast_hash64_seeded, mix64},
    cache::{
        CheckCache, GitChanges, WorkspaceIdentity, WorktreeStatCache, dirty_worktree_changes,
        now_unix_secs,
    },
    cli::{Lang, RunnerKind},
    distill::run_distilled_command,
    select::{
        CHECKER_CONFIG_NAMES, collect_argv_batches, compute_reverse_reachable_with_files,
        detect_file_lang, is_named_config, is_sql_file, path_in_dir, platform_max_argv_bytes,
        safe_rel_arg, walk_source_files_with_meta,
    },
    sys::{strip_windows_verbatim, write_fixed_1dp},
    wrapper::{ResolvedTool, resolve_real_tool},
};

type FileMetaRef<'a> = &'a (String, fs::Metadata);

const RUST_CFGS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
    ".cargo/config.toml",
];
const PY_CFGS: &[&str] = &[
    "pyproject.toml",
    "ruff.toml",
    ".ruff.toml",
    "ty.toml",
    ".ty.toml",
    "setup.cfg",
    "uv.lock",
    "poetry.lock",
    "requirements.txt",
];
const JS_CFGS: &[&str] = &[
    "package.json",
    "tsconfig.json",
    ".oxlintrc.json",
    "biome.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
];
const GO_CFGS: &[&str] = &["go.mod", "go.sum", "go.work"];
const SQL_CFGS: &[&str] = &[".sqruff"];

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
            CheckExec::Chunked { base_args, rel_files } => {
                let max_bytes = platform_max_argv_bytes(&self.res.path);
                let mut overall = 0;
                for batch in collect_argv_batches(&rel_files, max_bytes, |s| safe_rel_arg(s)) {
                    let mut args = base_args.clone();
                    args.extend(batch);
                    let out = run_distilled_command(
                        &self.res.path,
                        self.tool_label,
                        &args,
                        Some(&self.cwd),
                        &self.res.next_seen,
                        self.kind,
                    );
                    if out.exit_code != 0 && overall == 0 {
                        overall = out.exit_code;
                    }
                }
                overall
            }
        };
        (code, (code == 0).then_some(self.pass_stamp).flatten())
    }
}

struct CheckCtx<'a> {
    ws: &'a WorkspaceIdentity,
    all_files: &'a [(String, fs::Metadata)],
    fix: bool,
    explicit_filter: Option<Vec<String>>,
    git_changed_cell: OnceCell<Option<Vec<String>>>,
    stat_cache: WorktreeStatCache,
    check_cache: CheckCache,
    now_sec: i64,
    tasks: Vec<CheckTask>,
    cached_clean: usize,
}

impl<'a> CheckCtx<'a> {
    fn git_changed(&self) -> &Option<Vec<String>> {
        self.git_changed_cell.get_or_init(|| {
            if self.explicit_filter.is_none() && self.ws.is_git {
                match dirty_worktree_changes(&self.ws.worktree_root) {
                    GitChanges::Changed(c) => Some(c),
                    GitChanges::Clean => Some(Vec::new()),
                    GitChanges::ForceFullSuite => None,
                }
            } else {
                None
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_whole(
        &mut self,
        bin: &'static str,
        kind: RunnerKind,
        cache_key: &str,
        env_keys: &[&str],
        cfgs: &[FileMetaRef<'a>],
        files: &[FileMetaRef<'a>],
        args: Vec<OsString>,
    ) {
        let Ok(res) = resolve_real_tool(bin) else { return };
        let stamp = compute_file_set_stamp(
            &self.ws.worktree_root,
            &res,
            env_keys,
            cfgs,
            files,
            &mut self.stat_cache,
            self.now_sec,
        );
        if !self.fix
            && self.explicit_filter.is_none()
            && stamp.is_some_and(|s| self.check_cache.is_fresh_pass(cache_key, s))
        {
            self.cached_clean += 1;
            return;
        }
        self.tasks.push(CheckTask {
            res,
            tool_label: bin,
            cwd: self.ws.worktree_root.clone(),
            kind,
            exec: CheckExec::Single(args),
            pass_stamp: (!self.fix && self.explicit_filter.is_none())
                .then(|| stamp.map(|s| (cache_key.to_string(), s)))
                .flatten(),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_chunked(
        &mut self,
        bin: &'static str,
        kind: RunnerKind,
        key_prefix: &str,
        env_keys: &[&str],
        cfg_names: &[&str],
        cfgs: &[FileMetaRef<'a>],
        files: &[FileMetaRef<'a>],
        py_reverse_closure: bool,
        base_args: Vec<OsString>,
    ) {
        let Ok(res) = resolve_real_tool(bin) else { return };
        let full_key =
            format!("{key_prefix}:{:016x}", hash_path_list(files.iter().map(|(r, _)| r.as_str())));
        let full_stamp = (!self.fix && (py_reverse_closure || self.explicit_filter.is_none()))
            .then(|| {
                compute_file_set_stamp(
                    &self.ws.worktree_root,
                    &res,
                    env_keys,
                    cfgs,
                    files,
                    &mut self.stat_cache,
                    self.now_sec,
                )
            })
            .flatten();

        if !self.fix
            && self.explicit_filter.is_none()
            && full_stamp.is_some_and(|s| self.check_cache.is_fresh_pass(&full_key, s))
        {
            self.cached_clean += 1;
            return;
        }

        let cfg_dirty = !cfg_names.is_empty() && is_any_config_dirty(self.git_changed(), cfg_names);
        let targets: Vec<FileMetaRef<'a>> = if let Some(exp) = &self.explicit_filter {
            filter_explicit(files, exp)
        } else if !cfg_dirty
            && let Some(chg) = self.git_changed()
            && !chg.is_empty()
        {
            if py_reverse_closure {
                let seeds: Vec<String> = chg
                    .iter()
                    .filter(|c| detect_file_lang(c) == Some(Lang::Python))
                    .cloned()
                    .collect();
                if seeds.is_empty() {
                    files.to_vec()
                } else {
                    let closure = compute_reverse_reachable_with_files(
                        self.ws,
                        Some(self.all_files),
                        Some(&mut self.stat_cache),
                        &seeds,
                    );
                    let narrowed: Vec<FileMetaRef<'a>> =
                        files.iter().copied().filter(|(p, _)| closure.contains(p)).collect();
                    if narrowed.is_empty() { files.to_vec() } else { narrowed }
                }
            } else {
                let narrowed: Vec<FileMetaRef<'a>> =
                    files.iter().copied().filter(|(f, _)| chg.iter().any(|c| c == f)).collect();
                if narrowed.is_empty() { files.to_vec() } else { narrowed }
            }
        } else {
            files.to_vec()
        };

        if targets.is_empty() {
            return;
        }

        let (cache_key, stamp) = if targets.len() == files.len() && full_stamp.is_some() {
            (full_key, full_stamp)
        } else {
            let k = format!(
                "{key_prefix}:{:016x}",
                hash_path_list(targets.iter().map(|(r, _)| r.as_str()))
            );
            let st = if py_reverse_closure {
                full_stamp
            } else {
                compute_file_set_stamp(
                    &self.ws.worktree_root,
                    &res,
                    env_keys,
                    cfgs,
                    &targets,
                    &mut self.stat_cache,
                    self.now_sec,
                )
            };
            (k, st)
        };

        if !self.fix && stamp.is_some_and(|s| self.check_cache.is_fresh_pass(&cache_key, s)) {
            self.cached_clean += 1;
            return;
        }

        // A file under a non-UTF-8 folder only has a lossy label, which no linter could open.
        let (rel_files, unnameable): (Vec<String>, Vec<String>) =
            targets.into_iter().map(|(p, _)| p.clone()).partition(|p| {
                !p.contains(char::REPLACEMENT_CHARACTER) || self.ws.worktree_root.join(p).exists()
            });
        if !unnameable.is_empty() {
            eprintln!(
                "ztest check: {bin} skipped {} file(s) in non-UTF-8 folders",
                unnameable.len()
            );
        }
        if rel_files.is_empty() {
            return;
        }
        self.tasks.push(CheckTask {
            res,
            tool_label: bin,
            cwd: self.ws.worktree_root.clone(),
            kind,
            exec: CheckExec::Chunked { base_args, rel_files },
            pass_stamp: (!self.fix).then(|| stamp.map(|s| (cache_key, s))).flatten(),
        });
    }
}

pub(crate) fn run_incremental_check(fix: bool, explicit_paths: &[PathBuf]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest check: unable to resolve workspace directory");
        return 1;
    };
    let root = &ws.worktree_root;
    let all_files = walk_source_files_with_meta(root);

    let (mut rust_f, mut py_f, mut js_f, mut go_f, mut sql_f, mut cfg_f) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for item in &all_files {
        let rel = item.0.as_str();
        match detect_file_lang(rel) {
            Some(Lang::Rust) => rust_f.push(item),
            Some(Lang::Python) => py_f.push(item),
            Some(Lang::JsTs) => js_f.push(item),
            Some(Lang::Go) => go_f.push(item),
            None if is_sql_file(rel) => sql_f.push(item),
            None if is_named_config(rel, CHECKER_CONFIG_NAMES) => cfg_f.push(item),
            None => {}
        }
    }

    let explicit_filter: Option<Vec<String>> = (!explicit_paths.is_empty()).then(|| {
        explicit_paths
            .iter()
            .map(|p| {
                // Paths are typed relative to the current folder; files are listed from the root.
                let canon = fs::canonicalize(p).map(strip_windows_verbatim).ok();
                let in_root = canon.as_deref().and_then(|c| c.strip_prefix(root).ok());
                let s = in_root.unwrap_or(p).to_string_lossy();
                #[cfg(windows)]
                let s = s.replace('\\', "/");
                s.trim_start_matches("./").to_string()
            })
            .collect()
    });

    let mut ctx = CheckCtx {
        ws: &ws,
        all_files: &all_files,
        fix,
        explicit_filter,
        git_changed_cell: OnceCell::new(),
        stat_cache: WorktreeStatCache::load(&ws.worktree_id),
        check_cache: CheckCache::load(&ws.common_id),
        now_sec: now_unix_secs(),
        tasks: Vec::new(),
        cached_clean: 0,
    };

    // 1. Rust (`cargo clippy`)
    if root.join("Cargo.toml").is_file()
        && !rust_f.is_empty()
        && matches_lang_scope(&ctx.explicit_filter, &rust_f, &["Cargo.toml", ".rs"])
    {
        let mut args: Vec<OsString> = vec!["clippy".into()];
        if fix {
            args.extend(["--fix".into(), "--allow-dirty".into(), "--allow-staged".into()]);
        }
        args.extend(["--workspace".into(), "--all-targets".into(), "--color=never".into()]);
        ctx.schedule_whole(
            "cargo",
            RunnerKind::CargoCheck,
            "rust:clippy",
            &["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTUP_TOOLCHAIN"],
            &filter_cfgs(&cfg_f, RUST_CFGS),
            &rust_f,
            args,
        );
    }

    // 2. Python (`ruff check` + `ty check`)
    if !py_f.is_empty()
        && matches_lang_scope(&ctx.explicit_filter, &py_f, &[".py", "pyproject.toml"])
    {
        let py_cfgs = filter_cfgs(&cfg_f, PY_CFGS);
        let mut ruff_args: Vec<OsString> = vec!["check".into()];
        if fix {
            ruff_args.push("--fix".into());
        }
        ctx.schedule_chunked(
            "ruff",
            RunnerKind::PythonCheck,
            "py:ruff",
            &["RUFF_CACHE_DIR"],
            PY_CFGS,
            &py_cfgs,
            &py_f,
            false,
            ruff_args,
        );
        if !fix {
            ctx.schedule_chunked(
                "ty",
                RunnerKind::PythonCheck,
                "py:ty",
                &["VIRTUAL_ENV", "CONDA_PREFIX", "PYTHONPATH"],
                PY_CFGS,
                &py_cfgs,
                &py_f,
                true,
                vec!["check".into()],
            );
        }
    }

    // 3. JS / TS (`oxlint` + `tsc --noEmit`)
    if !js_f.is_empty()
        && matches_lang_scope(
            &ctx.explicit_filter,
            &js_f,
            &[".ts", ".tsx", ".js", ".jsx", "tsconfig.json", "package.json"],
        )
    {
        let js_cfgs = filter_cfgs(&cfg_f, JS_CFGS);
        let mut ox_args = Vec::new();
        if fix {
            ox_args.push("--fix".into());
        }
        ctx.schedule_chunked(
            "oxlint",
            RunnerKind::JsCheck,
            "js:oxlint",
            &[],
            JS_CFGS,
            &js_cfgs,
            &js_f,
            false,
            ox_args,
        );
        if !fix && root.join("tsconfig.json").is_file() {
            ctx.schedule_whole(
                "tsc",
                RunnerKind::JsCheck,
                "js:tsc",
                &[],
                &js_cfgs,
                &js_f,
                vec!["--noEmit".into(), "--pretty".into(), "false".into()],
            );
        }
    }

    // 4. Go (`go vet ./...`)
    if !fix
        && root.join("go.mod").is_file()
        && !go_f.is_empty()
        && matches_lang_scope(&ctx.explicit_filter, &go_f, &[".go", "go.mod"])
    {
        ctx.schedule_whole(
            "go",
            RunnerKind::GoCheck,
            "go:vet",
            &["GOFLAGS", "GOOS", "GOARCH", "CGO_ENABLED"],
            &filter_cfgs(&cfg_f, GO_CFGS),
            &go_f,
            vec!["vet".into(), "./...".into()],
        );
    }

    // 5. SQL (`sqruff`)
    if !sql_f.is_empty() && matches_lang_scope(&ctx.explicit_filter, &sql_f, &[".sql"]) {
        ctx.schedule_chunked(
            "sqruff",
            RunnerKind::Generic,
            "sql:sqruff",
            &[],
            SQL_CFGS,
            &filter_cfgs(&cfg_f, SQL_CFGS),
            &sql_f,
            false,
            vec![if fix { "fix" } else { "lint" }.into()],
        );
    }

    ctx.stat_cache.save_if_dirty(&ws.worktree_id);

    if ctx.tasks.is_empty() && ctx.cached_clean == 0 {
        // Only a real "nothing to lint here" passes: a mistyped path, or source files whose linter
        // is not installed, still fail below.
        if let Some(exp) = &ctx.explicit_filter
            && explicit_paths.iter().all(|p| p.exists() || root.join(p).exists())
            && [&rust_f, &py_f, &js_f, &go_f, &sql_f]
                .iter()
                .all(|files| filter_explicit(files, exp).is_empty())
        {
            let _ =
                io::stdout().lock().write_all(b"PASS check (0 lintable files in explicit scope)\n");
            return 0;
        }
        eprintln!("ztest check: no supported project files or linters found in {}", root.display());
        return 1;
    }

    if ctx.tasks.is_empty() && ctx.cached_clean > 0 {
        let elapsed_us = t0.elapsed().as_micros() as u64;
        let mut ms_str = String::with_capacity(12);
        write_fixed_1dp(&mut ms_str, (elapsed_us + 50) / 100);
        let summary = format!(
            "PASS check ({} units verified from cross-worktree cache, {ms_str}ms)\n",
            ctx.cached_clean
        );
        let _ = io::stdout().lock().write_all(summary.as_bytes());
        crate::stats::record_check_activity(ctx.cached_clean as u64, 0);
        crate::stats::record_distilled_run(
            crate::stats::StatsBucket::CheckWarmHit,
            3072,
            summary.len() as u64,
            true,
            elapsed_us,
        );
        return 0;
    }

    crate::stats::record_check_activity(ctx.cached_clean as u64, ctx.tasks.len() as u64);

    let results: Vec<(i32, Option<(String, u64)>)> = if !fix && ctx.tasks.len() > 1 {
        std::thread::scope(|s| {
            let handles: Vec<_> =
                ctx.tasks.into_iter().map(|task| s.spawn(move || task.run())).collect();
            handles.into_iter().map(|h| h.join().unwrap_or((1, None))).collect()
        })
    } else {
        ctx.tasks.into_iter().map(CheckTask::run).collect()
    };

    let mut exit_code = 0;
    for (code, pass_stamp) in results {
        if let Some((k, st)) = pass_stamp {
            ctx.check_cache.record_pass(k, st);
        } else if code != 0 && exit_code == 0 {
            exit_code = code;
        }
    }
    ctx.check_cache.save(&ws.common_id);
    exit_code
}

fn filter_cfgs<'a>(cfgs: &[FileMetaRef<'a>], names: &[&str]) -> Vec<FileMetaRef<'a>> {
    cfgs.iter().copied().filter(|(r, _)| is_named_config(r, names)).collect()
}

fn is_any_config_dirty(git_changed: &Option<Vec<String>>, names: &[&str]) -> bool {
    git_changed.as_ref().is_some_and(|chg| chg.iter().any(|c| is_named_config(c, names)))
}

fn filter_explicit<'a>(all_lang_files: &[FileMetaRef<'a>], exp: &[String]) -> Vec<FileMetaRef<'a>> {
    all_lang_files.iter().copied().filter(|(f, _)| exp.iter().any(|e| path_in_dir(f, e))).collect()
}

fn matches_lang_scope(
    explicit: &Option<Vec<String>>,
    lang_files: &[FileMetaRef<'_>],
    suffixes: &[&str],
) -> bool {
    let Some(exp) = explicit else { return true };
    exp.iter().any(|e| {
        suffixes.iter().any(|s| e.ends_with(s)) || lang_files.iter().any(|(f, _)| path_in_dir(f, e))
    })
}

/// Zero-allocation streaming stamp computation over `(tool, env_keys, nested_configs, files)`!
fn compute_file_set_stamp(
    root: &Path,
    tool: &ResolvedTool,
    env_keys: &[&str],
    nested_configs: &[FileMetaRef<'_>],
    files: &[FileMetaRef<'_>],
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> Option<u64> {
    let mtime_ns = tool
        .meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0u64, |d| d.as_nanos() as u64);
    let mut h = fast_hash64_seeded(
        tool.path.as_os_str().as_encoded_bytes(),
        tool.meta.len() ^ mtime_ns.rotate_left(17),
    );
    for k in env_keys {
        h = mix64(h ^ fast_hash64_seeded(k.as_bytes(), 0x454e_565f_4b45_5931));
        if let Some(v) = std::env::var_os(k) {
            h = mix64(h ^ fast_hash64_seeded(v.as_encoded_bytes(), h));
        }
    }
    for (tag_seed, group) in [(0x4346_475f_5345_4544u64, nested_configs), (0, files)] {
        for &(rel, meta) in group {
            let (bhash, _) = stat_cache.resolve_blob_rel(rel, root, meta, now_sec)?;
            h = mix64(h.wrapping_add(fast_hash64_seeded(rel.as_bytes(), bhash ^ tag_seed)));
        }
    }
    Some(h)
}

fn hash_path_list<'a>(paths: impl Iterator<Item = &'a str>) -> u64 {
    let mut h = 0x5041_5448_4c49_5354u64;
    for p in paths {
        h = mix64(h.wrapping_add(fast_hash64_seeded(p.as_bytes(), h)));
    }
    h
}
