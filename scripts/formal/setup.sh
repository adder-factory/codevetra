#!/usr/bin/env bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl unzip python3 build-essential pkg-config libssl-dev
case "$(uname -m)" in
  aarch64)
    target=aarch64-unknown-linux-gnu
    rustup_sha=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125
    kani_sha=dbf9545e7a4d9c0daeb0e66ac095c3d9dd42aeb89acb976ccf942d41ea6925ec
    verus_arch=arm64
    verus_sha=ddbe77ddad5d4b790c0cad567b45a1445baab3bc12335178791467f7e223f7a2
    ;;
  x86_64)
    target=x86_64-unknown-linux-gnu
    rustup_sha=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13
    kani_sha=1e1085ea784c153027bc0160b37fc530efbebad31751158f2a8063684de23e35
    verus_arch=x86
    verus_sha=5ba9497f2f90cf652b3aced4b5cb259cac6345b69f47c4c704c6a8702e78ac75
    ;;
  *) echo 'Unsupported formal-verifier architecture' >&2; exit 125 ;;
esac
fetch() {
  curl --proto '=https' --tlsv1.2 --fail --location --silent --show-error \
    --connect-timeout 15 --max-time 180 "$1" --output "$2"
  echo "$3  $2" | sha256sum --check --strict
}
fetch "https://static.rust-lang.org/rustup/archive/1.29.4/$target/rustup-init" /tmp/rustup-init "$rustup_sha"
chmod +x /tmp/rustup-init
/tmp/rustup-init -y --profile minimal --default-toolchain 1.101.0 --no-modify-path
export PATH="/root/.cargo/bin:$PATH"
rustup set auto-self-update disable
rustup component add --toolchain 1.101.0 clippy rustfmt
# This Verus release links against its own compiler libraries. Keep that
# dependency explicit without changing the production/Shuttle default.
rustup toolchain install 1.100.1 --profile minimal
export CARGO_BUILD_JOBS=1
cargo install --locked kani-verifier --version 0.69.0
fetch "https://github.com/model-checking/kani/releases/download/kani-0.69.0/kani-0.69.0-$target.tar.gz" /tmp/kani.tar.gz "$kani_sha"
cargo kani setup --use-local-bundle /tmp/kani.tar.gz
fetch "https://github.com/verus-lang/verus/releases/download/release/0.2026.12.27.fb52791/verus-0.2026.12.27.fb52791-$verus_arch-linux.zip" /tmp/verus.zip "$verus_sha"
unzip -q /tmp/verus.zip -d /opt
ln -s "/opt/verus-$verus_arch-linux/verus" /usr/local/bin/verus
kani --version | grep -Fx 'Kani Rust Verifier 0.69.0 (standalone)'
verus --version | grep -F '0.2026.12.27.fb52791'
rm -rf /var/lib/apt/lists/* /root/.cargo/registry /tmp/rustup-init /tmp/kani.tar.gz /tmp/verus.zip
# Shuttle executes offline. Both its manifest and lockfile participate in the
# immutable image identity, so a dependency change requires bounded setup again.
cargo fetch --locked --manifest-path /source/verification/shuttle/Cargo.toml
