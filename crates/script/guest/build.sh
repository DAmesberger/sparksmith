#!/usr/bin/env bash
set -euo pipefail

# Reproducibly compiles QuickJS-ng (MIT) from the repo's pinned nixpkgs flake
# input into crates/script/assets/quickjs_sandbox.wasm using wasm32-wasip1-clang
# in reactor mode with zero SIMD, zero quickjs-libc, and minimal Wasm features
# compatible with wasmi 2.0.2 (deterministic + portable-dispatch).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
OUT_WASM="${REPO_ROOT}/crates/script/assets/quickjs_sandbox.wasm"

QJS_SRC="$(nix build --no-link --print-out-paths --impure --expr \
  '((builtins.getFlake "path:'"${REPO_ROOT}"'").inputs.nixpkgs.legacyPackages.x86_64-linux).quickjs-ng.src')"
WASI_CC_DIR="$(nix build --no-link --print-out-paths --impure --expr \
  '((builtins.getFlake "path:'"${REPO_ROOT}"'").inputs.nixpkgs.legacyPackages.x86_64-linux).pkgsCross.wasi32.stdenv.cc')"
WASI_BINTOOLS_DIR="$(nix build --no-link --print-out-paths --impure --expr \
  '((builtins.getFlake "path:'"${REPO_ROOT}"'").inputs.nixpkgs.legacyPackages.x86_64-linux).pkgsCross.wasi32.stdenv.cc.bintools')"
WASI_LLD_DIR="$(nix build --no-link --print-out-paths --impure --expr \
  '((builtins.getFlake "path:'"${REPO_ROOT}"'").inputs.nixpkgs.legacyPackages.x86_64-linux).pkgsCross.wasi32.stdenv.cc.bintools.bintools')"
export PATH="${WASI_LLD_DIR}/bin:${WASI_BINTOOLS_DIR}/bin:${WASI_CC_DIR}/bin:${PATH}"
WASI_CLANG="${WASI_CC_DIR}/bin/wasm32-unknown-wasip1-clang"

echo "QuickJS-ng source: ${QJS_SRC}"
echo "WASI clang:        ${WASI_CLANG}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

CFLAGS=(
  -Oz
  -DNDEBUG
  -D_GNU_SOURCE
  -DCONFIG_VERSION=\"0.17.0\"
  -DCONFIG_BIGNUM=0
  -ffunction-sections
  -fdata-sections
  -mno-simd128
  -mno-relaxed-simd
  -mno-tail-call
  -mno-extended-const
  -mno-multimemory
  -I"${QJS_SRC}"
  -Wno-unused-parameter
  -Wno-sign-compare
  -Wno-missing-field-initializers
)

LDFLAGS=(
  -mexec-model=reactor
  -Wl,--no-entry
  -Wl,--gc-sections
  -Wl,--strip-all
  -Wl,-z,stack-size=524288
  -Wl,--initial-memory=2097152
  -Wl,--max-memory=33554432
)

"${WASI_CLANG}" "${CFLAGS[@]}" -c "${QJS_SRC}/quickjs.c" -o "${TMP_DIR}/quickjs.o"
"${WASI_CLANG}" "${CFLAGS[@]}" -c "${QJS_SRC}/dtoa.c" -o "${TMP_DIR}/dtoa.o"
"${WASI_CLANG}" "${CFLAGS[@]}" -c "${QJS_SRC}/libregexp.c" -o "${TMP_DIR}/libregexp.o"
"${WASI_CLANG}" "${CFLAGS[@]}" -c "${QJS_SRC}/libunicode.c" -o "${TMP_DIR}/libunicode.o"
"${WASI_CLANG}" "${CFLAGS[@]}" -c "${SCRIPT_DIR}/sandbox.c" -o "${TMP_DIR}/sandbox.o"

"${WASI_CLANG}" "${LDFLAGS[@]}" \
  "${TMP_DIR}/quickjs.o" \
  "${TMP_DIR}/dtoa.o" \
  "${TMP_DIR}/libregexp.o" \
  "${TMP_DIR}/libunicode.o" \
  "${TMP_DIR}/sandbox.o" \
  -o "${OUT_WASM}"

ls -lh "${OUT_WASM}"
sha256sum "${OUT_WASM}"
