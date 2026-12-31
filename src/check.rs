//! `ztest check [--fix] [PATH...]`: polyglot fast incremental checker with cross-worktree
//! content-addressed clean-state stamps (`~/.cache/ztest/v1/check/<common_id>.ztchk`),
//! parallel read-only multi-ecosystem execution, and Windows-safe argv chunking.

use std::{
    cell::OnceCell,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
        detect_file_lang, is_js_tool_config, is_named_config, is_sql_file, path_in_dir,
        platform_max_argv_bytes, safe_rel_arg, walk_source_files_with_meta,
    },
    sys::{strip_windows_verbatim, write_fixed_1dp},
    wrapper::{ResolvedTool, resolve_real_tool},
};

type FileMetaRef<'a> = &'a (String, fs::Metadata);

/// The config files one checker's verdict depends on.
#[derive(Clone, Copy)]
struct Configs {
    names: &'static [&'static str],
    /// Also `tsconfig*.json`, `.oxlintrc*`, `oxlint.config.*`.
    js_family: bool,
    /// Also the installed packages of the project's virtual environment.
    python_env: bool,
}

impl Configs {
    const fn named(names: &'static [&'static str]) -> Self {
        Self { names, js_family: false, python_env: false }
    }

    fn matches(&self, rel: &str) -> bool {
        is_named_config(rel, self.names) || (self.js_family && is_js_tool_config(rel))
    }

    /// Hashes what lies outside the walked tree: configs in parent folders, which every checker
    /// here also reads, and the virtual environment. Worktrees under different parents thus never
    /// share a pass unless those files are identical.
    fn outside_stamp(&self, root: &Path) -> u64 {
        let mut h = 0x4f55_5453_4944_4531u64;
        let mut mix_file = |path: &Path, name: &str| {
            if let Ok(bytes) = fs::read(path) {
                h = mix64(h ^ fast_hash64_seeded(&bytes, fast_hash64_seeded(name.as_bytes(), h)));
            }
        };
        for dir in root.ancestors().skip(1) {
            for name in self.names {
                mix_file(&dir.join(name), name);
            }
            if !self.js_family {
                continue;
            }
            let mut family: Vec<String> = fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| is_js_tool_config(n))
                .collect();
            family.sort_unstable();
            for name in &family {
                mix_file(&dir.join(name), name);
            }
        }
        if self.python_env {
            let active = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from);
            for venv in [Some(root.join(".venv")), active].into_iter().flatten() {
                let mut watched = vec![venv.join("pyvenv.cfg"), venv.join("Lib/site-packages")];
                let libs = fs::read_dir(venv.join("lib")).into_iter().flatten().flatten();
                watched.extend(libs.map(|e| e.path().join("site-packages")));
                watched.sort_unstable();
                for meta in watched.iter().filter_map(|p| fs::metadata(p).ok()) {
                    h = mix64(h ^ mtime_ns(&meta).rotate_left(17) ^ meta.len());
                }
            }
        }
        h
    }
}

const RUST_CFGS: Configs = Configs::named(&[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "rust-toolchain",
    "clippy.toml",
    ".clippy.toml",
    ".cargo/config.toml",
    ".cargo/config",
]);
const PY_CFGS: Configs = Configs::named(&[
    "pyproject.toml",
    "ruff.toml",
    ".ruff.toml",
    "ty.toml",
    ".ty.toml",
    "setup.cfg",
    "uv.lock",
    "poetry.lock",
    "requirements.txt",
]);
const TY_CFGS: Configs = Configs { python_env: true, ..PY_CFGS };
const JS_CFGS: Configs = Configs {
    names: &["package.json", "biome.json", "pnpm-lock.yaml", "package-lock.json", "yarn.lock"],
    js_family: true,
    python_env: false,
};
const GO_CFGS: Configs = Configs::named(&["go.mod", "go.sum", "go.work"]);
const SQL_CFGS: Configs = Configs::named(&[".sqruff"]);

struct CheckTask<'a> {
    res: ResolvedTool,
    tool_label: &'static str,
    cwd: PathBuf,
    kind: RunnerKind,
    exec: CheckExec,
    pass: Option<PendingPass<'a>>,
}

