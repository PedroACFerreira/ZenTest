//! Operational subcommands: `ztest log`, `ztest --verify`, `ztest --cache`, `ztest --doctor`,
//! `ztest --bench [DIR]`, and `ztest --completions`.

use std::{
    collections::VecDeque,
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    cache::{WorkspaceIdentity, clear_all_caches, enforce_runs_gc_bridge, inspect_cache},
    cli::{LineSpec, RunnerKind, detect_runner, prepare_distilled_args},
    distill::{StreamDistillEngine, format_thousands, run_distilled_command_no_sf},
    simd::sanitize_line,
    stats::json_escape,
    sys::{cache_v1_dir_ref, runs_dir_ref, write_fixed_1dp, write_fixed_2dp},
    wrapper::{DEFAULT_WRAPPER_TOOLS, is_stock_binary_meta, resolve_real_tool},
};

#[cold]
pub(crate) fn run_log_viewer(
    selector: Option<&str>,
    grep: Option<&str>,
    lines: Option<LineSpec>,
    path_only: bool,
) -> i32 {
    let Some(dir) = runs_dir_ref() else {
        eprintln!("ztest log: cache directory unavailable");
        return 1;
    };
    let path = match resolve_run_log_path(dir, selector) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("ztest log: {msg}");
            return 1;
        }
    };
    if path_only {
        let _ = writeln!(io::stdout().lock(), "{}", path.display());
        return 0;
    }
    let Ok(file) = File::open(&path) else {
        eprintln!("ztest log: failed to read `{}`", path.display());
        return 1;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut out = io::stdout().lock();
    let mut raw_buf = Vec::with_capacity(1024);

    if let Some(LineSpec::Tail(n)) = lines {
        let mut ring: VecDeque<String> = VecDeque::with_capacity(n.min(4096));
        while reader.read_until(b'\n', &mut raw_buf).unwrap_or(0) > 0 {
            let trimmed = raw_buf
                .strip_suffix(b"\r\n")
                .or_else(|| raw_buf.strip_suffix(b"\n"))
                .unwrap_or(&raw_buf);
            let line = String::from_utf8_lossy(trimmed);
            if grep.is_none_or(|pat| line.contains(pat)) && n > 0 {
                if ring.len() == n {
                    let mut slot = ring.pop_front().unwrap();
                    slot.clear();
                    slot.push_str(&line);
                    ring.push_back(slot);
                } else {
                    ring.push_back(line.into_owned());
                }
            }
            raw_buf.clear();
        }
        for l in ring {
            if writeln!(out, "{l}").is_err() {
                break;
            }
        }
        return 0;
    }

    let mut match_idx = 0usize;
    while reader.read_until(b'\n', &mut raw_buf).unwrap_or(0) > 0 {
        let trimmed = raw_buf
            .strip_suffix(b"\r\n")
            .or_else(|| raw_buf.strip_suffix(b"\n"))
            .unwrap_or(&raw_buf);
        let line = String::from_utf8_lossy(trimmed);
        if grep.is_none_or(|pat| line.contains(pat)) {
            match_idx += 1;
            let in_range = match lines {
                Some(LineSpec::Range(s, e)) => match_idx >= s && match_idx <= e,
                _ => true,
            };
            if in_range && writeln!(out, "{line}").is_err() {
                break;
            }
            if matches!(lines, Some(LineSpec::Range(_, e)) if match_idx >= e) {
                break;
            }
        }
        raw_buf.clear();
    }
    0
}

fn is_safe_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn read_validated_ptr(ptr: &Path, label: &str) -> Result<String, String> {
    let raw = fs::read_to_string(ptr).map_err(|_| format!("unreadable `{label}` pointer"))?;
    let id = raw.trim_ascii();
    if !is_safe_run_id(id) {
        return Err(format!("refusing unsafe run id in `{label}`: `{id}`"));
    }
    Ok(id.to_string())
}

