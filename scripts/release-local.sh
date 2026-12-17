#!/usr/bin/env bash
# Build Sparksmith release packages locally on the build-runner pool (atlas/titan
# Linux x86_64 for Linux + cross-compiled Windows MSVC, plus optional macOS from
# GitHub Actions `mac-build` or `--platform macos`), write `SHA256SUMS.txt`, and
# print (default `--dry-run`) or execute (`--publish-draft`) `gh release create`.
#
# Usage:
#   scripts/release-local.sh --version 0.3.0-beta.1 [OPTIONS]
#
# Options:
#   --version VER          Release version (must match Cargo.toml [workspace.package] version).
#   --out DIR              Output directory outside the worktree
#                          (default: ../sparksmith-release-v<VER>).
#   --linux-target TRIPLE  Linux cargo target (default: x86_64-unknown-linux-gnu.2.35).
#   --macos-run-id ID      Download notarized `package-macos` artifact from GitHub Actions run ID.
#   --macos-local          Build macOS package on build-runner (`--platform macos`).
#   --skip-macos           Do not fetch or build macOS packages.
#   --minisign-key PATH    Optional minisign secret key to sign SHA256SUMS.txt.
#   --repo OWNER/REPO      GitHub repository for `gh` commands (default: inferred via `gh`).
#   --sequential           Run Linux and Windows build-runner jobs sequentially instead of parallel.
#   --dry-run              Build packages and compute SHA256SUMS.txt, then print `gh release create`
#                          without publishing (default).
#   --publish-draft        Actually execute `gh release create v<VER> --draft ...`.
#   --plan-only            Print all commands without running builds or GitHub actions.
#   -h, --help             Show this help message.

set -euo pipefail

usage() {
  sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
}

VERSION=""
OUT_DIR=""
LINUX_TARGET="x86_64-unknown-linux-gnu.2.35"
MACOS_MODE="none"
MACOS_RUN_ID=""
MINISIGN_KEY=""
GH_REPO=""
SEQUENTIAL=0
PUBLISH_DRAFT=0
PLAN_ONLY=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      VERSION="${2:?--version requires a value}"
      shift 2
      ;;
    --out)
      OUT_DIR="${2:?--out requires a value}"
      shift 2
      ;;
    --linux-target)
      LINUX_TARGET="${2:?--linux-target requires a value}"
      shift 2
      ;;
    --macos-run-id)
      MACOS_MODE="gh-artifact"
      MACOS_RUN_ID="${2:?--macos-run-id requires a GitHub Actions run ID}"
      shift 2
      ;;
    --macos-local)
      MACOS_MODE="runner"
      shift
      ;;
    --skip-macos)
      MACOS_MODE="none"
      shift
      ;;
    --minisign-key)
      MINISIGN_KEY="${2:?--minisign-key requires a path}"
      shift 2
      ;;
    --repo)
      GH_REPO="${2:?--repo requires OWNER/REPO}"
      shift 2
      ;;
    --sequential)
      SEQUENTIAL=1
      shift
      ;;
    --dry-run)
      PUBLISH_DRAFT=0
      shift
      ;;
    --publish-draft)
      PUBLISH_DRAFT=1
      shift
      ;;
    --plan-only)
      PLAN_ONLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
ROOT="$(git -C "$SCRIPT_DIR" rev-parse --show-toplevel)"
cd "$ROOT"

WORKSPACE_VERSION="$(
  awk '
    /^\[workspace\.package\]/ { in_sec = 1; next }
    /^\[/ { in_sec = 0 }
    in_sec && /^version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' Cargo.toml
)"

if [ -z "$WORKSPACE_VERSION" ]; then
  echo "error: could not read [workspace.package] version from Cargo.toml" >&2
  exit 1
fi

if [ -z "$VERSION" ]; then
  VERSION="$WORKSPACE_VERSION"
elif [ "$VERSION" != "$WORKSPACE_VERSION" ]; then
  echo "error: --version ($VERSION) does not match Cargo.toml [workspace.package] version ($WORKSPACE_VERSION)" >&2
  exit 1
fi

COMMIT="$(git rev-parse --short=10 HEAD)"
if [ -n "$(git status --porcelain)" ]; then
  echo "warning: working tree has uncommitted changes; commit suffix will be ${COMMIT}-dirty" >&2
  COMMIT="${COMMIT}-dirty"
