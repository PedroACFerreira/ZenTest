//! Invocation & `argv[0]` shim classifier, strict Machine-Readable Caller Guard,
//! and `ztest` subcommand parser.

use std::{
    env,
    ffi::{OsStr, OsString},
    path::Path,
};

use crate::sys::{is_elevated_setid, stdout_is_tty};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunnerKind {
    CargoTest,
    CargoNextest,
    CargoCheck,
    Pytest,
    Unittest,
    PythonCheck,
    Vitest,
    Jest,
    JsCheck,
    GoTest,
    GoCheck,
    Generic,
}

impl RunnerKind {
    pub(crate) fn label(self, bin_name: &str) -> &str {
        match self {
            Self::CargoTest => "cargo test",
            Self::CargoNextest => "cargo nextest",
            Self::CargoCheck => {
                if bin_name.contains("clippy") {
                    "cargo clippy"
                } else {
                    "cargo check"
                }
            }
            Self::Pytest => "pytest",
            Self::Unittest => "unittest",
            Self::PythonCheck => bin_name,
            Self::Vitest => "vitest",
            Self::Jest => "jest",
            Self::JsCheck => bin_name,
            Self::GoTest => "go test",
            Self::GoCheck => "go vet",
            Self::Generic => bin_name,
        }
    }

    pub(crate) fn is_singleflight_safe(self) -> bool {
        matches!(
            self,
            Self::CargoCheck
                | Self::PythonCheck
                | Self::JsCheck
                | Self::GoCheck
                | Self::Pytest
                | Self::CargoTest
                | Self::CargoNextest
                | Self::Vitest
                | Self::Jest
                | Self::GoTest
        )
    }
}

#[derive(Debug)]
pub(crate) enum CacheCmd {
    Status { json: bool },
    Gc,
    Clear,
}

#[derive(Debug)]
pub(crate) enum StatsCmd {
    Show { json: bool },
    Enable,
    Disable,
    Reset,
}

#[derive(Debug)]
pub(crate) enum LogQuery {
    Show {
        run_id: Option<String>,
        grep: Option<String>,
        lines: Option<(usize, usize)>,
        path_only: bool,
        list: bool,
    },
}

#[derive(Debug)]
pub(crate) enum Route {
    /// Immediate `execvp` handoff into stock binary (interactive TTY shim or machine-readable flag).
    DirectPassthrough { tool_name: String, args: Vec<OsString> },
    /// Distilled + orphan-guarded (+ singleflight when eligible) execution of a wrapped runner.
    DistilledExec {
        tool_name: String,
        args: Vec<OsString>,
        kind: RunnerKind,
        record_failures: bool,
    },
    /// `ztest` / `ztest quick` (`--affected`): affected-test selector + co-failure ordering.
    SmartQuick { all: bool, base_rev: Option<String>, extra_args: Vec<OsString> },
    /// `ztest failed`: instant re-run of exact previously failed tests.
    RerunFailed { extra_args: Vec<OsString> },
    /// `ztest check`: unified cross-worktree incremental lint/typecheck gate.
    IncrementalCheck { all: bool, paths: Vec<OsString> },
    /// `ztest log`: inspect raw spillover logs (`~/.cache/ztest/runs/<run_id>.log`).
    InspectLog(LogQuery),
    /// Built-in diagnostics, benchmarks, parity verification, cache & agent wiring.
    Meta(MetaCmd),
}

#[derive(Debug)]
pub(crate) enum MetaCmd {
    Help,
    Version,
    Doctor { dir: Option<OsString> },
    Bench { json: bool, dir: Option<OsString> },
    Verify { cmd: String, args: Vec<OsString> },
    Cache(CacheCmd),
    Stats(StatsCmd),
    AuditAgents { fix: bool, shims: bool, cargo_shim: bool },
    Invalid(String),
}

#[inline]
pub(crate) fn env_truthy(key: &str) -> bool {
    env::var_os(key).is_some_and(|v| {
        let b = v.as_encoded_bytes();
        !b.is_empty() && b != b"0" && !b.eq_ignore_ascii_case(b"false")
    })
}

fn stem_lower(arg0: &OsStr) -> String {
    let p = Path::new(arg0);
    let name = p.file_name().unwrap_or(arg0).to_string_lossy();
    let stripped = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .or_else(|| name.strip_suffix(".cmd"))
        .or_else(|| name.strip_suffix(".bat"))
        .unwrap_or(&name);
    stripped.to_ascii_lowercase()
}