fn resolve_run_log_path(dir: &Path, selector: Option<&str>) -> Result<PathBuf, String> {
    let sel = selector.unwrap_or("latest");
    if sel == "latest" {
        let global_ptr = dir.join("latest");
        let global_id = global_ptr
            .exists()
            .then(|| read_validated_ptr(&global_ptr, "runs/latest"))
            .transpose()?;
        if let Some(ws) = WorkspaceIdentity::resolve(None) {
            let wt_ptr = dir.join(format!("latest.{}", ws.worktree_id));
            if wt_ptr.exists() {
                let id = read_validated_ptr(&wt_ptr, "worktree latest")?;
                let p = dir.join(format!("{id}.log"));
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
        if let Some(id) = global_id {
            let p = dir.join(format!("{id}.log"));
            return if p.is_file() {
                Ok(p)
            } else {
                Err(format!("raw log `{}` no longer exists", p.display()))
            };
        }
        let rd = fs::read_dir(dir).map_err(|_| format!("no raw logs in {}", dir.display()))?;
        return rd
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("log"))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .map(|e| e.path())
            .ok_or_else(|| format!("no raw logs found in {}", dir.display()));
    }
    if !is_safe_run_id(sel) {
        return Err(format!("invalid run selector `{sel}`"));
    }
    let exact = dir.join(format!("{sel}.log"));
    if exact.is_file() {
        return Ok(exact);
    }
    let rd = fs::read_dir(dir).map_err(|_| format!("no raw logs in {}", dir.display()))?;
    rd.flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| stem.starts_with(sel))
                && p.extension().and_then(|x| x.to_str()) == Some("log")
        })
        .ok_or_else(|| format!("no raw log matching `{sel}` in {}", dir.display()))
}

#[cold]
pub(crate) fn run_verify_audit(cmd_and_args: &[OsString]) -> i32 {
    if let Some((cmd_os, args)) = cmd_and_args.split_first() {
        let tool_name = cmd_os.to_string_lossy();
        let resolved = match resolve_real_tool(&tool_name) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                return 127;
            }
        };
        let kind = detect_runner(&tool_name, args);
        let final_args = prepare_distilled_args(&tool_name, args, kind);
        let out = run_distilled_command_no_sf(
            &resolved.path,
            &tool_name,
            &final_args,
            None,
            &resolved.next_seen,
            kind,
        );
        if let (Some(dir), Some(rid)) = (runs_dir_ref(), out.run_id.as_deref()) {
            let log_path = dir.join(format!("{rid}.log"));
            let raw_bytes = match fs::read(&log_path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("ztest verify failed: read {}: {e}", log_path.display());
                    return if out.exit_code != 0 { out.exit_code } else { 1 };
                }
            };
            if let Err(msg) = audit_log_bytes(&raw_bytes, kind, out.exit_code) {
                eprintln!("ztest verify failed: {msg}");
                return if out.exit_code != 0 { out.exit_code } else { 1 };
            }
            eprintln!(
                "ztest verify ok: exit={} raw={}B -> distilled={}B (log={})",
                out.exit_code,
                out.raw_bytes,
                out.distilled_bytes,
                log_path.display()
            );
        } else {
            eprintln!("ztest verify ok: exit={}", out.exit_code);
        }
        return out.exit_code;
    }

    let Some(dir) = runs_dir_ref() else {
        eprintln!("ztest --verify: runs directory unavailable");
        return 1;
    };
    let path = match resolve_run_log_path(dir, None) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("ztest --verify: {e}");
            return 1;
        }
    };
    let Ok(raw_bytes) = fs::read(&path) else {
        eprintln!("ztest --verify: failed to read {}", path.display());
        return 1;
    };
    let kind = infer_runner_from_raw(&raw_bytes);
    match audit_log_bytes(&raw_bytes, kind, 1) {
        Ok((raw_len, dist_len, crit_cnt)) => {
            eprintln!(
                "ztest verify ok: {} ({raw_len} B raw -> {dist_len} B distilled; {crit_cnt}/{crit_cnt} critical failure lines preserved)",
                path.display()
            );
            0
        }
        Err(msg) => {
            eprintln!("FAIL ztest --verify: {msg}");
            1
        }
    }
}

fn audit_log_bytes(
    raw_bytes: &[u8],
    kind: RunnerKind,
    exit_code: i32,
) -> Result<(usize, usize, usize), String> {
    let mut engine = StreamDistillEngine::new(kind);
    engine.feed_chunk(false, raw_bytes);
    let sim_exit = i32::from(exit_code != 0);
    let distilled = engine.finish_and_format(sim_exit, kind.label("verify"), Duration::ZERO, None);

    if sim_exit != 0 {
        let (mut scratch, mut critical_lines) = (Vec::with_capacity(1024), Vec::new());
        for raw_line in raw_bytes.split(|&b| b == b'\n') {
            let s = String::from_utf8_lossy(sanitize_line(raw_line, true, &mut scratch));
            let t = s.trim_ascii();
            if is_critical_failure_signal(t) {
                critical_lines.push(t.to_string());
            }
        }
        for sig in &critical_lines {
            if !distilled.contains(sig.as_str()) {
                return Err(format!("missing critical failure line: `{sig}`"));
            }
        }
        return Ok((raw_bytes.len(), distilled.len(), critical_lines.len()));
    }
    Ok((raw_bytes.len(), distilled.len(), 0))
}