fi

if [ -z "$OUT_DIR" ]; then
  OUT_DIR="$(dirname "$ROOT")/sparksmith-release-v${VERSION}"
fi

RUNNER_BIN="${RUNNER_BIN:-$HOME/.local/bin/runner}"
export RUNNER_AGENT="${RUNNER_AGENT:-release-local-${VERSION}}"

WIN_ARCHIVE="sparksmith-${VERSION}-windows-x86_64.zip"
LINUX_ARCHIVE="sparksmith-${VERSION}-linux-x86_64.tar.xz"
MAC_DMG="sparksmith-${VERSION}-macos-arm64.dmg"
MAC_ZIP="sparksmith-${VERSION}-macos-arm64.app.zip"

if [ "$LINUX_TARGET" = "x86_64-unknown-linux-gnu" ]; then
  LINUX_SHELL=".#default"
else
  LINUX_SHELL=".#linux-release"
fi

echo "==> Sparksmith local release pipeline"
echo "    version:      ${VERSION}"
echo "    commit:       ${COMMIT}"
echo "    out dir:      ${OUT_DIR}"
echo "    linux target: ${LINUX_TARGET} (devShell: ${LINUX_SHELL})"
echo "    windows:      x86_64-pc-windows-msvc (devShell: .#windows-msvc)"
echo "    macos mode:   ${MACOS_MODE}${MACOS_RUN_ID:+ (run ${MACOS_RUN_ID})}"
echo "    publish:      $([ "$PUBLISH_DRAFT" -eq 1 ] && echo "yes (--publish-draft)" || echo "no (--dry-run)")"

if [ "$PLAN_ONLY" -eq 1 ]; then
  echo ""
  echo "[plan] mkdir -p \"$OUT_DIR\""
  echo "[plan] $RUNNER_BIN run --project sparksmith --platform linux-x64 --profile large --requires nix --artifact \"packages/${WIN_ARCHIVE}\" --output \"${OUT_DIR}/${WIN_ARCHIVE}\" -- bash -lc \"nix develop .#windows-msvc -c bash -lc 'export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release --target x86_64-pc-windows-msvc'\""
  echo "[plan] $RUNNER_BIN run --project sparksmith --platform linux-x64 --profile large --requires nix --artifact \"packages/${LINUX_ARCHIVE}\" --output \"${OUT_DIR}/${LINUX_ARCHIVE}\" -- bash -lc \"nix develop ${LINUX_SHELL} -c bash -lc 'export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release --target ${LINUX_TARGET}'\""
  if [ "$MACOS_MODE" = "gh-artifact" ]; then
    echo "[plan] gh run download \"${MACOS_RUN_ID}\" --name package-macos --dir \"${OUT_DIR}\""
  elif [ "$MACOS_MODE" = "runner" ]; then
    echo "[plan] $RUNNER_BIN run --project sparksmith --platform macos --profile large --artifact packages/macos-bundle.tar --output \"${OUT_DIR}/macos-bundle.tar\" -- bash -lc \"export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release && tar -cf packages/macos-bundle.tar -C packages ${MAC_DMG} ${MAC_ZIP}\""
  fi
  echo "[plan] (cd \"${OUT_DIR}\" && sha256sum sparksmith-* | sort -k 2 > SHA256SUMS.txt)"
  exit 0
fi

if [ ! -x "$RUNNER_BIN" ]; then
  echo "error: build-runner not found at $RUNNER_BIN (set RUNNER_BIN to override)" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"

build_windows() {
  echo "==> Building ${WIN_ARCHIVE} via cargo-xwin on linux-x64..."
  "$RUNNER_BIN" run \
    --project sparksmith \
    --platform linux-x64 \
    --profile large \
    --requires nix \
    --artifact "packages/${WIN_ARCHIVE}" \
    --output "${OUT_DIR}/${WIN_ARCHIVE}" \
    -- bash -lc "nix develop .#windows-msvc -c bash -lc 'export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release --target x86_64-pc-windows-msvc'"
}

