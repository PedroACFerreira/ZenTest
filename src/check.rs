//! `ztest check`: Unified cross-worktree incremental pre-flight gate (`cargo clippy`/`check`,
//! `ruff` + `ty`, `oxlint`, `sqruff`, `go vet`) backed by content-addressed `ZTESTCHK` stamps.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    io::Write,
    path::Path,
    time::Instant,
};

use crate::{
    auth::{fast_hash64, fnv1a_128, mix64},
    cache::{CheckStampStore, WorkspaceIdentity},
    cli::RunnerKind,
    distill::run_distilled_command,
    select::{CargoPkg, RepoGraph, build_or_load_repo_graph, owning_cargo_pkg, parent_dir_rel},
    sys::read_bounded_regular_file,
    wrapper::{parse_seen_bins_env, resolve_real_tool_binary},
};

pub(crate) fn run_incremental_check(force_all: bool, explicit_paths: &[OsString]) -> i32 {
    let t0 = Instant::now();
    let Some(ws) = WorkspaceIdentity::resolve(None) else {
        let _ = writeln!(std::io::stderr(), "ztest check: cannot resolve workspace directory");
        return 1;
    };

    let graph = build_or_load_repo_graph(&ws);
    let mut store = CheckStampStore::load(&ws);
    let seen_bins = parse_seen_bins_env();

    let path_filters: Vec<String> = explicit_paths
        .iter()
        .map(|p| {
            let pb = Path::new(p);
            if pb.is_absolute()
                && let Ok(rel) = pb.strip_prefix(&ws.worktree_root)
            {
                return rel.to_string_lossy().replace('\\', "/");
            }
            p.to_string_lossy().trim_start_matches("./").replace('\\', "/")
        })
        .collect();

    let matches_filter = |rel: &str| -> bool {
        path_filters.is_empty()
            || path_filters.iter().any(|f| rel == f || rel.starts_with(&format!("{f}/")))
    };

    if !path_filters.is_empty() && !graph.all_discovered.iter().any(|p| matches_filter(p)) {
        let _ = writeln!(
            std::io::stderr(),
            "ztest check: no workspace files matched path filter {:?}",
            path_filters
        );
        return 2;
    }

    let mut overall_rc = 0i32;
    let mut cached_hits = 0usize;
    let mut checked_units = 0usize;
    let mut store_dirty = false;
    let mut any_tool_found = false;

    // 1. Rust: `cargo clippy` (fallback `cargo check`) per uncached Cargo package
    let rust_matches = path_filters.is_empty()
        || graph
            .all_discovered
            .iter()
            .any(|p| matches_filter(p) && (p.ends_with(".rs") || p.ends_with("Cargo.toml")));

    if graph.stacks.has_rust
        && rust_matches
        && let Some((cargo_bin, next_seen)) =
            resolve_real_tool_binary("cargo", &seen_bins, Some(&ws.worktree_root), true)
    {
        any_tool_found = true;
        let has_clippy =
            resolve_real_tool_binary("cargo-clippy", &seen_bins, Some(&ws.worktree_root), true)
                .is_some();
        let sub = if has_clippy { "clippy" } else { "check" };
        let cfg_hash = hash_files_list(
            &ws.worktree_root,
            &[
                "Cargo.toml",
                "Cargo.lock",
                "clippy.toml",
                ".clippy.toml",
                "rust-toolchain.toml",
                "rust-toolchain",
                ".cargo/config.toml",
                ".cargo/config",
            ],
        ) ^ hash_bin_identity(&cargo_bin, sub.as_bytes());

        let pkg_hashes = compute_cargo_pkg_hashes(&ws.worktree_root, &graph);
        let mut dirty_pkgs = Vec::new();
        let mut pending_stamps = Vec::new();

        for pkg in &graph.stacks.cargo_packages {
            if !path_filters.is_empty()
                && !pkg.rel_dir.is_empty()
                && !path_filters.iter().any(|f| {
                    pkg.rel_dir == *f
                        || pkg.rel_dir.starts_with(&format!("{f}/"))
                        || f.starts_with(&format!("{}/", pkg.rel_dir))
                })
            {
                continue;
            }
            let th = pkg_hashes.get(&pkg.rel_dir).copied().unwrap_or(0);
            let stamp = make_stamp(cfg_hash, th);
            if !force_all && !graph.capped_or_oversize && store.contains(stamp) {
                cached_hits += 1;
            } else {
                dirty_pkgs.push(pkg.name.clone());
                pending_stamps.push(stamp);
            }
        }

        if !dirty_pkgs.is_empty() {
            checked_units += dirty_pkgs.len();
            let mut args = vec![OsString::from(sub), OsString::from("--all-targets")];
            if dirty_pkgs.len() < graph.stacks.cargo_packages.len() {
                for p in &dirty_pkgs {
                    args.push(OsString::from("-p"));
                    args.push(OsString::from(p));
                }
            }
            let out = run_distilled_command(
                &cargo_bin,
                sub,
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::CargoCheck,
            );
            if out.exit_code == 0 && !graph.capped_or_oversize {
                for st in pending_stamps {
                    store.insert(st);
                    store_dirty = true;
                }
            } else if out.exit_code != 0 && overall_rc == 0 {
                overall_rc = out.exit_code;
            }
        }
    }

    // 2. Python: `ruff check` (per-file AST) + `ty check` (transitive import closure)
    let mut py_files: Vec<String> = graph
        .files
        .iter()
        .filter(|(p, f)| f.lang == 2 && matches_filter(p))
        .map(|(p, _)| p.clone())
        .collect();
    py_files.sort();

    if !py_files.is_empty() {
        let mut py_cfg_rels: Vec<&str> = vec![
            "pyproject.toml",
            "ruff.toml",
            ".ruff.toml",
            "ty.toml",
            "setup.cfg",
            "uv.lock",
            "poetry.lock",
            "requirements.txt",
            "requirements-dev.txt",
            ".venv/pyvenv.cfg",
        ];
        for d in &graph.all_discovered {
            let fname = Path::new(d).file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                fname,
                "pyproject.toml"
                    | "ruff.toml"
                    | ".ruff.toml"
                    | "ty.toml"
                    | "uv.lock"
                    | "poetry.lock"
                    | "requirements.txt"
            ) {
                py_cfg_rels.push(d.as_str());
            }
        }
        py_cfg_rels.sort_unstable();
        py_cfg_rels.dedup();
        let py_cfg_hash = hash_files_list(&ws.worktree_root, &py_cfg_rels);

        // 2a. `ruff check`
        if let Some((ruff_bin, next_seen)) =
            resolve_real_tool_binary("ruff", &seen_bins, Some(&ws.worktree_root), true)
        {
            any_tool_found = true;
            let tool_h = py_cfg_hash ^ hash_bin_identity(&ruff_bin, b"ruff-check");
            let mut uncached = Vec::new();
            let mut stamps = Vec::new();
            for mut_p in &py_files {
                let bh = graph.files.get(mut_p).map_or(0, |f| f.blob_hash);
                let st = make_stamp(tool_h, mix64(bh) ^ fast_hash64(mut_p.as_bytes()));
                if !force_all && !graph.capped_or_oversize && store.contains(st) {
                    cached_hits += 1;
                } else {
                    uncached.push(mut_p.clone());
                    stamps.push(st);
                }
            }
            if !uncached.is_empty() {
                checked_units += uncached.len();
                let mut args = vec![OsString::from("check")];
                for f in &uncached {
                    args.push(OsString::from(f));
                }
                let out = run_distilled_command(
                    &ruff_bin,
                    "ruff",
                    &args,
                    Some(&ws.worktree_root),
                    &next_seen,
                    RunnerKind::PythonCheck,
                );
                if out.exit_code == 0 && !graph.capped_or_oversize {
                    for st in stamps {
                        store.insert(st);
                        store_dirty = true;
                    }
                } else if out.exit_code != 0 && overall_rc == 0 {
                    overall_rc = out.exit_code;
                }
            }
        }

        // 2b. `ty check` (cross-file typechecker -> hashes transitive forward imports!)
        if let Some((ty_bin, next_seen)) =
            resolve_real_tool_binary("ty", &seen_bins, Some(&ws.worktree_root), true)
        {
            any_tool_found = true;
            let tool_h = py_cfg_hash ^ hash_bin_identity(&ty_bin, b"ty-check");
            let mut uncached = Vec::new();
            let mut stamps = Vec::new();
            for p in &py_files {
                let dep_h = transitive_forward_blob_hash(&graph, p);
                let st = make_stamp(tool_h, dep_h);
                if !force_all && !graph.capped_or_oversize && store.contains(st) {
                    cached_hits += 1;
                } else {
                    uncached.push(p.clone());
                    stamps.push(st);
                }
            }
            if !uncached.is_empty() {
                checked_units += uncached.len();
                let mut args = vec![OsString::from("check")];
                for f in &uncached {
                    args.push(OsString::from(f));
                }
                let out = run_distilled_command(
                    &ty_bin,
                    "ty",
                    &args,
                    Some(&ws.worktree_root),
                    &next_seen,
                    RunnerKind::PythonCheck,
                );
                if out.exit_code == 0 && !graph.capped_or_oversize {
                    for st in stamps {
                        store.insert(st);
                        store_dirty = true;
                    }
                } else if out.exit_code != 0 && overall_rc == 0 {
                    overall_rc = out.exit_code;
                }
            }
        }
    }

    // 3. JS/TS: `oxlint`
    let mut js_files: Vec<String> = graph
        .files
        .iter()
        .filter(|(p, f)| f.lang == 3 && matches_filter(p))
        .map(|(p, _)| p.clone())
        .collect();
    js_files.sort();

    if !js_files.is_empty()
        && let Some((ox_bin, next_seen)) =
            resolve_real_tool_binary("oxlint", &seen_bins, Some(&ws.worktree_root), true)
    {
        any_tool_found = true;
        let mut js_cfg_rels: Vec<&str> = vec![
            "package.json",
            ".oxlintrc.json",
            "oxlint.json",
            "tsconfig.json",
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "bun.lock",
        ];
        for d in &graph.all_discovered {
            let fname = Path::new(d).file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                fname,
                "package.json"
                    | ".oxlintrc.json"
                    | "oxlint.json"
                    | "tsconfig.json"
                    | "pnpm-lock.yaml"
                    | "package-lock.json"
            ) {
                js_cfg_rels.push(d.as_str());
            }
        }
        js_cfg_rels.sort_unstable();
        js_cfg_rels.dedup();
        let js_cfg = hash_files_list(&ws.worktree_root, &js_cfg_rels)
            ^ hash_bin_identity(&ox_bin, b"oxlint");
        let mut uncached = Vec::new();
        let mut stamps = Vec::new();
        for p in &js_files {
            let bh = graph.files.get(p).map_or(0, |f| f.blob_hash);
            let st = make_stamp(js_cfg, mix64(bh) ^ fast_hash64(p.as_bytes()));
            if !force_all && !graph.capped_or_oversize && store.contains(st) {
                cached_hits += 1;
            } else {
                uncached.push(p.clone());
                stamps.push(st);
            }
        }
        if !uncached.is_empty() {
            checked_units += uncached.len();
            let args: Vec<OsString> = uncached.iter().map(OsString::from).collect();
            let out = run_distilled_command(
                &ox_bin,
                "oxlint",
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::JsCheck,
            );
            if out.exit_code == 0 && !graph.capped_or_oversize {
                for st in stamps {
                    store.insert(st);
                    store_dirty = true;
                }
            } else if out.exit_code != 0 && overall_rc == 0 {
                overall_rc = out.exit_code;
            }
        }
    }

    // 4. SQL: `sqruff lint`
    let mut sql_files: Vec<String> =
        graph.sql_files.iter().filter(|p| matches_filter(p)).cloned().collect();
    sql_files.sort();
    if !sql_files.is_empty()
        && let Some((sq_bin, next_seen)) =
            resolve_real_tool_binary("sqruff", &seen_bins, Some(&ws.worktree_root), true)
    {
        any_tool_found = true;
        let sq_cfg = hash_files_list(&ws.worktree_root, &[".sqruff", "pyproject.toml"])
            ^ hash_bin_identity(&sq_bin, b"sqruff");
        let mut uncached = Vec::new();
        let mut stamps = Vec::new();
        for p in &sql_files {
            let full = ws.worktree_root.join(p);
            let fh = hash_single_file_or_meta(&full, p, 2 * 1024 * 1024);
            let st = make_stamp(sq_cfg, fh);
            if !force_all
                && !graph.capped_or_oversize
                && read_bounded_regular_file(&full, 2 * 1024 * 1024).is_ok()
                && store.contains(st)
            {
                cached_hits += 1;
            } else {
                uncached.push(p.clone());
                stamps.push(st);
            }
        }
        if !uncached.is_empty() {
            checked_units += uncached.len();
            let mut args = vec![OsString::from("lint")];
            for f in &uncached {
                args.push(OsString::from(f));
            }
            let out = run_distilled_command(
                &sq_bin,
                "sqruff",
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::Generic,
            );
            if out.exit_code == 0 && !graph.capped_or_oversize {
                for st in stamps {
                    store.insert(st);
                    store_dirty = true;
                }
            } else if out.exit_code != 0 && overall_rc == 0 {
                overall_rc = out.exit_code;
            }
        }
    }

    // 5. Go: `go vet`
    if graph.stacks.has_go
        && let Some((go_bin, next_seen)) =
            resolve_real_tool_binary("go", &seen_bins, Some(&ws.worktree_root), true)
    {
        any_tool_found = true;
        let go_cfg =
            hash_files_list(&ws.worktree_root, &["go.mod", "go.sum", "go.work", "go.work.sum"])
                ^ hash_bin_identity(&go_bin, b"go-vet");
        let mut all_pkg_files: HashMap<String, Vec<&str>> = HashMap::new();
        let mut matched_pkg_dirs: HashSet<String> = HashSet::new();
        for (p, f) in &graph.files {
            if f.lang == 4 {
                let dir = parent_dir_rel(p);
                if matches_filter(p) {
                    matched_pkg_dirs.insert(dir.clone());
                }
                all_pkg_files.entry(dir).or_default().push(p.as_str());
            }
        }
        let mut uncached_pkgs = Vec::new();
        let mut stamps = Vec::new();
        let mut sorted_pkgs: Vec<_> =
            all_pkg_files.into_iter().filter(|(dir, _)| matched_pkg_dirs.contains(dir)).collect();
        sorted_pkgs.sort_by(|a, b| a.0.cmp(&b.0));
        for (dir, mut flist) in sorted_pkgs {
            flist.sort_unstable();
            let mut ph = fast_hash64(dir.as_bytes());
            for rel_p in flist {
                let dep_h = transitive_forward_blob_hash(&graph, rel_p);
                ph = mix64(ph.wrapping_add(dep_h));
            }
            let st = make_stamp(go_cfg, ph);
            if !force_all && !graph.capped_or_oversize && store.contains(st) {
                cached_hits += 1;
            } else {
                uncached_pkgs.push(if dir.is_empty() { ".".into() } else { format!("./{dir}") });
                stamps.push(st);
            }
        }
        if !uncached_pkgs.is_empty() {
            checked_units += uncached_pkgs.len();
            let mut args = vec![OsString::from("vet")];
            for pkg in &uncached_pkgs {
                args.push(OsString::from(pkg));
            }
            let out = run_distilled_command(
                &go_bin,
                "go",
                &args,
                Some(&ws.worktree_root),
                &next_seen,
                RunnerKind::GoCheck,
            );
            if out.exit_code == 0 && !graph.capped_or_oversize {
                for st in stamps {
                    store.insert(st);
                    store_dirty = true;
                }
            } else if out.exit_code != 0 && overall_rc == 0 {
                overall_rc = out.exit_code;
            }
        }
    }

    if store_dirty {
        store.save(&ws);
    }
    if cached_hits > 0 {
        crate::stats::record_check_cache_hits(cached_hits as u64);
    }

    if !any_tool_found {
        let _ = writeln!(
            std::io::stderr(),
            "ztest check: no supported checkers found on PATH for {}",
            ws.worktree_root.display()
        );
        return 2;
    }

    if checked_units == 0 && overall_rc == 0 {
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let _ = writeln!(
            std::io::stdout(),
            "PASS ztest check: {cached_hits} clean stamp(s) verified from cross-worktree cache in {ms:.2}ms"
        );
    }
    overall_rc
}

