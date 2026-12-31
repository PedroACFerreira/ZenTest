//! Version-stamped multi-agent instruction & skill installer (`ztest --agents` &
//! `ztest --audit-agents [--fix] [--shims] [--cargo-shim]`) across all 8 coding agent surfaces:
//! Claude Code, Codex, Cursor, Grok Build, Gemini Antigravity, OpenCode, Aider, and Raptor.
//!
//! Safety invariants:
//! - Uses `atomic_write_public_file` (`0644`) so existing home/config directory permissions stay untouched.
//! - NEVER edits `AGENTS.md`, `CLAUDE.md`, or shell rc files.
//! - NEVER touches `rg`, `grep`, `find`, `fd`, `cat`, or `git`.
//! - When `--shims` is passed, backs up any existing non-`ztest` runner to `<tool>.bak-pre-ztest[.N]`
//!   (`<tool>.bak-pre-ztest[.N].exe` on Windows).

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use crate::{
    sys::{atomic_write_public_file, same_file_identity, user_home_dir},
    wrapper::{
        create_shim_link_or_copy, is_existing_ztest_shim, latest_backup, next_backup_path,
        platform_shim_filename, resolve_real_tool,
    },
};

const BEGIN_MARKER_PREFIX: &str = "<!-- ztest:agent:v";
const END_MARKER: &str = "<!-- /ztest:agent -->";