fn infer_runner_from_raw(raw: &[u8]) -> RunnerKind {
    let sample = String::from_utf8_lossy(&raw[..raw.len().min(16_384)]);
    if sample.contains("test session starts")
        || sample.contains("=== FAILURES ===")
        || sample.contains("=== ERRORS ===")
        || sample.contains("short test summary info")
    {
        RunnerKind::Pytest
    } else if sample.contains("=== RUN ") || sample.contains("--- FAIL:") {
        RunnerKind::GoTest
    } else if sample.contains("RUN  v") || sample.contains("Test Suites:") {
        RunnerKind::Vitest
    } else if sample.contains("PASS [") || sample.contains("FAIL [") || sample.contains("Summary [")
    {
        RunnerKind::CargoNextest
    } else if ["running ", "error[E", "Compiling "].iter().any(|k| sample.contains(k)) {
        RunnerKind::CargoTest
    } else {
        RunnerKind::Generic
    }
}

fn is_critical_failure_signal(t: &str) -> bool {
    !t.is_empty()
        && ((t.starts_with("error[E") && t.contains("]:"))
            || (t.starts_with("thread '") && t.contains(" panicked at "))
            || (t.starts_with("E   ") && t.len() > 5)
            || t.starts_with("--- FAIL: ")
            || (t.starts_with("FAILED ") && t.contains("::")))
}

#[cold]
pub(crate) fn run_cache_command(gc: bool, clear: bool, json: bool) -> i32 {
    let mut stdout = io::stdout().lock();
    if clear {
        let (files, bytes) = clear_all_caches();
        if json {
            let _ = writeln!(stdout, "{{\"cleared_files\":{files},\"reclaimed_bytes\":{bytes}}}");
        } else {
            let _ = writeln!(
                stdout,
                "cleared {files} cache/log files ({} B reclaimed)",
                format_thousands(bytes)
            );
        }
        return 0;
    }
    if gc {
        let (removed, bytes) = enforce_runs_gc_bridge();
        if json {
            let _ =
                writeln!(stdout, "{{\"gc_removed_files\":{removed},\"reclaimed_bytes\":{bytes}}}");
        } else {
            let _ = writeln!(
                stdout,
                "gc swept {removed} expired log/temp files ({} B reclaimed)",
                format_thousands(bytes)
            );
        }
        return 0;
    }
    let Some(s) = inspect_cache() else {
        eprintln!("ztest --cache: cache directory unavailable");
        return 1;
    };
    if json {
        let _ = writeln!(
            stdout,
            "{{\"root\":\"{}\",\"index_files\":{},\"check_files\":{},\"cofail_files\":{},\"state_files\":{},\"run_logs\":{},\"total_bytes\":{}}}",
            json_escape(&s.root.to_string_lossy()),
            s.index_files,
            s.check_files,
            s.cofail_files,
            s.state_files,
            s.run_logs,
            s.total_bytes
        );
    } else {
        let mut mib = String::with_capacity(12);
        write_fixed_2dp(&mut mib, ((s.total_bytes as u128) * 100 / (1024 * 1024)) as u64);
        let _ = writeln!(
            stdout,
            "ZenTest Cache ({}):\n  Shared cross-worktree: {} import idx, {} check stamps, {} co-failure matrices\n  Per-worktree & logs:   {} worktree state files, {} raw spillover logs\n  Total disk usage:      {mib} MiB",
            s.root.display(),
            s.index_files,
            s.check_files,
            s.cofail_files,
            s.state_files,
            s.run_logs
        );
    }
    0
}