#[inline]
fn make_stamp(hi: u64, lo: u64) -> u128 {
    ((mix64(hi) as u128) << 64) | (mix64(lo) as u128)
}

fn hash_bin_identity(bin: &Path, salt: &[u8]) -> u64 {
    let mut acc = Vec::with_capacity(128);
    acc.extend_from_slice(salt);
    acc.extend_from_slice(bin.as_os_str().as_encoded_bytes());
    if let Ok(m) = fs::metadata(bin) {
        acc.extend_from_slice(&m.len().to_le_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            acc.extend_from_slice(&(m.mtime() as u64).to_le_bytes());
            acc.extend_from_slice(&(m.mtime_nsec() as u64).to_le_bytes());
            acc.extend_from_slice(&m.ino().to_le_bytes());
        }
        #[cfg(not(unix))]
        if let Ok(mt) = m.modified()
            && let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH)
        {
            acc.extend_from_slice(&d.as_nanos().to_le_bytes());
        }
    }
    fnv1a_128(&acc) as u64
}

fn hash_single_file_or_meta(full: &Path, rel_label: &str, max_bytes: usize) -> u64 {
    let key_h = fast_hash64(rel_label.as_bytes());
    if let Ok(bytes) = read_bounded_regular_file(full, max_bytes) {
        mix64(fast_hash64(&bytes) ^ key_h ^ 0x1111_2222_3333_4444)
    } else if let Ok(m) = fs::symlink_metadata(full) {
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0u64, |d| d.as_nanos() as u64);
        mix64(key_h ^ m.len() ^ mtime_ns ^ 0xaaaa_bbbb_cccc_dddd)
    } else {
        // Explicit ABSENT sentinel so deleting a config file invalidates the old stamp!
        mix64(key_h ^ 0xdead_beef_cafe_f00d)
    }
}

