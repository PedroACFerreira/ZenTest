//! Built-in `--help`, `--version`, `--doctor`, `--verify`, `--bench`, and `--cache` commands.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use crate::{
    agents::run_audit_agents,
    cache::{FORMAT_VERSION, WorkspaceIdentity},
    cli::{CacheCmd, MetaCmd, RunnerKind, classify_runner_kind},
    distill::{
        MAX_SINGLE_RAW_LOG_BYTES, StreamDistillEngine, enforce_runs_ring_budget,
        run_distilled_command_no_sf,
    },
    guard::singleflight::find_workspace_root,
    select::build_or_load_repo_graph,
    stats::{json_escape, run_stats_cli},
    sys::{cache_base_dir, cache_v1_dir, runs_dir},
    wrapper::{parse_seen_bins_env, resolve_real_tool_binary},
};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn run_meta(cmd: MetaCmd) -> i32 {
    match cmd {
        MetaCmd::Version => {
            let _ = writeln!(std::io::stdout(), "ztest {VERSION}");
            0
        }
        MetaCmd::Help => {
            let _ = writeln!(
                std::io::stdout(),
                "\
ztest {VERSION} — Lossless-on-failure test distillation & incremental verification

USAGE:
  ztest [quick] [--all] [--base <rev>]   Run affected tests ordered by co-failure priority
  ztest failed [extra args...]           Re-run only the exact tests that failed previously
  ztest check [--all] [paths...]         Incremental cross-worktree lint & typecheck gate
  ztest run <cmd> [args...]              Distill any test/build command with raw spillover log
  ztest log [id|latest] [--lines A:B] [--grep <pat>]
                                         Inspect byte-exact raw output from ~/.cache/ztest/runs

DIAGNOSTICS & SETUP:
  ztest --verify <cmd> [args...]         Prove exit-code, spillover-byte, & error-recall parity
  ztest --bench [--json] [DIR]           Measure 100 MiB throughput, token compression, & rtk comparison
  ztest --doctor [DIR]                   Inspect detected stacks, ZTESTIDX1 cache, & companions
  ztest --cache [--status|--gc|--clear]  Inspect or prune ~/.cache/ztest
  ztest --audit-agents [--fix] [--shims] Install agent skills & optional loop-safe runner shims
  ztest --stats [--enable|--disable|--reset|--json]
                                         Inspect or toggle local-only usage metrics (off by default)

ENVIRONMENT:
  ZTEST_RAW=1 / ZTEST_BYPASS=1           Pass stdout & stderr through 100% untouched"
            );
            0
        }
        MetaCmd::Doctor { dir } => run_doctor(dir.as_deref().map(Path::new)),
        MetaCmd::Bench { json, dir } => run_bench(json, dir.as_deref().map(Path::new)),
        MetaCmd::Verify { cmd, args } => run_verify(&cmd, &args),
        MetaCmd::Cache(c) => run_cache(c),
        MetaCmd::Stats(s) => run_stats_cli(s),
        MetaCmd::AuditAgents { fix, shims, cargo_shim } => run_audit_agents(fix, shims, cargo_shim),
        MetaCmd::Invalid(msg) => {
            let _ = writeln!(std::io::stderr(), "ztest: {msg}");
            2
        }
    }
}

fn run_doctor(dir: Option<&Path>) -> i32 {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "ztest {VERSION} doctor");
    if let Some(base) = cache_base_dir() {
        let _ = writeln!(
            out,
            "  cache root       : {} (0700 private; never writes to /tmp)",
            base.display()
        );
    }
    let Some(ws) = WorkspaceIdentity::resolve(dir) else {
        let _ = writeln!(out, "  workspace        : unavailable");
        return 0;
    };
    let _ = writeln!(out, "  worktree root    : {}", ws.worktree_root.display());
    if let Some(ref gd) = ws.common_git_dir {
        let _ =
            writeln!(out, "  git common dir   : {} (shared across linked worktrees)", gd.display());
    }
    let graph = build_or_load_repo_graph(&ws);
    let mut stacks = Vec::new();
    if graph.stacks.has_rust {
        stacks.push(format!("Rust ({} crate(s))", graph.stacks.cargo_packages.len().max(1)));
    }
    if graph.stacks.has_python {
        stacks.push("Python (pytest)".into());
    }
    if graph.stacks.has_vitest {
        stacks.push("TypeScript/JS (vitest)".into());
    } else if graph.stacks.has_jest {
        stacks.push("TypeScript/JS (jest)".into());
    }
    if graph.stacks.has_go {
        stacks.push("Go (go test)".into());
    }
    let stack_str = if stacks.is_empty() { "none detected".into() } else { stacks.join(", ") };
    let _ = writeln!(
        out,
        "  detected stacks  : {stack_str}\n  ZTESTIDX1 files  : {} indexed source/test files (common id {})",
        graph.files.len(),
        ws.common_id
    );

    let seen = parse_seen_bins_env();
    let mut comps = Vec::new();
    for c in ["zgit", "zf", "zrg"] {
        if resolve_real_tool_binary(c, &seen, None, false).is_some() {
            comps.push(c);
        }
    }
    let comp_str = if comps.is_empty() { "none found on PATH".into() } else { comps.join(", ") };
    let _ = writeln!(out, "  Zen companions   : {comp_str}");
    0
}

