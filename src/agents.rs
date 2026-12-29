//! Safe Coding-Agent Wiring (`ztest --audit-agents [--fix] [--shims] [--cargo-shim]`):
//! - Installs clean `zentest` skill/convention files for Claude Code, Codex, Cursor, Grok Build,
//!   Antigravity, OpenCode, Aider, and Raptor.
//! - Optionally wires loop-safe runner shims (`pytest`, `vitest`, `jest`, `nextest`, plus optional
//!   `cargo`) in `~/.local/bin` with `.bak-pre-ztest` backups.
//! - NEVER mutates `AGENTS.md`, `CLAUDE.md`, or shell startup files, and NEVER intercepts
//!   `rg`, `grep`, `find`, `fd`, `cat`, or `git`!

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    cli::env_truthy,
    sys::{atomic_replace_file, atomic_write_private, user_home_dir},
    wrapper::is_ztest_shim_binary,
};

pub(crate) const SKILL_CONTENT: &str = "\
---
name: zentest
description: Use ZenTest (ztest) for lossless-on-failure test/build output distillation, smart affected-test selection (ztest quick), instant failure reruns (ztest failed), cross-worktree incremental lint/typecheck gates (ztest check), and raw log inspection (ztest log).
---

# ZenTest (`ztest`) Agent Guide

`ztest` keeps verification fast and context-window clean across Rust, Python, TypeScript/JS, SQL, and Go without ever dropping compiler errors, assertion diffs, panics, or failing test logs.

## Core Commands

- Run affected tests ordered by historical co-failure priority:
  ```bash
  ztest quick
  ```
- Re-run only the exact tests that failed on the previous run:
  ```bash
  ztest failed
  ```
- Run incremental lint & typecheck (`cargo clippy`/`check`, `ruff` + `ty`, `oxlint`, `sqruff`, `go vet`) using cross-worktree content-addressed stamps:
  ```bash
  ztest check
  ```
- Wrap any explicit test or build command (`pytest`, `cargo test`, `cargo nextest`, `vitest`, `jest`, `go test`):
  ```bash
  ztest run pytest
  ztest run cargo test
  ```
- Inspect the byte-exact raw spillover log from any failure:
  ```bash
  ztest log latest --lines 1:80
  ztest log <run_id> --grep AssertionError
  ```
";

struct AgentSkillSlot {
    label: &'static str,
    detect_dir: &'static str,
    skill_rel: &'static str,
}

const AGENT_SLOTS: &[AgentSkillSlot] = &[
    AgentSkillSlot {
        label: "Claude Code",
        detect_dir: ".claude",
        skill_rel: ".claude/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "Codex",
        detect_dir: ".codex",
        skill_rel: ".codex/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "Cursor",
        detect_dir: ".cursor",
        skill_rel: ".cursor/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "Grok Build",
        detect_dir: ".grok",
        skill_rel: ".grok/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "Antigravity",
        detect_dir: ".gemini",
        skill_rel: ".gemini/antigravity/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "OpenCode",
        detect_dir: ".config/opencode",
        skill_rel: ".config/opencode/skills/zentest/SKILL.md",
    },
    AgentSkillSlot {
        label: "Aider",
        detect_dir: ".config",
        skill_rel: ".config/ztest/aider/CONVENTIONS.zentest.md",
    },
    AgentSkillSlot {
        label: "Raptor",
        detect_dir: ".raptor",
        skill_rel: ".raptor/skills/zentest/SKILL.md",
    },
];

