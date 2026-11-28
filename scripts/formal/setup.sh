#!/usr/bin/env bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl unzip python3 build-essential pkg-config libssl-dev
case "$(uname -m)" in
  aarch64)
    target=aarch64-unknown-linux-gnu
    rustup_sha=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282
    kani_sha=0042d2688bf1550270def4a79c96aaeea138631818cb4ab5480120f2d51a942c
    verus_arch=arm64
    verus_sha=69e059e0256cdfd48ce5f65b72b68dc54ac5c40e2878e07195dd87fb2b582c0e
    ;;
  x86_64)
    target=x86_64-unknown-linux-gnu
    rustup_sha=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
    kani_sha=32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3
    verus_arch=x86
    verus_sha=c955d5958877f4f907cce80aa996d4239a481984829d82e325938c7bf242b0db
    ;;
  *) echo 'Unsupported formal-verifier architecture' >&2; exit 125 ;;
esac
fetch() {
  curl --proto '=https' --tlsv1.2 --fail --location --silent --show-error \
    --connect-timeout 15 --max-time 180 "$1" --output "$2"
  echo "$3  $2" | sha256sum --check --strict
}
fetch "https://static.rust-lang.org/rustup/archive/1.29.3/$target/rustup-init" /tmp/rustup-init "$rustup_sha"
chmod +x /tmp/rustup-init
/tmp/rustup-init -y --profile minimal --default-toolchain 1.100.1 --no-modify-path
export PATH="/root/.cargo/bin:$PATH"
rustup set auto-self-update disable
rustup component add --toolchain 1.100.1 clippy rustfmt
# This Verus release links against its own compiler libraries. Keep that
# dependency explicit without changing the production/Shuttle default.
rustup toolchain install 1.100.0 --profile minimal
export CARGO_BUILD_JOBS=1
cargo install --locked kani-verifier --version 0.68.0
fetch "https://github.com/model-checking/kani/releases/download/kani-0.68.0/kani-0.68.0-$target.tar.gz" /tmp/kani.tar.gz "$kani_sha"
cargo kani setup --use-local-bundle /tmp/kani.tar.gz
fetch "https://github.com/verus-lang/verus/releases/download/release/0.2026.11.22.1ce6a59/verus-0.2026.11.22.1ce6a59-$verus_arch-linux.zip" /tmp/verus.zip "$verus_sha"
unzip -q /tmp/verus.zip -d /opt
ln -s "/opt/verus-$verus_arch-linux/verus" /usr/local/bin/verus
kani --version | grep -Fx 'Kani Rust Verifier 0.68.0 (standalone)'
verus --version | grep -F '0.2026.11.22.1ce6a59'
rm -rf /var/lib/apt/lists/* /root/.cargo/registry /tmp/rustup-init /tmp/kani.tar.gz /tmp/verus.zip
# Shuttle executes offline. Both its manifest and lockfile participate in the
# immutable image identity, so a dependency change requires bounded setup again.
cargo fetch --locked --manifest-path /source/verification/shuttle/Cargo.toml
