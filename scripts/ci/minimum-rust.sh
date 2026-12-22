#!/usr/bin/env bash
# Build moonpool the way a new user does, with the oldest Rust that Cargo.toml
# declares (`rust-version`): every published crate, then the quick start of the
# README, copied word for word into a new crate outside the workspace.
#
# It needs rustup, not Nix: the flake holds only the pinned toolchain.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

version=$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)
[ -n "$version" ] || { echo "minimum-rust.sh: no rust-version in Cargo.toml" >&2; exit 1; }
rustup toolchain install "$version" --profile minimal --no-self-update
export RUSTUP_TOOLCHAIN=$version
rustc --version

echo "== the published crates"
packages=()
patches=
for manifest in crates/*/Cargo.toml; do
  grep -q '^publish = false$' "$manifest" && continue
  name=$(basename "$(dirname "$manifest")")
  packages+=(-p "$name")
  patches+="$name = { path = \"$root/crates/$name\" }"$'\n'
done
cargo check "${packages[@]}"
cargo check "${packages[@]}" --all-features

echo "== the quick start of the README"
user=$(mktemp -d)
trap 'rm -rf "$user"' EXIT
# The first fenced block of a language in the section "Quick start".
block() {
  awk -v fence="\`\`\`$1" '
    /^## / { section = ($0 == "## Quick start") }
    section && $0 == fence && !done { inside = 1; next }
    inside && /^```$/ { inside = 0; done = 1 }
    inside { print }
  ' README.md
}
mkdir "$user/src" "$user/tests"
touch "$user/src/lib.rs"
{
  printf '[package]\nname = "quick-start"\nversion = "0.0.0"\nedition = "2024"\n\n'
  block toml
  # The code of this commit, not the last release.
  printf '\n[patch.crates-io]\n%s' "$patches"
} > "$user/Cargo.toml"
block rust > "$user/tests/server.rs"
cd "$user"
CARGO_TARGET_DIR="$root/target/quick-start" cargo test 2>&1 | tee test.log
grep -q '^test server_accepts_under_chaos ... ok$' test.log
