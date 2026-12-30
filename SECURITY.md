# Security Policy

## Scope and Threat Model

`ZenTest` (`ztest`) is a local CLI accelerator and test output distiller. It runs with your user permissions and does not install a long-running daemon. Test, check, and distill commands make no network requests. `ztest update` and the background auto-update check talk only to this repository's GitHub Releases: they download `SHA256SUMS` and the archive for this OS, verify the digest, then atomically replace the binary and copied shims. That background check runs at most once every 24 hours and does not block the command in front of it. Set `ZTEST_NO_AUTO_UPDATE=1`, run `ztest auto-update off`, or pass `--no-auto-update` (`install.sh`) / `-NoAutoUpdate` (`install.ps1`) to keep it off. Caches stay in `~/.cache/ztest` (`0700` directory mode, `0600` file mode on Unix, `%LOCALAPPDATA%\ztest` on Windows).

Key local safety invariants:

1. **No `/tmp` or shared world-writable directory usage:** `ztest` refuses symlinked or foreign-owned cache directories (`O_NOFOLLOW | O_DIRECTORY`) and never writes to `/tmp`, `/var/tmp`, or `/dev/shm`. Update staging uses the private cache directory, then an atomic rename onto the installed binary.
2. **Authenticated cache envelopes:** `ZTESTIDX`, `ZTCOFAIL`, `ZTFAILED`, `ZTESTCHK`, and `ZTESTFLT` records carry a keyed 64-bit MAC tag derived from a private `0600` per-user secret; corrupted or tampered files fail closed and rebuild cleanly.
3. **Strict machine-caller and interactive TTY handoff:** Interactive terminals (`isatty(stdout)`) and structured output flags (`--json`, `--junit-xml`, `--message-format=json`, `-json`) `execvp` directly into the stock tool without altering a single byte.
4. **Non-invasive agent setup:** `ztest --audit-agents` never edits `AGENTS.md`, `CLAUDE.md`, or shell startup files, and never wraps `rg`, `grep`, `find`, `fd`, `cat`, or `git`.
5. **Release bytes are checked before swap:** `ztest update` refuses an archive whose SHA-256 does not match the `SHA256SUMS` entry for that file. The new binary is written beside the old one and renamed into place, so a failed swap leaves the previous binary installed. Copied shims in the same directory are swapped the same way.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories on the repository rather than opening a public issue. Include a minimal reproduction and affected OS/version.
