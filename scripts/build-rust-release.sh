#!/usr/bin/env bash

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${1:-}"
ASSET_TARGET="${2:-}"

if [[ -z "$TARGET" || -z "$ASSET_TARGET" ]]; then
  echo "usage: $0 <rust-target-triple> <asset-target>" >&2
  exit 2
fi

cd "$ROOT"

case "$TARGET:$ASSET_TARGET" in
  aarch64-apple-darwin:darwin-arm64)
    if [[ -n "${MACOSX_DEPLOYMENT_TARGET:-}" && "$MACOSX_DEPLOYMENT_TARGET" != 26.0 ]]; then
      echo "macOS releases require MACOSX_DEPLOYMENT_TARGET=26.0" >&2
      exit 2
    fi
    export MACOSX_DEPLOYMENT_TARGET=26.0
    ;;
  aarch64-unknown-linux-gnu:linux-arm64|x86_64-unknown-linux-gnu:linux-x64) ;;
  *)
    echo "unsupported release target pairing: $TARGET / $ASSET_TARGET" >&2
    exit 2
    ;;
esac

RELEASE_DIR="$ROOT/release"
STAGING_ROOT="$RELEASE_DIR/.staging"
STAGE_NAME="codevetra-$ASSET_TARGET"
STAGE="$STAGING_ROOT/$STAGE_NAME"
ARCHIVE="$RELEASE_DIR/$STAGE_NAME.tar.gz"
DIRECT="$RELEASE_DIR/$STAGE_NAME"
TARGET_ROOT="${CARGO_TARGET_DIR:-target}"
if [[ "$TARGET_ROOT" != /* ]]; then
  TARGET_ROOT="$ROOT/$TARGET_ROOT"
fi
BINARY="$TARGET_ROOT/$TARGET/release/codevetra"

# Rust panic locations and vendored C/C++ grammar diagnostics retain source
# paths unless both toolchains are remapped. The archive audit below verifies
# that none of these runner-owned roots survive in the published binary.
append_encoded_rust_flag() {
  local flag="$1"
  local separator=$'\x1f'
  if [[ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
    CARGO_ENCODED_RUSTFLAGS+="$separator"
  fi
  CARGO_ENCODED_RUSTFLAGS+="$flag"
}

if [[ -z "${CARGO_ENCODED_RUSTFLAGS:-}" && -n "${RUSTFLAGS:-}" ]]; then
  read -r -a inherited_rust_flags <<<"$RUSTFLAGS"
  for inherited_rust_flag in "${inherited_rust_flags[@]}"; do
    append_encoded_rust_flag "$inherited_rust_flag"
  done
fi
unset RUSTFLAGS

PRIVATE_BUILD_ROOTS=(
  "$ROOT"
  "${HOME:-}"
  "${CARGO_HOME:-}"
  "${RUSTUP_HOME:-}"
  "$TARGET_ROOT"
  "${TMPDIR:-}"
  "${GITHUB_WORKSPACE:-}"
  "${RUNNER_WORKSPACE:-}"
)
# GCC selects the last matching prefix. Put ancestors before descendants,
# preserving the order of unrelated roots to avoid needless cache misses.
PRIVATE_ROOT_INDEXES="$(python3 - "${PRIVATE_BUILD_ROOTS[@]}" <<'PY'
import sys
ordered = []
for index, root in enumerate(sys.argv[1:]):
    if not root or any(previous == root for _, previous in ordered):
        continue
    position = next((offset for offset, (_, previous) in enumerate(ordered)
                     if previous.startswith(root.rstrip('/') + '/')), len(ordered))
    ordered.insert(position, (index, root))
print(*(index for index, _ in ordered))
PY
)"
for index in $PRIVATE_ROOT_INDEXES; do
  private_root="${PRIVATE_BUILD_ROOTS[$index]}"
  append_encoded_rust_flag "--remap-path-prefix=$private_root=."
  quoted_map="$(python3 - "$private_root" <<'PY'
import shlex, sys
print(shlex.quote('-ffile-prefix-map=' + sys.argv[1] + '=.'))
PY
)"
  CFLAGS="${CFLAGS:+$CFLAGS }$quoted_map"
  CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$quoted_map"
done
export CARGO_ENCODED_RUSTFLAGS CFLAGS CXXFLAGS
export CC_SHELL_ESCAPED_FLAGS=1

# Encoded flags take precedence over Cargo's target-specific flags. Keep the
# ARM Linux LLD selection when adding release privacy remaps above.
if [[ "$TARGET" == aarch64-unknown-linux-gnu ]]; then
  append_encoded_rust_flag '-C'
  append_encoded_rust_flag 'link-arg=-fuse-ld=lld'
fi

# AWS_LC_SYS_* settings can make the AWS-LC build script link a system library,
# and their target-specific form overrides .cargo/config.toml. Release builds
# ignore all inherited ones and compile the source that Cargo.lock pins.
while IFS= read -r inherited_aws_lc_setting; do
  unset "$inherited_aws_lc_setting"
done < <(compgen -e AWS_LC_SYS_)
export AWS_LC_SYS_USE_SYSTEM=0

if [[ "${CODEVETRA_BENCHMARK_LINKERS:-0}" == 1 ]]; then
  cargo rustc --locked --release --package codevetra-cli --bin codevetra --target "$TARGET" -- \
    -C "linker=$ROOT/scripts/benchmark-linker.py"
else
  cargo build --locked --release --package codevetra-cli --target "$TARGET"
fi

if [[ "$ASSET_TARGET" == darwin-arm64 ]]; then
  if ! command -v otool >/dev/null 2>&1; then
    echo "macOS release verification requires otool" >&2
    exit 1
  fi
  if ! otool -l "$BINARY" | grep -Eq '^[[:space:]]*minos 26\.0([[:space:]]|$)'; then
    echo "macOS release binary does not declare minos 26.0" >&2
    exit 1
  fi
fi

rm -rf "$STAGE" "$ARCHIVE" "$DIRECT"
mkdir -p "$STAGE/bin" "$STAGE/share/codevetra" "$STAGE/share/man/man1"
install -m 0755 "$BINARY" "$STAGE/bin/codevetra"
"$STAGE/bin/codevetra" man > "$STAGE/share/man/man1/codevetra.1"
chmod 0644 "$STAGE/share/man/man1/codevetra.1"
install -m 0644 "$ROOT/LICENSE" "$STAGE/LICENSE"
install -m 0644 "$ROOT/README.md" "$STAGE/README.md"
install -m 0644 "$ROOT/ACKNOWLEDGEMENTS.md" "$STAGE/ACKNOWLEDGEMENTS.md"
install -m 0644 "$ROOT/docs/v2/LICENSING.md" "$STAGE/share/codevetra/NATIVE-STORAGE-NOTICE.md"
install -m 0644 "$ROOT/docs/v2/THIRD-PARTY-STORAGE-LICENSES.txt" "$STAGE/share/codevetra/THIRD-PARTY-STORAGE-LICENSES.txt"

"$ROOT/scripts/smoke-rust-release.sh" "$STAGE/bin/codevetra"
"$ROOT/scripts/audit-rust-release.sh" "$STAGE" "$BINARY"

tar -czf "$ARCHIVE" -C "$STAGING_ROOT" "$STAGE_NAME"
install -m 0755 "$BINARY" "$DIRECT"
"$ROOT/scripts/smoke-rust-release.sh" "$DIRECT"
echo "[rust-release] wrote $ARCHIVE and $DIRECT"
