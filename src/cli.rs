//! Dual-mode CLI & runner classifier for `ztest` (subcommands, transparent symlink shims,
//! global `-C`/`--cwd`, self-update/auto-update flags, and polyglot launcher unwrapping).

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
            Self::CargoCheck => {
                let base = tool_basename(raw_tool);
                if base.eq_ignore_ascii_case("clippy") || base.eq_ignore_ascii_case("cargo-clippy")
                {
                    "cargo clippy"
                } else if base.eq_ignore_ascii_case("cargo-build") {
                    "cargo build"
                } else {
                    "cargo check"
                }
            }
            Self::Pytest => "pytest",
            Self::Unittest => "unittest",
            Self::Vitest => {
                if tool_basename(raw_tool).eq_ignore_ascii_case("bun") {
                    "bun test"
                } else {
                    "vitest"
                }
            }
            Self::Jest => {
                if tool_basename(raw_tool).eq_ignore_ascii_case("bun") {
                    "bun test"
                } else {
                    "jest"
                }
            }
            Self::GoTest => "go test",
            Self::GoCheck => "go vet",
            Self::PythonCheck | Self::JsCheck | Self::Generic => tool_basename(raw_tool),
        }
    }

    pub(crate) fn label_for_invocation<'a>(
        self,
        raw_tool: &'a str,
        args: &'a [OsString],
    ) -> &'a str {
        let base = tool_basename(raw_tool);
        let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
        let mut lb = [0u8; 32];
        let eff_low = lower_ascii_stack(eff_tool, &mut lb);
        match self {
            Self::CargoCheck if eff_low == "cargo" => {
                match split_cargo_subcommand(eff_args).map(|(sub, _)| sub) {
                    Some("clippy") => "cargo clippy",
                    Some("build" | "b") => "cargo build",
                    _ => "cargo check",
                }
            }
            Self::Vitest | Self::Jest if eff_low == "bun" => "bun test",
            _ => self.label(eff_tool),
        }
    }

    pub(crate) fn should_singleflight(self, raw_tool: &str, args: &[OsString]) -> bool {
        if matches!(self, Self::Generic) {
            return false;
        }
        let base = tool_basename(raw_tool);
        let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
        let mut lb = [0u8; 32];
        let eff_low = lower_ascii_stack(eff_tool, &mut lb);
        // Sub-20ms standalone linters (`ruff`, `ty`, `oxlint`, `biome`, `flake8`) finish faster
        // natively than walking a large worktree to compute a singleflight stamp!
        if matches!(self, Self::PythonCheck | Self::JsCheck)
            && matches!(eff_low, "ruff" | "ty" | "oxlint" | "biome" | "flake8")
        {
            return false;
        }
        // Never coalesce commands explicitly asked to modify files or snapshots on disk.
        !eff_args.iter().filter_map(|a| a.to_str()).any(|s| {
            matches!(
                s,
                "--fix"
                    | "--fix-only"
                    | "--unsafe-fixes"
                    | "--write"
                    | "-u"
                    | "--update"
                    | "--update-snapshots"
                    | "--accept"
            )
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StatsCmd {
    Show { json: bool },
    Enable,
    Disable,
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoUpdateMode {
    Status,
    Enable,
    Disable,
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
    Update { check: bool, force: bool, quiet_auto: bool },
    AutoUpdate { mode: AutoUpdateMode },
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

pub(crate) fn detect_runner(tool_name: &str, args: &[OsString]) -> RunnerKind {
    let base = tool_basename(tool_name);
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    let mut lb = [0u8; 32];
    match lower_ascii_stack(eff_tool, &mut lb) {
        "cargo" => classify_cargo(eff_args),
        "cargo-clippy" | "clippy-driver" => RunnerKind::CargoCheck,
        "cargo-nextest" | "nextest" => RunnerKind::CargoNextest,
        s if is_pytest_exe(s) => RunnerKind::Pytest,
        "ruff" | "ty" => {
            if matches!(
                first_positional_skipping_values(eff_args, RUFF_TY_PRE_SUB_VAL_FLAGS),
                Some("check")
            ) {
                RunnerKind::PythonCheck
            } else {
                RunnerKind::Generic
            }
        }
        "pyright" | "mypy" | "flake8" => RunnerKind::PythonCheck,
        s if is_python_exe(s) => classify_python_dash_m(eff_args),
        "vitest" => RunnerKind::Vitest,
        "jest" => RunnerKind::Jest,
        "bun" => classify_bun(eff_args),
        "biome" => {
            if matches!(
                first_positional_skipping_values(eff_args, BIOME_PRE_SUB_VAL_FLAGS),
                Some("check" | "lint" | "ci")
            ) {
                RunnerKind::JsCheck
            } else {
                RunnerKind::Generic
            }
        }
        "oxlint" | "tsc" | "eslint" => RunnerKind::JsCheck,
        "go" => classify_go(eff_args),
        "golangci-lint" | "staticcheck" => RunnerKind::GoCheck,
        _ => RunnerKind::Generic,
    }
}

pub(crate) fn tool_basename(s: &str) -> &str {
    let after_sep = s.rfind(['/', '\\']).map_or(s, |idx| &s[idx + 1..]);
    let base = Path::new(after_sep).file_name().and_then(OsStr::to_str).unwrap_or(after_sep);
    // `split_at_checked` keeps multibyte names (`naïve`) from panicking on a mid-character cut.
    let no_ext = match base.len().checked_sub(4).and_then(|n| base.split_at_checked(n)) {
        Some((stem, ext))
            if !stem.is_empty()
                && [".exe", ".cmd", ".bat", ".com"].iter().any(|e| ext.eq_ignore_ascii_case(e)) =>
        {
            stem
        }
        _ => base,
    };
    match no_ext.rsplit_once('@') {
        Some((pkg, ver)) if !pkg.is_empty() && !ver.is_empty() => pkg,
        _ => no_ext,
    }
}

#[inline]
pub(crate) fn is_python_exe(s: &str) -> bool {
    ["python", "python3", "py", "pypy", "pypy3"].iter().any(|p| s.eq_ignore_ascii_case(p))
        || ["python3.", "pypy3."].iter().any(|p| {
            s.split_at_checked(p.len()).is_some_and(|(head, minor)| {
                head.eq_ignore_ascii_case(p)
                    && !minor.is_empty()
                    && minor.bytes().all(|b| b.is_ascii_digit())
            })
        })
}

#[inline]
fn lower_ascii_stack<'a>(s: &'a str, buf: &'a mut [u8; 32]) -> &'a str {
    if s.bytes().all(|b| !b.is_ascii_uppercase()) || s.len() > buf.len() || !s.is_ascii() {
        return s;
    }
    for (i, b) in s.bytes().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    core::str::from_utf8(&buf[..s.len()]).unwrap_or(s)
}

fn scan_flag_prefixed_inner<'a>(
    args: &'a [OsString],
    start: usize,
    val_flags: &[&str],
) -> Option<(&'a str, &'a [OsString])> {
    let mut i = start;
    while i < args.len() {
        let s = args[i].to_str()?;
        if s == "--" {
            let inner = args.get(i + 1)?.to_str()?;
            return Some((tool_basename(inner), &args[i + 2..]));
        }
        if val_flags.contains(&s) {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else {
            return Some((tool_basename(s), &args[i + 1..]));
        }
    }
    None
}

const UV_GLOBAL_VAL_FLAGS: &[&str] = &[
    "--directory",
    "--project",
    "--config-file",
    "-c",
    "--cache-dir",
    "--color",
    "--python-preference",
    "--allow-insecure-host",
    "--tls-ca-store",
];

const UV_RUN_VAL_FLAGS: &[&str] = &[
    "--directory",
    "--project",
    "--package",
    "--python",
    "-p",
    "--python-platform",
    "--python-preference",
    "--env-file",
    "--with",
    "-w",
    "--with-editable",
    "--with-requirements",
    "--group",
    "--no-group",
    "--only-group",
    "--extra",
    "--no-extra",
    "--no-editable-package",
    "--index",
    "--index-url",
    "-i",
    "--extra-index-url",
    "--default-index",
    "--index-strategy",
    "--keyring-provider",
    "--find-links",
    "-f",
    "--upgrade-package",
    "-P",
    "--upgrade-group",
    "--reinstall-package",
    "--refresh-package",
    "--no-build-isolation-package",
    "--no-build-package",
    "--no-binary-package",
    "--no-sources-package",
    "--link-mode",
    "--resolution",
    "--prerelease",
    "--prerelease-package",
    "--fork-strategy",
    "--exclude-newer",
    "--exclude-newer-package",
    "--config-setting",
    "-C",
    "--config-settings-package",
    "--cache-dir",
    "--config-file",
    "-c",
    "--color",
    "--tls-ca-store",
    "--allow-insecure-host",
];

fn unwrap_uv_launcher<'a>(base: &'a str, args: &'a [OsString]) -> (&'a str, &'a [OsString]) {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return (base, args);
        };
        if UV_GLOBAL_VAL_FLAGS.contains(&s) {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else if s == "run" {
            i += 1;
            break;
        } else if s == "tool" && args.get(i + 1).and_then(|x| x.to_str()) == Some("run") {
            i += 2;
            break;
        } else {
            return (base, args);
        }
    }
    if i >= args.len() {
        return (base, args);
    }
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return (base, args);
        };
        if s == "--" {
            let Some(inner) = args.get(i + 1).and_then(|x| x.to_str()) else {
                return (base, args);
            };
            return (tool_basename(inner), &args[i + 2..]);
        }
        if matches!(s, "-s" | "--script" | "--gui-script")
            || s.starts_with("--script=")
            || s.starts_with("--gui-script=")
        {
            return (base, args);
        }
        if s == "-m" {
            return ("python", &args[i..]);
        }
        if s == "--module" {
            let Some(m) = args.get(i + 1).and_then(|x| x.to_str()) else {
                return (base, args);
            };
            return match py_mod_to_kind(m) {
                RunnerKind::Pytest => ("pytest", &args[i + 2..]),
                RunnerKind::Unittest => ("python", &args[i..]),
                RunnerKind::PythonCheck => (m, &args[i + 2..]),
                _ => (base, args),
            };
        }
        if let Some(m) = s.strip_prefix("--module=").filter(|m| !m.is_empty()) {
            return match py_mod_to_kind(m) {
                RunnerKind::Pytest => ("pytest", &args[i + 1..]),
                RunnerKind::Unittest => ("python", &args[i..]),
                RunnerKind::PythonCheck => (m, &args[i + 1..]),
                _ => (base, args),
            };
        }
        if UV_RUN_VAL_FLAGS.contains(&s) {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else {
            return (tool_basename(s), &args[i + 1..]);
        }
    }
    (base, args)
}

/// True when `npx`'s own flags (before the package name) hold a `-c`/`--call` shell command line.
/// `npx vitest -c vitest.config.ts` is not one: that `-c` belongs to `vitest`.
fn has_npx_shell_call(args: &[OsString]) -> bool {
    let mut it = args.iter().map_while(|a| a.to_str());
    while let Some(s) = it.next() {
        match s {
            "-c" | "--call" => return true,
            "-p" | "--package" | "-w" | "--workspace" => drop(it.next()),
            _ if s.starts_with("--call=") => return true,
            _ if s.starts_with('-') && s != "--" => {}
            _ => return false,
        }
    }
    false
}

pub(crate) fn unwrap_polyglot_launcher<'a>(
    base: &'a str,
    args: &'a [OsString],
) -> (&'a str, &'a [OsString]) {
    let (mut cur_base, mut cur_args) = (base, args);
    for _ in 0..2 {
        let (next_base, next_args) = unwrap_polyglot_launcher_once(cur_base, cur_args);
        if std::ptr::eq(next_base, cur_base) && next_args.len() == cur_args.len() {
            break;
        }
        cur_base = next_base;
        cur_args = next_args;
    }
    (cur_base, cur_args)
}

fn unwrap_env_launcher<'a>(base: &'a str, args: &'a [OsString]) -> (&'a str, &'a [OsString]) {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return (base, args);
        };
        if s == "--" {
            i += 1;
            break;
        }
        if matches!(s, "-0" | "--null" | "-S" | "--split-string")
            || s.starts_with("-S")
            || s.starts_with("--split-string=")
        {
            return (base, args);
        }
        if matches!(s, "-u" | "--unset" | "-C" | "--chdir" | "--argv0" | "-a") {
            i += 2;
        } else if s.starts_with('-') || (s.contains('=') && !s.starts_with('=')) {
            i += 1;
        } else {
            return (tool_basename(s), &args[i + 1..]);
        }
    }
    if let Some(inner) = args.get(i).and_then(|x| x.to_str()) {
        (tool_basename(inner), &args[i + 1..])
    } else {
        (base, args)
    }
}

