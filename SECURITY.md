# Security Policy

## Scope and Threat Model

`ZenTest` (`ztest`) is a local CLI accelerator and test output distiller. It runs entirely with your user permissions, requires no background daemon, makes zero network requests, and writes external caches only to `~/.cache/ztest` (`0700` directory mode, `0600` file mode on Unix, `%LOCALAPPDATA%\ztest` on Windows).

Key local safety invariants:

1. **No `/tmp` or shared world-writable directory usage:** `ztest` refuses symlinked or foreign-owned cache directories (`O_NOFOLLOW | O_DIRECTORY`) and never writes to `/tmp`, `/var/tmp`, or `/dev/shm`.
2. **Authenticated cache envelopes:** `ZTESTIDX`, `ZTCOFAIL`, `ZTFAILED`, `ZTESTCHK`, and `ZTESTFLT` records carry a keyed 64-bit MAC tag derived from a private `0600` per-user secret; corrupted or tampered files fail closed and rebuild cleanly.
3. **Strict machine-caller and interactive TTY handoff:** Interactive terminals (`isatty(stdout)`) and structured output flags (`--json`, `--junit-xml`, `--message-format=json`, `-json`) `execvp` directly into the stock tool without altering a single byte.
4. **Non-invasive agent setup:** `ztest --audit-agents` never edits `AGENTS.md`, `CLAUDE.md`, or shell startup files, and never wraps `rg`, `grep`, `find`, `fd`, `cat`, or `git`.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories on the repository rather than opening a public issue. Include a minimal reproduction and affected OS/version.
