//! Dual-mode CLI & runner classifier for `ztest` (subcommands, transparent symlink shims,
//! global `-C`/`--cwd`, and polyglot launcher unwrapping for `uv run`, `pnpm`, `npx`, `yarn`, `bun`).

use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lang {
    Rust = 1,
    Python = 2,
    JsTs = 3,
    Go = 4,
}

impl Lang {
    #[inline(always)]
    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }
}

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
    pub(crate) fn label(self, raw_tool: &str) -> &str {
        match self {
            Self::CargoTest => "cargo test",
            Self::CargoNextest => "cargo nextest",
            Self::CargoCheck => "cargo check",
            Self::Pytest => "pytest",
            Self::Unittest => "unittest",
            Self::PythonCheck => raw_tool,
            Self::Vitest => "vitest",
            Self::Jest => "jest",
            Self::JsCheck => raw_tool,
            Self::GoTest => "go test",
            Self::GoCheck => "go vet",
            Self::Generic => raw_tool,
        }
    }

    pub(crate) fn is_singleflight_safe(self) -> bool {
        !matches!(self, Self::Generic)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StatsCmd {
    Show { json: bool },
    Enable,
    Disable,
    Reset,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum LineSpec {
    Tail(usize),
    Range(usize, usize),
}

pub(crate) struct ParsedCli {
    pub cwd: Option<PathBuf>,
    pub action: Action,
}

#[derive(Debug)]
pub(crate) enum Action {
    Help,
    Version,
    Quick { passthrough_args: Vec<OsString> },
    SmartTest { passthrough_args: Vec<OsString> },
    Failed { passthrough_args: Vec<OsString> },
    Check { fix: bool, paths: Vec<PathBuf> },
    RunExplicit { cmd: OsString, args: Vec<OsString> },
    Log { selector: Option<String>, grep: Option<String>, lines: Option<LineSpec>, path_only: bool },
    Verify { cmd_and_args: Vec<OsString> },
    Stats(StatsCmd),
    Cache { gc: bool, clear: bool, json: bool },
    Agents { print: bool, check: bool, uninstall: bool, targets: Vec<String> },
    AuditAgents { fix: bool, shims: bool, cargo_shim: bool },
    InstallWrappers { dir: Option<PathBuf>, tools: Vec<String> },
    UninstallWrappers { dir: Option<PathBuf> },
    Doctor { json: bool },
    Bench { json: bool, size_mib: usize, repo_dir: Option<PathBuf> },
    Completions { shell: String },
}

/// Classifies `(tool_name, args)` into a `RunnerKind`, automatically unwrapping common
/// polyglot launchers (`uv run`, `npx`, `pnpm`, `npm exec`, `yarn`, `bun`) and versioned Python binaries.
pub(crate) fn detect_runner(tool_name: &str, args: &[OsString]) -> RunnerKind {
    let base = tool_basename(tool_name);
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    if eff_tool.eq_ignore_ascii_case("cargo") {
        classify_cargo(eff_args)
    } else if eff_tool.eq_ignore_ascii_case("cargo-nextest")
        || eff_tool.eq_ignore_ascii_case("nextest")
    {
        RunnerKind::CargoNextest
    } else if eff_tool.eq_ignore_ascii_case("pytest") || eff_tool.eq_ignore_ascii_case("py.test") {
        RunnerKind::Pytest
    } else if eff_tool.eq_ignore_ascii_case("ruff")
        || eff_tool.eq_ignore_ascii_case("ty")
        || eff_tool.eq_ignore_ascii_case("pyright")
        || eff_tool.eq_ignore_ascii_case("mypy")
        || eff_tool.eq_ignore_ascii_case("flake8")
    {
        RunnerKind::PythonCheck
    } else if is_python_exe(eff_tool) {
        classify_python_dash_m(eff_args)
    } else if eff_tool.eq_ignore_ascii_case("vitest") {
        RunnerKind::Vitest
    } else if eff_tool.eq_ignore_ascii_case("jest") {
        RunnerKind::Jest
    } else if eff_tool.eq_ignore_ascii_case("oxlint")
        || eff_tool.eq_ignore_ascii_case("tsc")
        || eff_tool.eq_ignore_ascii_case("biome")
        || eff_tool.eq_ignore_ascii_case("eslint")
    {
        RunnerKind::JsCheck
    } else if eff_tool.eq_ignore_ascii_case("go") {
        classify_go(eff_args)
    } else if eff_tool.eq_ignore_ascii_case("golangci-lint")
        || eff_tool.eq_ignore_ascii_case("staticcheck")
    {
        RunnerKind::GoCheck
    } else {
        RunnerKind::Generic
    }
}

pub(crate) fn tool_basename(s: &str) -> &str {
    // Strip both `/` and Windows `\` path components + case-insensitive `.exe`/`.cmd`/`.bat`/`.com`
    // + npm/npx package version suffix (`vitest@latest` -> `vitest`, `CARGO.EXE` -> `CARGO`).
    let after_sep = match s.rfind(['/', '\\']) {
        Some(idx) => &s[idx + 1..],
        None => s,
    };
    let base = Path::new(after_sep).file_name().and_then(OsStr::to_str).unwrap_or(after_sep);
    let no_ext = if base.len() > 4 && {
        let tail = &base[base.len() - 4..];
        tail.eq_ignore_ascii_case(".exe")
            || tail.eq_ignore_ascii_case(".cmd")
            || tail.eq_ignore_ascii_case(".bat")
            || tail.eq_ignore_ascii_case(".com")
    } {
        &base[..base.len() - 4]
    } else {
        base
    };
    if let Some((pkg, ver)) = no_ext.rsplit_once('@')
        && !pkg.is_empty()
        && !ver.is_empty()
    {
        pkg
    } else {
        no_ext
    }
}

#[inline]
pub(crate) fn is_python_exe(s: &str) -> bool {
    s.eq_ignore_ascii_case("python")
        || s.eq_ignore_ascii_case("python3")
        || s.eq_ignore_ascii_case("py")
        || s.eq_ignore_ascii_case("pypy")
        || s.eq_ignore_ascii_case("pypy3")
        || (s.len() > 8
            && s[..8].eq_ignore_ascii_case("python3.")
            && s[8..].bytes().all(|b| b.is_ascii_digit()))
        || (s.len() > 6
            && s[..6].eq_ignore_ascii_case("pypy3.")
            && s[6..].bytes().all(|b| b.is_ascii_digit()))
}

#[inline]
fn lower_ascii_stack<'a>(s: &'a str, buf: &'a mut [u8; 32]) -> &'a str {
    if s.bytes().all(|b| !b.is_ascii_uppercase()) {
        return s;
    }
    if s.len() > buf.len() || !s.is_ascii() {
        return s;
    }
    for (i, b) in s.bytes().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    core::str::from_utf8(&buf[..s.len()]).unwrap_or(s)
}

pub(crate) fn unwrap_polyglot_launcher<'a>(
    base: &'a str,
    args: &'a [OsString],
) -> (&'a str, &'a [OsString]) {
    let mut lb = [0u8; 32];
    match lower_ascii_stack(base, &mut lb) {
        "uv" => {
            if args.first().and_then(|a| a.to_str()) == Some("run") {
                let mut i = 1usize;
                while i < args.len() {
                    let Some(s) = args[i].to_str() else { break };
                    if s == "--" {
                        if let Some(inner) = args.get(i + 1).and_then(|x| x.to_str()) {
                            return (tool_basename(inner), &args[i + 2..]);
                        }
                        break;
                    }
                    if matches!(
                        s,
                        "--directory"
                            | "--project"
                            | "--package"
                            | "--python"
                            | "-p"
                            | "--env-file"
                            | "--with"
                            | "--with-editable"
                            | "--with-requirements"
                            | "--group"
                            | "--extra"
                            | "--index"
                            | "--index-url"
                            | "--default-index"
                            | "--find-links"
                            | "--cache-dir"
                            | "--config-file"
                            | "-c"
                    ) {
                        i += 2;
                        continue;
                    }
                    if s.starts_with('-') {
                        i += 1;
                        continue;
                    }
                    return (tool_basename(s), &args[i + 1..]);
                }
            }
            (base, args)
        }
        "npx" | "pnpx" | "bunx" => {
            let mut i = 0usize;
            while i < args.len() {
                let Some(s) = args[i].to_str() else { break };
                if s == "--" {
                    if let Some(inner) = args.get(i + 1).and_then(|x| x.to_str()) {
                        return (tool_basename(inner), &args[i + 2..]);
                    }
                    break;
                }
                if matches!(s, "-p" | "--package") {
                    i += 2;
                    continue;
                }
                if s.starts_with('-') {
                    i += 1;
                    continue;
                }
                return (tool_basename(s), &args[i + 1..]);
            }
            (base, args)
        }
        "pnpm" | "yarn" => {
            let mut i = 0usize;
            while i < args.len() {
                let Some(s) = args[i].to_str() else { break };
                if matches!(s, "-C" | "--dir" | "--cwd" | "--filter" | "-F") {
                    i += 2;
                    continue;
                }
                if s.starts_with('-') {
                    i += 1;
                    continue;
                }
                if matches!(s, "exec" | "dlx" | "run") {
                    i += 1;
                    if i < args.len() && args[i].to_str() == Some("--") {
                        i += 1;
                    }
                    if let Some(inner) = args.get(i).and_then(|x| x.to_str()) {
                        return (tool_basename(inner), &args[i + 1..]);
                    }
                    break;
                }
                return (tool_basename(s), &args[i + 1..]);
            }
            (base, args)
        }
        "npm" => {
            if args.first().and_then(|a| a.to_str()) == Some("exec") {
                let mut i = 1usize;
                while i < args.len() {
                    let Some(s) = args[i].to_str() else { break };
                    if s == "--" {
                        if let Some(inner) = args.get(i + 1).and_then(|x| x.to_str()) {
                            return (tool_basename(inner), &args[i + 2..]);
                        }
                        break;
                    }
                    if matches!(s, "-c" | "--package" | "--workspace" | "-w") {
                        i += 2;
                        continue;
                    }
                    if s.starts_with('-') {
                        i += 1;
                        continue;
                    }
                    return (tool_basename(s), &args[i + 1..]);
                }
            }
            (base, args)
        }
        "bun" => {
            if let Some(first) = args.first().and_then(|a| a.to_str()) {
                if first == "x"
                    && let Some(inner) = args.get(1).and_then(|a| a.to_str())
                {
                    return (tool_basename(inner), &args[2..]);
                }
                if first == "run"
                    && let Some(inner) = args.get(1).and_then(|a| a.to_str())
                    && matches!(
                        tool_basename(inner),
                        "vitest" | "jest" | "tsc" | "oxlint" | "biome"
                    )
                {
                    return (tool_basename(inner), &args[2..]);
                }
            }
            (base, args)
        }
        _ => (base, args),
    }
}

fn classify_cargo(args: &[OsString]) -> RunnerKind {
    let mut iter = args.iter().filter_map(|a| a.to_str());
    while let Some(tok) = iter.next() {
        if tok == "--" {
            break;
        }
        if tok.starts_with('+') {
            continue;
        }
        if matches!(tok, "--color" | "--config" | "-Z" | "-C" | "--manifest-path" | "--target-dir")
        {
            let _ = iter.next();
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        return match tok {
            "test" | "t" => RunnerKind::CargoTest,
            "nextest" => RunnerKind::CargoNextest,
            "check" | "c" | "clippy" | "build" | "b" => RunnerKind::CargoCheck,
            _ => RunnerKind::Generic,
        };
    }
    RunnerKind::Generic
}

fn classify_python_dash_m(args: &[OsString]) -> RunnerKind {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { break };
        if s == "-m" {
            if let Some(m) = args.get(i + 1).and_then(|x| x.to_str()) {
                return match m {
                    "pytest" => RunnerKind::Pytest,
                    "unittest" => RunnerKind::Unittest,
                    "ruff" | "mypy" | "pyright" | "flake8" | "ty" => RunnerKind::PythonCheck,
                    _ => RunnerKind::Generic,
                };
            }
            break;
        }
        if let Some(m) = s.strip_prefix("-m")
            && !m.is_empty()
        {
            return match m {
                "pytest" => RunnerKind::Pytest,
                "unittest" => RunnerKind::Unittest,
                "ruff" | "mypy" | "pyright" | "flake8" | "ty" => RunnerKind::PythonCheck,
                _ => RunnerKind::Generic,
            };
        }
        if matches!(s, "-X" | "-W" | "--check-hash-based-pycs") {
            i += 2;
            continue;
        }
        if s.starts_with('-') && s != "-" && s != "-c" {
            i += 1;
            continue;
        }
        break;
    }
    RunnerKind::Generic
}

fn classify_go(args: &[OsString]) -> RunnerKind {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { break };
        if s == "-C" {
            i += 2;
            continue;
        }
        if s.starts_with("-C=") || s.starts_with('-') {
            i += 1;
            continue;
        }
        return match s {
            "test" => RunnerKind::GoTest,
            "vet" | "build" => RunnerKind::GoCheck,
            _ => RunnerKind::Generic,
        };
    }
    RunnerKind::Generic
}