fn unwrap_polyglot_launcher_once<'a>(
    base: &'a str,
    args: &'a [OsString],
) -> (&'a str, &'a [OsString]) {
    let mut lb = [0u8; 32];
    match lower_ascii_stack(base, &mut lb) {
        "env" => unwrap_env_launcher(base, args),
        "uv" => unwrap_uv_launcher(base, args),
        "uvx" => scan_flag_prefixed_inner(
            args,
            0,
            &[
                "--from",
                "--with",
                "-w",
                "--with-editable",
                "--with-requirements",
                "--python",
                "-p",
                "--index",
                "--index-url",
                "-i",
                "--directory",
                "--cache-dir",
                "--config-file",
                "-c",
                "--color",
            ],
        )
        .unwrap_or((base, args)),
        "npx" | "pnpx" | "bunx" if !has_npx_shell_call(args) => {
            scan_flag_prefixed_inner(args, 0, &["-p", "--package"]).unwrap_or((base, args))
        }
        "npm"
            if args.first().and_then(|a| a.to_str()) == Some("exec")
                && !has_npx_shell_call(&args[1..]) =>
        {
            scan_flag_prefixed_inner(args, 1, &["--package", "--workspace", "-w"])
                .unwrap_or((base, args))
        }
        "pnpm" | "yarn" => {
            let mut i = 0usize;
            while i < args.len() {
                let Some(s) = args[i].to_str() else { break };
                if matches!(s, "-C" | "--dir" | "--cwd" | "--filter" | "-F") {
                    i += 2;
                } else if s.starts_with('-') {
                    i += 1;
                } else if matches!(s, "exec" | "dlx" | "run") {
                    i += 1 + usize::from(args.get(i + 1).and_then(|x| x.to_str()) == Some("--"));
                    if let Some(inner) = args.get(i).and_then(|x| x.to_str()) {
                        return (tool_basename(inner), &args[i + 1..]);
                    }
                    break;
                } else {
                    return (tool_basename(s), &args[i + 1..]);
                }
            }
            (base, args)
        }
        "bun" => {
            if let Some(first) = args.first().and_then(|a| a.to_str()) {
                if first == "x" {
                    let mut i = 1usize;
                    while i < args.len() {
                        let Some(s) = args[i].to_str() else { break };
                        if s == "--" {
                            break;
                        }
                        if matches!(s, "-p" | "--package") {
                            i += 2;
                        } else if s.starts_with('-') {
                            i += 1;
                        } else {
                            return (tool_basename(s), &args[i + 1..]);
                        }
                    }
                } else if first == "run" {
                    let mut i = 1usize;
                    while i < args.len() {
                        let Some(s) = args[i].to_str() else { break };
                        if matches!(s, "--cwd" | "-c" | "--config" | "--env-file") {
                            i += 2;
                        } else if s.starts_with('-') {
                            i += 1;
                        } else {
                            let tb = tool_basename(s);
                            if matches!(tb, "vitest" | "jest" | "tsc" | "oxlint" | "biome") {
                                return (tb, &args[i + 1..]);
                            }
                            break;
                        }
                    }
                }
            }
            (base, args)
        }
        _ => (base, args),
    }
}