#[cold]
pub(crate) fn run_doctor(json: bool) -> i32 {
    let probes = [
        "cargo",
        "cargo-nextest",
        "uv",
        "pytest",
        "ruff",
        "ty",
        "vitest",
        "jest",
        "oxlint",
        "tsc",
        "go",
        "sqruff",
        "git",
    ];
    let mut found = Vec::new();
    for tool in probes {
        if let Ok(res) = resolve_real_tool(tool) {
            let stock = is_stock_binary_meta(&res.path, &res.meta);
            found.push((tool, res.path, stock));
        }
    }
    let ws = WorkspaceIdentity::resolve(None);
    let cache_dir = cache_v1_dir_ref();
    let cache_ok = cache_dir.is_some();
    let auto_upd = crate::update::autoupdate_enabled();
    let simd_backend = active_simd_label();
    let mut stdout = io::stdout().lock();

    if json {
        let tools_json: Vec<String> = found
            .iter()
            .map(|(n, p, stock)| {
                format!(
                    "{{\"tool\":\"{n}\",\"path\":\"{}\",\"stock_binary\":{stock}}}",
                    json_escape(&p.to_string_lossy())
                )
            })
            .collect();
        let _ = writeln!(
            stdout,
            "{{\"version\":\"{}\",\"os\":\"{}\",\"arch\":\"{}\",\"simd\":\"{simd_backend}\",\"autoupdate\":{auto_upd},\"cache_ok\":{cache_ok},\"is_git\":{},\"worktree_id\":\"{}\",\"common_id\":\"{}\",\"tools\":[{}]}}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            ws.as_ref().is_some_and(|w| w.is_git),
            ws.as_ref().map_or("", |w| w.worktree_id.as_str()),
            ws.as_ref().map_or("", |w| w.common_id.as_str()),
            tools_json.join(",")
        );
    } else {
        let _ = writeln!(
            stdout,
            "ztest {} doctor ({}/{}, {simd_backend}):",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        if let Some(w) = ws {
            let _ = writeln!(
                stdout,
                "  Workspace:   {} (git={}, wt={}, shared={})",
                w.worktree_root.display(),
                w.is_git,
                &w.worktree_id[..8],
                &w.common_id[..8]
            );
        }
        let _ = writeln!(
            stdout,
            "  Cache root:  {}",
            cache_dir.map_or_else(String::new, |p| p.display().to_string())
        );
        let _ = writeln!(stdout, "  Auto-update: {}", if auto_upd { "on" } else { "off" });
        let _ = writeln!(
            stdout,
            "  Real tools resolved outside ztest ({}/{}):",
            found.len(),
            probes.len()
        );
        for (name, path, stock) in found {
            let _ = writeln!(
                stdout,
                "    {:<15} -> {} ({})",
                name,
                path.display(),
                if stock { "native binary" } else { "script/shim" }
            );
        }
        let _ = writeln!(stdout, "  Default opt-in wrappers: {}", DEFAULT_WRAPPER_TOOLS.join(", "));
    }
    0
}

#[cold]
pub(crate) fn run_benchmark(json: bool, size_mib: usize, repo_dir: Option<&Path>) -> i32 {
    let target_bytes = size_mib * 1024 * 1024;
    let sample_block = b"\x1b[1;32m   Compiling\x1b[0m core-engine v0.4.2 (/workspace/crates/core)\r\x1b[K\x1b[1;32m   Compiling\x1b[0m api-server v0.4.2 (/workspace/crates/api)\n\
warning: unused import `std::fmt::Debug`\n  --> crates/api/src/lib.rs:14:5\n   |\n14 | use std::fmt::Debug;\n   |\n\
test auth::session::verifies_hmac_token ... \x1b[32mok\x1b[0m\n\
test cache::worktree::shares_common_index ... \x1b[32mok\x1b[0m\n\
test guard::orphan::reaps_broken_stdout_pipe ... \x1b[32mok\x1b[0m\n\
test select::graph::bfs_reverse_reachability ... \x1b[32mok\x1b[0m\n";

    let mut chunk = Vec::with_capacity(64 * 1024 + sample_block.len());
    while chunk.len() < 64 * 1024 {
        chunk.extend_from_slice(sample_block);
    }

    let mut engine = StreamDistillEngine::new(RunnerKind::CargoTest);
    let mut fed = 0usize;
    let t0 = Instant::now();
    while fed < target_bytes {
        let step = (target_bytes - fed).min(chunk.len());
        engine.feed_chunk(false, &chunk[..step]);
        fed += step;
    }
    let elapsed = t0.elapsed();
    let out = engine.finish_and_format(0, "cargo test", elapsed, None);

    let ns = elapsed.as_nanos().max(1);
    let gib_milli =
        ((fed as u128).saturating_mul(1_000_000_000_000u128) / (1_073_741_824u128 * ns)) as u64;
    let gib_centi = (gib_milli + 5) / 10;
    let ms_centi = ((ns + 5_000) / 10_000) as u64;
    let ms_deci = (ms_centi + 5) / 10;
    let self_rss_kib = current_rss_kib();

    let (mut ms_2dp, mut ms_1dp, mut gib_2dp, mut gib_3dp, mut rss_2dp) = (
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
        String::with_capacity(12),
    );
    write_fixed_2dp(&mut ms_2dp, ms_centi);
    write_fixed_1dp(&mut ms_1dp, ms_deci);
    write_fixed_2dp(&mut gib_2dp, gib_centi);
    let _ = write!(gib_3dp, "{}.{:03}", gib_milli / 1000, gib_milli % 1000);
    write_fixed_2dp(&mut rss_2dp, self_rss_kib * 100 / 1024);

    let repo_walk_us = repo_dir.map(|d| {
        let rt0 = Instant::now();
        let files = crate::select::walk_source_files_with_meta(d);
        (files.len(), rt0.elapsed().as_micros() as u64)
    });

    let mut stdout = io::stdout().lock();
    if json {
        let extra = repo_walk_us.map_or_else(String::new, |(fc, wu)| {
            format!(",\"repo_files\":{fc},\"repo_walk_us\":{wu}")
        });
        let _ = writeln!(
            stdout,
            "{{\"input_bytes\":{fed},\"output_bytes\":{},\"elapsed_ms\":{ms_2dp},\"throughput_gib_s\":{gib_3dp},\"passed_tests\":{},\"rss_kib\":{self_rss_kib},\"os\":\"{}\",\"arch\":\"{}\",\"simd\":\"{}\"{extra}}}",
            out.len(),
            engine.acc.passed,
            std::env::consts::OS,
            std::env::consts::ARCH,
            active_simd_label()
        );
    } else {
        let _ = writeln!(
            stdout,
            "ztest --bench ({size_mib} MiB noisy ANSI build+test stream, {}):\n  Throughput:  {gib_2dp} GiB/s ({ms_1dp} ms for {} B -> {} B)\n  Self RSS:    {rss_2dp} MiB | Tests parsed: {}",
            active_simd_label(),
            format_thousands(fed as u64),
            out.len(),
            format_thousands(engine.acc.passed as u64)
        );
        if let Some((fc, walk_us)) = repo_walk_us {
            let mut walk_ms = String::with_capacity(12);
            write_fixed_2dp(&mut walk_ms, (walk_us + 5) / 10);
            let _ = writeln!(stdout, "  Repo walk:   {fc} source files scanned in {walk_ms} ms");
        }
        let _ = write!(stdout, "  Distilled:   {out}");
    }
    0
}

fn active_simd_label() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
        {
            "x86_64-avx512bw"
        } else if std::arch::is_x86_feature_detected!("avx2") {
            "x86_64-avx2"
        } else {
            "x86_64-sse2"
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64-neon"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "portable-swar64"
    }
}