build_linux() {
  echo "==> Building ${LINUX_ARCHIVE} (${LINUX_TARGET}) on linux-x64..."
  "$RUNNER_BIN" run \
    --project sparksmith \
    --platform linux-x64 \
    --profile large \
    --requires nix \
    --artifact "packages/${LINUX_ARCHIVE}" \
    --output "${OUT_DIR}/${LINUX_ARCHIVE}" \
    -- bash -lc "nix develop ${LINUX_SHELL} -c bash -lc 'export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release --target ${LINUX_TARGET}'"
}

if [ "$SEQUENTIAL" -eq 1 ]; then
  build_windows
  build_linux
else
  build_windows &
  WIN_PID=$!
  build_linux &
  LIN_PID=$!
  WIN_RC=0
  LIN_RC=0
  wait "$WIN_PID" || WIN_RC=$?
  wait "$LIN_PID" || LIN_RC=$?
  if [ "$WIN_RC" -ne 0 ] || [ "$LIN_RC" -ne 0 ]; then
    echo "error: parallel build failed (windows exit=$WIN_RC, linux exit=$LIN_RC)" >&2
    exit 1
  fi
fi

if [ "$MACOS_MODE" = "gh-artifact" ]; then
  echo "==> Downloading notarized macOS artifact from GitHub Actions run ${MACOS_RUN_ID}..."
  GH_DL_ARGS=(run download "$MACOS_RUN_ID" --name package-macos --dir "$OUT_DIR")
  if [ -n "$GH_REPO" ]; then
    GH_DL_ARGS+=(--repo "$GH_REPO")
  fi
  gh "${GH_DL_ARGS[@]}"
elif [ "$MACOS_MODE" = "runner" ]; then
  echo "==> Building ${MAC_DMG} and ${MAC_ZIP} on build-runner (--platform macos)..."
  "$RUNNER_BIN" run \
    --project sparksmith \
    --platform macos \
    --profile large \
    --artifact packages/macos-bundle.tar \
    --output "${OUT_DIR}/macos-bundle.tar" \
    -- bash -lc "export SPARKSMITH_COMMIT=${COMMIT} && cargo xtask package --out packages --release && tar -cf packages/macos-bundle.tar -C packages '${MAC_DMG}' '${MAC_ZIP}'"
  tar -xf "${OUT_DIR}/macos-bundle.tar" -C "$OUT_DIR"
  rm -f "${OUT_DIR}/macos-bundle.tar"
else
  echo "==> Note: macOS package skipped. Pass --macos-run-id <RUN_ID> to pull notarized"
  echo "    artifacts from GitHub Actions (mac-build), or --macos-local to build on zeus."
fi

echo "==> Generating SHA256SUMS.txt..."
(
  cd "$OUT_DIR"
  rm -f SHA256SUMS.txt SHA256SUMS.txt.minisig
  sha256sum sparksmith-* | sort -k 2 > SHA256SUMS.txt
  cat SHA256SUMS.txt
)

if [ -n "$MINISIGN_KEY" ]; then
  echo "==> Signing SHA256SUMS.txt with minisign..."
  (
    cd "$OUT_DIR"
    minisign -S -s "$MINISIGN_KEY" -m SHA256SUMS.txt -t "Sparksmith v${VERSION}"
  )
fi

GH_CMD=(gh release create "v${VERSION}" --draft --title "Sparksmith ${VERSION}" --notes "")
if [ -n "$GH_REPO" ]; then
  GH_CMD+=(--repo "$GH_REPO")
fi
case "$VERSION" in
  *-*) GH_CMD+=(--prerelease) ;;
esac

shopt -s nullglob
ASSETS=("${OUT_DIR}"/sparksmith-* "${OUT_DIR}/SHA256SUMS.txt")
if [ -f "${OUT_DIR}/SHA256SUMS.txt.minisig" ]; then
  ASSETS+=("${OUT_DIR}/SHA256SUMS.txt.minisig")
fi
shopt -u nullglob

GH_CMD+=("${ASSETS[@]}")

echo ""
if [ "$PUBLISH_DRAFT" -eq 1 ]; then
  echo "==> Creating draft GitHub release v${VERSION}..."
  "${GH_CMD[@]}"
else
  echo "==> Dry run complete. To create the draft release, run:"
  printf '  '
  printf '%q ' "${GH_CMD[@]}"
  printf '\n'
fi