const CARGO_GLOBAL_VAL_FLAGS: &[&str] =
    &["--color", "--config", "-Z", "-C", "--manifest-path", "--target-dir", "--lockfile-path"];

const NEXTEST_PRE_SUB_VAL_FLAGS: &[&str] = &[
    "--profile",
    "-P",
    "--cargo-profile",
    "--archive-file",
    "--archive-format",
    "--extract-to",
    "-p",
    "--package",
    "-E",
    "--filterset",
    "--config-file",
    "--tool-config-file",
    "--manifest-path",
    "--target-dir",
    "--color",
    "--config",
    "-Z",
    "-C",
    "-j",
    "--test-threads",
    "--target",
    "--features",
    "-F",
];

fn split_cargo_subcommand(args: &[OsString]) -> Option<(&str, &[OsString])> {
    let mut i = 0usize;
    while i < args.len() {
        let tok = args[i].to_str()?;
        if tok == "--" {
            return None;
        }
        if tok.starts_with('+') {
            i += 1;
            continue;
        }
        if CARGO_GLOBAL_VAL_FLAGS.contains(&tok) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        return Some((tok, &args[i + 1..]));
    }
    None
}

fn nextest_is_run_subcommand(args: &[OsString]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { return false };
        if s == "--" {
            return false;
        }
        if s == "nextest" && i == 0 {
            i += 1;
            continue;
        }
        if NEXTEST_PRE_SUB_VAL_FLAGS.contains(&s) {
            i += 2;
            continue;
        }
        if s.starts_with('-') {
            i += 1;
            continue;
        }
        return matches!(s, "run" | "r");
    }
    false
}