/// A pass to record, valid only if none of its inputs changed while the checker was running.
struct PendingPass<'a> {
    key: String,
    stamp: u64,
    inputs: Vec<FileMetaRef<'a>>,
    configs: Configs,
    outside: u64,
}

impl PendingPass<'_> {
    fn inputs_unchanged(&self, root: &Path) -> bool {
        self.inputs.iter().all(|(rel, seen)| {
            fs::metadata(root.join(rel)).is_ok_and(|now| same_version(seen, &now))
        }) && self.configs.outside_stamp(root) == self.outside
    }
}

fn same_version(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (a.ino(), a.ctime(), a.ctime_nsec()) != (b.ino(), b.ctime(), b.ctime_nsec()) {
            return false;
        }
    }
    a.len() == b.len() && mtime_ns(a) == mtime_ns(b)
}

enum CheckExec {
    Single(Vec<OsString>),
    Chunked { base_args: Vec<OsString>, rel_files: Vec<String> },
}

struct CheckRunResult {
    code: i32,
    pass: Option<(String, u64)>,
    fail_run_id: Option<String>,
}

impl CheckTask<'_> {
    fn run(self) -> CheckRunResult {
        let mut fail_run_id: Option<String> = None;
        let code = match self.exec {
            CheckExec::Single(args) => {
                let out = run_distilled_command(
                    &self.res.path,
                    self.tool_label,
                    &args,
                    Some(&self.cwd),
                    &self.res.next_seen,
                    self.kind,
                );
                if out.exit_code != 0 {
                    fail_run_id = out.run_id;
                }
                out.exit_code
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
                    if out.exit_code != 0 {
                        if overall == 0 {
                            overall = out.exit_code;
                        }
                        if out.run_id.is_some() {
                            fail_run_id = out.run_id;
                        }
                    }
                }
                overall
            }
        };
        let pass = self
            .pass
            .filter(|p| code == 0 && p.inputs_unchanged(&self.cwd))
            .map(|p| (p.key, p.stamp));
        CheckRunResult { code, pass, fail_run_id }
    }
}