fn hash_files_list(root: &Path, rels: &[&str]) -> u64 {
    let mut h = 0x517c_c1b7_2722_0a95u64;
    for r in rels {
        let fh = hash_single_file_or_meta(&root.join(r), r, 1024 * 1024);
        h = mix64(h.wrapping_add(fh));
    }
    h
}

fn transitive_forward_blob_hash(graph: &RepoGraph, start: &str) -> u64 {
    let mut visited = HashSet::new();
    let mut q = VecDeque::from([start.to_string()]);
    visited.insert(start.to_string());
    let mut nodes = Vec::new();
    while let Some(cur) = q.pop_front() {
        let bh = graph.files.get(&cur).map_or(0x9999_8888_7777_6666, |f| f.blob_hash);
        nodes.push((cur.clone(), bh));
        if let Some(deps) = graph.forward_deps.get(&cur) {
            for d in deps {
                if visited.insert(d.clone()) {
                    q.push_back(d.clone());
                }
            }
        }
    }
    nodes.sort_by(|a, b| a.0.cmp(&b.0));
    let mut combined = fast_hash64(start.as_bytes());
    for (p, bh) in nodes {
        combined = mix64(combined.wrapping_add(mix64(bh ^ fast_hash64(p.as_bytes()))));
    }
    combined
}