#[inline]
pub(crate) fn is_raw_bypass_env() -> bool {
    for k in ["ZTEST_PASSTHROUGH", "ZTEST_RAW", "ZTEST_BYPASS"] {
        if env::var_os(k).is_some_and(|v| v == "1" || v == "true") {
            return true;
        }
    }
    false
}

/// Returns `true` when the invocation MUST bypass distillation (`exec` passthrough):
/// interactive TTY without `ZTEST_FORCE_DISTILL=1`, `ZTEST_PASSTHROUGH`/`ZTEST_RAW`/`ZTEST_BYPASS`,
/// or machine/interactive/watch flags.
pub(crate) fn should_passthrough(
    tool_name: &str,
    args: &[OsString],
    stdout_is_tty: bool,
    stdin_is_tty: bool,
) -> bool {
    if is_raw_bypass_env() {
        return true;
    }
    let force_distill = env::var_os("ZTEST_FORCE_DISTILL").is_some_and(|v| v == "1" || v == "true");
    if stdout_is_tty && stdin_is_tty && !force_distill {
        return true;
    }
    if has_machine_or_interactive_flag(tool_name, args) {
        return true;
    }
    let base = tool_basename(tool_name);
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    let mut lb = [0u8; 32];
    match lower_ascii_stack(eff_tool, &mut lb) {
        "cargo" => {
            let kind = classify_cargo(eff_args);
            if matches!(kind, RunnerKind::Generic) {
                return true;
            }
            if kind == RunnerKind::CargoNextest {
                let sub = eff_args.iter().filter_map(|a| a.to_str()).nth(1).unwrap_or("");
                if !matches!(sub, "run" | "r") {
                    return true;
                }
            }
        }
        "cargo-nextest" | "nextest" => {
            let sub = eff_args
                .iter()
                .filter_map(|a| a.to_str())
                .find(|s| !s.starts_with('-') && *s != "nextest")
                .unwrap_or("");
            if !matches!(sub, "run" | "r") {
                return true;
            }
        }
        "go" if matches!(classify_go(eff_args), RunnerKind::Generic) => return true,
        s if is_python_exe(s)
            && matches!(classify_python_dash_m(eff_args), RunnerKind::Generic) =>
        {
            return true;
        }
        _ => {}
    }
    false
}