fn classify_cargo(args: &[OsString]) -> RunnerKind {
    match split_cargo_subcommand(args).map(|(sub, _)| sub) {
        Some("test" | "t") => RunnerKind::CargoTest,
        Some("nextest") => RunnerKind::CargoNextest,
        Some("check" | "c" | "clippy" | "build" | "b") => RunnerKind::CargoCheck,
        _ => RunnerKind::Generic,
    }
}

fn classify_bun(args: &[OsString]) -> RunnerKind {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { break };
        if s == "--" {
            break;
        }
        if matches!(s, "--cwd" | "-c" | "--config" | "--env-file" | "--preload" | "-r") {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else {
            return if s == "test" { RunnerKind::Vitest } else { RunnerKind::Generic };
        }
    }
    RunnerKind::Generic
}

fn py_mod_to_kind(m: &str) -> RunnerKind {
    match m {
        "pytest" => RunnerKind::Pytest,
        "unittest" => RunnerKind::Unittest,
        "ruff" | "mypy" | "pyright" | "flake8" | "ty" => RunnerKind::PythonCheck,
        _ => RunnerKind::Generic,
    }
}

#[inline]
fn is_pytest_exe(s: &str) -> bool {
    if matches!(s, "pytest" | "py.test") {
        return true;
    }
    if let Some(suf) = s.strip_prefix("pytest-").or_else(|| s.strip_prefix("pytest")) {
        return !suf.is_empty() && suf.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
}

fn classify_python_dash_m(args: &[OsString]) -> RunnerKind {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { break };
        if s == "-m" || s == "--module" {
            return args
                .get(i + 1)
                .and_then(|x| x.to_str())
                .map_or(RunnerKind::Generic, py_mod_to_kind);
        }
        if let Some(m) =
            s.strip_prefix("--module=").or_else(|| s.strip_prefix("-m")).filter(|m| !m.is_empty())
        {
            return py_mod_to_kind(m);
        }
        if matches!(s, "-X" | "-W" | "--check-hash-based-pycs") {
            i += 2;
        } else if s.starts_with('-') && s != "-" && s != "-c" {
            i += 1;
        } else {
            break;
        }
    }
    RunnerKind::Generic
}