fn run_verify(tool_cmd: &str, args: &[OsString]) -> i32 {
    let seen = parse_seen_bins_env();
    let repo_root = env::current_dir().ok().map(|d| find_workspace_root(&d));
    let Some((bin, next_seen)) =
        resolve_real_tool_binary(tool_cmd, &seen, repo_root.as_deref(), true)
    else {
        let _ = writeln!(std::io::stderr(), "ztest --verify: command '{tool_cmd}' not found");
        return 127;
    };
    let stem = Path::new(tool_cmd)
        .file_name()
        .unwrap_or_else(|| OsStr::new(tool_cmd))
        .to_string_lossy()
        .to_ascii_lowercase();
    let stem_clean = stem
        .strip_suffix(".exe")
        .or_else(|| stem.strip_suffix(".cmd"))
        .or_else(|| stem.strip_suffix(".bat"))
        .unwrap_or(&stem);
    let kind = classify_runner_kind(stem_clean, args).unwrap_or(RunnerKind::Generic);

    // Run distilled execution (bypassing singleflight) and verify spillover log exists & matches
    let out = run_distilled_command_no_sf(&bin, tool_cmd, args, None, &next_seen, kind);
    let Some(ref run_id) = out.run_id else {
        let _ = writeln!(std::io::stderr(), "ztest --verify: missing spillover run_id");
        return 1;
    };
    let Some(rdir) = runs_dir() else { return 1 };
    let raw_path = rdir.join(format!("{run_id}.log"));
    let Ok(meta) = fs::metadata(&raw_path) else {
        let _ = writeln!(
            std::io::stderr(),
            "ztest --verify: spillover log missing at {}",
            raw_path.display()
        );
        return 1;
    };
    let expected_logged = out.raw_bytes.min(MAX_SINGLE_RAW_LOG_BYTES as u64);
    if meta.len() != expected_logged {
        let _ = writeln!(
            std::io::stderr(),
            "ztest --verify: spillover byte mismatch (log {} != expected {})",
            meta.len(),
            expected_logged
        );
        return 1;
    }
    let saved_pct = if out.raw_bytes > 0 {
        (1.0 - (out.distilled_bytes as f64 / out.raw_bytes as f64)).max(0.0) * 100.0
    } else {
        0.0
    };
    let _ = writeln!(
        std::io::stderr(),
        "[ztest verify ok: exit={}, raw={}B (logged {}B == {}.log), distilled={}B ({saved_pct:.1}% reduction)]",
        out.exit_code,
        out.raw_bytes,
        meta.len(),
        run_id,
        out.distilled_bytes
    );
    out.exit_code
}