pub(crate) fn has_machine_or_interactive_flag(tool_name: &str, args: &[OsString]) -> bool {
    let base = tool_basename(tool_name);
    let (raw_eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    let mut lb = [0u8; 32];
    let eff_tool = lower_ascii_stack(raw_eff_tool, &mut lb);
    let is_pytest = matches!(eff_tool, "pytest" | "py.test")
        || (is_python_exe(eff_tool) && classify_python_dash_m(eff_args) == RunnerKind::Pytest);

    let is_checker_tool = matches!(
        eff_tool,
        "ruff"
            | "ty"
            | "pyright"
            | "mypy"
            | "flake8"
            | "oxlint"
            | "tsc"
            | "biome"
            | "eslint"
            | "sqruff"
    );
    // LSP / daemon subcommands (`ruff server`, `ty server`) must ALWAYS passthrough!
    if is_checker_tool
        && matches!(eff_args.first().and_then(|a| a.to_str()), Some("server" | "lsp" | "daemon"))
    {
        return true;
    }

    // Bare `vitest` (without `run`/`typecheck` subcommand and without `CI=1`/`true`) defaults to
    // interactive watch mode -> passthrough untouched (`tests/passthrough_parity.rs:44`)!
    if eff_tool == "vitest" {
        let ci_set = env::var_os("CI").is_some_and(|v| v == "1" || v == "true");
        let first_pos = eff_args.iter().filter_map(|a| a.to_str()).find(|s| !s.starts_with('-'));
        if !ci_set && !matches!(first_pos, Some("run" | "typecheck")) {
            return true;
        }
    }

    let dd_pos = eff_args.iter().position(|a| a.to_str() == Some("--"));
    let pre_dd = &eff_args[..dd_pos.unwrap_or(eff_args.len())];
    let post_dd = dd_pos.map_or(&[][..], |p| &eff_args[p + 1..]);

    let mut i = 0;
    while i < pre_dd.len() {
        let Some(s) = pre_dd[i].to_str() else {
            i += 1;
            continue;
        };
        if matches!(
            s,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "version"
                | "help"
                | "--json"
                | "-json"
                | "--watch"
                | "--watchAll"
                | "--ui"
                | "--inspect"
                | "--inspect-brk"
                | "--pdb"
                | "--trace"
                | "--collect-only"
                | "--co"
                | "--setup-only"
                | "--setup-show"
                | "--fixtures"
                | "--markers"
                | "--nocapture"
                | "--list"
                | "--listTests"
                | "--show-capture=all"
                | "--capture=no"
                | "--capture=tee-sys"
                | "--message-format=json"
                | "--message-format=json-diagnostic-rendered-ansi"
                | "--output-format=json"
                | "--output-format=github"
                | "--output-format=sarif"
                | "--output-format=gitlab"
                | "--output-format=junit"
                | "--format=json"
                | "--format=github"
                | "--format=sarif"
                | "--format=junit"
        ) {
            return true;
        }
        if is_pytest && s == "-s" {
            return true;
        }
        if is_pytest
            && s.starts_with('-')
            && !s.starts_with("--")
            && s.len() > 2
            && !matches!(s.as_bytes()[1], b'r' | b'W' | b'o' | b'k' | b'm' | b'c' | b'p' | b'n')
            && s[1..].bytes().all(|b| b.is_ascii_alphabetic())
            && s[1..].contains('s')
        {
            return true;
        }
        if s.starts_with("--reporter=json")
            || s.starts_with("--reporter=junit")
            || s.starts_with("--reporter=tap")
            || s.starts_with("--reporter=hanging-process")
            || s.starts_with("--junit")
            || s.starts_with("--json=")
            || s.starts_with("-json=")
            || s == "--lsp"
            || s == "--stdin"
            || s.starts_with("--stdin-filename")
            || (is_checker_tool && s == "-")
        {
            return true;
        }
        if matches!(s, "--message-format" | "--output-format" | "--format" | "--reporter")
            && let Some(nxt) = pre_dd.get(i + 1).and_then(|x| x.to_str())
            && (nxt.contains("json")
                || nxt.contains("sarif")
                || nxt.contains("junit")
                || nxt.contains("tap")
                || nxt.contains("github"))
        {
            return true;
        }
        if s == "--watch" || (matches!(eff_tool, "vitest" | "jest") && s == "-w") {
            return true;
        }
        i += 1;
    }

    let mut j = 0;
    while j < post_dd.len() {
        if let Some(s) = post_dd[j].to_str() {
            if matches!(
                s,
                "--nocapture" | "--list" | "--format=json" | "--format=terse" | "--format=junit"
            ) {
                return true;
            }
            if s == "--format"
                && let Some(nxt) = post_dd.get(j + 1).and_then(|x| x.to_str())
                && matches!(nxt, "json" | "terse" | "junit")
            {
                return true;
            }
        }
        j += 1;
    }
    false
}

/// Injects safe non-interactive flags when running headless (`jest` -> `--watchAll=false`).
pub(crate) fn prepare_distilled_args(
    _tool_name: &str,
    args: &[OsString],
    kind: RunnerKind,
) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 1);
    out.extend_from_slice(args);
    if kind == RunnerKind::Jest
        && !args.iter().any(|a| a.to_str().is_some_and(|s| s.starts_with("--watch") || s == "--ci"))
    {
        out.push(OsString::from("--watchAll=false"));
    }
    out
}