pub(crate) fn is_ztest_self_name(stem: &str) -> bool {
    matches!(stem, "ztest" | "zentest")
}

/// Classifies the runner kind from `(tool_stem, args)`. Returns `None` if an umbrella tool (`cargo`,
/// `go`, `python`) was invoked with a non-verification subcommand (`cargo fmt`, `cargo run`, `go mod`, etc.)
/// that must always `execvp` untouched!
pub(crate) fn classify_runner_kind(stem: &str, args: &[OsString]) -> Option<RunnerKind> {
    match stem {
        "pytest" | "py.test" => Some(RunnerKind::Pytest),
        "vitest" => Some(RunnerKind::Vitest),
        "jest" => Some(RunnerKind::Jest),
        "nextest" | "cargo-nextest" => {
            let sub = first_positional_arg(
                args,
                &[
                    "--manifest-path",
                    "--archive-file",
                    "-P",
                    "--profile",
                    "--cargo-profile",
                    "--target",
                    "--target-dir",
                    "-E",
                    "--filter-expr",
                ],
            );
            if sub.is_some_and(|s| s == "run" || s == "r") {
                Some(RunnerKind::CargoNextest)
            } else {
                None
            }
        }
        "ruff" | "ty" | "pyright" => Some(RunnerKind::PythonCheck),
        "oxlint" | "tsc" => Some(RunnerKind::JsCheck),
        "sqruff" => Some(RunnerKind::Generic),
        "cargo" => classify_cargo_subcommand(args),
        "go" => classify_go_subcommand(args),
        "python" | "python3" => classify_python_m(args),
        _ => Some(RunnerKind::Generic),
    }
}