fn resolve_agent_home() -> Option<PathBuf> {
    env::var_os("ZTEST_AGENT_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(user_home_dir)
}

fn resolve_install_dir(agent_home: &Path) -> PathBuf {
    env::var_os("ZTEST_INSTALL_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_home.join(".local").join("bin"))
}

pub(crate) fn run_audit_agents(fix: bool, shims: bool, cargo_shim: bool) -> i32 {
    let Some(home) = resolve_agent_home() else {
        eprintln!("ztest --audit-agents: HOME is not set");
        return 1;
    };
    let code = run_agents_command(false, !fix, false, &[]);
    if code != 0 && !fix {
        return code;
    }
    if shims {
        let install_dir = resolve_install_dir(&home);
        if let Err(e) = wire_backed_up_shims(&install_dir, cargo_shim) {
            eprintln!("ztest --audit-agents --shims: {e}");
            return 1;
        }
    }
    code
}

/// Agents that currently have our skill file, whatever its version.
pub(crate) fn installed_agents() -> Vec<&'static str> {
    let Some(home) = resolve_agent_home() else { return Vec::new() };
    resolve_targets(&home, &[])
        .iter()
        .filter(|t| matches!(check_target(t), "up-to-date" | "outdated"))
        .map(|t| t.name)
        .collect()
}

pub(crate) fn run_agents_command(
    print_only: bool,
    check_only: bool,
    uninstall: bool,
    requested_targets: &[String],
) -> i32 {
    if print_only {
        print!("{}", render_agent_block());
        return 0;
    }

    let Some(home) = resolve_agent_home() else {
        eprintln!("ztest --agents: HOME is not set");
        return 1;
    };

    let targets = resolve_targets(&home, requested_targets);
    let (mut stale_or_missing, mut done, mut failed) = (0usize, 0usize, 0usize);

    for target in targets {
        if uninstall {
            match uninstall_target(&target) {
                Ok(true) => println!("removed ztest agent skill: {}", target.path.display()),
                Ok(false) => {}
                Err(e) => {
                    eprintln!("ztest --agents: {}: {e}", target.path.display());
                    failed += 1;
                }
            }
            continue;
        }

        if check_only {
            let status = check_target(&target);
            println!("{:<10} {:<12} {}", target.name, status, target.path.display());
            if status != "up-to-date" {
                stale_or_missing += 1;
            }
            continue;
        }

        match install_target(&target) {
            Ok(action) => {
                println!("{:<10} {:<12} {}", target.name, action, target.path.display());
                done += 1;
            }
            // One unusual agent folder must not cost the other agents their skill.
            Err(e) => {
                eprintln!(
                    "ztest --agents: skipped {}: {}: {e}",
                    target.name,
                    target.path.display()
                );
                failed += 1;
            }
        }
    }

    i32::from(stale_or_missing > 0 || (failed > 0 && done == 0))
}

struct AgentTarget {
    name: &'static str,
    probe_dir: PathBuf,
    path: PathBuf,
}

fn resolve_targets(home: &Path, requested: &[String]) -> Vec<AgentTarget> {
    let all = vec![
        AgentTarget {
            name: "claude",
            probe_dir: home.join(".claude"),
            path: home.join(".claude/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "codex",
            probe_dir: home.join(".codex"),
            path: home.join(".codex/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "cursor",
            probe_dir: home.join(".cursor"),
            path: home.join(".cursor/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "grok",
            probe_dir: home.join(".grok"),
            path: home.join(".grok/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "gemini",
            probe_dir: home.join(".gemini"),
            path: home.join(".gemini/antigravity/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "opencode",
            probe_dir: home.join(".config/opencode"),
            path: home.join(".config/opencode/skills/zentest/SKILL.md"),
        },
        AgentTarget {
            name: "aider",
            probe_dir: home.join(".config"),
            path: home.join(".config/ztest/aider/CONVENTIONS.zentest.md"),
        },
        AgentTarget {
            name: "raptor",
            probe_dir: home.join(".raptor"),
            path: home.join(".raptor/skills/zentest/SKILL.md"),
        },
    ];
    if requested.is_empty() {
        return all.into_iter().filter(|t| t.probe_dir.exists()).collect();
    }
    all.into_iter()
        .filter(|t| requested.iter().any(|r| r.eq_ignore_ascii_case(t.name) || r == "all"))
        .collect()
}

#[cold]
fn wire_backed_up_shims(install_dir: &Path, include_cargo: bool) -> Result<(), String> {
    let self_exe = env::current_exe()
        .and_then(|p| fs::canonicalize(&p).map(crate::sys::strip_windows_verbatim).or(Ok(p)))
        .map_err(|e| format!("failed to locate ztest executable: {e}"))?;
    fs::create_dir_all(install_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", install_dir.display()))?;

    let mut tools = vec![
        "pytest",
        "uv",
        "uvx",
        "vitest",
        "jest",
        "nextest",
        "cargo-nextest",
        "go",
        "ruff",
        "ty",
        "oxlint",
    ];
    if include_cargo {
        tools.push("cargo");
    }

    for tool in tools {
        let link_path = install_dir.join(platform_shim_filename(tool));
        if let Ok(lmeta) = fs::symlink_metadata(&link_path) {
            if is_existing_ztest_shim(&link_path, &lmeta, &self_exe) {
                // Point a shim of another `ztest` build at this one; it works either way.
                if !same_file_identity(&link_path, &self_exe)
                    && let Err(e) = create_shim_link_or_copy(&self_exe, &link_path)
                {
                    eprintln!("ztest --shims: kept the old `{tool}` shim: {e}");
                }
                continue;
            }
            // NEVER delete a live non-ztest script/binary! Copy/hardlink backup BEFORE atomic replace
            // so `link_path` is NEVER missing from PATH even for 1 nanosecond!
            let dst_bak = next_backup_path(&link_path).ok_or_else(|| {
                format!("refusing to overwrite `{}`: backup slots exhausted", link_path.display())
            })?;
            if lmeta.file_type().is_symlink() {
                #[cfg(unix)]
                {
                    let target = fs::read_link(&link_path).map_err(|e| {
                        format!("failed reading symlink `{}`: {e}", link_path.display())
                    })?;
                    std::os::unix::fs::symlink(&target, &dst_bak).map_err(|e| {
                        format!("failed backing up symlink `{}`: {e}", dst_bak.display())
                    })?;
                }
                #[cfg(not(unix))]
                {
                    fs::rename(&link_path, &dst_bak)
                        .map_err(|e| format!("failed backing up `{}`: {e}", link_path.display()))?;
                }
            } else if fs::hard_link(&link_path, &dst_bak).is_err() {
                fs::copy(&link_path, &dst_bak)
                    .inspect_err(|_| drop(fs::remove_file(&dst_bak)))
                    .map_err(|e| {
                        format!(
                            "failed backing up `{}` -> `{}`: {e}",
                            link_path.display(),
                            dst_bak.display()
                        )
                    })?;
            }
        } else if latest_backup(&link_path).is_none() && resolve_real_tool(tool).is_err() {
            continue; // Not installed: a shim would only make `command -v` lie.
        }
        create_shim_link_or_copy(&self_exe, &link_path)?;
    }
    Ok(())
}

fn render_skill_markdown() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    format!(
        "\
---
name: zentest
description: Use ZenTest (ztest) for lossless-on-failure test/build output distillation, smart affected-test selection (ztest quick), incremental content-hashed checks (ztest check), failed-only reruns (ztest failed), and swarm-safe orphan/singleflight execution across Rust, Python, TypeScript/JS, and Go.
---

{BEGIN_MARKER_PREFIX}{ver} -->
# ZenTest (`ztest`) — Agent Test & Build Discipline

Prefer `ztest` over raw verbose test/linter invocations so passing chatter is folded into 1 line while **100% of compiler errors, panics, tracebacks, assertion diffs, and file:line:col locations** are preserved verbatim:

1. **Fast inner-loop edit verification:** `ztest quick` (runs only tests affected by `git status`/diff; falls back to full suite on config/fixture changes).
2. **Incremental lint + typecheck:** `ztest check` (content-hash cached across linked git worktrees; `ztest check --fix` to auto-fix).
3. **Re-run only what just failed:** `ztest failed` (isolated per worktree).
4. **Full suite (failed-first + distilled):** `ztest test` or `ztest run <cmd> [args...]`.
5. **Inspect raw spillover log on demand:** `ztest log latest` or `ztest log <run_id> --grep <pattern>`.
6. **Bypass when raw/interactive output is required:** `ZTEST_PASSTHROUGH=1 <cmd>` (automatic on `--json`, `--nocapture`, `--pdb`, `--watch`, `-s`).
{END_MARKER}
"
    )
}

pub(crate) fn render_agent_block() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    format!(
        "\
{BEGIN_MARKER_PREFIX}{ver} -->
## ZenTest (`ztest`)
- Inner-loop affected tests: `ztest quick` | Failed-only rerun: `ztest failed` | Incremental lint/typecheck: `ztest check`
- Explicit command distillation: `ztest run <cargo|pytest|vitest|jest|go ...>` | Raw log: `ztest log latest`
{END_MARKER}
"
    )
}

fn check_target(t: &AgentTarget) -> &'static str {
    let Ok(existing) = fs::read_to_string(&t.path) else {
        return "missing";
    };
    let stamp = format!("{BEGIN_MARKER_PREFIX}{} -->", env!("CARGO_PKG_VERSION"));
    if existing.contains(&stamp) {
        "up-to-date"
    } else if existing.contains(BEGIN_MARKER_PREFIX) {
        "outdated"
    } else {
        "unmanaged"
    }
}

fn install_target(t: &AgentTarget) -> std::io::Result<&'static str> {
    let desired = render_skill_markdown();
    // Bytes, not `read_to_string`: a non-UTF-8 or unreadable file must never look like "no file".
    let existing = match fs::read(&t.path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if let Some(existing) = existing {
        if existing == desired.as_bytes() {
            return Ok("unchanged");
        }
        // Preserve any hand-written unmanaged skill file by backing it up before replacing!
        let saved = latest_backup(&t.path).and_then(|b| fs::read(b).ok());
        if !String::from_utf8_lossy(&existing).contains(BEGIN_MARKER_PREFIX)
            && saved.as_ref() != Some(&existing)
        {
            let bak_path = next_backup_path(&t.path)
                .ok_or_else(|| std::io::Error::other("backup slots exhausted"))?;
            // Drop a partial copy, or the next run would mistake it for a finished backup.
            fs::copy(&t.path, &bak_path).inspect_err(|_| drop(fs::remove_file(&bak_path)))?;
        }
        atomic_write_public_file(&t.path, "skill", desired.as_bytes())?;
        return Ok("updated");
    }
    atomic_write_public_file(&t.path, "skill", desired.as_bytes())?;
    Ok("installed")
}

/// Removes our skill file and puts back the hand-written one it replaced, if any.
fn uninstall_target(t: &AgentTarget) -> std::io::Result<bool> {
    let existing = fs::read(&t.path);
    let missing = existing.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let ours = existing.is_ok_and(|b| String::from_utf8_lossy(&b).contains(BEGIN_MARKER_PREFIX));
    if !ours && !missing {
        return Ok(false);
    }
    if let Some(backup) = latest_backup(&t.path) {
        fs::rename(backup, &t.path)?;
        return Ok(true);
    }
    if ours {
        fs::remove_file(&t.path)?;
        if let Some(parent) = t.path.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
    Ok(ours)
}