pub(crate) fn parse_ztest_args(args: &[OsString]) -> Result<ParsedCli, String> {
    let mut idx = 0usize;
    let mut cwd: Option<PathBuf> = None;

    while idx < args.len() {
        let Some(tok) = args[idx].to_str() else { break };
        if tok == "-C" || tok == "--cwd" {
            let dir =
                args.get(idx + 1).ok_or_else(|| format!("missing directory path after `{tok}`"))?;
            cwd = Some(PathBuf::from(dir));
            idx += 2;
            continue;
        }
        if let Some(dir) = tok.strip_prefix("--cwd=") {
            if dir.is_empty() {
                return Err("empty directory in `--cwd=`".to_string());
            }
            cwd = Some(PathBuf::from(dir));
            idx += 1;
            continue;
        }
        break;
    }

    let rem = &args[idx..];
    if rem.is_empty() {
        return Ok(ParsedCli { cwd, action: Action::Help });
    }
    let first = rem[0].to_str().unwrap_or("");
    let rest = &rem[1..];

    let action = match first {
        "-h" | "--help" | "help" => Action::Help,
        "-V" | "--version" | "version" => Action::Version,
        "q" | "quick" => Action::Quick { passthrough_args: rest.to_vec() },
        "t" | "test" => Action::SmartTest { passthrough_args: rest.to_vec() },
        "f" | "failed" => Action::Failed { passthrough_args: rest.to_vec() },
        "c" | "check" => {
            let mut fix = false;
            let mut paths = Vec::new();
            let mut after_dd = false;
            for a in rest {
                if !after_dd && let Some(s) = a.to_str() {
                    if s == "--" {
                        after_dd = true;
                        continue;
                    }
                    if s == "--fix" {
                        fix = true;
                        continue;
                    }
                    if s == "-h" || s == "--help" {
                        return Ok(ParsedCli { cwd, action: Action::Help });
                    }
                    if s.starts_with('-') {
                        return Err(format!(
                            "unknown flag `{s}` for `ztest check` (supported: `--fix` or `<PATH>...`)"
                        ));
                    }
                }
                paths.push(PathBuf::from(a));
            }
            Action::Check { fix, paths }
        }
        "r" | "run" => {
            let start = usize::from(rest.first().and_then(|x| x.to_str()) == Some("--"));
            let cmd = rest
                .get(start)
                .cloned()
                .ok_or_else(|| "usage: ztest run <COMMAND> [ARGS...]".to_string())?;
            Action::RunExplicit { cmd, args: rest[start + 1..].to_vec() }
        }
        "--" => {
            let cmd = rest
                .first()
                .cloned()
                .ok_or_else(|| "usage: ztest -- <COMMAND> [ARGS...]".to_string())?;
            Action::RunExplicit { cmd, args: rest[1..].to_vec() }
        }
        "log" | "logs" => parse_log_args(rest)?,
        "--verify" | "verify" => Action::Verify { cmd_and_args: rest.to_vec() },
        "--stats" | "stats" => {
            let mut json = false;
            let mut cmd_override: Option<StatsCmd> = None;
            for a in rest {
                match a.to_str().unwrap_or("") {
                    "--json" => json = true,
                    "--reset" | "reset" => cmd_override = Some(StatsCmd::Reset),
                    "--enable" | "enable" => cmd_override = Some(StatsCmd::Enable),
                    "--disable" | "disable" => cmd_override = Some(StatsCmd::Disable),
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other => return Err(format!("unknown `--stats` flag `{other}`")),
                }
            }
            Action::Stats(cmd_override.unwrap_or(StatsCmd::Show { json }))
        }
        "--cache" | "cache" => {
            let mut gc = false;
            let mut clear = false;
            let mut json = false;
            for a in rest {
                match a.to_str().unwrap_or("") {
                    "--gc" | "gc" => gc = true,
                    "--clear" | "clear" => clear = true,
                    "--json" => json = true,
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other => return Err(format!("unknown `--cache` flag `{other}`")),
                }
            }
            Action::Cache { gc, clear, json }
        }
        "--audit-agents" | "audit-agents" => {
            let mut fix = false;
            let mut shims = false;
            let mut cargo_shim = false;
            for a in rest {
                match a.to_str().unwrap_or("") {
                    "--fix" => fix = true,
                    "--shims" | "--auto" => shims = true,
                    "--cargo-shim" => {
                        shims = true;
                        cargo_shim = true;
                    }
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other => return Err(format!("unknown `--audit-agents` flag `{other}`")),
                }
            }
            Action::AuditAgents { fix, shims, cargo_shim }
        }
        "--agents" | "agents" => {
            let mut print = false;
            let mut check = false;
            let mut uninstall = false;
            let mut targets = Vec::new();
            for a in rest {
                match a.to_str().unwrap_or("") {
                    "--print" => print = true,
                    "--check" => check = true,
                    "--uninstall" => uninstall = true,
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other if !other.starts_with('-') => targets.push(other.to_string()),
                    other => return Err(format!("unknown `--agents` flag `{other}`")),
                }
            }
            Action::Agents { print, check, uninstall, targets }
        }
        "install-wrappers" => {
            let (dir, tools) = parse_wrapper_args(rest)?;
            Action::InstallWrappers { dir, tools }
        }
        "uninstall-wrappers" => {
            let (dir, _) = parse_wrapper_args(rest)?;
            Action::UninstallWrappers { dir }
        }
        "--doctor" | "doctor" => {
            let json = rest.iter().any(|a| a.to_str() == Some("--json"));
            Action::Doctor { json }
        }
        "--bench" | "bench" => {
            let mut json = false;
            let mut size_mib = 100usize;
            let mut repo_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].to_str().unwrap_or("") {
                    "--json" => json = true,
                    "--mib" => {
                        i += 1;
                        size_mib = rest
                            .get(i)
                            .and_then(|x| x.to_str())
                            .and_then(|x| x.parse::<usize>().ok())
                            .ok_or_else(|| "expected integer after `--mib`".to_string())?
                            .clamp(1, 512);
                    }
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other if !other.starts_with('-') && repo_dir.is_none() => {
                        repo_dir = Some(PathBuf::from(&rest[i]));
                    }
                    other => return Err(format!("unknown `--bench` flag `{other}`")),
                }
                i += 1;
            }
            Action::Bench { json, size_mib, repo_dir }
        }
        "--completions" | "completions" => {
            let shell = rest
                .first()
                .and_then(|a| a.to_str())
                .ok_or_else(|| "usage: ztest --completions <bash|zsh|fish>".to_string())?
                .to_string();
            Action::Completions { shell }
        }
        other if other.starts_with('-') => {
            return Err(format!("unknown flag `{other}` (run `ztest --help` for usage)"));
        }
        _ => Action::RunExplicit { cmd: rem[0].clone(), args: rest.to_vec() },
    };

    Ok(ParsedCli { cwd, action })
}

