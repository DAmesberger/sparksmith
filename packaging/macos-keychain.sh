#!/usr/bin/env bash
# Headless macOS Developer ID signing setup and cleanup for CI
# (shared by .github/workflows/release.yml and .github/workflows/packages.yml).
#
# Uses pinned `rcodesign` (apple-codesign 0.29.0) directly against the `.p12`
# certificate + password file in an ephemeral chmod-700 directory — zero macOS
# Keychain, zero `securityd`, zero GUI login session required. Native Apple
# `codesign --verify`, `xcrun notarytool`, `xcrun stapler`, and `spctl --assess`
# verify and notarize the signed outputs.
#
# Usage:
#   bash packaging/macos-keychain.sh setup
#   bash packaging/macos-keychain.sh cleanup
set -euo pipefail

mode="${1:-}"

setup() {
  local missing=""
  local name val
  for name in MAC_CERTIFICATE_P12 MAC_CERTIFICATE_PASSWORD \
              APPSTORE_API_KEY_P8 APPSTORE_API_KEY_ID APPSTORE_API_ISSUER_ID; do
    eval "val=\${$name:-}"
    [ -n "$val" ] || missing="$missing $name"
  done
  if [ -n "$missing" ]; then
    echo "::error::macOS Developer ID signing requires these repository secrets:$missing (docs/releasing.md)"
    exit 1
  fi
  if [ "${SPARKSMITH_MAC_PROVISIONING_REQUIRED:-0}" = "1" ] && [ -z "${MAC_PROVISIONING_PROFILE:-}" ]; then
    echo "::error::SPARKSMITH_MAC_PROVISIONING_REQUIRED=1 requires repository secret MAC_PROVISIONING_PROFILE (docs/releasing.md)"
    exit 1
  fi

  local secrets="${RUNNER_TEMP:-/tmp}/signing-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}"
  mkdir -p -m 700 "$secrets"
  chmod 700 "$secrets"

  # Record SIGNING_DIR immediately so the `if: always()` cleanup step always
  # removes `$secrets` even if setup fails partway through.
  if [ -n "${GITHUB_ENV:-}" ]; then
    echo "SIGNING_DIR=$secrets" >> "$GITHUB_ENV"
  fi

  (
    umask 077
    printf '%s' "$MAC_CERTIFICATE_P12" | base64 --decode > "$secrets/certificate.p12"
    printf '%s' "$MAC_CERTIFICATE_PASSWORD" > "$secrets/p12-password"
    printf '%s' "$APPSTORE_API_KEY_P8" > "$secrets/AuthKey.p8"
    if [ -n "${MAC_PROVISIONING_PROFILE:-}" ]; then
      printf '%s' "$MAC_PROVISIONING_PROFILE" | base64 --decode > "$secrets/embedded.provisionprofile"
    fi
  )
  chmod 600 "$secrets/certificate.p12" "$secrets/p12-password" "$secrets/AuthKey.p8"
  local profile_path=""
  if [ -n "${MAC_PROVISIONING_PROFILE:-}" ]; then
    if [ ! -s "$secrets/embedded.provisionprofile" ]; then
      echo "::error::MAC_PROVISIONING_PROFILE decoded to an empty file"
      exit 1
    fi
    chmod 600 "$secrets/embedded.provisionprofile"
    profile_path="$secrets/embedded.provisionprofile"
  fi

  local rcodesign_bin=""
  if command -v rcodesign >/dev/null 2>&1; then
    rcodesign_bin=$(command -v rcodesign)
  else
    local version="0.29.0"
    local arch
    arch=$(uname -m)
    local subdir expected_sha
    if [ "$arch" = "arm64" ]; then
      subdir="apple-codesign-${version}-aarch64-apple-darwin"
      expected_sha="d1a532150adaf90048260d76359261aa716abafc45c53c5dc18845029184334a"
    else
      subdir="apple-codesign-${version}-macos-universal"
      expected_sha="d98372d5524226ccf9dc0eda03d4e4f5826182dabb2fc3f2bd303ed9113a748d"
    fi
    local archive="${subdir}.tar.gz"
    local url="https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign/${version}/${archive}"
    local tarball="$secrets/$archive"
    curl -fsSL "$url" -o "$tarball"
    local actual_sha
    actual_sha=$(shasum -a 256 "$tarball" | awk '{ print $1 }')
    if [ "$actual_sha" != "$expected_sha" ]; then
      echo "::error::rcodesign tarball SHA-256 mismatch: expected $expected_sha, got $actual_sha"
      rm -f "$tarball"
      exit 1
    fi
    mkdir -p "$secrets/bin"
    tar -xzf "$tarball" -C "$secrets" "${subdir}/rcodesign"
    mv "$secrets/${subdir}/rcodesign" "$secrets/bin/rcodesign"
    chmod 755 "$secrets/bin/rcodesign"
    rm -rf "$tarball" "$secrets/${subdir}"
    rcodesign_bin="$secrets/bin/rcodesign"
  fi
  "$rcodesign_bin" --version

  # 2-second preflight rcodesign + Apple RFC 3161 timestamp + native codesign
  # verify before spending ~30 min compiling. Copy bytes with `cat` instead of
  # `cp` to strip SIP/APFS clone metadata from /usr/bin/true.
  cat /usr/bin/true > "$secrets/sign-check"
  chmod 755 "$secrets/sign-check"
  "$rcodesign_bin" sign \
    --p12-file "$secrets/certificate.p12" \
    --p12-password-file "$secrets/p12-password" \
    --timestamp-url http://timestamp.apple.com/ts01 \
    --code-signature-flags runtime \
    --for-notarization \
    "$secrets/sign-check"
  codesign --verify --strict --verbose=2 "$secrets/sign-check"
  rm -f "$secrets/sign-check"

  if [ -n "${GITHUB_ENV:-}" ]; then
    {
      echo "SPARKSMITH_MAC_RCODESIGN=$rcodesign_bin"
      echo "SPARKSMITH_MAC_P12=$secrets/certificate.p12"
      echo "SPARKSMITH_MAC_P12_PASSWORD_FILE=$secrets/p12-password"
      echo "SPARKSMITH_NOTARY_KEY=$secrets/AuthKey.p8"
      if [ -n "$profile_path" ]; then
        echo "SPARKSMITH_MAC_PROVISIONING_PROFILE=$profile_path"
      fi
    } >> "$GITHUB_ENV"
  fi
}

cleanup() {
  local secrets="${SIGNING_DIR:-}"
  if [ -n "$secrets" ]; then
    rm -rf "$secrets"
  fi
}

case "$mode" in
  setup) setup ;;
  cleanup) cleanup ;;
  *)
    echo "usage: $0 setup|cleanup" >&2
    exit 2
    ;;
esac