struct CheckCtx<'a> {
    ws: &'a WorkspaceIdentity,
    all_files: &'a [(String, fs::Metadata)],
    config_files: Vec<FileMetaRef<'a>>,
    fix: bool,
    explicit_filter: Option<Vec<String>>,
    git_changed_cell: OnceCell<Option<Vec<String>>>,
    stat_cache: WorktreeStatCache,
    check_cache: CheckCache,
    now_sec: i64,
    tasks: Vec<CheckTask<'a>>,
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

    fn configs_for(&self, configs: Configs) -> Vec<FileMetaRef<'a>> {
        self.config_files.iter().copied().filter(|(r, _)| configs.matches(r)).collect()
    }

    /// `files` narrowed to the typed paths. Naming a config file selects everything it governs.
    fn in_explicit_scope(
        &self,
        files: &[FileMetaRef<'a>],
        configs: Configs,
    ) -> Vec<FileMetaRef<'a>> {
        match &self.explicit_filter {
            Some(exp) if !exp.iter().any(|e| self.is_typed_config(e, configs)) => {
                filter_explicit(files, exp)
            }
            _ => files.to_vec(),
        }
    }

    fn is_typed_config(&self, typed: &str, configs: Configs) -> bool {
        configs.matches(typed) && self.ws.worktree_root.join(typed).is_file()
    }

    /// Whether the typed paths (if any) ask for this language at all.
    fn wants(
        &self,
        files: &[FileMetaRef<'a>],
        configs: Configs,
        is_source: impl Fn(&str) -> bool,
    ) -> bool {
        !files.is_empty()
            && self.explicit_filter.as_ref().is_none_or(|exp| {
                exp.iter().any(|e| is_source(e) || self.is_typed_config(e, configs))
                    || !filter_explicit(files, exp).is_empty()
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_whole(
        &mut self,
        bin: &'static str,
        kind: RunnerKind,
        cache_key: &str,
        env_keys: &[&str],
        configs: Configs,
        files: &[FileMetaRef<'a>],
        // Identifies the toolchain behind `bin`; `None` when unknown, which disables caching.
        toolchain: Option<u64>,
        args: Vec<OsString>,
    ) {
        let Ok(res) = resolve_real_tool(bin) else { return };
        let cfgs = self.configs_for(configs);
        let outside = configs.outside_stamp(&self.ws.worktree_root);
        let stamp = toolchain.and_then(|tc| {
            compute_file_set_stamp(
                &self.ws.worktree_root,
                &res,
                env_keys,
                mix64(tc ^ outside),
                &cfgs,
                files,
                &mut self.stat_cache,
                self.now_sec,
            )
        });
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
            pass: stamp.filter(|_| !self.fix && self.explicit_filter.is_none()).map(|stamp| {
                PendingPass {
                    key: cache_key.to_string(),
                    stamp,
                    inputs: files.iter().chain(&cfgs).copied().collect(),
                    configs,
                    outside,
                }
            }),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn schedule_chunked(
        &mut self,
        bin: &'static str,
        kind: RunnerKind,
        key_prefix: &str,
        env_keys: &[&str],
        configs: Configs,
        files: &[FileMetaRef<'a>],
        py_reverse_closure: bool,
        base_args: Vec<OsString>,
    ) {
        let Ok(res) = resolve_real_tool(bin) else { return };
        let cfgs = self.configs_for(configs);
        let outside = configs.outside_stamp(&self.ws.worktree_root);
        let full_key =
            format!("{key_prefix}:{:016x}", hash_path_list(files.iter().map(|(r, _)| r.as_str())));
        let full_stamp = (!self.fix && (py_reverse_closure || self.explicit_filter.is_none()))
            .then(|| {
                compute_file_set_stamp(
                    &self.ws.worktree_root,
                    &res,
                    env_keys,
                    outside,
                    &cfgs,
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

        let cfg_dirty =
            self.git_changed().as_ref().is_some_and(|chg| chg.iter().any(|c| configs.matches(c)));
        let targets: Vec<FileMetaRef<'a>> = if self.explicit_filter.is_some() {
            self.in_explicit_scope(files, configs)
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
                    outside,
                    &cfgs,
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

        let pass = stamp.filter(|_| !self.fix).map(|stamp| PendingPass {
            key: cache_key,
            stamp,
            // A type checker reads every file, however few it reports on.
            inputs: if py_reverse_closure { files } else { &targets }
                .iter()
                .chain(&cfgs)
                .copied()
                .collect(),
            configs,
            outside,
        });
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
            pass,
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
        // `oxlint.config.ts` is both a linted source file and a config.
        if is_js_tool_config(rel) {
            cfg_f.push(item);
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

    // `--fix pyproject.toml` names no source file, so it must not rewrite the whole workspace.
    let names_config = explicit_filter.iter().flatten().any(|e| {
        (is_named_config(e, CHECKER_CONFIG_NAMES) || is_js_tool_config(e)) && root.join(e).is_file()
    });
    if fix && names_config {
        eprintln!(
            "ztest check: a config file was given, so the workspace is checked without --fix"
        );
    }
    let fix = fix && !names_config;

    let mut ctx = CheckCtx {
        ws: &ws,
        all_files: &all_files,
        config_files: cfg_f,
        fix,
        explicit_filter,
        git_changed_cell: OnceCell::new(),
        stat_cache: WorktreeStatCache::load(&ws.worktree_id),
        check_cache: CheckCache::load(&ws.common_id),
        now_sec: now_unix_secs(),
        tasks: Vec::new(),
        cached_clean: 0,
    };

    // 1. Rust (`cargo clippy` — root workspace or top-most nested monorepo manifests like `core/Cargo.toml`)
    if ctx.wants(&rust_f, RUST_CFGS, |e| detect_file_lang(e) == Some(Lang::Rust)) {
        const RUST_ENV_KEYS: &[&str] = &[
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_BUILD_TARGET",
            "CLIPPY_CONF_DIR",
            "RUSTC",
            "RUSTUP_TOOLCHAIN",
        ];
        if root.join("Cargo.toml").is_file() {
            let mut args: Vec<OsString> = vec!["clippy".into()];
            if fix {
                args.extend(["--fix".into(), "--allow-dirty".into(), "--allow-staged".into()]);
            }
            args.extend(["--workspace".into(), "--all-targets".into(), "--color=never".into()]);
            let rustc_tc = rustc_version_stamp(root, &mut ctx.check_cache, ctx.now_sec);
            ctx.schedule_whole(
                "cargo",
                RunnerKind::CargoCheck,
                "rust:clippy",
                RUST_ENV_KEYS,
                RUST_CFGS,
                &rust_f,
                rustc_tc,
                args,
            );
        } else {
            let nested = topmost_manifest_dirs(&ctx.config_files, "Cargo.toml", 4);
            if !nested.is_empty() {
                let rustc_tc = rustc_version_stamp(root, &mut ctx.check_cache, ctx.now_sec);
                for dir in nested {
                    let sub_files: Vec<FileMetaRef<'_>> =
                        rust_f.iter().copied().filter(|(r, _)| path_in_dir(r, &dir)).collect();
                    if sub_files.is_empty() || !ctx.wants(&sub_files, RUST_CFGS, |_| false) {
                        continue;
                    }
                    let mut args: Vec<OsString> = vec![
                        "clippy".into(),
                        "--manifest-path".into(),
                        format!("{dir}/Cargo.toml").into(),
                    ];
                    if fix {
                        args.extend([
                            "--fix".into(),
                            "--allow-dirty".into(),
                            "--allow-staged".into(),
                        ]);
                    }
                    args.extend([
                        "--workspace".into(),
                        "--all-targets".into(),
                        "--color=never".into(),
                    ]);
                    let key = format!("rust:clippy:{dir}");
                    ctx.schedule_whole(
                        "cargo",
                        RunnerKind::CargoCheck,
                        &key,
                        RUST_ENV_KEYS,
                        RUST_CFGS,
                        &sub_files,
                        rustc_tc,
                        args,
                    );
                }
            }
        }
    }

    // 2. Python (`ruff check` + `ty check`)
    if ctx.wants(&py_f, PY_CFGS, |e| detect_file_lang(e) == Some(Lang::Python)) {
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
                TY_CFGS,
                &py_f,
                true,
                vec!["check".into()],
            );
        }
    }

    // 3. JS / TS (`oxlint` + `tsc --noEmit`)
    if ctx.wants(&js_f, JS_CFGS, |e| detect_file_lang(e) == Some(Lang::JsTs)) {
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
            &js_f,
            false,
            ox_args,
        );
        if !fix {
            if root.join("tsconfig.json").is_file() {
                ctx.schedule_whole(
                    "tsc",
                    RunnerKind::JsCheck,
                    "js:tsc",
                    &[],
                    JS_CFGS,
                    &js_f,
                    Some(0),
                    vec!["--noEmit".into(), "--pretty".into(), "false".into()],
                );
            } else {
                for dir in topmost_manifest_dirs(&ctx.config_files, "tsconfig.json", 4) {
                    let sub_files: Vec<FileMetaRef<'_>> =
                        js_f.iter().copied().filter(|(r, _)| path_in_dir(r, &dir)).collect();
                    if sub_files.is_empty() || !ctx.wants(&sub_files, JS_CFGS, |_| false) {
                        continue;
                    }
                    let key = format!("js:tsc:{dir}");
                    ctx.schedule_whole(
                        "tsc",
                        RunnerKind::JsCheck,
                        &key,
                        &[],
                        JS_CFGS,
                        &sub_files,
                        Some(0),
                        vec![
                            "-p".into(),
                            format!("{dir}/tsconfig.json").into(),
                            "--noEmit".into(),
                            "--pretty".into(),
                            "false".into(),
                        ],
                    );
                }
            }
        }
    }

    // 4. Go (`go vet ./...`)
    if !fix && ctx.wants(&go_f, GO_CFGS, |e| detect_file_lang(e) == Some(Lang::Go)) {
        const GO_ENV_KEYS: &[&str] =
            &["GOFLAGS", "GOOS", "GOARCH", "CGO_ENABLED", "GOWORK", "GOTOOLCHAIN"];
        if root.join("go.mod").is_file() {
            ctx.schedule_whole(
                "go",
                RunnerKind::GoCheck,
                "go:vet",
                GO_ENV_KEYS,
                GO_CFGS,
                &go_f,
                Some(0),
                vec!["vet".into(), "./...".into()],
            );
        } else {
            for dir in topmost_manifest_dirs(&ctx.config_files, "go.mod", 4) {
                let sub_files: Vec<FileMetaRef<'_>> =
                    go_f.iter().copied().filter(|(r, _)| path_in_dir(r, &dir)).collect();
                if sub_files.is_empty() || !ctx.wants(&sub_files, GO_CFGS, |_| false) {
                    continue;
                }
                let key = format!("go:vet:{dir}");
                ctx.schedule_whole(
                    "go",
                    RunnerKind::GoCheck,
                    &key,
                    GO_ENV_KEYS,
                    GO_CFGS,
                    &sub_files,
                    Some(0),
                    vec!["-C".into(), dir.into(), "vet".into(), "./...".into()],
                );
            }
        }
    }

    // 5. SQL (`sqruff`)
    if ctx.wants(&sql_f, SQL_CFGS, is_sql_file) {
        ctx.schedule_chunked(
            "sqruff",
            RunnerKind::Generic,
            "sql:sqruff",
            &[],
            SQL_CFGS,
            &sql_f,
            false,
            vec![if fix { "fix" } else { "lint" }.into()],
        );
    }

    ctx.stat_cache.save_if_dirty(&ws.worktree_id);

    if ctx.tasks.is_empty() && ctx.cached_clean == 0 {
        // Only a real "nothing to lint here" passes: a mistyped path, or source files whose linter
        // is not installed, still fail below.
        let groups = [
            (&rust_f, RUST_CFGS),
            (&py_f, PY_CFGS),
            (&js_f, JS_CFGS),
            (&go_f, GO_CFGS),
            (&sql_f, SQL_CFGS),
        ];
        if ctx.explicit_filter.is_some()
            && explicit_paths.iter().all(|p| p.exists() || root.join(p).exists())
            && groups.iter().all(|(files, cfgs)| ctx.in_explicit_scope(files, *cfgs).is_empty())
        {
            let _ =
                io::stdout().lock().write_all(b"PASS check (0 lintable files in explicit scope)\n");
            return 0;
        }
        eprintln!("ztest check: no supported project files or linters found in {}", root.display());
        return 1;
    }

    if ctx.tasks.is_empty() && ctx.cached_clean > 0 {
        ctx.check_cache.save(&ws.common_id);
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

    let results: Vec<CheckRunResult> = if !fix && ctx.tasks.len() > 1 {
        std::thread::scope(|s| {
            let handles: Vec<_> =
                ctx.tasks.into_iter().map(|task| s.spawn(move || task.run())).collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or(CheckRunResult { code: 1, pass: None, fail_run_id: None })
                })
                .collect()
        })
    } else {
        ctx.tasks.into_iter().map(CheckTask::run).collect()
    };

    let mut exit_code = 0;
    let mut pinned_fail_id: Option<String> = None;
    for r in results {
        if let Some((k, st)) = r.pass {
            ctx.check_cache.record_pass(k, st);
        } else if r.code != 0 {
            if exit_code == 0 {
                exit_code = r.code;
            }
            if pinned_fail_id.is_none() {
                pinned_fail_id = r.fail_run_id;
            }
        }
    }
    if let Some(ref fid) = pinned_fail_id {
        crate::distill::pin_latest_run_id(Some(root), fid);
    }
    ctx.check_cache.save(&ws.common_id);
    exit_code
}

fn filter_explicit<'a>(all_lang_files: &[FileMetaRef<'a>], exp: &[String]) -> Vec<FileMetaRef<'a>> {
    all_lang_files.iter().copied().filter(|(f, _)| exp.iter().any(|e| path_in_dir(f, e))).collect()
}

/// Returns up to `limit` top-most parent directories containing `manifest_name` (`Cargo.toml`,
/// `go.mod`, `tsconfig.json`), omitting sub-crates nested inside an already-selected workspace dir.
fn topmost_manifest_dirs(
    config_files: &[FileMetaRef<'_>],
    manifest_name: &str,
    limit: usize,
) -> Vec<String> {
    let suffix = format!("/{manifest_name}");
    let mut dirs: Vec<String> = config_files
        .iter()
        .filter_map(|(rel, _)| rel.strip_suffix(&suffix).map(str::to_string))
        .filter(|d| !d.is_empty())
        .collect();
    dirs.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    dirs.dedup();
    let mut top: Vec<String> = Vec::new();
    for d in dirs {
        if !top.iter().any(|anc| path_in_dir(&d, anc)) {
            top.push(d);
            if top.len() >= limit {
                break;
            }
        }
    }
    top
}

/// Hash of `rustc -vV`, cached in `CheckCache` keyed by the `rustc` binary metadata, active
/// `rust-toolchain*` files, `RUSTUP_TOOLCHAIN`, and `~/.rustup` state so warm `ztest check` runs
/// spawn **zero** subprocesses while still invalidating immediately on `rustup update` or toolchain edits.
fn rustc_version_stamp(root: &Path, check_cache: &mut CheckCache, now_sec: i64) -> Option<u64> {
    let rustc = match std::env::var_os("RUSTC") {
        Some(p) => PathBuf::from(p),
        None => resolve_real_tool("rustc").ok()?.path,
    };
    let rmeta = fs::metadata(&rustc).ok()?;
    let mut fp = fast_hash64_seeded(
        rustc.as_os_str().as_encoded_bytes(),
        rmeta.len() ^ mtime_ns(&rmeta).rotate_left(13) ^ ((now_sec / 300) as u64),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fp = mix64(fp ^ rmeta.ino() ^ (rmeta.ctime() as u64).rotate_left(7));
    }
    fp = mix64(fp ^ RUST_CFGS.outside_stamp(root));
    for name in ["rust-toolchain", "rust-toolchain.toml"] {
        if let Ok(bytes) = fs::read(root.join(name)) {
            fp = mix64(fp ^ fast_hash64_seeded(&bytes, 0x5254_4346));
        }
    }
    for key in ["RUSTUP_TOOLCHAIN", "RUSTUP_HOME"] {
        if let Some(val) = std::env::var_os(key) {
            fp = mix64(fp ^ fast_hash64_seeded(val.as_encoded_bytes(), 0x5255_5031));
        }
    }
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::sys::user_home_dir().map(|h| h.join(".rustup")));
    if let Some(rh) = rustup_home {
        for sub in ["settings.toml", "toolchains", "update-hashes"] {
            if let Ok(m) = fs::metadata(rh.join(sub)) {
                fp = mix64(fp ^ m.len() ^ mtime_ns(&m).rotate_left(19));
            }
        }
    }

    let cache_key = format!("__meta__:rustc_vv:{fp:016x}");
    if let Some(cached) = check_cache.get_cached_value(&cache_key) {
        return Some(cached);
    }

    let out = Command::new(&rustc)
        .arg("-vV")
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let ver_hash = out.status.success().then(|| fast_hash64_seeded(&out.stdout, 0))?;
    check_cache.record_pass(cache_key, ver_hash);
    Some(ver_hash)
}

fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

/// Zero-allocation streaming stamp computation over `(tool, env_keys, nested_configs, files)`!
#[allow(clippy::too_many_arguments)]
fn compute_file_set_stamp(
    root: &Path,
    tool: &ResolvedTool,
    env_keys: &[&str],
    outside: u64,
    nested_configs: &[FileMetaRef<'_>],
    files: &[FileMetaRef<'_>],
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> Option<u64> {
    let mut h = fast_hash64_seeded(
        tool.path.as_os_str().as_encoded_bytes(),
        tool.meta.len() ^ mtime_ns(&tool.meta).rotate_left(17),
    );
    h = mix64(h ^ outside);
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
