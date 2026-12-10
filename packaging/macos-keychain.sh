#!/usr/bin/env bash
# Ephemeral macOS Developer ID signing keychain setup and cleanup for CI
# (shared by .github/workflows/release.yml and .github/workflows/packages.yml).
#
# Usage:
#   bash packaging/macos-keychain.sh setup
#   bash packaging/macos-keychain.sh cleanup
#
# Security:
#   - Never writes to the user's login keychain.
#   - Removes the temporary .p12 immediately after import.
#   - Cleanup runs under `if: always()` and restores the prior user keychain
#     search list & default keychain before deleting the temporary keychain.
set -euo pipefail

mode="${1:-}"

setup() {
  local missing=""
  for name in MAC_CERTIFICATE_P12 MAC_CERTIFICATE_PASSWORD MAC_KEYCHAIN_PASSWORD \
              APPSTORE_API_KEY_P8 APPSTORE_API_KEY_ID APPSTORE_API_ISSUER_ID; do
    [ -n "${!name:-}" ] || missing="$missing $name"
  done
  if [ -n "$missing" ]; then
    echo "::error::macOS Developer ID signing requires these repository secrets:$missing (docs/releasing.md)"
    exit 1
  fi

  local secrets="$RUNNER_TEMP/signing-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}"
  mkdir -p -m 700 "$secrets"

  # Prefer ~/Library/Keychains/ over external data volumes (e.g. /Volumes/zeus-data)
  # so securityd never hits volume-ownership or non-root keychain path issues.
  local keychain_dir="$HOME/Library/Keychains"
  local keychain
  if mkdir -p "$keychain_dir" 2>/dev/null && [ -w "$keychain_dir" ]; then
    keychain="$keychain_dir/sparksmith-signing-${GITHUB_RUN_ID:-local}-${GITHUB_RUN_ATTEMPT:-1}.keychain-db"
  else
    keychain="$secrets/signing.keychain-db"
  fi

  # Remove any leftover keychain from a retried attempt with the same name.
  security delete-keychain "$keychain" 2>/dev/null || true
  rm -f "$keychain"

  if [ -n "${GITHUB_ENV:-}" ]; then
    {
      echo "SIGNING_DIR=$secrets"
      echo "SPARKSMITH_MAC_KEYCHAIN=$keychain"
    } >> "$GITHUB_ENV"
  fi

  # Record the live user search list (pruning dead temp keychains left behind by
  # cancelled runs) and previous default keychain so cleanup restores them cleanly.
  local -a live_keychains=()
  local kc
  while IFS= read -r kc; do
    kc="${kc#"${kc%%[![:space:]]*}"}"
    kc="${kc%"${kc##*[![:space:]]}"}"
    kc="${kc#\"}"
    kc="${kc%\"}"
    [ -n "$kc" ] && [ -f "$kc" ] && live_keychains+=("$kc")
  done < <(security list-keychains -d user)
  printf '%s\n' "${live_keychains[@]}" > "$secrets/search-list"

  local prev_default=""
  prev_default=$(security default-keychain -d user 2>/dev/null | tr -d '"' | xargs || true)
  if [ -n "$prev_default" ] && [ -f "$prev_default" ]; then
    printf '%s\n' "$prev_default" > "$secrets/default-keychain"
  fi

  security create-keychain -p "$MAC_KEYCHAIN_PASSWORD" "$keychain"
  # Locks itself after six hours, the longest a job runs.
  security set-keychain-settings -lut 21600 "$keychain"
  security unlock-keychain -p "$MAC_KEYCHAIN_PASSWORD" "$keychain"

  printf '%s' "$MAC_CERTIFICATE_P12" | base64 --decode > "$secrets/certificate.p12"
  chmod 600 "$secrets/certificate.p12"
  security import "$secrets/certificate.p12" -k "$keychain" \
    -f pkcs12 \
    -P "$MAC_CERTIFICATE_PASSWORD" \
    -T /usr/bin/codesign \
    -T /usr/bin/security \
    -T /usr/bin/productsign
  rm -f "$secrets/certificate.p12"

  # Apple's Developer ID G2 intermediate so the certificate chain is complete
  # without Xcode installed.
  curl -fsSL https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer \
    -o "$secrets/DeveloperIDG2CA.cer"
  security import "$secrets/DeveloperIDG2CA.cer" -k "$keychain" -T /usr/bin/codesign
  rm -f "$secrets/DeveloperIDG2CA.cer"

  security set-key-partition-list -S apple-tool:,apple:,codesign: \
    -s -k "$MAC_KEYCHAIN_PASSWORD" "$keychain" > /dev/null

  # Prepend our job keychain to the user search list and make it the default for
  # this job, then re-unlock explicitly.
  security list-keychains -d user -s "$keychain" "${live_keychains[@]}"
  security default-keychain -d user -s "$keychain"
  security unlock-keychain -p "$MAC_KEYCHAIN_PASSWORD" "$keychain"

  local identity=""
  identity=$(security find-identity -v -p codesigning "$keychain" \
    | awk '/Developer ID Application/ { print $2; exit }' || true)

  if [ -z "$identity" ]; then
    # Fallback: check whether the identity exists and passes local chain verification
    # (happens when launchd lacks SessionCreate=true and find-identity -v fails trust IPC).
    identity=$(security find-identity -p codesigning "$keychain" \
      | awk '/Developer ID Application/ { print $2; exit }' || true)
    if [ -n "$identity" ]; then
      security find-certificate -c "Developer ID Application" -p "$keychain" > "$secrets/leaf.pem"
      if ! security verify-cert -c "$secrets/leaf.pem" -k "$keychain" -p codeSign -L; then
        rm -f "$secrets/leaf.pem"
        echo "::error::MAC_CERTIFICATE_P12 certificate chain failed local verification"
        exit 1
      fi
      rm -f "$secrets/leaf.pem"
    fi
  fi

  if [ -z "$identity" ]; then
    echo "::error::MAC_CERTIFICATE_P12 holds no Developer ID Application identity"
    exit 1
  fi

  # 2-second preflight codesign + timestamp check before spending ~30 min compiling.
  # Copy bytes with `cat` instead of `cp` to strip SIP/APFS clone metadata from /usr/bin/true.
  cat /usr/bin/true > "$secrets/sign-check"
  chmod 755 "$secrets/sign-check"
  local sign_err
  if ! sign_err=$(codesign --force --options runtime --timestamp \
      --keychain "$keychain" --sign "$identity" "$secrets/sign-check" 2>&1); then
    echo "$sign_err" >&2
    local mgr="unknown"
    mgr=$(launchctl managername 2>/dev/null || echo "unknown")
    if printf '%s' "$sign_err" | grep -q "errSecInternalComponent"; then
      echo "::error::codesign preflight failed with errSecInternalComponent in launchd session '$mgr' (user: $(id -un)). On self-hosted macOS runners (zeus / nix-darwin), enable SessionCreate = true on the runner's launchd service (docs/releasing.md) and restart the runner."
    else
      echo "::error::codesign preflight failed in launchd session '$mgr': $sign_err"
    fi
    rm -f "$secrets/sign-check"
    exit 1
  fi
  codesign --verify --strict --verbose=2 "$secrets/sign-check"
  rm -f "$secrets/sign-check"

  printf '%s' "$APPSTORE_API_KEY_P8" > "$secrets/AuthKey.p8"
  chmod 600 "$secrets/AuthKey.p8"

  if [ -n "${GITHUB_ENV:-}" ]; then
    {
      echo "SPARKSMITH_MAC_IDENTITY=$identity"
      echo "SPARKSMITH_NOTARY_KEY=$secrets/AuthKey.p8"
    } >> "$GITHUB_ENV"
  fi
}

cleanup() {
  local secrets="${SIGNING_DIR:-}"
  local keychain="${SPARKSMITH_MAC_KEYCHAIN:-}"

  if [ -n "$secrets" ] && [ -f "$secrets/search-list" ]; then
    local -a restore=()
    local kc
    while IFS= read -r kc; do
      [ -n "$kc" ] && [ -f "$kc" ] && restore+=("$kc")
    done < "$secrets/search-list"
    if [ "${#restore[@]}" -gt 0 ]; then
      security list-keychains -d user -s "${restore[@]}" || true
    fi
  fi

  if [ -n "$secrets" ] && [ -f "$secrets/default-keychain" ]; then
    local prev
    prev=$(cat "$secrets/default-keychain")
    if [ -n "$prev" ] && [ -f "$prev" ]; then
      security default-keychain -d user -s "$prev" || true
    fi
  fi

  if [ -n "$keychain" ]; then
    security delete-keychain "$keychain" 2>/dev/null || true
    rm -f "$keychain"
  fi

  if [ -n "$secrets" ]; then
    security delete-keychain "$secrets/signing.keychain-db" 2>/dev/null || true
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