pub(crate) fn current_rss_kib() -> u64 {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("VmRSS:"))
                    .and_then(|r| r.split_ascii_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .unwrap_or(0)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) == 0 && ru.ru_maxrss > 0 {
            if cfg!(any(target_os = "macos", target_os = "ios")) {
                (ru.ru_maxrss as u64) / 1024
            } else {
                ru.ru_maxrss as u64
            }
        } else {
            0
        }
    }
    #[cfg(windows)]
    unsafe {
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                proc: *mut core::ffi::c_void,
                pmc: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut pmc: ProcessMemoryCounters = std::mem::zeroed();
        pmc.cb = core::mem::size_of::<ProcessMemoryCounters>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            (pmc.working_set_size as u64) / 1024
        } else {
            0
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        windows
    )))]
    {
        0
    }
}

const COMP_SUBS: &[&str] = &[
    "quick",
    "test",
    "failed",
    "check",
    "run",
    "update",
    "auto-update",
    "log",
    "--verify",
    "--stats",
    "--cache",
    "--audit-agents",
    "--agents",
    "install-wrappers",
    "uninstall-wrappers",
    "--doctor",
    "--bench",
    "--completions",
];

#[cold]
pub(crate) fn print_completions(shell: &str) -> i32 {
    let mut stdout = io::stdout().lock();
    let joined = COMP_SUBS.join(" ");
    match shell {
        "bash" => {
            let _ = writeln!(stdout, "complete -W '{joined} --help --version' ztest");
            0
        }
        "zsh" => {
            let _ = writeln!(
                stdout,
                "#compdef ztest\n_ztest() {{ compadd {joined} --help --version }}\ncompdef _ztest ztest"
            );
            0
        }
        "fish" => {
            for sub in COMP_SUBS {
                let _ = writeln!(stdout, "complete -c ztest -f -a '{sub}'");
            }
            0
        }
        other => {
            eprintln!("ztest: unsupported shell `{other}` (expected bash, zsh, or fish)");
            1
        }
    }
}