fn classify_cargo_subcommand(args: &[OsString]) -> Option<RunnerKind> {
    let mut i = 0usize;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if i == 0 && s.starts_with('+') {
            i += 1;
            continue;
        }
        if !s.starts_with('-') {
            return match s.as_ref() {
                "test" | "t" => Some(RunnerKind::CargoTest),
                "nextest" => {
                    let rest = &args[i + 1..];
                    let sub = first_positional_arg(
                        rest,
                        &[
                            "--manifest-path",
                            "--archive-file",
                            "-P",
                            "--profile",
                            "--cargo-profile",
                            "--target",
                            "--target-dir",
                            "-E",
                            "--filter-expr",
                        ],
                    );
                    if sub.is_some_and(|x| x == "run" || x == "r") {
                        Some(RunnerKind::CargoNextest)
                    } else {
                        None
                    }
                }
                "check" | "c" | "clippy" | "build" | "b" => Some(RunnerKind::CargoCheck),
                _ => None,
            };
        }
        if matches!(
            s.as_ref(),
            "--color" | "--config" | "-Z" | "-C" | "--manifest-path" | "--target" | "--target-dir"
        ) {
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

fn classify_go_subcommand(args: &[OsString]) -> Option<RunnerKind> {
    match args.first().map(|a| a.to_string_lossy()).as_deref() {
        Some("test") => Some(RunnerKind::GoTest),
        Some("vet" | "build") => Some(RunnerKind::GoCheck),
        _ => None,
    }
}

fn classify_python_m(args: &[OsString]) -> Option<RunnerKind> {
    let mut i = 0usize;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == "-m" {
            return match args.get(i + 1).map(|m| m.to_string_lossy()).as_deref() {
                Some("pytest") => Some(RunnerKind::Pytest),
                Some("unittest") => Some(RunnerKind::Unittest),
                Some("ruff" | "ty" | "pyright") => Some(RunnerKind::PythonCheck),
                _ => None,
            };
        }
        if !s.starts_with('-') {
            return None;
        }
        i += 1;
    }
    None
}

fn first_positional_arg(args: &[OsString], two_tok_flags: &[&str]) -> Option<String> {
    let mut i = 0usize;
    while i < args.len() {
        let s = args[i].to_string_lossy();
        if s == "--" {
            return None;
        }
        if !s.starts_with('-') {
            return Some(s.into_owned());
        }
        if two_tok_flags.contains(&s.as_ref()) {
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

/// Critical Parity Rule (Spec 2.1.2):
/// Returns `true` whenever IDE plugins, CI parsers, debuggers, or scripts pass machine-readable,
/// listing, help/version, or interactive-watch flags — guaranteeing 0 altered bytes on stdout/stderr.
pub(crate) fn has_machine_or_interactive_flag(stem: &str, args: &[OsString]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].to_string_lossy();
        let s = raw.as_ref();

        // Exact universal machine / query / help / debugger / stdin-stream flags
        if matches!(
            s,
            "-" | "--help"
                | "-h"
                | "--version"
                | "-V"
                | "--list"
                | "--list-tests"
                | "--listTests"
                | "--showConfig"
                | "--print-config"
                | "--collect-only"
                | "--collectonly"
                | "--co"
                | "--fixtures"
                | "--fixtures-per-test"
                | "--setup-plan"
                | "--setup-show"
                | "--markers"
                | "--json"
                | "-json"
                | "--outputjson"
                | "--sarif"
                | "--tap"
                | "--junit-xml"
                | "--junitxml"
                | "--pdb"
                | "--trace"
                | "--watch"
                | "--watchAll"
                | "--no-run"
                | "--nocapture"
                | "--no-capture"
                | "--show-output"
                | "--stdin-filename"
                | "--debugger"
                | "--tracer"
                | "--capture=no"
        ) {
            return true;
        }
        if i == 0
            && matches!(s, "help" | "version" | "list" | "metadata" | "watch" | "server" | "lsp")
        {
            return true;
        }

        // Prefix `key=value` machine-format / stdin flags
        if s.starts_with("--junit-xml=")
            || s.starts_with("--junitxml=")
            || s.starts_with("--pdbcls=")
            || s.starts_with("--json-report")
            || s.starts_with("--stdin-filename=")
            || s.starts_with("--debugger=")
            || s.starts_with("--tracer=")
        {
            return true;
        }
        if let Some(val) = s.strip_prefix("--message-format=") {
            if val.contains("json") {
                return true;
            }
        } else if s == "--message-format"
            && args.get(i + 1).is_some_and(|v| v.to_string_lossy().contains("json"))
        {
            return true;
        }

        if let Some(val) = s.strip_prefix("--format=") {
            if !matches!(val, "pretty" | "human") {
                return true;
            }
        } else if s == "--format"
            && args
                .get(i + 1)
                .is_some_and(|v| !matches!(v.to_string_lossy().as_ref(), "pretty" | "human"))
        {
            return true;
        }

        if let Some(val) = s.strip_prefix("--output-format=") {
            if !matches!(val, "full" | "concise" | "text" | "human") {
                return true;
            }
        } else if s == "--output-format"
            && args.get(i + 1).is_some_and(|v| {
                !matches!(v.to_string_lossy().as_ref(), "full" | "concise" | "text" | "human")
            })
        {
            return true;
        }

        if let Some(val) = s.strip_prefix("--reporter=").or_else(|| s.strip_prefix("--reporters="))
        {
            if matches_machine_reporter(val) {
                return true;
            }
        } else if matches!(s, "--reporter" | "--reporters")
            && args.get(i + 1).is_some_and(|v| matches_machine_reporter(&v.to_string_lossy()))
        {
            return true;
        }

        i += 1;
    }

    // `pytest -s` / `-vs` (`--capture=no`) prints user live output intentionally
    let is_pytest_inv = matches!(stem, "pytest" | "py.test")
        || (stem.starts_with("python")
            && args.windows(2).any(|w| w[0] == "-m" && w[1] == "pytest"));
    if is_pytest_inv
        && args.iter().any(|a| {
            let s = a.to_string_lossy();
            s == "-s"
                || (s.starts_with('-')
                    && !s.starts_with("--")
                    && s.len() > 1
                    && s[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && s.contains('s'))
        })
    {
        return true;
    }

    // `go test -bench` / `-fuzz` / `-list` / `-cover` / `-v=test2json` / `-n` / `-x`
    if stem == "go"
        && args.iter().any(|a| {
            let s = a.to_string_lossy();
            s == "-bench"
                || s.starts_with("-bench=")
                || s == "-fuzz"
                || s.starts_with("-fuzz=")
                || s == "-list"
                || s.starts_with("-list=")
                || s == "-cover"
                || s == "-coverprofile"
                || s.starts_with("-coverprofile=")
                || s == "-v=test2json"
                || s == "-n"
                || s == "-x"
        })
    {
        return true;
    }

    // `vitest` defaults to interactive watch mode unless `run`, `--run`, `watch=false`, or `CI` is set.
    if stem == "vitest" {
        if args.first().is_some_and(|a| a == "watch") {
            return true;
        }
        let has_run = args.iter().any(|a| {
            let s = a.to_string_lossy();
            matches!(s.as_ref(), "run" | "--run" | "typecheck" | "bench") || s == "--watch=false"
        });
        if !has_run && !env_truthy("CI") {
            return true;
        }
    }
    if matches!(stem, "vitest" | "jest" | "oxlint" | "tsc") && args.iter().any(|a| a == "-v") {
        return true;
    }
    (stem == "jest" || stem == "pytest" || stem == "py.test" || stem == "tsc")
        && args.iter().any(|a| a == "-w")
}

fn matches_machine_reporter(val: &str) -> bool {
    // Allowlist known human reporters; pass any custom/IDE/CI reporter through untouched!
    !val.split(',').all(|part| {
        let p = part.trim().to_ascii_lowercase();
        matches!(p.as_str(), "default" | "verbose" | "basic" | "dot" | "tree" | "summary")
    })
}

pub(crate) fn classify_invocation(argv0: &OsStr, args: &[OsString]) -> Route {
    let stem = stem_lower(argv0);

    // 1. Invoked via tool shim (`pytest`, `vitest`, `jest`, `nextest`, `cargo`, `go`, ...)
    if !is_ztest_self_name(&stem) {
        if is_elevated_setid()
            || env_truthy("ZTEST_BYPASS")
            || env_truthy("ZTEST_RAW")
            || stdout_is_tty()
            || has_machine_or_interactive_flag(&stem, args)
        {
            return Route::DirectPassthrough { tool_name: stem, args: args.to_vec() };
        }
        let Some(kind) = classify_runner_kind(&stem, args) else {
            return Route::DirectPassthrough { tool_name: stem, args: args.to_vec() };
        };
        return Route::DistilledExec {
            tool_name: stem,
            args: args.to_vec(),
            kind,
            record_failures: true,
        };
    }

    // 2. Invoked explicitly as `ztest` / `zentest`
    if args.is_empty() {
        return Route::SmartQuick { all: false, base_rev: None, extra_args: Vec::new() };
    }

    let first = args[0].to_string_lossy();
    match first.as_ref() {
        "-h" | "--help" | "help" => Route::Meta(MetaCmd::Help),
        "-V" | "--version" | "--ztest-version" | "version" => Route::Meta(MetaCmd::Version),
        "--affected" | "quick" => parse_quick_args(&args[1..]),
        "failed" | "--failed" | "rerun-failed" => {
            Route::RerunFailed { extra_args: args[1..].to_vec() }
        }
        "check" => parse_check_args(&args[1..]),
        "log" | "logs" => parse_log_args(&args[1..]),
        "run" => parse_explicit_run(&args[1..]),
        "--doctor" | "doctor" => Route::Meta(MetaCmd::Doctor { dir: args.get(1).cloned() }),
        "--bench" | "bench" => parse_bench_args(&args[1..]),
        "--verify" | "verify" => parse_verify_args(&args[1..]),
        "--cache" | "cache" => parse_cache_args(&args[1..]),
        "--stats" | "stats" => parse_stats_args(&args[1..]),
        "--audit-agents" | "audit-agents" => parse_audit_args(&args[1..]),
        // Direct runner shorthand: `ztest pytest ...`, `ztest cargo test ...`, `ztest vitest ...`, `ztest go test ...`
        other if is_known_direct_tool(other) => parse_explicit_run(args),
        other => Route::Meta(MetaCmd::Invalid(format!(
            "unknown subcommand or option '{other}' (try `ztest --help`)"
        ))),
    }
}

fn is_known_direct_tool(s: &str) -> bool {
    let low = stem_lower(OsStr::new(s));
    matches!(
        low.as_str(),
        "cargo"
            | "cargo-nextest"
            | "nextest"
            | "pytest"
            | "py.test"
            | "python"
            | "python3"
            | "ruff"
            | "ty"
            | "pyright"
            | "vitest"
            | "jest"
            | "oxlint"
            | "tsc"
            | "sqruff"
            | "go"
    )
}

fn parse_explicit_run(rest: &[OsString]) -> Route {
    let slice = if rest.first().is_some_and(|a| a == "--") { &rest[1..] } else { rest };
    let Some(cmd_os) = slice.first() else {
        return Route::Meta(MetaCmd::Invalid(
            "`ztest run` requires a command (for example `ztest run pytest` or `ztest run cargo test`)"
                .into(),
        ));
    };
    let tool_str = cmd_os.to_string_lossy().into_owned();
    let stem = stem_lower(cmd_os);
    let tail = slice[1..].to_vec();
    if is_elevated_setid()
        || env_truthy("ZTEST_BYPASS")
        || env_truthy("ZTEST_RAW")
        || has_machine_or_interactive_flag(&stem, &tail)
    {
        return Route::DirectPassthrough { tool_name: tool_str, args: tail };
    }
    let Some(kind) = classify_runner_kind(&stem, &tail) else {
        // If `stem` is a known multi-subcommand tool (`cargo run`, `go env`, `ruff format`), never alter it!
        if is_known_direct_tool(&stem) {
            return Route::DirectPassthrough { tool_name: tool_str, args: tail };
        }
        return Route::DistilledExec {
            tool_name: tool_str,
            args: tail,
            kind: RunnerKind::Generic,
            record_failures: false,
        };
    };
    Route::DistilledExec { tool_name: tool_str, args: tail, kind, record_failures: true }
}

fn parse_quick_args(rest: &[OsString]) -> Route {
    let mut all = false;
    let mut base_rev: Option<String> = None;
    let mut extra = Vec::new();
    let mut i = 0usize;
    while i < rest.len() {
        let s = rest[i].to_string_lossy();
        if s == "--" {
            extra.extend_from_slice(&rest[i + 1..]);
            break;
        } else if s == "--all" || s == "-a" {
            all = true;
            i += 1;
        } else if s == "--base" {
            if let Some(b) = rest.get(i + 1) {
                let bs = b.to_string_lossy().into_owned();
                if bs.starts_with('-') || bs.is_empty() {
                    return Route::Meta(MetaCmd::Invalid(format!(
                        "invalid git revision '{bs}' for `--base`"
                    )));
                }
                base_rev = Some(bs);
                i += 2;
            } else {
                return Route::Meta(MetaCmd::Invalid("`--base` requires a git revision".into()));
            }
        } else if let Some(b) = s.strip_prefix("--base=") {
            if b.starts_with('-') || b.is_empty() {
                return Route::Meta(MetaCmd::Invalid(format!(
                    "invalid git revision '{b}' for `--base`"
                )));
            }
            base_rev = Some(b.to_string());
            i += 1;
        } else {
            extra.push(rest[i].clone());
            i += 1;
        }
    }
    Route::SmartQuick { all, base_rev, extra_args: extra }
}

fn parse_check_args(rest: &[OsString]) -> Route {
    let mut all = false;
    let mut paths = Vec::new();
    for a in rest {
        if a == "--all" || a == "-a" {
            all = true;
        } else {
            paths.push(a.clone());
        }
    }
    Route::IncrementalCheck { all, paths }
}

fn parse_log_args(rest: &[OsString]) -> Route {
    let mut run_id = None;
    let mut grep = None;
    let mut lines = None;
    let mut path_only = false;
    let mut list = false;
    let mut i = 0usize;
    while i < rest.len() {
        let s = rest[i].to_string_lossy();
        if s == "--list" || s == "-l" {
            list = true;
            i += 1;
        } else if s == "--path" {
            path_only = true;
            i += 1;
        } else if s == "--grep" || s == "-g" {
            let Some(p) = rest.get(i + 1) else {
                return Route::Meta(MetaCmd::Invalid("`--grep` requires a pattern".into()));
            };
            grep = Some(p.to_string_lossy().into_owned());
            i += 2;
        } else if let Some(p) = s.strip_prefix("--grep=") {
            grep = Some(p.to_string());
            i += 1;
        } else if s == "--lines" || s == "-L" {
            let Some(spec) = rest.get(i + 1) else {
                return Route::Meta(MetaCmd::Invalid("`--lines` requires A:B".into()));
            };
            let Some(parsed) = parse_line_range(&spec.to_string_lossy()) else {
                return Route::Meta(MetaCmd::Invalid(
                    "`--lines` expects 1-based range `start:end` (e.g. `10:60`)".into(),
                ));
            };
            lines = Some(parsed);
            i += 2;
        } else if let Some(spec) = s.strip_prefix("--lines=") {
            let Some(parsed) = parse_line_range(spec) else {
                return Route::Meta(MetaCmd::Invalid(
                    "`--lines` expects 1-based range `start:end` (e.g. `10:60`)".into(),
                ));
            };
            lines = Some(parsed);
            i += 1;
        } else if !s.starts_with('-') && run_id.is_none() {
            run_id = Some(s.into_owned());
            i += 1;
        } else {
            return Route::Meta(MetaCmd::Invalid(format!("unknown `ztest log` option '{s}'")));
        }
    }
    Route::InspectLog(LogQuery::Show { run_id, grep, lines, path_only, list })
}

fn parse_line_range(s: &str) -> Option<(usize, usize)> {
    let (a_s, b_s) = s.split_once(':')?;
    let a = if a_s.is_empty() { 1 } else { a_s.parse::<usize>().ok()?.max(1) };
    let b = if b_s.is_empty() { usize::MAX } else { b_s.parse::<usize>().ok()? };
    (a <= b).then_some((a, b))
}

fn parse_bench_args(rest: &[OsString]) -> Route {
    let mut json = false;
    let mut dir = None;
    for a in rest {
        if a == "--json" {
            json = true;
        } else if !a.to_string_lossy().starts_with('-') && dir.is_none() {
            dir = Some(a.clone());
        } else {
            return Route::Meta(MetaCmd::Invalid(format!(
                "unknown `--bench` option '{}'",
                a.to_string_lossy()
            )));
        }
    }
    Route::Meta(MetaCmd::Bench { json, dir })
}

fn parse_verify_args(rest: &[OsString]) -> Route {
    let slice = if rest.first().is_some_and(|a| a == "--") { &rest[1..] } else { rest };
    let Some(cmd) = slice.first() else {
        return Route::Meta(MetaCmd::Invalid(
            "`ztest --verify` requires a command (e.g. `ztest --verify pytest`)".into(),
        ));
    };
    Route::Meta(MetaCmd::Verify {
        cmd: cmd.to_string_lossy().into_owned(),
        args: slice[1..].to_vec(),
    })
}

fn parse_cache_args(rest: &[OsString]) -> Route {
    let mut json = false;
    let mut mode = 0u8; // 0 = status, 1 = gc, 2 = clear
    for a in rest {
        match a.to_string_lossy().as_ref() {
            "--status" | "status" => mode = 0,
            "--gc" | "gc" => mode = 1,
            "--clear" | "clear" => mode = 2,
            "--json" => json = true,
            other => {
                return Route::Meta(MetaCmd::Invalid(format!(
                    "unknown `--cache` option '{other}'"
                )));
            }
        }
    }
    let cmd = match mode {
        1 => CacheCmd::Gc,
        2 => CacheCmd::Clear,
        _ => CacheCmd::Status { json },
    };
    Route::Meta(MetaCmd::Cache(cmd))
}

fn parse_stats_args(rest: &[OsString]) -> Route {
    let mut json = false;
    for a in rest {
        match a.to_string_lossy().as_ref() {
            "--enable" | "enable" => return Route::Meta(MetaCmd::Stats(StatsCmd::Enable)),
            "--disable" | "disable" => return Route::Meta(MetaCmd::Stats(StatsCmd::Disable)),
            "--reset" | "reset" => return Route::Meta(MetaCmd::Stats(StatsCmd::Reset)),
            "--json" => json = true,
            other => {
                return Route::Meta(MetaCmd::Invalid(format!(
                    "unknown `--stats` option '{other}'"
                )));
            }
        }
    }
    Route::Meta(MetaCmd::Stats(StatsCmd::Show { json }))
}

fn parse_audit_args(rest: &[OsString]) -> Route {
    let (mut fix, mut shims, mut cargo_shim) = (false, false, false);
    for a in rest {
        match a.to_string_lossy().as_ref() {
            "--fix" => fix = true,
            "--shims" => shims = true,
            "--cargo-shim" => {
                shims = true;
                cargo_shim = true;
            }
            other => {
                return Route::Meta(MetaCmd::Invalid(format!(
                    "unknown `--audit-agents` option '{other}'"
                )));
            }
        }
    }
    Route::Meta(MetaCmd::AuditAgents { fix, shims, cargo_shim })
}
