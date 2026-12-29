//! `ZenTest` (`ztest`) — Lossless-on-failure test/build output distiller, affected-test
//! selector, cross-worktree incremental verification gate, and headless agent process guard.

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

use std::{env, ffi::OsString, hint::black_box, io::Write, process};

use crate::{
    cache::{record_single_runner_outcome, run_log_query},
    check::run_incremental_check,
    cli::{Route, classify_invocation},
    distill::run_distilled_command,
    guard::{direct_exec_tool, normalize_sigchld, singleflight::find_workspace_root},
    select::{run_rerun_failed, run_smart_quick},
    tools::run_meta,
    wrapper::{ZTEST_SELF_MARKER, parse_seen_bins_env, resolve_real_tool_binary},
};

fn main() {
    // Anchor `.rodata` self-marker so stripped LTO binaries always retain `ZTEST_SELF7C3E9A`.
    black_box(&ZTEST_SELF_MARKER);
    normalize_sigchld();

    let mut raw_args = env::args_os();
    let argv0 = raw_args.next().unwrap_or_else(|| OsString::from("ztest"));
    let args: Vec<OsString> = raw_args.collect();

    let code = match classify_invocation(&argv0, &args) {
        Route::DirectPassthrough { tool_name, args } => {
            let seen = parse_seen_bins_env();
            let repo_root = env::current_dir().ok().map(|d| find_workspace_root(&d));
            let Some((bin, next_seen)) =
                resolve_real_tool_binary(&tool_name, &seen, repo_root.as_deref(), true)
            else {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest: stock binary '{tool_name}' not found on PATH"
                );
                process::exit(127);
            };
            direct_exec_tool(&bin, &args, &next_seen);
        }
        Route::DistilledExec { tool_name, args, kind, record_failures } => {
            let seen = parse_seen_bins_env();
            let repo_root = env::current_dir().ok().map(|d| find_workspace_root(&d));
            let Some((bin, next_seen)) =
                resolve_real_tool_binary(&tool_name, &seen, repo_root.as_deref(), true)
            else {
                let _ =
                    writeln!(std::io::stderr(), "ztest: command '{tool_name}' not found on PATH");
                process::exit(127);
            };
            let out = run_distilled_command(&bin, &tool_name, &args, None, &next_seen, kind);
            if record_failures {
                record_single_runner_outcome(kind, &tool_name, out.exit_code, &out.failed_targets);
            }
            out.exit_code
        }
        Route::SmartQuick { all, base_rev, extra_args } => {
            run_smart_quick(all, base_rev.as_deref(), &extra_args)
        }
        Route::RerunFailed { extra_args } => run_rerun_failed(&extra_args),
        Route::IncrementalCheck { all, paths } => run_incremental_check(all, &paths),
        Route::InspectLog(q) => run_log_query(q),
        Route::Meta(m) => run_meta(m),
    };

    process::exit(code);
}