fn classify_go(args: &[OsString]) -> RunnerKind {
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else { break };
        if s == "-C" {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else {
            return match s {
                "test" => RunnerKind::GoTest,
                "vet" | "build" => RunnerKind::GoCheck,
                _ => RunnerKind::Generic,
            };
        }
    }
    RunnerKind::Generic
}

#[inline]
pub(crate) fn is_raw_bypass_env() -> bool {
    ["ZTEST_PASSTHROUGH", "ZTEST_RAW", "ZTEST_BYPASS"]
        .into_iter()
        .any(|k| env::var_os(k).is_some_and(|v| v == "1" || v == "true"))
}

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
    if (stdout_is_tty && stdin_is_tty && !force_distill)
        || has_machine_or_interactive_flag(tool_name, args)
    {
        return true;
    }
    let base = tool_basename(tool_name);
    let (eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    let mut lb = [0u8; 32];
    match lower_ascii_stack(eff_tool, &mut lb) {
        "cargo" => match split_cargo_subcommand(eff_args) {
            Some(("test" | "t" | "check" | "c" | "clippy" | "build" | "b", _)) => {}
            Some(("nextest", nx_args)) if nextest_is_run_subcommand(nx_args) => {}
            _ => return true,
        },
        "npx" | "pnpx" | "bunx" if has_npx_shell_call(eff_args) => return true,
        "cargo-nextest" | "nextest" if !nextest_is_run_subcommand(eff_args) => return true,
        "go" if classify_go(eff_args) == RunnerKind::Generic => return true,
        "ruff" | "ty" => {
            let sub = first_positional_skipping_values(eff_args, RUFF_TY_PRE_SUB_VAL_FLAGS);
            if !matches!(sub, Some("check")) {
                return true;
            }
        }
        "biome" => {
            let sub = first_positional_skipping_values(eff_args, BIOME_PRE_SUB_VAL_FLAGS);
            if !matches!(sub, Some("check" | "lint" | "ci")) {
                return true;
            }
        }
        s if is_python_exe(s) && classify_python_dash_m(eff_args) == RunnerKind::Generic => {
            return true;
        }
        _ if detect_runner(tool_name, args) == RunnerKind::Generic => {
            return true;
        }
        _ => {}
    }
    false
}

