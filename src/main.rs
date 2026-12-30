//! `ztest` — Single-binary Rust CLI & transparent polyglot test/build output distiller,
//! smart affected-test selector, incremental content-hashed checker, and swarm process guard.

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
mod wrapper;

use std::{
    env,
    ffi::OsString,
    io::IsTerminal,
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
    let rest: Vec<OsString> = os_args.collect();

    let invoked_name = argv0.to_string_lossy();
    let base = tool_basename(&invoked_name);

    let code = if is_ztest_binary_name(base) {
        dispatch_ztest_cli(&rest)
    } else {
        let base_os = Path::new(&argv0).file_name().unwrap_or(argv0.as_os_str());
        dispatch_wrapped_tool(base_os, base, &rest, false)
    };

    ExitCode::from((code & 0xff) as u8)
}

fn is_ztest_binary_name(base: &str) -> bool {
    matches!(base, "ztest" | "zentest") || base.starts_with("ztest-")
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

    match parsed.action {
        Action::Help => {
            print_help();
            0
        }
        Action::Version => {
            println!("ztest {}", env!("CARGO_PKG_VERSION"));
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
                println!("ztest wrappers in {}:", d.display());
                for i in installed {
                    println!("  linked:  {i}");
                }
                for (name, why) in skipped {
                    println!("  skipped: {name} ({why})");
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
                println!("removed {} ztest wrapper(s) from {}", removed.len(), d.display());
                for r in removed {
                    println!("  unlinked: {r}");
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
    }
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

    let force_distill = std::env::var_os("ZTEST_FORCE_DISTILL")
        .is_some_and(|v| v == "1" || v == "true");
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

    if matches!(
        kind,
        cli::RunnerKind::CargoTest
            | cli::RunnerKind::CargoNextest
            | cli::RunnerKind::Pytest
            | cli::RunnerKind::Unittest
            | cli::RunnerKind::Vitest
            | cli::RunnerKind::Jest
            | cli::RunnerKind::GoTest
    ) {
        let tag = match kind {
            cli::RunnerKind::CargoNextest => "cargo-nextest",
            cli::RunnerKind::CargoTest => "cargo-test",
            cli::RunnerKind::Pytest => "pytest",
            cli::RunnerKind::Unittest => "unittest",
            cli::RunnerKind::Vitest => "vitest",
            cli::RunnerKind::Jest => "jest",
            cli::RunnerKind::GoTest => "go-test",
            _ => tool_name,
        };
        select::persist_run_outcomes_from_wrapper(None, tag, &out);
    }

    out.exit_code
}