fn run_bench(json: bool, _dir: Option<&Path>) -> i32 {
    // 1. 100 MiB streaming ANSI noisy build+test throughput & compression benchmark
    let line_template =
        b"\x1b[1;32m   Compiling\x1b[0m crate_module_worker v0.4.12 (/workspace/crates/worker)\r\n\
test engine::tests::case_alpha_validation_pass ... \x1b[32mok\x1b[0m\n";
    let chunk_repeats = 512;
    let mut chunk = Vec::with_capacity(line_template.len() * chunk_repeats);
    for _ in 0..chunk_repeats {
        chunk.extend_from_slice(line_template);
    }
    let target_bytes: usize = 100 * 1024 * 1024;
    let iterations = target_bytes / chunk.len();
    let total_stream_bytes = chunk.len() * iterations;

    let t0 = Instant::now();
    let mut engine = StreamDistillEngine::new(RunnerKind::CargoTest);
    for _ in 0..iterations {
        engine.feed_chunk(false, &chunk);
    }
    let summary = engine.finish_and_format(0, "cargo test", Duration::from_millis(1200), None);
    let stream_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let throughput_gib_s =
        (total_stream_bytes as f64 / (1024.0 * 1024.0 * 1024.0)) / (stream_ms / 1000.0);
    let reduction_pct = (1.0 - (summary.len() as f64 / total_stream_bytes as f64)) * 100.0;

    // 2. Failure-recall verification across 4 nasty multi-language fixtures (including Rust 1.101 `(tid)` format)
    let recall_cases = [
        (
            RunnerKind::CargoTest,
            "   Compiling app v0.1.0\ntest a::ok_1 ... ok\ntest a::boom ... FAILED\n\nfailures:\n\n---- a::boom stdout ----\nthread 'a::boom' (4192) panicked at src/lib.rs:42:9:\nassertion `left == right` failed\n  left: 41\n right: 42\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n",
            &["src/lib.rs:42:9", "left: 41", "right: 42", "a::boom"][..],
        ),
        (
            RunnerKind::Pytest,
            "=== test session starts ===\ncollected 200 items\ntests/test_api.py ............F..... [100%]\n=== FAILURES ===\n___ test_charge_idempotency ___\ntests/test_api.py:88: in test_charge_idempotency\n    assert resp.status_code == 200\nE   AssertionError: assert 500 == 200\n=== short test summary info ===\nFAILED tests/test_api.py::test_charge_idempotency - AssertionError: assert 500 == 200\n=== 1 failed, 199 passed in 0.84s ===\n",
            &[
                "tests/test_api.py:88",
                "AssertionError: assert 500 == 200",
                "test_charge_idempotency",
            ][..],
        ),
        (
            RunnerKind::Vitest,
            " RUN  v2.1.4 /repo\n ✓ src/ok.test.ts (50 tests) 12ms\n ❯ src/cart.test.ts (2 tests | 1 failed)\n   × calculates discount\n⎯⎯⎯ Failed Tests 1 ⎯⎯⎯\n FAIL  src/cart.test.ts > calculates discount\nAssertionError: expected 90 to deeply equal 85\n - Expected  - 1\n + Received  + 1\n ❯ src/cart.test.ts:19:18\nTests  1 failed | 51 passed (52)\n",
            &["src/cart.test.ts:19:18", "expected 90 to deeply equal 85"][..],
        ),
        (
            RunnerKind::GoTest,
            "=== RUN   TestPass\n    pass_test.go:10: noisy log\n--- PASS: TestPass (0.00s)\n=== RUN   TestLedger\n    ledger_test.go:34: balance mismatch: got -5 want 0\n--- FAIL: TestLedger (0.01s)\nFAIL\texample.com/ledger\t0.015s\n",
            &["ledger_test.go:34", "balance mismatch: got -5 want 0", "TestLedger"][..],
        ),
    ];

    let mut recall_hits = 0usize;
    let mut recall_total = 0usize;
    for (kind, raw, anchors) in recall_cases {
        let mut eng = StreamDistillEngine::new(kind);
        eng.feed_chunk(false, raw.as_bytes());
        let out = eng.finish_and_format(1, "bench", Duration::from_millis(10), Some("bench01"));
        for &anc in anchors {
            recall_total += 1;
            if out.contains(anc) {
                recall_hits += 1;
            }
        }
    }
    let recall_pct = (recall_hits as f64 / recall_total.max(1) as f64) * 100.0;

    // 3. Optional head-to-head startup latency probe vs `rtk` if installed
    let self_exe = env::current_exe().ok();
    let ztest_startup_ms =
        self_exe.as_deref().and_then(|p| measure_cmd_median_ms(p, &["--version"], 9));
    let seen = parse_seen_bins_env();
    let rtk_startup_ms = resolve_real_tool_binary("rtk", &seen, None, false)
        .and_then(|(p, _)| measure_cmd_median_ms(&p, &["--version"], 9));

    let peak_rss_kib = current_max_rss_kib();

    if json {
        let rtk_json = rtk_startup_ms.map_or_else(|| "null".into(), |v| format!("{v:.3}"));
        let zt_json = ztest_startup_ms.map_or_else(|| "null".into(), |v| format!("{v:.3}"));
        let _ = writeln!(
            std::io::stdout(),
            "{{\"stream_bytes\":{total_stream_bytes},\"distilled_bytes\":{},\"reduction_pct\":{reduction_pct:.4},\"stream_100mb_ms\":{stream_ms:.2},\"throughput_gib_s\":{throughput_gib_s:.2},\"failure_recall_hits\":{recall_hits},\"failure_recall_total\":{recall_total},\"failure_recall_pct\":{recall_pct:.2},\"ztest_startup_ms\":{zt_json},\"rtk_startup_ms\":{rtk_json},\"peak_rss_kib\":{peak_rss_kib}}}",
            summary.len()
        );
    } else {
        let _ = writeln!(
            std::io::stdout(),
            "ztest {VERSION} benchmark\n  100 MiB noisy stream : {stream_ms:.1} ms ({throughput_gib_s:.2} GiB/s) -> {} B ({reduction_pct:.3}% reduction)\n  failure-recall gate  : {recall_hits}/{recall_total} diagnostic anchors preserved ({recall_pct:.1}%)\n  process peak RSS     : {:.2} MiB",
            summary.len(),
            peak_rss_kib as f64 / 1024.0
        );
        if let Some(zms) = ztest_startup_ms {
            if let Some(rms) = rtk_startup_ms {
                let _ = writeln!(
                    std::io::stdout(),
                    "  CLI startup (median) : ztest {zms:.2} ms vs rtk {rms:.2} ms ({:.2}x faster)",
                    rms / zms.max(0.01)
                );
            } else {
                let _ = writeln!(std::io::stdout(), "  CLI startup (median) : ztest {zms:.2} ms");
            }
        }
    }
    if recall_hits == recall_total { 0 } else { 1 }
}