fn parse_log_args(rest: &[OsString]) -> Result<Action, String> {
    let mut selector: Option<String> = None;
    let mut grep: Option<String> = None;
    let mut lines: Option<LineSpec> = None;
    let mut path_only = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].to_str().unwrap_or("") {
            "--path" => path_only = true,
            "--grep" | "-g" => {
                i += 1;
                grep = Some(
                    rest.get(i)
                        .and_then(|x| x.to_str())
                        .ok_or_else(|| "expected pattern after `--grep`".to_string())?
                        .to_string(),
                );
            }
            "-n" | "--lines" => {
                i += 1;
                let spec_str = rest
                    .get(i)
                    .and_then(|x| x.to_str())
                    .ok_or_else(|| "expected `<N>` or `<START:END>` after `--lines`".to_string())?;
                if let Some((a, b)) = spec_str.split_once(':') {
                    let start = a
                        .parse::<usize>()
                        .map_err(|_| format!("invalid line range `{spec_str}`"))?;
                    let end = b
                        .parse::<usize>()
                        .map_err(|_| format!("invalid line range `{spec_str}`"))?;
                    if start == 0 || end < start {
                        return Err(format!(
                            "invalid line range `{spec_str}` (expected 1-based START:END with START <= END)"
                        ));
                    }
                    lines = Some(LineSpec::Range(start, end));
                } else {
                    let n = spec_str.parse::<usize>().map_err(|_| {
                        format!("expected integer after `--lines`, got `{spec_str}`")
                    })?;
                    lines = Some(LineSpec::Tail(n));
                }
            }
            "-h" | "--help" => return Ok(Action::Help),
            s if !s.starts_with('-') && selector.is_none() => {
                if s.contains('/') || s.contains('\\') || s.contains("..") {
                    return Err(format!("invalid log selector `{s}` (path traversal forbidden)"));
                }
                selector = Some(s.to_string());
            }
            other => return Err(format!("unexpected `ztest log` argument `{other}`")),
        }
        i += 1;
    }
    Ok(Action::Log { selector, grep, lines, path_only })
}

