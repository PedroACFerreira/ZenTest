#!/usr/bin/env bash
# ZenTest (`ztest`) installer & clean uninstaller (Linux / macOS / BSD)
# Safety guarantees:
#   - Never writes to /tmp, /var/tmp, or /dev/shm (uses safe $TMPDIR or ~/.cache/ztest/build-tmp).
#   - Never edits AGENTS.md, CLAUDE.md, or shell rc files.
#   - Never intercepts rg, grep, find, fd, cat, or git.
#   - Backs up any existing runner shim to <tool>.bak-pre-ztest before wiring (--auto / --shims).
set -euo pipefail

REPO_SLUG="${ZTEST_REPO_SLUG:-PedroACFerreira/ZenTest}"
INSTALL_DIR="${ZTEST_INSTALL_DIR:-$HOME/.local/bin}"
AGENT_HOME="${ZTEST_AGENT_HOME:-$HOME}"

RAW_TMP="${TMPDIR:-}"
if [[ -z "$RAW_TMP" || "$RAW_TMP" == /tmp || "$RAW_TMP" == /tmp/* || "$RAW_TMP" == /var/tmp* || "$RAW_TMP" == /dev/shm* || "$RAW_TMP" == /run/shm* || "$RAW_TMP" == /private/tmp* || "$RAW_TMP" == /private/var/tmp* ]]; then
  SCRATCH_BASE="$HOME/.cache/ztest/build-tmp"
  OWN_SCRATCH_BASE=1
else
  SCRATCH_BASE="$RAW_TMP"
  OWN_SCRATCH_BASE=0
fi

MODE="install"
WIRE_SHIMS=0
WIRE_CARGO=0
FROM_SOURCE=""
AUTO_UPDATE=1

while [[ $# -gt 0 ]]; do
  case "$1" in
    --auto)
      WIRE_SHIMS=1
      shift
      ;;
    --shims)
      WIRE_SHIMS=1
      shift
      ;;
    --cargo-shim)
      WIRE_SHIMS=1
      WIRE_CARGO=1
      shift
      ;;
    --bin-only)
      WIRE_SHIMS=0
      shift
      ;;
    --no-auto-update)
      AUTO_UPDATE=0
      shift
      ;;
    --from-source)
      if [[ $# -lt 2 ]]; then
        echo "install.sh: --from-source requires a directory path" >&2
        exit 2
      fi
      FROM_SOURCE="$2"
      shift 2
      ;;
    --uninstall)
      MODE="uninstall"
      shift
      ;;
    -h|--help)
      cat <<'EOF'
ZenTest (ztest) installer

Usage:
  install.sh                    Install ztest + agent skills (shims opt-in)
  install.sh --auto             Install ztest + agent skills + loop-safe runner shims
  install.sh --from-source DIR  Build & install from local source checkout
  install.sh --no-auto-update   Install with background auto-updates turned off
  install.sh --uninstall        Restore any .bak-pre-ztest shims and remove ztest
EOF
      exit 0
      ;;
    *)
      echo "install.sh: unknown option: $1" >&2
      exit 2
      ;;
  esac
done

is_ztest_target() {
  local target="$1"
  if [[ -L "$target" ]]; then
    local dest base
    dest="$(readlink "$target" || true)"
    base="$(basename "$dest")"
    [[ "$base" == "ztest" || "$base" == "zentest" ]]
    return
  fi
  if [[ -f "$target" ]]; then
    LC_ALL=C grep -aq "ZTEST_SELF7C3E9A" "$target" 2>/dev/null
    return
  fi
  return 1
}

restore_or_remove_shim() {
  local tool="$1"
  local target="$INSTALL_DIR/$tool"
  local backup="$INSTALL_DIR/$tool.bak-pre-ztest"
  if [[ -e "$backup" || -L "$backup" ]]; then
    if [[ ! -e "$target" && ! -L "$target" ]] || is_ztest_target "$target"; then
      mv -f "$backup" "$target"
      echo "  restored original $target"
    fi
  elif is_ztest_target "$target"; then
    rm -f "$target"
    echo "  removed ztest shim $target"
  fi
}

if [[ "$MODE" == "uninstall" ]]; then
  echo "Uninstalling ZenTest from $INSTALL_DIR ..."
  for tool in pytest uv vitest jest nextest cargo-nextest cargo go ruff ty oxlint; do
    restore_or_remove_shim "$tool"
  done
  rm -f "$INSTALL_DIR/ztest"
  rm -rf \
    "$AGENT_HOME/.claude/skills/zentest" \
    "$AGENT_HOME/.codex/skills/zentest" \
    "$AGENT_HOME/.cursor/skills/zentest" \
    "$AGENT_HOME/.grok/skills/zentest" \
    "$AGENT_HOME/.gemini/antigravity/skills/zentest" \
    "$AGENT_HOME/.config/opencode/skills/zentest" \
    "$AGENT_HOME/.config/ztest/aider" \
    "$AGENT_HOME/.raptor/skills/zentest"
  echo "ZenTest cleanly uninstalled."
  exit 0
fi

mkdir -p "$INSTALL_DIR" "$SCRATCH_BASE"
if [[ "$OWN_SCRATCH_BASE" -eq 1 ]]; then
  chmod 700 "$SCRATCH_BASE" 2>/dev/null || true
fi
WORK_DIR="$(TMPDIR="$SCRATCH_BASE" mktemp -d "$SCRATCH_BASE/ztest-install.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

STAGE_BIN="$WORK_DIR/ztest"

if [[ -n "$FROM_SOURCE" ]]; then
  echo "Building ztest from source ($FROM_SOURCE) ..."
  TMPDIR="$SCRATCH_BASE" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
    cargo build --release --locked --manifest-path "$FROM_SOURCE/Cargo.toml"
  cp -f "$FROM_SOURCE/target/release/ztest" "$STAGE_BIN"
elif [[ -f "./Cargo.toml" ]] && grep -q 'name = "zentest"' "./Cargo.toml" 2>/dev/null; then
  echo "Building ztest from current checkout ..."
  TMPDIR="$SCRATCH_BASE" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
    cargo build --release --locked
  cp -f "./target/release/ztest" "$STAGE_BIN"
else
  OS="$(uname -s)"
  ARCH="$(uname -m)"
  case "$OS-$ARCH" in
    Linux-x86_64)   TARGET="x86_64-unknown-linux-musl" ;;
    Linux-aarch64|Linux-arm64) TARGET="aarch64-unknown-linux-musl" ;;
    Darwin-arm64|Darwin-aarch64) TARGET="aarch64-apple-darwin" ;;
    Darwin-x86_64)  TARGET="x86_64-apple-darwin" ;;
    FreeBSD-amd64|FreeBSD-x86_64) TARGET="x86_64-unknown-freebsd" ;;
    *)
      echo "install.sh: unsupported prebuilt platform $OS-$ARCH; pass --from-source <checkout> to build natively with cargo" >&2
      exit 1
      ;;
  esac
  URL="https://github.com/${REPO_SLUG}/releases/latest/download/ztest-${TARGET}.tar.gz"
  SUMS_URL="https://github.com/${REPO_SLUG}/releases/latest/download/SHA256SUMS"
  TARBALL="$WORK_DIR/ztest-${TARGET}.tar.gz"
  SUMS="$WORK_DIR/SHA256SUMS"
  curl -fsSL "$URL" -o "$TARBALL"
  curl -fsSL "$SUMS_URL" -o "$SUMS"
  (
    cd "$WORK_DIR"
    SUM_LINE="$(grep -E "[ *]ztest-${TARGET}\\.tar\\.gz$" SHA256SUMS || true)"
    if [[ -z "$SUM_LINE" ]]; then
      echo "install.sh: checksum entry for ztest-${TARGET}.tar.gz missing in SHA256SUMS" >&2
      exit 1
    fi
    if command -v sha256sum >/dev/null 2>&1; then
      printf '%s\n' "$SUM_LINE" | sha256sum -c -
    else
      printf '%s\n' "$SUM_LINE" | shasum -a 256 -c -
    fi
  )
  tar -xzf "$TARBALL" -C "$WORK_DIR"
  if [[ -f "$WORK_DIR/ztest-${TARGET}/ztest" ]]; then
    mv -f "$WORK_DIR/ztest-${TARGET}/ztest" "$STAGE_BIN"
  fi
fi

chmod 0755 "$STAGE_BIN"
STAGE_DST="$(TMPDIR="$INSTALL_DIR" mktemp "$INSTALL_DIR/.ztest.stage.XXXXXX")"
cp -f "$STAGE_BIN" "$STAGE_DST"
chmod 0755 "$STAGE_DST"
mv -f "$STAGE_DST" "$INSTALL_DIR/ztest"

# Written before the first `ztest` run below, which could otherwise start a background update.
if [[ "$AUTO_UPDATE" -eq 0 ]]; then
  ZTEST_CONFIG="${XDG_CONFIG_HOME:-$AGENT_HOME/.config}/ztest"
  mkdir -p "$ZTEST_CONFIG"
  printf 'off\n' > "$ZTEST_CONFIG/autoupdate"
  echo "Background auto-updates are off ($ZTEST_CONFIG/autoupdate)"
fi

AUDIT_ARGS=(--audit-agents --fix)
if [[ "$WIRE_SHIMS" -eq 1 ]]; then
  AUDIT_ARGS+=(--shims)
fi
if [[ "$WIRE_CARGO" -eq 1 ]]; then
  AUDIT_ARGS+=(--cargo-shim)
fi

ZTEST_INSTALL_DIR="$INSTALL_DIR" ZTEST_AGENT_HOME="$AGENT_HOME" \
  "$INSTALL_DIR/ztest" "${AUDIT_ARGS[@]}"

echo "Installed ztest -> $INSTALL_DIR/ztest"