fn compute_cargo_pkg_hashes(root: &Path, graph: &RepoGraph) -> HashMap<String, u64> {
    let mut direct_by_dir: HashMap<String, u64> = HashMap::new();
    for pkg in &graph.stacks.cargo_packages {
        let mut h = fast_hash64(pkg.name.as_bytes()) ^ fast_hash64(pkg.rel_dir.as_bytes());
        let pkg_toml = if pkg.rel_dir.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{}/Cargo.toml", pkg.rel_dir)
        };
        h = mix64(h.wrapping_add(hash_single_file_or_meta(
            &root.join(&pkg_toml),
            &pkg_toml,
            256 * 1024,
        )));

        let build_rs = if pkg.rel_dir.is_empty() {
            "build.rs".to_string()
        } else {
            format!("{}/build.rs", pkg.rel_dir)
        };
        h = mix64(h.wrapping_add(hash_single_file_or_meta(
            &root.join(&build_rs),
            &build_rs,
            256 * 1024,
        )));

        // Deterministic sorted fold over all files owned by this Cargo package (not a parent workspace root!)
        let mut owned_files: Vec<&str> = graph
            .all_discovered
            .iter()
            .filter(|rel| {
                owning_cargo_pkg(&graph.stacks.cargo_packages, rel)
                    .is_some_and(|owner| owner.rel_dir == pkg.rel_dir)
            })
            .map(String::as_str)
            .collect();
        owned_files.sort_unstable();

        for rel in owned_files {
            let fh = if let Some(facts) = graph.files.get(rel) {
                mix64(facts.blob_hash ^ fast_hash64(rel.as_bytes()))
            } else {
                hash_single_file_or_meta(&root.join(rel), rel, 512 * 1024)
            };
            h = mix64(h.wrapping_add(fh));
        }
        direct_by_dir.insert(pkg.rel_dir.clone(), h);
    }

    // Fold local path dependency hashes transitively
    let by_name: HashMap<&str, &CargoPkg> =
        graph.stacks.cargo_packages.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut out = HashMap::new();
    for pkg in &graph.stacks.cargo_packages {
        let mut acc = direct_by_dir.get(&pkg.rel_dir).copied().unwrap_or(0);
        let mut seen = HashSet::from([pkg.name.as_str()]);
        let mut q = VecDeque::from([pkg.name.as_str()]);
        while let Some(c) = q.pop_front() {
            if let Some(cp) = by_name.get(c) {
                for dep in &cp.local_deps {
                    if seen.insert(dep.as_str()) {
                        let dep_h = by_name
                            .get(dep.as_str())
                            .and_then(|dp| direct_by_dir.get(&dp.rel_dir))
                            .copied()
                            .unwrap_or(0);
                        acc = mix64(acc.wrapping_add(dep_h));
                        q.push_back(dep.as_str());
                    }
                }
            }
        }
        out.insert(pkg.rel_dir.clone(), acc);
    }
    out
}
