# Security Policy

## Scope

`ZenTest` (`ztest`) is a local command-line wrapper for test runners and linters. It runs with your normal user permissions and does not install a background daemon.

Test, check, and log commands make no network requests. `ztest update` and the optional daily background update check talk only to this repository's GitHub Releases over HTTPS: they download `SHA256SUMS` and the release archive for your platform, verify the SHA-256 checksum before unpacking, reject archives containing symlinks or parent-directory paths, and replace the installed binary in one atomic rename. Set `ZTEST_NO_AUTO_UPDATE=1`, run `ztest auto-update off`, or pass `--no-auto-update` (`install.sh`) / `-NoAutoUpdate` (`install.ps1`) to keep background update checks off.

Local safety guarantees:

1. **Private cache directories only:** All logs and caches stay inside `~/.cache/ztest` on Unix (owner-only permissions) or `%LOCALAPPDATA%\ztest` on Windows. ZenTest refuses symlinked or foreign-owned cache folders and never writes to `/tmp`, `/var/tmp`, or `.git/`.
2. **Tamper-checked cache files:** Cached import maps, check results, and failure history are signed with a private per-user key; corrupted or modified cache files are discarded and rebuilt automatically.
3. **Untouched interactive and machine output:** Human terminals and machine-readable flags (`--json`, `--junit-xml`, `--message-format=json`, `-json`) hand straight off to your installed tool without changing a single byte.
4. **Non-invasive agent setup:** `ztest --audit-agents` never edits `AGENTS.md`, `CLAUDE.md`, or shell startup files, and never wraps `rg`, `grep`, `find`, `fd`, `cat`, or `git`.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories on this repository rather than opening a public issue, including steps to reproduce and the affected operating system and version.