fn parse_wrapper_args(rest: &[OsString]) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut dir: Option<PathBuf> = None;
    let mut tools = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].to_str().unwrap_or("") {
            "--dir" => {
                i += 1;
                let p =
                    rest.get(i).ok_or_else(|| "expected directory after `--dir`".to_string())?;
                dir = Some(PathBuf::from(p));
            }
            s if !s.starts_with('-') => tools.push(s.to_string()),
            other => return Err(format!("unknown wrapper option `{other}`")),
        }
        i += 1;
    }
    Ok((dir, tools))
}

#[cold]
#[inline(never)]
pub(crate) fn print_help() {
    use std::io::Write as _;
    let msg = concat!(
        "ztest ",
        env!("CARGO_PKG_VERSION"),
        " — Lossless-on-failure test/build output distiller, smart selector & swarm runner\n\n\
USAGE:\n\
  ztest [-C <DIR>] quick [ARGS...]     Run only tests affected by current git diff (fallback: full suite)\n\
  ztest [-C <DIR>] test [ARGS...]      Smart test run (failed-first + affected priority + distillation)\n\
  ztest [-C <DIR>] failed [ARGS...]    Re-run only tests that failed on the previous run in this worktree\n\
  ztest [-C <DIR>] check [--fix] [PATH...]\n\
                                       Incremental polyglot lint/typecheck cached by file content hash\n\
  ztest [-C <DIR>] run <CMD> [ARGS...] Run any test/build command with streaming distillation & guardrails\n\
  ztest [-C <DIR>] log [ID|latest] [--path] [--grep PAT] [--lines N|START:END]\n\
                                       Inspect byte-exact raw output from ~/.cache/ztest/runs/\n\
  ztest --verify [CMD ARGS...]         Prove 0 lost failure/location lines & exit-code parity\n\
  ztest --stats [--json|--enable|--disable|--reset]\n\
                                       Opt-in token/byte/coalesce/cache savings ledger (off by default)\n\
  ztest --cache [--gc|--clear|--json]  Inspect, garbage-collect, or clear shared cross-worktree caches\n\
  ztest --audit-agents [--fix] [--shims] [--cargo-shim]\n\
                                       Install/verify skills across all 8 coding agents & optional shims\n\
  ztest --doctor [--json]              Inspect detected runners, PATH wrappers, cache health & guardrails\n\
  ztest --bench [--mib N] [--json] [DIR]\n\
                                       Run in-memory distillation throughput & repo latency micro-benchmark\n\
  ztest --completions <bash|zsh|fish>  Emit shell completion script\n"
    );
    let _ = std::io::stdout().write_all(msg.as_bytes());
}