pub(crate) fn run_audit_agents(fix: bool, shims: bool, cargo_shim: bool) -> i32 {
    let Ok(self_exe) = env::current_exe().and_then(fs::canonicalize) else {
        let _ = writeln!(std::io::stderr(), "ztest: cannot resolve current executable path");
        return 1;
    };
    let agent_home = if let Some(custom_home) =
        env::var_os("ZTEST_AGENT_HOME").filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(custom_home);
        if !p.is_absolute() {
            let _ = writeln!(std::io::stderr(), "ztest: ZTEST_AGENT_HOME must be an absolute path");
            return 1;
        }
        p
    } else if let Some(h) = user_home_dir() {
        h
    } else {
        let _ = writeln!(std::io::stderr(), "ztest: HOME is not set");
        return 1;
    };

    let bin_dir = if let Some(custom) = env::var_os("ZTEST_INSTALL_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(custom);
        if !p.is_absolute() {
            let _ =
                writeln!(std::io::stderr(), "ztest: ZTEST_INSTALL_DIR must be an absolute path");
            return 1;
        }
        p
    } else {
        agent_home.join(".local/bin")
    };

    let wire_shims = shims || env_truthy("ZTEST_WIRE_SHIMS");
    let install_all_agents = env_truthy("ZTEST_ALL_AGENTS");

    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "ztest agent & shim audit:\n  ztest binary         : {}\n  shim directory       : {}\n  safety contract      : AGENTS.md untouched; rg/grep/find/cat/git never intercepted",
        self_exe.display(),
        bin_dir.display()
    );
    drop(out);

    // 1. Agent skill files check / install
    for slot in AGENT_SLOTS {
        let base_exists = install_all_agents || agent_home.join(slot.detect_dir).is_dir();
        let target = agent_home.join(slot.skill_rel);
        let up_to_date = fs::read_to_string(&target).is_ok_and(|s| s == SKILL_CONTENT);

        if fix && base_exists && !up_to_date {
            if let Err(e) = atomic_write_private(&target, "skill", SKILL_CONTENT.as_bytes()) {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest: failed writing {} skill at {}: {e}",
                    slot.label,
                    target.display()
                );
                return 1;
            }
            let _ = fs::set_permissions(&target, file_mode_0644_or_default(&target));
            let _ = writeln!(
                std::io::stdout(),
                "  skill {:<14} : INSTALLED ({})",
                slot.label,
                target.display()
            );
        } else {
            let st = if up_to_date {
                "ACTIVE"
            } else if base_exists {
                "missing (run `ztest --audit-agents --fix`)"
            } else {
                "tool not installed (skipped)"
            };
            let _ = writeln!(std::io::stdout(), "  skill {:<14} : {st}", slot.label);
        }
    }

    // 2. Runner shims check / install (`pytest`, `vitest`, `jest`, `nextest`, optional `cargo`)
    let mut shim_names = vec!["pytest", "vitest", "jest", "nextest"];
    let cargo_exe_probe = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    if cargo_shim
        || env_truthy("ZTEST_WIRE_CARGO")
        || is_ztest_shim_binary(&bin_dir.join(cargo_exe_probe))
    {
        shim_names.push("cargo");
    }

    for name in shim_names {
        let exe_name = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        let shim_path = bin_dir.join(&exe_name);
        let active = is_active_ztest_shim(&shim_path, &self_exe);
        let already_ztest_shim = is_ztest_shim_binary(&shim_path);

        if fix && !active && (wire_shims || already_ztest_shim) {
            if let Err(e) = install_single_shim(&bin_dir, &exe_name, &self_exe) {
                let _ = writeln!(
                    std::io::stderr(),
                    "ztest: failed wiring shim {}: {e}",
                    shim_path.display()
                );
                return 1;
            }
            let _ = writeln!(
                std::io::stdout(),
                "  shim  {:<14} : WIRED -> {}",
                exe_name,
                self_exe.display()
            );
        } else {
            let st = if active {
                "ACTIVE -> routes through ztest"
            } else {
                "opt-in (pass `--fix --shims` or `install.sh --auto`)"
            };
            let _ = writeln!(std::io::stdout(), "  shim  {:<14} : {st}", exe_name);
        }
    }

    0
}

