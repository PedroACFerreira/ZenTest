//! Incremental polyglot lint/typecheck runner (`ztest check [--fix] [PATH...]`), backed by
//! shared cross-worktree content-hash stamps (`check/<common_id>.ztchk`) and per-worktree
//! zero-read `stat -> blob_hash` gating (`state/<worktree_id>.ztstat`).

use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    auth::{CommutativeHash128, fast_hash64},
    cache::{
        CheckCache, GitChanges, WorkspaceIdentity, WorktreeStatCache, current_git_changes,
        now_unix_secs,
    },
    cli::RunnerKind,
    distill::run_distilled_command,
    select::{Lang, detect_file_lang, walk_source_files_with_meta},
    wrapper::resolve_real_tool,
};

const MAX_FILES_PER_BATCH: usize = 512;
const MAX_ARGV_BYTES_PER_BATCH: usize = 64 * 1024;

pub(crate) fn run_incremental_check(fix: bool, explicit_paths: &[PathBuf]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        eprintln!("ztest check: unable to resolve current working directory");
        return 1;
    };
    let root = &ws.worktree_root;

    let mut stat_cache = WorktreeStatCache::load(&ws.worktree_id);
    let mut cache = CheckCache::load(&ws.common_id);
    let now_sec = now_unix_secs();

    // 1. Collect repository source files + metadata in a single cycle-safe directory walk!
    // Lazily defer `resolve_check_scope_files` (`git status` subprocess!) until a file-scoped
    // checker (`ruff`/`ty`/`oxlint`/`sqruff`) actually misses the full-tree `CheckCache`!
    let all_files = walk_source_files_with_meta(root);
    let mut lazy_scope: Option<Vec<(String, fs::Metadata)>> =
        (!explicit_paths.is_empty()).then(|| resolve_check_scope_files(root, &ws, explicit_paths, &all_files));

    let env_salt = checker_env_salt(root);

    let mut units_run = 0usize;
    let mut cache_hits = 0usize;
    let mut overall_exit = 0i32;

    let files_for_presence = lazy_scope.as_deref().unwrap_or(&all_files);

    // --- Rust (`cargo clippy` or `cargo check`) ---
    let has_rust = (explicit_paths.is_empty() && root.join("Cargo.toml").is_file())
        || files_for_presence.iter().any(|(r, _)| detect_file_lang(r) == Some(Lang::Rust));
    if has_rust && let Ok(cargo) = resolve_real_tool("cargo") {
        let rust_stamp = hash_lang_tree(
            root,
            &all_files,
            Lang::Rust,
            &["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "clippy.toml", ".clippy.toml"],
            env_salt,
            Some(&cargo.path),
            &mut stat_cache,
            now_sec,
        );
        let cache_key = format!("rust:clippy:{rust_stamp:016x}");
        if !fix && cache.is_fresh_pass(&cache_key, rust_stamp) {
            cache_hits += 1;
        } else {
            units_run += 1;
            let mut args: Vec<OsString> =
                vec!["clippy".into(), "--all-targets".into(), "--quiet".into()];
            if fix {
                args.push("--fix".into());
                args.push("--allow-dirty".into());
                args.push("--allow-staged".into());
            }
            let out = run_distilled_command(
                &cargo.path,
                "cargo clippy",
                &args,
                Some(root),
                &cargo.next_seen,
                RunnerKind::CargoCheck,
            );
            if out.exit_code == 0 {
                if !fix {
                    cache.record_pass(cache_key, rust_stamp);
                }
            } else {
                overall_exit = out.exit_code;
            }
        }
    }

    // --- Python (`ruff check` + `ty check` when available) ---
    let has_any_py = all_files.iter().any(|(r, _)| detect_file_lang(r) == Some(Lang::Python));
    if has_any_py {
        const PY_RUFF_CFGS: &[&str] = &[
            "pyproject.toml",
            "ruff.toml",
            ".ruff.toml",
            "ty.toml",
            "setup.cfg",
        ];
        const PY_TY_CFGS: &[&str] = &[
            "pyproject.toml",
            "ty.toml",
            "uv.lock",
            "poetry.lock",
            "requirements.txt",
            "setup.cfg",
        ];
        // Zero-subprocess fast path: check full-tree Python stamps BEFORE spawning `git status`!
        let ruff_tool = resolve_real_tool("ruff").ok();
        let ty_tool = (!fix).then(|| resolve_real_tool("ty").ok()).flatten();
        let mut py_fast_hit = false;
        if !fix && explicit_paths.is_empty() && (ruff_tool.is_some() || ty_tool.is_some()) {
            let ruff_ok = match ruff_tool.as_ref() {
                None => true,
                Some(rt) => {
                    let s = hash_lang_tree(
                        root,
                        &all_files,
                        Lang::Python,
                        PY_RUFF_CFGS,
                        env_salt,
                        Some(&rt.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    cache.is_fresh_pass(&format!("py:ruff:{s:016x}"), s)
                }
            };
            let ty_ok = match ty_tool.as_ref() {
                None => true,
                Some(tt) => {
                    let s = hash_lang_tree(
                        root,
                        &all_files,
                        Lang::Python,
                        PY_TY_CFGS,
                        env_salt,
                        Some(&tt.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    cache.is_fresh_pass(&format!("py:ty:{s:016x}"), s)
                }
            };
            if ruff_ok && ty_ok {
                cache_hits += usize::from(ruff_tool.is_some()) + usize::from(ty_tool.is_some());
                py_fast_hit = true;
            }
        }

        if !py_fast_hit {
            let scope_files = lazy_scope
                .get_or_insert_with(|| resolve_check_scope_files(root, &ws, explicit_paths, &all_files));
            let py_files: Vec<(String, fs::Metadata)> = scope_files
                .iter()
                .filter(|(r, _)| detect_file_lang(r) == Some(Lang::Python))
                .cloned()
                .collect();
            if !py_files.is_empty() {
                if let Some(ruff) = ruff_tool {
                    let py_stamp = hash_specific_files(
                        root,
                        &all_files,
                        &py_files,
                        PY_RUFF_CFGS,
                        env_salt,
                        Some(&ruff.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    let key = format!("py:ruff:{py_stamp:016x}");
                    if !fix && cache.is_fresh_pass(&key, py_stamp) {
                        cache_hits += 1;
                    } else {
                        units_run += 1;
                        let mut base = vec![OsString::from("check")];
                        if fix {
                            base.push("--fix".into());
                        }
                        let code = run_chunked_file_checker(
                            &ruff.path,
                            "ruff check",
                            &base,
                            &py_files,
                            root,
                            &ruff.next_seen,
                            RunnerKind::PythonCheck,
                        );
                        if code == 0 {
                            if !fix {
                                cache.record_pass(key, py_stamp);
                            }
                        } else if overall_exit == 0 {
                            overall_exit = code;
                        }
                    }
                }
                if let Some(ty) = ty_tool {
                    let all_py_count = all_files
                        .iter()
                        .filter(|(r, _)| detect_file_lang(r) == Some(Lang::Python))
                        .count();
                    let ty_files: Vec<(String, fs::Metadata)> = if py_files.len() < all_py_count {
                        let seeds: Vec<String> = py_files.iter().map(|(r, _)| r.clone()).collect();
                        let reach = crate::select::compute_reverse_reachable(&ws, &seeds);
                        all_files
                            .iter()
                            .filter(|(r, _)| {
                                detect_file_lang(r) == Some(Lang::Python) && reach.contains(r)
                            })
                            .cloned()
                            .collect()
                    } else {
                        py_files.clone()
                    };
                    let py_ty_stamp = hash_specific_files(
                        root,
                        &all_files,
                        &ty_files,
                        PY_TY_CFGS,
                        env_salt,
                        Some(&ty.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    let key = format!("py:ty:{py_ty_stamp:016x}");
                    if cache.is_fresh_pass(&key, py_ty_stamp) {
                        cache_hits += 1;
                    } else {
                        units_run += 1;
                        let base = vec![OsString::from("check")];
                        let code = run_chunked_file_checker(
                            &ty.path,
                            "ty check",
                            &base,
                            &ty_files,
                            root,
                            &ty.next_seen,
                            RunnerKind::PythonCheck,
                        );
                        if code == 0 {
                            cache.record_pass(key, py_ty_stamp);
                        } else if overall_exit == 0 {
                            overall_exit = code;
                        }
                    }
                }
            }
        }
    }

    // --- TypeScript / JS (`oxlint` + `tsc --noEmit`) ---
    let has_any_js = all_files.iter().any(|(r, _)| detect_file_lang(r) == Some(Lang::JsTs));
    if has_any_js {
        const JS_OX_CFGS: &[&str] = &[
            "package.json",
            "tsconfig.json",
            ".oxlintrc.json",
            "biome.json",
        ];
        const JS_TSC_CFGS: &[&str] = &[
            "tsconfig.json",
            "package.json",
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
        ];
        let oxlint_tool = resolve_real_tool("oxlint").ok();
        let tsc_tool = (!fix && root.join("tsconfig.json").is_file())
            .then(|| resolve_real_tool("tsc").ok())
            .flatten();
        let mut js_fast_hit = false;
        if !fix && explicit_paths.is_empty() && (oxlint_tool.is_some() || tsc_tool.is_some()) {
            let ox_ok = match oxlint_tool.as_ref() {
                None => true,
                Some(ot) => {
                    let s = hash_lang_tree(
                        root,
                        &all_files,
                        Lang::JsTs,
                        JS_OX_CFGS,
                        env_salt,
                        Some(&ot.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    cache.is_fresh_pass(&format!("js:oxlint:{s:016x}"), s)
                }
            };
            let tsc_ok = match tsc_tool.as_ref() {
                None => true,
                Some(tt) => {
                    let s = hash_lang_tree(
                        root,
                        &all_files,
                        Lang::JsTs,
                        JS_TSC_CFGS,
                        env_salt,
                        Some(&tt.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    cache.is_fresh_pass(&format!("js:tsc:{s:016x}"), s)
                }
            };
            if ox_ok && tsc_ok {
                cache_hits += usize::from(oxlint_tool.is_some()) + usize::from(tsc_tool.is_some());
                js_fast_hit = true;
            }
        }

        if !js_fast_hit {
            let scope_files = lazy_scope
                .get_or_insert_with(|| resolve_check_scope_files(root, &ws, explicit_paths, &all_files));
            let js_files: Vec<(String, fs::Metadata)> = scope_files
                .iter()
                .filter(|(r, _)| detect_file_lang(r) == Some(Lang::JsTs))
                .cloned()
                .collect();
            if !js_files.is_empty() {
                if let Some(oxlint) = oxlint_tool {
                    let js_stamp = hash_specific_files(
                        root,
                        &all_files,
                        &js_files,
                        JS_OX_CFGS,
                        env_salt,
                        Some(&oxlint.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    let key = format!("js:oxlint:{js_stamp:016x}");
                    if !fix && cache.is_fresh_pass(&key, js_stamp) {
                        cache_hits += 1;
                    } else {
                        units_run += 1;
                        let mut base = Vec::new();
                        if fix {
                            base.push(OsString::from("--fix"));
                        }
                        let code = run_chunked_file_checker(
                            &oxlint.path,
                            "oxlint",
                            &base,
                            &js_files,
                            root,
                            &oxlint.next_seen,
                            RunnerKind::JsCheck,
                        );
                        if code == 0 {
                            if !fix {
                                cache.record_pass(key, js_stamp);
                            }
                        } else if overall_exit == 0 {
                            overall_exit = code;
                        }
                    }
                }
                if let Some(tsc) = tsc_tool {
                    let ts_all_stamp = hash_lang_tree(
                        root,
                        &all_files,
                        Lang::JsTs,
                        JS_TSC_CFGS,
                        env_salt,
                        Some(&tsc.path),
                        &mut stat_cache,
                        now_sec,
                    );
                    let key = format!("js:tsc:{ts_all_stamp:016x}");
                    if cache.is_fresh_pass(&key, ts_all_stamp) {
                        cache_hits += 1;
                    } else {
                        units_run += 1;
                        let args: Vec<OsString> =
                            vec!["--noEmit".into(), "--pretty".into(), "false".into()];
                        let out = run_distilled_command(
                            &tsc.path,
                            "tsc",
                            &args,
                            Some(root),
                            &tsc.next_seen,
                            RunnerKind::JsCheck,
                        );
                        if out.exit_code == 0 {
                            cache.record_pass(key, ts_all_stamp);
                        } else if overall_exit == 0 {
                            overall_exit = out.exit_code;
                        }
                    }
                }
            }
        }
    }

    // --- Go (`go vet ./...`) ---
    let has_go = (explicit_paths.is_empty() && root.join("go.mod").is_file())
        || lazy_scope
            .as_deref()
            .unwrap_or(&all_files)
            .iter()
            .any(|(r, _)| detect_file_lang(r) == Some(Lang::Go));
    if has_go && !fix && let Ok(go) = resolve_real_tool("go") {
        let go_stamp = hash_lang_tree(
            root,
            &all_files,
            Lang::Go,
            &["go.mod", "go.sum", "go.work"],
            env_salt,
            Some(&go.path),
            &mut stat_cache,
            now_sec,
        );
        let key = format!("go:vet:{go_stamp:016x}");
        if cache.is_fresh_pass(&key, go_stamp) {
            cache_hits += 1;
        } else {
            units_run += 1;
            let args: Vec<OsString> = vec!["vet".into(), "./...".into()];
            let out = run_distilled_command(
                &go.path,
                "go vet",
                &args,
                Some(root),
                &go.next_seen,
                RunnerKind::GoCheck,
            );
            if out.exit_code == 0 {
                cache.record_pass(key, go_stamp);
            } else if overall_exit == 0 {
                overall_exit = out.exit_code;
            }
        }
    }

    // --- SQL (`sqruff` when `.sql` files are in scope) ---
    let has_any_sql = all_files.iter().any(|(r, _)| r.ends_with(".sql"));
    if has_any_sql && let Ok(sqruff) = resolve_real_tool("sqruff") {
        let all_sql: Vec<(String, fs::Metadata)> =
            all_files.iter().filter(|(r, _)| r.ends_with(".sql")).cloned().collect();
        let full_sql_stamp = hash_specific_files(
            root,
            &all_files,
            &all_sql,
            &[".sqruff"],
            env_salt,
            Some(&sqruff.path),
            &mut stat_cache,
            now_sec,
        );
        if !fix
            && explicit_paths.is_empty()
            && cache.is_fresh_pass(&format!("sql:sqruff:{full_sql_stamp:016x}"), full_sql_stamp)
        {
            cache_hits += 1;
        } else {
            let scope_files = lazy_scope
                .get_or_insert_with(|| resolve_check_scope_files(root, &ws, explicit_paths, &all_files));
            let sql_files: Vec<(String, fs::Metadata)> = scope_files
                .iter()
                .filter(|(r, _)| r.ends_with(".sql"))
                .cloned()
                .collect();
            if !sql_files.is_empty() {
                let sql_stamp = hash_specific_files(
                    root,
                    &all_files,
                    &sql_files,
                    &[".sqruff"],
                    env_salt,
                    Some(&sqruff.path),
                    &mut stat_cache,
                    now_sec,
                );
                let key = format!("sql:sqruff:{sql_stamp:016x}");
                if !fix && cache.is_fresh_pass(&key, sql_stamp) {
                    cache_hits += 1;
                } else {
                    units_run += 1;
                    let sub = if fix { "fix" } else { "lint" };
                    let base = vec![OsString::from(sub)];
                    let code = run_chunked_file_checker(
                        &sqruff.path,
                        "sqruff",
                        &base,
                        &sql_files,
                        root,
                        &sqruff.next_seen,
                        RunnerKind::Generic,
                    );
                    if code == 0 {
                        if !fix {
                            cache.record_pass(key, sql_stamp);
                        }
                    } else if overall_exit == 0 {
                        overall_exit = code;
                    }
                }
            }
        }
    }

    stat_cache.save_if_dirty(&ws.worktree_id);
    cache.save(&ws.common_id);
    crate::stats::record_check_activity(cache_hits as u64, units_run as u64);

    let secs = t0.elapsed().as_secs_f64();
    if units_run == 0 && cache_hits > 0 {
        println!(
            "PASS ztest check: {cache_hits} check{} verified from cross-worktree cache in {secs:.3}s",
            if cache_hits == 1 { "" } else { "s" }
        );
    } else if units_run == 0 && cache_hits == 0 {
        println!("PASS ztest check: no checkable source files in scope ({secs:.3}s)");
    }
    overall_exit
}

/// Runs a file-scoped checker in `<= 512`-file / `<= 64 KiB` batches so 20,000-file monorepos
/// NEVER fail with `E2BIG`, and prefixes `./` ONLY when a relative path begins with `-`!
fn run_chunked_file_checker(
    bin: &Path,
    label: &str,
    base_args: &[OsString],
    files: &[(String, fs::Metadata)],
    cwd: &Path,
    seen_bins: &std::ffi::OsStr,
    kind: RunnerKind,
) -> i32 {
    let mut exit_code = 0i32;
    let mut idx = 0usize;
    while idx < files.len() {
        let mut args = base_args.to_vec();
        let mut batch_bytes = 0usize;
        let mut batch_count = 0usize;
        while idx < files.len() && batch_count < MAX_FILES_PER_BATCH {
            let rel = &files[idx].0;
            let safe_arg = if rel.starts_with('-') { format!("./{rel}") } else { rel.clone() };
            if batch_count > 0 && batch_bytes + safe_arg.len() > MAX_ARGV_BYTES_PER_BATCH {
                break;
            }
            batch_bytes += safe_arg.len() + 1;
            args.push(OsString::from(safe_arg));
            batch_count += 1;
            idx += 1;
        }
        let out = run_distilled_command(bin, label, &args, Some(cwd), seen_bins, kind);
        if out.exit_code != 0 && exit_code == 0 {
            exit_code = out.exit_code;
        }
    }
    exit_code
}

fn resolve_check_scope_files(
    root: &Path,
    ws: &WorkspaceIdentity,
    explicit_paths: &[PathBuf],
    all_files: &[(String, fs::Metadata)],
) -> Vec<(String, fs::Metadata)> {
    if !explicit_paths.is_empty() {
        let mut out = Vec::new();
        for p in explicit_paths {
            let full = if p.is_absolute() { p.clone() } else { root.join(p) };
            let canon = fs::canonicalize(&full).unwrap_or(full);
            if canon.is_file() {
                if let Ok(rel) = canon.strip_prefix(root)
                    && let Ok(m) = fs::metadata(&canon)
                {
                    out.push((rel.to_string_lossy().replace('\\', "/"), m));
                }
            } else if canon.is_dir()
                && let Ok(rel_prefix) = canon.strip_prefix(root)
            {
                let pref = rel_prefix.to_string_lossy().replace('\\', "/");
                for (f, m) in all_files {
                    if pref.is_empty() || f.starts_with(&format!("{pref}/")) || f == &pref {
                        out.push((f.clone(), m.clone()));
                    }
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        return out;
    }
    if ws.is_git
        && let GitChanges::Changed(ch) = current_git_changes(root)
    {
        let mut by_rel: std::collections::HashMap<&str, &fs::Metadata> =
            all_files.iter().map(|(r, m)| (r.as_str(), m)).collect();
        let mut existing = Vec::new();
        for p in ch {
            if let Some(m) = by_rel.remove(p.as_str()) {
                existing.push((p, m.clone()));
            } else if let Ok(m) = fs::metadata(root.join(&p))
                && m.is_file()
            {
                existing.push((p, m));
            }
        }
        if !existing.is_empty() {
            return existing;
        }
    }
    all_files.to_vec()
}

/// Computes a salt over compiler/linter environment flags + `.venv` state + `ztest` version so
/// toggling `RUSTFLAGS="-D warnings"` or switching `.venv` invalidates stale `PASS` stamps!
fn checker_env_salt(root: &Path) -> u64 {
    let mut acc = CommutativeHash128::default();
    acc.insert_kv(b"ztest_ver", env!("CARGO_PKG_VERSION").as_bytes());
    for var in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CLIPPY_CONF_DIR",
        "PYTHONPATH",
        "VIRTUAL_ENV",
        "RUFF_ISOLATED",
        "NODE_OPTIONS",
        "GOFLAGS",
        "GOOS",
        "GOARCH",
        "CGO_ENABLED",
    ] {
        if let Some(val) = env::var_os(var) {
            acc.insert_kv(var.as_bytes(), val.as_encoded_bytes());
        }
    }
    if let Ok(m) = fs::metadata(root.join(".venv").join("pyvenv.cfg")) {
        acc.insert_kv(b"pyvenv_len", &m.len().to_le_bytes());
    }
    let h128 = acc.finish(0x4348_4543_4b53_414c);
    (h128 as u64) ^ ((h128 >> 64) as u64)
}

#[allow(clippy::too_many_arguments)]
fn append_stamp_preamble(
    buf: &mut Vec<u8>,
    root: &Path,
    all_files: &[(String, fs::Metadata)],
    config_files: &[&str],
    env_salt: u64,
    tool_bin: Option<&Path>,
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) {
    buf.extend_from_slice(&env_salt.to_le_bytes());
    if let Some(tb) = tool_bin
        && let Ok(m) = fs::metadata(tb)
    {
        buf.extend_from_slice(&m.len().to_le_bytes());
        if let Ok(mt) = m.modified()
            && let Ok(dur) = mt.duration_since(std::time::UNIX_EPOCH)
        {
            buf.extend_from_slice(&dur.as_nanos().to_le_bytes());
        }
    }
    // Root config files (including dotfiles like `.ruff.toml`, `.clippy.toml`, `.oxlintrc.json`, `.sqruff`)
    for cfg in config_files {
        let p = root.join(cfg);
        if let Ok(m) = fs::metadata(&p)
            && let Some((bh, _)) = stat_cache.resolve_blob(cfg, &p, &m, now_sec)
        {
            buf.extend_from_slice(cfg.as_bytes());
            buf.extend_from_slice(&bh.to_le_bytes());
        }
    }
    // Nested workspace manifests & lockfiles (`crates/*/Cargo.toml`, `packages/*/tsconfig.json`, etc.)
    for (rel, m) in all_files {
        if !rel.contains('/') {
            continue;
        }
        let base = rel.rsplit('/').next().unwrap_or(rel);
        if config_files.contains(&base) {
            let p = root.join(rel);
            if let Some((bh, _)) = stat_cache.resolve_blob(rel, &p, m, now_sec) {
                buf.extend_from_slice(rel.as_bytes());
                buf.extend_from_slice(&bh.to_le_bytes());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn hash_lang_tree(
    root: &Path,
    all_files: &[(String, fs::Metadata)],
    lang: Lang,
    config_files: &[&str],
    env_salt: u64,
    tool_bin: Option<&Path>,
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> u64 {
    let mut buf = Vec::with_capacity(4096);
    append_stamp_preamble(
        &mut buf,
        root,
        all_files,
        config_files,
        env_salt,
        tool_bin,
        stat_cache,
        now_sec,
    );
    for (rel, m) in all_files {
        if detect_file_lang(rel) == Some(lang) {
            let p = root.join(rel);
            if let Some((bh, _)) = stat_cache.resolve_blob(rel, &p, m, now_sec) {
                buf.extend_from_slice(rel.as_bytes());
                buf.extend_from_slice(&bh.to_le_bytes());
            }
        }
    }
    fast_hash64(&buf)
}

#[allow(clippy::too_many_arguments)]
fn hash_specific_files(
    root: &Path,
    all_files: &[(String, fs::Metadata)],
    rel_files: &[(String, fs::Metadata)],
    config_files: &[&str],
    env_salt: u64,
    tool_bin: Option<&Path>,
    stat_cache: &mut WorktreeStatCache,
    now_sec: i64,
) -> u64 {
    let mut buf = Vec::with_capacity(rel_files.len() * 32 + 256);
    append_stamp_preamble(
        &mut buf,
        root,
        all_files,
        config_files,
        env_salt,
        tool_bin,
        stat_cache,
        now_sec,
    );
    for (rel, m) in rel_files {
        let p = root.join(rel);
        if let Some((bh, _)) = stat_cache.resolve_blob(rel, &p, m, now_sec) {
            buf.extend_from_slice(rel.as_bytes());
            buf.extend_from_slice(&bh.to_le_bytes());
        }
    }
    fast_hash64(&buf)
}