const RUFF_TY_PRE_SUB_VAL_FLAGS: &[&str] = &[
    "--config",
    "--target-version",
    "--project",
    "--python",
    "--python-version",
    "--python-platform",
    "--cache-dir",
    "--output-format",
];

const BIOME_PRE_SUB_VAL_FLAGS: &[&str] =
    &["--config-path", "--files-max-size", "--log-level", "--log-kind", "--reporter"];

fn first_positional_skipping_values<'a>(
    args: &'a [OsString],
    val_flags: &[&str],
) -> Option<&'a str> {
    let mut i = 0usize;
    while i < args.len() {
        let s = args[i].to_str()?;
        if s == "--" {
            return None;
        }
        if val_flags.contains(&s) {
            i += 2;
        } else if s.starts_with('-') {
            i += 1;
        } else {
            return Some(s);
        }
    }
    None
}

const EXACT_MACHINE_FLAGS: &[&str] = &[
    "-h",
    "--help",
    "-V",
    "--version",
    "version",
    "help",
    "--json",
    "-json",
    "--watch",
    "--watchAll",
    "--ui",
    "--inspect",
    "--inspect-brk",
    "--pdb",
    "--trace",
    "--collect-only",
    "--co",
    "--setup-only",
    "--setup-show",
    "--fixtures",
    "--markers",
    "--nocapture",
    "--no-capture",
    "--show-output",
    "--list",
    "--listTests",
    "--show-capture=all",
    "--capture=no",
    "--capture=tee-sys",
    "--success-output=immediate",
    "--success-output=final",
    "--message-format=json",
    "--message-format=json-diagnostic-rendered-ansi",
    "--output-format=json",
    "--output-format=github",
    "--output-format=sarif",
    "--output-format=gitlab",
    "--output-format=junit",
    "--format=json",
    "--format=github",
    "--format=sarif",
    "--format=junit",
    "--lsp",
    "--stdin",
    "--diff",
    "--show-files",
    "--show-settings",
    "--statistics",
    "--add-noqa",
    "--explain",
    "--print-config",
    "--rules",
    "--showConfig",
    "--listFiles",
    "--listFilesOnly",
    "--explainFiles",
    "--traceResolution",
];