fn measure_cmd_median_ms(bin: &Path, args: &[&str], runs: usize) -> Option<f64> {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        let st = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        if !st.success() {
            return None;
        }
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    Some(samples[samples.len() / 2])
}

fn current_max_rss_kib() -> u64 {
    #[cfg(unix)]
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) == 0 {
            #[cfg(target_os = "macos")]
            return (ru.ru_maxrss as u64) / 1024;
            #[cfg(not(target_os = "macos"))]
            return ru.ru_maxrss as u64;
        }
    }
    0
}

fn run_cache(cmd: CacheCmd) -> i32 {
    let Some(base) = cache_base_dir() else {
        let _ = writeln!(std::io::stderr(), "ztest: cannot resolve cache directory");
        return 1;
    };
    let v1 = cache_v1_dir().unwrap_or_else(|| base.join("v1"));
    let runs = runs_dir().unwrap_or_else(|| base.join("runs"));

    match cmd {
        CacheCmd::Status { json } => {
            let (v1_files, v1_bytes) = dir_usage(&v1);
            let (run_files, run_bytes) = dir_usage(&runs);
            let tot = v1_bytes + run_bytes;
            if json {
                let _ = writeln!(
                    std::io::stdout(),
                    "{{\"cache_dir\":\"{}\",\"format_version\":{FORMAT_VERSION},\"v1_files\":{v1_files},\"v1_bytes\":{v1_bytes},\"run_logs\":{run_files},\"run_bytes\":{run_bytes},\"total_bytes\":{tot}}}",
                    json_escape(&base.to_string_lossy())
                );
            } else {
                let _ = writeln!(
                    std::io::stdout(),
                    "ztest cache status (format v{FORMAT_VERSION}, dir: {})\n  v1 index & stamps : {v1_files} file(s), {:.2} KiB\n  raw spillover logs: {run_files} file(s), {:.2} MiB\n  total footprint   : {:.2} MiB",
                    base.display(),
                    v1_bytes as f64 / 1024.0,
                    run_bytes as f64 / (1024.0 * 1024.0),
                    tot as f64 / (1024.0 * 1024.0)
                );
            }
            0
        }
        CacheCmd::Gc => {
            let (removed, reclaimed) = enforce_runs_ring_budget(&runs);
            let _ = writeln!(
                std::io::stdout(),
                "ztest cache gc: pruned {removed} expired spillover file(s), reclaimed {:.2} MiB",
                reclaimed as f64 / (1024.0 * 1024.0)
            );
            0
        }
        CacheCmd::Clear => {
            let mut removed = 0usize;
            for dir in [&v1, &runs] {
                if let Ok(rd) = fs::read_dir(dir) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        let Ok(ft) = ent.file_type() else { continue };
                        if ft.is_dir() {
                            let (c, _) = dir_usage(&p);
                            if fs::remove_dir_all(&p).is_ok() {
                                removed += c.max(1);
                            }
                        } else if fs::remove_file(&p).is_ok() {
                            removed += 1;
                        }
                    }
                }
            }
            let _ =
                writeln!(std::io::stdout(), "ztest cache clear: removed {removed} cache file(s)");
            0
        }
    }
}

fn dir_usage(dir: &Path) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    let Ok(rd) = fs::read_dir(dir) else { return (0, 0) };
    for ent in rd.flatten() {
        let Ok(ft) = ent.file_type() else { continue };
        if ft.is_file() {
            if let Ok(m) = ent.metadata() {
                count += 1;
                bytes += m.len();
            }
        } else if ft.is_dir() {
            let (c, b) = dir_usage(&ent.path());
            count += c;
            bytes += b;
        }
    }
    (count, bytes)
}
