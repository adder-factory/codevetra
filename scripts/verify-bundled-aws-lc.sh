#!/usr/bin/env bash

# Fail unless a macOS or Linux binary contains the AWS-LC that Cargo.lock pins.
# The AWS-LC build script puts its own version in front of every symbol name, and
# assertion text keeps those names after symbols are stripped. A system library
# has no such prefix. The source path shows that the code is in this binary and
# not in a shared library that the binary only refers to.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY="${1:-}"
if [[ -z "$BINARY" || ! -f "$BINARY" ]]; then
  echo "usage: $0 <codevetra-binary>" >&2
  exit 2
fi

VERSION="$(sed -n '/^name = "aws-lc-sys"$/{n;s/^version = "\([^"]*\)"$/\1/p;}' "$ROOT/Cargo.lock")"
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Cargo.lock does not pin exactly one aws-lc-sys version" >&2
  exit 1
fi

for MARKER in "aws_lc_${VERSION//./_}_" 'aws-lc/crypto/'; do
  if ! LC_ALL=C grep -aFq -- "$MARKER" "$BINARY"; then
    echo "binary does not contain the bundled AWS-LC from aws-lc-sys $VERSION (missing '$MARKER')" >&2
    exit 1
  fi
done
echo "binary contains the bundled AWS-LC from aws-lc-sys $VERSION"