pub(crate) fn has_machine_or_interactive_flag(tool_name: &str, args: &[OsString]) -> bool {
    let base = tool_basename(tool_name);
    let (raw_eff_tool, eff_args) = unwrap_polyglot_launcher(base, args);
    let mut lb = [0u8; 32];
    let eff_tool = lower_ascii_stack(raw_eff_tool, &mut lb);
    let is_pytest = is_pytest_exe(eff_tool)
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

    if is_checker_tool
        && matches!(
            first_positional_skipping_values(eff_args, &["--config", "--config-path", "--project"]),
            Some("server" | "lsp" | "daemon" | "rule" | "config" | "linter" | "version" | "help")
        )
    {
        return true;
    }
    if eff_tool == "vitest" {
        let ci_set = env::var_os("CI").is_some_and(|v| v == "1" || v == "true");
        let first_pos = first_positional_skipping_values(
            eff_args,
            &[
                "-c",
                "--config",
                "-r",
                "--root",
                "--dir",
                "--project",
                "--pool",
                "--reporter",
                "--environment",
                "--shard",
                "--maxWorkers",
                "--minWorkers",
                "--testTimeout",
                "--hookTimeout",
                "-t",
                "--testNamePattern",
            ],
        );
        if !ci_set && !matches!(first_pos, Some("run" | "typecheck")) {
            return true;
        }
    }

    let dd_pos = eff_args.iter().position(|a| a.to_str() == Some("--"));
    let pre_dd = &eff_args[..dd_pos.unwrap_or(eff_args.len())];
    let post_dd = dd_pos.map_or(&[][..], |p| &eff_args[p + 1..]);

    for (i, arg) in pre_dd.iter().enumerate() {
        let Some(s) = arg.to_str() else { continue };
        if EXACT_MACHINE_FLAGS.contains(&s)
            || (is_pytest && s == "-s")
            || (is_pytest
                && s.starts_with('-')
                && !s.starts_with("--")
                && s.len() > 2
                && !matches!(
                    s.as_bytes()[1],
                    b'r' | b'W' | b'o' | b'k' | b'm' | b'c' | b'p' | b'n'
                )
                && s[1..].bytes().all(|b| b.is_ascii_alphabetic())
                && s[1..].contains('s'))
            || [
                "--reporter=json",
                "--reporter=junit",
                "--reporter=tap",
                "--reporter=hanging-process",
                "--junit",
                "--json=",
                "-json=",
                "--stdin-filename",
            ]
            .iter()
            .any(|p| s.starts_with(p))
            || (is_checker_tool && s == "-")
            || (eff_tool == "vitest" && s == "-w")
        {
            return true;
        }
        if matches!(s, "--message-format" | "--output-format" | "--format" | "--reporter")
            && pre_dd.get(i + 1).and_then(|x| x.to_str()).is_some_and(|nxt| {
                ["json", "sarif", "junit", "tap", "github"].iter().any(|k| nxt.contains(k))
            })
        {
            return true;
        }
    }

    for (j, arg) in post_dd.iter().enumerate() {
        let Some(s) = arg.to_str() else { continue };
        let next = post_dd.get(j + 1).and_then(|x| x.to_str());
        if matches!(
            s,
            "--nocapture"
                | "--no-capture"
                | "--show-output"
                | "--list"
                | "--format=json"
                | "--format=terse"
                | "--format=junit"
        ) || (s == "--format" && matches!(next, Some("json" | "terse" | "junit")))
        {
            return true;
        }
    }
    false
}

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
        } else if let Some(dir) = tok.strip_prefix("--cwd=") {
            if dir.is_empty() {
                return Err("empty directory in `--cwd=`".to_string());
            }
            cwd = Some(PathBuf::from(dir));
            idx += 1;
        } else {
            break;
        }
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
            let (mut fix, mut paths, mut after_dd) = (false, Vec::new(), false);
            for a in rest {
                if !after_dd && let Some(s) = a.to_str() {
                    match s {
                        "--" => {
                            after_dd = true;
                            continue;
                        }
                        "--fix" => {
                            fix = true;
                            continue;
                        }
                        "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                        _ if s.starts_with('-') => {
                            return Err(format!(
                                "unknown flag `{s}` for `ztest check` (supported: `--fix` or `<PATH>...`)"
                            ));
                        }
                        _ => {}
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
        "update" | "--update" | "self-update" | "--self-update" => {
            let (mut check, mut force, mut quiet_auto) = (false, false, false);
            for a in rest {
                match a.to_str().unwrap_or("") {
                    "--check" | "-c" => check = true,
                    "--force" | "-f" => force = true,
                    "--quiet-auto" => quiet_auto = true,
                    "-h" | "--help" => return Ok(ParsedCli { cwd, action: Action::Help }),
                    other => return Err(format!("unknown `update` flag `{other}`")),
                }
            }
            Action::Update { check, force, quiet_auto }
        }
        "auto-update" | "--auto-update" => {
            if rest.len() > 1 {
                return Err("usage: ztest auto-update [on|off|status]".to_string());
            }
            let mode = match rest.first().and_then(|s| s.to_str()) {
                None | Some("status" | "--status") => AutoUpdateMode::Status,
                Some("on" | "enable" | "--enable" | "true" | "1") => AutoUpdateMode::Enable,
                Some("off" | "disable" | "--disable" | "false" | "0") => AutoUpdateMode::Disable,
                Some("-h" | "--help") => return Ok(ParsedCli { cwd, action: Action::Help }),
                Some(other) => {
                    return Err(format!(
                        "unknown `auto-update` mode `{other}` (expected `on`, `off`, or `status`)"
                    ));
                }
            };
            Action::AutoUpdate { mode }
        }
        "log" | "logs" => parse_log_args(rest)?,
        "--verify" | "verify" => Action::Verify { cmd_and_args: rest.to_vec() },
        "--stats" | "stats" => {
            let (mut json, mut cmd_override) = (false, None);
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
            let (mut gc, mut clear, mut json) = (false, false, false);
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
            let (mut fix, mut shims, mut cargo_shim) = (false, false, false);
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
            let (mut print, mut check, mut uninstall, mut targets) =
                (false, false, false, Vec::new());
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
            Action::Doctor { json: rest.iter().any(|a| a.to_str() == Some("--json")) }
        }
        "--bench" | "bench" => {
            let (mut json, mut size_mib, mut repo_dir, mut i) = (false, 100usize, None, 0);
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
    let (mut selector, mut grep, mut lines, mut path_only, mut i) = (None, None, None, false, 0);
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
    let (mut dir, mut tools, mut i) = (None, Vec::new(), 0);
    while i < rest.len() {
        let cur = rest[i].to_str().unwrap_or("");
        match cur {
            "--dir" => {
                i += 1;
                dir = Some(PathBuf::from(
                    rest.get(i).ok_or_else(|| "expected directory after `--dir`".to_string())?,
                ));
            }
            "--tools" => {
                i += 1;
                let csv = rest
                    .get(i)
                    .and_then(|x| x.to_str())
                    .ok_or_else(|| "expected tool list after `--tools`".to_string())?;
                for t in csv.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    tools.push(t.to_string());
                }
            }
            _ if cur.starts_with("--dir=") => {
                dir = Some(PathBuf::from(&cur["--dir=".len()..]));
            }
            _ if cur.starts_with("--tools=") => {
                for t in cur["--tools=".len()..].split(',').map(str::trim).filter(|t| !t.is_empty())
                {
                    tools.push(t.to_string());
                }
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
  ztest update [--check] [--force]     Self-update binary & shims from GitHub Releases (SHA-256 verified)\n\
  ztest auto-update [on|off|status]    Configure periodic background auto-updates (on by default)\n\
  ztest --verify [--all|ID|CMD ...]    Prove 0 lost failure/location lines & exit-code parity\n\
  ztest --stats [--json|--enable|--disable|--reset]\n\
                                       Local-only token/byte/coalesce/cache savings ledger\n\
  ztest --cache [--gc|--clear|--json]  Inspect, garbage-collect, or clear shared cross-worktree caches\n\
  ztest --audit-agents [--fix] [--shims] [--cargo-shim]\n\
                                       Install/verify skills across all 8 coding agents & optional shims\n\
  ztest --doctor [--json]              Inspect detected runners, PATH wrappers, cache health & guardrails\n\
  ztest --bench [--mib N] [--json] [DIR]\n\
                                       Run in-memory distillation throughput & repo latency micro-benchmark\n\
  ztest --completions <bash|zsh|fish|powershell>\n\
                                       Emit shell completion script\n"
    );
    let _ = std::io::stdout().write_all(msg.as_bytes());
}
