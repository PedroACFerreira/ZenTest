//! `ztest` — Single-binary Rust CLI & transparent polyglot test/build output distiller,
//! smart affected-test selector, incremental content-hashed checker, and swarm process guard.

#[cfg(target_arch = "wasm32")]
compile_error!(
    "ZenTest supervises native OS child processes and requires a Unix or Windows target."
);

mod agents;
mod auth;
mod cache;
mod check;
mod cli;
mod distill;
mod guard;
mod select;
mod simd;
mod stats;
mod sys;
mod tools;
mod update;
mod wrapper;

use std::{
    env,
    ffi::OsString,
    io::{IsTerminal, Write},
    path::Path,
    process::ExitCode,
};

use cli::{
    Action, detect_runner, is_raw_bypass_env, parse_ztest_args, prepare_distilled_args, print_help,
    should_passthrough, tool_basename,
};
use distill::run_distilled_command;
use guard::direct_exec_tool;
use wrapper::{install_wrappers, resolve_real_tool_os, uninstall_wrappers};

/// Binary identity marker inspected by `scripts/install.sh` and `scripts/install.ps1`
/// when safely identifying copied `ztest` / `ztest.exe` shims during `--uninstall`.
#[used]
static ZTEST_SELF_MARKER: [u8; 16] = *b"ZTEST_SELF7C3E9A";

fn main() -> ExitCode {
    // Restore default `SIGPIPE` disposition at startup so pure query subcommands (`--doctor | head`,
    // `--help | head`) terminate cleanly without Rust `println!` panicking on `BrokenPipe`;
    // `run_supervised_streaming` & `run_distilled_command` switch `SIGPIPE` to `SIG_IGN` before
    // touching caches or spawning supervised children!
    #[cfg(unix)]
    unsafe {
        let _ = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let mut os_args = env::args_os();
    let argv0 = os_args.next().unwrap_or_else(|| OsString::from("ztest"));
    let invoked_name = argv0.to_string_lossy();
    let base = tool_basename(&invoked_name);
    let is_ztest = is_ztest_binary_name(base);

    // Zero-allocation fast path for `ztest --version` / `-V` and `ztest --help` / `-h` / bare `ztest`.
    if is_ztest {
        let first = os_args.next();
        match first {
            None => {
                print_help();
                return ExitCode::SUCCESS;
            }
            Some(a1) => {
                let second = os_args.next();
                if second.is_none() {
                    if a1 == "--version" || a1 == "-V" {
                        core::hint::black_box(&ZTEST_SELF_MARKER);
                        let _ = std::io::stdout().write_all(
                            concat!("ztest ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
                        );
                        return ExitCode::SUCCESS;
                    }
                    if a1 == "--help" || a1 == "-h" || a1 == "help" {
                        print_help();
                        return ExitCode::SUCCESS;
                    }
                }
                let mut rest = Vec::with_capacity(8);
                rest.push(a1);
                if let Some(a2) = second {
                    rest.push(a2);
                    rest.extend(os_args);
                }
                let code = dispatch_ztest_cli(&rest);
                stats::flush_pending_stats();
                return exit_with_platform_code(code);
            }
        }
    }

    let rest: Vec<OsString> = os_args.collect();
    let base_os = Path::new(&argv0).file_name().unwrap_or(argv0.as_os_str());
    stats::set_invoked_via_shim();
    let code = dispatch_wrapped_tool(base_os, base, &rest, false);
    stats::flush_pending_stats();
    update::maybe_trigger_background_autoupdate();
    exit_with_platform_code(code)
}

#[inline]
fn exit_with_platform_code(code: i32) -> ExitCode {
    if code == 0 {
        return ExitCode::SUCCESS;
    }
    #[cfg(windows)]
    {
        // Preserve full 32-bit Windows exit codes (`256`, `0xC0000005` STATUS_ACCESS_VIOLATION, etc.)
        // instead of truncating to 8 bits (which would turn `256` into `0`!).
        std::process::exit(code);
    }
    #[cfg(not(windows))]
    {
        // Never wrap a non-zero `code` whose low 8 bits are zero (e.g. `256`) into `0` (SUCCESS)!
        let low = (code & 0xff) as u8;
        ExitCode::from(if low == 0 { 1 } else { low })
    }
}

#[inline]
fn is_ztest_binary_name(base: &str) -> bool {
    base.eq_ignore_ascii_case("ztest")
        || base.eq_ignore_ascii_case("zentest")
        || base.as_bytes().get(..6).is_some_and(|p| p.eq_ignore_ascii_case(b"ztest-"))
}

fn dispatch_ztest_cli(args: &[OsString]) -> i32 {
    let parsed = match parse_ztest_args(args) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("ztest: {msg}");
            return 2;
        }
    };

    if let Some(ref dir) = parsed.cwd
        && let Err(e) = env::set_current_dir(dir)
    {
        eprintln!("ztest: failed to enter directory `{}`: {e}", dir.display());
        return 2;
    }

    let may_autoupdate = !matches!(
        parsed.action,
        Action::Help
            | Action::Version
            | Action::Update { .. }
            | Action::AutoUpdate { .. }
            | Action::Completions { .. }
            | Action::Bench { .. }
    );

    let code = match parsed.action {
        Action::Help => {
            print_help();
            0
        }
        Action::Version => {
            let _ = std::io::stdout()
                .write_all(concat!("ztest ", env!("CARGO_PKG_VERSION"), "\n").as_bytes());
            0
        }
        Action::Quick { passthrough_args } => select::run_smart_quick(&passthrough_args),
        Action::SmartTest { passthrough_args } => select::run_smart_test(&passthrough_args),
        Action::Failed { passthrough_args } => select::run_last_failed(&passthrough_args),
        Action::Check { fix, paths } => check::run_incremental_check(fix, &paths),
        Action::RunExplicit { cmd, args } => {
            let cmd_str = cmd.to_string_lossy();
            dispatch_wrapped_tool(&cmd, &cmd_str, &args, true)
        }
        Action::Update { check, force, quiet_auto } => update::run_update(check, force, quiet_auto),
        Action::AutoUpdate { mode } => update::run_auto_update_cmd(mode),
        Action::Log { selector, grep, lines, path_only } => {
            tools::run_log_viewer(selector.as_deref(), grep.as_deref(), lines, path_only)
        }
        Action::Verify { cmd_and_args } => tools::run_verify_audit(&cmd_and_args),
        Action::Stats(cmd) => stats::run_stats_cli(cmd),
        Action::Cache { gc, clear, json } => tools::run_cache_command(gc, clear, json),
        Action::AuditAgents { fix, shims, cargo_shim } => {
            agents::run_audit_agents(fix, shims, cargo_shim)
        }
        Action::Agents { print, check, uninstall, targets } => {
            agents::run_agents_command(print, check, uninstall, &targets)
        }
        Action::InstallWrappers { dir, tools } => match install_wrappers(dir.as_deref(), &tools) {
            Ok((d, installed, skipped)) => {
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "ztest wrappers in {}:", d.display());
                for i in installed {
                    let _ = writeln!(out, "  linked:  {i}");
                }
                for (name, why) in skipped {
                    let _ = writeln!(out, "  skipped: {name} ({why})");
                }
                0
            }
            Err(e) => {
                eprintln!("ztest install-wrappers: {e}");
                1
            }
        },
        Action::UninstallWrappers { dir } => match uninstall_wrappers(dir.as_deref()) {
            Ok((d, removed)) => {
                let mut out = std::io::stdout().lock();
                let _ = writeln!(
                    out,
                    "removed {} ztest wrapper(s) from {}",
                    removed.len(),
                    d.display()
                );
                for r in removed {
                    let _ = writeln!(out, "  unlinked: {r}");
                }
                0
            }
            Err(e) => {
                eprintln!("ztest uninstall-wrappers: {e}");
                1
            }
        },
        Action::Doctor { json } => tools::run_doctor(json),
        Action::Bench { json, size_mib, repo_dir } => {
            tools::run_benchmark(json, size_mib, repo_dir.as_deref())
        }
        Action::Completions { shell } => tools::print_completions(&shell),
    };
    if may_autoupdate {
        update::maybe_trigger_background_autoupdate();
    }
    code
}