fn is_active_ztest_shim(shim: &Path, self_exe: &Path) -> bool {
    #[cfg(not(windows))]
    {
        fs::canonicalize(shim).is_ok_and(|c| c == self_exe)
    }
    #[cfg(windows)]
    {
        if fs::canonicalize(shim).is_ok_and(|c| c == self_exe) {
            return true;
        }
        // On Windows where shims may be hardlinks or copies, verify byte-size & mtime match
        // `self_exe` so upgrading `ztest.exe` refreshes stale shim copies/hardlinks!
        if !is_ztest_shim_binary(shim) {
            return false;
        }
        let (Ok(m_shim), Ok(m_self)) = (fs::metadata(shim), fs::metadata(self_exe)) else {
            return false;
        };
        m_shim.len() == m_self.len() && m_shim.modified().ok() == m_self.modified().ok()
    }
}

fn verify_safe_bin_dir_ancestors(bin_dir: &Path) -> std::io::Result<()> {
    for anc in bin_dir.ancestors() {
        if anc.as_os_str().is_empty() {
            break;
        }
        if let Ok(meta) = fs::symlink_metadata(anc) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing symlinked path ancestor {}", anc.display()),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let uid = meta.uid();
                if uid != 0 && uid != crate::sys::euid() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("ancestor {} owned by another user", anc.display()),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn install_single_shim(bin_dir: &Path, exe_name: &str, self_exe: &Path) -> std::io::Result<()> {
    verify_safe_bin_dir_ancestors(bin_dir)?;
    fs::create_dir_all(bin_dir)?;
    let meta = fs::symlink_metadata(bin_dir)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing symlinked bin directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != crate::sys::euid() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "bin directory owned by another user",
            ));
        }
    }

    let shim_path = bin_dir.join(exe_name);
    let pid = std::process::id();
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let staged = bin_dir.join(format!(".{exe_name}.ztest-stage.{pid}.{nonce:x}"));
    let _ = fs::remove_file(&staged);
    stage_link_or_copy(self_exe, &staged)?;

    if let Ok(existing_meta) = shim_path.symlink_metadata()
        && !is_ztest_shim_binary(&shim_path)
        && !is_active_ztest_shim(&shim_path, self_exe)
    {
        let backup = bin_dir.join(format!("{exe_name}.bak-pre-ztest"));
        if backup.symlink_metadata().is_ok() {
            let rotated = bin_dir.join(format!("{exe_name}.bak-pre-ztest.{pid}.{nonce:x}"));
            if let Err(e) = fs::rename(&backup, &rotated) {
                let _ = fs::remove_file(&staged);
                return Err(e);
            }
        }
        let bak_stage = bin_dir.join(format!(".{exe_name}.bak-stage.{pid}.{nonce:x}"));
        let _ = fs::remove_file(&bak_stage);
        let backed = if existing_meta.file_type().is_symlink() {
            fs::read_link(&shim_path).and_then(|tgt| create_symlink(&tgt, &bak_stage))
        } else {
            fs::copy(&shim_path, &bak_stage).map(|_| ())
        };
        if let Err(e) = backed.and_then(|()| atomic_replace_file(&bak_stage, &backup)) {
            let _ = fs::remove_file(&bak_stage);
            let _ = fs::remove_file(&staged);
            return Err(e);
        }
    }

    if let Err(e) = atomic_replace_file(&staged, &shim_path) {
        let _ = fs::remove_file(&staged);
        return Err(e);
    }
    Ok(())
}

fn create_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(src, dst);
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(src, dst);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst);
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "symlinks unsupported"))
    }
}

fn stage_link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    match create_symlink(src, dst) {
        Ok(()) => Ok(()),
        #[cfg(not(windows))]
        Err(e) => Err(e),
        #[cfg(windows)]
        Err(_) => {
            if fs::hard_link(src, dst).is_ok() {
                return Ok(());
            }
            fs::copy(src, dst).map(|_| ())
        }
    }
}

fn file_mode_0644_or_default(p: &Path) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = p;
        fs::Permissions::from_mode(0o644)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(p)
            .map(|m| m.permissions())
            .unwrap_or_else(|_| fs::metadata(".").expect("cwd metadata").permissions())
    }
}
