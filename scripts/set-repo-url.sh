#!/usr/bin/env bash
# Update or audit the GitHub repository slug across Cargo.toml, scripts, docs, and site/index.html.
set -euo pipefail
[[ $# -eq 1 ]] || { echo "Usage: ./scripts/set-repo-url.sh <github-owner/repo> | --check" >&2; exit 2; }
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

python3 - "$ROOT_DIR" "$1" <<'PY'
from contextlib import suppress
from pathlib import Path
import os, re, sys, tempfile

SLUG_RE = re.compile(
    r"^(?![^/]*--)[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?/"
    r"(?!\.+$)(?!.*\.\.)(?!.*\.[Gg][Ii][Tt]$)[A-Za-z0-9._-]{1,100}$",
    re.ASCII,
)
root, arg = Path(sys.argv[1]), sys.argv[2]
if arg != "--check" and not SLUG_RE.match(arg):
    sys.exit(print(f"error: invalid GitHub slug '{arg}' (expected <owner>/<repo> without '.git', or --check)", file=sys.stderr) or 2)

placeholder, cargo = "PedroACFerreira/ZenTest", root / "Cargo.toml"
m = re.search(r'^repository\s*=\s*"https://github\.com/([^/"\s]+/[^/"\s]+?)(?:\.git)?(?:/[^"\s]*)?"', cargo.read_text("utf-8") if cargo.is_file() else "", re.M)
old_slug = m.group(1) if m else placeholder

required = [
    "Cargo.toml",
    "README.md",
    "scripts/install.sh",
    "scripts/install.ps1",
    "site/index.html",
]
targets = required + [
    "SECURITY.md",
    "CHANGELOG.md",
    "skills/zentest/SKILL.md",
    ".agents/skills/zentest/SKILL.md",
]
if missing := [r for r in targets if not (root / r).is_file()]:
    sys.exit(print(f"FAIL: missing target files in set-repo-url.sh: {missing}", file=sys.stderr) or 1)

if arg == "--check":
    if desynced := [r for r in required if old_slug not in (root / r).read_text("utf-8")]:
        sys.exit(print(f"FAIL: target files out of sync with current slug '{old_slug}': {desynced}", file=sys.stderr) or 1)
    print(f"OK: '{old_slug}' synchronized across {len(required)} core files.")
    sys.exit(0)

slugs = tuple(dict.fromkeys((old_slug, placeholder)))
slug_map = {s.lower(): arg.lower() for s in slugs} | {s: arg for s in slugs}
slug_re = re.compile("|".join(re.escape(k) for k in sorted(slug_map, key=len, reverse=True)))
updated = 0
for rel in targets:
    wt = (root / rel).resolve()
    txt = wt.read_text("utf-8")
    if (replaced := slug_re.sub(lambda m: slug_map[m.group(0)], txt)) != txt:
        fd, tmp = tempfile.mkstemp(prefix=f".{wt.name}.", dir=wt.parent)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write(replaced)
            os.chmod(tmp, wt.stat().st_mode & 0o777)
            os.replace(tmp, wt)
        except BaseException:
            with suppress(OSError):
                os.unlink(tmp)
            raise
        updated += 1
        print(f"  updated {rel}")
print(f"Already set to {arg}." if updated == 0 else f"Updated {updated} file(s) from {old_slug} -> {arg}.")
PY