fn dispatch_wrapped_tool(
    tool_os: &std::ffi::OsStr,
    tool_name: &str,
    raw_args: &[OsString],
    explicit_run: bool,
) -> i32 {
    let resolved = match resolve_real_tool_os(tool_os) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("{msg}");
            return 127;
        }
    };

    let stdout_tty = std::io::stdout().is_terminal();
    let stdin_tty = std::io::stdin().is_terminal();

    let force_distill =
        std::env::var_os("ZTEST_FORCE_DISTILL").is_some_and(|v| v == "1" || v == "true");
    if !explicit_run
        && ((resolved.nested_reentry && !force_distill)
            || should_passthrough(tool_name, raw_args, stdout_tty, stdin_tty))
    {
        direct_exec_tool(&resolved.path, raw_args, &resolved.next_seen);
    }
    if explicit_run
        && (is_raw_bypass_env() || cli::has_machine_or_interactive_flag(tool_name, raw_args))
    {
        direct_exec_tool(&resolved.path, raw_args, &resolved.next_seen);
    }

    let kind = detect_runner(tool_name, raw_args);
    let final_args = prepare_distilled_args(tool_name, raw_args, kind);
    let out = run_distilled_command(
        &resolved.path,
        tool_name,
        &final_args,
        None::<&Path>,
        &resolved.next_seen,
        kind,
    );

    select::persist_wrapper_run_learnings(tool_name, raw_args, kind, &out);

    out.exit_code
}
